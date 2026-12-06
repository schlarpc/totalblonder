//! The program-table patch (SPEC §10.4) end to end, against the emulated unit: the server's
//! own telnet and FTP (`device::UnitLink`), the visit and the schedule of `tb_eqam`, and on
//! the other side `tools/tablepatch/fakeunit.py`: a telnet and an FTP server on localhost in
//! front of the firmware's real `mux_sync` running in the Nios II emulator, where the tool
//! this server uploads really executes against `mux_sync`'s memory.
//!
//! Both tests are ignored by default: they need the firmware's files, which are not in the
//! repository (the untracked `work/` directory; `EQAM_WORK` names it), and `python3`. Run:
//!
//! ```sh
//! EQAM_WORK=/path/to/work nix develop -c cargo nextest run -p totalblonder \
//!     --test table_patch --run-ignored all
//! ```
//!
//! The first takes about a minute. The second runs the supervisor's whole thread and waits out
//! the real delays (75 s between a write and the look at its effect, twice): about 4 minutes.
//! Nothing here talks to a device.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tb_eqam::table_patch::{
    CONFIRM_DELAY, DEFAULT_CHECK_INTERVAL, Failure, Intent, NEW_WORD, OLD_WORD, PatchConfig,
    PatchEvent, Patcher, Refusal, Report, Run, Verdict,
};
use tb_eqam::types::Credentials;
use totalblonder::device::{
    DeviceDesired, DeviceGauges, DevicePause, Supervised, TableSettings, UnitLink,
};

const PASSWORD: &str = "t0ps3cret";
/// The instruction's address in the `mux_sync` of the live unit's map, and loaded elsewhere.
const SITE: u64 = 0x00ec_14d4;
const SITE_ELSEWHERE: u64 = 0x0074_14d4;

fn repo() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// `fakeunit.py` as a child process.
struct Fake {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    telnet: SocketAddr,
    ftp: SocketAddr,
}

impl Fake {
    fn start() -> Fake {
        assert!(
            std::env::var_os("EQAM_WORK").is_some(),
            "set EQAM_WORK to the work/ directory with the firmware's files"
        );
        let mut child = Command::new("python3")
            .arg("-I")
            .arg(repo().join("tools/tablepatch/fakeunit.py"))
            .arg(PASSWORD)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("python3");
        let stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        let ports: Vec<u16> = line
            .strip_prefix("READY ")
            .unwrap_or_else(|| panic!("the fake unit did not start: {line:?}"))
            .split_whitespace()
            .map(|p| p.parse().unwrap())
            .collect();
        let at = |p: u16| SocketAddr::from(([127, 0, 0, 1], p));
        Fake {
            child,
            stdin,
            stdout,
            telnet: at(ports[0]),
            ftp: at(ports[1]),
        }
    }

    fn ask(&mut self, command: &str) -> Value {
        writeln!(self.stdin, "{command}").unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"));
        assert!(v.get("error").is_none(), "{v}");
        v
    }

    /// The state, with what happened since it was last asked.
    fn state(&mut self) -> State {
        let v = self.ask("state");
        let list = |k: &str| v[k].as_array().unwrap().clone();
        State {
            site_word: v["site_word"].as_u64().unwrap(),
            counters: list("counters")
                .iter()
                .map(|c| c.as_u64().unwrap())
                .collect(),
            tmp: list("tmp")
                .iter()
                .map(|c| c.as_str().unwrap().to_owned())
                .collect(),
            commands: list("commands")
                .iter()
                .map(|c| c.as_str().unwrap().to_owned())
                .collect(),
            upload_modes: list("uploads")
                .iter()
                .map(|u| {
                    assert_eq!(
                        (u[0].as_str(), u[1].as_u64()),
                        (Some("/tmp/pokeword"), Some(844))
                    );
                    u[2].as_i64().unwrap()
                })
                .collect(),
            stores: list("wild")
                .iter()
                .map(|w| (w[0].as_u64().unwrap(), w[1].as_u64().unwrap()))
                .collect(),
            sessions_open: v["sessions_open"].as_u64().unwrap(),
        }
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = writeln!(self.stdin, "quit");
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Debug)]
struct State {
    /// The word at the instruction's address in the emulated `mux_sync`.
    site_word: u64,
    /// The counters of stream 1's two programs and of stream 9's.
    counters: Vec<u64>,
    tmp: Vec<String>,
    /// Shell commands since the last state.
    commands: Vec<String>,
    /// The mode word of each file stored since then.
    upload_modes: Vec<i64>,
    /// (address, word) of each store the tool made outside itself since then.
    stores: Vec<(u64, u64)>,
    sessions_open: u64,
}

