//! The HTTP servers' answers, pinned (CLAUDE.md rule 15: a rewrite is a refactor, and is
//! proven as one).
//!
//! A fixed set of requests, every route of the control API and of the virtual tuner and their
//! error paths, is sent over TCP to servers of fixed content (a registry with a stand-in for
//! each handler, a tuner with a carrier pumped as a mux thread does). Each answer's status
//! line, the headers that matter and the body are compared with those the servers gave when
//! the file `testdata/http_answers.json` was captured.
//!
//! `TB_HTTP_CAPTURE=1` writes the file anew from the servers as they are; the file of the
//! commit that captured it is the hand-rolled servers' (control.rs and tuner.rs before hyper).
//!
//! Since 2026-12-07 the server has one listener: the requests captured from the guide's own
//! listener are no longer sent ([`one_listener`]), and those captured from the tuner's are
//! sent to the control API, which serves the same routes with the same handler. Every request
//! gives the API's token (SPEC §13.1), read from a token file in the server's own directory,
//! so each is answered as it was captured; what a request without it is answered is
//! `control::tests`' (`a_route_that_needs_the_token_is_refused_without_it`,
//! `the_open_routes_answer_without_a_token`).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::control::{Call, Registry};

/// The headers compared (lower case). `Date` and the like are not.
const HEADERS: &[&str] = &[
    "content-type",
    "content-length",
    "transfer-encoding",
    "connection",
    "etag",
    "allow",
    "location",
    "content-security-policy",
    "x-content-type-options",
    "referrer-policy",
    "cache-control",
    "cross-origin-opener-policy",
    "cross-origin-embedder-policy",
    "cross-origin-resource-policy",
];

/// A body longer than this is compared by its length and hash.
const WHOLE: usize = 4096;

/// Which listener a request was captured from (both are the control API's now).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum To {
    Control,
    Tuner,
}

impl To {
    fn name(self) -> &'static str {
        match self {
            To::Control => "control",
            To::Tuner => "tuner",
        }
    }
}

/// The server under test.
pub(crate) struct Servers {
    pub control: SocketAddr,
    /// Stops the carrier's pump.
    pub stop: Arc<AtomicBool>,
    /// The UI's and the player's files (kept while the servers run).
    pub _dirs: tempfile::TempDir,
}

impl Drop for Servers {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// A lineup of the stand-in.
const LINEUP: &str = "[[carrier]]\nid = 1\n";

/// The registry of the control API under test: a stand-in for every handler, each answer
/// fixed, and viewing of `taps` with the player's files from `player`.
pub(crate) fn registry(ui: PathBuf, player: PathBuf, taps: crate::tuner::Taps) -> Registry {
    use crate::alarms::{Condition, Operator, Severity};
    let mut r = Registry::default();
    r.counter(
        "ts_packets_total",
        vec![("carrier", "1".into()), ("class", "null".into())],
    )
    .add(5);
    r.gauge("program_source", vec![("program", "2".into())])
        .set(3);
    r.add_doc(
        "passthrough",
        Arc::new(|| serde_json::json!({"programs": []})),
    );
    r.degraded("an experiment is set for e1");
    r.set_config(Arc::new(
        || serde_json::json!({"carriers": [], "reload": {}}),
    ));
    r.set_reload(Arc::new(|dry| {
        let mut rep = crate::reload::Report::no_file(0);
        rep.result = if dry {
            crate::reload::Outcome::Planned
        } else {
            rep.id = Some(7);
            crate::reload::Outcome::Started
        };
        Ok(rep)
    }));
    r.set_status(crate::reload::SharedStatus::default());
    for path in [
        "/api/program/{id}/source",
        "/api/modulator/pause",
        "/api/modulator/resume",
        "/api/modulator/writes/resume",
        "/api/gpu/calibrate",
    ] {
        r.add_action(
            path,
            Arc::new(move |c: &Call<'_>| {
                let body = if path == "/api/program/{id}/source" {
                    format!(
                        "{}\n",
                        serde_json::json!({"program": c.id, "query": c.query})
                    )
                } else {
                    format!("{path}: {}\n", c.query)
                };
                ("200 OK", body)
            }),
        );
    }
    r.set_lineup(Arc::new(std::sync::Mutex::new(crate::reload::LineupNow {
        file: Some("/lineup.toml".into()),
        text: LINEUP.to_owned(),
        host: String::new(),
        unsaved: None,
    })));
    r.set_lineup_write(Arc::new(|q: crate::lineup::Request| {
        Ok(crate::lineup::Answer {
            status: "200 OK",
            content_type: "application/json",
            body: format!(
                "{}\n",
                serde_json::json!({
                    "method": format!("{:?}", q.method),
                    "path": q.path,
                    "body": String::from_utf8_lossy(&q.body),
                    "toml": q.toml,
                    "guessed": q.guessed,
                    "json_patch": q.json_patch,
                    "if_match": q.if_match,
                    "dry": q.dry,
                })
            ),
            etag: Some("\"e1\"".into()),
            location: None,
        })
    }));
    let op = Operator::default();
    let cond = |key: &str| Condition {
        key: key.into(),
        severity: Severity::Major,
        origin: "program",
        title: "t".into(),
        detail: "d".into(),
    };
    op.sync_at(&[cond("source:a/b"), cond("gpu")], 1);
    r.set_operator(op);
    let live = crate::watch::Live::default();
    live.set_body("{\"carriers\":[]}".into());
    r.set_live(live);
    r.set_ui(Some(ui));
    r.add_page(
        "/guide.xml",
        crate::xmltv::CONTENT_TYPE,
        Arc::new(|| Some("<tv/>\n".into())),
    );
    let plan = crate::config::TunerPlan {
        max_viewers: 2,
        ring_packets: 8192,
        player_dir: Some(player),
    };
    r.set_viewing(Arc::new(crate::tuner::Tuner::new(
        taps,
        Arc::new(move || plan.clone()),
        channels(),
        crate::control::SeriesGroup::default(),
    )));
    r
}

