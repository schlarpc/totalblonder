//! Reloads of what is beside the signal path, on a running server (SPEC §13.4, class
//! *beside*): telemetry's exporters, the control API's listener, the state file, the
//! modulator's supervisor; and a reload in several steps that carries such changes. Each test starts the server's own binary in real time,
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
//!
//! The server has no real-time scheduling in a test, so a machine that is busy shows in the
//! carriers' part: run these with nothing heavy beside them (a run made while the crate's
//! whole test suite ran had `PCR-ACCURACY` findings half a minute in, away from any reload).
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

thread_local! {
    /// The API's token of this test's server (SPEC §13.1): read from the token file the
    /// server made in the test's own directory ([`Server::start`]).
    static TOKEN: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// One HTTP request to the control API, with the API's token of this test's server: the
/// status code and the body.
fn http(addr: SocketAddr, method: &str, path: &str) -> std::io::Result<(u16, String)> {
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    s.set_read_timeout(Some(Duration::from_secs(90)))?;
    let token = TOKEN.with(|t| t.borrow().clone());
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n\
         Connection: close\r\n\r\n"
    )?;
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
/// `extra` (the sections under test); the API's token in a file of `dir` (`[control]
/// token_file`, made by the server at its start).
fn plant(dir: &Path, gpu: &str, extra: &str) -> String {
    let token = format!("token_file = \"{}/api-token\"\n", dir.display());
    let extra = if extra.contains("[control]\n") {
        extra.replacen("[control]\n", &format!("[control]\n{token}"), 1)
    } else {
        format!("[control]\n{token}{extra}")
    };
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
        // (the token the server made, as an operator reads it)
        let made = std::fs::read_to_string(dir.join("api-token")).unwrap();
        assert_eq!(made.trim_end().len(), 43, "a token of 32 bytes, base64url");
        TOKEN.with(|t| *t.borrow_mut() = made.trim_end().to_owned());
        let (code, _) = http(control, "GET", "/api/state").unwrap();
        assert_eq!(code, 200, "the token is taken");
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
        // (a carrier a reload made anew has a line for each of its streams)
        assert!(pacers.len() >= 2, "{log}");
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
    assert!(body.contains(&format!("moves to {b}")), "{body}");
    // (the file on disk is not what runs until it is reloaded: /healthz says so)
    let (_, health) = http(a, "GET", "/healthz").unwrap();
    assert!(
        health.starts_with("degraded") && health.contains("differs from what runs"),
        "{health}"
    );
    assert!(http(b, "GET", "/healthz").is_err());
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

/// The guide as XMLTV (`GET /guide.xml`, `crate::xmltv`), on a running server: the control
/// API serves it. The schedule file's program is in it with its details; an edit of the file
/// reaches it at a rebuild. The carriers are clean throughout.
#[test]
#[ignore = "a real-time server: run by hand, see the module documentation"]
fn the_guide_is_served_as_xmltv() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let control = free_port();
    let schedule = dir.path().join("schedule.json");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let write_schedule = |title: &str| {
        let start = now - now % 60 - 600;
        let t = |s: u64| {
            // RFC 3339 of Unix seconds `s` (UTC)
            let days = (s / 86_400) as i64;
            let z = days + 719_468;
            let era = z.div_euclid(146_097);
            let doe = z - era * 146_097;
            let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
            let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
            let mp = (5 * doy + 2) / 153;
            let d = doy - (153 * mp + 2) / 5 + 1;
            let m = if mp < 10 { mp + 3 } else { mp - 9 };
            let y = yoe + era * 400 + i64::from(m <= 2);
            let r = s % 86_400;
            format!(
                "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
                r / 3600,
                r % 3600 / 60,
                r % 60
            )
        };
        std::fs::write(
            &schedule,
            format!(
                r#"{{"a":[{{"start":"{}","minutes":60,"title":"{title}","subtitle":"Pilot",
                   "season":2,"episode":5,"categories":["Series"],"rating":"TV-PG",
                   "description":"Fish & chips"}}]}}"#,
                t(start)
            ),
        )
        .unwrap();
    };
    write_schedule("Morning Show");
    let text = plant(
        dir.path(),
        &gpu,
        &format!(
            "[guide]\nschedule_file = \"{}\"\n[control]\nbind = \"{control}\"\n",
            schedule.display(),
        ),
    );
    let server = Server::start(dir.path(), &gpu, &text, control);
    let has = |addr: SocketAddr, want: &str| {
        wait_for(Duration::from_secs(30), || {
            http(addr, "GET", "/guide.xml").is_ok_and(|(c, b)| c == 200 && b.contains(want))
        })
    };

    // the channels, the program with its details
    let (c, doc) = http(control, "GET", "/guide.xml").unwrap();
    assert_eq!(c, 200, "{doc}");
    for want in [
        "<channel id=\"a\">",
        "<display-name>20.1 A</display-name>",
        "<channel id=\"b\">",
        "<title lang=\"en\">Morning Show</title>",
        "<sub-title lang=\"en\">Pilot</sub-title>",
        "<desc lang=\"en\">Fish &amp; chips</desc>",
        "<episode-num system=\"xmltv_ns\">1.4.</episode-num>",
        "<value>TV-PG</value>",
        // b has no schedule: its windows have placeholders, titled with its name
        "channel=\"b\">\n    <title lang=\"en\">B</title>",
    ] {
        assert!(doc.contains(want), "{want}: {doc}");
    }

    // an edit of the schedule file reaches it at a rebuild (every 10 s)
    write_schedule("Evening Show");
    assert!(has(control, "Evening Show"), "{}", server.log_tail());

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
    server.stop_and_check(&[]);
}

