//! The virtual tuner (SPEC §13.6): a desktop browser picks a channel of the headend and
//! watches it live, fed the program's packets as they go out on the cable.
//!
//! - [`Taps`]: each carrier's tap ([`tb_output::tap::Port`]) on its mux thread, by carrier;
//!   a viewer joins the tap of its carrier. The tap copies the program's packets into the
//!   viewer's ring, never waiting and never allocating per packet (`tb_output::tap`).
//! - [`serve`]: the listener, HTTP/1.1 on `[tuner] bind`, served by [`crate::http`] (not the
//!   control API's listener); a viewer takes no thread:
//!   - `GET /stream/<carrier>/<program_number>`: the program as a chunked `video/mp2t`
//!     response, from its single-program PAT on, every chunk whole packets; at most
//!     `max_viewers` at once (503 over it). [`pump`] moves the viewer's ring into the
//!     response as the connection takes it: a viewer that does not read fast enough loses
//!     packets in its ring (counted); nothing else waits for it.
//!   - `GET /api/channels`: the programs on the air, as JSON ([`Channel`]).
//!   - the player's files from `player_dir` at `/` (`/` is `index.html`): regular files under
//!     the directory only (no listing, no `..`, no percent-encoding, no symbolic link out),
//!     with their content types.
//!
//!   The routes are this listener's, not the control API's (not in `control::ROUTES` nor in
//!   its OpenAPI document), but answer as it does where that applies: an error is the API's
//!   JSON form `{"error": {"code", "message"}}` with its codes; HEAD is a GET's head; a
//!   query on `/api/channels` or a stream is refused (400 `bad_query`), never ignored (a
//!   player file takes any: the page reads its own); a head over 8 KiB is 431.
//!
//!   Every response has `Cross-Origin-Opener-Policy: same-origin`,
//!   `Cross-Origin-Embedder-Policy: require-corp` and `Cross-Origin-Resource-Policy:
//!   same-origin` (the player's WASM decoder needs a cross-origin isolated page for its shared
//!   memory).

use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::sync::{mpsc, watch};

use tb_output::tap::{Consumer, JoinError, Joiner, Port, Viewer};

use crate::config::{Plant, TunerPlan};
use crate::control::{HttpAnswer, HttpRequest, Payload, Series, SeriesGroup, Value, answer};
use crate::ids::CarrierId;
use crate::metrics::{Counter, Gauge};

/// Viewers that may wait to join a carrier's tap between two of its pumps (about 1 ms).
const JOINS_WAITING: usize = 16;

/// How often a viewer's thread looks at its ring.
const POLL: Duration = Duration::from_millis(10);

/// The most packets in one chunk of a stream.
const CHUNK_PACKETS: usize = 512;

/// A stream that has had nothing for this long ends (its carrier's thread waits for a start
/// that never comes, or the program is not on the wire).
const IDLE_END: Duration = Duration::from_secs(10);

/// The largest player file served.
const MAX_FILE: u64 = 64 << 20;

/// Every carrier's tap, by carrier: the mux threads take their [`Port`]s, viewers join them.
#[derive(Debug, Clone, Default)]
pub struct Taps(Arc<Mutex<Vec<(CarrierId, Joiner)>>>);

impl Taps {
    /// A tap for carrier `id`'s mux thread. A carrier made again (a reload that takes it off
    /// and adds it) has a new one; the old one is forgotten once its thread has ended.
    pub fn port(&self, id: CarrierId) -> Port {
        let (j, p) = tb_output::tap::port(JOINS_WAITING);
        self.lock().push((id, j));
        p
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<(CarrierId, Joiner)>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Hands `v` to carrier `id`'s tap, the newest first. `Err`: no running carrier has that
    /// id, or its tap has viewers waiting (busy).
    fn join(&self, id: CarrierId, mut v: Viewer) -> Result<(), &'static str> {
        let mut taps = self.lock();
        let mut busy = false;
        for k in (0..taps.len()).rev() {
            if taps[k].0 != id {
                continue;
            }
            match taps[k].1.join(v) {
                Ok(()) => return Ok(()),
                Err(JoinError::Busy(back)) => {
                    busy = true;
                    v = back;
                }
                Err(JoinError::Gone(back)) => {
                    taps.remove(k);
                    v = back;
                }
            }
        }
        Err(if busy {
            "the carrier's tap is busy"
        } else {
            "the carrier is not running"
        })
    }
}