/// The UI's and the player's files under `d`.
pub(crate) fn files(d: &std::path::Path) -> (PathBuf, PathBuf) {
    let ui = d.join("ui");
    std::fs::create_dir_all(ui.join("sub")).unwrap();
    std::fs::write(ui.join("index.html"), "<html>ui</html>\n").unwrap();
    std::fs::write(ui.join("main.js"), "export {};\n").unwrap();
    std::fs::write(ui.join("blob.png"), [0xff, 0xfe, 0x00]).unwrap();
    let player = d.join("player");
    std::fs::create_dir_all(player.join("sub")).unwrap();
    std::fs::write(player.join("index.html"), "<html>player</html>\n").unwrap();
    std::fs::write(player.join("player.js"), "import {};\n").unwrap();
    std::fs::write(player.join("tb_player.wasm"), b"\0asm\x01\0\0\0").unwrap();
    std::fs::write(d.join("secret"), "no").unwrap();
    std::os::unix::fs::symlink(d.join("secret"), ui.join("out")).unwrap();
    std::os::unix::fs::symlink(d.join("secret"), player.join("out")).unwrap();
    (ui, player)
}

/// The programs the tuner lists.
pub(crate) fn channels() -> crate::tuner::ChannelsFn {
    Arc::new(|| {
        [
            ("alpha", 1, 1, "Alpha"),
            ("beta", 1, 2, "Beta"),
            ("gamma", 2, 1, "Gamma"),
        ]
        .into_iter()
        .map(|(id, c, p, n)| crate::tuner::Channel {
            id: id.into(),
            carrier: c,
            number: p,
            virtual_channel: format!("20.{p}"),
            short_name: n.into(),
            url: crate::tuner::stream_url(id),
        })
        .collect()
    })
}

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

/// A turn of carrier 1's packets (programs 1 and 2), with continuity counters from `cc`.
pub(crate) fn turn(cc: u8) -> Vec<[u8; 188]> {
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
        v.extend([es(0x31, cc.wrapping_add(k)), es(0x41, cc.wrapping_add(k))]);
    }
    v
}

