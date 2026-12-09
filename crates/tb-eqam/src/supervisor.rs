//! The supervisor (SPEC §10.2): a pure state machine fed by parsed polls and the desired
//! state. It decides what to read and when, detects drift, applies it in `apply` mode within
//! the write limits, raises alarms, and keeps the device metrics (SPEC §11.3). Its outputs are
//! [`Action`]s; it does no I/O.
//!
//! Times are `Duration`s since the adapter's start. Every sum of two of them here saturates:
//! an uptime from the device is bounded by its type ([`Uptime`]), but intervals come from the
//! configuration and `now` from the caller, and no value of either may panic the thread.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Duration;

use crate::client::{ClientEvent, Job, Observation, ReadError};
use crate::pages::ParseError;
use crate::pages::debug::{DebugPage, InputFpga, StreamCounter};
use crate::pages::diagnostic::DiagnosticPage;
use crate::pages::eventlog::{self, EventAlarm, EventLine};
use crate::pages::qamconfig::LockState;
use crate::pages::status::{InputState, ModuleState, StatusPage};
use crate::pages::streaminfo::{DetectedProgram, StreamInfoPage, normalized};
use crate::plan::DesiredState;
use crate::request::ReadPage;
use crate::session::SessionEvent;
use crate::types::{RfModule, Slot, TsMode, Uptime};
use crate::write::{
    Mismatch, WriteError, WriteKind, WriteOutcome, WriteReport, module_mismatches,
    rf_status_mismatches, stream_mismatches,
};

/// `apply` (the default) or `report` (SPEC §10.2). The box is this server's whole: in apply
/// mode the supervisor writes back whatever of it differs from the plan. Report mode is the
/// same supervisor with its writes taken out: a dry run, kept for bringing up a box whose
/// state is not known, and for watching a box with the read-only account while a person
/// holds the single Administrator session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileMode {
    /// Detect and alarm; never write.
    Report,
    /// Rewrite the affected form, within the limits.
    Apply,
}

/// Supervisor settings (SPEC §10.2, §10.4, §13.2 `[device]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupervisorConfig {
    /// Report or apply.
    pub mode: ReconcileMode,
    /// `status.cgi` poll interval (30 s).
    pub status_interval: Duration,
    /// Interval of the other pages (5 min).
    pub slow_interval: Duration,
    /// At most one reconcile per this period (10 min).
    pub min_reconcile_gap: Duration,
    /// At most this many reconciles per 24 h (3).
    pub max_reconciles_per_day: u32,
    /// The same drift may be re-applied this many times; when it returns once more, writes
    /// stop and an alarm is raised (3).
    pub same_drift_limit: u32,
    /// A drift must be seen on this many consecutive polls before it is applied (2).
    pub confirm_polls: u32,
    /// An uptime this much below the expected value means a reboot (60 s).
    pub reboot_tolerance: Duration,
    /// Alarm when `mux_sync`'s program table has not been known to be cleared for this long
    /// (SPEC §10.4): since the unit's boot, or since the last check that found the
    /// program-table patch in place and working, whichever is later. `None`: no alarm.
    pub table_uncleared_limit: Option<Duration>,
    /// Consecutive failed status reads before the device is declared unreachable (3).
    pub unreachable_after: u32,
    /// How often the configuration mode is checked between writes when the pages are polled
    /// with the read-only account: a brief Administrator visit that reads `admin.cgi` and
    /// logs out, made only when no person holds the Administrator session (1 h; SPEC §10.2).
    /// When the Administrator polls, `admin.cgi` is read every `slow_interval`.
    pub admin_check_interval: Duration,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        SupervisorConfig {
            mode: ReconcileMode::Apply,
            status_interval: Duration::from_secs(30),
            slow_interval: Duration::from_secs(300),
            min_reconcile_gap: Duration::from_secs(600),
            max_reconciles_per_day: 3,
            same_drift_limit: 3,
            confirm_polls: 2,
            reboot_tolerance: Duration::from_secs(60),
            table_uncleared_limit: None,
            unreachable_after: 3,
            admin_check_interval: Duration::from_secs(3600),
        }
    }
}

/// The least time between two reactions to a reboot (the alarm, the full comparison and the
/// event log passed on again). The device says how long it has been up, so a hostile or
/// broken one can claim a reboot on every page; this bounds what that costs. A real second
/// reboot inside the gap is handled when the gap ends.
pub const REBOOT_REACTION_GAP: Duration = Duration::from_secs(600);

/// The event-log lines already passed on. It cannot hold more than
/// [`SeenLines::CAPACITY`] lines after a page, whatever the pages say, and a line has a fixed
/// largest size ([`EventLine`]), so its memory is bounded.
#[derive(Debug, Clone, Default)]
struct SeenLines {
    /// Each line with the number of the last page that showed it.
    last_page: BTreeMap<EventLine, u64>,
    pages: u64,
}

impl SeenLines {
    /// Twice what one page can show, so a line stays known while it is on the page, and for
    /// a while after it has left (a page cut short in transit leaves lines out).
    const CAPACITY: usize = 2 * eventlog::MAX_LINES;

    /// Take the lines of one page (newest first, [`eventlog::MAX_LINES`] at most are read)
    /// and return those not seen before, oldest first.
    fn admit(&mut self, lines: Vec<EventLine>) -> Vec<EventLine> {
        self.pages = self.pages.saturating_add(1);
        let page = self.pages;
        let mut fresh = Vec::new();
        for line in lines.into_iter().take(eventlog::MAX_LINES).rev() {
            if self.last_page.insert(line.clone(), page).is_none() {
                fresh.push(line);
            }
        }
        if self.last_page.len() > Self::CAPACITY {
            // Keep what this page shows: at most `MAX_LINES`, which is under the capacity.
            self.last_page.retain(|_, p| *p == page);
        }
        fresh
    }

    fn clear(&mut self) {
        self.last_page.clear();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.last_page.len()
    }
}

/// Why writes were stopped. Cleared only by [`Supervisor::resume_writes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HaltReason {
    /// The same drift came back after `same_drift_limit` re-applies: something else is
    /// changing the configuration.
    SameDriftReturned {
        /// Form.
        kind: WriteKind,
        /// The drift.
        drift: Vec<Mismatch>,
    },
    /// A write failed in a way that needs a person (unexpected form, refused request,
    /// read-back mismatch, or a failure after posting).
    WriteFailed(Box<WriteReport>),
}

