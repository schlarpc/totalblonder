//! Reloads of what is beside the signal path, on a running server (SPEC §13.4, class
//! *beside*): telemetry's exporters, the control API's listener, the state file. Each test starts the server's own binary in real time,
//! two carriers into files, reloads it with `totalblonder --reload` as an operator does, and
//! shows two things: the new setting is in effect and the old one is not; and the carriers'
//! streams across the reload have no fault (`tb-ts-verify` at S1 to S3 over each carrier's
//! whole file, no finding of the server's own self-check, no access unit dropped, no pacer
//! slot skipped).
//!
//! A real-time server needs an encoder that keeps up: `TB_RELOAD_TEST_GPU=hip` (or `cuda`)
//! encodes on a card, which each test takes for itself (`common::card`). On the reference
//! kernels (the default) the encoder is far slower than real time and the streams are not
//! clean with or without a reload, so there the carriers' part is not asserted and the test
//! says so. Not run by default: `cargo nextest run --release -p totalblonder --test
//! reload_beside --run-ignored ignored-only`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stderr,
    reason = "tests"
)]

mod common;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const RATE: u64 = 38_600_000;

/// A port that was free a moment ago, on the loopback address.
fn free_port() -> SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

/// Waits until `done` says so, at most `limit`.
fn wait_for(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let until = Instant::now() + limit;
    while Instant::now() < until {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    done()
}

/// One HTTP request to the control API: the status code and the body.
fn http(addr: SocketAddr, method: &str, path: &str) -> std::io::Result<(u16, String)> {
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    s.set_read_timeout(Some(Duration::from_secs(90)))?;
    write!(s, "{method} {path} HTTP/1.1\r\nHost: x\r\n\r\n")?;
    let mut out = String::new();
    s.read_to_string(&mut out)?;
    let status = out
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let body = out.split_once("\r\n\r\n").map_or("", |x| x.1).to_owned();
    Ok((status, body))
}

/// The plant of every test here: two carriers into files of `dir`, a 480i program each, and
/// `extra` (the sections under test).
fn plant(dir: &Path, gpu: &str, extra: &str) -> String {
    let program = |id: &str, n: u16| {
        format!(
            "[[carrier.program]]\nnumber = 1\nid = \"{id}\"\nshort_name = \"{}\"\n\
             virtual_channel = \"20.{n}\"\nsource_id = {n}\n\
             video = {{ format = \"480i\", max_kbps = 4000 }}\n\
             audio = [ {{ rate_kbps = 192 }} ]\n",
            id.to_uppercase()
        )
    };
    format!(
        "{extra}\n[tuning.gpu]\nkind = \"{gpu}\"\n\
         [[carrier]]\nid = 1\ndestination = \"file://{d}/carrier-1.ts\"\n{a}\
         [[carrier]]\nid = 2\ndestination = \"file://{d}/carrier-2.ts\"\n{b}",
        d = dir.display(),
        a = program("a", 1),
        b = program("b", 2),
    )
}

/// Where the test encodes (`TB_RELOAD_TEST_GPU`: "hip", "cuda", or "ref", the default), and
/// the card for the whole test when on one.
fn gpu() -> (String, Option<std::fs::File>) {
    let gpu = std::env::var("TB_RELOAD_TEST_GPU").unwrap_or_else(|_| "ref".into());
    let card = common::card(gpu != "ref");
    (gpu, card)
}

/// What `totalblonder --reload` gave: whether it succeeded, what it printed, how long it
/// took.
struct Reloaded {
    ok: bool,
    text: String,
    took: Duration,
}

/// A running server: the binary, in real time, its log in a file.
struct Server {
    child: Option<Child>,
    dir: PathBuf,
    config: PathBuf,
    gpu: String,
}

impl Server {
    /// Starts the server with `text` and waits until its control API at `control` says it
    /// is healthy (every thread started, the carriers running).
    fn start(dir: &Path, gpu: &str, text: &str, control: SocketAddr) -> Server {
        let config = dir.join("config.toml");
        std::fs::write(&config, text).unwrap();
        let log = std::fs::File::create(dir.join("server.log")).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_totalblonder"))
            .arg("--config")
            .arg(&config)
            // (a server a failed test leaves behind ends by itself)
            .args(["--duration", "240"])
            .env_remove("STATE_DIRECTORY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        let mut s = Server {
            child: Some(child),
            dir: dir.to_owned(),
            config,
            gpu: gpu.to_owned(),
        };
        let up = wait_for(Duration::from_secs(120), || {
            s.exited()
                || http(control, "GET", "/healthz").is_ok_and(|(c, b)| c == 200 && b == "ok\n")
        });
        assert!(
            up && !s.exited(),
            "the server did not start:\n{}",
            s.log_tail()
        );
        // (a few seconds of stream before anything is reloaded)
        std::thread::sleep(Duration::from_secs(3));
        s
    }

    fn exited(&mut self) -> bool {
        self.child
            .as_mut()
            .is_none_or(|c| c.try_wait().is_ok_and(|s| s.is_some()))
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("server.log")).unwrap_or_default()
    }

    /// The log's last lines, for a failure's message (on the reference kernels the log is
    /// mostly the encoder being late).
    fn log_tail(&self) -> String {
        let log = self.log();
        let lines: Vec<&str> = log
            .lines()
            .filter(|l| !l.contains("video tick") && !l.contains("dropped as late"))
            .collect();
        lines[lines.len().saturating_sub(60)..].join("\n")
    }

    /// Runs `totalblonder --config FILE --reload` (with `more` arguments) and returns what
    /// it gave.
    fn ask(&self, more: &[&str]) -> Reloaded {
        let t = Instant::now();
        let out = Command::new(env!("CARGO_BIN_EXE_totalblonder"))
            .arg("--config")
            .arg(&self.config)
            .arg("--reload")
            .args(more)
            .env_remove("STATE_DIRECTORY")
            .output()
            .unwrap();
        let r = Reloaded {
            ok: out.status.success(),
            text: format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
            took: t.elapsed(),
        };
        eprintln!("--reload {more:?} ({} ms): {}", r.took.as_millis(), r.text);
        r
    }

    /// Writes `text` as the configuration and reloads it as an operator does.
    fn reload(&self, text: &str) -> Reloaded {
        std::fs::write(&self.config, text).unwrap();
        self.ask(&[])
    }

    /// Stops the server (SIGTERM, as systemd does), and checks the carriers' streams over
    /// the whole run, reloads included: see the module documentation. Returns the log.
    /// `known` names the self-check's rules below S3 that the run is known to break by
    /// something other than what the test is about (none, for most tests).
    fn stop_and_check(mut self, known: &[&str]) -> String {
        // (a few seconds of stream after the last reload)
        std::thread::sleep(Duration::from_secs(3));
        assert!(
            !self.exited(),
            "the server ended by itself:\n{}",
            self.log_tail()
        );
        let mut child = self.child.take().unwrap();
        let pid = rustix::process::Pid::from_child(&child);
        rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
        let status = child.wait().unwrap();
        let log = self.log();
        assert!(status.success(), "the server's exit: {status}\n{log}");
        if self.gpu == "ref" {
            eprintln!(
                "the carriers' streams are NOT checked: the reference kernels do not encode \
                 in real time (TB_RELOAD_TEST_GPU=hip or cuda)"
            );
            return log;
        }
        for c in [1, 2] {
            let ts = std::fs::read(self.dir.join(format!("carrier-{c}.ts"))).unwrap();
            assert!(ts.len() > 5_000_000, "carrier {c}: {} bytes", ts.len());
            let (n, rules) = common::ts_findings(&ts, RATE);
            assert_eq!(n, 0, "carrier {c}: tb-ts-verify at S1-S3: {rules:?}");
        }
        let faults: Vec<&str> = log
            .lines()
            .filter(|l| {
                (l.contains("self-check:") && !known.iter().any(|k| l.contains(k)))
                    || l.contains("dropped as late")
                    || l.contains("a thread the server needs")
            })
            .collect();
        assert!(faults.is_empty(), "the server's own findings: {faults:#?}");
        // the muxes' and the pacers' counts at the stop: nothing dropped, nothing skipped
        let programs: Vec<&str> = log
            .lines()
            .filter(|l| l.contains("video_aus=") && l.contains("video_dropped="))
            .collect();
        assert!(programs.len() >= 2, "{log}");
        for l in programs {
            assert!(
                l.contains("video_dropped=0 ") && l.contains("audio_dropped=0 "),
                "{l}"
            );
        }
        let pacers: Vec<&str> = log
            .lines()
            .filter(|l| l.contains("pacer lateness"))
            .collect();
        assert_eq!(pacers.len(), 2, "{log}");
        for l in pacers {
            assert!(
                l.contains("underruns=0 ") && l.contains("skipped=0 ") && l.contains("stale=0 "),
                "{l}"
            );
        }
        log
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Whether nothing listens on `addr` any more (within a few seconds).
fn closed(addr: SocketAddr) -> bool {
    wait_for(Duration::from_secs(3), || {
        TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err()
    })
}

fn healthy(addr: SocketAddr) -> bool {
    http(addr, "GET", "/healthz").is_ok_and(|(c, b)| c == 200 && b == "ok\n")
}

/// SPEC §13.4, class *beside*: `[control]` changes by a reload, and `totalblonder --reload`
/// works before, during and after.
///
/// - The reload that moves the API from A to B is asked through the API itself (`POST
///   /api/reload` on A) and is answered there; then A is closed and B serves.
/// - `--reload` with a file that names an address the server does not have yet (C, while
///   it listens on B) reaches the server by its reload socket and is applied.
/// - The API turned off: nothing listens; `--reload` still works, and turns it on again.
/// - An address that cannot be bound (the test holds it): the reload is invalid, nothing is
///   applied, the old listener serves on, and `/healthz` says the file is not what runs.
/// - Without the reload socket (the file under another path), `--reload` asks the control
///   address the file names, as before.
///
/// The carriers are clean throughout.
#[test]
#[ignore = "a real-time server: run by hand, see the module documentation"]
fn the_control_api_moves() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let (a, b, c) = (free_port(), free_port(), free_port());
    let text = |control: &str| plant(dir.path(), &gpu, &format!("[control]\n{control}\n"));
    let at = |addr: SocketAddr| text(&format!("bind = \"{addr}\""));
    let server = Server::start(dir.path(), &gpu, &at(a), a);

    // before: the file as it runs
    let r = server.ask(&[]);
    assert!(r.ok && r.text.contains("reload unchanged"), "{}", r.text);
    let r = server.ask(&["--dry-run"]);
    assert!(r.ok && r.text.contains("reload unchanged"), "{}", r.text);

    // A to B, asked through the API on A: answered on A, then A is closed
    std::fs::write(&server.config, at(b)).unwrap();
    let (code, body) = http(a, "POST", "/api/reload?dry_run=1").unwrap();
    assert!(code == 200 && body.contains("\"planned\""), "{code} {body}");
    assert!(body.contains(&format!("a listener on {b}")), "{body}");
    assert!(healthy(a) && http(b, "GET", "/healthz").is_err());
    let (code, body) = http(a, "POST", "/api/reload").unwrap();
    assert!(
        code == 200 && body.contains("\"result\":\"applied\""),
        "the reload that moves the API was not answered: {code} {body}"
    );
    assert!(closed(a), "the old address still listens");
    assert!(healthy(b));
    // after: --reload with the file that names B
    let r = server.ask(&[]);
    assert!(r.ok && r.text.contains("reload unchanged"), "{}", r.text);

    // during: the file names C, the server listens on B
    let r = server.reload(&at(c));
    assert!(r.ok && r.text.contains("reload applied"), "{}", r.text);
    assert!(closed(b) && healthy(c));

    // off: nothing listens; --reload still reaches the server
    let r = server.reload(&text("enabled = false"));
    assert!(
        r.ok && r.text.contains("control API: turned off"),
        "{}",
        r.text
    );
    assert!(closed(c));
    let r = server.ask(&[]);
    assert!(r.ok && r.text.contains("reload unchanged"), "{}", r.text);
    // and on again, at A
    let r = server.reload(&at(a));
    assert!(r.ok && r.text.contains("reload applied"), "{}", r.text);
    assert!(healthy(a));

    // an address that cannot be bound: nothing applied, A serves on
    let held = TcpListener::bind("127.0.0.1:0").unwrap();
    let r = server.reload(&at(held.local_addr().unwrap()));
    assert!(!r.ok && r.text.contains("reload invalid"), "{}", r.text);
    let (_, health) = http(a, "GET", "/healthz").unwrap();
    assert!(
        health.starts_with("degraded") && health.contains("invalid"),
        "{health}"
    );
    let (_, config) = http(a, "GET", "/api/config").unwrap();
    assert!(config.contains(&a.to_string()), "the running plan names A");
    drop(held);
    let r = server.reload(&at(a));
    assert!(r.ok && r.text.contains("reload unchanged"), "{}", r.text);
    assert!(healthy(a));

    // without the reload socket: the file under another path, asked over the API it names
    let other = dir.path().join("other.toml");
    std::fs::write(&other, at(a)).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_totalblonder"))
        .arg("--config")
        .arg(&other)
        .arg("--reload")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && said.contains("reload unchanged"),
        "{said}"
    );

    let (_, metrics) = http(a, "GET", "/api/metrics").unwrap();
    assert!(
        metrics.contains("config_reload_total{result=\"applied\"} 4")
            && metrics.contains("config_reload_total{result=\"invalid\"} 1"),
        "{metrics}"
    );
    server.stop_and_check(&[]);
}