/// Carrier 1's tap, pumped every millisecond as a mux thread does ([`turn`]), until `stop`.
pub(crate) fn pumped(taps: &crate::tuner::Taps, stop: &Arc<AtomicBool>) {
    let mut port = taps.port(crate::ids::CarrierId::new(1));
    let s = stop.clone();
    std::thread::spawn(move || {
        let mut cc = 0u8;
        while !s.load(Ordering::Relaxed) {
            if port.poll() {
                for p in turn(cc) {
                    port.feed(&p);
                }
                cc = cc.wrapping_add(1);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    });
}

/// The server as it is built now.
fn servers() -> Servers {
    let dirs = tempfile::tempdir().unwrap();
    let (ui, player) = files(dirs.path());
    let taps = crate::tuner::Taps::default();
    let stop = Arc::new(AtomicBool::new(false));
    pumped(&taps, &stop);
    let mut reg = registry(ui, player, taps);
    let file = dirs.path().join("api-token");
    std::fs::write(&file, format!("{}\n", crate::control::testing::TOKEN)).unwrap();
    reg.set_auth(crate::control::Auth {
        token: crate::token::load_or_make(&file).unwrap(),
        file,
    });
    let control = bound(crate::control::serve(free(), Arc::new(reg)).unwrap());
    Servers {
        control,
        stop,
        _dirs: dirs,
    }
}

/// An address of 127.0.0.1 free now.
pub(crate) fn free() -> SocketAddr {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

/// The address a listener of the control API serves, kept serving for the test's life.
fn bound(s: crate::control::Serving) -> SocketAddr {
    let a = s.addr();
    std::mem::forget(s);
    a
}

/// The requests: to which listener, and the request's bytes (`{big-head}` and `{big-body}`
/// are made at run time). Every request asks the server to close the connection after its
/// answer (the hand-rolled servers closed it after every answer; hyper's keeps it open
/// unless asked).
pub(crate) const REQUESTS: &[(To, &str)] = &[
    // health, metrics, state, config, the document
    (To::Control, "GET /healthz"),
    (To::Control, "HEAD /healthz"),
    (To::Control, "GET /healthz?cache=1"),
    (To::Control, "DELETE /healthz"),
    (To::Control, "GET /api/metrics"),
    (To::Control, "GET /api/metrics?x=1"),
    (To::Control, "GET /api/state"),
    (To::Control, "HEAD /api/state"),
    (To::Control, "GET /api/state\r\nIf-None-Match: *"),
    (To::Control, "GET /api/state\r\nIf-None-Match: \"nope\""),
    (To::Control, "GET /api/config"),
    (To::Control, "GET /api/openapi.json"),
    // reloads
    (To::Control, "POST /api/reload"),
    (To::Control, "POST /api/reload?dry_run=1"),
    (To::Control, "POST /api/reload?dry_run=2"),
    (To::Control, "POST /api/reload?dry_run=1&dry_run=1"),
    (To::Control, "POST /api/reload?x"),
    (To::Control, "GET /api/reload"),
    (To::Control, "GET /api/reloads"),
    (To::Control, "GET /api/reloads/5"),
    (To::Control, "GET /api/reloads/x"),
    // actions, and the cross-origin refusal
    (To::Control, "POST /api/program/news/source?force=slate"),
    (To::Control, "POST /api/program/news/source?force=bogus"),
    (
        To::Control,
        "POST /api/program/news/source?force=slate\r\nOrigin: http://evil.example",
    ),
    (
        To::Control,
        "POST /api/program/news/source?force=slate\r\nSec-Fetch-Site: cross-site",
    ),
    (
        To::Control,
        "POST /api/program/news/source?force=slate\r\nOrigin: http://127.0.0.1\r\nSec-Fetch-Site: same-origin",
    ),
    (
        To::Control,
        "POST /api/program/news/source?force=slate\r\nOrigin: null",
    ),
    (To::Control, "POST /api/modulator/pause?minutes=5"),
    (To::Control, "POST /api/modulator/resume"),
    (To::Control, "POST /api/modulator/writes/resume"),
    (To::Control, "POST /api/gpu/calibrate"),
    (To::Control, "GET /api/gpu/calibrate"),
    // the operator's view
    (To::Control, "GET /api/live"),
    (To::Control, "GET /api/live\r\nIf-None-Match: *"),
    (To::Control, "GET /api/alarms"),
    (To::Control, "POST /api/alarms/ack?through=x"),
    (To::Control, "POST /api/alarms/ack?through=0"),
    (To::Control, "POST /api/alarms/nothing/ack"),
    (To::Control, "POST /api/alarms/gpu/ack?seq=x"),
    (To::Control, "GET /api/events?since=0"),
    (To::Control, "GET /api/events?since=-1"),
    (To::Control, "GET /api/events?after=1"),
    (To::Control, "GET /api/modulator"),
    // the guide, and the UI
    (To::Control, "GET /guide.xml"),
    (To::Control, "GET /guide.xml?x=1"),
    (To::Control, "HEAD /guide.xml"),
    (To::Control, "GET /"),
    (To::Control, "GET /ui"),
    (To::Control, "GET /ui/"),
    (To::Control, "GET /ui/?v=2"),
    (To::Control, "GET /ui/main.js"),
    (To::Control, "HEAD /ui/main.js"),
    (To::Control, "GET /ui/sub"),
    (To::Control, "GET /ui/%2e%2e/secret"),
    (To::Control, "GET /ui/../secret"),
    (To::Control, "GET /ui/out"),
    (To::Control, "GET /ui/nothing"),
    (To::Control, "GET /ui/blob.png"),
    (To::Control, "POST /ui/main.js"),
    // the lineup
    (To::Control, "GET /api/lineup"),
    (To::Control, "GET /api/lineup?format=toml"),
    (To::Control, "GET /api/lineup?format=json"),
    (To::Control, "GET /api/lineup.toml"),
    (To::Control, "GET /api/lineup\r\nIf-None-Match: *"),
    (To::Control, "GET /api/lineup/carrier"),
    (To::Control, "GET /api/lineup/carrier/1"),
    (To::Control, "GET /api/lineup/carrier/9"),
    (To::Control, "GET /api/lineup/a%2Fb?resolved=1"),
    (
        To::Control,
        "PUT /api/lineup?dry_run=1\r\nContent-Type: application/json\r\nIf-Match: \"e0\"\r\nContent-Length: 12\r\n\r\n{\"carrier\":[",
    ),
    (
        To::Control,
        "PUT /api/lineup\r\nContent-Type: application/toml\r\nContent-Length: 15\r\n\r\n[[carrier]]\nid=1",
    ),
    (
        To::Control,
        "PUT /api/lineup/carrier/1\r\nContent-Type: application/toml\r\nContent-Length: 2\r\n\r\n{}",
    ),
    (
        To::Control,
        "PATCH /api/lineup\r\nContent-Type: application/merge-patch+json\r\nContent-Length: 2\r\n\r\n{}",
    ),
    (
        To::Control,
        "PATCH /api/lineup\r\nContent-Type: application/json-patch+json\r\nContent-Length: 2\r\n\r\n[]",
    ),
    (
        To::Control,
        "PATCH /api/lineup/carrier/1\r\nContent-Type: application/json-patch+json\r\nContent-Length: 2\r\n\r\n[]",
    ),
    (
        To::Control,
        "PUT /api/lineup\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\r\n{}",
    ),
    (
        To::Control,
        "POST /api/lineup/carrier\r\nContent-Length: 9\r\n\r\n{\"id\": 2}",
    ),
    (
        To::Control,
        "POST /api/lineup/carrier\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: 9\r\n\r\n{\"id\": 2}",
    ),
    (To::Control, "DELETE /api/lineup/carrier/1"),
    (
        To::Control,
        "DELETE /api/lineup/carrier/1/program/2?dry_run=true",
    ),
    (To::Control, "DELETE /api/lineup/carrier/1?force=1"),
    (To::Control, "OPTIONS /api/lineup"),
    (
        To::Control,
        "PUT /api/lineup\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n",
    ),
    (To::Control, "PUT /api/lineup\r\nContent-Length: abc"),
    (To::Control, "{raw}nonsense"),
    // the limits, and requests that are not right
    (To::Control, "GET /nothing"),
    (To::Control, "GET /healthz\r\n{big-head}"),
    (
        To::Control,
        "PUT /api/lineup\r\nContent-Length: 1048586\r\n\r\n{big-body}",
    ),
    (
        To::Control,
        "PUT /api/lineup\r\nContent-Length: 1048576\r\nContent-Type: application/json\r\n\r\n{max-body}",
    ),
    // the virtual tuner
    (To::Tuner, "GET /api/channels"),
    (To::Tuner, "HEAD /api/channels"),
    (To::Tuner, "GET /api/channels?x=1"),
    (To::Tuner, "DELETE /api/channels"),
    (To::Tuner, "POST /"),
    (To::Tuner, "GET /"),
    (To::Tuner, "GET /player.js?v=1"),
    (To::Tuner, "GET /tb_player.wasm"),
    (To::Tuner, "HEAD /player.js"),
    (To::Tuner, "GET /sub"),
    (To::Tuner, "GET /sub/"),
    (To::Tuner, "GET /../secret"),
    (To::Tuner, "GET /%2e%2e/secret"),
    (To::Tuner, "GET /out"),
    (To::Tuner, "GET /nothing"),
    (To::Tuner, "GET /stream/1/9"),
    (To::Tuner, "GET /stream/x/1"),
    (To::Tuner, "GET /stream/1/1?from=0"),
    (To::Tuner, "HEAD /stream/1/1"),
    (To::Tuner, "HEAD /stream/1/9"),
    (To::Tuner, "GET /stream/2/1"),
    (To::Tuner, "GET /stream/1/2"),
    (To::Tuner, "GET /\r\n{big-head}"),
    (To::Tuner, "{raw}nonsense"),
];

/// One answer as compared.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Got {
    /// The listener and the request's first line.
    pub request: String,
    /// The status line (empty: none came).
    pub status: String,
    /// The headers of [`HEADERS`] that came, names in lower case, in that order.
    pub headers: Vec<(String, String)>,
    /// The body, or `{len} bytes, etag {etag}` when it is longer than [`WHOLE`]; a stream's
    /// is what its first chunk was.
    pub body: String,
}

/// The bytes of a request (`{raw}`: these bytes, and the head's end).
fn bytes(req: &str) -> Vec<u8> {
    if let Some(raw) = req.strip_prefix("{raw}") {
        return format!("{raw}\r\n\r\n").into_bytes();
    }
    let (head, body) = match req.split_once("\r\n\r\n") {
        Some((h, b)) => (h.to_owned(), b.to_owned()),
        None => (req.to_owned(), String::new()),
    };
    let mut out = head.replace("{big-head}", &format!("X-Big: {}", "y".repeat(9000)));
    let (first, rest) = out.split_once("\r\n").unwrap_or((out.as_str(), ""));
    let mut h = format!("{first} HTTP/1.1\r\nHost: 127.0.0.1\r\n");
    h.push_str("Connection: close\r\n");
    h.push_str(crate::control::testing::HEADER);
    h.push_str("\r\n");
    if !rest.is_empty() {
        h.push_str(rest);
        h.push_str("\r\n");
    }
    h.push_str("\r\n");
    out = h;
    let mut b = out.into_bytes();
    match body.as_str() {
        "{big-body}" => b.extend(std::iter::repeat_n(b'x', 1_048_586)),
        "{max-body}" => {
            let mut m = b"\"".to_vec();
            m.extend(std::iter::repeat_n(b'x', 1_048_574));
            m.push(b'"');
            b.extend(m);
        }
        _ => b.extend(body.as_bytes()),
    }
    b
}

/// Sends `req` to `addr`; the answer as compared.
fn ask(to: To, addr: SocketAddr, req: &str) -> Got {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let b = bytes(req);
    // (a server that answers before it has read all may close: what it did not read is lost)
    let _ = s.write_all(&b);
    let mut raw = Vec::new();
    let first = req.split("\r\n").next().unwrap_or("").to_owned();
    let mut buf = [0u8; 65536];
    let stream = first.starts_with("GET /stream/");
    loop {
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(_) => break,
        }
        // (a stream: its head and its first chunk)
        if stream && let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = &raw[at + 4..];
            if let Some(eol) = rest.windows(2).position(|w| w == b"\r\n") {
                let n = std::str::from_utf8(&rest[..eol])
                    .ok()
                    .and_then(|x| usize::from_str_radix(x, 16).ok());
                if n.is_some_and(|n| rest.len() >= eol + 2 + n + 2) {
                    break;
                }
            }
            if !raw.starts_with(b"HTTP/1.1 200") {
                // (not a stream: read to the end)
                continue;
            }
        }
    }
    parse(&format!("{} {first}", to.name()), &raw, stream)
}