/// A condition the operator should see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Alarm {
    /// Status reads keep failing.
    Unreachable,
    /// The page header does not say MPTS. Nothing is written.
    NotMpts(TsMode),
    /// Desired and observed differ (raised in report mode, and in apply mode while a write
    /// is held back).
    Drift(Vec<(WriteKind, Mismatch)>),
    /// The uptime dropped: the box rebooted. A full comparison follows. Raised at most once
    /// per [`REBOOT_REACTION_GAP`].
    Rebooted {
        /// Uptime expected from the last reading.
        expected: Duration,
        /// Uptime read.
        observed: Duration,
    },
    /// An event-log line from the alarm catalog.
    EventLog(EventAlarm, EventLine),
    /// Writes are stopped.
    WritesHalted(HaltReason),
    /// A write did not complete; the device is unchanged (aborted before posting) and the
    /// cause is transient.
    WriteAborted(Box<WriteReport>),
    /// An RF module is not locked.
    ModuleNotLocked(RfModule, String),
    /// `mux_sync`'s program table has not been known to be cleared for longer than the
    /// limit: without the program-table patch it grows until it overruns its memory.
    ProgramTableUncleared {
        /// Time since it was last known cleared (the unit's boot, or the last good check
        /// of the patch).
        since_cleared: Duration,
    },
    /// The program-table patch is not known to be in place and working, and why.
    TablePatchTrouble(crate::table_patch::Trouble),
    /// Stream Info shows programs or elementary streams in a slot's stream that differ from
    /// what the server sends there.
    ProgramsMismatch {
        /// The slot.
        slot: Slot,
        /// What the configuration says the stream carries.
        expected: Vec<DetectedProgram>,
        /// What the box detects.
        detected: Vec<DetectedProgram>,
    },
    /// The status page shows no input for a slot the desired state assigns a stream to, on
    /// `confirm_polls` polls in a row (the box takes a few seconds to join a new group).
    InputAbsent(Slot),
    /// The Diagnostics page reports an input as oversubscribed (its cell text, verbatim).
    Oversubscribed(Slot, String),
    /// A slot's TS Sync Errors count went up since the last poll.
    TsSyncErrors {
        /// The slot.
        slot: Slot,
        /// The count read.
        count: u64,
        /// The count at the poll before.
        previous: u64,
    },
    /// The admin page shows a configuration mode other than Manual (`None`: none marked).
    /// In apply mode nothing is written while this holds.
    NotManualMode(Option<crate::pages::admin::ConfigMode>),
    /// The login was refused (wrong credentials).
    LoginRejected,
    /// The Administrator's login for a visit was refused (wrong credentials), when the pages
    /// are polled with the read-only account.
    AdminLoginRejected,
    /// Another Administrator holds the session; the supervisor waits.
    YieldingToOtherAdmin,
    /// A write is due and a person holds the box's Administrator session: the write waits
    /// until `until`, then takes the session over. Cleared when the write logs in.
    WriteWaitingForAdmin {
        /// When the write takes the session over.
        until: Duration,
    },
    /// The device has no login left for this account ("Maximum number of ... users reached":
    /// it admits a few at a time and keeps each for its idle timeout). Nothing is read until
    /// one is free; cleared by the next login.
    NoLoginLeft,
}

/// Identity of a persistent alarm, for clearing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AlarmKey {
    /// [`Alarm::Unreachable`].
    Unreachable,
    /// [`Alarm::NotMpts`].
    NotMpts,
    /// [`Alarm::Drift`].
    Drift,
    /// [`Alarm::WritesHalted`].
    WritesHalted,
    /// [`Alarm::ModuleNotLocked`].
    ModuleNotLocked(RfModule),
    /// [`Alarm::ProgramTableUncleared`].
    ProgramTableUncleared,
    /// [`Alarm::TablePatchTrouble`].
    TablePatchTrouble,
    /// [`Alarm::ProgramsMismatch`].
    ProgramsMismatch(Slot),
    /// [`Alarm::Oversubscribed`].
    Oversubscribed(Slot),
    /// [`Alarm::InputAbsent`].
    InputAbsent(Slot),
    /// [`Alarm::NotManualMode`].
    NotManualMode,
    /// [`Alarm::NoLoginLeft`].
    NoLoginLeft,
    /// [`Alarm::WriteWaitingForAdmin`].
    WriteWaitingForAdmin,
}

/// Something the supervisor wants done or known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Give this job to the client.
    Job(Job),
    /// Raise an alarm (persistent ones are raised once, until cleared).
    Alarm(Alarm),
    /// A persistent alarm cleared.
    Clear(AlarmKey),
    /// A write finished (for `device_log` and `device_writes_total`).
    WriteLogged(WriteReport),
    /// An event-log line not seen before (all of them after a reboot or a restart), for the
    /// log store: the box's own syslog is not collected.
    EventLogLine(EventLine),
    /// The server wrote the program-table patch into the unit's memory: one word.
    TablePatchWritten {
        /// The word and its address.
        wrote: crate::table_patch::Written,
        /// The table's counters as the unit's tool read them after the write (the first
        /// patched pass has not run yet: they show how far the table had grown).
        table: Option<crate::table_patch::TableReading>,
    },
    /// A write was due but held back by the rate limit.
    RateLimited {
        /// When the next write may start.
        until: Duration,
    },
}

/// The device metrics of SPEC §11.3.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeviceMetrics {
    /// `device_reachable`.
    pub reachable: bool,
    /// `device_uptime_seconds`.
    pub uptime_seconds: Option<u64>,
    /// `device_drift_items`.
    pub drift_items: usize,
    /// `device_writes_total{form}`.
    pub writes_total: BTreeMap<WriteKind, u64>,
    /// `device_input_present{carrier}` (slots 1–16).
    pub input_present: [Option<bool>; 16],
    /// `device_bitrate_bps{carrier}` (average).
    pub bitrate_bps: [Option<u64>; 16],
    /// `device_overflow_total{carrier}` from debug.cgi's Buffer Overflow Errors, by
    /// [`slot_fpga`].
    pub overflow_total: [Option<u64>; 16],
    /// `device_timestamp_errors_total{carrier}` from debug.cgi's Timestamp Error Count, by
    /// [`slot_fpga`].
    pub timestamp_errors: [Option<u64>; 16],
    /// `device_ts_sync_errors_total{carrier}` from the Diagnostics page.
    pub ts_sync_errors: [Option<u64>; 16],
    /// `device_rf_locked{module}`.
    pub rf_locked: [Option<bool>; 4],
    /// `device_seconds_since_table_reset`: how long `mux_sync`'s program table can have gone
    /// without being cleared: since the unit's boot, or since the last check that found the
    /// program-table patch in place and the table cleared, whichever is later.
    pub seconds_since_table_reset: Option<u64>,
    /// The program-table patch (`device_table_patch_*`).
    pub table_patch: crate::table_patch::TablePatchMetrics,
    /// `device_temperature_decifahrenheit`: chassis temperature in tenths of °F.
    pub temperature_tenths_f: Option<i32>,
    /// `device_alarms_active`: persistent alarms raised and not yet cleared.
    pub alarms_active: usize,
}

/// Where debug.cgi counts `slot`: FPGA2A serves slots 1–8 as its streams 1–8, FPGA2B slots
/// 9–16 as its streams 1–8. Checked live on 2026-11-27 for slot 1 (FPGA2A IP register 0, MPTS
/// stream 1) and slot 9 (FPGA2B IP register 0). Which of the 32 error-counter rows belongs to
/// a slot has not been seen with a nonzero count; row n is assumed.
pub fn slot_fpga(slot: Slot) -> (InputFpga, u8) {
    if slot.get() <= 8 {
        (InputFpga::A, slot.get())
    } else {
        (InputFpga::B, slot.get() - 8)
    }
}

/// One metric sample: name, labels, value.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    /// Metric name.
    pub name: &'static str,
    /// Labels.
    pub labels: Vec<(&'static str, String)>,
    /// Value.
    pub value: f64,
}