fn json(path: &Path) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// SPEC §13.4, class *beside*: `[state] file` changes by a reload, with nothing lost.
///
/// - The server runs with state file A; a rename steps a table version, saved in A.
/// - A reload names B: B holds every version and source id A held, and the gauge still
///   says the state is kept.
/// - From then on every write goes to B and none to A: a rename's new versions, and the
///   source id of a program a later reload adds.
/// - A file that cannot be written, and one in which a running source id is another
///   service's: invalid, nothing applied, B still the state file.
/// - No state file any more: the gauge says so, and B is left as it is.
///
/// The carriers are clean throughout.
#[test]
#[ignore = "a real-time server: run by hand, see the module documentation"]
fn the_state_file_moves() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let control = free_port();
    let (a, b) = (dir.path().join("a.json"), dir.path().join("b.json"));
    let text = |state: Option<&Path>, name: &str, more: &str| {
        let state = state.map_or(String::new(), |p| {
            format!("[state]\nfile = \"{}\"\n", p.display())
        });
        plant(
            dir.path(),
            &gpu,
            &format!("[control]\nbind = \"{control}\"\n{state}"),
        )
        .replace("short_name = \"A\"", &format!("short_name = \"{name}\""))
            + more
    };
    let series = |name: &str| -> Option<u64> {
        let (_, m) = http(control, "GET", "/api/metrics").unwrap();
        m.lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix(' ')?.parse().ok())
    };
    let server = Server::start(dir.path(), &gpu, &text(Some(&a), "A", ""), control);
    assert_eq!(series("state_persisted"), Some(1));
    let r = server.reload(&text(Some(&a), "A2", ""));
    assert!(r.ok && r.text.contains("reload applied"), "{}", r.text);
    std::thread::sleep(Duration::from_millis(1500));
    let in_a = json(&a);
    assert_eq!(in_a["source_ids"], serde_json::json!({"1": "a", "2": "b"}));
    assert_eq!(in_a["versions"].as_object().unwrap().len(), 2, "{in_a}");

    // moved to B: everything A held is in B
    let r = server.reload(&text(Some(&b), "A2", ""));
    assert!(r.ok && r.text.contains("reload applied"), "{}", r.text);
    assert!(r.text.contains("state file:"), "{}", r.text);
    std::thread::sleep(Duration::from_millis(1500));
    let in_b = json(&b);
    assert_eq!(in_b["source_ids"], in_a["source_ids"]);
    assert_eq!(in_b["versions"], json(&a)["versions"], "nothing lost");
    assert_eq!(series("state_persisted"), Some(1));
    let a_bytes = std::fs::read(&a).unwrap();

    // every write goes to B now: a rename's versions, an added program's source id
    let r = server.reload(&text(Some(&b), "A3", ""));
    assert!(r.ok && r.text.contains("reload applied"), "{}", r.text);
    std::thread::sleep(Duration::from_millis(1500));
    assert_ne!(
        json(&b)["versions"],
        in_b["versions"],
        "the new versions are saved in B"
    );
    let added = "[[carrier.program]]\nnumber = 2\nid = \"c\"\nshort_name = \"C\"\n\
                 virtual_channel = \"20.3\"\nsource_id = 3\n\
                 video = { format = \"480i\", max_kbps = 4000 }\n\
                 audio = [ { rate_kbps = 192 } ]\n";
    let r = server.reload(&text(Some(&b), "A3", added));
    assert!(r.ok && r.text.contains("reload applied"), "{}", r.text);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(
        json(&b)["source_ids"],
        serde_json::json!({"1": "a", "2": "b", "3": "c"})
    );
    assert_eq!(
        std::fs::read(&a).unwrap(),
        a_bytes,
        "nothing is written to A any more"
    );

    // a file that cannot be written; a file where source id 1 is another service's
    let r = server.reload(&text(Some(Path::new("/proc/none/state.json")), "A3", added));
    assert!(!r.ok && r.text.contains("reload invalid"), "{}", r.text);
    let c = dir.path().join("c.json");
    std::fs::write(&c, r#"{"source_ids":{"1":"sports"}}"#).unwrap();
    let r = server.reload(&text(Some(&c), "A3", added));
    assert!(!r.ok && r.text.contains("source_id 1"), "{}", r.text);
    assert_eq!(
        std::fs::read_to_string(&c).unwrap(),
        r#"{"source_ids":{"1":"sports"}}"#
    );
    let (_, config) = http(control, "GET", "/api/config").unwrap();
    assert!(config.contains("b.json"), "the running plan names B");
    // (B is still written: a rename's versions)
    let before = json(&b);
    let r = server.reload(&text(Some(&b), "A4", added));
    assert!(r.ok && r.text.contains("reload applied"), "{}", r.text);
    std::thread::sleep(Duration::from_millis(1500));
    assert_ne!(json(&b)["versions"], before["versions"]);

    // no state file any more
    let b_bytes = std::fs::read(&b).unwrap();
    let r = server.reload(&text(None, "A4", added));
    assert!(
        r.ok && r.text.contains("state file: none any more"),
        "{}",
        r.text
    );
    assert_eq!(series("state_persisted"), Some(0));
    let r = server.reload(&text(None, "A5", added));
    assert!(r.ok && r.text.contains("reload applied"), "{}", r.text);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(std::fs::read(&b).unwrap(), b_bytes, "B is left as it is");
    // (the program added: the self-check notes, below S3, that the EITs of the program that
    // stayed on its carrier step their version with the same content. A reload that only
    // adds a program does the same with no state file moved; it is the add's, not the
    // move's, and is recorded in docs/STATUS.md §1.6r)
    server.stop_and_check(&["S4 SECT-VERSION-NOOP"]);
}