/// An answer as compared, from its bytes.
fn parse(request: &str, raw: &[u8], stream: bool) -> Got {
    let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Got {
            request: request.to_owned(),
            status: String::from_utf8_lossy(raw).into_owned(),
            headers: vec![],
            body: String::new(),
        };
    };
    let head = String::from_utf8_lossy(&raw[..at]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap_or("").to_owned();
    let all: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    let headers = HEADERS
        .iter()
        .filter_map(|h| {
            all.iter()
                .find(|(k, _)| k == h)
                .map(|(k, v)| (k.clone(), v.clone()))
        })
        .collect();
    let rest = &raw[at + 4..];
    let body = if stream && status.starts_with("HTTP/1.1 200") {
        // the first chunk: whole packets, from the program's PAT
        let eol = rest.windows(2).position(|w| w == b"\r\n").unwrap();
        let n = usize::from_str_radix(std::str::from_utf8(&rest[..eol]).unwrap(), 16).unwrap();
        let data = &rest[eol + 2..eol + 2 + n];
        let pids: Vec<u16> = data
            .chunks(188)
            .map(|p| u16::from_be_bytes([p[1] & 0x1F, p[2]]))
            .collect();
        format!(
            "first chunk: whole packets: {}, sync bytes: {}, the first PID {:#x}",
            n > 0 && n.is_multiple_of(188),
            data.chunks(188).all(|p| p[0] == 0x47),
            pids.first().copied().unwrap_or(0xFFFF)
        )
    } else if rest.len() > WHOLE {
        format!(
            "{} bytes, etag {}",
            rest.len(),
            crate::config::source::etag(&String::from_utf8_lossy(rest))
        )
    } else {
        String::from_utf8_lossy(rest).into_owned()
    };
    Got {
        request: request.to_owned(),
        status,
        headers,
        body,
    }
}

