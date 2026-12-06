//! The modulator as the control API shows it (SPEC §13.7.1, `GET /api/modulator`): what the
//! plan wants of each of the box's 16 slots against what its status page showed, the drift,
//! the mode, a pause and its time left, why a write is held back, why the writes are halted,
//! whether the box answers; the supervisor's conditions for the alarms; its writes for the
//! event log.
//!
//! The supervisor's thread makes a [`Snapshot`] after each step ([`publish`]) from the
//! supervisor's public state alone (`tb_eqam::supervisor::Supervisor`'s accessors and the
//! desired state), and the readers take it from the [`ModulatorView`]: the control API and the
//! watcher never reach into the supervisor, and the supervisor never waits for them.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value as Json, json};
use tb_eqam::pages::status::{CarrierState, InputState, StreamCell};
use tb_eqam::plan::DesiredState;
use tb_eqam::supervisor::{AlarmKey, ReconcileMode, Supervisor};
use tb_eqam::types::{RfModule, Slot};
use tb_eqam::write::WriteKind;

use crate::alarms::{Condition, Level, Severity};

/// What the readers see of the supervisor: its last snapshot, and its writes not yet logged.
#[derive(Debug, Clone, Default)]
pub struct ModulatorView(Arc<Mutex<Held>>);

/// The last snapshot, and the lines not yet logged.
type Held = (Option<Snapshot>, Vec<(Level, String)>);

/// The supervisor's state at one moment.
#[derive(Debug, Clone)]
pub struct Snapshot {
    /// `GET /api/modulator`'s document.
    pub doc: Json,
    /// The conditions that stand.
    pub conditions: Vec<Condition>,
}

impl ModulatorView {
    fn lock(&self) -> std::sync::MutexGuard<'_, Held> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Replaces the snapshot (`None`: no supervisor runs).
    pub fn set(&self, s: Option<Snapshot>) {
        self.lock().0 = s;
    }

    /// The document, while a supervisor runs.
    pub fn doc(&self) -> Option<Json> {
        self.lock().0.as_ref().map(|s| s.doc.clone())
    }

    /// The conditions that stand (none while no supervisor runs).
    pub fn conditions(&self) -> Vec<Condition> {
        self.lock()
            .0
            .as_ref()
            .map(|s| s.conditions.clone())
            .unwrap_or_default()
    }

    /// Notes a line for the event log (a write, a pause).
    pub fn note(&self, level: Level, text: String) {
        let mut g = self.lock();
        // (bounded: a watcher that does not run does not let it grow)
        if g.1.len() < 64 {
            g.1.push((level, text));
        }
    }

    /// The lines noted since the last call.
    pub fn take_notes(&self) -> Vec<(Level, String)> {
        std::mem::take(&mut self.lock().1)
    }
}

/// A write's line for the event log.
pub fn write_line(w: &tb_eqam::write::WriteReport) -> (Level, String) {
    use tb_eqam::write::WriteOutcome as O;
    let form = match w.kind {
        WriteKind::StreamTable => "statusedit.cgi (stream table)",
        WriteKind::RfPlan => "qamconfig.cgi (RF plan)",
    };
    let (level, what) = match &w.outcome {
        O::Verified => (Level::Ok, "written and read back".to_owned()),
        O::AlreadyInPlace => (Level::Info, "already in place, nothing posted".to_owned()),
        O::Aborted(e) => (Level::Minor, format!("not written: {e}")),
        O::Failed(e) => (Level::Major, format!("FAILED after posting: {e}")),
    };
    let changed: Vec<String> = w
        .after
        .iter()
        .filter(|a| !w.before.contains(a))
        .cloned()
        .collect();
    let mut text = format!("modulator write {form}: {what}");
    if !changed.is_empty() {
        text += &format!(" ({})", changed.join(", "));
    }
    (level, text)
}