/// One request an OTLP collector took: when, its path, and its body (protobuf: the strings
/// in it are there as they are).
struct Export {
    at: Instant,
    path: String,
    body: Vec<u8>,
}

/// An OTLP/HTTP collector, as far as the exporters need one: it takes every request,
/// answers 200 with an empty body (an empty protobuf response), and keeps what it took.
/// While `stall` is set it takes requests and does not answer them: a collector whose
/// network has gone.
#[derive(Clone)]
struct Collector {
    addr: SocketAddr,
    got: Arc<Mutex<Vec<Export>>>,
    stall: Arc<AtomicBool>,
}

impl Collector {
    fn start() -> Collector {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let c = Collector {
            addr: l.local_addr().unwrap(),
            got: Arc::default(),
            stall: Arc::default(),
        };
        let me = c.clone();
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                let me = me.clone();
                std::thread::spawn(move || me.serve(s));
            }
        });
        c
    }

    /// One connection: requests one after the other (the exporter keeps it open).
    fn serve(&self, mut s: TcpStream) {
        let mut buf: Vec<u8> = Vec::new();
        loop {
            let head_end = loop {
                if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i + 4;
                }
                let mut chunk = [0u8; 65536];
                match s.read(&mut chunk) {
                    Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                    _ => return,
                }
            };
            let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
            let path = head.split_whitespace().nth(1).unwrap_or("").to_owned();
            let len: usize = head
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse().ok())?
                })
                .unwrap_or(0);
            while buf.len() < head_end + len {
                let mut chunk = [0u8; 65536];
                match s.read(&mut chunk) {
                    Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                    _ => return,
                }
            }
            let body = buf[head_end..head_end + len].to_vec();
            buf.drain(..head_end + len);
            self.got.lock().unwrap().push(Export {
                at: Instant::now(),
                path,
                body,
            });
            while self.stall.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(50));
            }
            let ok = b"HTTP/1.1 200 OK\r\nContent-Type: application/x-protobuf\r\n\
                       Content-Length: 0\r\n\r\n";
            if s.write_all(ok).is_err() {
                return;
            }
        }
    }

    fn url(&self, signal: &str) -> String {
        format!("http://{}/v1/{signal}", self.addr)
    }

    /// Requests to `path` taken since `since` whose body has `text` in it.
    fn count(&self, path: &str, text: &str, since: Instant) -> usize {
        self.got
            .lock()
            .unwrap()
            .iter()
            .filter(|e| {
                e.at >= since
                    && e.path == path
                    && e.body.windows(text.len()).any(|w| w == text.as_bytes())
            })
            .count()
    }

    /// What it took, for a failure's message: each path with its requests and bytes.
    fn summary(&self) -> String {
        let got = self.got.lock().unwrap();
        let mut by: std::collections::BTreeMap<&str, (usize, usize)> = Default::default();
        for e in got.iter() {
            let x = by.entry(&e.path).or_default();
            x.0 += 1;
            x.1 += e.body.len();
        }
        format!("{by:?}")
    }

    /// Every request taken since `since`.
    fn since(&self, since: Instant) -> usize {
        self.got
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.at >= since)
            .count()
    }
}