/// One request the stand-in for the modulator took.
#[derive(Debug, Clone)]
struct BoxRequest {
    at: Instant,
    /// `GET /cgi-bin/status.cgi`, without the query.
    what: String,
    /// The query and the body's fields, sorted, without the session id.
    fields: Vec<String>,
}

impl BoxRequest {
    /// A form post other than the login: a write to the box.
    fn is_write(&self) -> bool {
        self.what.starts_with("POST") && !self.what.contains("login.cgi")
    }

    fn field(&self, key: &str) -> Option<&str> {
        self.fields
            .iter()
            .find_map(|f| f.strip_prefix(key)?.strip_prefix('='))
    }
}

/// A stand-in for the modulator's web interface, as far as the supervisor's thread needs
/// it (as `tests/table_patch.rs` has one): the saved pages of `crates/tb-eqam/tests/
/// fixtures`, the status page that shows slot 1 as `TB1` and slot 9 as `TB9`, with the
/// uptime of the moment. It keeps every request. A form post changes nothing on it: what
/// the supervisor posts is what the test reads.
#[derive(Clone)]
struct BoxDouble {
    base: String,
    got: Arc<Mutex<Vec<BoxRequest>>>,
}

impl BoxDouble {
    fn start() -> BoxDouble {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tb-eqam/tests/fixtures");
        let page = move |name: &str| std::fs::read(fixtures.join(name)).unwrap();
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let b = BoxDouble {
            base: format!("http://{}", l.local_addr().unwrap()),
            got: Arc::default(),
        };
        let got = b.got.clone();
        let booted = Instant::now() - Duration::from_secs(6 * 86_400);
        std::thread::spawn(move || {
            for mut s in l.incoming().flatten() {
                s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let (head, body) = loop {
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i]).into_owned();
                        let len: usize = head
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse().ok())?
                            })
                            .unwrap_or(0);
                        if buf.len() >= i + 4 + len {
                            let body = String::from_utf8_lossy(&buf[i + 4..i + 4 + len]);
                            break (head, body.into_owned());
                        }
                    }
                    match s.read(&mut chunk) {
                        Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                        _ => break (String::from_utf8_lossy(&buf).into_owned(), String::new()),
                    }
                };
                let line = head.lines().next().unwrap_or("");
                let mut parts = line.split_whitespace();
                let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
                let (path, query) = target.split_once('?').unwrap_or((target, ""));
                let mut fields: Vec<String> = query
                    .split('&')
                    .chain(body.split('&'))
                    .filter(|f| !f.is_empty() && !f.starts_with("session_id="))
                    .map(str::to_owned)
                    .collect();
                fields.sort();
                let logout = fields.iter().any(|f| f == "logout=1");
                got.lock().unwrap().push(BoxRequest {
                    at: Instant::now(),
                    what: format!("{method} {path}"),
                    fields,
                });
                let name = if path.ends_with("/login.cgi") && method == "POST" {
                    "login_post.html".to_owned()
                } else if path.ends_with("/login.cgi") {
                    "login.cgi.html".to_owned()
                } else if path.ends_with("/statusedit.cgi") && method == "GET" {
                    "statusedit.cgi.html".to_owned()
                } else if path.ends_with("/status.cgi") || path.ends_with("/statusedit.cgi") {
                    "status.cgi_slots1_9.html".to_owned()
                } else if path.ends_with("/qamconfig.cgi") {
                    let m = (1..=4)
                        .find(|m| target.contains(&format!("slotNumber={m}")))
                        .unwrap_or(1);
                    format!("qamconfig.cgi_slot{m}.html")
                } else {
                    let n = path.rsplit('/').next().unwrap_or("");
                    format!("{n}.html")
                };
                let body = if logout {
                    b"<html><head><title>Logged Out</title></head><body></body></html>".to_vec()
                } else {
                    match std::fs::exists(
                        Path::new(env!("CARGO_MANIFEST_DIR"))
                            .join("../tb-eqam/tests/fixtures")
                            .join(&name),
                    ) {
                        Ok(true) if name == "statusedit.cgi.html" => edit_form(&page(&name)),
                        Ok(true) => with_uptime(&page(&name), booted.elapsed()),
                        _ => Vec::new(),
                    }
                };
                let _ = s.write_all(b"HTTP/1.0 200 OK\r\n\r\n");
                let _ = s.write_all(&body);
            }
        });
        b
    }

    fn since(&self, since: Instant) -> Vec<BoxRequest> {
        let got = self.got.lock().unwrap();
        got.iter().filter(|r| r.at >= since).cloned().collect()
    }

    /// The users that logged in since `since`, in order.
    fn logins(&self, since: Instant) -> Vec<String> {
        self.since(since)
            .iter()
            .filter(|r| r.what == "POST /cgi-bin/login.cgi")
            .filter_map(|r| r.field("txtUserName").map(str::to_owned))
            .collect()
    }

    /// A supervisor polls here, logged in since `since`: as the Guest, first.
    fn polling(&self, since: Instant) -> bool {
        self.logins(since).first().map(String::as_str) == Some("Guest")
    }

    /// The sessions logged in since `since` and not logged out.
    fn open(&self, since: Instant) -> usize {
        self.logins(since).len().saturating_sub(self.logouts(since))
    }

    fn logouts(&self, since: Instant) -> usize {
        self.since(since)
            .iter()
            .filter(|r| r.fields.iter().any(|f| f == "logout=1"))
            .count()
    }

    /// The writes since `since`: each form post but the logins, with its fields.
    fn writes(&self, since: Instant) -> Vec<String> {
        self.since(since)
            .iter()
            .filter(|r| r.is_write())
            .map(|r| format!("{} {}", r.what, r.fields.join("&")))
            .collect()
    }
}

