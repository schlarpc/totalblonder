//! The controller (supervisor + client) against the offline fake device on a simulated clock.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

mod common;

use std::time::Duration;

use common::{FakeDevice, secs};
use tb_eqam::client::{ClientConfig, Next};
use tb_eqam::controller::Controller;
use tb_eqam::pages::eventlog::EventAlarm;
use tb_eqam::plan::{DesiredState, ModulePlan, RfPlan, SlotConfig, StreamTable};
use tb_eqam::supervisor::{Action, Alarm, AlarmKey, HaltReason, ReconcileMode, SupervisorConfig};
use tb_eqam::types::{Accounts, Credentials, FirstChannel, OutputLevel, QamMap, QamMode, Slot};
use tb_eqam::write::{WriteKind, WriteOutcome};
use tb_eqam::{Method, TransportFailure};

fn live_plan() -> RfPlan {
    let m = |ch| ModulePlan {
        first_channel: FirstChannel::new(ch).unwrap(),
        qam: QamMode::Qam256B,
        map: QamMap::Std,
        carriers_on: [true; 4],
    };
    RfPlan::new(OutputLevel::new(40).unwrap(), [m(2), m(10), m(6), m(140)]).unwrap()
}

fn one_stream() -> StreamTable {
    StreamTable::new()
        .with(
            Slot::new(1).unwrap(),
            SlotConfig::Assigned {
                url: "UDP://239.10.0.1:5000".parse().unwrap(),
            },
        )
        .unwrap()
}

fn admin_only() -> Accounts {
    Accounts {
        admin: Credentials::new("Admin", "pass").unwrap(),
        read_only: None,
    }
}

struct Sim {
    ctl: Controller,
    dev: FakeDevice,
    now: Duration,
    actions: Vec<(Duration, Action)>,
    /// (start, end) of every request.
    times: Vec<(Duration, Duration)>,
}

impl Sim {
    fn new(
        mode: ReconcileMode,
        streams: StreamTable,
        dev: FakeDevice,
        tweak: impl FnOnce(&mut SupervisorConfig),
    ) -> Self {
        Self::with_plan(mode, live_plan(), streams, dev, tweak)
    }

    fn with_plan(
        mode: ReconcileMode,
        rf: RfPlan,
        streams: StreamTable,
        dev: FakeDevice,
        tweak: impl FnOnce(&mut SupervisorConfig),
    ) -> Self {
        Self::with_accounts(admin_only(), mode, rf, streams, dev, tweak)
    }

    /// Polling as the Guest, writing as the Administrator.
    fn guest(
        streams: StreamTable,
        dev: FakeDevice,
        tweak: impl FnOnce(&mut SupervisorConfig),
    ) -> Self {
        let accounts = Accounts {
            read_only: Some(Credentials::new("Guest", "guest").unwrap()),
            ..admin_only()
        };
        Self::with_accounts(
            accounts,
            ReconcileMode::Apply,
            live_plan(),
            streams,
            dev,
            tweak,
        )
    }

    fn with_accounts(
        accounts: Accounts,
        mode: ReconcileMode,
        rf: RfPlan,
        streams: StreamTable,
        dev: FakeDevice,
        tweak: impl FnOnce(&mut SupervisorConfig),
    ) -> Self {
        let mut cfg = SupervisorConfig {
            mode,
            ..SupervisorConfig::default()
        };
        tweak(&mut cfg);
        let ctl = Controller::new(
            accounts,
            ClientConfig::default(),
            cfg,
            DesiredState {
                rf,
                streams,
                programs: Default::default(),
            },
            Duration::ZERO,
        );
        Sim {
            ctl,
            dev,
            now: Duration::ZERO,
            actions: vec![],
            times: vec![],
        }
    }

    fn advance(&mut self, to: Duration) {
        let to = to.max(self.now + Duration::from_millis(1));
        self.dev.uptime += to - self.now;
        self.now = to;
    }

    fn run_until(&mut self, end: Duration, mut tamper: impl FnMut(&mut FakeDevice, Duration)) {
        while self.now < end {
            tamper(&mut self.dev, self.now);
            let step = self.ctl.next(self.now);
            let now = self.now;
            self.actions
                .extend(step.actions.into_iter().map(|a| (now, a)));
            let resp = match step.next {
                Next::Send(req) => Some(self.dev.handle(req)),
                Next::WaitUntil(t) => {
                    self.advance(t.min(end));
                    None
                }
                Next::Idle => {
                    self.advance(end);
                    None
                }
                Next::AwaitingResponse => panic!("synchronous driver never leaves a request out"),
            };
            if let Some(r) = resp {
                let start = self.now;
                self.advance(self.now + Duration::from_millis(200));
                self.times.push((start, self.now));
                let now = self.now;
                let a = self.ctl.on_response(now, r);
                self.actions.extend(a.into_iter().map(|a| (now, a)));
            }
        }
    }

    fn alarms(&self) -> Vec<&Alarm> {
        self.actions
            .iter()
            .filter_map(|(_, a)| {
                if let Action::Alarm(x) = a {
                    Some(x)
                } else {
                    None
                }
            })
            .collect()
    }

    fn count(&self, target: &str) -> usize {
        self.dev.targets().iter().filter(|t| *t == target).count()
    }
}

#[test]
fn polls_on_schedule_one_request_at_a_time_and_spaced() {
    let mut s = Sim::new(
        ReconcileMode::Report,
        StreamTable::new(),
        FakeDevice::surveyed(),
        |_| {},
    );
    s.run_until(secs(3600), |_, _| {});
    // Every 30 s for status; every 5 min for the rest; one login.
    let status = s.count("GET status.cgi");
    assert!((118..=122).contains(&status), "{status}");
    for m in 1..=4 {
        let q = s.count(&format!("GET qamconfig.cgi?slotNumber={m}"));
        assert!((12..=13).contains(&q), "{q}");
    }
    assert!((12..=13).contains(&s.count("GET debug.cgi")));
    assert_eq!(s.count("GET login.cgi"), 1);
    assert_eq!(s.count("POST login.cgi"), 1);
    for w in s.times.windows(2) {
        assert!(
            w[1].0 >= w[0].1 + secs(1),
            "requests closer than 1 s: {w:?}"
        );
    }
    assert!(s.dev.posts().is_empty());
    // No drift against the surveyed unit; the boot-time reconcile line is reported once.
    let alarms = s.alarms();
    assert_eq!(alarms.len(), 1, "{alarms:?}");
    assert!(matches!(
        alarms[0],
        Alarm::EventLog(EventAlarm::ConfigFileReconcile, _)
    ));
    assert!(s.ctl.client().refused().is_empty());
    let m = s.ctl.supervisor().metrics();
    assert!(m.reachable);
    assert_eq!(m.rf_locked, [Some(true); 4]);
    assert_eq!(m.overflow_total, [Some(0); 16]);
    assert_eq!(m.drift_items, 0);
    let samples = m.samples(s.ctl.client().refused());
    assert!(samples.iter().any(|x| x.name == "device_uptime_seconds"));
    assert!(
        samples
            .iter()
            .any(|x| x.name == "device_rf_locked" && x.value == 1.0)
    );
}