impl DeviceMetrics {
    /// The samples, for a Prometheus text renderer. `refused` comes from the client.
    pub fn samples(&self, refused: &BTreeMap<crate::refusal::RefusalRule, u64>) -> Vec<Sample> {
        let mut out = Vec::new();
        let mut push = |name, labels: Vec<(&'static str, String)>, value: f64| {
            out.push(Sample {
                name,
                labels,
                value,
            })
        };
        push(
            "device_reachable",
            vec![],
            if self.reachable { 1.0 } else { 0.0 },
        );
        if let Some(u) = self.uptime_seconds {
            push("device_uptime_seconds", vec![], u as f64);
        }
        push("device_drift_items", vec![], self.drift_items as f64);
        for k in [WriteKind::StreamTable, WriteKind::RfPlan] {
            let v = self.writes_total.get(&k).copied().unwrap_or(0);
            push(
                "device_writes_total",
                vec![("form", k.as_str().to_owned())],
                v as f64,
            );
        }
        for rule in crate::refusal::RefusalRule::ALL {
            let n = refused.get(&rule).copied().unwrap_or(0);
            push(
                "device_refused_total",
                vec![("rule", rule.as_str().to_owned())],
                n as f64,
            );
        }
        for s in Slot::all() {
            let c = vec![("carrier", s.to_string())];
            if let Some(p) = self.input_present[s.index()] {
                push("device_input_present", c.clone(), if p { 1.0 } else { 0.0 });
            }
            if let Some(b) = self.bitrate_bps[s.index()] {
                push("device_bitrate_bps", c.clone(), b as f64);
            }
            if let Some(o) = self.overflow_total[s.index()] {
                push("device_overflow_total", c.clone(), o as f64);
            }
            if let Some(n) = self.timestamp_errors[s.index()] {
                push("device_timestamp_errors_total", c.clone(), n as f64);
            }
            if let Some(n) = self.ts_sync_errors[s.index()] {
                push("device_ts_sync_errors_total", c, n as f64);
            }
        }
        for m in RfModule::all() {
            if let Some(l) = self.rf_locked[m.index()] {
                push(
                    "device_rf_locked",
                    vec![("module", m.to_string())],
                    if l { 1.0 } else { 0.0 },
                );
            }
        }
        if let Some(s) = self.seconds_since_table_reset {
            push("device_seconds_since_table_reset", vec![], s as f64);
        }
        let p = &self.table_patch;
        let flag = |b: bool| if b { 1.0 } else { 0.0 };
        push("device_table_patch_enabled", vec![], flag(p.enabled));
        if let Some(b) = p.in_place {
            push("device_table_patch_in_place", vec![], flag(b));
        }
        if let Some(s) = p.seconds_since_check {
            push("device_table_patch_seconds_since_check", vec![], s as f64);
        }
        if let Some(s) = p.seconds_since_write {
            push("device_table_patch_seconds_since_write", vec![], s as f64);
        }
        push(
            "device_table_patch_writes_total",
            vec![],
            p.writes_total as f64,
        );
        for (r, n) in crate::table_patch::RunResult::ALL.iter().zip(p.runs_total) {
            push(
                "device_table_patch_runs_total",
                vec![("result", r.as_str().to_owned())],
                n as f64,
            );
        }
        for r in crate::table_patch::TroubleReason::ALL {
            push(
                "device_table_patch_trouble",
                vec![("reason", r.as_str().to_owned())],
                flag(p.trouble == Some(r)),
            );
        }
        if let Some(t) = self.temperature_tenths_f {
            push("device_temperature_decifahrenheit", vec![], f64::from(t));
        }
        push("device_alarms_active", vec![], self.alarms_active as f64);
        out
    }
}

/// The supervisor.
#[derive(Debug, Clone)]
pub struct Supervisor {
    config: SupervisorConfig,
    desired: DesiredState,
    due: BTreeMap<ReadPage, Duration>,
    outstanding: BTreeSet<ReadPage>,
    paused_until: Option<Duration>,
    /// Last uptime reading and when it was taken.
    uptime: Option<(Uptime, Duration)>,
    mode_seen: Option<TsMode>,
    stream_drift: Vec<Mismatch>,
    rf_status_drift: Vec<Mismatch>,
    rf_module_drift: [Vec<Mismatch>; 4],
    confirmations: BTreeMap<WriteKind, u32>,
    /// Re-applies per drift signature.
    applies: BTreeMap<(WriteKind, Vec<Mismatch>), u32>,
    /// The drift each in-flight write is meant to fix.
    writing: BTreeMap<WriteKind, Vec<Mismatch>>,
    // TODO: kept in memory, in time since this process started: a server that is started
    // again has its three writes a day again, and one that restarts in a loop in `apply`
    // mode writes at every start that lasts two polls. The times should be in the service's
    // state directory, by the wall clock.
    reconciles: VecDeque<Duration>,
    halted: Option<HaltReason>,
    active: BTreeSet<AlarmKey>,
    seen_log: SeenLines,
    /// When the last reboot was reacted to.
    reboot_reaction_at: Option<Duration>,
    /// Boots reacted to since start.
    boots: u64,
    /// When the program table was last known cleared, other than by the unit's boot.
    table_cleared_at: Option<Duration>,
    status_failures: u32,
    /// Consecutive status polls showing each slot's input absent.
    absent_polls: [u32; 16],
    rate_limited_noted: bool,
    /// The admin page's configuration mode is Manual (`None`: not read yet).
    manual: Option<bool>,
    /// The pages read at least once.
    read: BTreeSet<ReadPage>,
    metrics: DeviceMetrics,
    /// The status page as last read, and when (`None`: not read yet).
    status: Option<(StatusPage, Duration)>,
    /// The pages are polled with the read-only account: `admin.cgi` is read in an
    /// Administrator's visit every `admin_check_interval`, and a pause holds only the
    /// Administrator's visits. Otherwise the Administrator polls, and a pause holds the polls
    /// too.
    read_only_polls: bool,
}

/// The pages polled: [`all_pages`], and the admin page, read in the Administrator's session.
fn polled() -> Vec<ReadPage> {
    let mut v = all_pages();
    v.push(ReadPage::Admin);
    v
}

/// Every page polled, in the order a full comparison reads them.
pub fn all_pages() -> Vec<ReadPage> {
    let mut v = vec![ReadPage::Status];
    v.extend(RfModule::all().map(ReadPage::QamConfig));
    v.extend([
        ReadPage::StreamInfo,
        ReadPage::Diagnostic,
        ReadPage::Debug,
        ReadPage::EventLog,
    ]);
    v
}

impl Supervisor {
    /// A supervisor keeping the device at `desired`, starting at `now` with every page due.
    pub fn new(config: SupervisorConfig, desired: DesiredState, now: Duration) -> Self {
        let due = polled().into_iter().map(|p| (p, now)).collect();
        Supervisor {
            config,
            desired,
            due,
            outstanding: BTreeSet::new(),
            paused_until: None,
            uptime: None,
            mode_seen: None,
            stream_drift: vec![],
            rf_status_drift: vec![],
            rf_module_drift: Default::default(),
            confirmations: BTreeMap::new(),
            applies: BTreeMap::new(),
            writing: BTreeMap::new(),
            reconciles: VecDeque::new(),
            halted: None,
            active: BTreeSet::new(),
            seen_log: SeenLines::default(),
            reboot_reaction_at: None,
            boots: 0,
            table_cleared_at: None,
            status_failures: 0,
            absent_polls: [0; 16],
            rate_limited_noted: false,
            manual: None,
            read: BTreeSet::new(),
            metrics: DeviceMetrics::default(),
            status: None,
            read_only_polls: false,
        }
    }