/// The stream table's edit form with the rows the status page shows (slot 1 `TB1`, slot 9
/// `TB9`; the saved form is of a box with no stream), as `tb-eqam`'s own stand-in fills it.
fn edit_form(page: &[u8]) -> Vec<u8> {
    let mut s = String::from_utf8_lossy(page).into_owned();
    for n in [1, 9] {
        let was = format!("name=\"streamGroupAddress{n}\" maxlength=\"27\" size=\"30\" value=\"\"");
        assert!(s.contains(&was), "the saved form has no empty row {n}");
        s = s.replace(
            &was,
            &format!(
                "name=\"streamGroupAddress{n}\" maxlength=\"27\" size=\"30\" \
                 value=\"UDP://239.10.0.{n}:5000\""
            ),
        );
        s = s.replace(
            &format!("name=\"streamName{n}\" maxlength=\"10\" size=\"12\" value=\"\""),
            &format!("name=\"streamName{n}\" maxlength=\"10\" size=\"12\" value=\"TB{n}\""),
        );
    }
    s.into_bytes()
}

/// The page with its header's uptime (`Uptime: 6d 17h 50m 6s</td>`) replaced. The saved
/// pages are ISO 8859-1, so this works on bytes.
fn with_uptime(page: &[u8], up: Duration) -> Vec<u8> {
    let s = up.as_secs();
    let now = format!(
        "Uptime: {}d {}h {}m {}s",
        s / 86_400,
        s / 3600 % 24,
        s / 60 % 60,
        s % 60
    );
    let find = |hay: &[u8], needle: &[u8]| hay.windows(needle.len()).position(|w| w == needle);
    let Some(start) = find(page, b"Uptime: ") else {
        return page.to_vec();
    };
    let Some(len) = find(&page[start..], b"</td>") else {
        return page.to_vec();
    };
    [&page[..start], now.as_bytes(), &page[start + len..]].concat()
}

/// How long the test watches a supervisor for its write: it polls every 10 s (the least the
/// configuration takes) and writes after two polls have shown the drift.
const WRITE_WINDOW: Duration = Duration::from_secs(45);