impl State {
    fn clean(&self) -> bool {
        self.tmp
            == [
                "/tmp/config_file.dat",
                "/tmp/syslog.dat",
                "/tmp/user_info.dat",
            ]
            && self.sessions_open == 0
    }
}

fn admin() -> Credentials {
    Credentials::new("Admin", PASSWORD).unwrap()
}

fn visit(fake: &Fake, intent: Intent, credentials: Credentials) -> Report {
    UnitLink::at(fake.telnet, fake.ftp).visit(Run::new(credentials, intent), &|| false)
}

const CHECK: [&str; 9] = [
    "ls /tmp",
    "cat /proc/version",
    "cat /etc/version",
    "ps",
    "cat /proc/44/maps",
    "chmod 755 /tmp/pokeword",
    "/tmp/pokeword",
    "rm /tmp/pokeword",
    "ls /tmp",
];
const PATCH: [&str; 13] = [
    "ls /tmp",
    "cat /proc/version",
    "cat /etc/version",
    "ps",
    "cat /proc/44/maps",
    "chmod 755 /tmp/pokeword",
    "/tmp/pokeword",
    "chmod 755 /tmp/pokeword",
    "/tmp/pokeword",
    "/tmp/pokeword w",
    "/tmp/pokeword",
    "rm /tmp/pokeword",
    "ls /tmp",
];