/// The supervisor's writes as the control API shows them (`crate::device::DeviceWrites`):
/// why they are halted (the JSON of `/api/state`'s `modulator_writes.halted`), and a resume
/// asked for and not yet taken.
#[derive(Debug, Clone, Default)]
pub struct Writes {
    /// Why the writes are halted, while they are.
    pub halted: Option<Json>,
    /// A resume asked for (`POST /api/modulator/writes/resume`) and not yet taken.
    pub resume_asked: bool,
}

/// A form's name for a person (`form` of a halt: `statusedit`, `qamconfig`).
fn form_name(form: &str) -> &'static str {
    match form {
        "qamconfig" => "RF plan",
        _ => "stream table",
    }
}

/// A halt in plain words (`modulator_writes.halted`): what was written, what went wrong, and
/// the first value the box did not take. For `/healthz` and the alarm.
pub fn halt_text(h: &Json) -> String {
    let form = form_name(h["form"].as_str().unwrap_or(""));
    let mm = h["mismatches"].as_array().map_or(&[][..], |v| &v[..]);
    let mut t = match (h["reason"].as_str(), h["outcome"].as_str()) {
        (Some("same_drift_returned"), _) => {
            format!("the {form} drifted back after every write: something else changes the box")
        }
        (_, Some("aborted")) => format!(
            "the {form} write was stopped before it was sent: {}",
            h["error"].as_str().unwrap_or("no reason given")
        ),
        _ if !mm.is_empty() => format!(
            "the box did not take the {form} write: {} value{} read back differ{}",
            mm.len(),
            if mm.len() == 1 { "" } else { "s" },
            if mm.len() == 1 { "s" } else { "" }
        ),
        _ => format!(
            "the {form} write failed after it was sent: {}",
            h["error"].as_str().unwrap_or("no reason given")
        ),
    };
    if let Some(m) = mm.first() {
        let v = |k: &str| match m[k].as_str() {
            None | Some("") => "nothing".to_owned(),
            Some(x) => x.to_owned(),
        };
        t += &format!(
            " ({}: the plan says {}, the box has {})",
            m["what"].as_str().unwrap_or("?"),
            v("expected"),
            v("observed")
        );
    }
    t
}

/// A value as the operator reads it: an empty one is "nothing".
fn or_nothing(v: &str) -> &str {
    if v.is_empty() { "nothing" } else { v }
}