/// SPEC §13.4, §10.2: `[modulator]` changes by a reload that replaces the supervisor whole,
/// within every guard, and makes no write a restart with the same file would not make.
/// The box is a stand-in that shows slot 1 named `TB1` and slot 9 `TB9`, every carrier on;
/// the file's carriers are written to files, so every slot is to be empty, and its RF plan
/// keeps every carrier on.
///
/// - Paused at once, at address A: the supervisor polls as the read-only account, and writes
///   nothing.
/// - A reload names address B: it logs out of A, which hears nothing more, and polls at B
///   the same way; the pause holds for it. The reload lists the writes (every slot cleared,
///   the RF plan); nothing is written.
/// - Resumed: after the polls that confirm the drift it logs in at B as the Administrator
///   and posts the stream table's form, once, with slots 1 and 9 cleared (the RF plan
///   already holds). That is what a server started with the same file posts to a box of its
///   own in the same time (shown at the end).
/// - The modulator turned off: logged out, nothing more asked, its series gone.
///
/// The carriers are clean throughout.
#[test]
#[ignore = "a real-time server: run by hand, see the module documentation (about 3 minutes)"]
fn the_modulators_supervisor_follows_its_settings() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let control = free_port();
    let (a, b, c) = (BoxDouble::start(), BoxDouble::start(), BoxDouble::start());
    let creds = dir.path().join("eqam");
    std::fs::write(&creds, "Admin\npw\nGuest\npw\n").unwrap();
    let modulator = |base: &str| {
        let on = "carriers_on = [true, true, true, true]";
        format!(
            "[modulator]\nenabled = true\nurl = \"{base}\"\ncredentials_file = \"{}\"\n\
             [modulator_plan]\nlevel_dbmv = 40\n\
             [modulator.program_table]\npatch = false\n\
             [[modulator_plan.rf_module]]\nfirst_rf_channel = 2\n{on}\n\
             [[modulator_plan.rf_module]]\nfirst_rf_channel = 10\n{on}\n\
             [[modulator_plan.rf_module]]\nfirst_rf_channel = 6\n{on}\n\
             [[modulator_plan.rf_module]]\nfirst_rf_channel = 140\n{on}\n\
             [tuning.modulator]\nstatus_interval_s = 10\n",
            creds.display()
        )
    };
    let text = |control: SocketAddr, dir: &Path, m: &str| {
        plant(dir, &gpu, &format!("[control]\nbind = \"{control}\"\n{m}"))
    };
    // the Guest polls in one session; the Administrator only checks and writes
    let one_guest = |l: Vec<String>| {
        l.first().map(String::as_str) == Some("Guest") && l[1..].iter().all(|u| u == "Admin")
    };
    let t0 = Instant::now();
    let server = Server::start(
        dir.path(),
        &gpu,
        &text(control, dir.path(), &modulator(&a.base)),
        control,
    );
    let (code, _) = http(control, "POST", "/api/modulator/pause?minutes=30").unwrap();
    assert_eq!(code, 200);
    assert!(wait_for(Duration::from_secs(30), || a.logins(t0).first()
        == Some(&"Guest".to_owned())));
    let (_, metrics) = http(control, "GET", "/api/metrics").unwrap();
    assert!(metrics.contains("device_alarms_total"), "{metrics}");

    // the address: out of A, in at B, the same accounts, still paused; the writes listed
    let t1 = Instant::now();
    let r = server.reload(&text(control, dir.path(), &modulator(&b.base)));
    assert!(r.ok && r.text.contains("reload applied"), "{}", r.text);
    assert!(
        r.text
            .contains(&format!("modulator: the supervisor at {}", b.base))
            && r.text.contains(
                "modulator: stream table write, where the box differs: slots 1, 2, 3, 4, 5, 6, \
                 7, 8, 9, 10, 11, 12, 13, 14, 15, 16: cleared"
            )
            && r.text
                .contains("modulator: RF plan write, where the box differs"),
        "{}",
        r.text
    );
    assert!(wait_for(Duration::from_secs(40), || a.logouts(t1) >= 1));
    assert!(wait_for(Duration::from_secs(30), || b.logins(t1) == ["Guest"]));
    let a_left = Instant::now();
    // two polls and more: the drift is confirmed, and the pause holds the write
    std::thread::sleep(Duration::from_secs(25));
    assert_eq!(b.logins(t1), ["Guest"], "no Administrator while paused");

    // resumed: the Administrator logs in at B, checks, and writes
    let t2 = Instant::now();
    let (code, _) = http(control, "POST", "/api/modulator/resume").unwrap();
    assert_eq!(code, 200);
    std::thread::sleep(WRITE_WINDOW);
    assert!(one_guest(b.logins(t1)), "{:?}", b.logins(t1));
    assert!(b.logins(t2).len() >= 2, "{:?}", b.logins(t2));
    let by_reload = b.writes(t0);
    eprintln!("the supervisor by reload wrote: {by_reload:#?}");
    for l in server.log().lines().filter(|l| l.contains("device write")) {
        eprintln!("  {l}");
    }
    // the one write: the stream table's form, slots 1 and 9 cleared with every other (no
    // carrier is sent to the network); the RF plan already holds
    assert_eq!(by_reload.len(), 1, "{by_reload:?}");
    assert!(
        by_reload[0].starts_with("POST /cgi-bin/statusedit.cgi "),
        "{by_reload:?}"
    );
    assert!(
        (1..=16).all(|n| by_reload[0]
            .split(['&', ' '])
            .any(|f| f == format!("streamName{n}="))),
        "{by_reload:?}"
    );
    assert!(a.writes(t0).is_empty(), "paused, wrote: {:?}", a.writes(t0));
    assert!(
        b.since(t1)
            .iter()
            .filter(|r| r.at < t2)
            .all(|r| !r.is_write()),
        "paused, wrote at B"
    );

    // off: logged out, nothing more asked, its series and its pause gone
    let t4 = Instant::now();
    let r = server.reload(&text(control, dir.path(), ""));
    assert!(
        r.ok && r.text.contains("the supervisor stops; no write"),
        "{}",
        r.text
    );
    assert!(wait_for(Duration::from_secs(40), || b.logouts(t4) >= 1));
    let quiet = Instant::now();
    std::thread::sleep(Duration::from_secs(3));
    assert!(b.since(quiet).is_empty() && a.since(a_left).is_empty());
    let (_, metrics) = http(control, "GET", "/api/metrics").unwrap();
    assert!(!metrics.contains("device_"), "{metrics}");
    let (code, _) = http(control, "POST", "/api/modulator/pause").unwrap();
    assert_eq!(code, 404);
    server.stop_and_check(&[]);

    // a restart with the same file, at a box of its own: the same writes
    let dir2 = tempfile::tempdir().unwrap();
    let control2 = free_port();
    let t5 = Instant::now();
    let server = Server::start(
        dir2.path(),
        &gpu,
        &text(control2, dir2.path(), &modulator(&c.base)),
        control2,
    );
    std::thread::sleep(WRITE_WINDOW.saturating_sub(t5.elapsed()));
    let by_restart = c.writes(t5);
    eprintln!("the supervisor by restart wrote: {by_restart:#?}");
    assert!(one_guest(c.logins(t5)), "{:?}", c.logins(t5));
    assert_eq!(
        by_reload, by_restart,
        "a reload wrote what a restart does not"
    );
    server.stop_and_check(&[]);
}

