//! The one way the HLS input makes an HTTP request.
//!
//! Everything an origin sends is the origin's to choose: how many bytes, how slowly, and
//! (through the playlist) what the next request is. So the HTTP client is private to this
//! module, and the only request there is, [`Http::get`], takes [`Limits`] that only this
//! module can make:
//!
//! - **Bytes.** The body is read in pieces and the read stops with an error at the limit of
//!   its kind: [`PLAYLIST_MAX`], [`INIT_MAX`], or for media a size that follows the
//!   playlist's target duration up to [`MEDIA_MAX`] ([`RENDITION_MAX`] for an audio
//!   rendition). A `Content-Length` beyond the limit is refused before the body is read.
//! - **Time.** One deadline covers the request from its start to the last byte of the body:
//!   three target durations and five seconds (a blocking playlist reload may be held that
//!   long), never less than [`TIME_MIN`] or more than [`TIME_MAX`] whatever the playlist
//!   says. A body that arrives a byte at a time ends at the deadline like any other.
//! - **Destination.** The rule of [`tb_hls::dest`]: no request goes to an address further in
//!   (private, link-local, loopback) than the playlist URL the operator configured, and
//!   none to a special address or by a scheme other than `http` and `https`. The client is
//!   made for one configured URL and holds its [`Ceiling`]. The rule is applied in the three
//!   places an address can come from, so that none of them is a way around the others: an
//!   address written in a URL is checked before the request and at every redirect (the
//!   client connects to a literal address without asking a resolver); a name is resolved
//!   by the client's own resolver, which gives the client only the addresses the rule
//!   allows; and a redirect is followed only to a URL that passes, at most
//!   [`MAX_REDIRECTS`] times. Proxies from the environment are not used: behind one, the
//!   address resolved and checked would be the proxy's.

use std::io::Read;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tb_hls::dest::{Ceiling, Target};
use tb_hls::units::{ByteSpan, PositiveSeconds, Seconds};
use url::Url;

/// The most redirects one request follows.
pub(super) const MAX_REDIRECTS: usize = 5;

/// The most bytes of a playlist.
pub(super) const PLAYLIST_MAX: usize = 4 << 20;

/// The most bytes of an init segment (`EXT-X-MAP`).
pub(super) const INIT_MAX: usize = 1 << 20;

/// The most bytes of a media segment or part, whatever the target duration.
pub(super) const MEDIA_MAX: usize = 64 << 20;

/// The most bytes of a media segment or part of an audio rendition.
pub(super) const RENDITION_MAX: usize = 8 << 20;

/// The fewest bytes a media segment or part is allowed, whatever the target duration.
const MEDIA_MIN: usize = 4 << 20;

/// Bytes a second of target duration that a media segment is allowed: twice 40 Mbit/s, the
/// most a variant is expected to be, since a segment may be larger than its average.
const MEDIA_RATE: f64 = 2.0 * 40e6 / 8.0;

/// The shortest deadline of a request.
pub(super) const TIME_MIN: Duration = Duration::from_secs(5);

/// The longest deadline of a request.
pub(super) const TIME_MAX: Duration = Duration::from_secs(40);

/// The deadline of a request made before any playlist is known.
const TIME_FIRST: Duration = Duration::from_secs(10);

/// How much of a response is taken and how long it may take. Made only by the constructors
/// here, from a validated target duration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Limits {
    bytes: usize,
    time: Duration,
}

/// Three target durations and five seconds, within [`TIME_MIN`]` ..= `[`TIME_MAX`].
fn deadline(target: Option<PositiveSeconds>) -> Duration {
    match target {
        Some(t) => Seconds::clamped(t.get() * 3.0 + 5.0)
            .to_duration()
            .clamp(TIME_MIN, TIME_MAX),
        None => TIME_FIRST,
    }
}

impl Limits {
    /// For a playlist; `target` is the target duration of the playlist as last read.
    pub(super) fn playlist(target: Option<PositiveSeconds>) -> Self {
        Limits {
            bytes: PLAYLIST_MAX,
            time: deadline(target),
        }
    }