/// A supervisor's alarm as the operator sees it: its key in `/api/alarms`, its severity, and
/// a title and detail in words (no name of the code: SPEC §13.7). Every [`AlarmKey`] is
/// named here, so a new one does not build until it has words. `halted`: the halt as
/// `/api/state` shows it, for [`AlarmKey::WritesHalted`].
fn alarm_words(
    k: AlarmKey,
    base: &str,
    halted: Option<&Json>,
) -> (String, Severity, String, String) {
    let slot = |s: Slot| s.get();
    match k {
        AlarmKey::Drift => (
            "modulator:drift".into(),
            Severity::Minor,
            "Modulator drift".into(),
            "the box differs from the plan".into(),
        ),
        AlarmKey::Unreachable => (
            "modulator:unreachable".into(),
            Severity::Major,
            "Modulator unreachable".into(),
            format!("its status page at {base} cannot be read"),
        ),
        AlarmKey::ModuleNotLocked(md) => (
            format!("modulator:rf{}", md.index() + 1),
            Severity::Major,
            format!("RF module {} not locked", md.index() + 1),
            "the box's status page does not say Locked".into(),
        ),
        AlarmKey::InputAbsent(s) => (
            format!("modulator:input{}", slot(s)),
            Severity::Major,
            format!("Modulator sees no input on slot {}", slot(s)),
            "the status page shows the slot's input absent".into(),
        ),
        AlarmKey::WritesHalted => (
            "modulator:halted".into(),
            Severity::Major,
            "Modulator writes halted".into(),
            format!(
                "{}; nothing is written to the box until someone resumes the writes",
                halted.map_or_else(|| "a write did not go through".to_owned(), halt_text)
            ),
        ),
        AlarmKey::NotMpts => (
            "modulator:not_mpts".into(),
            Severity::Minor,
            "Modulator not in MPTS mode".into(),
            "the box's pages do not say MPTS; nothing is written to it until they do".into(),
        ),
        AlarmKey::ProgramTableUncleared => (
            "modulator:program_table".into(),
            Severity::Minor,
            "Modulator program table not cleared".into(),
            "the box's program table has not been known to be cleared for longer than the \
             limit; it grows until it runs out of memory, and a reboot of the box clears it"
                .into(),
        ),
        AlarmKey::TablePatchTrouble => (
            "modulator:table_patch".into(),
            Severity::Minor,
            "Modulator program-table patch not working".into(),
            "the patch that keeps the box's program table cleared is not known to be in \
             place and working; the server's log says why"
                .into(),
        ),
        AlarmKey::ProgramsMismatch(s) => (
            format!("modulator:programs{}", slot(s)),
            Severity::Minor,
            format!("Modulator slot {}: programs differ", slot(s)),
            format!(
                "the box's Stream Info shows programs or streams in slot {} that this server \
                 does not send there",
                slot(s)
            ),
        ),
        AlarmKey::Oversubscribed(s) => (
            format!("modulator:oversubscribed{}", slot(s)),
            Severity::Minor,
            format!("Modulator slot {}: input oversubscribed", slot(s)),
            format!(
                "the box's Diagnostics page reports the input of slot {} as oversubscribed",
                slot(s)
            ),
        ),
        AlarmKey::NotManualMode => (
            "modulator:not_manual".into(),
            Severity::Minor,
            "Modulator not in Manual mode".into(),
            "the box's admin page does not show Manual configuration mode; nothing is \
             written to it until it does"
                .into(),
        ),
        AlarmKey::NoLoginLeft => (
            "modulator:no_login".into(),
            Severity::Minor,
            "No login left on the modulator".into(),
            "the box admits no more sessions for this account; nothing is read until one is \
             free"
                .into(),
        ),
    }
}

/// The slot's drift items' prefix in `Mismatch::what` (`slot 3 url`).
fn slot_prefix(s: Slot) -> String {
    format!("slot {} ", s.get())
}

