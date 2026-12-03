//! When the unit is visited, and what each visit's result means for the next one: the
//! [`Patcher`], a pure state machine. Times are `Duration`s since the adapter's start, as in
//! the supervisor; every sum saturates.
//!
//! A visit is due
//!
//! * once the supervisor has reached the unit (its first status page), at start,
//! * at once when the supervisor sees the unit's uptime fall (a boot: the patch is in RAM
//!   and is gone),
//! * [`PatchConfig::check_interval`] after a visit that found the patch in place and the
//!   table cleared (this is what catches a `mux_sync` started again without a boot),
//! * [`CONFIRM_DELAY`] after a visit that wrote, and after one that found the patch in place
//!   with the table's counters still high, at most [`CONFIRM_TRIES`] times in a row:
//!   `mux_sync` makes a pass every 33 s and the first patched pass clears the table. The
//!   table counts as cleared only when a visit that did not write finds the patched
//!   instruction and no counter above what a cleared table holds,
//! * after a visit that failed, [`FIRST_RETRY`] later, then twice that, and so on up to the
//!   check interval,
//! * after a visit that a guard refused, one check interval later: the unit is not the one
//!   the patch was made for, and asking again soon would find the same,
//!
//! and never while the unit has been up for less than [`BOOT_SETTLE`] (`mux_sync` may not
//! have started), while the supervisor is paused or the unit not reached, or while the patch
//! is turned off.

use std::time::Duration;

use super::run::{Failure, Refusal, Report, Verdict, Written};
use super::tool::TableReading;

/// The check interval unless configured: 6 hours.
///
/// The table needs about 86 hours to leave its memory with the mix of 64 sessions of
/// 2026-12-02 and, by the same arithmetic, more than 40 with every carrier full (16 to 24
/// bytes a pass per program, 111 KB from the last MPTS record to the table's end:
/// docs/notes/corruption-48.md §2a, §9, §10.3). A boot is seen by the uptime within a status
/// poll, so the interval only bounds how long a `mux_sync` restarted by hand runs unpatched,
/// which nothing on the unit does by itself. Six hours is a seventh of the shortest of those
/// times, and four Administrator logins a day over the clear-text telnet and FTP.
pub const DEFAULT_CHECK_INTERVAL: Duration = Duration::from_secs(6 * 3600);
/// A unit that has been up for less is not visited yet.
pub const BOOT_SETTLE: Duration = Duration::from_secs(120);
/// The wait before the visit that looks for the patch's effect: two passes of `mux_sync`
/// and some (`apply.py` waits the same).
pub const CONFIRM_DELAY: Duration = Duration::from_secs(75);
/// How many times in a row the effect is looked for before its absence is trouble.
pub const CONFIRM_TRIES: u32 = 2;
/// The wait after the first failed visit; doubled after each further one.
pub const FIRST_RETRY: Duration = Duration::from_secs(60);
/// Failed visits in a row before the failure is an alarm: one failure (a unit still booting,
/// a connection that broke) is retried a minute later without one.
pub const ALARM_AFTER_FAILURES: u32 = 2;

/// The patch's settings (`[modulator.program_table]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PatchConfig {
    /// Keep the patch in the running `mux_sync`.
    pub enabled: bool,
    /// How long after a good check the next one is made.
    pub check_interval: Duration,
}

impl Default for PatchConfig {
    fn default() -> Self {
        PatchConfig {
            enabled: true,
            check_interval: DEFAULT_CHECK_INTERVAL,
        }
    }
}

/// Why the patch is not known to be in place and working.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trouble {
    /// A guard did not hold: nothing was written, and nothing will be until it holds.
    Refused(Refusal),
    /// Visits keep failing.
    Failed(Failure),
    /// The patched instruction is in place and the table's counters stay above what a
    /// cleared table holds: the patch is not doing its work.
    NotEffective(TableReading),
    /// The tool's file could not be removed from the unit's `/tmp`.
    LeftBehind,
}

/// [`Trouble`] as a label (`device_table_patch_trouble{reason}`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[allow(
    missing_docs,
    reason = "each names the variant of Refusal or Failure it stands for"
)]
pub enum TroubleReason {
    Login,
    Firmware,
    AddressMap,
    Binary,
    Context,
    SiteWord,
    Tool,
    Link,
    Garbled,
    Process,
    Upload,
    NoAnswer,
    Write,
    NotEffective,
    LeftBehind,
}

