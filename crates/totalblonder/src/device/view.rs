//! The modulator as the control API shows it (SPEC §13.7.1, `GET /api/modulator`): what the
//! plan wants of each of the box's 16 slots against what its status page showed, the drift,
//! the mode, a pause and its time left, why a write is held back, whether the box answers;
//! the supervisor's conditions for the alarms; its writes for the event log.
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
    // why a drift of each form is not being written now, if it is not
    let held = |k: WriteKind| -> Option<String> {
        if let Some(l) = left {
            return Some(format!("the supervisor is paused ({l} s left)"));
        }
        if cfg.mode == ReconcileMode::Report {
            return Some("report mode: drift is reported, never written".into());
        }
        if let Some(h) = sup.halted() {
            return Some(format!("writes are stopped: {h:?}"));
        }
        sup.held_back(k)
    };
    let status = sup.last_status();
    let slots: Vec<Json> = Slot::all()
        .map(|s| {
            let row = status.and_then(|(p, _)| p.rows.iter().find(|r| r.slot == s));
            // (its stream table's items, and the RF plan's about its carrier)
            let mine: Vec<&(WriteKind, tb_eqam::write::Mismatch)> = drift
                .iter()
                .filter(|(_, d)| d.what.starts_with(&slot_prefix(s)))
                .collect();
            let items: Vec<&tb_eqam::write::Mismatch> = mine.iter().map(|(_, d)| d).collect();
            let state = if row.is_none() {
                "not_read"
            } else if items.is_empty() {
                "in_sync"
            } else if mine.iter().any(|(k, _)| held(*k).is_some()) {
                "held"
            } else {
                "drift"
            };
            json!({
                "slot": s.get(),
                "rf_channel": desired.rf.channel_of(s).get(),
                "desired": desired.streams.get(s).map(|_| json!({
                    "name": desired.streams.name_text(s).unwrap_or_default(),
                    "url": desired.streams.url_text(s).unwrap_or_default(),
                    "on": desired.rf.carrier_on(s),
                })),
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
        "halted": sup.halted().map(|h| format!("{h:?}")),
        "held_back": {
            "stream_table": held(WriteKind::StreamTable),
            "rf_plan": held(WriteKind::RfPlan),
        },
        "writes": {
            "stream_table": m.writes_total.get(&WriteKind::StreamTable).copied().unwrap_or(0),
            "rf_plan": m.writes_total.get(&WriteKind::RfPlan).copied().unwrap_or(0),
        },
        "drift": drift.iter().map(|(k, d)| json!({
            "form": match k { WriteKind::StreamTable => "stream_table", WriteKind::RfPlan => "rf_plan" },
            "what": d.what, "expected": d.expected, "observed": d.observed,
        })).collect::<Vec<_>>(),
        "alarms": active.iter().map(|k| format!("{k:?}")).collect::<Vec<_>>(),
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
            format!("no reads, no writes for {l} s more (POST /api/modulator/resume)"),
        );
    }
    if !drift.is_empty() {
        let k = drift[0].0;
        let next = held(k).unwrap_or_else(|| {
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
                "{} item{}: {}: box has {:?}, the plan says {:?}; {next}",
                drift.len(),
                if drift.len() == 1 { "" } else { "s" },
                drift[0].1.what,
                drift[0].1.observed,
                drift[0].1.expected
            ),
        );
    }
    for k in &active {
        match k {
            AlarmKey::Drift => {}
            AlarmKey::Unreachable => c(
                "modulator:unreachable".into(),
                Severity::Major,
                "Modulator unreachable".into(),
                format!("its status page at {base} cannot be read"),
            ),
            AlarmKey::ModuleNotLocked(md) => c(
                format!("modulator:rf{}", md.index() + 1),
                Severity::Major,
                format!("RF module {} not locked", md.index() + 1),
                "the box's status page does not say Locked".into(),
            ),
            AlarmKey::InputAbsent(s) => c(
                format!("modulator:input{}", s.get()),
                Severity::Major,
                format!("Modulator sees no input on slot {}", s.get()),
                "the status page shows the slot's input absent".into(),
            ),
            AlarmKey::WritesHalted => c(
                "modulator:halted".into(),
                Severity::Major,
                "Modulator writes stopped".into(),
                sup.halted().map(|h| format!("{h:?}")).unwrap_or_default(),
            ),
            other => c(
                format!("modulator:{other:?}").to_lowercase(),
                Severity::Minor,
                format!("Modulator: {other:?}"),
                "the supervisor's alarm (GUIDE §9.3)".into(),
            ),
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
        let snap = snapshot(&sup, &d.desired, "http://box", None, Duration::ZERO);
        let slots = snap.doc["slots"].as_array().unwrap();
        assert_eq!(slots.len(), 16);
        assert!(slots.iter().all(|s| s["state"] == "not_read"));
        assert_eq!(snap.doc["reachable"], false);
        let page = StatusPage::parse(include_bytes!(
            "../../../tb-eqam/tests/fixtures/status.cgi.html"
        ))
        .unwrap();
        sup.on_event(
            Duration::from_secs(1),
            ClientEvent::Observed(Box::new(Observation::Status(page))),
        );
        let snap = snapshot(&sup, &d.desired, "http://box", None, Duration::from_secs(3));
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
        // (in apply mode the stream table's drift is written; the RF plan's is held back
        // unless write_rf_plan: a slot whose carrier differs is held)
        assert!(
            drifted
                .iter()
                .all(|s| s["state"] == "drift" || s["state"] == "held"),
            "{doc:#}"
        );
        assert!(drifted.iter().any(|s| s["state"] == "drift"), "{doc:#}");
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
        assert!(
            snap.doc["held_back"]["stream_table"]
                .as_str()
                .unwrap()
                .contains("paused")
        );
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
