//! The run, the patcher and the controller's wiring against a model of the unit: what telnet
//! and FTP answer, a `/tmp`, and the words of RAM the tool looks at. The tool here is a model
//! too (the rules of `pokeword.S`); the real one, in the emulator, against the firmware's
//! `mux_sync`, is what `crates/totalblonder/tests/table_patch.rs` runs.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use super::tool::{self, NPROBE, Target, tests::LIVE_MAP};
use super::*;
use crate::controller::Controller;
use crate::supervisor::{Action, Alarm, AlarmKey, SupervisorConfig};
use crate::types::Credentials;

const PASSWORD: &str = "hunter2";
const PS: &str = "  PID PORT STAT  SIZE SHARED %CPU COMMAND\r\n    1      S     147K     0K  0.0 /init\r\n   44      S     535K     0K  0.0 /bin/mux_sync\r\n   45      S     258K     0K  0.0 /bin/web_command_monitor\r\n  205   p0 R     147K     0K  7.3 -sh";

fn secs(s: u64) -> Duration {
    Duration::from_secs(s)
}

fn admin() -> Credentials {
    Credentials::new("Admin", PASSWORD).unwrap()
}

/// The unit, as far as a run can tell.
struct Unit {
    proc_version: String,
    etc_version: String,
    ps: String,
    /// The pid of the `mux_sync` whose map is served.
    pid: u32,
    maps: Vec<(u32, u32)>,
    binary: Vec<u8>,
    tmp: BTreeSet<String>,
    file: Vec<u8>,
    executable: bool,
    ram: HashMap<u32, u32>,
    target: Target,
    /// Every operation asked for, in words.
    log: Vec<String>,
    logged_in: bool,
    sessions: u32,
    /// The store keeps something else than it was given.
    corrupt_store: bool,
    /// The store with the write does nothing to memory.
    write_fails: bool,
    /// The operation with this index (from 0) fails so.
    fail_at: Option<(usize, LinkFailure)>,
    /// The telnet answer with this index comes without its prompt.
    garble_at: Option<usize>,
}

impl Unit {
    /// The live unit of corruption-48 §9: firmware 1.1.13, unpatched, stream 1's two
    /// programs far past the table.
    fn new() -> Self {
        let target = Target::of(&LIVE_MAP).unwrap();
        let mut ram: HashMap<u32, u32> = target.checks.iter().copied().collect();
        ram.insert(target.site, OLD_WORD);
        ram.insert(target.probes[0], 0x5350);
        ram.insert(target.probes[16], 0x5371);
        ram.insert(target.probes[8], 0x817);
        Unit {
            proc_version: format!("uClinux version {}", tool::PROC_VERSION),
            etc_version: "Altera/nios2 Version 3.2.0 --  Thu May 14 09:43:40 EDT 2015".into(),
            ps: PS.into(),
            pid: 44,
            maps: LIVE_MAP.to_vec(),
            binary: tool::TEST_STAND_IN.to_vec(),
            tmp: ["config_file.dat", "syslog.dat", "user_info.dat"]
                .map(String::from)
                .into(),
            file: Vec::new(),
            executable: false,
            ram,
            target,
            log: Vec::new(),
            logged_in: false,
            sessions: 0,
            corrupt_store: false,
            write_fails: false,
            fail_at: None,
            garble_at: None,
        }
    }

    fn patched() -> Self {
        let mut u = Unit::new();
        u.ram.insert(u.target.site, NEW_WORD);
        u.pass();
        u
    }

    fn site(&self) -> u32 {
        self.ram[&self.target.site]
    }

    /// One pass of `mux_sync`: a patched one clears the table and writes each streaming
    /// program's two entries; the firmware's appends them.
    fn pass(&mut self) {
        let patched = self.site() == NEW_WORD;
        for i in [0, 16, 8] {
            let c = self.ram.entry(self.target.probes[i]).or_insert(0);
            *c = if patched { 2 } else { *c + 2 };
        }
    }

    /// A boot: a new `mux_sync`, the firmware's instruction, an empty table, `/tmp` as new.
    fn reboot(&mut self) {
        let log = std::mem::take(&mut self.log);
        *self = Unit::new();
        self.log = log;
        for i in [0, 16, 8] {
            self.ram.insert(self.target.probes[i], 0);
        }
    }

    /// `mux_sync` killed by hand (`init` does not start it again): no such line in `ps`.
    /// The unit's uptime, its files and `/tmp` are untouched.
    fn kill_mux_sync(&mut self) {
        self.ps = PS.replace("\r\n   44      S     535K     0K  0.0 /bin/mux_sync", "");
    }

    /// `mux_sync` started by hand after [`Unit::kill_mux_sync`]: a new process with a new
    /// pid, the firmware's instruction, an empty table.
    fn start_mux_sync(&mut self, pid: u32) {
        self.ps = format!(
            "{}\r\n{pid:5}      S     535K     0K  0.0 /bin/mux_sync",
            self.ps
        );
        self.pid = pid;
        self.ram.insert(self.target.site, OLD_WORD);
        for i in [0, 16, 8] {
            self.ram.insert(self.target.probes[i], 0);
        }
    }

    fn word(&self, a: u32) -> u32 {
        self.ram.get(&a).copied().unwrap_or(0)
    }

    /// `pokeword`, by the rules of `pokeword.S`, on the stored image.
    fn tool(&mut self, argument: bool) -> String {
        let w = |i: usize| {
            let at = 0x220 + 4 * i;
            u32::from_le_bytes(self.file[at..at + 4].try_into().unwrap())
        };
        let (mode, site, old, new, nchk, nprobe) = (w(1), w(2), w(3), w(4), w(5), w(6));
        let probes = |u: &Unit| -> String {
            (0..nprobe as usize)
                .map(|i| format!(" {:08x}", u.word(w(7 + 40 + i))))
                .collect()
        };
        for i in 0..nchk as usize {
            let (a, want) = (w(7 + 2 * i), w(8 + 2 * i));
            if self.word(a) != want {
                return format!("PKWD C {:08x} {:08x}{}", self.word(a), i, probes(self));
            }
        }
        let found = self.word(site);
        let (state, aux) = if found == new {
            ('A', 0)
        } else if found != old {
            ('X', 0)
        } else if mode == 1 && argument {
            if self.write_fails {
                ('F', found)
            } else {
                self.ram.insert(site, new);
                ('W', found)
            }
        } else {
            ('O', 0)
        };
        format!(
            "PKWD {state} {:08x} {aux:08x}{}",
            self.word(site),
            probes(self)
        )
    }