/// Every request of [`REQUESTS`], answered by `s`.
pub(crate) fn answers(s: &Servers) -> Vec<Got> {
    REQUESTS
        .iter()
        .map(|(to, req)| {
            let mut g = ask(*to, s.control, &moved(*to, req));
            g.request = format!("{} {}", to.name(), req.split("\r\n").next().unwrap_or(""));
            g
        })
        .collect()
}

/// `req` as it is sent now: the tuner's player files moved under `/player` (2026-12-06, one
/// origin: the tuner's routes are the control API's, where `/` is the web UI's).
fn moved(to: To, req: &str) -> String {
    let Some((method, rest)) = req.split_once(' ') else {
        return req.to_owned();
    };
    if let Some(r) = rest.strip_prefix("/stream/") {
        return format!("{method} /stream/{}", by_id(r));
    }
    if to != To::Tuner || rest.starts_with("/api/") {
        return req.to_owned();
    }
    format!("{method} /player{rest}")
}

/// A stream's path as it was captured, `{carrier}/{program_number}…`, as it is now, the
/// program's id (2026-12-06, stream URLs by identity): the programs of [`channels`], and
/// `nine` for the program 9 no carrier has. A path that is no program's (`x/1`) is kept.
fn by_id(rest: &str) -> String {
    let (place, q) = rest.split_at(rest.find('?').unwrap_or(rest.len()));
    let id = match place {
        "1/1" => "alpha",
        "1/2" => "beta",
        "2/1" => "gamma",
        "1/9" => "nine",
        other => other,
    };
    format!("{id}{q}")
}