/// SPEC §13.4 ("Beside the signal path", in several steps): one reload that the server
/// makes in two steps (carrier 2's tsid: the carrier is taken off, then added) and that
/// moves the control API and the state file and points the supervisor at another box.
///
/// - `--reload` follows it from `started` to `applied`, across the move of the control API.
/// - The control API and the state file change at step 1: while step 2 waits, the new
///   address answers and says a reload is in flight, the old one is closed, and the new
///   state file holds what the old one held.
/// - The supervisor is replaced at the last step, once: until then the new box hears
///   nothing; then the old one gets its logout and the new one its login. No form is posted.
/// - One generation per step; the table versions of the carrier made anew are in the new
///   state file, and the old file took no write after step 1.
/// - The same kind of file with an address that cannot be bound: invalid, with nothing
///   applied (carrier 2 is not taken off).
/// - A second reload while one is in flight, with changes beside the signal path of its
///   own: it takes the flight's place. The box the first one named is never spoken to; the
///   box, the control address and the state file of the second are in use at its end.
///
/// Carrier 1 is clean over the whole run, and each stream of carrier 2 as far as its file
/// holds it (a carrier made anew writes its file anew).
///
/// The supervisor is paused as soon as the server answers, and the pause holds for each
/// supervisor a reload starts, so none here writes or checks as the Administrator: it polls
/// as the read-only account. Writes across a reload are tested in
/// `the_modulators_supervisor_follows_its_settings`.
#[test]
#[ignore = "a real-time server: run by hand, see the module documentation (about 1 minute)"]
fn a_reload_in_steps_carries_what_is_beside() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let (ca, cb, cc) = (free_port(), free_port(), free_port());
    let (sa, sb, sc) = (
        dir.path().join("a.json"),
        dir.path().join("b.json"),
        dir.path().join("c.json"),
    );
    let (w1, w2, wx, w3) = (
        BoxDouble::start(),
        BoxDouble::start(),
        BoxDouble::start(),
        BoxDouble::start(),
    );
    let creds = dir.path().join("eqam");
    std::fs::write(&creds, "Admin\npw\nGuest\npw\n").unwrap();
    let text = |control: SocketAddr, state: &Path, boxd: &BoxDouble, tsid: &str| {
        let head = format!(
            "[control]\nbind = \"{control}\"\n[state]\nfile = \"{}\"\n\
             [modulator]\nenabled = true\nurl = \"{}\"\ncredentials_file = \"{}\"\n\
             [modulator_plan]\nlevel_dbmv = 40\n\
             [modulator.program_table]\npatch = false\n\
             [[modulator_plan.rf_module]]\nfirst_rf_channel = 2\n\
             [[modulator_plan.rf_module]]\nfirst_rf_channel = 10\n\
             [[modulator_plan.rf_module]]\nfirst_rf_channel = 6\n\
             [[modulator_plan.rf_module]]\nfirst_rf_channel = 140\n\
             [tuning.modulator]\nstatus_interval_s = 10\n",
            state.display(),
            boxd.base,
            creds.display()
        );
        let t = plant(dir.path(), &gpu, &head);
        let with = t.replace("id = 2\ndestination", &format!("id = 2\n{tsid}destination"));
        assert!(tsid.is_empty() || with != t);
        with
    };
    let reload_of = |addr: SocketAddr| -> serde_json::Value {
        let (_, body) = http(addr, "GET", "/api/config").unwrap();
        serde_json::from_str::<serde_json::Value>(&body).unwrap()["reload"].clone()
    };
    let t0 = Instant::now();
    let server = Server::start(dir.path(), &gpu, &text(ca, &sa, &w1, ""), ca);
    let (code, _) = http(ca, "POST", "/api/modulator/pause?minutes=30").unwrap();
    assert_eq!(code, 200);
    assert!(wait_for(Duration::from_secs(30), || w1.polling(t0)));
    assert_eq!(reload_of(ca)["generation"], 1);

    // an address that cannot be bound, in a file of two steps: nothing is applied
    let held = TcpListener::bind("127.0.0.1:0").unwrap();
    let r = server.reload(&text(
        held.local_addr().unwrap(),
        &sb,
        &w2,
        "tsid = 0x0999\n",
    ));
    assert!(!r.ok && r.text.contains("reload invalid"), "{}", r.text);
    assert!(healthy_or_degraded(ca) && !sb.exists());
    assert_eq!(reload_of(ca)["generation"], 1);
    assert!(w2.since(t0).is_empty());
    drop(held);

    // the reload in two steps, with the control API, the state file and the box
    let t1 = Instant::now();
    std::fs::write(&server.config, text(cb, &sb, &w2, "tsid = 0x0999\n")).unwrap();
    let r = server.ask(&["--dry-run"]);
    assert!(r.ok && r.text.contains("reload planned"), "{}", r.text);
    assert!(
        r.text.contains("step 1 of 2") && r.text.contains("step 2 of 2"),
        "{}",
        r.text
    );
    let asked = std::thread::scope(|s| {
        let following = s.spawn(|| server.ask(&[]));
        // while step 2 waits: the control API and the state file have changed, the box not
        assert!(
            wait_for(Duration::from_secs(4), || {
                http(cb, "GET", "/api/config").is_ok() && reload_of(cb)["in_flight"] == true
            }),
            "the new address did not answer during the flight"
        );
        assert!(
            closed(ca),
            "the old address still listens during the flight"
        );
        let now = reload_of(cb);
        assert_eq!(now["generation"], 2, "{now}");
        assert_eq!(json(&sb)["source_ids"], json(&sa)["source_ids"]);
        assert!(
            json(&sb)["versions"]
                .as_object()
                .is_some_and(|v| v.len() == 2)
        );
        assert!(
            // (the Guest's session open at w1)
            w2.since(t0).is_empty() && w1.open(t0) == 1,
            "the supervisor was replaced before the last step"
        );
        following.join().unwrap()
    });
    assert!(asked.ok, "{}", asked.text);
    assert!(
        asked.text.contains("reload started")
            && asked.text.contains("step 1 of 2")
            && asked.text.contains("step 2 of 2")
            && asked.text.contains("reload applied (generation 3)"),
        "{}",
        asked.text
    );
    assert!(
        asked
            .text
            .contains(&format!("modulator: the supervisor at {}", w2.base)),
        "{}",
        asked.text
    );
    let a_bytes = std::fs::read(&sa).unwrap();
    assert!(wait_for(Duration::from_secs(40), || w1.logouts(t1) == 1));
    assert!(wait_for(Duration::from_secs(30), || w2.polling(t1)));
    // (tsid 0x0999 = 2457: the carrier made anew has its versions in the new file)
    let saved = wait_for(Duration::from_secs(15), || {
        json(&sb)["versions"].get("2457").is_some()
    });
    assert!(
        saved,
        "in the new file: {:?}; in the old: {:?}",
        json(&sb)["versions"]
            .as_object()
            .map(|v| v.keys().cloned().collect::<Vec<_>>()),
        json(&sa)["versions"]
            .as_object()
            .map(|v| v.keys().cloned().collect::<Vec<_>>())
    );
    assert_eq!(
        std::fs::read(&sa).unwrap(),
        a_bytes,
        "the old state file was written"
    );
    assert!(healthy_but_paused(cb));
    let r = server.ask(&[]);
    assert!(r.ok && r.text.contains("reload unchanged"), "{}", r.text);

    // a reload in flight (the tsid again, and a box it names: wx), and a second one that
    // takes its place with the control API, the state file and a box of its own
    let t2 = Instant::now();
    std::fs::write(&server.config, text(cb, &sb, &wx, "tsid = 0x0888\n")).unwrap();
    let (code, body) = http(cb, "POST", "/api/reload").unwrap();
    assert!(code == 202 && body.contains("\"started\""), "{code} {body}");
    let r = server.reload(&text(cc, &sc, &w3, "tsid = 0x0888\n"));
    assert!(r.ok, "{}", r.text);
    assert!(
        r.text.contains("this reload replaced one in flight") && r.text.contains("reload applied"),
        "{}",
        r.text
    );
    assert!(closed(cb) && healthy_but_paused(cc));
    assert!(wait_for(Duration::from_secs(40), || w2.logouts(t2) == 1));
    assert!(wait_for(Duration::from_secs(30), || w3.polling(t2)));
    assert!(
        wx.since(t0).is_empty(),
        "the box of the reload that was replaced was spoken to"
    );
    std::thread::sleep(Duration::from_millis(1500));
    assert!(json(&sc)["versions"].get("2184").is_some(), "{}", json(&sc));
    assert_eq!(
        json(&sc)["source_ids"],
        serde_json::json!({"1": "a", "2": "b"})
    );
    for w in [&w1, &w2, &wx, &w3] {
        assert!(
            w.writes(t0).is_empty(),
            "a form was posted: {:?}",
            w.writes(t0)
        );
    }
    let (_, metrics) = http(cc, "GET", "/api/metrics").unwrap();
    assert!(
        metrics.contains("config_reload_total{result=\"invalid\"} 1")
            && metrics.contains("config_reload_total{result=\"failed\"} 0"),
        "{metrics}"
    );
    server.stop_and_check(&[]);
}