    fn shell(&mut self, line: &str) -> String {
        let name = "pokeword".to_owned();
        match line {
            "ls /tmp" => self.tmp.iter().cloned().collect::<Vec<_>>().join("\r\n"),
            "cat /proc/version" => self.proc_version.clone(),
            "cat /etc/version" => self.etc_version.clone(),
            "ps" => self.ps.clone(),
            l if l == format!("cat /proc/{}/maps", self.pid) => self
                .maps
                .iter()
                .map(|(a, b)| format!("{a:08x}-{b:08x} rw-p 00000000 00:00 0"))
                .collect::<Vec<_>>()
                .join("\r\n"),
            "chmod 755 /tmp/pokeword" => {
                self.executable = self.tmp.contains(&name);
                String::new()
            }
            "rm /tmp/pokeword" => {
                self.executable = false;
                if self.tmp.remove(&name) {
                    String::new()
                } else {
                    "rm: /tmp/pokeword: No such file or directory".into()
                }
            }
            "/tmp/pokeword" | "/tmp/pokeword w" if self.executable => {
                self.tool(line.ends_with(" w"))
            }
            other => format!("{other}: Permission denied or not found"),
        }
    }

    fn perform(&mut self, op: &Operation) -> Result<Reply, LinkFailure> {
        let n = self.log.len();
        self.log.push(op.describe());
        if let Some((_, f)) = self.fail_at.take_if(|(at, _)| *at == n) {
            if !matches!(op.wire(), Wire::FtpRetrieve { .. } | Wire::FtpStore { .. }) {
                self.logged_in = false;
            }
            return Err(f);
        }
        let garble = self.garble_at.take_if(|at| *at == n).is_some();
        match op.wire() {
            Wire::TelnetLogin { user, password, .. } => {
                assert!(!self.logged_in, "a second session while one is open");
                self.sessions += 1;
                if garble {
                    Ok(Reply::Text("\r\nBlonder Tongue Labor".into()))
                } else if (user, password) == ("Admin", PASSWORD) {
                    self.logged_in = true;
                    Ok(Reply::Text(
                        "\r\nBlonder Tongue Laboratories, Inc.\r\n\r\nSash command shell (version 1.1.1)\r\n/> "
                            .into(),
                    ))
                } else {
                    Ok(Reply::Text("\r\nLogin incorrect\r\nuClinux login: ".into()))
                }
            }
            Wire::TelnetLine { line, .. } => {
                assert!(self.logged_in, "{line} without a session");
                let out = self.shell(line);
                let end = if garble { "" } else { "/> " };
                let body = if out.is_empty() {
                    String::new()
                } else {
                    format!("{out}\r\n")
                };
                Ok(Reply::Text(format!("{line}\r\n{body}{end}")))
            }
            Wire::FtpRetrieve {
                user,
                password,
                path,
                limit,
            } => {
                assert_eq!((user, password), ("Admin", PASSWORD));
                let data = match path {
                    "/bin/mux_sync" => self.binary.clone(),
                    "/tmp/pokeword" => self.file.clone(),
                    other => panic!("fetch of {other}"),
                };
                if data.len() > limit {
                    Err(LinkFailure::TooLong)
                } else {
                    Ok(Reply::Bytes(data))
                }
            }
            Wire::FtpStore { path, data, .. } => {
                assert_eq!(path, "/tmp/pokeword");
                self.tmp.insert("pokeword".into());
                self.file = data.to_vec();
                if self.corrupt_store {
                    *self.file.last_mut().unwrap() ^= 1;
                }
                Ok(Reply::Done)
            }
            Wire::TelnetClose { line } => {
                assert!(line.is_none() || self.logged_in, "exit only at the shell");
                self.logged_in = false;
                Ok(Reply::Done)
            }
        }
    }

    fn clean(&self) -> bool {
        !self.tmp.contains("pokeword") && !self.logged_in
    }

    fn wrote_anything(&self) -> bool {
        self.log
            .iter()
            .any(|l| l.contains("pokeword w") || l.contains("may write"))
    }
}

/// Carries a run out on the unit, stopping it before operation `abort_at` if given.
fn visit_with(unit: &mut Unit, intent: Intent, abort_at: Option<usize>) -> Report {
    let mut run = Run::new(admin(), intent);
    let first = unit.log.len();
    loop {
        if abort_at == Some(unit.log.len() - first) {
            run.abort();
        }
        let Some(op) = run.next_operation() else {
            break;
        };
        assert!(unit.log.len() - first < 60, "the run does not end");
        let reply = unit.perform(&op);
        run.on_reply(reply);
    }
    run.finish()
}

fn visit(unit: &mut Unit) -> Report {
    visit_with(unit, Intent::Patch, None)
}

// ---- the run -------------------------------------------------------------------------------

/// The whole visit to an unpatched unit, operation by operation: nothing is sent that is not
/// in this list.
#[test]
fn an_unpatched_unit_is_patched_with_one_word() {
    let mut u = Unit::new();
    let r = visit(&mut u);
    assert_eq!(
        u.log,
        [
            "telnet login as Admin",
            "telnet: ls /tmp",
            "telnet: cat /proc/version",
            "telnet: cat /etc/version",
            "telnet: ps",
            "telnet: cat /proc/44/maps",
            "ftp: RETR /bin/mux_sync",
            "ftp: STOR /tmp/pokeword (844 bytes, check only)",
            "ftp: RETR /tmp/pokeword",
            "telnet: chmod 755 /tmp/pokeword",
            "telnet: /tmp/pokeword",
            "ftp: STOR /tmp/pokeword (844 bytes, may write)",
            "ftp: RETR /tmp/pokeword",
            "telnet: chmod 755 /tmp/pokeword",
            "telnet: /tmp/pokeword",
            "telnet: /tmp/pokeword w",
            "telnet: /tmp/pokeword",
            "telnet: rm /tmp/pokeword",
            "telnet: ls /tmp",
            "telnet: exit",
        ]
    );
    assert_eq!(r.verdict(), &Verdict::InPlace);
    assert!(
        !r.confirms_cleared(),
        "a visit that wrote has seen no patched pass"
    );
    assert_eq!(
        r.wrote(),
        Some(Written {
            site: 0x00ec_14d4,
            old: 0x100C_90BA,
            new: 0x1182_4224
        })
    );
    // the counters as they were: the first patched pass has not run
    let t = r.table().unwrap();
    assert_eq!((t.largest_counter, t.past_end_bytes), (0x5371, 23_256));
    assert!(!r.left_behind() && u.clean());
    assert_eq!(u.site(), NEW_WORD);
    // only the site changed
    let before = Unit::new();
    let changed: Vec<u32> = u
        .ram
        .iter()
        .filter(|(a, w)| before.word(**a) != **w)
        .map(|(a, _)| *a)
        .collect();
    assert_eq!(changed, [u.target.site]);
}