/// The visits of a patcher's schedule on the emulated unit: written where missing, written
/// nowhere else, nothing left.
#[test]
#[ignore = "needs the firmware's files (EQAM_WORK) and python3"]
fn the_patch_on_the_emulated_unit() {
    let secs = Duration::from_secs;
    let mut fake = Fake::start();
    let s = fake.state();
    // 20 passes of the firmware's mux_sync: 2 entries a pass per program, and the one jump
    // of corruption-48 §10.3 in the second program
    assert_eq!(s.site_word, u64::from(OLD_WORD));
    assert_eq!(s.counters, [40, 73, 40]);
    assert!(s.clean());

    // Only a look: the firmware's instruction, every guard holds, nothing written.
    let r = visit(&fake, Intent::Check, admin());
    assert_eq!((r.verdict(), r.wrote()), (&Verdict::Unpatched, None));
    assert_eq!(r.table().unwrap().largest_counter, 73);
    let s = fake.state();
    assert_eq!(s.commands, CHECK);
    assert_eq!(s.upload_modes, [0]);
    assert!(s.stores.is_empty() && s.clean(), "{s:?}");
    assert_eq!(s.site_word, u64::from(OLD_WORD));

    // A wrong password: refused at the login, no command, no FTP.
    let r = visit(
        &fake,
        Intent::Patch,
        Credentials::new("Admin", "wrong").unwrap(),
    );
    assert_eq!(r.verdict(), &Verdict::Refused(Refusal::Login));
    let s = fake.state();
    assert!(
        s.commands.is_empty() && s.upload_modes.is_empty() && s.clean(),
        "{s:?}"
    );

    // The patcher's first visit: one word written.
    let mut p = Patcher::new(PatchConfig::default(), secs(0));
    let up = Some(secs(360_000));
    let go = |p: &mut Patcher, fake: &Fake, now: Duration| {
        assert!(p.due(now, up));
        p.begin();
        let r = visit(fake, Intent::Patch, admin());
        (p.finished(now, &r), r)
    };
    let (events, r) = go(&mut p, &fake, secs(0));
    assert!(
        matches!(events.as_slice(), [PatchEvent::Written { wrote, .. }]
        if u64::from(wrote.site) == SITE && wrote.old == OLD_WORD && wrote.new == NEW_WORD)
    );
    assert_eq!(r.verdict(), &Verdict::InPlace);
    let s = fake.state();
    assert_eq!(s.commands, PATCH);
    assert_eq!(s.upload_modes, [0, 1]);
    assert_eq!(
        s.stores,
        [(SITE, u64::from(NEW_WORD))],
        "one store, at the site"
    );
    assert_eq!(s.site_word, u64::from(NEW_WORD));
    assert!(s.clean(), "{s:?}");
    // no pass has run: the counters are as they were, and the patcher waits for the effect
    assert_eq!(s.counters, [40, 73, 40]);
    assert_eq!(p.metrics(secs(1)).in_place, Some(false));
    assert_eq!(p.next_at(), CONFIRM_DELAY);

    // Two passes of mux_sync later the table is cleared, and the visit that sees it writes
    // nothing.
    fake.ask("pass 2");
    let (events, r) = go(&mut p, &fake, CONFIRM_DELAY);
    assert_eq!(events, [PatchEvent::TableCleared]);
    assert_eq!((r.verdict(), r.wrote()), (&Verdict::InPlace, None));
    assert!(r.table().unwrap().cleared());
    let s = fake.state();
    assert_eq!(s.counters, [2, 2, 2]);
    assert_eq!(s.commands, CHECK);
    assert_eq!(
        s.upload_modes,
        [0],
        "a check never puts a writing image on the unit"
    );
    assert!(s.stores.is_empty() && s.clean(), "{s:?}");
    assert_eq!(p.metrics(CONFIRM_DELAY).in_place, Some(true));

    // The check an interval later, after 100 more passes: still in place, still cleared,
    // nothing written.
    fake.ask("pass 100");
    let later = CONFIRM_DELAY + DEFAULT_CHECK_INTERVAL;
    assert!(!p.due(later - secs(1), up));
    let (events, _) = go(&mut p, &fake, later);
    assert_eq!(events, [PatchEvent::TableCleared]);
    let s = fake.state();
    assert_eq!(
        (s.counters.as_slice(), s.upload_modes.as_slice()),
        (&[2, 2, 2][..], &[0][..])
    );
    assert!(s.stores.is_empty() && s.clean(), "{s:?}");
    assert_eq!(p.metrics(later).writes_total, 1);

    // The unit boots: a new mux_sync with the firmware's instruction. The patch goes back.
    fake.ask("reboot");
    assert_eq!(fake.state().site_word, u64::from(OLD_WORD));
    let now = later + secs(1000);
    p.unit_rebooted(now);
    let (events, _) = go(&mut p, &fake, now);
    assert!(matches!(events.as_slice(), [PatchEvent::Written { .. }]));
    let s = fake.state();
    assert_eq!(s.stores, [(SITE, u64::from(NEW_WORD))]);
    assert!(s.clean(), "{s:?}");
    fake.ask("pass 2");
    let (events, _) = go(&mut p, &fake, now + CONFIRM_DELAY);
    assert_eq!(events, [PatchEvent::TableCleared]);
    assert_eq!(p.metrics(now + CONFIRM_DELAY).writes_total, 2);

    // mux_sync loaded at another address (the three calls around the site are relocated
    // differently): the target follows the address map.
    fake.ask("restart 1");
    let r = visit(&fake, Intent::Patch, admin());
    assert_eq!(r.verdict(), &Verdict::InPlace);
    assert_eq!(r.wrote().map(|w| u64::from(w.site)), Some(SITE_ELSEWHERE));
    let s = fake.state();
    assert_eq!(s.stores, [(SITE_ELSEWHERE, u64::from(NEW_WORD))]);
    assert_eq!(s.site_word, u64::from(NEW_WORD));
    assert!(s.clean(), "{s:?}");

    // The server stopping in the middle of a visit: the file is removed, the session closed.
    fake.ask("reboot");
    let calls = std::cell::Cell::new(0);
    let r = UnitLink::at(fake.telnet, fake.ftp).visit(Run::new(admin(), Intent::Patch), &|| {
        calls.set(calls.get() + 1);
        calls.get() > 9
    });
    assert_eq!(r.verdict(), &Verdict::Failed(Failure::Stopped));
    let s = fake.state();
    assert_eq!(s.upload_modes, [0]);
    assert_eq!(s.commands.last().map(String::as_str), Some("ls /tmp"));
    assert!(s.stores.is_empty() && s.clean(), "{s:?}");
    assert_eq!(s.site_word, u64::from(OLD_WORD));
}