/// The snapshot of `sup` at `now` (the supervisor's time), with the plan's `desired` state,
/// the box's address and the control API's pause.
pub fn snapshot(
    sup: &Supervisor,
    desired: &DesiredState,
    base: &str,
    paused: Option<Instant>,
    writes: Writes,
    now: Duration,
) -> Snapshot {
    let cfg = sup.config();
    let m = sup.metrics();
    let drift = sup.drift();
    let active: Vec<AlarmKey> = sup.alarms_active().copied().collect();
    let unreachable = active.contains(&AlarmKey::Unreachable);
    let left = paused.map(|u| u.saturating_duration_since(Instant::now()).as_secs());
    let mode = match cfg.mode {
        ReconcileMode::Report => "report",
        ReconcileMode::Apply => "apply",
    };
    // why a drift is not being written now, if it is not (the same for both forms: every
    // slot and the RF plan are the plan's, SPEC §10.2)
    let held: Option<String> = if let Some(l) = left {
        Some(format!("the supervisor is paused ({l} s left)"))
    } else if cfg.mode == ReconcileMode::Report {
        Some("report mode: drift is reported, never written".into())
    } else if sup.halted().is_some() {
        Some("writes are halted until someone resumes them".into())
    } else {
        None
    };
    let status = sup.last_status();
    let slots: Vec<Json> = Slot::all()
        .map(|s| {
            let row = status.and_then(|(p, _)| p.rows.iter().find(|r| r.slot == s));
            // (its stream table's items, and the RF plan's about its carrier)
            let items: Vec<&tb_eqam::write::Mismatch> = drift
                .iter()
                .map(|(_, d)| d)
                .filter(|d| d.what.starts_with(&slot_prefix(s)))
                .collect();
            let state = if row.is_none() {
                "not_read"
            } else if items.is_empty() {
                "in_sync"
            } else if held.is_some() {
                "held"
            } else {
                "drift"
            };
            json!({
                "slot": s.get(),
                "rf_channel": desired.rf.channel_of(s).get(),
                "desired": json!({
                    "name": desired.streams.name_text(s),
                    "url": desired.streams.url_text(s),
                    "on": desired.rf.carrier_on(s),
                }),
                "observed": row.map(|r| json!({
                    "name": r.name,
                    "url": match &r.stream {
                        StreamCell::NotAssigned => String::new(),
                        StreamCell::Url(u) => u.to_string(),
                        StreamCell::Other(t) => t.clone(),
                    },
                    "on": r.rf.state == CarrierState::On,
                    "rf_channel": r.rf.channel.map(|c| c.get()),
                    "input": match &r.input {
                        InputState::Present => "present",
                        InputState::Absent => "absent",
                        InputState::NotAssigned => "not_assigned",
                        InputState::Unknown(_) => "unknown",
                    },
                    "bitrate_bps": r.bitrate.map(|(avg, _)| avg.0),
                })),
                "state": state,
                "drift": items.iter().map(|d| json!({
                    "what": d.what, "expected": d.expected, "observed": d.observed,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    let modules: Vec<Json> = RfModule::all()
        .into_iter()
        .map(|md| {
            let p = desired.rf.module(md);
            json!({
                "module": md.index() + 1,
                "first_rf_channel": p.first_channel.carriers()[0].get(),
                "carriers_on": p.carriers_on,
                "locked": m.rf_locked[md.index()],
            })
        })
        .collect();
    let doc = json!({
        "base_url": base,
        "mode": mode,
        "reachable": status.is_some() && !unreachable,
        "read_age_s": status.map(|(_, at)| now.saturating_sub(*at).as_secs()),
        "paused": left.is_some(),
        "paused_left_s": left,
        "halted": writes.halted,
        "resume_asked": writes.resume_asked,
        "held_back": held,
        "writes": {
            "stream_table": m.writes_total.get(&WriteKind::StreamTable).copied().unwrap_or(0),
            "rf_plan": m.writes_total.get(&WriteKind::RfPlan).copied().unwrap_or(0),
        },
        "drift": drift.iter().map(|(k, d)| json!({
            "form": match k { WriteKind::StreamTable => "stream_table", WriteKind::RfPlan => "rf_plan" },
            "what": d.what, "expected": d.expected, "observed": d.observed,
        })).collect::<Vec<_>>(),
        "alarms": active
            .iter()
            .map(|k| alarm_words(*k, base, writes.halted.as_ref()).0)
            .collect::<Vec<_>>(),
        "level_dbmv": desired.rf.level().get(),
        "temperature_tenths_f": m.temperature_tenths_f,
        "uptime_s": m.uptime_seconds,
        "rf_modules": modules,
        "slots": slots,
    });
    let mut conditions = Vec::new();
    let mut c = |key: String, severity, title: String, detail: String| {
        conditions.push(Condition {
            key,
            severity,
            origin: "modulator",
            title,
            detail,
        })
    };
    if let Some(l) = left {
        c(
            "modulator:paused".into(),
            Severity::Minor,
            "Modulator supervisor paused".into(),
            format!("no reads and no writes for {l} s more"),
        );
    }
    if !drift.is_empty() {
        let next = held.clone().unwrap_or_else(|| {
            format!(
                "apply writes it once it is seen on {} polls in a row",
                cfg.confirm_polls
            )
        });
        c(
            "modulator:drift".into(),
            Severity::Minor,
            "Modulator drift".into(),
            format!(
                "{} item{}: {}: the box has {}, the plan says {}; {next}",
                drift.len(),
                if drift.len() == 1 { "" } else { "s" },
                drift[0].1.what,
                or_nothing(&drift[0].1.observed),
                or_nothing(&drift[0].1.expected)
            ),
        );
    }
    for k in &active {
        // (the drift's condition is made above, from the drift itself)
        if *k != AlarmKey::Drift {
            let (key, severity, title, detail) = alarm_words(*k, base, writes.halted.as_ref());
            c(key, severity, title, detail);
        }
    }
    Snapshot { doc, conditions }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]
mod tests {
    use super::*;
    use tb_eqam::client::{ClientEvent, Observation};
    use tb_eqam::pages::status::StatusPage;

    /// The box's status page as captured, read by a supervisor of the example's plan: all 16
    /// slots, desired against observed; a slot whose URL differs is drift, written in apply
    /// mode and held back while paused or in report mode; nothing read yet is `not_read`, not
    /// in sync. The document meets the OpenAPI schema of `GET /api/modulator`, and the
    /// conditions say drift and pause.
    #[test]
    fn desired_against_observed() {
        let d = crate::config::load(&crate::config::tests::example_with_modulator())
            .unwrap()
            .device
            .unwrap();
        let mut cfg = d.supervisor.clone();
        cfg.mode = ReconcileMode::Apply;
        let mut sup = Supervisor::new(cfg, d.desired.clone(), Duration::ZERO);
        let snap = snapshot(
            &sup,
            &d.desired,
            "http://box",
            None,
            Writes::default(),
            Duration::ZERO,
        );
        let slots = snap.doc["slots"].as_array().unwrap();
        assert_eq!(slots.len(), 16);
        assert!(slots.iter().all(|s| s["state"] == "not_read"));
        assert_eq!(snap.doc["reachable"], false);
        let page = StatusPage::parse(include_bytes!("testdata/status.cgi.html")).unwrap();
        sup.on_event(
            Duration::from_secs(1),
            ClientEvent::Observed(Box::new(Observation::Status(page))),
        );
        let snap = snapshot(
            &sup,
            &d.desired,
            "http://box",
            None,
            Writes::default(),
            Duration::from_secs(3),
        );
        let doc = &snap.doc;
        crate::openapi_check::check_answer(
            "GET",
            "/api/modulator",
            "200 OK",
            "application/json",
            &doc.to_string(),
        );
        assert_eq!(
            (&doc["reachable"], &doc["read_age_s"]),
            (&json!(true), &json!(2))
        );
        let slots = doc["slots"].as_array().unwrap();
        assert!(slots.iter().all(|s| !s["observed"].is_null()));
        let drifted: Vec<&Json> = slots.iter().filter(|s| s["state"] != "in_sync").collect();
        // (in apply mode every drift is written: the stream table's and the RF plan's)
        assert!(drifted.iter().all(|s| s["state"] == "drift"), "{doc:#}");
        assert!(
            !drifted.is_empty(),
            "the example plan differs from the captured box"
        );
        if let Some(s) = drifted.first() {
            assert!(!s["drift"].as_array().unwrap().is_empty());
            assert!(snap.conditions.iter().any(|c| c.key == "modulator:drift"));
        }
        // paused: a drifted slot is held, and the pause is a condition
        let until = Instant::now() + Duration::from_secs(600);
        let snap = snapshot(
            &sup,
            &d.desired,
            "http://box",
            Some(until),
            Writes::default(),
            Duration::from_secs(3),
        );
        assert_eq!(snap.doc["paused"], true);
        assert!(snap.doc["paused_left_s"].as_u64().unwrap() > 590);
        assert!(snap.conditions.iter().any(|c| c.key == "modulator:paused"));
        let held = snap.doc["slots"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["state"] == "held")
            .count();
        assert_eq!(held, drifted.len());
        assert!(snap.doc["held_back"].as_str().unwrap().contains("paused"));
    }

    /// Halted writes: `/api/modulator` gives the halt as `/api/state` does, and the alarm
    /// says in words what the box did not take (no enum's name), both ways: no halt, no
    /// alarm and no `halted`.
    #[test]
    fn halted_writes_are_shown_in_words() {
        let h = json!({
            "reason": "write_failed", "form": "statusedit", "outcome": "failed",
            "error": "read-back differs in 1 values", "posts": 1,
            "mismatches": [{"what": "slot 1 url", "expected": "UDP://239.10.0.1:5000",
                            "observed": ""}],
            "since_unix": 1_700_000_000,
        });
        assert_eq!(
            halt_text(&h),
            "the box did not take the stream table write: 1 value read back differs \
             (slot 1 url: the plan says UDP://239.10.0.1:5000, the box has nothing)"
        );
        let back = json!({
            "reason": "same_drift_returned", "form": "qamconfig", "outcome": null,
            "error": "x", "posts": null, "mismatches": [], "since_unix": 0,
        });
        assert_eq!(
            halt_text(&back),
            "the RF plan drifted back after every write: something else changes the box"
        );
        let d = crate::config::load(&crate::config::tests::example_with_modulator())
            .unwrap()
            .device
            .unwrap();
        let sup = Supervisor::new(d.supervisor.clone(), d.desired.clone(), Duration::ZERO);
        let w = Writes {
            halted: Some(h.clone()),
            resume_asked: true,
        };
        let snap = snapshot(&sup, &d.desired, "http://box", None, w, Duration::ZERO);
        assert_eq!(snap.doc["halted"], h);
        assert_eq!(snap.doc["resume_asked"], true);
        crate::openapi_check::check_answer(
            "GET",
            "/api/modulator",
            "200 OK",
            "application/json",
            &snap.doc.to_string(),
        );
        let snap = snapshot(
            &sup,
            &d.desired,
            "http://box",
            None,
            Writes::default(),
            Duration::ZERO,
        );
        assert!(snap.doc["halted"].is_null());
        assert!(!snap.conditions.iter().any(|c| c.key == "modulator:halted"));
    }

    /// Every alarm of the supervisor has a title and detail in words: no enum's name (the
    /// UI's rule, SPEC §13.7), and a key of lower case, distinct for each alarm.
    #[test]
    fn every_alarm_is_in_words() {
        let s = Slot::new(3).unwrap();
        let keys = [
            AlarmKey::Unreachable,
            AlarmKey::NotMpts,
            AlarmKey::Drift,
            AlarmKey::WritesHalted,
            AlarmKey::ModuleNotLocked(RfModule::all()[1]),
            AlarmKey::ProgramTableUncleared,
            AlarmKey::TablePatchTrouble,
            AlarmKey::ProgramsMismatch(s),
            AlarmKey::Oversubscribed(s),
            AlarmKey::InputAbsent(s),
            AlarmKey::NotManualMode,
            AlarmKey::NoLoginLeft,
        ];
        let mut seen = std::collections::BTreeSet::new();
        for k in keys {
            let (key, _, title, detail) = alarm_words(k, "http://box", None);
            let debug = format!("{k:?}");
            let name = debug.split('(').next().unwrap();
            for text in [&title, &detail] {
                assert!(!text.contains(name), "{k:?}: {text}");
                assert!(!text.contains("::") && !text.contains('{'), "{k:?}: {text}");
            }
            assert!(key.starts_with("modulator:"), "{key}");
            assert_eq!(key, key.to_lowercase());
            assert!(!key.contains(['(', ' ']), "{key}");
            assert!(seen.insert(key.clone()), "{key} twice");
        }
    }

    /// A write's line says what was written and how it went.
    #[test]
    fn a_write_s_line() {
        use tb_eqam::write::{WriteOutcome, WriteReport};
        let (level, text) = write_line(&WriteReport {
            kind: WriteKind::StreamTable,
            outcome: WriteOutcome::Verified,
            posts: 1,
            before: vec!["slot 3 url = a".into()],
            after: vec!["slot 3 url = b".into()],
            post_responses: vec![],
        });
        assert_eq!(level, Level::Ok);
        assert_eq!(
            text,
            "modulator write statusedit.cgi (stream table): written and read back (slot 3 url = b)"
        );
    }
}