#[test]
fn a_patched_unit_is_only_looked_at() {
    let mut u = Unit::patched();
    let r = visit(&mut u);
    assert_eq!(
        u.log,
        [
            "telnet login as Admin",
            "telnet: ls /tmp",
            "telnet: cat /proc/version",
            "telnet: cat /etc/version",
            "telnet: ps",
            "telnet: cat /proc/44/maps",
            "ftp: RETR /bin/mux_sync",
            "ftp: STOR /tmp/pokeword (844 bytes, check only)",
            "ftp: RETR /tmp/pokeword",
            "telnet: chmod 755 /tmp/pokeword",
            "telnet: /tmp/pokeword",
            "telnet: rm /tmp/pokeword",
            "telnet: ls /tmp",
            "telnet: exit",
        ]
    );
    assert_eq!((r.verdict(), r.wrote()), (&Verdict::InPlace, None));
    assert!(r.table().unwrap().cleared() && u.clean());
    assert!(r.confirms_cleared());
    // in place with the counters still high (written a moment ago by hand): not yet
    let mut u = Unit::new();
    u.ram.insert(u.target.site, NEW_WORD);
    let r = visit(&mut u);
    assert_eq!((r.verdict(), r.wrote()), (&Verdict::InPlace, None));
    assert!(!r.confirms_cleared());
}

/// A run that is only to look has no writing step, whatever the unit holds.
#[test]
fn a_check_never_writes() {
    let mut u = Unit::new();
    let r = visit_with(&mut u, Intent::Check, None);
    assert_eq!((r.verdict(), r.wrote()), (&Verdict::Unpatched, None));
    assert!(!u.wrote_anything() && u.clean());
    assert_eq!(u.site(), OLD_WORD);
    assert!(!r.table().unwrap().cleared());
    let mut u = Unit::patched();
    let r = visit_with(&mut u, Intent::Check, None);
    assert_eq!(r.verdict(), &Verdict::InPlace);
    assert!(!u.wrote_anything());
}

/// Each guard, alone: the verdict, nothing written, nothing left, the session closed.
#[test]
fn each_guard_refuses_and_nothing_is_written() {
    let refused = |change: &dyn Fn(&mut Unit), uploads: bool| -> Verdict {
        let mut u = Unit::new();
        change(&mut u);
        let site = u.site();
        let r = visit(&mut u);
        assert!(!u.wrote_anything(), "{:?}", u.log);
        assert_eq!(u.site(), site);
        assert!(u.clean() && !r.left_behind(), "{:?}", u.log);
        assert_eq!(r.wrote(), None);
        assert_eq!(
            u.log.iter().any(|l| l.contains("STOR")),
            uploads,
            "{:?}",
            u.log
        );
        assert_eq!(u.log.last().unwrap(), "telnet: exit");
        r.verdict().clone()
    };
    let r = |x: Refusal| Verdict::Refused(x);
    assert_eq!(
        refused(
            &|u| u.proc_version = "uClinux version 2.6.26-rc6 #11805".into(),
            false
        ),
        r(Refusal::Firmware {
            file: "/proc/version"
        })
    );
    assert_eq!(
        refused(
            &|u| u.etc_version = "Altera/nios2 Version 3.2.1".into(),
            false
        ),
        r(Refusal::Firmware {
            file: "/etc/version"
        })
    );
    assert_eq!(
        refused(
            &|u| u.ps += "\r\n  300      S     535K     0K  0.0 /bin/mux_sync",
            false
        ),
        Verdict::Failed(Failure::Process { found: 2 })
    );
    assert_eq!(
        refused(
            &|u| u.ps = u.ps.replace("/bin/mux_sync", "/bin/other"),
            false
        ),
        Verdict::Failed(Failure::Process { found: 0 })
    );
    assert_eq!(
        refused(&|u| u.maps.push((0x70_0000, 0x72_5000)), false),
        r(Refusal::AddressMap { regions: 5 })
    );
    assert_eq!(
        refused(&|u| u.binary[0] ^= 1, false),
        r(Refusal::Binary {
            size: tool::TEST_STAND_IN.len()
        })
    );
    assert_eq!(
        refused(&|u| u.binary = vec![0; tool::MUX_SYNC_SIZE], false),
        r(Refusal::Binary { size: 114_000 })
    );
    // a longer file than mux_sync is not read to its end
    assert!(matches!(
        refused(&|u| u.binary = vec![0; 200_000], false),
        Verdict::Failed(Failure::Link {
            failure: LinkFailure::TooLong,
            ..
        })
    ));
    assert_eq!(
        refused(&|u| u.corrupt_store = true, true),
        Verdict::Failed(Failure::Upload)
    );
    // a nop at the site; the word after it; the first call, not relocated; not a bFLT; not
    // the table
    assert_eq!(
        refused(
            &|u| {
                u.ram.insert(u.target.site, 0x0001_883A);
            },
            true
        ),
        r(Refusal::SiteWord {
            address: 0x00ec_14d4,
            found: 0x0001_883A
        })
    );
    assert_eq!(
        refused(
            &|u| {
                u.ram.insert(u.target.site + 4, 0x0001_883A);
            },
            true
        ),
        r(Refusal::Context {
            index: 11,
            found: 0x0001_883A,
            expected: Some((0x00ec_14d8, 0x1023_883A))
        })
    );
    assert!(matches!(
        refused(
            &|u| {
                u.ram.insert(u.target.site - 0x10, 0x0001_41C0);
            },
            true
        ),
        Verdict::Refused(Refusal::Context { index: 7, .. })
    ));
    assert!(matches!(
        refused(
            &|u| {
                u.ram.insert(0x00ec_0000, 0);
            },
            true
        ),
        Verdict::Refused(Refusal::Context { index: 0, .. })
    ));
    assert!(matches!(
        refused(
            &|u| {
                u.ram.insert(0x003c_0000, 0x24208);
            },
            true
        ),
        Verdict::Refused(Refusal::Context { index: 16, .. })
    ));
}

#[test]
fn a_wrong_password_is_a_refusal_and_no_command_is_sent() {
    let mut u = Unit::new();
    let mut run = Run::new(Credentials::new("Admin", "wrong").unwrap(), Intent::Patch);
    while let Some(op) = run.next_operation() {
        let reply = u.perform(&op);
        run.on_reply(reply);
    }
    assert_eq!(run.finish().verdict(), &Verdict::Refused(Refusal::Login));
    assert_eq!(u.log, ["telnet login as Admin", "telnet: close"]);
}