    /// Whether the pages are polled with the read-only account (the controller says so from
    /// its accounts; without it the Administrator polls).
    pub(crate) fn set_read_only_polls(&mut self, on: bool) {
        self.read_only_polls = on;
    }

    /// How often `page` is read.
    fn interval(&self, page: ReadPage) -> Duration {
        match page {
            ReadPage::Status => self.config.status_interval,
            ReadPage::Admin if self.read_only_polls => self.config.admin_check_interval,
            _ => self.config.slow_interval,
        }
    }

    /// Whether a pause holds at `now`.
    pub fn paused(&self, now: Duration) -> bool {
        self.paused_until.is_some_and(|u| now < u)
    }

    /// Whether a pause holds reads of `page`: the Administrator's, which are all of them
    /// when the Administrator polls.
    fn held_by_pause(&self, page: ReadPage) -> bool {
        !self.read_only_polls || page == ReadPage::Admin
    }

    /// Jobs the client took back unstarted because of a pause
    /// ([`crate::client::Client::withdraw_admin_jobs`]): a read is due again when the pause
    /// ends, and a write is decided afresh then.
    pub fn withdrawn(&mut self, jobs: Vec<Job>) -> Vec<Action> {
        for j in jobs {
            match j {
                Job::Read(p) => {
                    self.outstanding.remove(&p);
                }
                Job::WriteStreams(_) => {
                    self.writing.remove(&WriteKind::StreamTable);
                }
                Job::WriteRfPlan(_) => {
                    self.writing.remove(&WriteKind::RfPlan);
                }
            }
        }
        self.clear(AlarmKey::WriteWaitingForAdmin)
            .into_iter()
            .collect()
    }

    /// Whether `page` has been read at least once (`--check --device` waits for the pages it
    /// compares).
    pub fn has_read(&self, page: ReadPage) -> bool {
        self.read.contains(&page)
    }

    /// The status page as last read, and when (the time given to the read): what the box
    /// showed for each slot (the control API's view, desired against observed).
    pub fn last_status(&self) -> Option<&(StatusPage, Duration)> {
        self.status.as_ref()
    }

    /// The settings it runs with.
    pub fn config(&self) -> &SupervisorConfig {
        &self.config
    }

    /// The persistent alarms that stand.
    pub fn alarms_active(&self) -> impl Iterator<Item = &AlarmKey> {
        self.active.iter()
    }

    /// Metrics as of the last observation.
    pub fn metrics(&self) -> &DeviceMetrics {
        &self.metrics
    }

    /// Why writes are stopped, if they are.
    pub fn halted(&self) -> Option<&HaltReason> {
        self.halted.as_ref()
    }

    /// The current drift: `(form, mismatch)`.
    pub fn drift(&self) -> Vec<(WriteKind, Mismatch)> {
        let mut v: Vec<(WriteKind, Mismatch)> = self
            .stream_drift
            .iter()
            .cloned()
            .map(|m| (WriteKind::StreamTable, m))
            .collect();
        v.extend(self.rf_drift().into_iter().map(|m| (WriteKind::RfPlan, m)));
        v
    }

    fn rf_drift(&self) -> Vec<Mismatch> {
        let mut v = self.rf_status_drift.clone();
        for d in &self.rf_module_drift {
            v.extend(d.iter().cloned());
        }
        v.sort();
        v.dedup();
        v
    }

    /// Hold writes and the Administrator's logins until `until` (`POST
    /// /api/modulator/pause`), so a person can work at the box's web UI as the Administrator
    /// without being written over or logged out. Polls with the read-only account go on;
    /// when the Administrator polls (no read-only account), the polls stop too.
    pub fn pause(&mut self, until: Duration) {
        self.paused_until = Some(until);
    }

    /// The operator cleared a halt.
    pub fn resume_writes(&mut self) -> Vec<Action> {
        self.halted = None;
        self.applies.clear();
        self.clear(AlarmKey::WritesHalted).into_iter().collect()
    }

    /// Run a full comparison now (`POST /api/device/reconcile`, or after a reboot).
    pub fn compare_now(&mut self, now: Duration) {
        for p in polled() {
            self.due.insert(p, now);
        }
    }

    /// The program table is known to be cleared at `now`: a check found the program-table
    /// patch in place and the table's counters those of a cleared table (SPEC §10.4). With
    /// the patch in place every pass of `mux_sync` clears it again.
    pub fn note_table_cleared(&mut self, now: Duration) {
        self.table_cleared_at = Some(now);
    }

    /// A new limit for [`Alarm::ProgramTableUncleared`] (a reload). Without one the alarm, if
    /// raised, clears.
    pub fn set_table_uncleared_limit(&mut self, limit: Option<Duration>) -> Vec<Action> {
        self.config.table_uncleared_limit = limit;
        match limit {
            Some(_) => Vec::new(),
            None => self
                .clear(AlarmKey::ProgramTableUncleared)
                .into_iter()
                .collect(),
        }
    }

    /// How many boots of the unit have been reacted to since start ([`Alarm::Rebooted`]).
    pub fn boots_seen(&self) -> u64 {
        self.boots
    }

    /// The unit's uptime at `now`, by its last reading, while the unit is reached and the
    /// supervisor is not paused (the program-table patch is a write); `None` otherwise.
    pub fn unit_uptime(&self, now: Duration) -> Option<Duration> {
        if !self.metrics.reachable || self.paused_until.is_some_and(|u| now < u) {
            return None;
        }
        self.uptime
            .map(|(up, at)| up.get().saturating_add(now.saturating_sub(at)))
    }

    /// The program-table patch's metrics, as the controller's patcher has them.
    pub(crate) fn set_table_patch_metrics(&mut self, m: crate::table_patch::TablePatchMetrics) {
        self.metrics.table_patch = m;
    }

    /// Raises `alarm` under `key`, again if one stands there already (its detail changed).
    pub(crate) fn raise_anew(&mut self, key: AlarmKey, alarm: Alarm) -> Option<Action> {
        self.active.remove(&key);
        self.raise(key, alarm)
    }

    /// Replace the desired state (configuration reload). Re-apply counts start over.
    pub fn set_desired(&mut self, desired: DesiredState, now: Duration) {
        self.desired = desired;
        self.applies.clear();
        self.confirmations.clear();
        self.compare_now(now);
    }

    fn raise(&mut self, key: AlarmKey, alarm: Alarm) -> Option<Action> {
        if self.active.insert(key) {
            self.metrics.alarms_active = self.active.len();
            Some(Action::Alarm(alarm))
        } else {
            None
        }
    }

    pub(crate) fn clear(&mut self, key: AlarmKey) -> Option<Action> {
        if self.active.remove(&key) {
            self.metrics.alarms_active = self.active.len();
            Some(Action::Clear(key))
        } else {
            None
        }
    }