/// One program on the air, as `GET /api/channels` lists it. The shape is a contract with the
/// player: fields may be added, none changed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Channel {
    /// The carrier's id.
    pub carrier: u8,
    /// The program's `program_number`.
    pub program: u16,
    /// Its virtual channel, `major-minor`.
    pub channel: Option<String>,
    /// Its short name (the CVCT's).
    pub name: Option<String>,
    /// Where it is watched: `/stream/<carrier>/<program>`.
    pub url: String,
}

/// The programs of `plant`, in carrier and program order.
pub fn channels(plant: &Plant) -> Vec<Channel> {
    let mut out = Vec::new();
    for c in &plant.carriers {
        for p in c.lineup.programs() {
            let (carrier, program) = (c.id.get(), p.number.get());
            out.push(Channel {
                carrier,
                program,
                channel: Some(format!(
                    "{}-{}",
                    p.channel.number.major(),
                    p.channel.number.minor()
                )),
                name: Some(p.channel.short_name.text()),
                url: format!("/stream/{carrier}/{program}"),
            });
        }
    }
    out
}

/// What the listener asks for the channels on the air, when it is asked.
pub type ChannelsFn = Arc<dyn Fn() -> Vec<Channel> + Send + Sync>;

/// A program's stream counters: (carrier, program), (packets sent, packets dropped).
type StreamCounters = ((u8, u16), (Counter, Counter));

/// The tuner's series (SPEC §11.3).
#[derive(Clone)]
struct Metrics {
    group: SeriesGroup,
    viewers: Gauge,
    refused: Counter,
    /// Per carrier and program: packets sent, packets dropped.
    streams: Arc<Mutex<Vec<StreamCounters>>>,
}

impl Metrics {
    fn new(group: SeriesGroup) -> Self {
        let (viewers, refused) = (Gauge::default(), Counter::default());
        group.add([
            Series {
                name: "tuner_viewers",
                labels: vec![],
                value: Value::Gauge(viewers.clone()),
            },
            Series {
                name: "tuner_refused_total",
                labels: vec![],
                value: Value::Counter(refused.clone()),
            },
        ]);
        Metrics {
            group,
            viewers,
            refused,
            streams: Arc::default(),
        }
    }

    /// The counters of a program's streams, made at its first viewer.
    fn stream(&self, carrier: u8, program: u16) -> (Counter, Counter) {
        let mut s = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, c)) = s.iter().find(|(k, _)| *k == (carrier, program)) {
            return c.clone();
        }
        let c = (Counter::default(), Counter::default());
        let labels = vec![
            ("carrier", carrier.to_string()),
            ("program", program.to_string()),
        ];
        self.group.add([
            Series {
                name: "tuner_packets_sent_total",
                labels: labels.clone(),
                value: Value::Counter(c.0.clone()),
            },
            Series {
                name: "tuner_packets_dropped_total",
                labels,
                value: Value::Counter(c.1.clone()),
            },
        ]);
        s.push(((carrier, program), c.clone()));
        c
    }
}

/// The listener's state, shared by its requests.
struct Tuner {
    plan: TunerPlan,
    taps: Taps,
    channels: ChannelsFn,
    metrics: Metrics,
    /// Streams served now.
    viewers: Arc<AtomicUsize>,
}

/// A count held while it is alive.
struct Held(Arc<AtomicUsize>);