/// The tool says the store did not read back, or says nothing: the write is not counted as
/// made, and the file is removed.
#[test]
fn a_write_that_is_not_reported_is_a_failure() {
    let mut u = Unit::new();
    u.write_fails = true;
    let r = visit(&mut u);
    assert_eq!(r.verdict(), &Verdict::Failed(Failure::Write { state: 'F' }));
    assert_eq!(r.wrote(), None);
    assert!(u.clean());
}

/// The tool's file left by a visit that broke is removed by the next one, even one that a
/// guard stops before it uploads anything.
#[test]
fn a_file_left_behind_is_removed_by_the_next_visit() {
    let mut u = Unit::new();
    u.tmp.insert("pokeword".into());
    u.etc_version = "something else".into();
    let r = visit(&mut u);
    assert!(matches!(
        r.verdict(),
        Verdict::Refused(Refusal::Firmware { .. })
    ));
    assert!(u.clean() && !r.left_behind());
    assert!(u.log.contains(&"telnet: rm /tmp/pokeword".to_owned()));
}

/// Whatever operation fails, and however: the run ends, never writes after the failure,
/// closes every session it opened, and removes its file, with one new session if the telnet
/// session was the one that broke. When it cannot, the report says the file is left.
#[test]
fn a_failure_at_any_operation_ends_cleanly() {
    for patched in [false, true] {
        let whole = {
            let mut u = if patched {
                Unit::patched()
            } else {
                Unit::new()
            };
            visit(&mut u);
            u.log.len()
        };
        for at in 0..whole {
            for garble in [false, true] {
                let mut u = if patched {
                    Unit::patched()
                } else {
                    Unit::new()
                };
                if garble {
                    // (only a telnet answer can come without its prompt)
                    let mut whole = if patched {
                        Unit::patched()
                    } else {
                        Unit::new()
                    };
                    visit(&mut whole);
                    if whole.log[at].starts_with("ftp") || whole.log[at] == "telnet: exit" {
                        continue;
                    }
                    u.garble_at = Some(at);
                } else {
                    u.fail_at = Some((at, LinkFailure::Timeout));
                }
                let r = visit(&mut u);
                let what = format!("operation {at} (garbled: {garble}): {:?}", u.log);
                assert!(!u.logged_in, "{what}");
                assert_eq!(r.left_behind(), u.tmp.contains("pokeword"), "{what}");
                assert!(!r.left_behind(), "one new session removes it: {what}");
                // nothing but leaving after the failed operation, unless the failure was in
                // the leaving itself
                let after = &u.log[at + 1..];
                assert!(
                    after.iter().all(|l| l == "telnet: rm /tmp/pokeword"
                        || l == "telnet: ls /tmp"
                        || l == "telnet: exit"
                        || l == "telnet: close"
                        || l == "telnet login as Admin"),
                    "{what}"
                );
                assert!(u.sessions <= 2, "{what}");
                match r.verdict() {
                    Verdict::Failed(Failure::Link { .. } | Failure::Garbled { .. }) => {}
                    // the failure came after the verdict: while leaving
                    Verdict::InPlace => assert!(at >= whole - 3, "{what}"),
                    other => panic!("{other:?}: {what}"),
                }
            }
        }
    }
    // and when the new session cannot be made either, the report says so
    let mut u = Unit::new();
    u.fail_at = Some((9, LinkFailure::Connection("reset".into())));
    let mut run = Run::new(admin(), Intent::Patch);
    while let Some(op) = run.next_operation() {
        let reply = if u.log.len() > 9 && matches!(op.wire(), Wire::TelnetLogin { .. }) {
            u.log.push(op.describe());
            Err(LinkFailure::Timeout)
        } else {
            u.perform(&op)
        };
        run.on_reply(reply);
    }
    let r = run.finish();
    assert!(r.left_behind() && u.tmp.contains("pokeword"));
    assert_eq!(u.log.last().unwrap(), "telnet: close");
}

/// The server stopping at any point of a visit: the visit goes to its leaving, removes its
/// file and closes. After the stop nothing is written.
#[test]
fn a_stop_at_any_operation_leaves_nothing() {
    let whole = {
        let mut u = Unit::new();
        visit(&mut u);
        u.log.len()
    };
    for at in 0..=whole {
        let mut u = Unit::new();
        let r = visit_with(&mut u, Intent::Patch, Some(at));
        let what = format!("stopped before operation {at}: {:?}", u.log);
        assert!(u.clean() && !r.left_behind(), "{what}");
        assert!(
            u.log[at.min(u.log.len())..]
                .iter()
                .all(|l| l == "telnet: rm /tmp/pokeword"
                    || l == "telnet: ls /tmp"
                    || l == "telnet: exit"),
            "{what}"
        );
        if at == 0 {
            assert!(u.log.is_empty(), "{what}");
        }
        // stopped before the writing command: the firmware's instruction is still there
        if at <= 15 {
            assert_eq!(u.site(), OLD_WORD, "{what}");
            assert_eq!(r.verdict(), &Verdict::Failed(Failure::Stopped), "{what}");
        }
    }
}

// ---- the patcher ---------------------------------------------------------------------------

const UP: Option<Duration> = Some(Duration::from_secs(1000));

fn patcher() -> Patcher {
    Patcher::new(PatchConfig::default(), secs(0))
}

/// A visit by the patcher's rules: only when due.
fn go(p: &mut Patcher, u: &mut Unit, now: Duration) -> Vec<PatchEvent> {
    assert!(p.due(now, UP), "not due at {now:?}");
    p.begin();
    assert!(!p.due(now, UP), "one visit at a time");
    let r = visit(u);
    p.finished(now, &r)
}

#[test]
fn the_first_visit_waits_for_the_unit() {
    let p = patcher();
    assert!(!p.due(secs(0), None), "not reached");
    assert!(!p.due(secs(5), Some(secs(119))), "just booted");
    assert!(p.due(secs(5), Some(BOOT_SETTLE)));
    assert!(p.due(secs(0), UP));
}