#[test]
fn report_mode_alarms_on_drift_and_never_writes() {
    let mut s = Sim::new(
        ReconcileMode::Report,
        one_stream(),
        FakeDevice::surveyed(),
        |_| {},
    );
    s.run_until(secs(3600), |_, _| {});
    assert!(s.dev.posts().is_empty());
    let drift: Vec<_> = s
        .alarms()
        .into_iter()
        .filter(|a| matches!(a, Alarm::Drift(_)))
        .collect();
    assert_eq!(drift.len(), 1);
    let Alarm::Drift(items) = drift[0] else {
        unreachable!()
    };
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|(k, _)| *k == WriteKind::StreamTable));
    assert_eq!(s.ctl.supervisor().metrics().drift_items, 2);
}

#[test]
fn apply_mode_fixes_drift_once_after_confirmation() {
    let mut s = Sim::new(
        ReconcileMode::Apply,
        one_stream(),
        FakeDevice::surveyed(),
        |_| {},
    );
    s.run_until(secs(3600), |_, _| {});
    let posts = s.dev.posts();
    assert_eq!(posts.len(), 1, "{:?}", s.dev.targets());
    assert_eq!(posts[0].target, "/cgi-bin/statusedit.cgi");
    assert_eq!(
        s.dev.rows[0],
        ("UDP://239.10.0.1:5000".to_owned(), "TB1".to_owned())
    );
    let logged: Vec<_> = s
        .actions
        .iter()
        .filter_map(|(t, a)| {
            if let Action::WriteLogged(r) = a {
                Some((*t, r))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].1.outcome, WriteOutcome::Verified);
    // Confirmed on the second status poll (~30 s), not the first.
    assert!(
        logged[0].0 >= secs(30) && logged[0].0 < secs(120),
        "{:?}",
        logged[0].0
    );
    assert_eq!(
        s.ctl
            .supervisor()
            .metrics()
            .writes_total
            .get(&WriteKind::StreamTable),
        Some(&1)
    );
    assert_eq!(s.ctl.supervisor().metrics().drift_items, 0);
}

#[test]
fn an_assigned_slot_without_input_alarms_until_it_arrives() {
    let slot = Slot::new(1).unwrap();
    let mut s = Sim::new(
        ReconcileMode::Apply,
        one_stream(),
        FakeDevice::surveyed(),
        |_| {},
    );
    s.run_until(secs(600), |_, _| {});
    let absent = |s: &Sim| {
        s.alarms()
            .into_iter()
            .filter(|a| **a == Alarm::InputAbsent(slot))
            .count()
    };
    assert_eq!(absent(&s), 1, "raised once, not on every poll");
    s.dev.present = vec![1];
    s.run_until(secs(700), |_, _| {});
    assert!(
        s.actions
            .iter()
            .any(|(_, a)| *a == Action::Clear(AlarmKey::InputAbsent(slot)))
    );
    assert_eq!(s.ctl.supervisor().metrics().alarms_active, 0);
}

#[test]
fn rf_drift_is_applied_as_the_four_module_sequence() {
    let mut dev = FakeDevice::surveyed();
    dev.modules[3].on[2] = false; // someone turned carrier 15 off
    let mut s = Sim::new(ReconcileMode::Apply, StreamTable::new(), dev, |_| {});
    s.run_until(secs(1800), |_, _| {});
    let posts: Vec<_> = s.dev.posts().iter().map(|p| p.target.clone()).collect();
    assert_eq!(posts, vec!["/cgi-bin/qamconfig.cgi"; 4]);
    assert_eq!(s.dev.modules[3].on, [true; 4]);
    assert_eq!(
        s.ctl
            .supervisor()
            .metrics()
            .writes_total
            .get(&WriteKind::RfPlan),
        Some(&1)
    );
}

/// Every RF setting the forms expose is the plan's, and drift in any of them is written
/// back as the four-module sequence: the level, a module's QAM mode, channel plan and first
/// channel, a carrier switched off, and a carrier the plan has off (its slot unused) that is
/// on.
#[test]
fn rf_settings_that_drifted_are_written_back() {
    let m = |ch, on| ModulePlan {
        first_channel: FirstChannel::new(ch).unwrap(),
        qam: QamMode::Qam256B,
        map: QamMap::Std,
        carriers_on: on,
    };
    // carrier 16 unused: off in the plan
    let plan = RfPlan::new(
        OutputLevel::new(40).unwrap(),
        [
            m(2, [true; 4]),
            m(10, [true; 4]),
            m(6, [true; 4]),
            m(140, [true, true, true, false]),
        ],
    )
    .unwrap();
    let mut dev = FakeDevice::surveyed();
    dev.level = 35;
    dev.modules[1].qam = 0; // 64-QAM
    dev.modules[1].map = 12; // HRC
    dev.modules[2].first = 14;
    dev.modules[0].on[1] = false;
    let mut s = Sim::with_plan(ReconcileMode::Apply, plan, StreamTable::new(), dev, |_| {});
    s.run_until(secs(1800), |_, _| {});
    let posts: Vec<_> = s.dev.posts().iter().map(|p| p.target.clone()).collect();
    assert_eq!(
        posts,
        vec!["/cgi-bin/qamconfig.cgi"; 4],
        "{:?}",
        s.dev.targets()
    );
    assert_eq!(s.dev.level, 40);
    assert_eq!((s.dev.modules[1].qam, s.dev.modules[1].map), (1, 10));
    assert_eq!(s.dev.modules[2].first, 6);
    assert_eq!(s.dev.modules[0].on, [true; 4]);
    assert_eq!(s.dev.modules[3].on, [true, true, true, false]);
    assert_eq!(s.ctl.supervisor().metrics().drift_items, 0);
    assert!(s.ctl.supervisor().halted().is_none());
}

/// The box is this server's whole (SPEC §10.2): a slot of the plan that holds a stream under
/// another name is written over, a slot the plan holds no stream in is cleared whatever it is
/// named, Pro:Idiom found on is turned off, and the RF plan is written with them. One
/// reconcile does it all, and the next polls find nothing to do.
#[test]
fn a_slot_with_a_foreign_name_is_cleared() {
    let mut dev = FakeDevice::surveyed();
    dev.rows[0] = ("UDP://239.20.0.1:5000".into(), "LAB1".into());
    dev.rows[2] = ("UDP://239.20.0.3:5000".into(), "LAB3".into());
    dev.rows[15] = ("RTP://10.0.0.9:1234".into(), "ESPN".into());
    dev.pro_idiom[6] = true;
    dev.modules[3].on[2] = false;
    let mut s = Sim::new(ReconcileMode::Apply, one_stream(), dev, |_| {});
    s.run_until(secs(3600), |_, _| {});
    let mut posts: Vec<_> = s.dev.posts().iter().map(|p| p.target.clone()).collect();
    posts.dedup();
    assert_eq!(
        posts,
        ["/cgi-bin/qamconfig.cgi", "/cgi-bin/statusedit.cgi"],
        "{:?}",
        s.dev.targets()
    );
    assert_eq!(
        s.dev.rows[0],
        ("UDP://239.10.0.1:5000".to_owned(), "TB1".to_owned())
    );
    for n in 1..16 {
        assert_eq!(
            s.dev.rows[n],
            (String::new(), String::new()),
            "slot {}",
            n + 1
        );
    }
    assert_eq!(s.dev.pro_idiom, [false; 16]);
    assert_eq!(s.dev.modules[3].on, [true; 4]);
    assert_eq!(s.ctl.supervisor().metrics().drift_items, 0);
    assert!(s.ctl.supervisor().halted().is_none());
    let logged = s
        .actions
        .iter()
        .filter(|(_, a)| matches!(a, Action::WriteLogged(r) if r.outcome == WriteOutcome::Verified))
        .count();
    assert_eq!(logged, 2, "one write of each form");
}

/// Report mode is a dry run: with drift in every form (a foreign slot, an unused slot that
/// holds a stream, Pro:Idiom, the RF plan) it reports all of it once and posts nothing.
#[test]
fn report_mode_writes_nothing_whatever_differs() {
    let mut dev = FakeDevice::surveyed();
    dev.rows[2] = ("UDP://239.20.0.3:5000".into(), "LAB3".into());
    dev.pro_idiom[6] = true;
    dev.level = 35;
    dev.modules[3].on[2] = false;
    let mut s = Sim::new(ReconcileMode::Report, one_stream(), dev, |_| {});
    s.run_until(secs(2 * 86_400), |_, _| {});
    assert!(s.dev.posts().is_empty(), "{:?}", s.dev.targets());
    let drift: Vec<_> = s
        .alarms()
        .into_iter()
        .filter_map(|a| match a {
            Alarm::Drift(d) => Some(d),
            _ => None,
        })
        .collect();
    assert_eq!(drift.len(), 1, "raised once");
    let what: Vec<&str> = drift[0].iter().map(|(_, m)| m.what.as_str()).collect();
    for w in [
        "slot 1 url",
        "slot 3 url",
        "slot 3 name",
        "slot 7 Pro:Idiom",
        "output level",
        "slot 15 carrier",
    ] {
        assert!(what.contains(&w), "{w} not in {what:?}");
    }
}

/// The reconcile loop writes the two forms of the plan and nothing else: whatever drifts,
/// no request reaches the host plumbing (`admin.cgi` but its one bare read, `network.cgi`,
/// `mode.cgi`, `time.cgi`, `eas.cgi`, `config.cgi`, `license.cgi`), and the only posts are
/// the login, `statusedit.cgi` and `qamconfig.cgi`. Run over two days with the box changed
/// behind the supervisor's back every hour, in every form.
#[test]
fn host_plumbing_is_never_written_by_the_reconcile_loop() {
    let mut s = Sim::new(
        ReconcileMode::Apply,
        one_stream(),
        FakeDevice::surveyed(),
        |c| c.same_drift_limit = 1_000,
    );
    s.run_until(secs(2 * 86_400), |dev, now| {
        if now.as_secs() % 3600 < 2 {
            dev.rows[3] = ("UDP://239.20.0.4:5000".into(), "LAB4".into());
            dev.level = 30;
            dev.modules[2].on[0] = false;
            dev.pro_idiom[0] = true;
        }
    });
    assert!(!s.dev.posts().is_empty(), "the drift was written");
    for l in &s.dev.log {
        let page = l
            .target
            .trim_start_matches("/cgi-bin/")
            .split('?')
            .next()
            .unwrap()
            .to_owned();
        match l.method {
            Method::Post => assert!(
                ["login.cgi", "statusedit.cgi", "qamconfig.cgi"].contains(&page.as_str()),
                "posted {}",
                l.target
            ),
            Method::Get => assert!(
                [
                    "login.cgi",
                    "status.cgi",
                    "statusedit.cgi",
                    "qamconfig.cgi",
                    "streaminfo.cgi",
                    "diagnostic.cgi",
                    "debug.cgi",
                    "errorlog.cgi",
                    "admin.cgi",
                ]
                .contains(&page.as_str()),
                "read {}",
                l.target
            ),
        }
        assert!(
            !l.target.contains("btn")
                && l.fields
                    .iter()
                    .all(|(k, _)| !k.starts_with("btn") || k == "btnSave" || k == "btnSubmit"),
            "{l:?}"
        );
    }
    assert!(s.ctl.client().refused().is_empty());
}

/// A write that does not read back is an error that stops writes until a person resumes
/// them (`HaltReason::WriteFailed`, raised once): it is not tried again, however long the
/// drift stands. The box here takes the post and changes nothing.
#[test]
fn a_failed_read_back_is_reported_not_retried() {
    let mut dev = FakeDevice::surveyed();
    dev.ignore_writes = true;
    let mut s = Sim::new(ReconcileMode::Apply, one_stream(), dev, |_| {});
    s.run_until(secs(2 * 86_400), |_, _| {});
    assert_eq!(s.dev.posts().len(), 1, "{:?}", s.dev.targets());
    let halted: Vec<_> = s
        .alarms()
        .into_iter()
        .filter(|a| matches!(a, Alarm::WritesHalted(_)))
        .collect();
    assert_eq!(halted.len(), 1);
    let Alarm::WritesHalted(HaltReason::WriteFailed(r)) = halted[0] else {
        panic!("{halted:?}")
    };
    assert!(
        matches!(&r.outcome, WriteOutcome::Failed(tb_eqam::write::WriteError::ReadBack(mm)) if !mm.is_empty()),
        "{r:?}"
    );
    // the drift stays reported; polls go on at their pace
    assert!(s.ctl.supervisor().halted().is_some());
    assert!(s.ctl.supervisor().metrics().drift_items > 0);
    let status = s.count("GET status.cgi");
    assert!(status < 2 * 86_400 / 30 + 10, "{status}");
    // resumed by a person: written once more, and stopped again
    let acts = s.ctl.supervisor_mut().resume_writes();
    assert_eq!(acts, [Action::Clear(AlarmKey::WritesHalted)]);
    let now = s.now;
    s.run_until(now + secs(3600), |_, _| {});
    assert_eq!(s.dev.posts().len(), 2);
    assert!(s.ctl.supervisor().halted().is_some());
}

#[test]
fn same_drift_returning_after_three_reapplies_halts_writes() {
    // Slow polls keep the two simulated days short; the limits do not depend on them.
    let mut s = Sim::new(
        ReconcileMode::Apply,
        one_stream(),
        FakeDevice::surveyed(),
        |c| {
            c.status_interval = secs(120);
            c.slow_interval = secs(3600);
        },
    );
    // Something else clears slot 1 two minutes after every write.
    let mut set_at: Option<Duration> = None;
    s.run_until(secs(2 * 86_400), |dev, now| {
        if dev.rows[0].0.is_empty() {
            set_at = None;
        } else if set_at.is_none() {
            set_at = Some(now);
        } else if now >= set_at.unwrap() + secs(120) {
            dev.rows[0] = (String::new(), String::new());
        }
    });
    let posts: Vec<Duration> = s
        .actions
        .iter()
        .filter_map(|(t, a)| match a {
            Action::WriteLogged(r) if r.posts > 0 => Some(*t),
            _ => None,
        })
        .collect();
    assert_eq!(posts.len(), 3, "{posts:?}");
    for w in posts.windows(2) {
        assert!(
            w[1] - w[0] >= secs(600),
            "reconciles closer than 10 min: {posts:?}"
        );
    }
    let halted: Vec<_> = s
        .alarms()
        .into_iter()
        .filter(|a| matches!(a, Alarm::WritesHalted(_)))
        .collect();
    assert_eq!(halted.len(), 1);
    assert!(matches!(
        halted[0],
        Alarm::WritesHalted(HaltReason::SameDriftReturned {
            kind: WriteKind::StreamTable,
            ..
        })
    ));
    assert!(s.ctl.supervisor().halted().is_some());
    assert!(
        s.actions
            .iter()
            .any(|(_, a)| matches!(a, Action::RateLimited { .. }))
    );
}

#[test]
fn at_most_three_reconciles_per_day() {
    let mut s = Sim::new(
        ReconcileMode::Apply,
        one_stream(),
        FakeDevice::surveyed(),
        |c| {
            c.same_drift_limit = 100;
            c.status_interval = secs(120);
            c.slow_interval = secs(3600);
        },
    );
    let mut set_at: Option<Duration> = None;
    s.run_until(secs(86_400 - 600), |dev, now| {
        if dev.rows[0].0.is_empty() {
            set_at = None;
        } else if set_at.is_none() {
            set_at = Some(now);
        } else if now >= set_at.unwrap() + secs(120) {
            dev.rows[0] = (String::new(), String::new());
        }
    });
    assert_eq!(s.dev.posts().len(), 3);
}

#[test]
fn reboot_triggers_a_full_comparison_and_event_log_alarms_again() {
    let mut s = Sim::new(
        ReconcileMode::Report,
        StreamTable::new(),
        FakeDevice::surveyed(),
        |_| {},
    );
    s.run_until(secs(400), |_, _| {});
    let before = s
        .alarms()
        .iter()
        .filter(|a| matches!(a, Alarm::EventLog(..)))
        .count();
    assert_eq!(
        before, 1,
        "the boot line is reported once, not on every poll"
    );
    let lines = |s: &Sim| {
        s.actions
            .iter()
            .filter(|(_, a)| matches!(a, Action::EventLogLine(_)))
            .count()
    };
    let shown = s.dev.event_lines.len();
    assert!(shown > 0);
    assert_eq!(lines(&s), shown, "every line passed on once");
    let n0 = s.dev.log.len();
    // Reboot: uptime restarts, the RAM log is rebuilt with the same lines.
    s.dev.uptime = secs(40);
    s.run_until(secs(480), |_, _| {});
    assert!(
        s.alarms()
            .iter()
            .any(|a| matches!(a, Alarm::Rebooted { .. }))
    );
    let after: Vec<String> = s.dev.targets()[n0..].to_vec();
    for p in [
        "GET qamconfig.cgi?slotNumber=1",
        "GET qamconfig.cgi?slotNumber=4",
        "GET streaminfo.cgi",
        "GET diagnostic.cgi",
        "GET debug.cgi",
        "GET errorlog.cgi",
    ] {
        assert!(
            after.iter().any(|t| t == p),
            "{p} not re-read after reboot: {after:?}"
        );
    }
    assert_eq!(
        s.alarms()
            .iter()
            .filter(|a| matches!(a, Alarm::EventLog(..)))
            .count(),
        2
    );
    assert_eq!(lines(&s), 2 * shown, "and once more after the reboot");
    let m = s.ctl.supervisor().metrics();
    assert!(m.seconds_since_table_reset.unwrap() < 200);
}

#[test]
fn the_uncleared_table_alarms_and_clears_when_known_cleared() {
    let mut dev = FakeDevice::surveyed();
    dev.uptime = secs(86_400 - 120);
    let mut s = Sim::new(ReconcileMode::Report, StreamTable::new(), dev, |c| {
        c.table_uncleared_limit = Some(secs(86_400))
    });
    s.run_until(secs(60), |_, _| {});
    assert!(
        !s.alarms()
            .iter()
            .any(|a| matches!(a, Alarm::ProgramTableUncleared { .. }))
    );
    s.run_until(secs(300), |_, _| {});
    assert!(
        s.alarms()
            .iter()
            .any(|a| matches!(a, Alarm::ProgramTableUncleared { .. }))
    );
    let now = s.now;
    s.ctl.supervisor_mut().note_table_cleared(now);
    s.run_until(now + secs(60), |_, _| {});
    assert!(
        s.actions
            .iter()
            .any(|(_, a)| *a == Action::Clear(AlarmKey::ProgramTableUncleared))
    );
}

#[test]
fn nothing_is_written_outside_mpts() {
    let mut dev = FakeDevice::surveyed();
    dev.mpts = false;
    let mut s = Sim::new(ReconcileMode::Apply, one_stream(), dev, |_| {});
    s.run_until(secs(3600), |_, _| {});
    assert!(s.dev.posts().is_empty());
    assert!(s.alarms().iter().any(|a| matches!(a, Alarm::NotMpts(_))));
}

#[test]
fn logged_out_relogs_and_repeats_the_read() {
    let mut dev = FakeDevice::surveyed();
    dev.logout_after = Some(6);
    let mut s = Sim::new(ReconcileMode::Report, StreamTable::new(), dev, |_| {});
    s.run_until(secs(120), |_, _| {});
    assert_eq!(s.count("POST login.cgi"), 2);
    assert!(!s.alarms().iter().any(|a| matches!(a, Alarm::Unreachable)));
}

#[test]
fn reads_are_retried_once_and_unreachable_is_raised_and_cleared() {
    let dev = FakeDevice::surveyed();
    // Login page, login post, then status times out once: retried, no failure.
    let mut s = Sim::new(ReconcileMode::Report, StreamTable::new(), dev, |_| {});
    s.run_until(secs(2), |_, _| {});
    s.dev.failures = vec![TransportFailure::Timeout];
    s.run_until(secs(40), |_, _| {});
    assert!(!s.alarms().iter().any(|a| matches!(a, Alarm::Unreachable)));
    // Now everything times out for a while.
    s.dev.failures = vec![TransportFailure::Timeout; 40];
    s.run_until(secs(300), |_, _| {});
    assert!(s.alarms().iter().any(|a| matches!(a, Alarm::Unreachable)));
    assert!(!s.ctl.supervisor().metrics().reachable);
    s.run_until(secs(600), |_, _| {});
    assert!(
        s.actions
            .iter()
            .any(|(_, a)| *a == Action::Clear(AlarmKey::Unreachable))
    );
    // Posts were never retried (there were none) and nothing was refused.
    assert!(
        s.dev
            .log
            .iter()
            .all(|l| l.method == Method::Get || l.target.contains("login"))
    );
}

#[test]
fn pause_stops_polling() {
    let mut s = Sim::new(
        ReconcileMode::Report,
        StreamTable::new(),
        FakeDevice::surveyed(),
        |_| {},
    );
    s.run_until(secs(60), |_, _| {});
    let n = s.dev.log.len();
    let now = s.now;
    s.ctl.supervisor_mut().pause(now + secs(1800));
    s.run_until(now + secs(1799), |_, _| {});
    assert_eq!(s.dev.log.len(), n);
    s.run_until(now + secs(1900), |_, _| {});
    assert!(s.dev.log.len() > n);
}

#[test]
fn a_stray_statusedit_observation_does_not_start_polling_it() {
    use tb_eqam::ReadPage;
    use tb_eqam::client::{ClientEvent, Job, Observation};
    use tb_eqam::supervisor::Supervisor;
    let desired = DesiredState {
        rf: live_plan(),
        streams: StreamTable::new(),
        programs: Default::default(),
    };
    let mut sup = Supervisor::new(SupervisorConfig::default(), desired, Duration::ZERO);
    assert_eq!(sup.tick(Duration::ZERO).len(), 10);
    let o = Observation::parse(ReadPage::StatusEdit, common::STATUS_EDIT).unwrap();
    sup.on_event(secs(1), ClientEvent::Observed(Box::new(o)));
    let later = sup.tick(secs(10_000));
    assert!(!later.contains(&Action::Job(Job::Read(ReadPage::StatusEdit))));
}

mod live_pages {
    //! Pages captured from the live box on 2026-11-27, slot 1 carrying two slates.
    use super::*;
    use tb_eqam::ReadPage;
    use tb_eqam::client::{ClientEvent, Observation};
    use tb_eqam::pages::streaminfo::{DetectedEs, DetectedProgram};
    use tb_eqam::supervisor::Supervisor;

    const STREAM_INFO: &[u8] = include_bytes!("fixtures/streaminfo.cgi_stream1.html");
    const DIAGNOSTIC: &[u8] = include_bytes!("fixtures/diagnostic.cgi_stream1.html");
    const DEBUG: &[u8] = include_bytes!("fixtures/debug.cgi_stream1.html");

    /// Program `n` as the server lays it out (SPEC §7.1), audio at `audio`.
    fn program(n: u16, audio: u16) -> DetectedProgram {
        let base = 0x30 + 0x10 * (n - 1);
        DetectedProgram {
            pmt_pid: base,
            program_number: n,
            streams: vec![
                DetectedEs {
                    pid: audio,
                    kind: "AC3 Audio".into(),
                },
                DetectedEs {
                    pid: base + 1,
                    kind: "MPEG-2 Video".into(),
                },
            ],
        }
    }

    fn sup(programs: Vec<DetectedProgram>) -> Supervisor {
        let desired = DesiredState {
            rf: live_plan(),
            streams: one_stream(),
            programs: [(Slot::new(1).unwrap(), programs)].into(),
        };
        Supervisor::new(SupervisorConfig::default(), desired, Duration::ZERO)
    }

    fn feed(s: &mut Supervisor, at: u64, page: ReadPage, body: &[u8]) -> Vec<Action> {
        let o = Observation::parse(page, body).unwrap();
        s.on_event(secs(at), ClientEvent::Observed(Box::new(o)))
    }

    fn alarms(actions: &[Action]) -> Vec<&Alarm> {
        actions
            .iter()
            .filter_map(|a| match a {
                Action::Alarm(al) => Some(al),
                _ => None,
            })
            .collect()
    }

    /// Defect B: while the admin page, as last read, shows a mode other than Manual, apply
    /// mode asks for no write, and the alarm stands; Manual clears it and the write is asked
    /// for. (The write's own visit reads the page again before it writes:
    /// `a_write_needs_manual_mode_in_its_own_session`.)
    #[test]
    fn apply_mode_writes_nothing_while_the_admin_page_shows_automatic() {
        use tb_eqam::client::Job;
        use tb_eqam::supervisor::ReconcileMode;
        const STATUS: &[u8] = include_bytes!("fixtures/status.cgi.html");
        const ADMIN: &[u8] = include_bytes!("fixtures/admin.cgi.html");
        let cfg = SupervisorConfig {
            mode: ReconcileMode::Apply,
            ..SupervisorConfig::default()
        };
        let desired = DesiredState {
            rf: live_plan(),
            streams: one_stream(),
            programs: Default::default(),
        };
        let mut s = Supervisor::new(cfg, desired, Duration::ZERO);
        assert!(
            s.tick(Duration::ZERO)
                .contains(&Action::Job(Job::Read(ReadPage::Admin)))
        );
        let writes = |a: &[Action]| {
            a.iter()
                .filter(|a| matches!(a, Action::Job(Job::WriteStreams(_))))
                .count()
        };
        // Automatic: an alarm.
        let auto = String::from_utf8_lossy(ADMIN)
            .replace("<option value=\"0\">", "<option selected value=\"0\">")
            .replace("<option selected value=\"1\">", "<option value=\"1\">");
        let out = feed(&mut s, 1, ReadPage::Admin, auto.as_bytes());
        assert!(matches!(alarms(&out).as_slice(), [Alarm::NotManualMode(_)]));
        // The surveyed page has no streams: drift on two polls, and no write.
        feed(&mut s, 2, ReadPage::Status, STATUS);
        feed(&mut s, 32, ReadPage::Status, STATUS);
        assert_eq!(writes(&s.tick(secs(33))), 0);
        // Manual: cleared, and the write goes ahead.
        let out = feed(&mut s, 35, ReadPage::Admin, ADMIN);
        assert!(out.contains(&Action::Clear(AlarmKey::NotManualMode)));
        assert_eq!(writes(&s.tick(secs(36))), 1);
    }

    #[test]
    fn one_absent_poll_is_not_an_alarm_two_are() {
        // Slots 1 and 9 assigned and green (2026-11-27, just after slot 9 was written).
        const STATUS: &[u8] = include_bytes!("fixtures/status.cgi_slots1_9.html");
        let s9 = Slot::new(9).unwrap();
        let streams = one_stream()
            .with(
                s9,
                SlotConfig::Assigned {
                    url: "UDP://239.10.0.9:5000".parse().unwrap(),
                },
            )
            .unwrap();
        let desired = DesiredState {
            rf: live_plan(),
            streams,
            programs: Default::default(),
        };
        let mut s = Supervisor::new(SupervisorConfig::default(), desired, Duration::ZERO);
        let text = String::from_utf8_lossy(STATUS);
        let at = text.find("TB9").unwrap();
        let red = format!(
            "{}{}",
            &text[..at],
            text[at..].replacen("#00FF00", "#FF0000", 1)
        );
        let absent = |out: &[Action]| alarms(out).iter().any(|a| **a == Alarm::InputAbsent(s9));
        assert!(!absent(&feed(&mut s, 1, ReadPage::Status, red.as_bytes())));
        assert!(absent(&feed(&mut s, 31, ReadPage::Status, red.as_bytes())));
        assert!(!absent(&feed(&mut s, 61, ReadPage::Status, red.as_bytes())));
        let out = feed(&mut s, 91, ReadPage::Status, STATUS);
        assert!(out.contains(&Action::Clear(AlarmKey::InputAbsent(s9))));
        // Present, absent once, present: nothing.
        assert!(!absent(&feed(
            &mut s,
            121,
            ReadPage::Status,
            red.as_bytes()
        )));
        assert!(!absent(&feed(&mut s, 151, ReadPage::Status, STATUS)));
    }

    #[test]
    fn stream_info_with_two_streams_parses() {
        let p = tb_eqam::pages::streaminfo::StreamInfoPage::parse(include_bytes!(
            "fixtures/streaminfo.cgi_slots1_9.html"
        ))
        .unwrap();
        assert_eq!(p.streams.len(), 2);
        assert_eq!(p.streams[1].index, 9);
        use tb_eqam::pages::streaminfo::normalized;
        assert_eq!(
            normalized(&p.streams[1].programs),
            normalized(&[program(1, 0x34)])
        );
    }

    #[test]
    fn stream_info_matching_the_lineup_raises_nothing() {
        // Listed in the opposite order to the page: the comparison does not care.
        let mut s = sup(vec![program(2, 0x44), program(1, 0x34)]);
        let out = feed(&mut s, 1, ReadPage::StreamInfo, STREAM_INFO);
        assert!(alarms(&out).is_empty(), "{out:?}");
    }

    #[test]
    fn stream_info_mismatch_is_raised_once_and_cleared() {
        let slot = Slot::new(1).unwrap();
        // The configuration expects a second audio track the box does not see.
        let mut extra = program(2, 0x44);
        extra.streams.push(DetectedEs {
            pid: 0x45,
            kind: "AC3 Audio".into(),
        });
        let mut s = sup(vec![program(1, 0x34), extra]);
        let out = feed(&mut s, 1, ReadPage::StreamInfo, STREAM_INFO);
        match alarms(&out).as_slice() {
            [
                Alarm::ProgramsMismatch {
                    slot: sl,
                    expected,
                    detected,
                },
            ] => {
                assert_eq!(*sl, slot);
                assert_eq!(expected[1].streams.len(), 3);
                assert_eq!(detected[1].streams.len(), 2);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(s.metrics().alarms_active, 1);
        assert!(alarms(&feed(&mut s, 400, ReadPage::StreamInfo, STREAM_INFO)).is_empty());
        let fixed = DesiredState {
            rf: live_plan(),
            streams: one_stream(),
            programs: [(slot, vec![program(1, 0x34), program(2, 0x44)])].into(),
        };
        s.set_desired(fixed, secs(500));
        let out = feed(&mut s, 501, ReadPage::StreamInfo, STREAM_INFO);
        assert!(out.contains(&Action::Clear(AlarmKey::ProgramsMismatch(slot))));
        assert_eq!(s.metrics().alarms_active, 0);
    }

    #[test]
    fn ts_sync_errors_alarm_when_they_rise() {
        let slot = Slot::new(1).unwrap();
        let mut s = sup(vec![]);
        assert!(alarms(&feed(&mut s, 1, ReadPage::Diagnostic, DIAGNOSTIC)).is_empty());
        assert_eq!(s.metrics().ts_sync_errors[0], Some(0));
        let worse =
            String::from_utf8_lossy(DIAGNOSTIC).replace("#C0C0C0\">0</td>", "#C0C0C0\">7</td>");
        let out = feed(&mut s, 300, ReadPage::Diagnostic, worse.as_bytes());
        assert_eq!(
            alarms(&out),
            [&Alarm::TsSyncErrors {
                slot,
                count: 7,
                previous: 0
            }]
        );
        // Unchanged: nothing more.
        assert!(alarms(&feed(&mut s, 600, ReadPage::Diagnostic, worse.as_bytes())).is_empty());
    }

    #[test]
    fn oversubscription_text_raises_and_clears() {
        let slot = Slot::new(1).unwrap();
        let mut s = sup(vec![]);
        let over = String::from_utf8_lossy(DIAGNOSTIC)
            .replace("bgcolor=\"#COCOCO\"></td>", "bgcolor=\"#FF0000\">Yes</td>");
        let out = feed(&mut s, 1, ReadPage::Diagnostic, over.as_bytes());
        assert_eq!(alarms(&out), [&Alarm::Oversubscribed(slot, "Yes".into())]);
        let out = feed(&mut s, 300, ReadPage::Diagnostic, DIAGNOSTIC);
        assert!(out.contains(&Action::Clear(AlarmKey::Oversubscribed(slot))));
    }

    #[test]
    fn debug_counters_reach_the_samples() {
        let mut s = sup(vec![]);
        feed(&mut s, 1, ReadPage::Debug, DEBUG);
        let m = s.metrics();
        assert_eq!(m.timestamp_errors[0], Some(83));
        assert_eq!(m.overflow_total[0], Some(0));
        let samples = m.samples(&Default::default());
        let get = |name: &str, carrier: &str| {
            samples
                .iter()
                .find(|x| x.name == name && x.labels == [("carrier", carrier.to_owned())])
                .map(|x| x.value)
        };
        assert_eq!(get("device_timestamp_errors_total", "1"), Some(83.0));
        assert_eq!(get("device_timestamp_errors_total", "9"), Some(0.0));
        assert_eq!(
            samples
                .iter()
                .filter(|x| x.name == "device_refused_total")
                .count(),
            9
        );
    }
}

/// A reload's desired state (SPEC §13.4): a carrier added fills its slot, and apply mode
/// writes it once confirmed; a carrier taken off empties its slot, and apply mode clears it.
/// A slot no carrier names is cleared whatever it holds (here `LAB3`, at the first write).
/// Report mode writes nothing and reports the drift.
#[test]
fn a_reloaded_desired_state_is_written_whole() {
    let two = one_stream()
        .with(
            Slot::new(2).unwrap(),
            SlotConfig::Assigned {
                url: "UDP://239.10.0.2:5000".parse().unwrap(),
            },
        )
        .unwrap();
    let desired = |streams: StreamTable| DesiredState {
        rf: live_plan(),
        streams,
        programs: Default::default(),
    };
    let dev = || {
        let mut d = FakeDevice::surveyed();
        d.rows[2] = ("UDP://239.20.0.3:5000".into(), "LAB3".into());
        d
    };
    let mut s = Sim::new(ReconcileMode::Apply, one_stream(), dev(), |_| {});
    s.run_until(secs(1800), |_, _| {});
    assert_eq!(s.dev.posts().len(), 1, "{:?}", s.dev.targets());
    assert_eq!(s.dev.rows[2], (String::new(), String::new()));
    // carrier 2 added
    let now = s.now;
    s.ctl
        .supervisor_mut()
        .set_desired(desired(two.clone()), now);
    s.run_until(secs(5400), |_, _| {});
    let posts: Vec<_> = s.dev.posts().iter().map(|p| p.target.clone()).collect();
    assert_eq!(posts.len(), 2, "{posts:?}");
    assert!(
        posts.iter().all(|p| p == "/cgi-bin/statusedit.cgi"),
        "{posts:?}"
    );
    assert_eq!(
        s.dev.rows[1],
        ("UDP://239.10.0.2:5000".to_owned(), "TB2".to_owned())
    );
    // carrier 2 taken off: its slot is cleared
    let now = s.now;
    s.ctl
        .supervisor_mut()
        .set_desired(desired(one_stream()), now);
    s.run_until(secs(9000), |_, _| {});
    assert_eq!(s.dev.posts().len(), 3, "{:?}", s.dev.targets());
    assert_eq!(s.dev.rows[1], (String::new(), String::new()));
    assert_eq!(s.ctl.supervisor().metrics().drift_items, 0);
    // report mode: the added slot is drift, reported, never written
    let mut s = Sim::new(ReconcileMode::Report, one_stream(), dev(), |_| {});
    s.run_until(secs(600), |_, _| {});
    let now = s.now;
    s.ctl.supervisor_mut().set_desired(desired(two), now);
    s.run_until(secs(3600), |_, _| {});
    assert!(s.dev.posts().is_empty(), "{:?}", s.dev.targets());
    assert!(s.alarms().iter().any(|a| matches!(a, Alarm::Drift(_))));
}

// The accounts (SPEC §10.2 "Logins"): with a read-only account the pages are polled in one
// Guest session, kept for the supervisor's life, and the Administrator logs in only to write
// and to check the configuration mode, and logs out after each.

/// One request as the box saw it: `GET page` / `POST page`, `logout` for a logout, and the
/// account whose session it carried (the login post: its user name).
fn seen(l: &common::Logged) -> (String, String) {
    let page = l
        .target
        .trim_start_matches("/cgi-bin/")
        .split('?')
        .next()
        .unwrap()
        .to_owned();
    let what = if l.target.contains("logout=1") {
        "logout".to_owned()
    } else {
        format!(
            "{} {page}",
            if l.method == Method::Get {
                "GET"
            } else {
                "POST"
            }
        )
    };
    let user = match (&l.user, l.method) {
        (Some(u), _) => u.clone(),
        (None, Method::Post) if page == "login.cgi" => l
            .fields
            .iter()
            .find(|(k, _)| k == "txtUserName")
            .map_or(String::new(), |(_, v)| v.clone()),
        _ => String::new(),
    };
    (what, user)
}

/// The Administrator's visits: each from its login post to its logout (or to the end of the
/// log), as `seen` lines.
fn admin_visits(dev: &FakeDevice) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = Vec::new();
    let mut open = false;
    for l in &dev.log {
        let (what, user) = seen(l);
        if what == "POST login.cgi" && user == "Admin" {
            out.push(vec![]);
            open = true;
        }
        if open && let Some(v) = out.last_mut() {
            if what == "GET login.cgi" {
                continue;
            }
            assert_eq!(
                user, "Admin",
                "a request of another account inside a visit: {v:?}"
            );
            v.push(what.clone());
        }
        if what == "logout" && user == "Admin" {
            open = false;
        }
    }
    out
}

/// With a Guest account, every page but the admin page is polled in one Guest session, logged
/// in once and kept; the admin page is read in a brief Administrator visit at start and then
/// once an hour, each logged out at once; nothing is written to a box that is as planned.
#[test]
fn polls_go_out_in_one_guest_session_and_the_admin_visits_briefly() {
    let mut s = Sim::guest(StreamTable::new(), FakeDevice::surveyed(), |_| {});
    s.run_until(secs(2 * 3600 + 60), |_, _| {});
    let lines: Vec<(String, String)> = s.dev.log.iter().map(seen).collect();
    let guest_logins = lines
        .iter()
        .filter(|(w, u)| w == "POST login.cgi" && u == "Guest")
        .count();
    assert_eq!(guest_logins, 1, "one Guest session, kept");
    for (what, user) in &lines {
        if what.starts_with("GET ") && what != "GET login.cgi" && what != "GET admin.cgi" {
            assert_eq!(user, "Guest", "{what} polled as {user:?}");
        }
        if what == "GET admin.cgi" {
            assert_eq!(user, "Admin");
        }
    }
    let status = lines
        .iter()
        .filter(|(w, u)| w == "GET status.cgi" && u == "Guest")
        .count();
    assert!(status > 200, "{status}");
    // at 0 s, 1 h and 2 h: log in, read the admin page, log out
    let visits = admin_visits(&s.dev);
    assert_eq!(visits.len(), 3, "{visits:?}");
    for v in &visits {
        assert_eq!(v, &["POST login.cgi", "GET admin.cgi", "logout"]);
    }
    assert!(
        !s.dev.admin_logged_in(),
        "the Administrator is logged out between visits"
    );
    assert!(s.dev.posts().is_empty());
    assert!(s.ctl.client().refused().is_empty());
    assert!(
        !s.alarms()
            .iter()
            .any(|a| matches!(a, Alarm::NotManualMode(_)))
    );
    // the server stops: the Guest session is logged out too
    let bye = s.ctl.end(s.now);
    assert_eq!(bye.len(), 1);
    s.dev.handle(&bye[0]).unwrap();
    assert!(s.dev.sessions.is_empty(), "{:?}", s.dev.sessions);
}

/// A write that is due logs in as the Administrator, reads the admin page (Manual), writes
/// the form, reads it and the status page back, and logs out; the Guest session polls on and
/// is never used to write.
#[test]
fn a_due_write_is_one_administrator_visit_logged_out_after() {
    let mut s = Sim::guest(one_stream(), FakeDevice::surveyed(), |_| {});
    s.run_until(secs(600), |_, _| {});
    let visits = admin_visits(&s.dev);
    assert_eq!(
        visits.len(),
        2,
        "the check at start, and the write: {visits:?}"
    );
    assert_eq!(visits[0], ["POST login.cgi", "GET admin.cgi", "logout"]);
    assert_eq!(
        visits[1],
        [
            "POST login.cgi",
            "GET admin.cgi",
            "GET statusedit.cgi",
            "POST statusedit.cgi",
            "GET statusedit.cgi",
            "GET status.cgi",
            "logout",
        ]
    );
    assert!(!s.dev.admin_logged_in());
    assert_eq!(
        s.dev.rows[0],
        ("UDP://239.10.0.1:5000".to_owned(), "TB1".to_owned())
    );
    for p in s.dev.posts() {
        assert_eq!(p.user.as_deref(), Some("Admin"), "{p:?}");
    }
    assert!(s.dev.by("Guest").iter().all(|l| l.method == Method::Get));
    assert_eq!(s.ctl.supervisor().metrics().drift_items, 0);
}

/// Defect B in the write's own session: the admin page read at start showed Manual, then the
/// mode changed; the write's visit reads it again, sees Automatic, posts nothing, raises the
/// alarm and logs out. Nothing is asked again until a later check sees Manual (an hour on);
/// then the write goes through.
#[test]
fn a_write_needs_manual_mode_in_its_own_session() {
    let mut s = Sim::guest(one_stream(), FakeDevice::surveyed(), |_| {});
    s.run_until(secs(25), |_, _| {});
    assert_eq!(
        admin_visits(&s.dev).len(),
        1,
        "the check at start saw Manual"
    );
    s.dev.manual = false;
    s.run_until(secs(1800), |_, _| {});
    assert!(s.dev.posts().is_empty(), "{:?}", s.dev.targets());
    let visits = admin_visits(&s.dev);
    assert_eq!(
        visits.last().unwrap(),
        &["POST login.cgi", "GET admin.cgi", "logout"],
        "{visits:?}"
    );
    assert_eq!(visits.len(), 2, "no write asked for again: {visits:?}");
    assert!(
        s.alarms()
            .iter()
            .any(|a| matches!(a, Alarm::NotManualMode(_)))
    );
    assert!(
        !s.alarms()
            .iter()
            .any(|a| matches!(a, Alarm::WritesHalted(_)))
    );
    assert!(!s.dev.admin_logged_in());
    s.dev.manual = true;
    s.run_until(secs(3600 + 600), |_, _| {});
    assert_eq!(s.dev.posts().len(), 1, "{:?}", s.dev.targets());
    assert!(
        s.actions
            .iter()
            .any(|(_, a)| *a == Action::Clear(AlarmKey::NotManualMode))
    );
}

/// A person holds the Administrator session: the check at start leaves them be; a due write
/// waits, with the alarm saying so, while the Guest polls go on; after the wait it takes the
/// session over (today's yield), writes, and the alarm clears.
#[test]
fn a_person_at_the_box_makes_the_write_wait() {
    let mut dev = FakeDevice::surveyed();
    dev.person_admin = true;
    let mut s = Sim::guest(one_stream(), dev, |_| {});
    s.run_until(secs(600), |_, _| {});
    assert!(s.dev.posts().is_empty());
    assert_eq!(s.dev.people_logged_out, 0);
    assert!(admin_visits(&s.dev).is_empty(), "no Administrator login");
    let waiting: Vec<_> = s
        .alarms()
        .into_iter()
        .filter(|a| matches!(a, Alarm::WriteWaitingForAdmin { .. }))
        .collect();
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    let Alarm::WriteWaitingForAdmin { until } = waiting[0] else {
        unreachable!()
    };
    assert!((secs(900)..secs(1000)).contains(until), "{until:?}");
    let polled = s.count("GET status.cgi");
    assert!(polled > 15, "the polls go on: {polled}");
    s.run_until(secs(1200), |_, _| {});
    assert_eq!(s.dev.people_logged_out, 1, "taken over after the wait");
    assert_eq!(s.dev.posts().len(), 1);
    assert!(
        s.actions
            .iter()
            .any(|(_, a)| *a == Action::Clear(AlarmKey::WriteWaitingForAdmin))
    );
    assert!(!s.dev.admin_logged_in());
}

/// A pause holds the writes and the Administrator's logins, not the Guest's polls; when it
/// ends, the write goes through.
#[test]
fn a_pause_holds_the_writes_and_the_admin_not_the_guest_polls() {
    let mut s = Sim::guest(one_stream(), FakeDevice::surveyed(), |_| {});
    s.ctl.supervisor_mut().pause(secs(1800));
    s.run_until(secs(1790), |_, _| {});
    assert!(s.dev.posts().is_empty());
    assert!(admin_visits(&s.dev).is_empty());
    assert!(s.count("GET status.cgi") > 50);
    s.run_until(secs(2400), |_, _| {});
    assert_eq!(s.dev.posts().len(), 1, "{:?}", s.dev.targets());
}

/// Without a read-only account everything is the Administrator's, as before: one login, kept,
/// the admin page polled in it and read again before the write, no logout while running.
#[test]
fn without_a_guest_account_the_administrator_does_everything() {
    let mut s = Sim::new(
        ReconcileMode::Apply,
        one_stream(),
        FakeDevice::surveyed(),
        |_| {},
    );
    s.run_until(secs(3600), |_, _| {});
    let lines: Vec<(String, String)> = s.dev.log.iter().map(seen).collect();
    assert_eq!(s.count("POST login.cgi"), 1);
    assert!(!lines.iter().any(|(w, _)| w == "logout"));
    for (what, user) in &lines {
        if what != "GET login.cgi" {
            assert_eq!(user, "Admin", "{what}");
        }
    }
    let post = lines
        .iter()
        .position(|(w, _)| w == "POST statusedit.cgi")
        .unwrap();
    let reads: Vec<&str> = lines[..post].iter().map(|(w, _)| w.as_str()).collect();
    assert_eq!(
        reads[reads.len() - 2..],
        ["GET admin.cgi", "GET statusedit.cgi"],
        "the write read the admin page first"
    );
    // the admin page every 5 minutes, and once more for the write
    let admin = s.count("GET admin.cgi");
    assert!((13..=15).contains(&admin), "{admin}");
    assert_eq!(s.dev.posts().len(), 1);
}