impl Held {
    /// One more of `n`, unless it is at `max`.
    fn take(n: &Arc<AtomicUsize>, max: usize) -> Option<Self> {
        n.try_update(Ordering::AcqRel, Ordering::Acquire, |v| {
            (v < max).then_some(v + 1)
        })
        .ok()
        .map(|_| Held(n.clone()))
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Serves the tuner on `plan.bind` (`crate::http`), until the process ends; the address
/// bound. Its series go into `group`.
pub fn serve(
    plan: &TunerPlan,
    taps: Taps,
    channels: ChannelsFn,
    group: SeriesGroup,
) -> std::io::Result<SocketAddr> {
    let t = Arc::new(Tuner {
        plan: plan.clone(),
        taps,
        channels,
        metrics: Metrics::new(group),
        viewers: Arc::default(),
    });
    let l = crate::http::serve(plan.bind, t)?;
    let addr = l.addr();
    // (served until the process ends)
    std::mem::forget(l);
    tracing::info!(%addr, player = ?plan.player_dir, "virtual tuner");
    Ok(addr)
}

/// An error in the control API's JSON form, `{"error": {"code", "message"}}`, with its codes
/// (SPEC §13.5.6).
fn error(status: &'static str, code: &str, message: &str) -> HttpAnswer {
    let body = serde_json::json!({ "error": { "code": code, "message": message } });
    answer(status, "application/json", body.to_string())
}

fn busy(why: &str) -> HttpAnswer {
    error("503 Service Unavailable", "busy", why)
}

fn not_found(why: &str) -> HttpAnswer {
    error("404 Not Found", "not_found", why)
}

/// The headers every response has.
const ISOLATION: [(&str, &str); 3] = [
    ("Cross-Origin-Opener-Policy", "same-origin"),
    ("Cross-Origin-Embedder-Policy", "require-corp"),
    ("Cross-Origin-Resource-Policy", "same-origin"),
];

impl crate::http::Site for Tuner {
    fn label(&self) -> &'static str {
        "virtual tuner"
    }

    fn answer(&self, req: &HttpRequest) -> HttpAnswer {
        let a = self.route(req);
        self.dress(a)
    }

    fn dress(&self, mut a: HttpAnswer) -> HttpAnswer {
        // (405 says what the path takes, RFC 9110 §15.5.6)
        if a.status.starts_with("405") {
            a.headers.push(("Allow", "GET, HEAD".to_owned()));
        }
        a.headers
            .extend(ISOLATION.iter().map(|(n, v)| (*n, (*v).to_owned())));
        if !a.headers.iter().any(|(n, _)| *n == "Cache-Control") {
            a.headers.push(("Cache-Control", "no-cache".to_owned()));
        }
        a
    }
}

impl Tuner {
    fn route(&self, req: &HttpRequest) -> HttpAnswer {
        let (method, path, query) = (req.method.as_str(), req.path.as_str(), req.query.as_str());
        // (HEAD is a GET's head: the same checks and headers, no body)
        let head_only = method == "HEAD";
        if method != "GET" && !head_only {
            return error(
                "405 Method Not Allowed",
                "method",
                &format!("{method} {path}: this listener takes GET, HEAD"),
            );
        }
        let api = path == "/api/channels" || path.starts_with("/stream/");
        if api && !query.is_empty() {
            return error(
                "400 Bad Request",
                "bad_query",
                &format!("{method} {path} takes no query parameter"),
            );
        }
        if let Some(rest) = path.strip_prefix("/stream/") {
            return self.stream(rest, head_only);
        }
        if path == "/api/channels" {
            let body = serde_json::to_string(&(self.channels)()).unwrap_or_default();
            return answer("200 OK", "application/json", body);
        }
        match &self.plan.player_dir {
            Some(dir) => player_file(dir, path),
            None => not_found("the player is not installed (set [tuner] player_dir)"),
        }
    }