/// Unpatched unit: written, looked at again 75 s later, then every interval; nothing is
/// written again.
#[test]
fn written_then_confirmed_then_checked_on_the_interval() {
    let (mut p, mut u) = (patcher(), Unit::new());
    let ev = go(&mut p, &mut u, secs(10));
    assert!(
        matches!(ev.as_slice(), [PatchEvent::Written { wrote, table: Some(t) }]
        if wrote.site == 0x00ec_14d4 && t.past_end_bytes == 23_256)
    );
    let m = p.metrics(secs(10));
    assert_eq!((m.in_place, m.writes_total), (Some(false), 1));
    assert_eq!(p.next_at(), secs(10) + CONFIRM_DELAY);
    assert!(!p.due(secs(84), UP));
    u.pass();
    u.pass();
    let ev = go(&mut p, &mut u, secs(85));
    assert_eq!(ev, [PatchEvent::TableCleared]);
    let m = p.metrics(secs(100));
    assert_eq!(m.in_place, Some(true));
    assert_eq!(
        (m.seconds_since_check, m.seconds_since_write),
        (Some(15), Some(90))
    );
    assert_eq!(m.runs_total, [1, 1, 0, 0]);
    assert_eq!(m.trouble, None);
    let next = secs(85) + DEFAULT_CHECK_INTERVAL;
    assert_eq!(p.next_at(), next);
    assert!(!p.due(next - secs(1), UP));
    u.log.clear();
    assert_eq!(go(&mut p, &mut u, next), [PatchEvent::TableCleared]);
    assert!(!u.wrote_anything());
    assert_eq!(p.metrics(next).writes_total, 1);
}

/// The instruction is in place and the counters stay high: looked at twice more, then it is
/// trouble at once (the patch is not doing its work), retried with a growing wait.
#[test]
fn a_patch_without_effect_is_trouble() {
    let (mut p, mut u) = (patcher(), Unit::new());
    go(&mut p, &mut u, secs(0));
    // (mux_sync makes no pass: the counters stay)
    assert_eq!(go(&mut p, &mut u, secs(75)), []);
    assert_eq!(go(&mut p, &mut u, secs(150)), []);
    assert_eq!(p.metrics(secs(150)).in_place, Some(false));
    let ev = go(&mut p, &mut u, secs(225));
    assert!(matches!(ev.as_slice(),
        [PatchEvent::Trouble(Trouble::NotEffective(t))] if t.largest_counter == 0x5371));
    assert_eq!(
        p.metrics(secs(225)).trouble,
        Some(TroubleReason::NotEffective)
    );
    assert_eq!(p.next_at(), secs(225) + FIRST_RETRY);
    assert_eq!(go(&mut p, &mut u, secs(285)), [], "raised once");
    assert_eq!(p.next_at(), secs(285) + 2 * FIRST_RETRY);
    // it takes effect after all
    u.pass();
    assert_eq!(
        go(&mut p, &mut u, secs(405)),
        [PatchEvent::TableCleared, PatchEvent::TroubleOver]
    );
    assert_eq!(p.metrics(secs(405)).in_place, Some(true));
}

/// Failed visits: a minute, two, four, ... up to the interval; an alarm from the second in a
/// row; over with the first good visit.
#[test]
fn failures_back_off_and_alarm_from_the_second() {
    let config = PatchConfig {
        enabled: true,
        check_interval: secs(1000),
    };
    let (mut p, mut u) = (Patcher::new(config, secs(0)), Unit::patched());
    let mut now = secs(0);
    let mut waits = Vec::new();
    for n in 0..7 {
        u.fail_at = Some((u.log.len(), LinkFailure::Timeout));
        let ev = go(&mut p, &mut u, now);
        match n {
            1 => assert!(matches!(
                ev.as_slice(),
                [PatchEvent::Trouble(Trouble::Failed(Failure::Link {
                    failure: LinkFailure::Timeout,
                    ..
                }))]
            )),
            _ => assert_eq!(ev, [], "visit {n}"),
        }
        assert!(!p.due(p.next_at() - secs(1), UP));
        waits.push((p.next_at() - now).as_secs());
        now = p.next_at();
    }
    assert_eq!(waits, [60, 120, 240, 480, 960, 1000, 1000]);
    assert_eq!(p.metrics(now).trouble, Some(TroubleReason::Link));
    assert_eq!(p.metrics(now).runs_total, [0, 0, 0, 7]);
    assert_eq!(
        go(&mut p, &mut u, now),
        [PatchEvent::TableCleared, PatchEvent::TroubleOver]
    );
    assert_eq!(p.next_at(), now + secs(1000));
    // one failure alone is no alarm, and the count starts again
    u.fail_at = Some((u.log.len(), LinkFailure::Timeout));
    let now = p.next_at();
    assert_eq!(go(&mut p, &mut u, now), []);
    assert_eq!(p.next_at(), now + FIRST_RETRY);
}

/// A guard that does not hold is reported once, at once, and asked again only an interval
/// later: no visit in between, however often the patcher is asked.
#[test]
fn a_refusal_is_reported_once_and_not_retried_soon() {
    let (mut p, mut u) = (patcher(), Unit::new());
    u.proc_version = "uClinux version 2.6.30".into();
    let ev = go(&mut p, &mut u, secs(0));
    assert_eq!(
        ev,
        [PatchEvent::Trouble(Trouble::Refused(Refusal::Firmware {
            file: "/proc/version"
        }))]
    );
    assert_eq!(p.metrics(secs(1)).in_place, Some(false));
    for t in 1..DEFAULT_CHECK_INTERVAL.as_secs() {
        assert!(!p.due(secs(t), UP), "due after {t} s");
    }
    assert_eq!(
        go(&mut p, &mut u, DEFAULT_CHECK_INTERVAL),
        [],
        "the same: not again"
    );
    // another guard: said
    u.proc_version = Unit::new().proc_version;
    u.maps.pop();
    let ev = go(&mut p, &mut u, 2 * DEFAULT_CHECK_INTERVAL);
    assert_eq!(
        ev,
        [PatchEvent::Trouble(Trouble::Refused(Refusal::AddressMap {
            regions: 3
        }))]
    );
    assert!(!u.wrote_anything());
    // the unit is what it should be again (a boot does that): patched
    u.reboot();
    p.unit_rebooted(secs(100_000));
    let ev = go(&mut p, &mut u, secs(100_000));
    assert!(matches!(ev.as_slice(), [PatchEvent::Written { .. }]));
    u.pass();
    assert_eq!(
        go(&mut p, &mut u, secs(100_075)),
        [PatchEvent::TableCleared, PatchEvent::TroubleOver]
    );
}