    /// When the next poll is due (for the adapter's sleep); a read a pause holds is due when
    /// the pause ends.
    pub fn next_due(&self) -> Option<Duration> {
        self.due
            .iter()
            .filter(|(p, _)| !self.outstanding.contains(p))
            .map(|(p, t)| match self.paused_until {
                Some(u) if self.held_by_pause(*p) => (*t).max(u),
                _ => *t,
            })
            .min()
    }

    /// Advance to `now`: polls that are due, a reconcile if one is needed and allowed, the
    /// program table's time uncleared. A pause holds the reconcile and the Administrator's
    /// reads (all reads, when the Administrator polls).
    pub fn tick(&mut self, now: Duration) -> Vec<Action> {
        let mut out = Vec::new();
        let paused = self.paused(now);
        if !paused {
            self.paused_until = None;
        }
        let due: Vec<ReadPage> = self
            .due
            .iter()
            .filter(|(p, t)| **t <= now && !self.outstanding.contains(p))
            .filter(|(p, _)| !(paused && self.held_by_pause(**p)))
            .map(|(p, _)| *p)
            .collect();
        for p in due {
            self.outstanding.insert(p);
            out.push(Action::Job(Job::Read(p)));
        }
        if paused && !self.read_only_polls {
            return out;
        }
        self.table_uncleared(now, &mut out);
        if !paused {
            self.reconcile(now, &mut out);
        }
        out
    }

    fn table_uncleared(&mut self, now: Duration, out: &mut Vec<Action>) {
        let Some((uptime, at)) = self.uptime else {
            return;
        };
        let up_now = uptime.get().saturating_add(now.saturating_sub(at));
        let since = match self.table_cleared_at {
            Some(r) => up_now.min(now.saturating_sub(r)),
            None => up_now,
        };
        self.metrics.seconds_since_table_reset = Some(since.as_secs());
        if let Some(limit) = self.config.table_uncleared_limit {
            if since > limit {
                out.extend(self.raise(
                    AlarmKey::ProgramTableUncleared,
                    Alarm::ProgramTableUncleared {
                        since_cleared: since,
                    },
                ));
            } else {
                out.extend(self.clear(AlarmKey::ProgramTableUncleared));
            }
        }
    }

    fn reconcile(&mut self, now: Duration, out: &mut Vec<Action>) {
        let drift = self.drift();
        self.metrics.drift_items = drift.len();
        if drift.is_empty() {
            out.extend(self.clear(AlarmKey::Drift));
            self.rate_limited_noted = false;
            return;
        }
        if self.mode_seen != Some(TsMode::Mpts) {
            return;
        }
        // Defect B: no write while the admin page, as last read, shows a mode other than
        // Manual. (Every write also reads the page first, in its own Administrator session,
        // and goes on only on Manual: the client's visit.)
        if self.manual == Some(false) {
            out.extend(self.raise(AlarmKey::Drift, Alarm::Drift(drift)));
            return;
        }
        let ready: Vec<WriteKind> = [WriteKind::StreamTable, WriteKind::RfPlan]
            .into_iter()
            .filter(|k| {
                self.confirmations.get(k).copied().unwrap_or(0) >= self.config.confirm_polls
                    && !self.writing.contains_key(k)
            })
            .collect();
        let held = self.config.mode == ReconcileMode::Report
            || self.halted.is_some()
            || !self.writing.is_empty();
        if held || ready.is_empty() {
            if self.config.mode == ReconcileMode::Report || self.halted.is_some() {
                out.extend(self.raise(AlarmKey::Drift, Alarm::Drift(drift)));
            }
            return;
        }
        // Same drift back after `same_drift_limit` re-applies: stop.
        for k in &ready {
            let sig = (*k, self.drift_of(*k));
            if self.applies.get(&sig).copied().unwrap_or(0) >= self.config.same_drift_limit {
                let reason = HaltReason::SameDriftReturned {
                    kind: *k,
                    drift: sig.1,
                };
                self.halted = Some(reason.clone());
                out.extend(self.raise(AlarmKey::WritesHalted, Alarm::WritesHalted(reason)));
                out.extend(self.raise(AlarmKey::Drift, Alarm::Drift(drift)));
                return;
            }
        }
        // Rate limits: one reconcile per gap, so many per 24 h.
        while self
            .reconciles
            .front()
            .is_some_and(|t| now.saturating_sub(*t) >= Duration::from_secs(86_400))
        {
            self.reconciles.pop_front();
        }
        let gap_ok = self
            .reconciles
            .back()
            .is_none_or(|t| now.saturating_sub(*t) >= self.config.min_reconcile_gap);
        let day_ok = self.reconciles.len() < self.config.max_reconciles_per_day as usize;
        if !gap_ok || !day_ok {
            let until = if !day_ok {
                self.reconciles
                    .front()
                    .map_or(now, |t| t.saturating_add(Duration::from_secs(86_400)))
            } else {
                self.reconciles
                    .back()
                    .map_or(now, |t| t.saturating_add(self.config.min_reconcile_gap))
            };
            if !self.rate_limited_noted {
                self.rate_limited_noted = true;
                out.push(Action::RateLimited { until });
            }
            out.extend(self.raise(AlarmKey::Drift, Alarm::Drift(drift)));
            return;
        }
        self.rate_limited_noted = false;
        self.reconciles.push_back(now);
        // The RF plan first: the stream table maps slots onto carriers that must exist.
        for k in [WriteKind::RfPlan, WriteKind::StreamTable] {
            if ready.contains(&k) {
                self.writing.insert(k, self.drift_of(k));
                out.push(Action::Job(match k {
                    WriteKind::StreamTable => Job::WriteStreams(self.desired.streams.clone()),
                    WriteKind::RfPlan => Job::WriteRfPlan(self.desired.rf),
                }));
            }
        }
    }

    fn drift_of(&self, k: WriteKind) -> Vec<Mismatch> {
        match k {
            WriteKind::StreamTable => self.stream_drift.clone(),
            WriteKind::RfPlan => self.rf_drift(),
        }
    }

    fn confirm(&mut self, k: WriteKind, has_drift: bool) {
        let c = self.confirmations.entry(k).or_insert(0);
        *c = if has_drift { c.saturating_add(1) } else { 0 };
    }

    fn observe_uptime(&mut self, now: Duration, uptime: Uptime, out: &mut Vec<Action>) {
        let observed = uptime.get();
        self.metrics.uptime_seconds = Some(observed.as_secs());
        if let Some((up, at)) = self.uptime {
            let expected = up.get().saturating_add(now.saturating_sub(at));
            if observed.saturating_add(self.config.reboot_tolerance) < expected {
                if self
                    .reboot_reaction_at
                    .is_some_and(|t| now.saturating_sub(t) < REBOOT_REACTION_GAP)
                {
                    // Too soon after the last one. The reading the uptime is compared with
                    // stays as it is, so the first reading after the gap still shows the
                    // drop and is reacted to.
                    return;
                }
                self.reboot_reaction_at = Some(now);
                out.push(Action::Alarm(Alarm::Rebooted { expected, observed }));
                // The event log lives in RAM; after a boot every line is new.
                self.seen_log.clear();
                self.boots = self.boots.saturating_add(1);
                // A boot starts mux_sync with an empty table, and without the patch: what
                // was known of the table before does not hold any more.
                self.table_cleared_at = Some(now.saturating_sub(observed));
                self.compare_now(now);
            }
        }
        self.uptime = Some((uptime, now));
    }