/// The unit's web interface, as far as the supervisor's thread needs it: the saved pages of
/// `crates/tb-eqam/tests/fixtures`, with the uptime of the moment in their headers.
fn web(
    stop: Arc<AtomicBool>,
    booted: Arc<Mutex<Instant>>,
) -> (String, std::thread::JoinHandle<()>) {
    let fixtures = repo().join("crates/tb-eqam/tests/fixtures");
    let page = move |name: &str| std::fs::read(fixtures.join(name)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            let Ok((mut s, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            s.set_nonblocking(false).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut head = Vec::new();
            let mut buf = [0u8; 2048];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut buf) {
                    Ok(n) if n > 0 => head.extend_from_slice(&buf[..n]),
                    _ => break,
                }
            }
            let head = String::from_utf8_lossy(&head).into_owned();
            let line = head.lines().next().unwrap_or("");
            let body = if line.starts_with("GET /cgi-bin/login.cgi") {
                page("login.cgi.html")
            } else if line.starts_with("POST /cgi-bin/login.cgi") {
                page("login_post.html")
            } else if line.contains("logout=1") {
                b"<html><head><title>Logged Out</title></head><body></body></html>".to_vec()
            } else {
                let name = [
                    "status",
                    "streaminfo",
                    "diagnostic",
                    "debug",
                    "errorlog",
                    "admin",
                ]
                .iter()
                .find(|n| line.contains(&format!("/{n}.cgi")))
                .map(|n| format!("{n}.cgi.html"))
                .or_else(|| {
                    (1..=4)
                        .find(|m| line.contains(&format!("slotNumber={m}")))
                        .map(|m| format!("qamconfig.cgi_slot{m}.html"))
                });
                match name {
                    Some(n) => with_uptime(&page(&n), booted.lock().unwrap().elapsed()),
                    None => Vec::new(),
                }
            };
            let _ = s.write_all(b"HTTP/1.0 200 OK\r\n\r\n");
            let _ = s.write_all(&body);
        }
    });
    (base, server)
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
    let end = start + find(&page[start..], b"</td>").unwrap();
    [&page[..start], now.as_bytes(), &page[end..]].concat()
}

/// The value of a series in the Prometheus text.
fn series(text: &str, name: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix(' ')?.parse().ok())
}