/// The answer `w` as the server gives it now: the requests give `Host: 127.0.0.1` where they
/// gave `Host: t`, so an answer that quotes the request's own origins (the cross-origin
/// refusal, `control::cross_origin`, which names `http://` and `https://` and the `Host`) says
/// `127.0.0.1`.
fn addressed(mut w: Got) -> Got {
    if w.body.contains("(http://t or https://t)") {
        w.body = w.body.replace(
            "(http://t or https://t)",
            "(http://127.0.0.1 or https://127.0.0.1)",
        );
        let n = w.body.len().to_string();
        set(&mut w, "content-length", Some(&n));
    }
    w
}

/// The answer `w` (as [`one_origin`] has it) as the server gives it since streams are named
/// by their program's id (SPEC §13.6), not by carrier and program number. Every difference,
/// and why:
///
/// - `GET /api/channels` is the new shape: the program's `id`, `number` (was `program`),
///   `virtual_channel` written `major.minor` as the lineup writes it (was `channel`,
///   `major-minor`), `short_name` (was `name`), and `url` `/stream/{id}`;
/// - a stream of no program on the air names the id asked;
/// - `/stream/x/1`, two segments, is no route now (404 `not_found`, the router's words);
/// - the route in the query's refusal is `/stream/{program}`.
fn by_identity(to: To, req: &str, mut w: Got) -> Got {
    if to != To::Tuner {
        return w;
    }
    let error = |w: &mut Got, code: &str, message: &str| {
        let body = format!(
            "{}\n",
            serde_json::json!({ "error": { "code": code, "message": message } })
        );
        let n = body.len().to_string();
        set(w, "content-length", Some(&n));
        w.body = if req.starts_with("HEAD ") {
            String::new()
        } else {
            body
        };
    };
    match req {
        "GET /api/channels" | "HEAD /api/channels" => {
            let body = serde_json::to_string(&channels()()).unwrap();
            let n = body.len().to_string();
            set(&mut w, "content-length", Some(&n));
            if req.starts_with("GET ") {
                w.body = body;
            }
        }
        "GET /stream/1/9" | "HEAD /stream/1/9" => error(
            &mut w,
            "not_found",
            "no program \"nine\" on the air (GET /api/channels lists them)",
        ),
        "GET /stream/x/1" => error(&mut w, "not_found", "GET /stream/x/1: not found"),
        "GET /stream/1/1?from=0" => error(
            &mut w,
            "bad_query",
            "?from=0: no parameter \"from\": GET /stream/{program} takes no query",
        ),
        _ => {}
    }
    w
}

fn golden() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/testdata/http_answers.json")
}

/// The answers as captured.
pub(crate) fn captured() -> Vec<Got> {
    serde_json::from_str(&std::fs::read_to_string(golden()).unwrap()).unwrap()
}