    /// Feed a client event.
    pub fn on_event(&mut self, now: Duration, event: ClientEvent) -> Vec<Action> {
        let mut out = Vec::new();
        match event {
            ClientEvent::Observed(o) => self.on_observation(now, *o, &mut out),
            ClientEvent::ReadFailed { page, error } => {
                self.outstanding.remove(&page);
                let retry = self.interval(page);
                if polled().contains(&page) {
                    self.due.insert(page, now.saturating_add(retry));
                }
                if page == ReadPage::Status {
                    let transient_parse = matches!(
                        error,
                        ReadError::Parse(ParseError::LoggedOut | ParseError::ModulatorError)
                    );
                    if !transient_parse {
                        self.status_failures = self.status_failures.saturating_add(1);
                        if self.status_failures >= self.config.unreachable_after {
                            self.metrics.reachable = false;
                            out.extend(self.raise(AlarmKey::Unreachable, Alarm::Unreachable));
                        }
                    }
                }
            }
            ClientEvent::WriteFinished(report) => self.on_write(now, report, &mut out),
            ClientEvent::Session(SessionEvent::LoginRejected) => {
                out.push(Action::Alarm(Alarm::LoginRejected))
            }
            ClientEvent::Session(SessionEvent::YieldingToOtherAdmin { .. }) => {
                out.push(Action::Alarm(Alarm::YieldingToOtherAdmin));
            }
            ClientEvent::Session(SessionEvent::TooManyUsers) => {
                // Without a session nothing is read: what the metrics hold is not the device.
                self.metrics.reachable = false;
                out.extend(self.raise(AlarmKey::NoLoginLeft, Alarm::NoLoginLeft));
            }
            ClientEvent::Session(SessionEvent::LoggedIn) => {
                out.extend(self.clear(AlarmKey::NoLoginLeft));
            }
            ClientEvent::Session(_) => {}
            ClientEvent::AdminSession(SessionEvent::YieldingToOtherAdmin { until }) => {
                out.extend(self.raise(
                    AlarmKey::WriteWaitingForAdmin,
                    Alarm::WriteWaitingForAdmin { until },
                ));
            }
            ClientEvent::AdminSession(SessionEvent::LoggedIn) => {
                out.extend(self.clear(AlarmKey::WriteWaitingForAdmin));
            }
            ClientEvent::AdminSession(SessionEvent::LoginRejected) => {
                out.push(Action::Alarm(Alarm::AdminLoginRejected))
            }
            ClientEvent::AdminSession(_) => {}
        }
        out
    }

    fn on_observation(&mut self, now: Duration, o: Observation, out: &mut Vec<Action>) {
        let page = match &o {
            Observation::Status(_) => ReadPage::Status,
            Observation::StatusEdit(_) => ReadPage::StatusEdit,
            Observation::QamConfig(p) => ReadPage::QamConfig(p.module),
            Observation::StreamInfo(_) => ReadPage::StreamInfo,
            Observation::Diagnostic(_) => ReadPage::Diagnostic,
            Observation::Debug(_) => ReadPage::Debug,
            Observation::EventLog(_) => ReadPage::EventLog,
            Observation::Admin(_) => ReadPage::Admin,
        };
        self.outstanding.remove(&page);
        self.read.insert(page);
        let interval = self.interval(page);
        // A reboot detected below may pull this forward again.
        if polled().contains(&page) {
            self.due.insert(page, now.saturating_add(interval));
        }
        match o {
            Observation::Status(p) => self.on_status(now, &p, out),
            Observation::QamConfig(p) => {
                self.observe_uptime(now, p.header.uptime, out);
                let m = p.module;
                self.rf_module_drift[m.index()] = module_mismatches(&self.desired.rf, &p);
                let any = !self.rf_drift().is_empty();
                self.confirm(WriteKind::RfPlan, any);
                if p.lock != LockState::Lock {
                    let text = format!("{:?}", p.lock);
                    out.extend(self.raise(
                        AlarmKey::ModuleNotLocked(m),
                        Alarm::ModuleNotLocked(m, text),
                    ));
                }
            }
            Observation::Debug(p) => {
                self.observe_uptime(now, p.uptime, out);
                self.on_debug(&p);
            }
            Observation::EventLog(p) => {
                // The page lists the newest line first; new lines are passed on oldest first.
                for line in self.seen_log.admit(p.lines) {
                    if let Some(kind) = line.alarm() {
                        out.push(Action::Alarm(Alarm::EventLog(kind, line.clone())));
                    }
                    out.push(Action::EventLogLine(line));
                }
            }
            Observation::StreamInfo(p) => self.on_stream_info(&p, out),
            Observation::Diagnostic(p) => self.on_diagnostic(&p, out),
            Observation::Admin(p) => {
                use crate::pages::admin::ConfigMode;
                let manual = p.config_mode == Some(ConfigMode::Manual);
                self.manual = Some(manual);
                if manual {
                    out.extend(self.clear(AlarmKey::NotManualMode));
                } else {
                    out.extend(
                        self.raise(AlarmKey::NotManualMode, Alarm::NotManualMode(p.config_mode)),
                    );
                }
            }
            Observation::StatusEdit(_) => {}
        }
    }

    fn on_status(&mut self, now: Duration, p: &StatusPage, out: &mut Vec<Action>) {
        self.status = Some((p.clone(), now));
        self.status_failures = 0;
        self.metrics.reachable = true;
        out.extend(self.clear(AlarmKey::Unreachable));
        self.observe_uptime(now, p.header.uptime, out);
        self.metrics.temperature_tenths_f = p.header.temperature.map(|t| t.tenths);
        self.mode_seen = Some(p.header.mode);
        if p.header.mode == TsMode::Mpts {
            out.extend(self.clear(AlarmKey::NotMpts));
        } else {
            out.extend(self.raise(AlarmKey::NotMpts, Alarm::NotMpts(p.header.mode)));
        }
        for row in &p.rows {
            let i = row.slot.index();
            self.metrics.input_present[i] = match row.input {
                InputState::Present => Some(true),
                InputState::Absent => Some(false),
                InputState::NotAssigned | InputState::Unknown(_) => None,
            };
            self.metrics.bitrate_bps[i] = row.bitrate.map(|(avg, _)| avg.0);
            let assigned = matches!(
                self.desired.streams.get(row.slot),
                crate::plan::SlotConfig::Assigned { .. }
            );
            let n = &mut self.absent_polls[i];
            *n = if assigned && row.input == InputState::Absent {
                n.saturating_add(1)
            } else {
                0
            };
            if *n >= self.config.confirm_polls.max(1) {
                out.extend(self.raise(
                    AlarmKey::InputAbsent(row.slot),
                    Alarm::InputAbsent(row.slot),
                ));
            } else {
                out.extend(self.clear(AlarmKey::InputAbsent(row.slot)));
            }
        }
        for m in RfModule::all() {
            let locked = p.modules[m.index()] == ModuleState::Locked;
            self.metrics.rf_locked[m.index()] = Some(locked);
            if locked {
                out.extend(self.clear(AlarmKey::ModuleNotLocked(m)));
            } else {
                let text = format!("{:?}", p.modules[m.index()]);
                out.extend(self.raise(
                    AlarmKey::ModuleNotLocked(m),
                    Alarm::ModuleNotLocked(m, text),
                ));
            }
        }
        self.stream_drift = stream_mismatches(&self.desired.streams, p);
        self.rf_status_drift = rf_status_mismatches(&self.desired.rf, p);
        let s = !self.stream_drift.is_empty();
        let r = !self.rf_drift().is_empty();
        self.confirm(WriteKind::StreamTable, s);
        self.confirm(WriteKind::RfPlan, r);
    }