/// Whether the control API answers its health at `addr`, healthy or not.
/// Healthy but for the modulator's pause (`/healthz` says the pause, and nothing else).
fn healthy_but_paused(addr: SocketAddr) -> bool {
    http(addr, "GET", "/healthz").is_ok_and(|(c, b)| {
        c == 200
            && b.starts_with("degraded: the modulator's supervisor is paused")
            && !b.contains(';')
    })
}

fn healthy_or_degraded(addr: SocketAddr) -> bool {
    http(addr, "GET", "/healthz").is_ok_and(|(c, _)| c == 200)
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

/// The value of series `name` (with its labels, if it has any) in the metrics at `addr`.
fn series(addr: SocketAddr, name: &str) -> Option<u64> {
    let (_, m) = http(addr, "GET", "/api/metrics").ok()?;
    m.lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix(' ')?.trim().parse().ok())
}

/// SPEC §13.4, "Decoder workers made ahead": the server keeps `[tuning.decode]
/// ready_workers` decoder workers ready; an input a reload starts takes one (nothing is
/// started for it), a dry run says how many of the reload's inputs do, the number changes
/// by a reload, and the series `decoder_ready_*` say what happened. The carriers are clean
/// throughout.
#[test]
#[ignore = "a real-time server: run by hand, see the module documentation"]
fn a_reload_s_input_takes_a_worker_made_ahead() {
    let worker = Path::new(env!("CARGO_BIN_EXE_totalblonder")).with_file_name("tb-avworker");
    if !worker.is_file() {
        let why = format!("SKIPPED: no {} (build tb-avworker)", worker.display());
        assert!(
            std::env::var_os("TB_ALLOW_SKIP").is_some(),
            "this test cannot run here: {why} (TB_ALLOW_SKIP=1 lets it skip)"
        );
        eprintln!("SKIPPED, NOT A PASS: {why}");
        return;
    }
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let a = free_port();
    // (an input with nothing to play: its decoder's worker is all this test looks at)
    std::fs::write(dir.path().join("x.ts"), b"").unwrap();
    let text = |ready: u8, fed: bool| {
        let base = plant(
            dir.path(),
            &gpu,
            &format!("[control]\nbind = \"{a}\"\n[tuning.decode]\nready_workers = {ready}\n"),
        );
        if fed {
            format!(
                "{}[[input.file]]\nid = \"x\"\npath = \"{}\"\n",
                base.replacen("id = \"a\"\n", "id = \"a\"\nlive_input = \"x\"\n", 1),
                dir.path().join("x.ts").display()
            )
        } else {
            base
        }
    };
    let server = Server::start(dir.path(), &gpu, &text(2, false), a);
    assert!(
        wait_for(Duration::from_secs(30), || series(
            a,
            "decoder_ready_workers"
        ) == Some(2)),
        "the pool did not fill:\n{}",
        server.log_tail()
    );
    assert_eq!(series(a, "decoder_ready_workers_wanted"), Some(2));

    // the dry run: what the pool has for this reload's input
    std::fs::write(&server.config, text(2, true)).unwrap();
    let r = server.ask(&["--dry-run"]);
    assert!(
        r.ok && r
            .text
            .contains("this reload starts 1 decoder; it takes a worker made ahead (2 of 2 ready)"),
        "{}",
        r.text
    );
    assert_eq!(series(a, "decoder_ready_handed_out_total"), Some(0));

    // the reload: the input's decoder has a worker made ahead
    let r = server.ask(&[]);
    assert!(r.ok && r.text.contains("reload applied"), "{}", r.text);
    assert!(
        wait_for(Duration::from_secs(10), || {
            series(a, "decoder_ready_handed_out_total") == Some(1)
        }),
        "no ready worker was taken:\n{}",
        server.log_tail()
    );
    assert_eq!(series(a, "decoder_ready_found_none_total"), Some(0));
    assert!(server.log().contains("worker ready (made ahead)"));
    // the pool has two again, or says that its refill waits for the ticks to have room (on
    // the reference kernels a tick has none)
    assert!(
        wait_for(Duration::from_secs(20), || {
            series(a, "decoder_ready_workers") == Some(2)
                || series(a, "decoder_ready_refill_waiting") == Some(1)
        }),
        "the pool neither refilled nor waits:\n{}",
        server.log_tail()
    );

    // the number, by a reload: none kept
    let r = server.reload(&text(0, true));
    assert!(
        r.ok && r.text.contains("decoder workers kept ready ahead: 0"),
        "{}",
        r.text
    );
    assert!(wait_for(Duration::from_secs(10), || {
        series(a, "decoder_ready_workers") == Some(0)
            && series(a, "decoder_ready_refill_waiting") == Some(0)
    }));
    assert_eq!(series(a, "decoder_ready_workers_wanted"), Some(0));
    // and again
    let r = server.reload(&text(1, true));
    assert!(
        r.ok && r.text.contains("decoder workers kept ready ahead: 1"),
        "{}",
        r.text
    );
    assert_eq!(series(a, "decoder_ready_workers_wanted"), Some(1));
    server.stop_and_check(&[]);
}