impl TroubleReason {
    /// Every reason.
    pub const ALL: [TroubleReason; 15] = [
        TroubleReason::Login,
        TroubleReason::Firmware,
        TroubleReason::AddressMap,
        TroubleReason::Binary,
        TroubleReason::Context,
        TroubleReason::SiteWord,
        TroubleReason::Tool,
        TroubleReason::Link,
        TroubleReason::Garbled,
        TroubleReason::Process,
        TroubleReason::Upload,
        TroubleReason::NoAnswer,
        TroubleReason::Write,
        TroubleReason::NotEffective,
        TroubleReason::LeftBehind,
    ];

    /// The label.
    pub fn as_str(self) -> &'static str {
        match self {
            TroubleReason::Login => "login",
            TroubleReason::Firmware => "firmware",
            TroubleReason::AddressMap => "address_map",
            TroubleReason::Binary => "binary",
            TroubleReason::Context => "context",
            TroubleReason::SiteWord => "site_word",
            TroubleReason::Tool => "tool",
            TroubleReason::Link => "link",
            TroubleReason::Garbled => "garbled",
            TroubleReason::Process => "process",
            TroubleReason::Upload => "upload",
            TroubleReason::NoAnswer => "no_answer",
            TroubleReason::Write => "write",
            TroubleReason::NotEffective => "not_effective",
            TroubleReason::LeftBehind => "left_behind",
        }
    }
}

impl Trouble {
    /// Its label.
    pub fn reason(&self) -> TroubleReason {
        match self {
            Trouble::Refused(r) => match r {
                Refusal::Login => TroubleReason::Login,
                Refusal::Firmware { .. } => TroubleReason::Firmware,
                Refusal::AddressMap { .. } => TroubleReason::AddressMap,
                Refusal::Binary { .. } => TroubleReason::Binary,
                Refusal::Context { .. } => TroubleReason::Context,
                Refusal::SiteWord { .. } => TroubleReason::SiteWord,
                Refusal::Tool { .. } => TroubleReason::Tool,
            },
            Trouble::Failed(f) => match f {
                Failure::Link { .. } => TroubleReason::Link,
                Failure::Garbled { .. } => TroubleReason::Garbled,
                Failure::Process { .. } => TroubleReason::Process,
                Failure::Upload => TroubleReason::Upload,
                Failure::NoAnswer => TroubleReason::NoAnswer,
                Failure::Write { .. } => TroubleReason::Write,
                // (not trouble: the patcher never raises it)
                Failure::Stopped => TroubleReason::Link,
            },
            Trouble::NotEffective(_) => TroubleReason::NotEffective,
            Trouble::LeftBehind => TroubleReason::LeftBehind,
        }
    }
}

/// What a finished visit means outside the patcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchEvent {
    /// A word was written into the unit's memory.
    Written {
        /// The word.
        wrote: Written,
        /// The table's counters as read just after it, before the first patched pass: how
        /// far the table had grown (their largest, and how far past the table the writes
        /// had gone).
        table: Option<TableReading>,
    },
    /// The patched instruction is in place and the counters are a cleared table's: at this
    /// moment the table is known not to be growing.
    TableCleared,
    /// The patch is not known to be in place and working (raised once per reason).
    Trouble(Trouble),
    /// The trouble is over.
    TroubleOver,
}

/// How a visit ended, for `device_table_patch_runs_total{result}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RunResult {
    /// The patch was found in place.
    InPlace,
    /// The patch was written.
    Written,
    /// A guard refused.
    Refused,
    /// The visit failed.
    Failed,
}

impl RunResult {
    /// Every result.
    pub const ALL: [RunResult; 4] = [
        RunResult::InPlace,
        RunResult::Written,
        RunResult::Refused,
        RunResult::Failed,
    ];

    /// The label.
    pub fn as_str(self) -> &'static str {
        match self {
            RunResult::InPlace => "in_place",
            RunResult::Written => "written",
            RunResult::Refused => "refused",
            RunResult::Failed => "failed",
        }
    }
}