    fn on_debug(&mut self, p: &DebugPage) {
        for s in Slot::all() {
            let (fpga, n) = slot_fpga(s);
            self.metrics.overflow_total[s.index()] =
                p.stream_counter(StreamCounter::BufferOverflow, fpga, n);
            self.metrics.timestamp_errors[s.index()] = p.timestamp_errors(fpga, n);
        }
    }

    /// Compare what the box detects in each stream with what the server sends. A stream the
    /// page does not list is not compared: its input is absent, which the status page shows.
    fn on_stream_info(&mut self, p: &StreamInfoPage, out: &mut Vec<Action>) {
        let expected: Vec<(Slot, Vec<DetectedProgram>)> = self
            .desired
            .programs
            .iter()
            .map(|(s, v)| (*s, normalized(v)))
            .collect();
        for (slot, want) in expected {
            let crate::plan::SlotConfig::Assigned { url } = self.desired.streams.get(slot) else {
                continue;
            };
            let Some(seen) = p.streams.iter().find(|d| d.url.as_ref() == Some(url)) else {
                continue;
            };
            let got = normalized(&seen.programs);
            if got == want {
                out.extend(self.clear(AlarmKey::ProgramsMismatch(slot)));
            } else {
                out.extend(self.raise(
                    AlarmKey::ProgramsMismatch(slot),
                    Alarm::ProgramsMismatch {
                        slot,
                        expected: want,
                        detected: got,
                    },
                ));
            }
        }
    }

    fn on_diagnostic(&mut self, p: &DiagnosticPage, out: &mut Vec<Action>) {
        for row in &p.rows {
            let Ok(slot) = Slot::new(row.index) else {
                continue;
            };
            let i = slot.index();
            if let (Some(now), Some(before)) = (row.ts_sync_errors, self.metrics.ts_sync_errors[i])
                && now > before
            {
                out.push(Action::Alarm(Alarm::TsSyncErrors {
                    slot,
                    count: now,
                    previous: before,
                }));
            }
            self.metrics.ts_sync_errors[i] = row.ts_sync_errors;
            if row.oversubscribed {
                out.extend(self.raise(
                    AlarmKey::Oversubscribed(slot),
                    Alarm::Oversubscribed(slot, row.oversubscription.clone()),
                ));
            } else {
                out.extend(self.clear(AlarmKey::Oversubscribed(slot)));
            }
        }
    }

    fn on_write(&mut self, now: Duration, report: WriteReport, out: &mut Vec<Action>) {
        let kind = report.kind;
        let fixed = self.writing.remove(&kind).unwrap_or_default();
        out.extend(self.clear(AlarmKey::WriteWaitingForAdmin));
        out.push(Action::WriteLogged(report.clone()));
        if report.posts > 0 {
            let n = self.metrics.writes_total.entry(kind).or_insert(0);
            *n = n.saturating_add(1);
        }
        // Drift must be seen afresh before anything is written again.
        self.confirmations.insert(kind, 0);
        match &report.outcome {
            WriteOutcome::Verified | WriteOutcome::AlreadyInPlace => {
                let n = self.applies.entry((kind, fixed)).or_insert(0);
                *n = n.saturating_add(1);
                self.due.insert(ReadPage::Status, now);
                if kind == WriteKind::RfPlan {
                    // The write read all four pages back; stale per-module drift must not
                    // trigger another write before the pages are polled again.
                    self.rf_module_drift = Default::default();
                    for m in RfModule::all() {
                        self.due.insert(ReadPage::QamConfig(m), now);
                    }
                }
            }
            // Not Manual, as the write's own read of the admin page showed: `NotManualMode`
            // stands, and nothing is written until a read shows Manual.
            WriteOutcome::Aborted(WriteError::NotManualMode(_)) => {}
            WriteOutcome::Aborted(e) if transient(e) => {
                out.push(Action::Alarm(Alarm::WriteAborted(Box::new(report.clone()))));
            }
            WriteOutcome::Aborted(_) | WriteOutcome::Failed(_) => {
                let posted = matches!(report.outcome, WriteOutcome::Failed(_));
                let reason = HaltReason::WriteFailed(Box::new(report));
                self.halted = Some(reason.clone());
                out.extend(self.raise(AlarmKey::WritesHalted, Alarm::WritesHalted(reason)));
                if posted {
                    self.compare_now(now);
                }
            }
        }
    }
}

/// Errors that leave the device unchanged and may clear by themselves.
fn transient(e: &WriteError) -> bool {
    match e {
        WriteError::AdminPage(e) => transient(e),
        e => matches!(
            e,
            WriteError::LoggedOut
                | WriteError::Transport(_)
                | WriteError::Status(_)
                | WriteError::Parse(ParseError::ModulatorError)
                | WriteError::ModuleCommunication(_)
        ),
    }
}