/// SPEC §9.5, finding 19 of the review of 2026-12-06: a program a reload adds has its source
/// control from that reload on, answered in JSON as every program's is, and one a reload
/// takes off has none (it was 404 for every program a reload added). The carriers are clean
/// throughout.
#[test]
#[ignore = "a real-time server: run by hand, see the module documentation"]
fn a_program_a_reload_adds_has_its_source_control() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let control = free_port();
    let base = plant(
        dir.path(),
        &gpu,
        &format!("[control]\nbind = \"{control}\"\n"),
    );
    let server = Server::start(dir.path(), &gpu, &base, control);
    let (code, body) = http(control, "POST", "/api/program/a/source?force=auto").unwrap();
    assert_eq!(code, 200, "{body}");
    let j: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        (j["service"].as_str(), j["force"].as_str()),
        (Some("a"), Some("auto"))
    );
    let (code, _) = http(control, "POST", "/api/program/c/source?force=slate").unwrap();
    assert_eq!(code, 404);
    // a program added to carrier 1
    let more = base.replace(
        "[[carrier]]\nid = 2",
        "[[carrier.program]]\nnumber = 2\nid = \"c\"\nshort_name = \"C\"\n\
         virtual_channel = \"20.3\"\nsource_id = 3\n\
         video = { format = \"480i\", max_kbps = 4000 }\naudio = [ { rate_kbps = 192 } ]\n\
         [[carrier]]\nid = 2",
    );
    let r = server.reload(&more);
    assert!(r.ok, "{}", r.text);
    let (code, body) = http(control, "POST", "/api/program/c/source?force=slate").unwrap();
    assert_eq!(code, 200, "{body}");
    let j: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(j["force"], "slate", "{body}");
    assert!(
        wait_for(Duration::from_secs(5), || {
            http(control, "GET", "/healthz").is_ok_and(|(_, b)| b.contains("c slate"))
        }),
        "the force is said by /healthz"
    );
    let (code, _) = http(control, "POST", "/api/program/c/source?force=auto").unwrap();
    assert_eq!(code, 200);
    // and taken off again: no source control
    let r = server.reload(&base);
    assert!(r.ok, "{}", r.text);
    assert!(
        wait_for(Duration::from_secs(10), || {
            http(control, "POST", "/api/program/c/source?force=auto").is_ok_and(|(c, _)| c == 404)
        }),
        "a program taken off keeps a source control"
    );
    server.stop_and_check(&[]);
}