/// The patch's metrics (SPEC §11.3).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TablePatchMetrics {
    /// `device_table_patch_enabled`.
    pub enabled: bool,
    /// `device_table_patch_in_place`: 1 when the last visit that read the instruction found
    /// the patched one and a cleared table, and no boot has been seen since; 0 when a visit
    /// found otherwise or none has got that far, while the effect of a write is waited for,
    /// and after a boot until the next visit; nothing before the first visit and while the
    /// patch is turned off.
    pub in_place: Option<bool>,
    /// `device_table_patch_seconds_since_check`: since the last visit that read the
    /// instruction and found the patch in place.
    pub seconds_since_check: Option<u64>,
    /// `device_table_patch_seconds_since_write`: since this server last wrote the patch.
    pub seconds_since_write: Option<u64>,
    /// `device_table_patch_writes_total`.
    pub writes_total: u64,
    /// `device_table_patch_runs_total{result}`, in the order of [`RunResult::ALL`].
    pub runs_total: [u64; 4],
    /// `device_table_patch_trouble{reason}`: the reason standing now, if any.
    pub trouble: Option<TroubleReason>,
}

/// Decides when the unit is visited.
#[derive(Debug, Clone)]
pub struct Patcher {
    config: PatchConfig,
    next_at: Duration,
    running: bool,
    reboot_during_run: bool,
    /// Failed visits in a row.
    failures: u32,
    /// Visits in a row that found the patch in place and the counters high.
    settling: u32,
    in_place: Option<bool>,
    /// The trouble of the last visit, and the one an alarm stands for.
    standing: Option<TroubleReason>,
    alarmed: Option<TroubleReason>,
    checked_at: Option<Duration>,
    wrote_at: Option<Duration>,
    writes: u64,
    runs: [u64; 4],
}

impl Patcher {
    /// A patcher whose first visit is due as soon as the unit is reached.
    pub fn new(config: PatchConfig, now: Duration) -> Self {
        Patcher {
            config,
            next_at: now,
            running: false,
            reboot_during_run: false,
            failures: 0,
            settling: 0,
            in_place: None,
            standing: None,
            alarmed: None,
            checked_at: None,
            wrote_at: None,
            writes: 0,
            runs: [0; 4],
        }
    }

    /// The settings.
    pub fn config(&self) -> PatchConfig {
        self.config
    }

    /// New settings (a reload). Turned on: a visit is due now. Turned off: nothing more is
    /// visited and the trouble, if any, is over. A shorter interval pulls the next check in.
    pub fn set_config(&mut self, config: PatchConfig, now: Duration) -> Vec<PatchEvent> {
        let was = self.config;
        self.config = config;
        let mut out = Vec::new();
        if !config.enabled {
            self.in_place = None;
            self.standing = None;
            self.failures = 0;
            self.settling = 0;
            if self.alarmed.take().is_some() {
                out.push(PatchEvent::TroubleOver);
            }
        } else if !was.enabled {
            self.next_at = now;
        } else {
            self.next_at = self.next_at.min(now.saturating_add(config.check_interval));
        }
        out
    }

    /// The supervisor saw the unit's uptime fall: the patch is gone with the old `mux_sync`.
    /// A visit is due now (once the unit has been up for [`BOOT_SETTLE`]); a visit under way
    /// is not believed.
    pub fn unit_rebooted(&mut self, now: Duration) {
        if !self.config.enabled {
            return;
        }
        self.in_place = Some(false);
        self.failures = 0;
        self.settling = 0;
        self.next_at = now;
        if self.running {
            self.reboot_during_run = true;
        }
    }

    /// Whether a visit should start at `now`. `unit_uptime` is the uptime of a unit the
    /// supervisor has reached and is not paused for, `None` otherwise.
    pub fn due(&self, now: Duration, unit_uptime: Option<Duration>) -> bool {
        self.config.enabled
            && !self.running
            && now >= self.next_at
            && unit_uptime.is_some_and(|u| u >= BOOT_SETTLE)
    }

    /// When the next visit is due at the earliest.
    pub fn next_at(&self) -> Duration {
        self.next_at
    }

    /// A visit starts.
    pub fn begin(&mut self) {
        self.running = true;
        self.reboot_during_run = false;
    }

    /// Whether a visit is under way.
    pub fn running(&self) -> bool {
        self.running
    }

    fn wait_after_failure(&self) -> Duration {
        let doublings = self.failures.saturating_sub(1).min(20);
        FIRST_RETRY
            .saturating_mul(1 << doublings)
            .min(self.config.check_interval)
    }

    /// Notes `t` and makes it an alarm when it is due one (`at_once`, or enough failures in a
    /// row) and is not the one standing.
    fn trouble(&mut self, t: Trouble, at_once: bool, out: &mut Vec<PatchEvent>) {
        let reason = t.reason();
        self.standing = Some(reason);
        if (at_once || self.failures >= ALARM_AFTER_FAILURES) && self.alarmed != Some(reason) {
            self.alarmed = Some(reason);
            out.push(PatchEvent::Trouble(t));
        }
    }