    /// `GET /stream/<carrier>/<program>` (`head_only`: its HEAD, which takes no viewer).
    fn stream(&self, rest: &str, head_only: bool) -> HttpAnswer {
        let parsed = rest
            .split_once('/')
            .and_then(|(c, p)| Some((c.parse::<u8>().ok()?, p.parse::<u16>().ok()?)));
        let Some((carrier, program)) = parsed else {
            return not_found("no such stream: /stream/<carrier>/<program_number>");
        };
        if !(self.channels)()
            .iter()
            .any(|c| (c.carrier, c.program) == (carrier, program))
        {
            return not_found("no such program on the air (GET /api/channels lists them)");
        }
        let mut a = answer("200 OK", "video/mp2t", String::new());
        a.headers.push(("Cache-Control", "no-store".to_owned()));
        if head_only {
            a.other = Some(Box::new(Payload::StreamHead));
            return a;
        }
        let Some(held) = Held::take(&self.viewers, usize::from(self.plan.max_viewers)) else {
            self.metrics.refused.inc();
            return busy("too many viewers ([tuner] max_viewers)");
        };
        let (v, ring) = Viewer::new(program, self.plan.ring_packets as usize);
        if let Err(why) = self.taps.join(CarrierId::new(carrier), v) {
            return busy(why);
        }
        self.metrics
            .viewers
            .set(self.viewers.load(Ordering::Acquire) as u64);
        tracing::info!(carrier, program, "tuner: a viewer");
        let (sent, dropped) = self.metrics.stream(carrier, program);
        a.other = Some(Box::new(Payload::Stream(Watching {
            ring,
            sent,
            dropped,
            held,
            gauge: self.metrics.viewers.clone(),
            carrier,
            program,
        })));
        a
    }
}

/// A viewer's stream as its request hands it to the server: its ring, its counters, and its
/// place among `max_viewers`, given back when it ends.
pub struct Watching {
    ring: Consumer,
    sent: Counter,
    dropped: Counter,
    held: Held,
    gauge: Gauge,
    carrier: u8,
    program: u16,
}

/// A stream's socket send buffer: what a viewer falls behind by in the kernel before its ring
/// fills. Small, so that falling behind shows in the ring's drop count (and the kernel holds
/// little per viewer); the ring is what absorbs a network's jitter.
pub const SEND_BUFFER: usize = 256 << 10;

/// Moves a viewer's ring into its response's body (`out`, of one chunk) until the stream
/// ends, the viewer goes, or the listener is retired. A chunk is at most [`CHUNK_PACKETS`]
/// whole packets; while the body has no room (the viewer is behind) nothing is taken from
/// the ring, which fills and drops, and the drops are counted every [`POLL`].
pub async fn pump(w: Watching, out: mpsc::Sender<Bytes>, mut retire: watch::Receiver<bool>) {
    let Watching {
        mut ring,
        sent,
        dropped,
        held,
        gauge,
        carrier,
        program,
    } = w;
    let mut seen_dropped = 0;
    let mut count_drops = |ring: &Consumer| {
        let d = ring.dropped();
        dropped.add(d - seen_dropped);
        seen_dropped = d;
    };
    let mut tick = tokio::time::interval(POLL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last = Instant::now();
    let why = 'stream: loop {
        // room for a chunk in the body
        let room = loop {
            tokio::select! {
                r = out.reserve() => match r {
                    Ok(p) => break p,
                    Err(_) => break 'stream "the viewer closed",
                },
                _ = tick.tick() => count_drops(&ring),
                r = retire.wait_for(|r| *r) => if r.is_ok() {
                    break 'stream "the listener was retired";
                },
            }
        };
        // a chunk
        let mut buf = Vec::with_capacity(CHUNK_PACKETS * 188);
        loop {
            let n = ring.pop(&mut buf, CHUNK_PACKETS);
            count_drops(&ring);
            if n > 0 {
                sent.add(n as u64);
                last = Instant::now();
                room.send(Bytes::from(buf));
                break;
            }
            if ring.ended() {
                break 'stream "the program or its carrier ended";
            }
            if last.elapsed() > IDLE_END {
                break 'stream "nothing to send";
            }
            tick.tick().await;
        }
    };
    count_drops(&ring);
    drop(ring);
    tracing::info!(carrier, program, "tuner: a viewer left: {why}");
    let viewers = held.0.clone();
    drop(held);
    gauge.set(viewers.load(Ordering::Acquire) as u64);
}

/// The player's file at request path `path` under `dir` (`crate::files::find`: `/` is
/// `index.html`, regular files under the directory only).
fn player_file(dir: &Path, path: &str) -> HttpAnswer {
    match crate::files::find(dir, path, MAX_FILE) {
        Ok((ctype, body)) => {
            let mut a = answer("200 OK", ctype, String::new());
            a.other = Some(Box::new(Payload::Bytes(body)));
            a
        }
        Err(crate::files::Refused::Bad) => error(
            "400 Bad Request",
            "bad_request",
            &format!("{path}: no empty, `.` or `..` segment, `\\`, NUL or `%` in a path"),
        ),
        Err(crate::files::Refused::NotFound) => not_found(&format!("{path}: not found")),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::path::PathBuf;

    /// A section with its CRC in one packet of `pid`.
    fn psi(pid: u16, table_id: u8, ext: u16, body: &[u8]) -> [u8; 188] {
        let len = 5 + body.len() + 4;
        let mut s = vec![
            table_id,
            0xB0 | (len >> 8) as u8,
            len as u8,
            (ext >> 8) as u8,
            ext as u8,
            0xC1,
            0,
            0,
        ];
        s.extend_from_slice(body);
        let crc = tb_ts::crc32_mpeg2(&s);
        s.extend_from_slice(&crc.to_be_bytes());
        let mut p = [0xFF; 188];
        p[..5].copy_from_slice(&[0x47, 0x40 | (pid >> 8) as u8, pid as u8, 0x10, 0]);
        p[5..5 + s.len()].copy_from_slice(&s);
        p
    }

    fn es(pid: u16, cc: u8) -> [u8; 188] {
        let mut p = [cc; 188];
        p[..4].copy_from_slice(&[0x47, 0x40 | (pid >> 8) as u8, pid as u8, 0x10 | (cc & 15)]);
        p
    }

    /// Carrier 1's packets: programs 1 (PMT 0x30, video 0x31) and 2 (PMT 0x40, video 0x41).
    /// (ten video packets of each program a millisecond: about 15 Mbit/s each)
    fn carrier_packets(cc: u8) -> Vec<[u8; 188]> {
        let mut v = vec![
            psi(0, 0x00, 7, &[0, 1, 0xE0, 0x30, 0, 2, 0xE0, 0x40]),
            psi(
                0x30,
                0x02,
                1,
                &[0xE0, 0x31, 0xF0, 0, 0x02, 0xE0, 0x31, 0xF0, 0],
            ),
            psi(
                0x40,
                0x02,
                2,
                &[0xE0, 0x41, 0xF0, 0, 0x02, 0xE0, 0x41, 0xF0, 0],
            ),
        ];
        for k in 0..10 {
            v.extend([
                es(0x31, cc.wrapping_add(k)),
                es(0x41, cc.wrapping_add(k)),
                es(0x1FFF, k),
            ]);
        }
        v
    }

    /// A tuner on 127.0.0.1 with carrier 1 running (a thread that pumps its tap as a mux
    /// thread does, every millisecond, until `stop`).
    struct Bench {
        addr: SocketAddr,
        group: SeriesGroup,
        stop: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    fn bench(max_viewers: u16, player_dir: Option<PathBuf>) -> Bench {
        bench_with_ring(max_viewers, player_dir, 256)
    }

    fn bench_with_ring(max_viewers: u16, player_dir: Option<PathBuf>, ring_packets: u32) -> Bench {
        let taps = Taps::default();
        let mut port = taps.port(CarrierId::new(1));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let s = stop.clone();
        std::thread::spawn(move || {
            let mut cc = 0u8;
            while !s.load(Ordering::Relaxed) {
                if port.poll() {
                    for p in carrier_packets(cc) {
                        port.feed(&p);
                    }
                    cc = cc.wrapping_add(1);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        let group = SeriesGroup::default();
        let plan = TunerPlan {
            bind: "127.0.0.1:0".parse().unwrap(),
            max_viewers,
            ring_packets,
            player_dir,
        };
        let list: ChannelsFn = Arc::new(|| {
            [(1, 1, "Alpha"), (1, 2, "Beta"), (2, 1, "Gamma")]
                .into_iter()
                .map(|(c, p, n)| Channel {
                    carrier: c,
                    program: p,
                    channel: Some(format!("20-{p}")),
                    name: Some(n.into()),
                    url: format!("/stream/{c}/{p}"),
                })
                .collect()
        });
        let addr = serve(&plan, taps, list, group.clone()).unwrap();
        Bench { addr, group, stop }
    }

    /// A request; the status line, the headers (lower-cased names) and the stream.
    fn get(addr: SocketAddr, path: &str) -> (String, Vec<(String, String)>, TcpStream) {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            s.read_exact(&mut b).unwrap();
            head.push(b[0]);
        }
        let head = String::from_utf8(head).unwrap();
        let mut lines = head.lines();
        let status = lines.next().unwrap().to_owned();
        let headers = lines
            .filter_map(|l| l.split_once(": "))
            .map(|(k, v)| (k.to_ascii_lowercase(), v.to_owned()))
            .collect();
        (status, headers, s)
    }

    fn header<'a>(h: &'a [(String, String)], k: &str) -> Option<&'a str> {
        h.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str())
    }

    fn body(h: &[(String, String)], mut s: TcpStream) -> Vec<u8> {
        let n: usize = header(h, "content-length").unwrap().parse().unwrap();
        let mut b = vec![0; n];
        s.read_exact(&mut b).unwrap();
        b
    }

    fn isolated(h: &[(String, String)]) {
        assert_eq!(header(h, "cross-origin-opener-policy"), Some("same-origin"));
        assert_eq!(
            header(h, "cross-origin-embedder-policy"),
            Some("require-corp")
        );
        assert_eq!(
            header(h, "cross-origin-resource-policy"),
            Some("same-origin")
        );
    }

    /// One chunk of a chunked body: its data (empty at the end).
    fn chunk(s: &mut TcpStream) -> Vec<u8> {
        let mut line = Vec::new();
        let mut b = [0u8; 1];
        while !line.ends_with(b"\r\n") {
            s.read_exact(&mut b).unwrap();
            line.push(b[0]);
        }
        let n = usize::from_str_radix(std::str::from_utf8(&line[..line.len() - 2]).unwrap(), 16)
            .unwrap();
        let mut data = vec![0; n + 2];
        s.read_exact(&mut data).unwrap();
        assert_eq!(&data[n..], b"\r\n");
        data.truncate(n);
        data
    }

    fn series(g: &SeriesGroup, name: &str, labels: &[(&str, &str)]) -> Option<u64> {
        g.series()
            .into_iter()
            .find(|s| {
                s.name == name
                    && labels
                        .iter()
                        .all(|(k, v)| s.labels.iter().any(|(a, b)| a == k && b == v))
            })
            .and_then(|s| s.value.get())
    }

    /// `GET /api/channels`: the contract's fields, one element per program.
    #[test]
    fn channels_as_json() {
        let b = bench(2, None);
        let (status, h, s) = get(b.addr, "/api/channels");
        assert_eq!(status, "HTTP/1.1 200 OK");
        assert_eq!(header(&h, "content-type"), Some("application/json"));
        isolated(&h);
        let v: serde_json::Value = serde_json::from_slice(&body(&h, s)).unwrap();
        assert_eq!(
            v[1],
            serde_json::json!({"carrier": 1, "program": 2, "channel": "20-2", "name": "Beta",
                               "url": "/stream/1/2"})
        );
        assert_eq!(v.as_array().unwrap().len(), 3);
    }

    /// A stream: chunked `video/mp2t`, each chunk whole packets, from the program's own PAT
    /// on; its PMT and video; no packet of the other program, no null.
    #[test]
    fn a_stream_is_whole_packets_of_its_program() {
        let b = bench(2, None);
        let (status, h, mut s) = get(b.addr, "/stream/1/2");
        assert_eq!(status, "HTTP/1.1 200 OK");
        assert_eq!(header(&h, "content-type"), Some("video/mp2t"));
        assert_eq!(header(&h, "transfer-encoding"), Some("chunked"));
        isolated(&h);
        let mut all = Vec::new();
        while all.len() < 30 * 188 {
            let c = chunk(&mut s);
            assert_eq!(c.len() % 188, 0, "a chunk of whole packets");
            all.extend(c);
        }
        let pids: Vec<u16> = all
            .chunks(188)
            .map(|p| {
                assert_eq!(p[0], 0x47);
                u16::from_be_bytes([p[1] & 0x1F, p[2]])
            })
            .collect();
        assert_eq!(pids[..3], [0x00, 0x40, 0x41]);
        assert!(
            pids.iter().all(|p| [0x00, 0x40, 0x41].contains(p)),
            "{pids:?}"
        );
        // the PAT lists program 2 alone
        assert_eq!(&all[13..17], &[0, 2, 0xE0, 0x40]);
        drop(s);
        let labels = [("carrier", "1"), ("program", "2")];
        // (the viewer's thread counts a write after it returns, so the client can have the
        // packets a moment before the count: wait for it)
        let t = Instant::now();
        while series(&b.group, "tuner_packets_sent_total", &labels).unwrap_or(0) < 30 {
            assert!(
                t.elapsed() < Duration::from_secs(5),
                "30 packets counted sent"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(series(&b.group, "tuner_packets_dropped_total", &labels).is_some());
    }

    /// Over `max_viewers`, 503 and counted; a viewer that leaves makes room. A program not on
    /// the air, or a carrier not running, is not served.
    #[test]
    fn the_viewer_limit() {
        let b = bench(1, None);
        let (status, h, mut first) = get(b.addr, "/stream/1/1");
        assert_eq!(status, "HTTP/1.1 200 OK");
        let _ = chunk(&mut first);
        assert_eq!(series(&b.group, "tuner_viewers", &[]), Some(1));
        let (status, h2, _) = get(b.addr, "/stream/1/2");
        assert_eq!(status, "HTTP/1.1 503 Service Unavailable");
        isolated(&h2);
        assert_eq!(series(&b.group, "tuner_refused_total", &[]), Some(1));
        drop((h, first));
        // the first viewer's thread sees its socket closed at its next write
        let t = Instant::now();
        loop {
            let (status, _, _) = get(b.addr, "/stream/1/2");
            if status == "HTTP/1.1 200 OK" {
                break;
            }
            assert!(t.elapsed() < Duration::from_secs(10), "no room made");
            std::thread::sleep(Duration::from_millis(50));
        }
        let (status, _, _) = get(b.addr, "/stream/1/9");
        assert_eq!(status, "HTTP/1.1 404 Not Found");
        let (status, _, _) = get(b.addr, "/stream/2/1");
        assert_eq!(
            status, "HTTP/1.1 503 Service Unavailable",
            "carrier 2 has no tap"
        );
    }

    /// A viewer that never reads does not hold the others back: its ring fills and drops, the
    /// other viewer goes on.
    #[test]
    fn a_slow_viewer_does_not_slow_the_others() {
        // The production ring (8192 packets, about half a second): with the bench's 256 the
        // reading viewer, too, dropped packets when the test thread was descheduled for a few
        // milliseconds on a loaded builder (nix flake check: 20 dropped). The stuck viewer fills
        // any ring, since the bench feeds faster than real time.
        let b = bench_with_ring(2, None, 8192);
        let (_, _, stuck) = get(b.addr, "/stream/1/1");
        // (a small receive window, so the socket's buffers hold little)
        rustix::net::sockopt::set_socket_recv_buffer_size(&stuck, 4096).unwrap();
        let (_, _, mut reader) = get(b.addr, "/stream/1/2");
        let mut n = 0;
        // (the stuck viewer's socket buffers fill, then its ring)
        let labels = [("carrier", "1"), ("program", "1")];
        let dropped = || series(&b.group, "tuner_packets_dropped_total", &labels).unwrap_or(0);
        let t = Instant::now();
        while dropped() == 0 {
            assert!(
                t.elapsed() < Duration::from_secs(20),
                "the stuck viewer's ring drops"
            );
            n += chunk(&mut reader).len() / 188;
        }
        // the reader got everything meanwhile: nothing dropped for it
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(1) {
            n += chunk(&mut reader).len() / 188;
        }
        assert!(n > 1000, "{n}");
        let theirs = [("carrier", "1"), ("program", "2")];
        assert_eq!(
            series(&b.group, "tuner_packets_dropped_total", &theirs),
            Some(0)
        );
        drop(stuck);
    }

    /// The player's files: `/` is index.html, content types, the isolation headers; no
    /// listing, no traversal, no link out of the directory; no directory: 404 with a word.
    #[test]
    fn the_player_files() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("player");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("index.html"), "<html>").unwrap();
        std::fs::write(root.join("player.js"), "x").unwrap();
        std::fs::write(root.join("decoder.wasm"), b"\0asm").unwrap();
        std::fs::write(d.path().join("secret"), "no").unwrap();
        std::os::unix::fs::symlink(d.path().join("secret"), root.join("out")).unwrap();
        let b = bench(1, Some(root));
        let fetch = |p: &str| {
            let (status, h, s) = get(b.addr, p);
            isolated(&h);
            let ct = header(&h, "content-type").unwrap().to_owned();
            (status, ct, body(&h, s))
        };
        let (status, ct, page) = fetch("/");
        assert_eq!(
            (status.as_str(), ct.as_str(), page.as_slice()),
            (
                "HTTP/1.1 200 OK",
                "text/html; charset=utf-8",
                b"<html>".as_slice()
            )
        );
        assert_eq!(fetch("/player.js?v=1").1, "text/javascript");
        assert_eq!(fetch("/decoder.wasm").1, "application/wasm");
        for bad in [
            "/sub",
            "/sub/",
            "/../secret",
            "/sub/../../secret",
            "/%2e%2e/secret",
            "/out",
            "//etc/passwd",
            "/nothing",
        ] {
            let (status, _, got) = fetch(bad);
            assert!(
                status.contains("404") || status.contains("400"),
                "{bad}: {status}"
            );
            assert_ne!(got, b"no", "{bad}");
        }
        let (status, _, _) = get(b.addr, "/../../etc/passwd");
        assert!(status.contains("400"));
        // POST: refused
        let mut s = TcpStream::connect(b.addr).unwrap();
        write!(s, "POST / HTTP/1.1\r\nConnection: close\r\n\r\n").unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        assert!(out.starts_with("HTTP/1.1 405"), "{out}");
        // no directory
        let b = bench(1, None);
        let (status, h, s) = get(b.addr, "/");
        assert_eq!(status, "HTTP/1.1 404 Not Found");
        isolated(&h);
        assert!(String::from_utf8(body(&h, s)).unwrap().contains("player"));
    }

    /// The listener answers as the control API does where that applies: errors in its JSON
    /// form with its codes, HEAD as a GET's head, a query refused where nothing takes one,
    /// 405 with `Allow`, a head over 8 KiB 431; a request line that is none is 400.
    #[test]
    fn answers_as_the_api_does() {
        let b = bench(1, None);
        let raw = |req: &str| {
            let mut s = TcpStream::connect(b.addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let req = req.replacen("\r\n", "\r\nConnection: close\r\n", 1);
            s.write_all(req.as_bytes()).unwrap();
            let mut out = Vec::new();
            let _ = s.read_to_end(&mut out);
            String::from_utf8_lossy(&out).into_owned()
        };
        let code = |out: &str| -> String {
            let body = out.split_once("\r\n\r\n").unwrap().1;
            let v: serde_json::Value = serde_json::from_str(body).unwrap();
            assert!(v["error"]["message"].is_string(), "{body}");
            v["error"]["code"].as_str().unwrap().to_owned()
        };
        // (the head without its Date, which may change between two answers)
        let undated = |out: &str| -> String {
            let head = out.split_once("\r\n\r\n").map_or(out, |(h, _)| h);
            head.lines()
                .filter(|l| !l.starts_with("Date:"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        // errors: the API's shape and codes
        let out = raw("GET /stream/1/9 HTTP/1.1\r\n\r\n");
        assert!(out.starts_with("HTTP/1.1 404"), "{out}");
        assert_eq!(code(&out), "not_found");
        let out = raw("GET /api/channels?x=1 HTTP/1.1\r\n\r\n");
        assert!(out.starts_with("HTTP/1.1 400"), "{out}");
        assert_eq!(code(&out), "bad_query");
        let out = raw("GET /stream/1/1?from=0 HTTP/1.1\r\n\r\n");
        assert_eq!(code(&out), "bad_query");
        let out = raw("DELETE /api/channels HTTP/1.1\r\n\r\n");
        assert!(out.starts_with("HTTP/1.1 405"), "{out}");
        assert!(out.contains("\r\nAllow: GET, HEAD\r\n"), "{out}");
        assert_eq!(code(&out), "method");
        let out = raw(&format!(
            "GET / HTTP/1.1\r\nX: {}\r\n\r\n",
            "a".repeat(9000)
        ));
        assert!(out.starts_with("HTTP/1.1 431"), "{out}");
        assert_eq!(code(&out), "too_large");
        let out = raw("nonsense\r\n\r\n");
        assert!(out.starts_with("HTTP/1.1 400"), "{out}");
        // HEAD: GET's head, no body; a stream's takes no viewer
        let got = raw("GET /api/channels HTTP/1.1\r\n\r\n");
        let head = raw("HEAD /api/channels HTTP/1.1\r\n\r\n");
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(head.ends_with("\r\n\r\n"), "{head}");
        assert_eq!(undated(&head), undated(&got));
        let head = raw("HEAD /stream/1/1 HTTP/1.1\r\n\r\n");
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(head.contains("Content-Type: video/mp2t"), "{head}");
        assert!(head.ends_with("\r\n\r\n"), "{head}");
        assert_eq!(series(&b.group, "tuner_refused_total", &[]), Some(0));
        let (status, _, _) = get(b.addr, "/stream/1/1");
        assert_eq!(status, "HTTP/1.1 200 OK", "the HEAD held no viewer");
        let head = raw("HEAD /stream/1/9 HTTP/1.1\r\n\r\n");
        assert!(
            head.starts_with("HTTP/1.1 404") && head.ends_with("\r\n\r\n"),
            "{head}"
        );
    }
}