/// The answers captured that are still asked: not those of the guide's own listener
/// (`[control] guide_bind`, gone 2026-12-07 with every listener but the control API's, which
/// serves `GET /guide.xml` and is asked it above).
fn one_listener(captured: Vec<Got>) -> Vec<Got> {
    captured
        .into_iter()
        .filter(|w| !w.request.starts_with("guide "))
        .collect()
}

/// The answer captured from the hand-rolled servers, `w`, as the server on hyper gives it to
/// `req` (an entry of [`REQUESTS`]): every difference the move to hyper makes on purpose, and
/// why. Nothing else may differ.
fn intended(req: &str, mut w: Got) -> Got {
    let set = |w: &mut Got, h: &str, v: Option<&str>| {
        w.headers.retain(|(k, _)| k != h);
        if let Some(v) = v {
            w.headers.push((h.to_owned(), v.to_owned()));
        }
        w.headers
            .sort_by_key(|(k, _)| HEADERS.iter().position(|x| x == k));
    };
    // A 304 has no Content-Length: hyper sends none (RFC 9110 §15.4.5: it is the length the
    // 200 would have, so 0 was wrong).
    if w.status.starts_with("HTTP/1.1 304") {
        set(&mut w, "content-length", None);
    }
    match req {
        // A chunked body is read (the hand-rolled server ignored Transfer-Encoding: the
        // handler had an empty body).
        r if r.contains("Transfer-Encoding: chunked") => {
            w.body = w.body.replace("\"body\":\"\"", "\"body\":\"{}\"");
            set(&mut w, "content-length", Some("115"));
        }
        // A request hyper cannot parse (a Content-Length that is no number, a request line
        // that is not one) is hyper's own 400, with no body.
        r if r.contains("Content-Length: abc") || r == "{raw}nonsense" => {
            w.status = "HTTP/1.1 400 Bad Request".to_owned();
            w.body = String::new();
            w.headers.retain(|(k, _)| k == "connection");
            set(&mut w, "content-length", Some("0"));
        }
        // A stream's HEAD has no Transfer-Encoding: hyper sends none with a HEAD's answer
        // (RFC 9110 §9.3.2 lets a server leave out what it would send only with the content).
        "HEAD /stream/1/1" => set(&mut w, "transfer-encoding", None),
        // The tuner's 431 is the listener's, the control API's JSON error with its newline.
        "GET /\r\n{big-head}" => {
            w.body.push('\n');
            set(&mut w, "content-length", Some("76"));
        }
        _ => {}
    }
    w
}