    /// For an init segment.
    pub(super) fn init(target: Option<PositiveSeconds>) -> Self {
        Limits {
            bytes: INIT_MAX,
            time: deadline(target),
        }
    }

    /// For a media segment or part; `rendition` for an audio rendition's.
    pub(super) fn media(target: Option<PositiveSeconds>, rendition: bool) -> Self {
        let most = if rendition { RENDITION_MAX } else { MEDIA_MAX };
        let secs = target.map_or(1.0, PositiveSeconds::get);
        // (a float to an integer saturates, and the value is clamped next)
        let bytes = (secs * MEDIA_RATE) as usize;
        Limits {
            bytes: bytes.clamp(MEDIA_MIN.min(most), most),
            time: deadline(target),
        }
    }

    /// The most bytes of the body.
    #[cfg(test)]
    pub(super) fn bytes(self) -> usize {
        self.bytes
    }

    /// The deadline, from the start of the request.
    #[cfg(test)]
    pub(super) fn time(self) -> Duration {
        self.time
    }

    /// Any limits, for tests of the client itself.
    #[cfg(test)]
    pub(super) fn of(bytes: usize, time: Duration) -> Self {
        Limits { bytes, time }
    }
}

/// An error and what caused it, in one line.
fn chain(e: &dyn std::error::Error) -> String {
    let mut out = e.to_string();
    let mut at = e.source();
    while let Some(e) = at {
        let s = e.to_string();
        if !out.contains(&s) {
            out = format!("{out}: {s}");
        }
        at = e.source();
    }
    out
}

/// Of the addresses `name` resolved to, those a request may go to; an error when there are
/// none.
fn admit(ceiling: Ceiling, name: &str, found: Vec<SocketAddr>) -> Result<Vec<SocketAddr>, String> {
    let n = found.len();
    let mut refused = None;
    let ok: Vec<SocketAddr> = found
        .into_iter()
        .filter(|a| ceiling.check(a.ip()).map_err(|e| refused = Some(e)).is_ok())
        .collect();
    match (ok.is_empty(), refused) {
        (false, _) => Ok(ok),
        (true, Some(e)) => Err(format!("{name}: {e}")),
        (true, None) => Err(format!("{name}: no address ({n} found)")),
    }
}

/// The client's resolver: the system's, less the addresses the rule refuses.
struct Resolver {
    ceiling: Ceiling,
}