/// `[telemetry]` and `[tuning.telemetry]` for a collector, every second.
fn telemetry(c: &Collector) -> String {
    format!(
        "[telemetry]\nenabled = true\nlogs_url = \"{}\"\nmetrics_url = \"{}\"\n\
         [tuning.telemetry]\nmetrics_interval_s = 1\nsummary_interval_s = 1\n",
        c.url("logs"),
        c.url("metrics")
    )
}

/// SPEC §13.4, class *beside*: `[telemetry]` and `[tuning.telemetry]` change by a reload.
/// The server exports to collector A. A reload names collector B: log lines, wide events
/// (the reload's own among them) and metrics arrive at B, and A gets nothing more once the
/// old exporters have flushed. A's network is gone at that moment (it takes requests and
/// answers none): the reload's answer does not wait for the old exporters' flush. A second
/// reload turns telemetry off: B gets nothing more. The carriers are clean throughout.
#[test]
#[ignore = "a real-time server: run by hand, see the module documentation"]
fn telemetry_moves_to_new_exporters() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let control = free_port();
    let (a, b) = (Collector::start(), Collector::start());
    let text = |tel: &str| {
        plant(
            dir.path(),
            &gpu,
            &format!("[control]\nbind = \"{control}\"\n{tel}"),
        )
    };
    let t0 = Instant::now();
    let server = Server::start(dir.path(), &gpu, &text(&telemetry(&a)), control);
    // A has the summaries (wide events) and the metrics
    assert!(
        wait_for(Duration::from_secs(10), || {
            a.count("/v1/logs", "carrier.interval", t0) > 0
                && a.count("/v1/metrics", "video_access_units_total", t0) > 0
        }),
        "collector A got no summaries or metrics ({}):\n{}",
        a.summary(),
        server.log_tail()
    );
    assert_eq!(b.since(t0), 0);

    // A's network goes; the reload names B
    a.stall.store(true, Ordering::Relaxed);
    let t1 = Instant::now();
    let r = server.reload(&text(&telemetry(&b)));
    assert!(r.ok && r.text.contains("reload applied"), "{}", r.text);
    assert!(r.text.contains("telemetry: new exporters"), "{}", r.text);
    // (the old exporters' flush waits for A up to their 5 s limit; the answer does not)
    assert!(
        r.took < Duration::from_secs(2),
        "the reload's answer took {:?}",
        r.took
    );
    assert!(
        wait_for(Duration::from_secs(10), || {
            b.count("/v1/logs", "carrier.interval", t1) > 0
                && b.count("/v1/logs", "config.reload", t1) > 0
                && b.count("/v1/metrics", "video_access_units_total", t1) > 0
        }),
        "collector B got no summaries, reload event or metrics ({}):\n{}",
        b.summary(),
        server.log_tail()
    );
    // A: the old exporters' last flush (which A does not answer) and then nothing
    a.stall.store(false, Ordering::Relaxed);
    std::thread::sleep(Duration::from_secs(8));
    let quiet = Instant::now();
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(a.since(quiet), 0, "collector A still gets exports");
    assert!(b.since(quiet) > 0, "collector B stopped getting exports");

    // unchanged: the same file again changes nothing
    let r = server.ask(&[]);
    assert!(r.ok && r.text.contains("reload unchanged"), "{}", r.text);

    // telemetry off: B gets nothing more
    let r = server.reload(&text(""));
    assert!(r.ok && r.text.contains("reload applied"), "{}", r.text);
    std::thread::sleep(Duration::from_secs(3));
    let quiet = Instant::now();
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(b.since(quiet), 0, "collector B still gets exports");
    let (code, metrics) = http(control, "GET", "/api/metrics").unwrap();
    assert_eq!(code, 200);
    assert!(
        metrics.contains("config_reload_total{result=\"applied\"} 2"),
        "{metrics}"
    );
    server.stop_and_check(&[]);
}