    /// A failed visit: counted, retried after a growing wait.
    fn failed(&mut self, now: Duration, t: Trouble, at_once: bool, out: &mut Vec<PatchEvent>) {
        self.failures = self.failures.saturating_add(1);
        self.trouble(t, at_once, out);
        self.next_at = now.saturating_add(self.wait_after_failure());
    }

    /// The visit that [`Patcher::begin`] started has ended with `report`.
    pub fn finished(&mut self, now: Duration, report: &Report) -> Vec<PatchEvent> {
        let mut out = Vec::new();
        self.running = false;
        let result = match (report.verdict(), report.wrote()) {
            (Verdict::InPlace, Some(_)) => RunResult::Written,
            (Verdict::InPlace, None) => RunResult::InPlace,
            (Verdict::Refused(_), _) => RunResult::Refused,
            (Verdict::Failed(_) | Verdict::Unpatched, _) => RunResult::Failed,
        };
        if let Some(n) = RunResult::ALL
            .iter()
            .position(|r| *r == result)
            .and_then(|i| self.runs.get_mut(i))
        {
            *n = n.saturating_add(1);
        }
        // A write is a fact whatever else the visit found, and whatever the settings are now.
        if let Some(wrote) = report.wrote() {
            self.writes = self.writes.saturating_add(1);
            self.wrote_at = Some(now);
            out.push(PatchEvent::Written {
                wrote,
                table: report.table(),
            });
        }
        if !self.config.enabled {
            return out;
        }
        if std::mem::take(&mut self.reboot_during_run) {
            // What this visit saw was the unit before its boot, or half of each.
            self.in_place = Some(false);
            self.next_at = now;
            return out;
        }
        match report.verdict() {
            Verdict::InPlace => {
                self.checked_at = Some(now);
                let reading = report.table().unwrap_or_default();
                if report.wrote().is_some() {
                    // Written by this visit. Whatever the counters say now, no patched pass
                    // has run: the effect is looked for by the next visits.
                    self.in_place = Some(false);
                    self.settling = 0;
                    self.next_at = now.saturating_add(CONFIRM_DELAY);
                } else if !report.confirms_cleared() {
                    self.in_place = Some(false);
                    if self.settling < CONFIRM_TRIES {
                        // Written a moment ago (by hand, or by a visit whose effect has
                        // not shown yet): the next pass of mux_sync clears the table.
                        self.settling += 1;
                        self.next_at = now.saturating_add(CONFIRM_DELAY);
                    } else {
                        self.failed(now, Trouble::NotEffective(reading), true, &mut out);
                    }
                } else {
                    self.settling = 0;
                    self.in_place = Some(true);
                    out.push(PatchEvent::TableCleared);
                    if report.left_behind() {
                        self.failed(now, Trouble::LeftBehind, false, &mut out);
                    } else {
                        self.failures = 0;
                        self.standing = None;
                        if self.alarmed.take().is_some() {
                            out.push(PatchEvent::TroubleOver);
                        }
                        self.next_at = now.saturating_add(self.config.check_interval);
                    }
                }
            }
            Verdict::Refused(r) => {
                self.in_place = Some(false);
                self.failures = 0;
                self.settling = 0;
                self.trouble(Trouble::Refused(r.clone()), true, &mut out);
                self.next_at = now.saturating_add(self.config.check_interval);
            }
            Verdict::Failed(Failure::Stopped) => self.next_at = now,
            Verdict::Failed(f) => {
                if self.in_place.is_none() {
                    self.in_place = Some(false);
                }
                self.failed(now, Trouble::Failed(f.clone()), false, &mut out);
            }
            // (a visit that only looks is not this patcher's; were one given, it is retried)
            Verdict::Unpatched => {
                self.in_place = Some(false);
                self.next_at = now.saturating_add(FIRST_RETRY);
            }
        }
        out
    }

    /// The metrics at `now`.
    pub fn metrics(&self, now: Duration) -> TablePatchMetrics {
        let since = |t: Option<Duration>| t.map(|t| now.saturating_sub(t).as_secs());
        TablePatchMetrics {
            enabled: self.config.enabled,
            in_place: self.in_place,
            seconds_since_check: since(self.checked_at),
            seconds_since_write: since(self.wrote_at),
            writes_total: self.writes,
            runs_total: self.runs,
            trouble: self.standing,
        }
    }
}