/// The answer `w` of the server on hyper as one origin gives it (the commit after the move):
/// viewing's routes are the control API's (SPEC §13.6), and the tuner's listener is the
/// viewing listener, which serves them alone. Every difference, and why:
///
/// - the player's files are under `/player/` (the request is [`moved`]; its messages name
///   the path asked), with the player's CSP (its WebAssembly, its worker, framed by its own
///   origin only, as the web UI's viewer frames it), nosniff and no referrer;
/// - no `Cross-Origin-Opener-Policy`, `-Embedder-Policy` or `-Resource-Policy`: the player
///   is single-threaded and needs no cross-origin isolation, and the UI's viewer frames it;
/// - an error is the control API's own: its JSON with a newline, no `Cache-Control`, and the
///   API's words for a query not taken and a method not taken (the codes are the same);
/// - `/player/sub/` (an empty segment) is 404 as no route, where `/sub/` was 400 as a file
///   refused;
/// - the OpenAPI document has viewing's routes.
fn one_origin(to: To, req: &str, mut w: Got) -> Got {
    if req == "GET /api/openapi.json" {
        w.body = String::new();
        set(&mut w, "content-length", None);
        return w;
    }
    if to != To::Tuner {
        return w;
    }
    w.headers.retain(|(k, _)| !k.starts_with("cross-origin-"));
    let error = !w.status.contains(" 2");
    let path = req
        .split(' ')
        .nth(1)
        .unwrap_or("")
        .split("\r\n")
        .next()
        .unwrap_or("");
    let file = !path.starts_with("/api/") && !path.starts_with("/stream/") && !req.starts_with("{");
    if error {
        w.headers.retain(|(k, _)| k != "cache-control");
        let at = |m: &str| m.to_owned();
        let message = match req {
            "GET /api/channels?x=1" => Some(at(
                "?x=1: no parameter \\\"x\\\": GET /api/channels takes no query",
            )),
            "GET /stream/1/1?from=0" => Some(at(
                "?from=0: no parameter \\\"from\\\": GET /stream/{carrier}/{program} takes no query",
            )),
            "DELETE /api/channels" => Some(at("DELETE /api/channels: this path takes GET, HEAD")),
            "POST /" => Some(at("POST /player/: this path takes GET, HEAD")),
            _ => None,
        };
        if let Some(m) = message {
            let (code_part, _) = w.body.split_once("\"message\":").unwrap();
            w.body = format!("{code_part}\"message\":\"{m}\"}}}}");
        } else if file {
            w.body = w
                .body
                .replacen(&format!("\"{path}: "), &format!("\"/player{path}: "), 1);
        }
        if req == "GET /sub/" {
            w.status = "HTTP/1.1 404 Not Found".to_owned();
            w.body =
                "{\"error\":{\"code\":\"not_found\",\"message\":\"GET /player/sub/: not found\"}}"
                    .to_owned();
        }
        if !w.body.ends_with('\n') && !w.body.is_empty() {
            w.body.push('\n');
        }
        // (a HEAD has no body: its length is the GET's, which gained the newline)
        if req.starts_with("HEAD ") {
            let n: usize = w
                .headers
                .iter()
                .find(|(k, _)| k == "content-length")
                .and_then(|(_, v)| v.parse().ok())
                .unwrap_or(0);
            set(&mut w, "content-length", Some(&(n + 1).to_string()));
        } else {
            let n = w.body.len().to_string();
            set(&mut w, "content-length", Some(&n));
        }
    }
    // (the player's answers; not the listener's 405 or 431, nor no route)
    if file && !matches!(req, "POST /" | "GET /sub/") && !req.contains("{big-head}") {
        set(
            &mut w,
            "content-security-policy",
            Some(crate::tuner::PLAYER_CSP),
        );
        set(&mut w, "x-content-type-options", Some("nosniff"));
        set(&mut w, "referrer-policy", Some("no-referrer"));
        set(&mut w, "cache-control", Some("no-cache"));
    }
    w
}

/// Sets header `h` of `w` to `v` (`None`: takes it out), in [`HEADERS`]' order.
fn set(w: &mut Got, h: &str, v: Option<&str>) {
    w.headers.retain(|(k, _)| k != h);
    if let Some(v) = v {
        w.headers.push((h.to_owned(), v.to_owned()));
    }
    w.headers
        .sort_by_key(|(k, _)| HEADERS.iter().position(|x| x == k));
}

/// What differs between `w` and `g`, in a line each.
fn describe(w: &Got, g: &Got) -> String {
    let mut out = vec![w.request.clone()];
    if w.status != g.status {
        out.push(format!("  status: {:?} -> {:?}", w.status, g.status));
    }
    for h in HEADERS {
        let f = |x: &Got| {
            x.headers
                .iter()
                .find(|(k, _)| k == h)
                .map(|(_, v)| v.clone())
        };
        if f(w) != f(g) {
            out.push(format!("  {h}: {:?} -> {:?}", f(w), f(g)));
        }
    }
    if w.body != g.body {
        out.push(format!("  body: {:?} -> {:?}", w.body, g.body));
    }
    out.join("\n")
}

/// Every answer is the one captured.
#[test]
fn the_answers_are_the_captured_ones() {
    let s = servers();
    let got = answers(&s);
    if std::env::var_os("TB_HTTP_CAPTURE").is_some() {
        std::fs::write(golden(), serde_json::to_string_pretty(&got).unwrap() + "\n").unwrap();
        return;
    }
    let want: Vec<Got> = one_listener(captured())
        .into_iter()
        .zip(REQUESTS)
        .map(|(w, (to, req))| {
            addressed(by_identity(
                *to,
                req,
                one_origin(*to, req, intended(req, w)),
            ))
        })
        .collect();
    assert_eq!(want.len(), got.len(), "the requests are the captured ones");
    let got: Vec<Got> = got
        .into_iter()
        .map(|g| {
            if g.request == "control GET /api/openapi.json" {
                // (the document itself is held to the routes by openapi_check)
                Got {
                    body: String::new(),
                    headers: g
                        .headers
                        .into_iter()
                        .filter(|(k, _)| k != "content-length")
                        .collect(),
                    ..g
                }
            } else {
                g
            }
        })
        .collect();
    let differ: Vec<String> = want
        .iter()
        .zip(&got)
        .filter(|(w, g)| w != g)
        .map(|(w, g)| describe(w, g))
        .collect();
    assert!(differ.is_empty(), "{}", differ.join("\n\n"));
}