#[cfg(test)]
impl Supervisor {
    /// For the crate's tests: the unit is reached and shows this uptime at `now`, as a
    /// status page would say.
    pub(crate) fn test_reach(&mut self, now: Duration, uptime: Duration) -> Vec<Action> {
        let mut out = Vec::new();
        self.metrics.reachable = true;
        if let Ok(u) = Uptime::new(uptime) {
            self.observe_uptime(now, u, &mut out);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn supervisor(config: SupervisorConfig) -> Supervisor {
        let desired = DesiredState {
            rf: crate::plan::testing::live_plan(),
            streams: crate::plan::StreamTable::new(),
            programs: Default::default(),
        };
        Supervisor::new(config, desired, Duration::ZERO)
    }

    fn line(n: usize) -> EventLine {
        EventLine::new("t", &format!("line {n}"), eventlog::Severity::Info)
    }

    fn log_page(lines: Vec<EventLine>) -> ClientEvent {
        ClientEvent::Observed(Box::new(Observation::EventLog(eventlog::EventLogPage {
            destination: String::new(),
            port: String::new(),
            lines,
            unavailable: false,
        })))
    }

    fn uptime(s: u64) -> Uptime {
        Uptime::new(Duration::from_secs(s)).unwrap()
    }

    /// A login the device has no place for is an alarm, raised once however often the login
    /// is tried, and the device no longer counts as reachable; the next login clears it.
    #[test]
    fn no_login_left_is_an_alarm_until_a_login() {
        let mut s = supervisor(SupervisorConfig::default());
        s.metrics.reachable = true;
        let full = || ClientEvent::Session(SessionEvent::TooManyUsers);
        let a = s.on_event(Duration::from_secs(1), full());
        assert_eq!(a, vec![Action::Alarm(Alarm::NoLoginLeft)]);
        assert!(!s.metrics().reachable);
        assert_eq!(s.metrics().alarms_active, 1);
        assert!(s.on_event(Duration::from_secs(9), full()).is_empty());
        let a = s.on_event(
            Duration::from_secs(20),
            ClientEvent::Session(SessionEvent::LoggedIn),
        );
        assert_eq!(a, vec![Action::Clear(AlarmKey::NoLoginLeft)]);
        assert_eq!(s.metrics().alarms_active, 0);
    }

    #[test]
    fn seen_lines_pass_each_line_on_once() {
        let mut seen = SeenLines::default();
        // Newest first on the page, oldest first out.
        assert_eq!(seen.admit(vec![line(2), line(1)]), [line(1), line(2)]);
        assert_eq!(seen.admit(vec![line(3), line(2), line(1)]), [line(3)]);
        assert_eq!(seen.admit(vec![line(3), line(2), line(1)]), []);
        // A page cut short does not make the missing lines new again.
        assert_eq!(seen.admit(vec![line(3)]), []);
        assert_eq!(seen.admit(vec![line(3), line(2), line(1)]), []);
        seen.clear();
        assert_eq!(seen.admit(vec![line(2), line(1)]), [line(1), line(2)]);
    }

    /// A device that shows different lines on every page cannot make the memory grow: the
    /// set used to keep every line until a reboot.
    #[test]
    fn seen_lines_cannot_grow_past_the_capacity() {
        let mut seen = SeenLines::default();
        let per_page = eventlog::MAX_LINES;
        for page in 0..50 {
            // More lines than a page may have: only `MAX_LINES` are read.
            let lines: Vec<EventLine> = (0..per_page + 100)
                .map(|k| line(page * 10_000 + k))
                .collect();
            let fresh = seen.admit(lines.clone());
            assert_eq!(fresh.len(), per_page);
            assert!(seen.len() <= SeenLines::CAPACITY, "{} lines", seen.len());
            // The page just shown is still known.
            assert_eq!(seen.admit(lines), []);
        }
        // A log that scrolls by a few lines per poll passes each line on exactly once.
        let mut seen = SeenLines::default();
        let mut passed = 0;
        for poll in 0..2_000usize {
            let newest = 100 + 7 * poll;
            let lines: Vec<EventLine> = (0..100).map(|k| line(newest - k)).collect();
            passed += seen.admit(lines).len();
            assert!(seen.len() <= SeenLines::CAPACITY);
        }
        assert_eq!(passed, 100 + 7 * 1_999);
    }

    /// A device that claims a reboot on every page (an uptime that only falls) used to get
    /// an alarm, a full comparison and the whole event log passed on again, every time.
    #[test]
    fn a_reboot_claimed_on_every_page_is_reacted_to_once_per_gap() {
        let mut s = supervisor(SupervisorConfig::default());
        let secs = Duration::from_secs;
        let page: Vec<EventLine> = (0..20).map(line).collect();
        let mut out = Vec::new();
        s.observe_uptime(secs(0), uptime(1_000_000), &mut out);
        out.extend(s.on_event(secs(0), log_page(page.clone())));
        let (mut reboots, mut lines, mut reads) = (0, 0, 0);
        let hour = 3600;
        for t in 1..=hour {
            let mut out = s.tick(secs(t));
            s.observe_uptime(secs(t), uptime(1_000_000 - 100 * t), &mut out);
            out.extend(s.on_event(secs(t), log_page(page.clone())));
            for a in out {
                match a {
                    Action::Alarm(Alarm::Rebooted { .. }) => reboots += 1,
                    Action::EventLogLine(_) => lines += 1,
                    Action::Job(Job::Read(_)) => reads += 1,
                    _ => {}
                }
            }
        }
        let allowed = 1 + hour / REBOOT_REACTION_GAP.as_secs();
        assert!((1..=allowed).contains(&reboots), "{reboots} reboot alarms");
        assert!(lines <= 20 * allowed, "{lines} lines passed on again");
        // Reads stay near the poll schedule: each reaction asks for one full comparison.
        let pages = all_pages().len() as u64;
        let scheduled = pages * (hour / 30 + 1);
        assert!(reads <= scheduled + pages * allowed, "{reads} reads");
    }

    /// A second reboot inside the gap is not lost: it is reacted to when the gap ends.
    #[test]
    fn a_second_reboot_inside_the_gap_is_handled_after_it() {
        let mut s = supervisor(SupervisorConfig::default());
        let secs = Duration::from_secs;
        let rebooted = |out: &[Action]| {
            out.iter()
                .filter(|a| matches!(a, Action::Alarm(Alarm::Rebooted { .. })))
                .count()
        };
        let mut out = Vec::new();
        s.observe_uptime(secs(0), uptime(500_000), &mut out);
        s.observe_uptime(secs(30), uptime(20), &mut out);
        assert_eq!(rebooted(&out), 1);
        s.observe_uptime(secs(60), uptime(50), &mut out);
        s.observe_uptime(secs(300), uptime(290), &mut out);
        assert_eq!(rebooted(&out), 1, "no reboot: the uptime went on");
        // It boots again 5 minutes later.
        s.observe_uptime(secs(330), uptime(10), &mut out);
        s.observe_uptime(secs(600), uptime(280), &mut out);
        assert_eq!(rebooted(&out), 1, "held back inside the gap");
        s.observe_uptime(secs(630), uptime(310), &mut out);
        assert_eq!(rebooted(&out), 2);
        s.observe_uptime(secs(660), uptime(340), &mut out);
        s.observe_uptime(secs(1400), uptime(1080), &mut out);
        assert_eq!(rebooted(&out), 2);
    }

    /// The audit's panic was "overflow when adding durations" in the uptime sums, which ends
    /// the device thread. No uptime the type allows, no configured interval and no `now` can
    /// overflow a sum now.
    #[test]
    fn no_time_overflows_a_sum() {
        let extreme = SupervisorConfig {
            status_interval: Duration::MAX,
            slow_interval: Duration::MAX,
            min_reconcile_gap: Duration::MAX,
            reboot_tolerance: Duration::MAX,
            table_uncleared_limit: Some(Duration::MAX),
            ..SupervisorConfig::default()
        };
        let longest = Uptime::new(Uptime::MAX).unwrap();
        let short = Uptime::new(Duration::from_secs(1)).unwrap();
        for config in [SupervisorConfig::default(), extreme] {
            for now in [Duration::ZERO, Duration::from_secs(600), Duration::MAX] {
                let mut s = supervisor(config.clone());
                let mut out = Vec::new();
                s.observe_uptime(Duration::ZERO, longest, &mut out);
                s.observe_uptime(now, longest, &mut out);
                s.tick(now);
                s.observe_uptime(now, short, &mut out);
                s.tick(now);
                s.tick(Duration::MAX);
                for page in polled() {
                    s.on_event(
                        now,
                        ClientEvent::ReadFailed {
                            page,
                            error: ReadError::Parse(ParseError::ModulatorError),
                        },
                    );
                }
                s.tick(Duration::MAX);
            }
        }
    }
}