/// A stop ends a carrier with all its streams together when one of its programs passes its
/// input's video (SPEC §12): no PID of the carrier is silent for more than 1 s (TR 101 290
/// §5.2.1 item 1.6), nor a video or audio PID without a PTS for more than 700 ms (§5.2.2 item
/// 2.5; H.222.0 §2.7.4), before the carrier's last packet. Production on nixark, 2026-12-09
/// (a restart at 18:55:44 UTC): carrier 13, whose program dvd passes an MPEG-2 file, ran 1.2 s
/// longer than the other carriers, its other programs' streams all silent for the last
/// 0.7 s to 1 s of it (11 S2 PTS-REPETITION, 6 S1 PID-MISSING), dvd's video alone going on.
/// Here: carrier 1's program p passes a file of the server's own MPEG-2 (made offline here,
/// and compliant), a beside it is encoded; the server is stopped while p passes.
#[test]
#[ignore = "finding: a passing program's stream goes on past the others' at a stop (TR 101 290 1.6, 2.5)"]
fn a_stop_ends_a_passing_program_with_the_others() {
    let worker = Path::new(env!("CARGO_BIN_EXE_totalblonder")).with_file_name("tb-avworker");
    if !worker.is_file() {
        let why = format!("SKIPPED: no {} (build tb-avworker)", worker.display());
        assert!(
            std::env::var_os("TB_ALLOW_SKIP").is_some(),
            "this test cannot run here: {why} (TB_ALLOW_SKIP=1 lets it skip)"
        );
        eprintln!("SKIPPED, NOT A PASS: {why}");
        return;
    }
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    // the input: 30 s of the server's own MPEG-2, offline
    let made = d.join("made");
    let gen_text = format!(
        "[tuning.gpu]\nkind = \"{gpu}\"\n[[carrier]]\nid = 1\n\
         destination = \"udp://239.1.1.1:5000\"\n\
         [[carrier.program]]\nnumber = 1\nid = \"g\"\nshort_name = \"G\"\n\
         virtual_channel = \"20.7\"\nsource_id = 7\n\
         video = {{ format = \"480i\", max_kbps = 4000 }}\naudio = [ {{ rate_kbps = 192 }} ]\n"
    );
    std::fs::write(d.join("gen.toml"), gen_text).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_totalblonder"))
        .arg("--config")
        .arg(d.join("gen.toml"))
        .args(["--offline", "30", "--out"])
        .arg(&made)
        .env_remove("STATE_DIRECTORY")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::copy(made.join("carrier-1.ts"), d.join("pass.ts")).unwrap();
    let control = free_port();
    let base = plant(d, &gpu, &format!("[control]\nbind = \"{control}\"\n"));
    let text = base.replace(
        "[[carrier]]\nid = 2",
        &format!(
            "[[carrier.program]]\nnumber = 2\nid = \"p\"\nshort_name = \"P\"\n\
                 virtual_channel = \"20.16\"\nsource_id = 16\nlive_input = \"x\"\n\
                 video = {{ format = \"480i\", max_kbps = 6000, passthrough = true }}\n\
                 audio = [ {{ rate_kbps = 192 }} ]\n\
                 [[input.file]]\nid = \"x\"\npath = \"{}\"\n\
                 [[carrier]]\nid = 2",
            d.join("pass.ts").display()
        ),
    );
    assert_ne!(text, base);
    let server = Server::start(d, &gpu, &text, control);
    // (the gate wants 10 s of a compliant stream before it passes)
    assert!(
        wait_for(Duration::from_secs(40), || {
            server
            .log()
            .contains("service=p carrier=1 program=2 channel=20.16 stream=video codec=mpeg2 from=transcoding to=passing")
        }),
        "program p does not pass:\n{}",
        server.log_tail()
    );
    // (stopped 5 s into the passing: `stop_and_check` waits 3 s, and checks the carriers'
    // files, which end at the stop, and the server's own findings)
    std::thread::sleep(Duration::from_secs(2));
    server.stop_and_check(&[]);
}