impl reqwest::dns::Resolve for Resolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let ceiling = self.ceiling;
        Box::pin(async move {
            let found: Vec<SocketAddr> =
                tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            let ok = admit(ceiling, name.as_str(), found)?;
            Ok(Box::new(ok.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Whether a redirect to `to` is followed, after `before` requests of the chain.
fn hop(ceiling: Ceiling, to: &Url, before: usize) -> Result<(), String> {
    if before > MAX_REDIRECTS {
        return Err(format!("more than {MAX_REDIRECTS} redirects"));
    }
    ceiling
        .check_url(to)
        .map(|_| ())
        .map_err(|e| format!("redirect to {to}: {e}"))
}

/// The HTTP client of one HLS input: blocking, rustls on ring (no other TLS stack in the
/// process). It can do one thing, [`Http::get`].
#[derive(Clone)]
pub(super) struct Http {
    client: reqwest::blocking::Client,
    ceiling: Ceiling,
}

impl Http {
    /// A client for the playlist the operator configured at `configured`: its requests go
    /// no further in than that URL's own address (the address in it, or the addresses its
    /// name resolves to now). An error when the URL has no address a request may go to.
    pub(super) fn new(configured: &Url) -> Result<Self, String> {
        let bad = |e: &dyn std::fmt::Display| format!("{configured}: {e}");
        let ceiling = match tb_hls::dest::target(configured).map_err(|e| bad(&e))? {
            Target::Literal(a) => Ceiling::of([a]),
            Target::Name(name) => {
                let port = configured.port_or_known_default().unwrap_or(80);
                let found = (name.as_str(), port)
                    .to_socket_addrs()
                    .map_err(|e| bad(&e))?;
                Ceiling::of(found.map(|a| a.ip()))
            }
        };
        Self::within(ceiling.ok_or_else(|| bad(&"no address to request from"))?)
    }

    /// A client whose requests go no further in than `ceiling`.
    pub(super) fn within(ceiling: Ceiling) -> Result<Self, String> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let policy = reqwest::redirect::Policy::custom(move |a| {
            match hop(ceiling, a.url(), a.previous().len()) {
                Ok(()) => a.follow(),
                Err(e) => a.error(e),
            }
        });
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .user_agent(concat!("totalblonder/", env!("CARGO_PKG_VERSION")))
            .no_proxy()
            .dns_resolver(Arc::new(Resolver { ceiling }))
            .redirect(policy)
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Http { client, ceiling })
    }

    /// The furthest in a request of this client goes.
    pub(super) fn ceiling(&self) -> Ceiling {
        self.ceiling
    }

    /// The body of `url` (its bytes `range`, when given), within `limits`. `stop` is asked
    /// between the pieces of the body: when it says yes the request is given up.
    pub(super) fn get(
        &self,
        url: &Url,
        range: Option<ByteSpan>,
        limits: Limits,
        stop: &dyn Fn() -> bool,
    ) -> Result<Vec<u8>, String> {
        self.ceiling
            .check_url(url)
            .map_err(|e| format!("{url}: {e}"))?;
        let end = Instant::now() + limits.time;
        // (reqwest applies this to the request as a whole and again to each read of the
        // body; the loop below holds the whole body to the one deadline)
        let mut rq = self.client.get(url.clone()).timeout(limits.time);
        if let Some(span) = range {
            rq = rq.header(reqwest::header::RANGE, span.header());
        }
        let mut r = rq.send().map_err(|e| format!("{url}: {}", chain(&e)))?;
        // (what answered, whichever way the connection was made)
        if let Some(Err(e)) = r.remote_addr().map(|a| self.ceiling.check(a.ip())) {
            return Err(format!("{url}: {e}"));
        }
        if !r.status().is_success() {
            return Err(format!("{url}: HTTP {}", r.status()));
        }
        let too_large = || format!("{url}: more than {} bytes", limits.bytes);
        if r.content_length()
            .is_some_and(|n| usize::try_from(n).map_or(true, |n| n > limits.bytes))
        {
            return Err(too_large());
        }
        let mut body = Vec::new();
        let mut piece = vec![0u8; 64 << 10];
        loop {
            if stop() {
                return Err(format!("{url}: stopped"));
            }
            if Instant::now() >= end {
                return Err(format!("{url}: not complete after {:?}", limits.time));
            }
            match r.read(&mut piece) {
                Ok(0) => return Ok(body),
                Ok(n) => {
                    if n > limits.bytes.saturating_sub(body.len()) {
                        return Err(too_large());
                    }
                    body.extend_from_slice(piece.get(..n).unwrap_or(&[]));
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(format!("{url}: {}", chain(&e))),
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// A listener on 127.0.0.1 that answers each connection with `answer(request, stream)`
    /// on a thread of its own. Returns its URL (`http://127.0.0.1:port/`) and the count of
    /// requests it has read.
    pub fn serve(
        answer: impl Fn(&str, &mut TcpStream) + Send + Sync + 'static,
    ) -> (Url, Arc<AtomicUsize>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/", l.local_addr().unwrap())).unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let (answer, n) = (Arc::new(answer), hits.clone());
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { break };
                let (answer, n) = (answer.clone(), n.clone());
                std::thread::spawn(move || {
                    // one request a connection: the answers here all close it
                    let mut head = Vec::new();
                    let mut b = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        match s.read(&mut b) {
                            Ok(1) => head.push(b[0]),
                            _ => return,
                        }
                    }
                    n.fetch_add(1, Ordering::SeqCst);
                    answer(&String::from_utf8_lossy(&head), &mut s);
                });
            }
        });
        (url, hits)
    }

    /// A complete response with `body`.
    pub fn ok(s: &mut TcpStream, body: &[u8]) {
        let _ = write!(
            s,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = s.write_all(body);
    }

    fn never() -> bool {
        false
    }

    /// A client as for a playlist configured on this host.
    fn local() -> Http {
        Http::new(&Url::parse("http://127.0.0.1:1/live.m3u8").unwrap()).unwrap()
    }

    /// A client as for a playlist configured at `addr`.
    fn configured_at(addr: &str) -> Http {
        Http::within(Ceiling::of([addr.parse().unwrap()]).unwrap()).unwrap()
    }

    fn redirect(s: &mut TcpStream, to: &str) {
        let _ = write!(
            s,
            "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
    }

    const LIM: Limits = Limits {
        bytes: 1 << 16,
        time: Duration::from_secs(5),
    };

    /// The ceiling comes from the configured URL, and a URL with no address to request
    /// from makes no client.
    #[test]
    fn the_ceiling_is_the_configured_urls() {
        use tb_hls::dest::Zone;
        let zone = |u: &str| Http::new(&Url::parse(u).unwrap()).map(|c| c.ceiling().zone());
        assert_eq!(zone("http://127.0.0.1:8080/a.m3u8"), Ok(Zone::Loopback));
        assert_eq!(zone("http://[::1]/a.m3u8"), Ok(Zone::Loopback));
        assert_eq!(zone("http://localhost/a.m3u8"), Ok(Zone::Loopback));
        assert_eq!(zone("https://192.168.7.20/a.m3u8"), Ok(Zone::Private));
        assert_eq!(zone("https://10.42.20.2/a.m3u8"), Ok(Zone::Private));
        assert_eq!(zone("http://169.254.1.1/a.m3u8"), Ok(Zone::LinkLocal));
        assert_eq!(zone("https://93.184.216.34/a.m3u8"), Ok(Zone::Public));
        for bad in [
            "http://0.0.0.0/a.m3u8",
            "http://224.0.0.1/a.m3u8",
            "http://[ff02::1]/a.m3u8",
            "file:///srv/a.m3u8",
            "ftp://127.0.0.1/a.m3u8",
        ] {
            assert!(zone(bad).is_err(), "{bad}");
        }
    }

    /// An address written in a URL is refused before any connection: the client would
    /// connect to it without asking the resolver. A name is refused by the resolver.
    #[test]
    fn requests_do_not_go_further_in_than_the_ceiling() {
        let (url, hits) = serve(|_, s| ok(s, b"secret"));
        let port = url.port().unwrap();
        let forms = [
            format!("http://127.0.0.1:{port}/"),
            format!("http://[::ffff:127.0.0.1]:{port}/"),
            format!("http://2130706433:{port}/"),
            format!("http://0x7f.1:{port}/"),
            format!("http://0.0.0.0:{port}/"),
            format!("http://localhost:{port}/"),
            format!("http://LOCALHOST.:{port}/"),
        ];
        for origin in ["93.184.216.34", "192.168.7.20", "10.42.20.9", "169.254.3.3"] {
            let c = configured_at(origin);
            for u in &forms {
                let e = c.get(&Url::parse(u).unwrap(), None, LIM, &never);
                assert!(e.is_err(), "{origin} -> {u}");
            }
        }
        // a public origin: the LAN, the modulator, the metadata address
        let c = configured_at("93.184.216.34");
        for u in [
            "http://10.42.20.2/",
            "http://10.42.21.2/cgi-bin/x?reboot=1",
            "http://169.254.169.254/latest/meta-data/",
            "http://192.168.1.1/",
            "http://[fd00::1]/",
            "http://[fe80::1]/",
            "file:///etc/passwd",
        ] {
            let t = Instant::now();
            let e = c
                .get(&Url::parse(u).unwrap(), None, LIM, &never)
                .unwrap_err();
            assert!(
                e.contains("playlist URL is a Public one") || e.contains("scheme"),
                "{u}: {e}"
            );
            assert!(
                t.elapsed() < Duration::from_millis(500),
                "refused, not tried"
            );
        }
        assert_eq!(hits.load(Ordering::SeqCst), 0, "nothing was requested");
        // the same listener from an origin on this host
        assert_eq!(local().get(&url, None, LIM, &never).unwrap(), b"secret");
        let by_name = Url::parse(&format!("http://localhost:{port}/")).unwrap();
        assert_eq!(local().get(&by_name, None, LIM, &never).unwrap(), b"secret");
    }

    /// Redirects: followed to an address the rule allows, refused to a special address or
    /// another scheme, and only so many in a row.
    #[test]
    fn redirects_are_checked_at_every_hop() {
        let (target, target_hits) = serve(|_, s| ok(s, b"moved here"));
        let port = target.port().unwrap();
        let to = Arc::new(std::sync::Mutex::new(target.to_string()));
        let next = to.clone();
        let (url, _) = serve(move |_, s| redirect(s, &next.lock().unwrap()));
        let c = local();
        assert_eq!(c.get(&url, None, LIM, &never).unwrap(), b"moved here");
        assert_eq!(target_hits.load(Ordering::SeqCst), 1);
        for bad in [
            // (Linux connects 0.0.0.0 to this host: without the check this reaches it)
            format!("http://0.0.0.0:{port}/"),
            format!("http://[::]:{port}/"),
            "http://224.0.0.1/".to_owned(),
            "file:///etc/passwd".to_owned(),
            format!("ftp://127.0.0.1:{port}/"),
        ] {
            *to.lock().unwrap() = bad.clone();
            let e = c.get(&url, None, LIM, &never).unwrap_err();
            // (a redirect to a scheme without a host is not followed by the client at all:
            // the answer is then the redirect itself, which is no success)
            assert!(
                e.contains("not an address to request from")
                    || e.contains("is not http or https")
                    || e.contains("HTTP 302"),
                "{bad}: {e}"
            );
        }
        assert_eq!(
            target_hits.load(Ordering::SeqCst),
            1,
            "no refused hop was requested"
        );
        // a redirect to itself, forever
        let own = Arc::new(std::sync::Mutex::new(String::new()));
        let me = own.clone();
        let (url, hits) = serve(move |_, s| redirect(s, &me.lock().unwrap()));
        *own.lock().unwrap() = url.to_string();
        let e = c.get(&url, None, LIM, &never).unwrap_err();
        assert!(e.contains("redirects"), "{e}");
        assert_eq!(hits.load(Ordering::SeqCst), MAX_REDIRECTS + 1);
    }

    /// The rule for a hop and for a resolved name, for the origins the tests cannot be:
    /// a public origin's redirect or name leads only to public addresses, a LAN origin's
    /// not to this host.
    #[test]
    fn hops_and_names_from_outer_origins() {
        let ceiling = |a: &str| Ceiling::of([a.parse().unwrap()]).unwrap();
        let public = ceiling("93.184.216.34");
        for bad in [
            "http://127.0.0.1:9000/x",
            "http://10.42.20.2/cgi",
            "http://169.254.169.254/latest",
            "http://[::1]/",
            "http://[::ffff:10.42.21.2]/",
            "http://0.0.0.0/",
            "file:///etc/passwd",
        ] {
            assert!(hop(public, &Url::parse(bad).unwrap(), 1).is_err(), "{bad}");
        }
        assert!(hop(public, &Url::parse("https://8.8.8.8/a").unwrap(), 1).is_ok());
        assert!(hop(public, &Url::parse("https://cdn.example.net/a").unwrap(), 5).is_ok());
        assert!(hop(public, &Url::parse("https://cdn.example.net/a").unwrap(), 6).is_err());
        let lan = ceiling("192.168.7.20");
        assert!(hop(lan, &Url::parse("http://10.42.20.2/").unwrap(), 1).is_ok());
        assert!(hop(lan, &Url::parse("http://127.0.0.1/").unwrap(), 1).is_err());
        assert!(hop(lan, &Url::parse("http://169.254.169.254/").unwrap(), 1).is_err());
        // a name that resolves to addresses in several zones: only the allowed ones
        let found = |v: &[&str]| -> Vec<SocketAddr> {
            v.iter()
                .map(|a| SocketAddr::new(a.parse().unwrap(), 0))
                .collect()
        };
        let mixed = found(&[
            "127.0.0.1",
            "93.184.216.35",
            "10.42.20.2",
            "::1",
            "2606:4700::1",
        ]);
        assert_eq!(
            admit(public, "rebind.example", mixed.clone()),
            Ok(found(&["93.184.216.35", "2606:4700::1"]))
        );
        assert_eq!(
            admit(lan, "rebind.example", mixed),
            Ok(found(&["93.184.216.35", "10.42.20.2", "2606:4700::1"]))
        );
        for inner in [
            &["127.0.0.1"][..],
            &["10.42.20.2", "::1"],
            &["169.254.169.254"],
            &[],
        ] {
            assert!(
                admit(public, "rebind.example", found(inner)).is_err(),
                "{inner:?}"
            );
        }
        assert!(admit(lan, "x.example", found(&["::ffff:127.0.0.1", "0.0.0.0"])).is_err());
    }

    #[test]
    fn limits_follow_the_target_within_bounds() {
        let t = |s: &str| PositiveSeconds::parse(s);
        // the audit's playlists: EXT-X-TARGETDURATION:1000000 made a timeout of 3,000,005 s
        for (target, ms) in [
            (None, 10_000),
            (t("0.001"), 5003),
            (t("1"), 8000),
            (t("6"), 23_000),
            (t("10"), 35_000),
            (t("12"), 40_000),
            (t("1000000"), 40_000),
            (t("1e300"), 40_000),
        ] {
            let want = Duration::from_millis(ms);
            assert_eq!(Limits::playlist(target).time(), want, "{target:?}");
            assert_eq!(Limits::init(target).time(), want);
            assert_eq!(Limits::media(target, false).time(), want);
            assert_eq!(Limits::media(target, true).time(), want);
        }
        assert_eq!(Limits::playlist(t("6")).bytes(), PLAYLIST_MAX);
        assert_eq!(Limits::init(t("6")).bytes(), INIT_MAX);
        assert_eq!(Limits::media(None, false).bytes(), 10_000_000);
        assert_eq!(Limits::media(t("0.001"), false).bytes(), MEDIA_MIN);
        assert_eq!(Limits::media(t("2"), false).bytes(), 20_000_000);
        assert_eq!(Limits::media(t("6"), false).bytes(), 60_000_000);
        assert_eq!(Limits::media(t("10"), false).bytes(), MEDIA_MAX);
        assert_eq!(Limits::media(t("1e300"), false).bytes(), MEDIA_MAX);
        assert_eq!(Limits::media(t("0.001"), true).bytes(), MEDIA_MIN);
        assert_eq!(Limits::media(t("6"), true).bytes(), RENDITION_MAX);
        assert_eq!(Limits::media(t("1e300"), true).bytes(), RENDITION_MAX);
    }

    #[test]
    fn a_body_within_the_limits_and_its_range() {
        let (url, _) = serve(|rq, s| {
            let range = rq
                .lines()
                .find_map(|l| {
                    let (name, value) = l.split_once(": ")?;
                    name.eq_ignore_ascii_case("range").then_some(value)
                })
                .unwrap_or("none");
            ok(s, range.as_bytes());
        });
        let c = local();
        let lim = Limits::of(64, Duration::from_secs(5));
        assert_eq!(c.get(&url, None, lim, &never).unwrap(), b"none");
        let span = ByteSpan::new(100, Some(50));
        assert_eq!(
            c.get(&url, Some(span), lim, &never).unwrap(),
            b"bytes=100-149"
        );
        let span = ByteSpan::new(u64::MAX, Some(u64::MAX));
        assert_eq!(
            c.get(&url, Some(span), lim, &never).unwrap(),
            b"bytes=4611686018427387904-9223372036854775807"
        );
        let (url, _) = serve(|_, s| ok(s, &[7u8; 64]));
        assert_eq!(
            c.get(&url, None, lim, &never).unwrap().len(),
            64,
            "exactly the limit"
        );
        let (url, _) = serve(|_, s| {
            let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
        });
        assert!(c.get(&url, None, lim, &never).unwrap_err().contains("404"));
    }

    /// A body larger than the limit is refused: by its `Content-Length` before any of it is
    /// read, and when there is no length (or a false one) at the byte that passes the limit.
    #[test]
    fn a_body_beyond_the_limit_is_refused() {
        let c = local();
        let lim = Limits::of(1 << 20, Duration::from_secs(20));
        // announced: 1 TiB that is never sent
        let (url, _) = serve(|_, s| {
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1099511627776\r\n\r\n");
            std::thread::sleep(Duration::from_secs(30));
        });
        let t = Instant::now();
        let e = c.get(&url, None, lim, &never).unwrap_err();
        assert!(e.contains("more than 1048576 bytes"), "{e}");
        assert!(t.elapsed() < Duration::from_secs(5));
        // not announced: sent until the client goes away
        let sent = Arc::new(AtomicUsize::new(0));
        let n = sent.clone();
        let (url, _) = serve(move |_, s| {
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
            let block = [0u8; 16 << 10];
            while s.write_all(&block).is_ok() {
                n.fetch_add(block.len(), Ordering::SeqCst);
            }
        });
        let e = c.get(&url, None, lim, &never).unwrap_err();
        assert!(e.contains("more than 1048576 bytes"), "{e}");
        // chunked, likewise
        let (url, _) = serve(|_, s| {
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n");
            let mut chunk = b"4000\r\n".to_vec();
            chunk.extend_from_slice(&[0u8; 0x4000]);
            chunk.extend_from_slice(b"\r\n");
            while s.write_all(&chunk).is_ok() {}
        });
        let e = c.get(&url, None, lim, &never).unwrap_err();
        assert!(e.contains("more than 1048576 bytes"), "{e}");
        // and the endless sender was not read much past the limit (socket buffers aside)
        std::thread::sleep(Duration::from_millis(200));
        assert!(sent.load(Ordering::SeqCst) < 64 << 20);
    }

    /// One deadline for the whole request: an origin that sends a byte now and then is cut
    /// off at the deadline, although each byte arrives well inside any per-read timeout,
    /// and so is one that never answers.
    #[test]
    fn a_slow_body_ends_at_the_deadline() {
        let c = local();
        let lim = Limits::of(1 << 20, Duration::from_millis(1200));
        let (url, _) = serve(|_, s| {
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100000\r\n\r\n");
            while s.write_all(b"x").is_ok() && s.flush().is_ok() {
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        let t = Instant::now();
        assert!(c.get(&url, None, lim, &never).is_err());
        let took = t.elapsed();
        assert!(
            (Duration::from_millis(1100)..Duration::from_millis(2300)).contains(&took),
            "{took:?}"
        );
        let (url, _) = serve(|_, _| std::thread::sleep(Duration::from_secs(30)));
        let t = Instant::now();
        assert!(c.get(&url, None, lim, &never).is_err());
        let took = t.elapsed();
        assert!(
            (Duration::from_millis(1100)..Duration::from_millis(2300)).contains(&took),
            "{took:?}"
        );
    }

    /// A stop is seen between the pieces of the body.
    #[test]
    fn a_stop_ends_the_read() {
        let c = local();
        let lim = Limits::of(1 << 20, Duration::from_secs(20));
        let (url, _) = serve(|_, s| {
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100000\r\n\r\n");
            while s.write_all(b"x").is_ok() && s.flush().is_ok() {
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            flag.store(true, Ordering::SeqCst);
        });
        let t = Instant::now();
        let e = c
            .get(&url, None, lim, &|| stop.load(Ordering::SeqCst))
            .unwrap_err();
        assert!(e.contains("stopped"), "{e}");
        assert!(t.elapsed() < Duration::from_secs(3));
    }
}