/// The supervisor's thread, whole (`device::run`): report mode, polling the web interface
/// with the read-only account, and keeping the patch in the emulated unit over telnet and
/// FTP as the Administrator. Applied at start, checked again and left alone, applied again
/// after the web interface shows a boot.
#[test]
#[ignore = "needs the firmware's files (EQAM_WORK) and python3; about 4 minutes"]
fn the_supervisors_thread_keeps_the_patch_in_the_unit() {
    let mut fake = Fake::start();
    let stop = Arc::new(AtomicBool::new(false));
    // the unit has been up for 100 hours
    let booted = Arc::new(Mutex::new(Instant::now() - Duration::from_secs(360_000)));
    let (base, server) = web(stop.clone(), booted.clone());
    let example =
        std::fs::read_to_string(repo().join("crates/totalblonder/totalblonder.example.toml"))
            .unwrap()
            .replace("enabled = false\n# url = ", "enabled = true\nurl = ")
            .replace("\n# credentials_file = ", "\ncredentials_file = ")
            .replace("\n# level_dbmv = 40 ", "\nlevel_dbmv = 40 ")
            // (report mode, which the example does not have: it applies by default)
            .replacen("\nmode = \"apply\" ", "\nmode = \"report\" ", 1)
            + &[2, 10, 6, 140]
                .map(|ch| format!("[[modulator_plan.rf_module]]\nfirst_rf_channel = {ch}\n"))
                .concat();
    let plan = totalblonder::config::load(&example)
        .unwrap()
        .device
        .unwrap();
    assert!(plan.table_patch.enabled, "on unless turned off");
    assert_eq!(plan.table_patch.check_interval, DEFAULT_CHECK_INTERVAL);
    assert_eq!(
        plan.supervisor.mode,
        tb_eqam::supervisor::ReconcileMode::Report
    );
    // (checked every 20 s here, so the test sees a check that writes nothing)
    let table = TableSettings {
        patch: PatchConfig {
            enabled: true,
            check_interval: Duration::from_secs(20),
        },
        uncleared_limit: Some(Duration::from_secs(24 * 3600)),
    };
    // `--check --device` before the server has run: the web pages read, the patch looked
    // at and found missing, nothing written.
    let logins = || totalblonder::runtime::DeviceLogins {
        web: Credentials::new("Guest", "guest").unwrap(),
        web_is_admin: false,
        admin: Some(admin()),
    };
    let mut for_check = plan.clone();
    for_check.base_url.clone_from(&base);
    let unit = Some((fake.telnet, fake.ftp));
    let limit = Duration::from_secs(60);
    let said = totalblonder::device::dry_run(&for_check, logins(), unit, limit).unwrap();
    assert!(
        said.contains("program-table patch: NOT in place")
            && said.contains("the table's largest counter is 73")
            && said.contains("the server would write one word"),
        "{said}"
    );
    assert!(!said.contains(PASSWORD));
    let s = fake.state();
    assert_eq!(s.upload_modes, [0]);
    assert!(s.stores.is_empty() && s.clean(), "{s:?}");
    assert_eq!(s.site_word, u64::from(OLD_WORD));
    let mut reg = totalblonder::control::Registry::default();
    let gauges = DeviceGauges::register(&mut reg);
    let clock = totalblonder::time::RealClock::new(Instant::now(), stop.clone());
    let setup = Supervised {
        base,
        credentials: Credentials::new("Guest", "guest").unwrap(),
        admin: Some(admin()),
        supervisor: tb_eqam::supervisor::SupervisorConfig {
            status_interval: Duration::from_secs(5),
            ..plan.supervisor
        },
        unit: Some((fake.telnet, fake.ftp)),
    };
    let want = DeviceDesired::new(plan.desired, table);
    let runner = std::thread::spawn(move || {
        totalblonder::device::run(setup, &want, gauges, &DevicePause::default(), &clock)
    });
    let passes = AtomicU64::new(0);
    // Waits until the series has the value, letting mux_sync make a pass every 5 s (six
    // times the unit's pace).
    let until = |fake: &mut Fake, name: &str, value: u64, limit: u64| {
        let end = Instant::now() + Duration::from_secs(limit);
        loop {
            let text = reg.prometheus();
            if series(&text, name) == Some(value) {
                return text;
            }
            assert!(Instant::now() < end, "{name} is not {value}:\n{text}");
            std::thread::sleep(Duration::from_secs(5));
            fake.ask("pass 1");
            passes.fetch_add(1, Ordering::Relaxed);
        }
    };

    // At start: reached, the table uncleared for 100 hours (an alarm), the patch written.
    let text = until(&mut fake, "device_table_patch_writes_total", 1, 60);
    assert_eq!(series(&text, "device_reachable"), Some(1));
    assert_eq!(series(&text, "device_table_patch_in_place"), Some(0));
    assert!(series(&text, "device_seconds_since_table_reset").unwrap() >= 360_000);
    let s = fake.state();
    assert_eq!(s.stores, [(SITE, u64::from(NEW_WORD))]);
    assert_eq!(s.upload_modes, [0, 1]);
    // 75 s later its effect is seen: in place, the table known cleared, the alarm over.
    let text = until(&mut fake, "device_table_patch_in_place", 1, 120);
    assert!(series(&text, "device_seconds_since_table_reset").unwrap() < 60);
    assert_eq!(
        series(&text, "device_table_patch_trouble{reason=\"link\"}"),
        Some(0)
    );
    // Checks go on (every 20 s here) and write nothing.
    let text = until(
        &mut fake,
        "device_table_patch_runs_total{result=\"in_place\"}",
        3,
        120,
    );
    assert_eq!(series(&text, "device_table_patch_writes_total"), Some(1));
    let s = fake.state();
    assert!(s.stores.is_empty(), "{s:?}");
    assert!(s.upload_modes.iter().all(|m| *m == 0), "{s:?}");
    assert!(!s.commands.iter().any(|c| c.ends_with(" w")), "{s:?}");
    assert_eq!(s.counters, [2, 2, 2]);

    // The unit boots: the web pages show 3 minutes of uptime, mux_sync is new.
    fake.ask("reboot");
    *booted.lock().unwrap() = Instant::now() - Duration::from_secs(180);
    let text = until(&mut fake, "device_table_patch_writes_total", 2, 60);
    assert_eq!(series(&text, "device_table_patch_in_place"), Some(0));
    let s = fake.state();
    assert_eq!(s.stores, [(SITE, u64::from(NEW_WORD))]);
    let text = until(&mut fake, "device_table_patch_in_place", 1, 120);
    assert_eq!(series(&text, "device_table_patch_writes_total"), Some(2));
    assert_eq!(
        series(&text, "device_table_patch_runs_total{result=\"refused\"}"),
        Some(0)
    );
    assert_eq!(
        series(&text, "device_table_patch_runs_total{result=\"failed\"}"),
        Some(0)
    );

    // `--check --device` now: in place, nothing to write.
    let said = totalblonder::device::dry_run(&for_check, logins(), unit, limit).unwrap();
    assert!(
        said.contains("program-table patch: in place; the table is cleared")
            && said.contains("the server would write nothing"),
        "{said}"
    );

    // The server stops: the thread ends, nothing of it is left on the unit.
    stop.store(true, Ordering::Relaxed);
    runner.join().unwrap();
    server.join().unwrap();
    let s = fake.state();
    assert!(s.clean(), "{s:?}");
    assert_eq!(s.site_word, u64::from(NEW_WORD));
    assert!(passes.load(Ordering::Relaxed) > 20);
}