/// `mux_sync` killed and started again by hand, the unit not booted (corruption-48 §10, the
/// live test of 2026-12-02): nothing tells the patcher, so the next visit that is due finds
/// it. While there is no `mux_sync` the visits fail (the guard on `ps`), with the alarm from
/// the second; the visit after the new process is up writes the patch, and the one after
/// that ends the trouble. No boot is involved.
#[test]
fn a_mux_sync_started_again_without_a_boot_is_patched_by_the_next_visit() {
    let (mut p, mut u) = (patcher(), Unit::patched());
    assert_eq!(go(&mut p, &mut u, secs(0)), [PatchEvent::TableCleared]);
    u.kill_mux_sync();
    // nothing is due before the interval: the patcher goes on saying "in place"
    let due = DEFAULT_CHECK_INTERVAL;
    assert!(!p.due(due - secs(1), UP));
    assert_eq!(p.metrics(due - secs(1)).in_place, Some(true));
    u.log.clear();
    assert_eq!(go(&mut p, &mut u, due), []);
    assert!(
        !u.log
            .iter()
            .any(|l| l.contains("maps") || l.contains("STOR"))
    );
    assert_eq!(p.metrics(due).trouble, Some(TroubleReason::Process));
    assert_eq!(p.next_at(), due + FIRST_RETRY);
    let ev = go(&mut p, &mut u, due + secs(60));
    assert_eq!(
        ev,
        [PatchEvent::Trouble(Trouble::Failed(Failure::Process {
            found: 0
        }))]
    );
    assert!(!u.wrote_anything() && u.clean());
    assert_eq!(p.next_at(), due + secs(180));
    // started again: another pid, the firmware's instruction
    u.start_mux_sync(560);
    u.pass();
    let ev = go(&mut p, &mut u, due + secs(180));
    assert!(
        matches!(ev.as_slice(), [PatchEvent::Written { wrote, table: Some(t) }]
        if wrote.old == OLD_WORD && wrote.new == NEW_WORD && t.largest_counter == 2)
    );
    assert!(u.log.iter().any(|l| l.contains("/proc/560/maps")));
    // (the new process's table is small, as on the live unit: that is not the patch's doing)
    assert!(!ev.contains(&PatchEvent::TableCleared));
    assert_eq!(p.metrics(due + secs(180)).in_place, Some(false));
    u.pass();
    u.pass();
    assert_eq!(
        go(&mut p, &mut u, due + secs(255)),
        [PatchEvent::TableCleared, PatchEvent::TroubleOver]
    );
    let m = p.metrics(due + secs(255));
    assert_eq!(
        (m.in_place, m.writes_total, m.trouble),
        (Some(true), 1, None)
    );
    assert_eq!(m.runs_total, [2, 1, 0, 2]);
    assert_eq!(p.next_at(), due + secs(255) + DEFAULT_CHECK_INTERVAL);
}

/// A boot: the patch is known gone, a visit is due at once whatever was waited for, and the
/// unit is given its two minutes first.
#[test]
fn a_boot_makes_a_visit_due_at_once() {
    let (mut p, mut u) = (patcher(), Unit::patched());
    go(&mut p, &mut u, secs(0));
    assert_eq!(p.metrics(secs(1)).in_place, Some(true));
    u.reboot();
    p.unit_rebooted(secs(5000));
    assert_eq!(p.metrics(secs(5000)).in_place, Some(false));
    assert!(!p.due(secs(5000), Some(secs(40))));
    assert!(p.due(secs(5080), Some(secs(120))));
    let ev = go(&mut p, &mut u, secs(5080));
    assert!(
        matches!(ev.as_slice(), [PatchEvent::Written { .. }]),
        "{ev:?} {:?}",
        u.log
    );
    // a boot ends a back-off too
    let (mut p, mut u) = (patcher(), Unit::patched());
    for _ in 0..5 {
        u.fail_at = Some((u.log.len(), LinkFailure::Timeout));
        let now = p.next_at();
        go(&mut p, &mut u, now);
    }
    let now = p.next_at() - secs(600);
    assert!(!p.due(now, UP));
    p.unit_rebooted(now);
    assert!(p.due(now, UP));
}

/// The unit boots while a visit is under way: what the visit found is not believed (it may
/// have seen the old `mux_sync`), and the unit is visited again.
#[test]
fn a_boot_during_a_visit_voids_it() {
    // the supervisor sees the boot before the visit ends
    let (mut p, mut u) = (patcher(), Unit::patched());
    p.begin();
    let r = visit(&mut u);
    assert_eq!(r.verdict(), &Verdict::InPlace);
    p.unit_rebooted(secs(20));
    let ev = p.finished(secs(25), &r);
    assert_eq!(ev, [], "not taken as cleared");
    assert_eq!(p.metrics(secs(25)).in_place, Some(false));
    assert!(p.due(secs(25), UP));
    // or after it: the visit broke, and the boot ends the wait
    let (mut p, mut u) = (patcher(), Unit::patched());
    u.fail_at = Some((4, LinkFailure::Connection("reset".into())));
    assert_eq!(go(&mut p, &mut u, secs(0)), []);
    assert!(!p.due(secs(30), UP));
    p.unit_rebooted(secs(30));
    u.reboot();
    assert!(p.due(secs(30), UP));
    let ev = go(&mut p, &mut u, secs(150));
    assert!(matches!(ev.as_slice(), [PatchEvent::Written { .. }]));
    // a write made by a visit a boot voided is still reported
    let (mut p, mut u) = (patcher(), Unit::new());
    p.begin();
    let r = visit(&mut u);
    p.unit_rebooted(secs(3));
    assert!(matches!(
        p.finished(secs(4), &r).as_slice(),
        [PatchEvent::Written { .. }]
    ));
}

#[test]
fn turned_off_nothing_is_visited_and_a_reload_turns_it_on() {
    let off = PatchConfig {
        enabled: false,
        ..PatchConfig::default()
    };
    let mut p = Patcher::new(off, secs(0));
    for t in [0, 100, 1_000_000] {
        assert!(!p.due(secs(t), UP));
    }
    p.unit_rebooted(secs(50));
    assert!(!p.due(secs(50), UP));
    let m = p.metrics(secs(60));
    assert_eq!((m.enabled, m.in_place), (false, None));
    // turned on by a reload: due now
    assert_eq!(p.set_config(PatchConfig::default(), secs(2_000_000)), []);
    assert!(p.due(secs(2_000_000), UP));
    let mut u = Unit::new();
    u.etc_version = "other".into();
    assert!(matches!(
        go(&mut p, &mut u, secs(2_000_000)).as_slice(),
        [PatchEvent::Trouble(_)]
    ));
    // turned off again: the trouble is over, nothing is due
    assert_eq!(
        p.set_config(off, secs(2_000_100)),
        [PatchEvent::TroubleOver]
    );
    assert!(!p.due(secs(9_000_000), UP));
    assert_eq!(p.metrics(secs(9_000_000)).trouble, None);
    assert_eq!(p.set_config(off, secs(2_000_200)), []);
}

#[test]
fn a_reload_of_the_interval_moves_the_next_check() {
    let (mut p, mut u) = (patcher(), Unit::patched());
    go(&mut p, &mut u, secs(0));
    assert_eq!(p.next_at(), DEFAULT_CHECK_INTERVAL);
    let short = PatchConfig {
        enabled: true,
        check_interval: secs(600),
    };
    p.set_config(short, secs(100));
    assert_eq!(p.next_at(), secs(700));
    go(&mut p, &mut u, secs(700));
    assert_eq!(p.next_at(), secs(1300));
    // a longer one applies from the next good check; the one already due stays
    p.set_config(PatchConfig::default(), secs(800));
    assert_eq!(p.next_at(), secs(1300));
    go(&mut p, &mut u, secs(1300));
    assert_eq!(p.next_at(), secs(1300) + DEFAULT_CHECK_INTERVAL);
    // turned off while a visit is under way: its write is still reported, nothing else
    let (mut p, mut u) = (patcher(), Unit::new());
    p.begin();
    let r = visit(&mut u);
    p.set_config(
        PatchConfig {
            enabled: false,
            ..short
        },
        secs(5),
    );
    assert!(matches!(
        p.finished(secs(6), &r).as_slice(),
        [PatchEvent::Written { .. }]
    ));
    assert!(!p.due(secs(1_000_000), UP));
}

#[test]
fn a_file_that_cannot_be_removed_is_trouble_after_two_visits() {
    let (mut p, mut u) = (patcher(), Unit::patched());
    // the session breaks at `rm`, and the new one cannot be made
    let mut broken = |p: &mut Patcher, now: Duration| {
        p.begin();
        let mut run = Run::new(admin(), Intent::Patch);
        let mut n = 0;
        while let Some(op) = run.next_operation() {
            n += 1;
            let reply = if n >= 12 && !matches!(op.wire(), Wire::TelnetClose { .. }) {
                u.logged_in = false;
                Err(LinkFailure::Timeout)
            } else {
                u.perform(&op)
            };
            run.on_reply(reply);
        }
        let r = run.finish();
        assert!(r.left_behind());
        p.finished(now, &r)
    };
    // the table is known cleared all the same; the file is the trouble
    assert_eq!(broken(&mut p, secs(0)), [PatchEvent::TableCleared]);
    assert_eq!(p.next_at(), FIRST_RETRY);
    assert_eq!(
        broken(&mut p, secs(60)),
        [
            PatchEvent::TableCleared,
            PatchEvent::Trouble(Trouble::LeftBehind)
        ]
    );
    let ev = go(&mut p, &mut u, secs(180));
    assert_eq!(ev, [PatchEvent::TableCleared, PatchEvent::TroubleOver]);
    assert!(u.clean());
}

// ---- the controller's wiring ---------------------------------------------------------------

fn controller(mode: crate::supervisor::ReconcileMode, limit_h: u64) -> Controller {
    let desired = crate::plan::DesiredState {
        rf: crate::plan::testing::live_plan(),
        streams: crate::plan::StreamTable::new(),
        programs: Default::default(),
    };
    let supervisor = SupervisorConfig {
        mode,
        table_uncleared_limit: Some(secs(limit_h * 3600)),
        ..SupervisorConfig::default()
    };
    Controller::new(
        crate::types::Accounts {
            admin: admin(),
            read_only: Some(Credentials::new("Guest", "guest").unwrap()),
        },
        crate::client::ClientConfig::default(),
        supervisor,
        desired,
        secs(0),
    )
    .with_table_patch(PatchConfig::default(), secs(0))
}

/// A visit through the controller, when it gives one.
fn supervise(c: &mut Controller, u: &mut Unit, now: Duration) -> Option<Vec<Action>> {
    let mut run = c.table_patch_run(now)?;
    while let Some(op) = run.next_operation() {
        let reply = u.perform(&op);
        run.on_reply(reply);
    }
    Some(c.table_patch_finished(now, &run.finish()))
}

fn uncleared(actions: &[Action]) -> bool {
    actions
        .iter()
        .any(|a| matches!(a, Action::Alarm(Alarm::ProgramTableUncleared { .. })))
}

/// Report mode governs the web forms; the patch is applied all the same. The unit here has
/// been up for 100 hours: the table's alarm is raised, the patch is written, and once its
/// effect is seen the alarm clears and stays clear while the checks go on.
#[test]
fn report_mode_patches_and_the_tables_alarm_follows() {
    use crate::supervisor::ReconcileMode;
    let mut c = controller(ReconcileMode::Report, 24);
    let mut u = Unit::new();
    assert!(supervise(&mut c, &mut u, secs(0)).is_none(), "not reached");
    c.supervisor_mut().test_reach(secs(1), secs(360_000));
    assert!(uncleared(&c.next(secs(2)).actions));
    assert_eq!(
        c.supervisor().metrics().seconds_since_table_reset,
        Some(360_001)
    );
    let acts = supervise(&mut c, &mut u, secs(3)).unwrap();
    assert!(
        matches!(acts.as_slice(), [Action::TablePatchWritten { wrote, .. }]
        if wrote.new == NEW_WORD)
    );
    assert!(supervise(&mut c, &mut u, secs(4)).is_none());
    let m = &c.supervisor().metrics().table_patch;
    assert_eq!(
        (m.enabled, m.in_place, m.writes_total),
        (true, Some(false), 1)
    );
    u.pass();
    assert_eq!(supervise(&mut c, &mut u, secs(78)).unwrap(), []);
    let acts = c.next(secs(79)).actions;
    assert_eq!(acts, [Action::Clear(AlarmKey::ProgramTableUncleared)]);
    let m = c.supervisor().metrics();
    assert_eq!(m.seconds_since_table_reset, Some(1));
    assert_eq!(m.table_patch.in_place, Some(true));
    // a day and a half of checks: the time uncleared never passes an interval, no alarm
    let mut t = 80;
    while t < 130_000 {
        c.supervisor_mut().test_reach(secs(t), secs(360_000 + t));
        let mut acts = c.next(secs(t)).actions;
        acts.extend(supervise(&mut c, &mut u, secs(t)).unwrap_or_default());
        assert!(!uncleared(&acts), "at {t} s");
        let since = c.supervisor().metrics().seconds_since_table_reset.unwrap();
        assert!(since <= DEFAULT_CHECK_INTERVAL.as_secs() + 30, "{since}");
        u.pass();
        t += 30;
    }
    assert_eq!(
        c.supervisor().metrics().table_patch.runs_total,
        [7, 1, 0, 0]
    );
    assert!(u.log.iter().filter(|l| l.contains("pokeword w")).count() == 1);
}

/// The loud case: a unit that cannot be patched (another firmware) while its table grows.
/// The refusal is an alarm at once; the table's own alarm joins it at the limit and stays.
#[test]
fn a_unit_that_cannot_be_patched_is_loud() {
    use crate::supervisor::ReconcileMode;
    let mut c = controller(ReconcileMode::Report, 24);
    let mut u = Unit::new();
    u.proc_version = "uClinux version 2.6.30".into();
    c.supervisor_mut().test_reach(secs(0), secs(3600));
    assert_eq!(c.next(secs(1)).actions, []);
    let acts = supervise(&mut c, &mut u, secs(1)).unwrap();
    assert_eq!(
        acts,
        [Action::Alarm(Alarm::TablePatchTrouble(Trouble::Refused(
            Refusal::Firmware {
                file: "/proc/version"
            }
        )))]
    );
    let m = c.supervisor().metrics();
    assert_eq!(m.alarms_active, 1);
    assert_eq!(m.table_patch.trouble, Some(TroubleReason::Firmware));
    let mut raised = None;
    let mut t = 30;
    while t < 100_000 {
        c.supervisor_mut().test_reach(secs(t), secs(3600 + t));
        let mut acts = c.next(secs(t)).actions;
        acts.extend(supervise(&mut c, &mut u, secs(t)).unwrap_or_default());
        if uncleared(&acts) {
            raised.get_or_insert(t);
        }
        t += 30;
    }
    // 24 h of uptime: 23 h after the first reading
    assert_eq!(raised, Some(23 * 3600 + 30));
    assert_eq!(c.supervisor().metrics().alarms_active, 2);
    assert!(!u.wrote_anything());
    // four visits in 28 hours, not a loop
    assert_eq!(
        c.supervisor().metrics().table_patch.runs_total,
        [0, 0, 5, 0]
    );
}

/// The supervisor sees the uptime fall: the patch is applied again once the unit has been
/// up for two minutes.
#[test]
fn a_reboot_seen_by_the_supervisor_brings_the_patch_back() {
    use crate::supervisor::ReconcileMode;
    let mut c = controller(ReconcileMode::Apply, 24);
    let mut u = Unit::patched();
    c.supervisor_mut().test_reach(secs(0), secs(500_000));
    assert_eq!(supervise(&mut c, &mut u, secs(1)).unwrap(), []);
    assert!(supervise(&mut c, &mut u, secs(2)).is_none());
    // the unit boots; the next page shows 40 s of uptime
    u.reboot();
    let acts = c.supervisor_mut().test_reach(secs(1000), secs(40));
    assert!(matches!(
        acts.as_slice(),
        [Action::Alarm(Alarm::Rebooted { .. })]
    ));
    c.next(secs(1000));
    assert_eq!(c.supervisor().metrics().table_patch.in_place, Some(false));
    assert!(supervise(&mut c, &mut u, secs(1001)).is_none(), "41 s up");
    assert!(supervise(&mut c, &mut u, secs(1079)).is_none());
    let acts = supervise(&mut c, &mut u, secs(1080)).unwrap();
    assert!(matches!(
        acts.as_slice(),
        [Action::TablePatchWritten { .. }]
    ));
    assert_eq!(u.site(), NEW_WORD);
}

#[test]
fn nothing_is_visited_while_paused_unreachable_or_without_the_account() {
    use crate::supervisor::ReconcileMode;
    let mut u = Unit::new();
    let mut c = controller(ReconcileMode::Report, 24);
    c.supervisor_mut().test_reach(secs(0), secs(5000));
    c.supervisor_mut().pause(secs(600));
    assert!(supervise(&mut c, &mut u, secs(10)).is_none());
    assert!(supervise(&mut c, &mut u, secs(599)).is_none());
    assert!(supervise(&mut c, &mut u, secs(600)).is_some());
    // turned off by a reload, and on again
    let off = PatchConfig {
        enabled: false,
        ..PatchConfig::default()
    };
    c.set_table_patch(off, secs(700));
    assert!(supervise(&mut c, &mut u, secs(100_000)).is_none());
    assert!(!c.supervisor().metrics().table_patch.enabled);
    c.set_table_patch(PatchConfig::default(), secs(100_001));
    assert!(supervise(&mut c, &mut u, secs(100_001)).is_some());
    // a controller made without the patch never visits
    let desired = crate::plan::DesiredState {
        rf: crate::plan::testing::live_plan(),
        streams: crate::plan::StreamTable::new(),
        programs: Default::default(),
    };
    let mut c = Controller::new(
        crate::types::Accounts {
            admin: admin(),
            read_only: None,
        },
        crate::client::ClientConfig::default(),
        SupervisorConfig::default(),
        desired,
        secs(0),
    );
    c.supervisor_mut().test_reach(secs(0), secs(5000));
    assert!(c.table_patch_run(secs(10)).is_none());
    assert!(u.log.len() < 100);
}

/// Every series of the patch, by name.
#[test]
fn the_patchs_series() {
    use crate::supervisor::ReconcileMode;
    let mut c = controller(ReconcileMode::Report, 24);
    let mut u = Unit::patched();
    c.supervisor_mut().test_reach(secs(0), secs(5000));
    supervise(&mut c, &mut u, secs(1)).unwrap();
    c.next(secs(61));
    let samples = c.supervisor().metrics().samples(&Default::default());
    let value = |name: &str, label: Option<&str>| {
        samples
            .iter()
            .find(|s| s.name == name && s.labels.first().map(|(_, v)| v.as_str()) == label)
            .map(|s| s.value)
    };
    assert_eq!(value("device_table_patch_enabled", None), Some(1.0));
    assert_eq!(value("device_table_patch_in_place", None), Some(1.0));
    assert_eq!(
        value("device_table_patch_seconds_since_check", None),
        Some(60.0)
    );
    assert_eq!(value("device_table_patch_seconds_since_write", None), None);
    assert_eq!(value("device_table_patch_writes_total", None), Some(0.0));
    assert_eq!(
        value("device_table_patch_runs_total", Some("in_place")),
        Some(1.0)
    );
    assert_eq!(
        value("device_table_patch_runs_total", Some("failed")),
        Some(0.0)
    );
    assert_eq!(
        value("device_table_patch_trouble", Some("firmware")),
        Some(0.0)
    );
    assert_eq!(value("device_seconds_since_table_reset", None), Some(60.0));
    assert_eq!(
        samples
            .iter()
            .filter(|s| s.name == "device_table_patch_trouble")
            .count(),
        TroubleReason::ALL.len()
    );
    let _ = NPROBE;
}
