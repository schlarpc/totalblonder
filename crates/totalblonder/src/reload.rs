//! Live reload of the configuration (SPEC §13.4): `SIGHUP`, `POST /api/reload`, or offline
//! `--reload-at`, one transaction each.
//!
//! 1. Read the file and run every check `--check` and `--check --env` run (against this
//!    host, the ports this server holds counted as its own, and the state file's source ids).
//! 2. Diff it against the running file and plan: every changed key with its class
//!    ([`keys::KEYS`]), and the plan's actions ([`plan::plan`]).
//! 3. If anything needs a restart, apply nothing and say which keys and why.
//! 4. Else apply, in order: the video hub (programs, statmux, overload: the one step that can
//!    fail, by its thread being gone, and then nothing has been applied), the programs'
//!    importance for their decoder threads, the tables.
//!
//! A change that cannot go on air at once is a **sequence the server owns** ([`Flight`]): the
//! files in between are the server's own ([`stage`]), each step is the transaction above on
//! its file, and a step that must wait (a guard time, a change still going on air, a carrier
//! still ending) is tried again by [`Reloader::poll`] until it may go. The operator reloads
//! once.
//!
//! The outcome is one wide event (`config.reload`), `/healthz`, `/api/config` (the
//! generation, when, and the last reload's result) and the metrics `config_reload_total
//! {result}` and `config_generation`.

pub mod beside;
#[cfg(test)]
mod in_place;
pub mod keys;
pub mod plan;
pub mod stage;

pub use keys::{Change, Effect, KEYS, KeyChange, changed_keys};
pub use plan::{Limits, Member, Plan, ProgramChange, Refusal, TablesChange};

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::config::{Host, Plant};
use crate::metrics::{Counter, Gauge};

/// How a reload ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Its changes are applied.
    Applied,
    /// The file gives the plan that runs: nothing to do.
    Unchanged,
    /// It changes something that needs a restart: nothing is applied.
    Refused,
    /// The file does not load, or the host does not have what it needs: nothing is applied.
    Invalid,
    /// It could not be applied (the video hub's thread is gone): nothing is applied.
    Failed,
    /// A dry run (`--reload --dry-run`): it would be applied as the report says; nothing is.
    Planned,
    /// It is accepted and takes several steps or a wait: the server makes them in order
    /// ([`Flight`]); the report says which are applied and what the next one waits for, and
    /// the last report (`GET /api/config`) says how it ended.
    Started,
}

impl Outcome {
    /// Every result, in the order of the metric's series.
    pub const ALL: [Outcome; 5] = [
        Outcome::Applied,
        Outcome::Unchanged,
        Outcome::Refused,
        Outcome::Invalid,
        Outcome::Failed,
    ];

    /// Its name (the metric's label, the event's field).
    pub fn name(self) -> &'static str {
        match self {
            Outcome::Applied => "applied",
            Outcome::Unchanged => "unchanged",
            Outcome::Refused => "refused",
            Outcome::Invalid => "invalid",
            Outcome::Failed => "failed",
            Outcome::Planned => "planned",
            Outcome::Started => "started",
        }
    }
}

/// One reload's outcome, as reported.
#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    /// The reload's id (1, 2, … from the start; `GET /api/reloads/{id}`); `None` for a dry
    /// run, which is no reload.
    pub id: Option<u64>,
    /// How it ended.
    pub result: Outcome,
    /// The configuration generation after it (1 at start, one more per applied reload).
    pub generation: u64,
    /// When, Unix seconds.
    pub at_unix: i64,
    /// The keys the file changed, each `where (class)`.
    pub keys: Vec<String>,
    /// What was applied (a dry run: what would be), each line of a reload of several steps
    /// with its step.
    pub actions: Vec<String>,
    /// What is still to do, in order (a reload of several steps that has started).
    pub pending: Vec<String>,
    /// What the next step waits for.
    pub waiting: Vec<String>,
    /// The steps applied and the steps in all (`(1, 1)` for an applied reload of one step).
    pub steps: (usize, usize),
    /// What else the operator should know (a reload in flight that this one replaced, or
    /// that goes on).
    pub notes: Vec<String>,
    /// What needs a restart, and why (refused).
    pub refused: Vec<String>,
    /// Why it is invalid or failed: the located configuration error, the failed host checks.
    pub error: Option<String>,
    /// The keys the file changed, as items ([`Report::json`]'s `changes`).
    pub changes: Vec<KeyChange>,
    /// The loader's error, where it has a place (`errors`).
    pub problem: Option<Box<crate::config::ConfigError>>,
}

/// A key path of the loader's (`carrier.2.program.1.audio[2]`, the program by its number,
/// `service` its id) as the control API's path: segments, the program by its id.
fn api_path(key: &str, service: Option<&str>) -> Vec<String> {
    let mut p = keys::segments(key);
    if let (Some(s), [c, _, prog, n, ..]) = (service, p.as_mut_slice())
        && c == "carrier"
        && prog == "program"
    {
        *n = s.to_owned();
    }
    p
}

/// A path's URL form under `/api/lineup/` (an id's slash encoded).
fn url(path: &[String]) -> String {
    path.iter()
        .map(|s| s.replace('%', "%25").replace('/', "%2F"))
        .collect::<Vec<_>>()
        .join("/")
}

/// The slots whose RF carrier the plan `rf` turns on, as a person reads them (`slots 1, 2,
/// 5`; `none`).
pub(crate) fn carriers_on(rf: &tb_eqam::plan::RfPlan) -> String {
    let on: Vec<String> = rf
        .modules()
        .iter()
        .enumerate()
        .flat_map(|(m, p)| {
            p.carriers_on
                .iter()
                .enumerate()
                .filter(|(_, on)| **on)
                .map(move |(c, _)| (m * 4 + c + 1).to_string())
        })
        .collect();
    if on.is_empty() {
        "none".to_owned()
    } else {
        format!("slots {}", on.join(", "))
    }
}

/// Each carrier a reload takes off and makes again (in one step, or in a later one: SPEC
/// §13.4) as a change of that carrier, so the report's `changes` say that its channels are off
/// the air for a moment. Such a carrier may follow from a key of another element (a module's
/// modulation changes the carrier's rate), whose own change says nothing of it: until
/// 2026-12-08 a report of a modulation change read "nothing on air" while it took carrier 9 off
/// and made it again. A carrier whose own key already says so is not said twice.
fn made_anew_on_air(changes: &mut Vec<keys::KeyChange>, plans: &[(plan::Plan, Plant)]) {
    let off: Vec<u8> = plans
        .iter()
        .flat_map(|(p, _)| p.carriers_removed.iter().map(|c| c.id.get()))
        .collect();
    let mut again: Vec<u8> = plans
        .iter()
        .flat_map(|(p, _)| p.carriers_added.iter().map(|c| c.id.get()))
        .filter(|id| off.contains(id))
        .collect();
    again.sort_unstable();
    again.dedup();
    for id in again {
        let said = changes.iter().any(|c| {
            c.effect == keys::Effect::Carrier
                && c.path().get(..2) == Some(&["carrier".to_owned(), id.to_string()][..])
        });
        if !said {
            changes.push(keys::KeyChange {
                at: format!("carrier[{id}]"),
                key: "carrier[]".to_owned(),
                effect: keys::Effect::Carrier,
                change: keys::Change::Changed,
                untaken: false,
            });
        }
    }
}

/// The modulator writes a reload implies (SPEC §10.2, §13.4), one line each, for every report
/// of a plant with a supervisor, so an operator sees them before applying (`--reload
/// --dry-run`). `device` is the running plan's supervisor; `new` the desired state the
/// reload gives it (`None`: unchanged).
///
/// What Stream Info should list is compared, never written. In `report` mode nothing is
/// written. In `apply` mode the supervisor writes the box back to the plan, all of it (SPEC
/// §10.2): a slot whose carrier is added gets its stream, a slot whose carrier is taken off
/// is cleared, and the RF plan's `carriers_on` that follow them are written, each after the
/// drift has been seen on `confirm_polls` polls and within its write limits.
pub fn modulator_lines(
    device: Option<&crate::config::DevicePlan>,
    new: Option<&tb_eqam::plan::DesiredState>,
) -> Vec<String> {
    use tb_eqam::plan::SlotConfig;
    use tb_eqam::supervisor::ReconcileMode;
    let Some(d) = device else {
        return Vec::new();
    };
    // (a reload that gives the box nothing new says nothing of it: until 2026-12-08 its report
    // read "modulator: no write", a line that said nothing happens)
    let Some(n) = new else {
        return Vec::new();
    };
    let old = &d.desired;
    let mut slots = Vec::new();
    for s in tb_eqam::types::Slot::all() {
        let (a, b) = (old.streams.get(s), n.streams.get(s));
        if a == b {
            continue;
        }
        slots.push(match b {
            SlotConfig::Assigned { url } => format!(
                "slot {}: stream {url}, name {}",
                s.get(),
                n.streams.name_text(s)
            ),
            SlotConfig::Empty => format!("slot {}: cleared", s.get()),
        });
    }
    let rf = old.rf != n.rf;
    let mut v = Vec::new();
    if old.programs != n.programs {
        v.push("modulator: Stream Info checked against the new programs".into());
    }
    match d.supervisor.mode {
        ReconcileMode::Report => {
            for s in &slots {
                v.push(format!("modulator (report mode): no write; {s}: drift"));
            }
            if rf {
                v.push("modulator (report mode): no write; RF carriers on or off: drift".into());
            }
        }
        ReconcileMode::Apply => {
            if rf {
                v.push(format!(
                    "modulator (apply mode): RF plan write: carriers on {}",
                    carriers_on(&n.rf)
                ));
            }
            for s in slots {
                v.push(format!("modulator (apply mode): stream table write: {s}"));
            }
        }
    }
    v
}

impl Report {
    /// The report of a reload asked of a server that was not started from a file.
    pub fn no_file(now: i64) -> Self {
        Report {
            id: None,
            result: Outcome::Failed,
            generation: 1,
            at_unix: now,
            keys: Vec::new(),
            actions: Vec::new(),
            pending: Vec::new(),
            waiting: Vec::new(),
            steps: (0, 1),
            notes: Vec::new(),
            refused: Vec::new(),
            error: Some("the server was not started from a configuration file".into()),
            changes: Vec::new(),
            problem: None,
        }
    }

    /// The changes as items: the path (segments and the URL's form), the schema's key, the
    /// class, added, changed or removed, the program, what viewers see.
    fn change_items(&self) -> Vec<serde_json::Value> {
        self.changes
            .iter()
            .map(|c| {
                let path = c.path();
                let program = match path.as_slice() {
                    [a, _, b, p, ..] if a == "carrier" && b == "program" => Some(p.clone()),
                    _ => None,
                };
                serde_json::json!({
                    "path": path,
                    "url": url(&path),
                    "key": c.key,
                    "class": c.effect.name(),
                    "change": c.change.name(),
                    "program": program,
                    "impact": c.impact(),
                })
            })
            .collect()
    }

    /// The error as items: where (the path, the file, its line and column) and why.
    fn error_items(&self) -> Vec<serde_json::Value> {
        let Some(e) = &self.error else {
            return Vec::new();
        };
        let Some(p) = &self.problem else {
            return vec![serde_json::json!({
                "path": [], "url": "", "message": e, "file": null, "line": null, "column": null,
            })];
        };
        let path = api_path(&p.key, p.service.as_deref());
        vec![serde_json::json!({
            "path": path,
            "url": url(&path),
            "message": p.message,
            "file": p.file.as_deref(),
            "line": p.at.map(|a| a.0),
            "column": p.at.map(|a| a.1),
        })]
    }

    /// The refusals as items: the step (of a reload in several), the path when the refusal
    /// names a key, the message.
    fn refusal_items(&self) -> Vec<serde_json::Value> {
        self.refused
            .iter()
            .map(|r| {
                let (step, rest) = match r.strip_prefix("step ").and_then(|x| x.split_once(' ')) {
                    Some((k, after)) if k.parse::<usize>().is_ok() => (
                        k.parse::<usize>().ok(),
                        after.split_once(": ").map_or(r.as_str(), |x| x.1),
                    ),
                    _ => (None, r.as_str()),
                };
                let (subject, message) = rest.split_once(": ").unwrap_or(("", rest));
                // (a key's refusal names it: `carrier[1].tsid`)
                let path = if subject.contains(['[', '.']) && !subject.contains(' ') {
                    keys::segments(subject)
                } else {
                    Vec::new()
                };
                serde_json::json!({
                    "step": step,
                    "path": path,
                    "url": url(&path),
                    "subject": subject,
                    "message": message,
                })
            })
            .collect()
    }

    /// The report as JSON (`/api/config`'s `reload.last`, `POST /api/reload`'s answer).
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "changes": self.change_items(),
            "errors": self.error_items(),
            "refusals": self.refusal_items(),
            "id": self.id,
            "result": self.result.name(),
            "generation": self.generation,
            "at_unix": self.at_unix,
            "keys": self.keys,
            "actions": self.actions,
            "pending": self.pending,
            "waiting": self.waiting,
            "steps": { "done": self.steps.0, "of": self.steps.1 },
            "notes": self.notes,
            "refused": self.refused,
            "error": self.error,
        })
    }

    /// One line for a person (`totalblonder --reload`, the log).
    pub fn text(&self) -> String {
        let mut s = format!(
            "reload {} (generation {})",
            self.result.name(),
            self.generation
        );
        let done = if self.result == Outcome::Planned {
            "would apply"
        } else {
            "applied"
        };
        for a in &self.actions {
            s.push_str(&format!("\n  {done}: {a}"));
        }
        for a in &self.pending {
            s.push_str(&format!("\n  to do: {a}"));
        }
        for a in &self.waiting {
            s.push_str(&format!("\n  waits: {a}"));
        }
        for a in &self.notes {
            s.push_str(&format!("\n  note: {a}"));
        }
        for r in &self.refused {
            s.push_str(&format!("\n  needs a restart: {r}"));
        }
        if let Some(e) = &self.error {
            s.push_str(&format!("\n  {e}"));
        }
        s
    }
}

/// What the control API and the health check read: the generation running and the last
/// reload's report.
#[derive(Debug, Clone, Default)]
pub struct Status {
    /// The generation running (1: the file read at start).
    pub generation: u64,
    /// When it was loaded, Unix seconds.
    pub loaded_unix: i64,
    /// The last reload, if there was one: while one is in flight, its report as it stands;
    /// once it has ended, how it ended.
    pub last: Option<Report>,
    /// Whether a reload is in flight (its steps not all applied yet).
    pub in_flight: bool,
    /// The last reload of the files (`SIGHUP`, `POST /api/reload`, the end of a reload in
    /// flight): not a write of the control API, which changes nothing it does not apply.
    pub last_file: Option<Report>,
    /// The last [`KEPT`] reloads, the newest first, each as it stands (`GET /api/reloads`).
    pub kept: std::collections::VecDeque<Report>,
    /// By program (service): what of its input's audio a program that follows it does not
    /// carry, and why (the watcher's alarm, [`Reloader::follow_audio`]).
    pub audio_left_out: BTreeMap<String, String>,
}

/// How many reloads `GET /api/reloads` keeps.
pub const KEPT: usize = 32;

impl Status {
    /// `/api/config`'s `reload` member.
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "generation": self.generation,
            "loaded_at_unix": self.loaded_unix,
            "in_flight": self.in_flight,
            "last": self.last.as_ref().map(Report::json),
        })
    }

    /// Keeps `r` (its id's report replaced by it, as a reload in flight goes on).
    pub fn keep(&mut self, r: &Report) {
        let Some(id) = r.id else {
            return;
        };
        match self.kept.iter_mut().find(|k| k.id == Some(id)) {
            Some(k) => *k = r.clone(),
            None => {
                self.kept.push_front(r.clone());
                self.kept.truncate(KEPT);
            }
        }
    }

    /// `GET /api/reloads/{id}`: the reload `id` as it stands, and whether it is in flight.
    pub fn reload_json(&self, id: u64) -> Option<serde_json::Value> {
        let r = self.kept.iter().find(|k| k.id == Some(id))?;
        let in_flight = self.in_flight
            && self.last.as_ref().and_then(|l| l.id) == Some(id)
            && r.result == Outcome::Started;
        Some(serde_json::json!({ "id": id, "in_flight": in_flight, "report": r.json() }))
    }

    /// `GET /api/reloads`: the reloads kept, the newest first.
    pub fn reloads_json(&self) -> serde_json::Value {
        let all: Vec<serde_json::Value> = self
            .kept
            .iter()
            .filter_map(|r| r.id.and_then(|id| self.reload_json(id)))
            .collect();
        serde_json::json!({ "kept": KEPT, "reloads": all })
    }

    /// Why the files' last reload was not applied, if it was not: `/healthz` says it while
    /// the files on disk are not what runs (`crate::lineup::health`). A write of the control
    /// API that is refused or invalid changes nothing, and is not counted.
    pub fn degraded(&self) -> Option<String> {
        let last = self.last_file.as_ref()?;
        match last.result {
            Outcome::Applied | Outcome::Unchanged | Outcome::Planned | Outcome::Started => None,
            r => Some(format!(
                "the files' last reload was {}{}",
                r.name(),
                match (last.refused.first(), &last.error) {
                    (Some(x), _) => format!(": needs a restart: {x}"),
                    (None, Some(e)) => format!(": {}", e.lines().next().unwrap_or("")),
                    _ => String::new(),
                }
            )),
        }
    }
}

/// The status, shared with the control API.
pub type SharedStatus = Arc<Mutex<Status>>;

/// How a reload was asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Door {
    /// The files (`SIGHUP`, `POST /api/reload`, the reload socket, a reload in flight).
    Files,
    /// A write of the lineup by the control API.
    Api,
}

/// The metrics of reloads.
#[derive(Debug, Clone, Default)]
pub struct ReloadStats {
    /// Per result ([`Outcome::ALL`]): reloads that ended so (`config_reload_total{result}`).
    pub results: [Counter; 5],
    /// The generation running (`config_generation`).
    pub generation: Gauge,
    /// 1 while the seed's lineup is not the lineup file's (`lineup_seed_differs`), as the
    /// last reload of the files read them.
    pub seed_differs: Gauge,
}

impl ReloadStats {
    /// Registers the series.
    pub fn register(&self, reg: &mut crate::control::Registry) {
        for (r, c) in Outcome::ALL.iter().zip(&self.results) {
            reg.add(
                "config_reload_total",
                vec![("result", r.name().to_owned())],
                crate::control::Value::Counter(c.clone()),
            );
        }
        reg.add(
            "config_generation",
            vec![],
            crate::control::Value::Gauge(self.generation.clone()),
        );
        reg.add(
            "lineup_seed_differs",
            vec![],
            crate::control::Value::Gauge(self.seed_differs.clone()),
        );
    }
}

/// A carrier as the threads that feed it reach it: its queue, its STC offset, its tables and
/// its flexible audio budget.
#[derive(Clone)]
pub struct CarrierLink {
    /// The carrier.
    pub id: crate::ids::CarrierId,
    /// Its STC offset from process time.
    pub stc0: u64,
    /// Its mux's queue.
    pub tx: std::sync::mpsc::SyncSender<crate::carrier::CarrierMsg>,
    /// Its table versions and streams on air.
    pub tables: Arc<crate::on_air::CarrierTables>,
    /// Its flexible audio budget (with the statmux).
    pub flex: Option<Arc<crate::audio::CarrierFlex>>,
    /// From when its video may go, process time: its start preamble and the audio's lead (SPEC
    /// §5.6); a program added sooner starts so that its first access unit may go then.
    pub streams_from: u64,
}

/// A carrier a reload adds, made before anything of the reload is applied (SPEC §13.4): its
/// mux with no program (its programs join it as programs a reload adds), its output, its
/// tables.
pub struct MadeCarrier {
    /// How it is reached.
    pub link: CarrierLink,
    /// Its tables, for the table thread: handed over once its programs are held out of them.
    pub table: crate::tables::TableTarget,
    /// The transport rate left for video (the statmux's pool).
    pub pool_ts: u64,
    /// Set once its stream has ended (a reload took it off).
    pub done: Arc<std::sync::atomic::AtomicBool>,
    /// Starts it: its mux thread runs and its output joins its pacer (real time), or the
    /// offline loop takes it. Cannot fail: whatever can was done when it was made. Dropped
    /// unstarted, nothing of it remains.
    pub start: Box<dyn FnOnce() + Send>,
}

/// Makes what a carrier a reload adds needs ([`MadeCarrier`]); the runtime has the threads
/// and the output.
pub trait CarrierFactory: Send {
    /// Carrier `plan` of `plant`, or why it cannot be made.
    fn make(
        &mut self,
        plan: &crate::config::CarrierPlan,
        plant: &Plant,
    ) -> Result<MadeCarrier, String>;
}

/// Where a reload's changes go: the threads that apply them.
pub struct Targets {
    /// The video hub's queue (`None`: there is none, or it is gone).
    pub hub: Option<std::sync::mpsc::SyncSender<crate::video::HubReload>>,
    /// The table thread's mailbox.
    pub tables: crate::tables::TablesMailbox,
    /// Each program's importance as its inputs' decoder threads read it, by service id.
    pub priorities: HashMap<String, crate::decode::Priority>,
    /// The plan `GET /api/config` explains.
    pub running: Arc<Mutex<Plant>>,
    /// Each carrier's table versions and streams on air (`crate::on_air`): a program whose
    /// PMT video entry changes keeps it on air in every table until its switch.
    pub carriers: Vec<(crate::ids::CarrierId, Arc<crate::on_air::CarrierTables>)>,
    /// Where a change of a program's audio tracks goes (`None`: the audio thread takes none).
    pub audio: Option<AudioTargets>,
    /// The live inputs (`None`: inputs are not run, offline).
    pub inputs: Option<Arc<Mutex<crate::inputs::InputSet>>>,
    /// What makes a program a reload adds (`None`: programs are added only at start).
    pub factory: Option<Box<dyn ProgramFactory>>,
    /// The services the summaries know (`telemetry::Summaries`).
    pub services: Option<Arc<Mutex<Vec<crate::telemetry::ServiceInfo>>>>,
    /// The modulator's supervisor, to give the running one its desired state (`None`: this
    /// run has no supervisor's thread, offline).
    pub device: Option<crate::device::Supervision>,
    /// What makes a carrier a reload adds (`None`: carriers are made only at start).
    pub carrier_factory: Option<Box<dyn CarrierFactory>>,
    /// Where the table thread takes the carriers a reload adds.
    pub table_joins: Option<crate::tables::TableJoins>,
    /// Each running carrier's flag, set once its stream has ended.
    pub ended: Vec<(crate::ids::CarrierId, Arc<std::sync::atomic::AtomicBool>)>,
    /// The running carriers' multicast sockets, for a new TTL (`None`: offline).
    pub ttl: Option<TtlTargets>,
}

/// The multicast sockets of the running carriers, each with its interface's index (`None`:
/// no interface), whose TTL a reload sets (`[[output.interface]] multicast_ttl`). A carrier's
/// entry outlives it harmlessly: its handle then changes nothing, and is dropped.
pub type TtlTargets = Arc<Mutex<Vec<(Option<usize>, tb_output::sink::TtlHandle)>>>;

/// What a program a reload adds is made of, made before anything of the reload is applied
/// (SPEC §13.4): its session for the video hub (its frames from its input's ends, or its
/// slate), its ends for the input set, its audio tracks' feeds and plans for the audio thread,
/// its wiring, and its metric series, registered only when the reload is applied.
pub struct Made {
    /// For the video hub.
    pub join: crate::video::Join,
    /// For the input set.
    pub ends: crate::inputs::ProgramEnds,
    /// Its tracks, for the audio thread.
    pub tracks: Vec<crate::audio::JoinTrack>,
    /// Its audio wiring from its inputs.
    pub wiring: crate::runtime::ProgramAudioWiring,
    /// Its importance, as its decoder placement reads it.
    pub priority: crate::decode::Priority,
    /// Registers its metric series (the reload is applied).
    pub register: Box<dyn FnOnce() + Send>,
}

/// A program's passthrough made anew, on new queues (SPEC §13.4): the hub's end of its
/// video's, each track's end, and its gates' setup for its live input.
pub struct PassEnds {
    /// The hub's end (video not opted in: `None`).
    pub hub: Option<crate::video::HubPass>,
    /// Each track's end (`None`: not opted in).
    pub audio: Vec<Option<crate::audio::PassFrames>>,
    /// The gates' setup.
    pub setup: crate::pass::PassSetup,
}

/// What a reload makes for a program whose passthrough it makes anew
/// ([`ProgramFactory::pass`]), before anything is applied.
pub struct PassMade {
    /// Its ends (`None`: nothing of it opts in now).
    pub parts: Option<PassEnds>,
    /// Puts its link on the state board and its series in place of the old ones (the reload
    /// is applied).
    pub register: Box<dyn FnOnce() + Send>,
}

/// What [`Reloader::make`] makes: the carriers, the programs added, the passthrough made anew.
type MadeAll = (Vec<MadeCarrier>, Vec<Made>, Vec<PassApplied>);

/// A program's passthrough made anew, the input set having taken its gates: what the hub,
/// the audio thread and the book take when the reload is applied.
struct PassApplied {
    program: crate::ids::ProgramId,
    hub: Option<crate::video::HubPass>,
    tracks: Vec<(crate::ids::TrackId, Option<crate::audio::PassFrames>)>,
    register: Box<dyn FnOnce() + Send>,
}

/// Makes what a program a reload adds needs ([`Made`]); the runtime has the threads' ends.
pub trait ProgramFactory: Send {
    /// The passthrough of program `plan` on carrier `carrier` of `plant`, made anew: what it
    /// opts in now, on new queues (SPEC §13.4). `source` is its source state.
    fn pass(
        &mut self,
        carrier: crate::ids::CarrierId,
        plan: &crate::config::ProgramPlan,
        plant: &Plant,
        source: &crate::source::SourceStats,
    ) -> PassMade;

    /// Program `plan` on carrier `carrier` of `plant`, or why it cannot be made.
    fn make(
        &mut self,
        carrier: crate::ids::CarrierId,
        plan: &crate::config::ProgramPlan,
        plant: &Plant,
    ) -> Result<Made, String>;

    /// A carrier a reload adds: its programs are made on it from now on.
    fn add_carrier(&mut self, link: CarrierLink);

    /// The PCR interval changes (no carrier runs, [`Plan::output`]): programs are made with
    /// `ms` from now on.
    fn set_pcr_interval(&mut self, ms: u64);

    /// A carrier taken off (or one whose reload was not applied): no program is made on it.
    fn forget_carrier(&mut self, id: crate::ids::CarrierId);
}

/// A removed audio track's PID is not given to a new track of its program for this long
/// after the reload that took it off, once that change is done: by then its PMT without
/// the PID has been repeated more than a dozen times (at most 400 ms apart, SPEC §7.2), so a
/// receiver that lost an instance has seen it, and the old stream's last frame has been
/// presented, so no decoder joins the old stream's last frames to the new one's first.
pub const PID_GUARD_S: i64 = 5;

/// Gives each program of `new` that `running` has (by its id: the same program, kept,
/// [`crate::ids::carry`]) the rung cell it has there. The video hub keeps the cell of the plan
/// a program's session was opened with and steps the program on it; the live document, the
/// alarms and the program's decoder threads read the plan that runs. A plan loaded from the
/// files has a new cell at the top rung, and until 2026-12-08 the plan that ran after a reload
/// had it: a program stepped down showed its configured format while the wire stayed down,
/// and a step after the reload was seen by none of them.
fn carry_rungs(running: &Plant, new: &mut Plant) {
    for p in new.carriers.iter_mut().flat_map(|c| &mut c.programs) {
        if let Some(r) = running
            .carriers
            .iter()
            .flat_map(|c| &c.programs)
            .find(|r| r.id == p.id)
        {
            p.rung = r.rung.clone();
        }
    }
}

/// Seconds an input's audio streams are the same before a program whose audio follows it
/// takes them ([`Reloader::follow_audio`]): a session's first announcements settle first.
pub const FOLLOW_SETTLE_S: i64 = 2;

/// An input's audio streams as a following program last saw them (their languages), and
/// since when (Unix seconds).
type FollowSeen = (Vec<Option<[u8; 3]>>, i64);

/// Gives each program of `new` whose audio follows its live input the tracks it has in
/// `running` (its input gave them, `Reloader::follow_audio`), when it is the same program on
/// the same live input with the same service type: a reload of the files does not take them
/// back to the file's one track. Its carrier's lineup is made again with them.
fn carry_follow(running: &Plant, new: &mut Plant) {
    let mut followed = Vec::new();
    for c in &mut new.carriers {
        let mut changed = false;
        for p in &mut c.programs {
            if !p.audio_follows {
                continue;
            }
            let Some(r) = running
                .carriers
                .iter()
                .flat_map(|k| &k.programs)
                .find(|r| r.id == p.id && r.audio_follows && r.live == p.live)
            else {
                continue;
            };
            if r.audio.first().map(|a| a.service) != p.audio.first().map(|a| a.service)
                || r.psip.number != p.psip.number
            {
                continue;
            }
            if r.audio != p.audio || r.psip.audio != p.psip.audio {
                p.audio = r.audio.clone();
                p.psip.audio = r.psip.audio.clone();
                changed = true;
            }
        }
        if changed
            && let Ok(l) = tb_psip::lineup::Carrier::new(
                c.lineup.tsid(),
                c.programs.iter().map(|p| p.psip.clone()).collect(),
            )
        {
            c.lineup = l;
            followed.push(c.id);
        }
    }
    for cid in followed {
        crate::config::follow_device_programs(new, cid);
    }
}

/// Where a reload's change of a program's audio tracks goes (SPEC §13.4).
pub struct AudioTargets {
    /// The audio thread's mailbox.
    pub tx: std::sync::mpsc::Sender<crate::audio::AudioMsg>,
    /// Each carrier's queue, STC offset and flexible audio budget (with the statmux).
    pub carriers: Vec<AudioCarrier>,
    /// Each program's audio wiring from its inputs (programs with an input).
    pub wiring: HashMap<crate::ids::ProgramId, crate::runtime::ProgramAudioWiring>,
    /// Per program, whether a change of its tracks is still on its way.
    pub busy: HashMap<crate::ids::ProgramId, Arc<std::sync::atomic::AtomicBool>>,
    /// Per program, whether its passthrough made anew is still to be taken by a track
    /// (`audio::AudioPass::busy`): a change of its tracks waits for it.
    pub pass_busy: HashMap<crate::ids::ProgramId, Arc<std::sync::atomic::AtomicBool>>,
    /// The PIDs taken off, with the Unix time of the reload ([`PID_GUARD_S`]).
    pub removed: Vec<(crate::ids::ProgramId, u16, i64)>,
}

/// A carrier, for a change of its programs' audio tracks.
pub struct AudioCarrier {
    /// The carrier.
    pub id: crate::ids::CarrierId,
    /// Its queue.
    pub tx: std::sync::mpsc::SyncSender<crate::carrier::CarrierMsg>,
    /// Its STC offset.
    pub stc0: u64,
    /// Its flexible audio budget, with the statmux.
    pub flex: Option<Arc<crate::audio::CarrierFlex>>,
}

/// What the video hub says of the reloads it was sent: a later step of a reload waits until
/// the hub has taken the step before and carried it out.
#[derive(Debug, Default)]
pub struct HubProgress {
    /// The last message taken ([`crate::video::HubReload::seq`]).
    pub taken: std::sync::atomic::AtomicU64,
    /// What it has still to carry out of the reloads it took: encoder switches, programs
    /// joining and leaving, passthrough ends not yet swapped.
    pub pending: std::sync::atomic::AtomicUsize,
}

/// A step of a reload waits at most this long for what holds it (a guard time, a change
/// going on air, a carrier ending); then the reload fails where it stands, and says so.
pub const WAIT_LIMIT_S: i64 = 60;

/// One step of a reload: a whole configuration, the server's own for one in between
/// ([`stage`]), the operator's file for the last.
#[derive(Debug, Clone)]
struct Step {
    /// The configuration after the step.
    text: String,
    /// What the step is for (empty for the last).
    why: String,
    /// Its actions as planned when the reload was asked for, for the reports.
    planned: Vec<String>,
}

/// A reload on its way (SPEC §13.4): the steps still to make, in order. The server owns it:
/// [`Reloader::poll`] makes the next step when nothing holds it. Every step is a whole
/// transaction on a whole configuration, so the plan that runs between two steps is one a
/// file could have given, and a second reload plans from it.
#[derive(Debug)]
struct Flight {
    /// The reload's id.
    id: Option<u64>,
    /// The steps to make; the first is the next.
    steps: std::collections::VecDeque<Step>,
    /// The steps in all.
    total: usize,
    /// When the reload was asked for, Unix seconds.
    asked: i64,
    /// Since when the next step waits, Unix seconds.
    since: i64,
    /// What it waits for.
    waiting: Vec<String>,
    /// The keys the file changed.
    keys: Vec<String>,
    /// The same, as items.
    changes: Vec<KeyChange>,
    /// What was applied so far.
    applied: Vec<String>,
    /// The modulator writes the whole reload implies.
    modulator: Vec<String>,
    /// What the report notes.
    notes: Vec<String>,
    /// The supervisor the reload ends with, when the running one must be replaced whole
    /// for it (`Some(None)`: the modulator is turned off). It is made before the first step
    /// is applied and started when the last one is ([`Reloader::advance`]).
    supervisor: Option<Option<crate::config::DevicePlan>>,
    /// That supervisor, made and not yet started. A flight that ends before its last step
    /// (failed, or replaced by another reload) drops it unstarted.
    supervisor_made: Option<Made_>,
    /// The plan that ran when the reload was asked for: the ports it holds are the server's
    /// own at every step, though a step in between lets them go (their sockets close as
    /// the inputs end, which may be after the next step is studied).
    began: Plant,
}

/// A part beside the signal path that is made and not yet in use.
struct Made_(beside::Commit);

impl std::fmt::Debug for Made_ {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("made")
    }
}

impl Flight {
    fn done(&self) -> usize {
        self.total - self.steps.len()
    }

    /// `line` with its step, when the reload has several.
    fn at(&self, k: usize, line: &str) -> String {
        if self.total == 1 {
            line.to_owned()
        } else {
            format!("step {k} of {}: {line}", self.total)
        }
    }

    /// The steps still to make, one line per action.
    fn pending(&self) -> Vec<String> {
        let mut v = Vec::new();
        for (i, s) in self.steps.iter().enumerate() {
            let k = self.done() + 1 + i;
            if !s.why.is_empty() {
                v.push(self.at(k, &format!("({})", s.why)));
            }
            v.extend(s.planned.iter().map(|l| self.at(k, l)));
        }
        v
    }

    /// The report of the reload as it stands.
    fn report(&self, result: Outcome) -> Report {
        Report {
            id: self.id,
            result,
            generation: 0,
            at_unix: self.asked,
            keys: self.keys.clone(),
            actions: self.applied.clone(),
            pending: self.pending(),
            waiting: self.waiting.clone(),
            steps: (self.done(), self.total),
            notes: self.notes.clone(),
            refused: Vec::new(),
            error: None,
            changes: self.changes.clone(),
            problem: None,
        }
    }
}

/// Why a file cannot be studied: in words, and the loader's located error when it is one.
struct Fail {
    text: String,
    config: Option<Box<crate::config::ConfigError>>,
}

impl From<String> for Fail {
    fn from(text: String) -> Self {
        Fail { text, config: None }
    }
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

/// What a file would do to a running plan ([`Reloader::study`]).
struct Studied {
    /// The file's plan, its ids carried.
    new: Plant,
    /// The keys it changes, each `where (class)`.
    keys: Vec<String>,
    /// The same, as items.
    changes: Vec<KeyChange>,
    /// What applying it takes (`None`: refused).
    plan: Option<Plan>,
    /// Why it is refused.
    refused: Vec<String>,
}

/// The lineup the server runs, shared with the control API (SPEC §13.5).
pub type SharedLineup = Arc<Mutex<LineupNow>>;

/// The lineup the server runs: the lineup file's text, or the lineup tables of the one file
/// of the single-file mode.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineupNow {
    /// The lineup file (`None`: the single-file mode, the lineup is not the API's to write).
    pub file: Option<std::path::PathBuf>,
    /// Its text.
    pub text: String,
    /// The host file's text it runs with (the whole file in the single-file mode).
    pub host: String,
    /// Set when the control API applied a lineup and could not write it to the file: why
    /// (`/healthz` is degraded until a reload or a write succeeds).
    pub unsaved: Option<String>,
}

impl LineupNow {
    /// The lineup of a configuration's joined text (`config::source::join`).
    pub fn of(joined: &str) -> Self {
        let (file, text) = crate::config::source::split(joined);
        let host = match joined.find(crate::config::source::MARK) {
            Some(i) if file.is_some() => joined[..i].to_owned(),
            _ => joined.to_owned(),
        };
        LineupNow {
            file,
            text,
            host,
            unsaved: None,
        }
    }
}

/// The reload transaction's state: the file and plan that run, the hub's limits, where
/// changes go and where outcomes are reported.
pub struct Reloader {
    text: String,
    plant: Plant,
    limits: Limits,
    targets: Targets,
    status: SharedStatus,
    stats: ReloadStats,
    /// The ids new programs take (`crate::ids`): never one given before.
    ids: crate::ids::IdAlloc,
    /// Programs taken off: carrier, program number, Unix time of the reload. Their PIDs are
    /// not given to another program for [`PID_GUARD_S`].
    gone: Vec<(crate::ids::CarrierId, u16, i64)>,
    /// The programs added by the reload being applied, for the video hub.
    joins: Vec<crate::video::Join>,
    /// The programs taken off by it, for the video hub, each with the time its audio ends.
    leaves: Vec<(crate::ids::ProgramId, Arc<std::sync::atomic::AtomicU64>)>,
    /// Carriers taken off whose stream has not ended yet, each with its end flag: no carrier
    /// with its id, its transport stream id or its destination is added until it has.
    ending: Vec<(
        crate::config::CarrierPlan,
        Arc<std::sync::atomic::AtomicBool>,
    )>,
    /// The reload on its way, if one is.
    flight: Option<Flight>,
    /// The lineup that runs (SPEC §13.5), for the control API.
    lineup: SharedLineup,
    /// The last reload's id ([`Report::id`]).
    next_id: u64,
    /// The id of the transaction being made (`None`: a dry run).
    current_id: Option<u64>,
    /// The ETag of the seed the last reload of the files read (`None`: none yet; the start's
    /// is said by the start's warnings).
    seed_seen: Option<String>,
    /// The text of the transaction being made: the lineup that runs once it is accepted.
    target_text: String,
    /// The messages sent to the video hub, and what it says of them.
    hub_sent: u64,
    hub_progress: Arc<HubProgress>,
    /// The desired state the modulator's supervisor was last given (`None`: no supervisor):
    /// a reload of several steps gives it the last step's only.
    device_given: Option<tb_eqam::plan::DesiredState>,
    /// The plan the modulator's supervisor that runs was made from (`None`: none runs). The
    /// running plan may be ahead of it while a reload of several steps is in flight, or
    /// after one failed on its way: the supervisor is replaced at a reload's last step only.
    /// What it takes in place (its desired state, the program table's settings) is not
    /// followed here ([`plan::supervisor_differs`] does not look at it).
    device_running: Option<crate::config::DevicePlan>,
    /// The reload being applied replaces the supervisor at its last step: the running one
    /// is given nothing of the steps' plans, which are for the new one's settings.
    replacing: bool,
    /// The host plans are loaded for (`None`: this one, read at each reload, but for its
    /// cores: [`Reloader::start_cpus`]).
    pub host: Option<Host>,
    /// The host's cores as counted when the server started (`Host::from_env`): what a reload
    /// with no host given counts. The count a process sees changes under it (a control
    /// group's `AllowedCPUs` set and cleared by systemd, an affinity), and what is derived
    /// from it (`[tuning.decode] spare_cpu_cores` by default) would move with every passing
    /// change of the count: read again at each reload, it refused every reload until
    /// 2026-12-06 (and is a change in place since 2026-12-08).
    start_cpus: usize,
    /// The experiment's file (`--experiment FILE`, GUIDE §13), read again at each reload.
    pub experiment: Option<std::path::PathBuf>,
    /// The parts beside the signal path, as a reload replaces them ([`beside`]; `None`: this
    /// run has none, offline, and a change of one is refused).
    pub beside: Option<Box<dyn beside::Beside>>,
    /// Per program whose audio follows its input: the input's audio streams as last seen,
    /// and since when (Unix seconds) they are so ([`Reloader::follow_audio`]).
    follow_seen: HashMap<crate::ids::ProgramId, FollowSeen>,
}

impl Reloader {
    /// The transaction for a server that runs `plant`, loaded from `text` at Unix time
    /// `now` (generation 1), reporting into `status` and `stats`. The hub's limits are those
    /// of `plant` ([`Limits::of`]): the hub was built for it.
    pub fn new(
        text: String,
        plant: Plant,
        targets: Targets,
        stats: ReloadStats,
        status: SharedStatus,
        now: i64,
    ) -> Self {
        {
            let mut st = status.lock().unwrap_or_else(|e| e.into_inner());
            st.generation = 1;
            st.loaded_unix = now;
        }
        stats.generation.set(1);
        let limits = Limits::of(&plant);
        Reloader {
            ids: crate::ids::IdAlloc::after(&plant),
            gone: Vec::new(),
            joins: Vec::new(),
            leaves: Vec::new(),
            ending: Vec::new(),
            flight: None,
            hub_sent: 0,
            hub_progress: Arc::default(),
            device_given: plant.device.as_ref().map(|d| d.desired.clone()),
            device_running: plant.device.clone(),
            replacing: false,
            lineup: Arc::new(Mutex::new(LineupNow::of(&text))),
            next_id: 0,
            current_id: None,
            seed_seen: None,
            target_text: String::new(),
            text,
            plant,
            limits,
            targets,
            status,
            stats,
            host: None,
            start_cpus: Host::from_env().cpus,
            experiment: None,
            beside: None,
            follow_seen: HashMap::new(),
        }
    }

    /// The host a plan is loaded for: the one given, or this one as it is now with its cores
    /// as counted at the start ([`Reloader::start_cpus`]).
    fn host_now(&self) -> Host {
        self.host.clone().unwrap_or_else(|| Host {
            cpus: self.start_cpus,
            ..Host::from_env()
        })
    }

    /// The host a plan of `text` is loaded for: with the keys the server keeps for its RTMP
    /// and SRT inputs (`crate::secrets`), made for those that have none. A dry run (the
    /// review before Apply) makes them pending, so the review can say a new input's key and
    /// the reload that applies it takes the same one; until 2026-12-08 a dry run had a
    /// stand-in, and the key existed only once the input was applied.
    fn host_for(&self, text: &str) -> Result<Host, Fail> {
        let mut host = self.host_now();
        let make = if self.current_id.is_some() {
            crate::secrets::Make::Keep
        } else {
            crate::secrets::Make::Review
        };
        host.made_secrets = crate::secrets::fill(text, make)
            .map_err(|e| Fail::from(format!("the inputs' keys: {e}")))?;
        Ok(host)
    }

    /// The plan that runs.
    pub fn plant(&self) -> &Plant {
        &self.plant
    }

    /// Whether a reload is on its way ([`Reloader::poll`] makes its next step).
    pub fn in_flight(&self) -> bool {
        self.flight.is_some()
    }

    /// One reload from the file at `path`, at Unix time `now`: the whole transaction, its
    /// outcome reported (log, status, metrics) and returned. A reload of several steps, or
    /// one that must wait, is `started`: [`Reloader::poll`] carries it on.
    pub fn reload(&mut self, path: &Path, now: i64) -> Report {
        // (the host file, and its lineup file or the seed, which a missing lineup file is
        // made from when the reload is accepted: SPEC §13.5.1)
        let read = crate::config::source::read(path).map_err(|e| e.to_string());
        self.reload_read(read, &path.display().to_string(), now)
    }

    /// One reload of a configuration already read (`read`: the host file and its lineup
    /// joined, or why it could not be read), `label` naming it in the report: the control
    /// API's write of the lineup (SPEC §13.5.3) is one, of the host file on disk and the
    /// lineup it makes.
    pub fn reload_read(
        &mut self,
        read: Result<crate::config::source::Read, String>,
        label: &str,
        now: i64,
    ) -> Report {
        let notes = read.as_ref().map(|r| r.notes.clone()).unwrap_or_default();
        let taken = read.as_ref().ok().cloned();
        let mut report = self.transaction_opt(read.map(|r| r.text), label, now, false);
        report.notes.extend(notes);
        self.seed_after(taken.as_ref(), &mut report);
        // (a seed that differs from the lineup file: the gauge always, the note only when the
        // seed itself changed since the last reload, not as a routine line of every report)
        if let Some(st) = taken
            .as_ref()
            .and_then(|r| r.lineup.as_ref())
            .and_then(|l| l.seed_state.as_ref())
        {
            self.stats.seed_differs.set(u64::from(st.differs));
            if st.differs && self.seed_seen.as_deref() != Some(st.etag.as_str()) {
                report.notes.push(st.note.clone());
            }
            self.seed_seen = Some(st.etag.clone());
        }
        self.publish(report, label, Door::Files)
    }

    /// A write of the lineup by the control API (SPEC §13.5.3): [`Reloader::reload_read`] of
    /// the host text that runs and the new lineup, reported as a reload is, but for the
    /// files' health: a write that is refused or invalid changes nothing.
    pub fn write_read(
        &mut self,
        read: Result<crate::config::source::Read, String>,
        label: &str,
        now: i64,
    ) -> Report {
        let notes = read.as_ref().map(|r| r.notes.clone()).unwrap_or_default();
        let mut report = self.transaction_opt(read.map(|r| r.text), label, now, false);
        report.notes.extend(notes);
        self.publish(report, label, Door::Api)
    }

    /// The missing lineup file of `taken` made from its seed when `report` is accepted.
    fn seed_after(&mut self, taken: Option<&crate::config::source::Read>, report: &mut Report) {
        // a missing lineup file is made from the seed when the reload is accepted, and only
        // then: a refused or invalid reload applies nothing (SPEC §13.5.1 `seed`)
        if let Some(r) = taken
            .as_ref()
            .filter(|r| r.lineup.as_ref().is_some_and(|l| l.seeded))
        {
            if matches!(
                report.result,
                Outcome::Applied | Outcome::Unchanged | Outcome::Started
            ) {
                match crate::config::source::make_seeded(r) {
                    Ok(n) => report.notes.extend(n),
                    Err(e) => {
                        let why = format!("the lineup that runs is not the file on disk: {e}");
                        report.notes.push(why.clone());
                        self.lineup
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .unsaved = Some(why);
                    }
                }
            } else if let Some(l) = &r.lineup {
                report
                    .notes
                    .push(format!("the lineup file {} is missing", l.path.display()));
            }
        }
    }

    /// The lineup the server runs (SPEC §13.5): what the control API reads, and what the
    /// lineup file on disk must be for the API to write it.
    pub fn lineup(&self) -> SharedLineup {
        self.lineup.clone()
    }

    /// The programs whose audio follows their live input (SPEC §8.3: no level sets `audio`)
    /// take its audio streams: one track per stream, at most three, each in its stream's
    /// language and layout (`config::follow_audio`). When the input's streams (as its
    /// decoder last saw them announced: `live::AudioSeen`) have been the same for
    /// [`FOLLOW_SETTLE_S`] and differ from the program's tracks, its tracks are changed on
    /// air as a reload changes them (`apply_audio`: each track added, coded anew or taken
    /// off at its frame, the PMT with it), and the plan that runs and the tables take the
    /// new tracks. Not while a reload is in flight or a change of the program's tracks is on
    /// its way; not for a program on its standby input or the slate (its tracks stay as its
    /// live input left them); not on a PID taken off within [`PID_GUARD_S`]; without the
    /// statmux, a track more only where the carrier's budget has room for it (`left`), and
    /// with it, from the carrier's flexible budget, once the statmux has made room.
    pub fn follow_audio(&mut self, now: i64) {
        if self.flight.is_some() {
            return;
        }
        let Some(inputs) = self.targets.inputs.as_ref() else {
            return;
        };
        let seen = {
            let set = inputs.lock().unwrap_or_else(|e| e.into_inner());
            let s = set.audio_seen();
            s.lock().unwrap_or_else(|e| e.into_inner()).clone()
        };
        self.follow_with(&seen, now);
    }

    /// [`Reloader::follow_audio`] with `seen`, by input, the languages of the audio streams
    /// each announces.
    fn follow_with(&mut self, seen: &HashMap<String, Vec<Option<[u8; 3]>>>, now: i64) {
        {
            // (a program gone, or that no longer follows its input, leaves nothing out)
            let follows: Vec<&str> = self
                .plant
                .carriers
                .iter()
                .flat_map(|c| &c.programs)
                .filter(|p| p.audio_follows)
                .map(|p| p.service.as_str())
                .collect();
            let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
            st.audio_left_out
                .retain(|k, _| follows.contains(&k.as_str()));
        }
        let mut todo = Vec::new();
        for c in &self.plant.carriers {
            for p in &c.programs {
                if !p.audio_follows {
                    continue;
                }
                let Some(langs) = p.live.as_ref().and_then(|l| seen.get(l)) else {
                    continue;
                };
                // (an input with no audio: the tracks stay)
                if langs.is_empty() {
                    continue;
                }
                let langs: Vec<_> = langs.iter().take(3).copied().collect();
                let since = match self.follow_seen.get(&p.id) {
                    Some((l, t)) if *l == langs => *t,
                    _ => {
                        self.follow_seen.insert(p.id, (langs.clone(), now));
                        now
                    }
                };
                if now - since < FOLLOW_SETTLE_S {
                    continue;
                }
                // (the input's streams, up to three; as many of them as the carrier can
                // carry, in the input's order: a plant that is full carries fewer, and says
                // so, SPEC §8.3)
                let mut tries = Vec::new();
                for k in (1..=langs.len()).rev() {
                    match crate::config::follow_audio(p, &langs[..k]) {
                        Ok(x) => tries.push((k, x)),
                        Err(e) => {
                            tracing::warn!(service = %p.service, "audio follows the input: {e}");
                            break;
                        }
                    }
                }
                todo.push((c.id, p.id, p.service.clone(), langs, tries));
            }
        }
        for (cid, pid, service, langs, tries) in todo {
            let mut why = None;
            for (k, (plans, entries)) in tries {
                if let Err(e) = self.follow_fits(cid, pid, &plans) {
                    why.get_or_insert(e);
                    continue;
                }
                let current = self
                    .plant
                    .carriers
                    .iter()
                    .flat_map(|c| &c.programs)
                    .find(|q| q.id == pid)
                    .is_some_and(|q| q.audio == plans && q.psip.audio == entries);
                if !current && let Err(e) = self.follow_one(cid, pid, plans, entries, now) {
                    // (a moment's: the next look tries again)
                    tracing::debug!(program = pid.get(), "audio follows the input, not now: {e}");
                    break;
                }
                // what of the input it leaves out, and why
                let note = (k < langs.len()).then(|| {
                    let name = |l: &Option<[u8; 3]>| {
                        l.map_or_else(
                            || String::from("und"),
                            |b| String::from_utf8_lossy(&b).into_owned(),
                        )
                    };
                    format!(
                        "input has {} audio streams ({}); {} carried ({}): {}",
                        langs.len(),
                        langs.iter().map(name).collect::<Vec<_>>().join(", "),
                        k,
                        langs[..k].iter().map(name).collect::<Vec<_>>().join(", "),
                        why.as_deref().unwrap_or("the carrier has no room")
                    )
                });
                self.left_out(&service, note);
                break;
            }
        }
    }

    /// Notes what program `service` leaves out of its input's audio (`None`: nothing), for
    /// the watcher's alarm, and says a change of it once.
    fn left_out(&mut self, service: &str, note: Option<String>) {
        let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
        let was = st.audio_left_out.get(service).cloned();
        if was == note {
            return;
        }
        match note {
            Some(n) => {
                tracing::warn!(service, "audio follows the input: {n}");
                st.audio_left_out.insert(service.to_owned(), n);
            }
            None => {
                st.audio_left_out.remove(service);
            }
        }
    }

    /// Whether program `pid` of carrier `cid` may carry the tracks `plans` (its input's): with
    /// the statmux the pool shares their rate; without it, the tracks beyond the one the
    /// loader counted take what the carrier's budget has left, with those of every other
    /// following program.
    fn follow_fits(
        &self,
        cid: crate::ids::CarrierId,
        pid: crate::ids::ProgramId,
        plans: &[crate::config::AudioPlan],
    ) -> Result<(), String> {
        if self.plant.statmux.is_some() {
            return Ok(());
        }
        let c = self
            .plant
            .carriers
            .iter()
            .find(|c| c.id == cid)
            .ok_or("no such carrier")?;
        let left = c
            .budget
            .iter()
            .find(|l| l.what == "left")
            .map_or(0, |l| l.bps.max(0) as u64);
        // (what the loader counted: each following program's one track)
        let extra = |a: &[crate::config::AudioPlan]| -> u64 {
            a.iter()
                .skip(1)
                .map(|t| crate::config::audio_ts_bps(t.kbps))
                .sum()
        };
        let others: u64 = c
            .programs
            .iter()
            .filter(|p| p.id != pid && p.audio_follows)
            .map(|p| extra(&p.audio))
            .sum();
        let need = extra(plans);
        if others + need > left {
            return Err(format!(
                "the carrier has {} kbit/s left and it needs {}",
                left.saturating_sub(others) / 1000,
                need / 1000
            ));
        }
        Ok(())
    }

    /// One program's change of tracks to follow its input ([`Reloader::follow_audio`]).
    fn follow_one(
        &mut self,
        cid: crate::ids::CarrierId,
        pid: crate::ids::ProgramId,
        plans: Vec<crate::config::AudioPlan>,
        entries: Vec<tb_psip::lineup::Audio>,
        now: i64,
    ) -> Result<(), String> {
        let c = self
            .plant
            .carriers
            .iter()
            .find(|c| c.id == cid)
            .ok_or("no such carrier")?;
        let old = c
            .programs
            .iter()
            .find(|p| p.id == pid)
            .ok_or("no such program")?
            .clone();
        // (its live input on the air: a program on standby or the slate keeps its tracks)
        if self
            .targets
            .inputs
            .as_ref()
            .and_then(|i| i.lock().unwrap_or_else(|e| e.into_inner()).source_of(pid))
            .is_some_and(|s| s.source.get() != 1)
        {
            return Err("the program is not on its live input".into());
        }
        if let Some(a) = &self.targets.audio {
            let busy = |m: &HashMap<_, Arc<std::sync::atomic::AtomicBool>>| {
                m.get(&pid)
                    .is_some_and(|b| b.load(std::sync::atomic::Ordering::Relaxed))
            };
            if busy(&a.busy) || busy(&a.pass_busy) {
                return Err("a change of its tracks is on its way".into());
            }
            for e in &entries {
                let x = e.pid.pid().get();
                if !old.psip.audio.iter().any(|o| o.pid == e.pid)
                    && a.removed
                        .iter()
                        .any(|(p, q, at)| *p == pid && *q == x && now < at + PID_GUARD_S)
                {
                    return Err(format!("PID {x:#x} rests"));
                }
            }
        } else {
            return Err("the audio thread takes no changes".into());
        }
        self.follow_fits(cid, pid, &plans)?;
        let mut new = old.clone();
        new.audio = plans;
        new.psip.audio = entries;
        let lineup = tb_psip::lineup::Carrier::new(
            c.lineup.tsid(),
            c.programs
                .iter()
                .map(|p| {
                    if p.id == pid {
                        new.psip.clone()
                    } else {
                        p.psip.clone()
                    }
                })
                .collect(),
        )
        .map_err(|e| e.to_string())?;
        let change = plan::audio_only(&old, &new, &lineup)?;
        self.apply_audio(&change, now)?;
        // the plan that runs, and the tables, have the new tracks
        let langs: Vec<String> = new
            .audio
            .iter()
            .map(|a| String::from_utf8_lossy(&a.lang.bytes()).into_owned())
            .collect();
        tracing::info!(
            service = %new.service,
            tracks = new.audio.len(),
            languages = %langs.join(", "),
            "audio follows the input: the program's tracks change"
        );
        if let Some(k) = self.plant.carriers.iter_mut().find(|k| k.id == cid) {
            if let Some(q) = k.programs.iter_mut().find(|q| q.id == pid) {
                *q = new.clone();
            }
            k.lineup = lineup.clone();
        }
        // (and what the modulator's supervisor expects of the slot on Stream Info)
        crate::config::follow_device_programs(&mut self.plant, cid);
        self.give_device(self.plant.device.as_ref().map(|d| d.desired.clone()));
        {
            let mut r = self
                .targets
                .running
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(k) = r.carriers.iter_mut().find(|k| k.id == cid) {
                if let Some(q) = k.programs.iter_mut().find(|q| q.id == pid) {
                    *q = new.clone();
                }
                k.lineup = lineup.clone();
            }
            crate::config::follow_device_programs(&mut r, cid);
        }
        let p = &self.plant;
        *self
            .targets
            .tables
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(TablesChange {
            lineups: p
                .carriers
                .iter()
                .map(|c| (c.id, c.lineup.clone()))
                .collect(),
            services: p
                .carriers
                .iter()
                .map(|c| (c.id, c.programs.iter().map(|q| q.service.clone()).collect()))
                .collect(),
            guide: p.guide,
            ratings: p.ratings.clone(),
            schedule: p.schedule.clone(),
            hls: p
                .inputs
                .iter()
                .any(|i| matches!(i, crate::config::InputPlan::Hls { .. })),
            dst: p.dst,
        });
        Ok(())
    }

    /// Carries the reload in flight on, at Unix time `now`: makes each next step that
    /// nothing holds. The report when the reload ended at this call (applied, or failed at
    /// a step), reported as a reload's is; `None` while it waits, or when none is in flight.
    pub fn poll(&mut self, now: i64) -> Option<Report> {
        self.flight.as_ref()?;
        match self.advance(now) {
            Some(r) => Some(self.publish(r, "(the reload in flight)", Door::Files)),
            None => {
                // (what it waits for, for `GET /api/config`)
                let f = self.flight.as_ref()?;
                let mut r = f.report(Outcome::Started);
                r.pending.extend(f.modulator.clone());
                r.generation = self.status_generation();
                let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
                st.keep(&r);
                st.last = Some(r);
                None
            }
        }
    }

    /// Reports `report`, of a reload that came through `door`: the wide event, the metric of
    /// its result, the status.
    fn publish(&mut self, mut report: Report, config: &str, door: Door) -> Report {
        let ev = tb_telemetry::wide!("config.reload", config = config);
        let generation = self.status_generation();
        report.generation = generation;
        if let Some(id) = report.id {
            ev.set("id", id);
        }
        ev.set("result", report.result.name())
            .set("generation", generation)
            .set("steps.done", report.steps.0 as u64)
            .set("steps", report.steps.1 as u64);
        for (name, lines) in [
            ("key", &report.keys),
            ("action", &report.actions),
            ("pending", &report.pending),
            ("waiting", &report.waiting),
            ("note", &report.notes),
            ("refused", &report.refused),
        ] {
            for (k, s) in lines.iter().enumerate() {
                ev.set(format!("{name}.{k}"), s.clone());
            }
        }
        if let Some(e) = &report.error {
            ev.error(e);
        }
        if !matches!(
            report.result,
            Outcome::Applied | Outcome::Unchanged | Outcome::Started
        ) {
            ev.level(tracing::Level::WARN);
        }
        drop(ev);
        if let Some(c) = Outcome::ALL
            .iter()
            .position(|r| *r == report.result)
            .and_then(|i| self.stats.results.get(i))
        {
            c.inc();
        }
        let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
        st.in_flight = self.flight.is_some();
        st.keep(&report);
        // (a reload refused or invalid while another is in flight: that one goes on, and
        // its report stays the status)
        if !(st.in_flight && matches!(report.result, Outcome::Refused | Outcome::Invalid)) {
            st.last = Some(report.clone());
            if door == Door::Files {
                st.last_file = Some(report.clone());
            }
        }
        report
    }

    /// A dry run of a reload from the file at `path` (`--reload --dry-run`, `POST
    /// /api/reload?dry_run=1`): every check and the plan as a reload makes them, the report
    /// of what would be applied, step by step with what each step waits for (or why not),
    /// with the modulator writes it implies; nothing is applied, a reload in flight goes on,
    /// and the status and the metrics of reloads do not change.
    pub fn dry_run(&mut self, path: &Path, now: i64) -> Report {
        let read = crate::config::source::read(path).map_err(|e| e.to_string());
        self.dry_run_read(read, &path.display().to_string(), now)
    }

    /// [`Reloader::dry_run`] of a configuration already read ([`Reloader::reload_read`]).
    pub fn dry_run_read(
        &mut self,
        read: Result<crate::config::source::Read, String>,
        label: &str,
        now: i64,
    ) -> Report {
        let notes = read.as_ref().map(|r| r.notes.clone()).unwrap_or_default();
        let mut r = self.transaction_opt(read.map(|r| r.text), label, now, true);
        r.notes.extend(notes);
        r.generation = self.status_generation();
        r
    }

    fn status_generation(&self) -> u64 {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation
    }

    /// What the file `text` would do to the plan `running` (loaded from `running_text`):
    /// every check `--check` and `--check --env` make, the keys that change with their
    /// classes, and the plan. `ids` gives new programs their ids. An error: the file is
    /// invalid.
    fn study(
        &self,
        (running_text, running): (&str, &Plant),
        text: &str,
        ids: &mut crate::ids::IdAlloc,
        held: &[&Plant],
    ) -> Result<Studied, Fail> {
        let host = self.host_for(text)?;
        let mut new = crate::config::load_with(text, &host).map_err(|e| Fail {
            text: e.to_string(),
            config: Some(Box::new(e)),
        })?;
        {
            // (offline, synthetic inputs need no decoder worker)
            let synthetic = self
                .targets
                .inputs
                .as_ref()
                .is_some_and(|i| i.lock().unwrap_or_else(|e| e.into_inner()).is_synthetic());
            // (a port the plan that runs holds is the server's own, and so is one that `held`
            // holds: the plan a reload in steps began from, SPEC §13.4)
            let mut plans = vec![running];
            plans.extend_from_slice(held);
            let failed: Vec<String> = crate::check::environment_while_running(&new, &plans)
                .into_iter()
                .filter(|f| !f.ok && !(synthetic && f.what.starts_with("decoder worker")))
                .map(|f| f.what)
                .collect();
            if !failed.is_empty() {
                return Err(format!("host checks failed: {}", failed.join("; ")).into());
            }
        }
        // the experiment's file, read again (never part of the configuration)
        if let Some(path) = &self.experiment {
            new.experiment = std::fs::read_to_string(path)
                .map_err(|e| e.to_string())
                .and_then(|t| crate::config::load_experiment(&t, &new).map_err(|e| e.to_string()))
                .map_err(|e| format!("{} (--experiment): {e}", path.display()))?;
        }
        // (a program that stays where it is keeps its id; any other is a new program)
        crate::ids::carry(running, &mut new, ids);
        // (and its rung: the cell the video hub steps it on, SPEC §12.1)
        carry_rungs(running, &mut new);
        // (a program whose audio follows its input keeps the tracks its input gave it)
        carry_follow(running, &mut new);
        // what changed, and what applying it takes
        let (Ok(old_t), Ok(new_t)) = (
            toml::from_str::<toml::Table>(running_text),
            toml::from_str::<toml::Table>(text),
        ) else {
            return Err(String::from("the file is not TOML").into());
        };
        let changed = changed_keys(&old_t, &new_t);
        let keys = changed.iter().map(KeyChange::line).collect();
        let mut refused = Vec::new();
        for c in &changed {
            if let Effect::Restart(why) = c.effect {
                refused.push(format!("{}: {why}", c.at));
            }
        }
        // (the plan's refusal of what a key's own refusal says already is said once:
        // `[input] decode` is `input.decode`)
        let said: Vec<String> = changed
            .iter()
            .filter(|c| matches!(c.effect, Effect::Restart(_)))
            .map(|c| c.at.clone())
            .collect();
        let plan = match plan::plan(running, &new, &self.limits) {
            Err(more) => {
                for m in more {
                    let s = m.to_string();
                    let subject = s.split_once(':').map_or("", |x| x.0);
                    let as_key = subject
                        .replace("] ", ".")
                        .replace(['[', ']'], "")
                        .replace(' ', ".");
                    if !refused.contains(&s) && !said.contains(&as_key) {
                        refused.push(s);
                    }
                }
                None
            }
            Ok(p) => Some(p),
        };
        Ok(Studied {
            new,
            keys,
            changes: changed,
            plan: plan.filter(|_| refused.is_empty()),
            refused,
        })
    }

    /// What holds the plan `p` (to the plan `new`) now: what it can never do on this server
    /// (the reload is refused), and what it must wait for (the server waits, SPEC §13.4).
    fn blockers(&mut self, p: &Plan, new: &Plant, now: i64) -> (Vec<String>, Vec<String>) {
        let mut hard = Vec::new();
        let mut waits = Vec::new();
        for f in [
            Self::audio_blockers,
            Self::member_blockers,
            Self::carrier_blockers,
            Self::pass_blockers,
        ] {
            let (h, w) = f(self, p, new, now);
            hard.extend(h);
            waits.extend(w);
        }
        if !p.beside.is_empty() && self.beside.is_none() {
            hard.push(
                "telemetry, the control API, the state file, the modulator's supervisor: this \
                 run has none to replace"
                    .into(),
            );
        }
        (hard, waits)
    }

    /// What the decoder workers made ahead have for a reload to the plan `new` (SPEC §13.4):
    /// how many are ready, and how many of the inputs the reload starts take one at once. Said
    /// for a reload (or its dry run) that starts inputs, on a server that keeps such workers.
    fn ready_note(&self, new: Option<&Plant>) -> Option<String> {
        let new = new?;
        let ready = {
            let set = self.targets.inputs.as_ref()?;
            let set = set.lock().unwrap_or_else(|e| e.into_inner());
            set.ready()?.clone()
        };
        // (the decoders a plan runs, as the input set makes them: one per network input
        // whatever the programs it feeds, one per program and role of a file input; until
        // 2026-12-08 every program's role was counted, "starts 11 inputs" for 6)
        let users = |p: &Plant| -> usize {
            let file = |id: &str| {
                p.inputs
                    .iter()
                    .any(|i| i.id() == id && matches!(i, crate::config::InputPlan::File { .. }))
            };
            let mut runners = std::collections::HashSet::new();
            for q in p.carriers.iter().flat_map(|c| &c.programs) {
                for (role, id) in [(0, &q.live), (1, &q.standby)] {
                    if let Some(id) = id {
                        runners.insert(if file(id) {
                            format!("{id}|{}|{role}", q.id.get())
                        } else {
                            id.clone()
                        });
                    }
                }
            }
            runners.len()
        };
        let starts = users(new).saturating_sub(users(&self.plant));
        let kept = ready.configured() > 0 || crate::inputs::ready_workers(new) > 0;
        (kept && starts > 0).then(|| ready.report(starts))
    }

    /// Whether the video hub has taken every reload sent to it and carried it out.
    fn hub_quiet(&self) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        self.hub_progress.taken.load(Relaxed) >= self.hub_sent
            && self.hub_progress.pending.load(Relaxed) == 0
    }

    /// The transaction of the file at `path`: checked and planned whole, every step of it,
    /// before anything is applied; then its first step, and each next one that nothing
    /// holds.
    fn transaction_opt(
        &mut self,
        text: Result<String, String>,
        label: &str,
        now: i64,
        dry: bool,
    ) -> Report {
        // (a reload's id; a dry run is no reload and has none)
        self.current_id = (!dry).then(|| {
            self.next_id += 1;
            self.next_id
        });
        let r = self.transaction_inner(text, label, now, dry);
        // (an accepted reload: its lineup is the one the server runs, or is on its way to)
        if !dry
            && matches!(
                r.result,
                Outcome::Applied | Outcome::Unchanged | Outcome::Started
            )
        {
            let now_lineup = LineupNow::of(&self.target_text);
            *self.lineup.lock().unwrap_or_else(|e| e.into_inner()) = now_lineup;
        }
        r
    }

    fn transaction_inner(
        &mut self,
        text: Result<String, String>,
        label: &str,
        now: i64,
        dry: bool,
    ) -> Report {
        let mut r = Report {
            id: self.current_id,
            result: Outcome::Invalid,
            generation: 0,
            at_unix: now,
            keys: Vec::new(),
            actions: Vec::new(),
            pending: Vec::new(),
            waiting: Vec::new(),
            steps: (0, 1),
            notes: Vec::new(),
            refused: Vec::new(),
            error: None,
            changes: Vec::new(),
            problem: None,
        };
        if let Some(f) = &self.flight {
            r.notes.push(format!(
                "a reload is in flight (step {} of {} is next): {}",
                f.done() + 1,
                f.total,
                if dry {
                    "applying this plan replaces it"
                } else {
                    "it goes on unless this one is accepted"
                }
            ));
        }
        // 1. the file, and every check --check and --check --env make
        let text = match text {
            Ok(t) => t,
            Err(e) => {
                r.error = Some(format!("{label}: {e}"));
                return r;
            }
        };
        // (the operator's file: what an accepted reload makes the lineup that runs)
        self.target_text.clone_from(&text);
        // 2. what changed, and what applying it takes: in one step, or in several
        let mut ids = self.ids.clone();
        let direct = match self.study((&self.text, &self.plant), &text, &mut ids, &[]) {
            Ok(s) => s,
            Err(e) => {
                r.error = Some(format!("{label}: {e}"));
                r.problem = e.config;
                return r;
            }
        };
        r.keys.clone_from(&direct.keys);
        r.changes.clone_from(&direct.changes);
        let host = match self.host_for(&text) {
            Ok(h) => h,
            Err(e) => {
                r.error = Some(format!("{label}: {}", e.text));
                return r;
            }
        };
        let load = |t: &str| crate::config::load_with(t, &host).map_err(|e| e.to_string());
        let between = match (
            toml::from_str::<toml::Table>(&self.text),
            toml::from_str::<toml::Table>(&text),
        ) {
            (Ok(old_t), Ok(new_t)) => {
                stage::stages((&old_t, &self.plant), (&new_t, &direct.new), &load)
            }
            _ => Err("the file is not TOML".into()),
        };
        let between = match between {
            Ok(b) => b,
            Err(e) => {
                r.result = Outcome::Refused;
                r.refused = direct.refused;
                r.refused.push(format!("the steps of this change: {e}"));
                return r;
            }
        };
        // every step studied on the plan the step before leaves, before anything is applied
        let total = between.len() + 1;
        let mut steps: Vec<Step> = Vec::new();
        let mut plans: Vec<(Plan, Plant)> = Vec::new();
        if between.is_empty() {
            r.refused.clone_from(&direct.refused);
            if let Some(p) = direct.plan {
                steps.push(Step {
                    text: text.clone(),
                    why: String::new(),
                    planned: p.describe(),
                });
                plans.push((p, direct.new));
            }
        } else {
            let mut ids = self.ids.clone();
            let mut run = (self.text.clone(), self.plant.clone());
            let last = stage::Stage {
                text: text.clone(),
                why: String::new(),
            };
            for (k, st) in between.into_iter().chain([last]).enumerate() {
                let at = format!("step {} of {total}", k + 1);
                match self.study((&run.0, &run.1), &st.text, &mut ids, &[&self.plant]) {
                    Err(e) => r.refused.push(format!("{at} ({}): {e}", st.why)),
                    Ok(s) => {
                        r.refused
                            .extend(s.refused.iter().map(|x| format!("{at}: {x}")));
                        if let Some(p) = s.plan {
                            steps.push(Step {
                                text: st.text.clone(),
                                why: st.why,
                                planned: p.describe(),
                            });
                            plans.push((p, s.new.clone()));
                        }
                        run = (st.text, s.new);
                    }
                }
                if !r.refused.is_empty() {
                    break;
                }
            }
            // (refused in steps: each step's reason, then why it takes steps. Until
            // 2026-12-08 the file's own refusal replaced the steps', so a carrier made anew
            // whose step was refused read "carriers are changed only at start", the reason
            // the steps exist, and never the step's)
            if !r.refused.is_empty() {
                r.refused
                    .extend(direct.refused.iter().map(|x| format!("in one step: {x}")));
            }
        }
        // (what this server can never do: no factory, no thread that takes reloads)
        let mut first_waits = Vec::new();
        for (k, (p, new)) in plans.iter().enumerate() {
            let (hard, waits) = self.blockers(p, new, now);
            r.refused.extend(hard);
            if k == 0 {
                first_waits = waits;
            }
        }
        made_anew_on_air(&mut r.changes, &plans);
        // 3. anything that needs a restart: nothing is applied
        if !r.refused.is_empty() || steps.len() != total {
            r.result = Outcome::Refused;
            return r;
        }
        // (the supervisor is replaced whole when the one that runs was not made for the last
        // step's settings; the running plan may already name them, after a reload that
        // stopped on its way)
        let final_device = plans.last().and_then(|(_, n)| n.device.clone());
        let replace = plan::supervisor_differs(&self.device_running, &final_device);
        if total == 1 && !replace && plans.first().is_some_and(|(p, _)| p.is_empty()) {
            r.result = Outcome::Unchanged;
            if !dry {
                self.text = text;
                if self.flight.take().is_some() {
                    r.notes = vec!["the reload in flight is given up".into()];
                }
            }
            return r;
        }
        // (the modulator's supervisor is given the last step's desired state only: the
        // writes are those from what it holds now to that)
        let held = self.plant.device.clone().map(|mut d| {
            if let Some(g) = &self.device_given {
                d.desired.clone_from(g);
            }
            d
        });
        let last_device = plans
            .last()
            .and_then(|(_, n)| n.device.as_ref())
            .map(|d| d.desired.clone())
            .filter(|d| Some(d) != self.device_given.as_ref());
        let ready_note = self.ready_note(plans.last().map(|(_, n)| n));
        let mut flight = Flight {
            id: self.current_id,
            steps: steps.into(),
            total,
            asked: now,
            since: now,
            waiting: first_waits,
            keys: r.keys.clone(),
            changes: r.changes.clone(),
            applied: Vec::new(),
            modulator: if replace {
                // (what the new supervisor may write, as at a start)
                beside::supervisor_lines(final_device.as_ref())
            } else {
                modulator_lines(held.as_ref(), last_device.as_ref())
            },
            notes: ready_note.clone().into_iter().collect(),
            supervisor: replace.then_some(final_device),
            supervisor_made: None,
            began: self.plant.clone(),
        };
        if dry {
            r.notes.extend(ready_note);
            r.result = Outcome::Planned;
            r.steps = (0, total);
            r.actions = flight.pending();
            r.waiting = flight.waiting.iter().map(|w| flight.at(1, w)).collect();
            r.actions.extend(flight.modulator.clone());
            return r;
        }
        // 4. applied: the first step now if nothing holds it, and each next one so
        if let Some(old) = self.flight.take() {
            flight.notes.push(match old.done() {
                0 => format!(
                    "this reload replaced one in flight (reload {}), none of whose {} steps \
                     was applied",
                    old.id.unwrap_or(0),
                    old.total
                ),
                n => format!(
                    "this reload replaced one in flight (reload {}), whose steps 1 to {n} of \
                     {} stay applied",
                    old.id.unwrap_or(0),
                    old.total
                ),
            });
        }
        self.flight = Some(flight);
        match self.advance(now) {
            Some(done) => done,
            None => match &self.flight {
                Some(f) => {
                    let mut rep = f.report(Outcome::Started);
                    rep.pending.extend(f.modulator.clone());
                    rep
                }
                None => r,
            },
        }
    }

    /// Makes each next step of the reload in flight that nothing holds. The reload's report
    /// when it has ended (every step applied, or a step failed); `None` while it waits.
    fn advance(&mut self, now: i64) -> Option<Report> {
        loop {
            let mut f = self.flight.take()?;
            let k = f.done() + 1;
            let Some(step) = f.steps.front().cloned() else {
                // every step is applied
                let mut r = f.report(Outcome::Applied);
                r.actions.extend(f.modulator.clone());
                return Some(r);
            };
            // what failing here means: nothing of this step is applied; the steps before
            // it are, and the plan they left runs
            let fail = |this: &mut Self, f: &Flight, why: String| {
                let mut r = f.report(Outcome::Failed);
                r.error = Some(if f.done() == 0 {
                    format!("{}: nothing was applied", f.at(k, &why))
                } else {
                    // (the supervisor follows the plan that runs, unless that plan is for a
                    // supervisor with other settings: the one that runs is then left as
                    // it is, and the next reload replaces it)
                    let behind = plan::supervisor_differs(&this.device_running, &this.plant.device);
                    if !behind {
                        let runs = this.plant.device.as_ref().map(|d| d.desired.clone());
                        this.give_device(runs);
                    }
                    format!(
                        "{}; steps 1 to {} stay applied{}. Reload again to go on",
                        f.at(k, &why),
                        f.done(),
                        if behind {
                            "; the modulator supervisor keeps its old settings"
                        } else {
                            ""
                        }
                    )
                });
                Some(r)
            };
            let mut ids = self.ids.clone();
            let studied =
                match self.study((&self.text, &self.plant), &step.text, &mut ids, &[&f.began]) {
                    Ok(s) => s,
                    Err(e) => return fail(self, &f, format!("its configuration is invalid: {e}")),
                };
            let Some(p) = studied.plan else {
                return fail(self, &f, format!("refused: {}", studied.refused.join("; ")));
            };
            let new = studied.new;
            let (hard, mut waits) = self.blockers(&p, &new, now);
            if !hard.is_empty() {
                return fail(self, &f, format!("refused: {}", hard.join("; ")));
            }
            if f.done() > 0 && !self.hub_quiet() {
                waits.push("the step before is still going on air".into());
            }
            if !waits.is_empty() {
                if now - f.since > WAIT_LIMIT_S {
                    return fail(
                        self,
                        &f,
                        format!(
                            "gave up after waiting {WAIT_LIMIT_S} s for: {}",
                            waits.join("; ")
                        ),
                    );
                }
                f.waiting = waits;
                self.flight = Some(f);
                return None;
            }
            // nothing holds it: applied (what is made first, the steps that can fail, then
            // the rest)
            self.ids = ids;
            let last = f.steps.len() == 1;
            let mut actions = p.describe();
            // (the supervisor the reload ends with is made before its first step is applied:
            // one that cannot be made fails the reload with nothing applied. It is started
            // at the last step, below)
            if let Some(d) = f.supervisor.clone()
                && f.supervisor_made.is_none()
            {
                let change = beside::BesideChange {
                    supervisor: Some(d),
                    ..Default::default()
                };
                let made = match self.beside.as_mut() {
                    Some(b) => b.prepare(&change, &self.plant, &new),
                    None => Err("this run has no modulator's supervisor to replace".into()),
                };
                match made {
                    Ok(commit) => f.supervisor_made = Some(Made_(commit)),
                    Err(e) => return fail(self, &f, e),
                }
            }
            if !p.is_empty() {
                // (beside the signal path, the step's own: what can fail is made first,
                // while the old parts serve; put in use once the rest is applied, ended
                // unused if the rest fails. The supervisor is the reload's, above)
                let own = beside::BesideChange {
                    supervisor: None,
                    ..p.beside.clone()
                };
                let beside = match self.beside.as_mut().filter(|_| !own.is_empty()) {
                    Some(b) => match b.prepare(&own, &self.plant, &new) {
                        Ok(commit) => Some(commit),
                        Err(e) => return fail(self, &f, e),
                    },
                    None => None,
                };
                self.replacing = f.supervisor.is_some();
                let applied = self.apply(&p, &new, now, &mut actions, last);
                self.replacing = false;
                if let Err(e) = applied {
                    return fail(self, &f, e);
                }
                if let Some(commit) = beside {
                    commit();
                }
                // (a program added, or given another source_id: it is claimed in the state
                // file; one taken off keeps its claim, so it is never given to another
                // service, A/65 §6.3)
                if crate::runtime::source_ids(&new) != crate::runtime::source_ids(&self.plant)
                    && let Some(path) = new.state.clone()
                    && let Err(e) = crate::tables::StateFile::new(path)
                        .claim_source_ids(&crate::runtime::source_ids(&new))
                {
                    tracing::warn!("reload: the state file's source ids: {e}");
                }
            }
            self.text = step.text;
            self.plant = new.clone();
            *self
                .targets
                .running
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = new;
            if !p.is_empty() {
                let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
                st.generation += 1;
                st.loaded_unix = now;
                self.stats.generation.set(st.generation);
            }
            // (the last step is applied: the supervisor made for it takes the running one's
            // place, with the last step's desired state)
            if last && let Some(Made_(start)) = f.supervisor_made.take() {
                start();
                self.device_running.clone_from(&self.plant.device);
                self.device_given = self.plant.device.as_ref().map(|d| d.desired.clone());
            }
            if !step.why.is_empty() {
                f.applied.push(f.at(k, &format!("({})", step.why)));
            }
            let lines: Vec<String> = actions.iter().map(|a| f.at(k, a)).collect();
            f.applied.extend(lines);
            f.steps.pop_front();
            f.since = now;
            f.waiting.clear();
            if f.total > 1 {
                tracing::info!(step = k, of = f.total, "reload: step applied");
            }
            self.flight = Some(f);
        }
    }

    /// Gives the modulator's supervisor the desired state `want`, if it was given another.
    fn give_device(&mut self, want: Option<tb_eqam::plan::DesiredState>) {
        if let (Some(d), Some(h)) = (&want, &self.targets.device)
            && self.device_given.as_ref() != Some(d)
        {
            h.set(d.clone());
            self.device_given = want;
        }
    }

    /// What holds `p`'s carriers added: none is made while the server runs (refused), or one
    /// taken off with its id, its transport stream id or its destination is still ending
    /// (the server waits).
    fn carrier_blockers(&mut self, p: &Plan, _: &Plant, _: i64) -> (Vec<String>, Vec<String>) {
        use std::sync::atomic::Ordering::Relaxed;
        let (mut v, mut w) = (Vec::new(), Vec::new());
        self.ending.retain(|(_, done)| !done.load(Relaxed));
        if !p.carriers_added.is_empty() && self.targets.carrier_factory.is_none() {
            v.push("carriers added: this server makes carriers only at start".into());
        }
        if !(p.carriers_added.is_empty() && p.carriers_removed.is_empty())
            && (self.targets.hub.is_none() || self.targets.audio.is_none())
        {
            v.push(
                "carriers added or taken off: the video hub or the audio thread takes no \
                 reloads"
                    .into(),
            );
        }
        // (the muxes' settings are every carrier's: not while one taken off is still ending)
        if p.output.is_some() && (!self.ending.is_empty() || !self.hub_quiet()) {
            w.push("mux settings: until every carrier taken off has ended".into());
        }
        for c in &p.carriers_added {
            for (e, _) in &self.ending {
                if e.id == c.id
                    || e.lineup.tsid() == c.lineup.tsid()
                    || e.destination == c.destination
                {
                    w.push(format!(
                        "carrier {}: until carrier {}, taken off, has ended",
                        c.id, e.id
                    ));
                }
            }
        }
        (v, w)
    }

    /// What holds `p`'s programs added and taken off: the threads that would take them
    /// (refused); a program's PIDs given again within their guard time (the server waits).
    fn member_blockers(&mut self, p: &Plan, _: &Plant, now: i64) -> (Vec<String>, Vec<String>) {
        let (mut v, mut w) = (Vec::new(), Vec::new());
        if p.added.is_empty() && p.removed.is_empty() {
            return (v, w);
        }
        let what = |m: &Member, how: &str| format!("service {:?}: {how}", m.plan.service);
        if self.targets.hub.is_none() || self.targets.audio.is_none() {
            v.push(
                "programs added or taken off: the video hub or the audio thread takes no \
                 reloads"
                    .into(),
            );
        }
        if !p.added.is_empty() && self.targets.factory.is_none() {
            v.push("programs added: this server makes programs only at start".into());
        }
        // (a program taken off while a change of its tracks, or its start, is on its way: the
        // audio thread gives the change up, `audio::AudioLeave`)
        for m in &p.added {
            let n = m.plan.psip.number.get();
            // (the steps hold such a program back, `stage`: this is never reached)
            if p.removed
                .iter()
                .any(|r| r.carrier == m.carrier && r.plan.psip.number.get() == n)
            {
                v.push(format!(
                    "{}: program {n} on carrier {} is taken off in the same step",
                    what(m, "added"),
                    m.carrier
                ));
            }
            if let Some((_, _, at)) = self
                .gone
                .iter()
                .rev()
                .find(|(c, x, _)| *c == m.carrier && *x == n)
                .filter(|(_, _, at)| now < at + PID_GUARD_S)
            {
                w.push(format!(
                    "{}: until program {n} on carrier {}, taken off {} s ago, has rested \
                     {PID_GUARD_S} s",
                    what(m, "added"),
                    m.carrier,
                    now - at
                ));
            }
        }
        (v, w)
    }

    /// The programs whose passthrough `p` makes anew (SPEC §13.4), as `new` has them, each
    /// with its carrier: those whose opted-in streams or gates' settings change, and with a
    /// change of `[tuning.passthrough]` every program that stays and opts anything in before
    /// or after. Programs added and taken off have theirs made and ended with them.
    fn pass_programs(
        &self,
        p: &Plan,
        new: &Plant,
    ) -> Vec<(crate::ids::CarrierId, crate::config::ProgramPlan)> {
        let mut v: Vec<(crate::ids::CarrierId, crate::config::ProgramPlan)> = Vec::new();
        for c in &new.carriers {
            for q in &c.programs {
                let changed = p.programs.iter().any(|x| x.plan.id == q.id && x.gates);
                let added = p.added.iter().any(|m| m.plan.id == q.id);
                let opted_before = self
                    .plant
                    .carriers
                    .iter()
                    .flat_map(|k| &k.programs)
                    .any(|o| o.id == q.id && o.opted_in());
                let tuning = p.gates && (q.opted_in() || opted_before);
                if !added && (changed || tuning) {
                    v.push((c.id, q.clone()));
                }
            }
        }
        v
    }

    /// Whether a change of program `id`'s tracks, or its tracks' start, is still on its way.
    fn tracks_busy(&self, id: crate::ids::ProgramId) -> bool {
        self.targets.audio.as_ref().is_some_and(|a| {
            a.busy
                .get(&id)
                .is_some_and(|b| b.load(std::sync::atomic::Ordering::Relaxed))
        })
    }

    /// What holds `p`'s passthrough made anew: the threads that would take it (refused); a
    /// change of the program's tracks still on its way (the server waits).
    fn pass_blockers(&mut self, p: &Plan, new: &Plant, _: i64) -> (Vec<String>, Vec<String>) {
        let progs = self.pass_programs(p, new);
        let (mut v, mut w) = (Vec::new(), Vec::new());
        if progs.is_empty() {
            return (v, w);
        }
        if self.targets.factory.is_none()
            || self.targets.hub.is_none()
            || self.targets.audio.is_none()
        {
            v.push("passthrough made anew: this server makes it only at start".into());
        }
        for (_, q) in &progs {
            if self.tracks_busy(q.id) {
                w.push(format!(
                    "service {:?}: passthrough made anew: until the last change of the \
                     program's tracks is on air",
                    q.service
                ));
            }
        }
        (v, w)
    }

    /// What holds `p`'s changes of audio tracks: no audio thread (refused); the program's
    /// last change still going on air, or a PID taken off within its guard time (the server
    /// waits).
    fn audio_blockers(&mut self, p: &Plan, _: &Plant, now: i64) -> (Vec<String>, Vec<String>) {
        let (mut v, mut w) = (Vec::new(), Vec::new());
        // (a service type goes into the tables at once, and the lineup's rules tie it to the
        // tracks on air: not while a change of them is on its way)
        for c in p.programs.iter().filter(|c| c.identity) {
            if self.tracks_busy(c.plan.id) {
                w.push(format!(
                    "service {:?}: its channel's entry: until the last change of the \
                     program's tracks is on air",
                    c.service
                ));
            }
        }
        for c in &p.programs {
            let Some(a) = &c.audio else { continue };
            let what = format!("service {:?}: audio tracks", c.service);
            let Some(t) = &self.targets.audio else {
                v.push(format!("{what}: the audio thread takes no reloads"));
                continue;
            };
            if self.tracks_busy(c.plan.id) {
                w.push(format!(
                    "{what}: until the last change of the program's tracks is on air"
                ));
            }
            if t.pass_busy
                .get(&c.plan.id)
                .is_some_and(|b| b.load(std::sync::atomic::Ordering::Relaxed))
            {
                w.push(format!(
                    "{what}: until the tracks have left the passthrough the last reload \
                     made anew"
                ));
            }
            for st in a.steps.iter().filter(|s| s.old.is_none()) {
                if let Some((_, _, at)) = t
                    .removed
                    .iter()
                    .rev()
                    .find(|(id, pid, _)| *id == c.plan.id && *pid == st.pid)
                    && now < at + PID_GUARD_S
                {
                    w.push(format!(
                        "{what}: until PID 0x{:04X}, taken off {} s ago, has rested \
                         {PID_GUARD_S} s",
                        st.pid,
                        now - at
                    ));
                }
            }
        }
        (v, w)
    }

    /// The programs added and taken off (SPEC §13.4), after the inputs: the tables hold each
    /// new program out until its first picture and each one taken off in until its streams
    /// have ended; the audio thread is told; their series, wiring and importance are
    /// registered or retired. The video hub's part goes with the hub's message.
    fn apply_members(&mut self, p: &Plan, made: Vec<Made>, now: i64) -> Result<(), String> {
        let tables = |c: crate::ids::CarrierId| {
            self.targets
                .carriers
                .iter()
                .find(|(id, _)| *id == c)
                .map(|(_, t)| t.clone())
                .ok_or_else(|| format!("no tables for carrier {c}"))
        };
        for m in &p.removed {
            tables(m.carrier)?.hold_remove(m.plan.psip.number);
        }
        for (m, x) in p.added.iter().zip(&made) {
            let on = tb_psip::build::OnAir {
                audio: m
                    .plan
                    .audio
                    .iter()
                    .zip(&m.plan.psip.audio)
                    .map(|(a, la)| crate::on_air::mode_codec(a, &la.codec, 2))
                    .collect(),
                captions: Some(crate::captions::initial(&m.plan)),
                ..Default::default()
            };
            tables(m.carrier)?.hold_add(m.plan.psip.number, on);
            let _ = x;
        }
        let a = self
            .targets
            .audio
            .as_mut()
            .ok_or("the audio thread takes no reloads")?;
        for m in &p.removed {
            let car = a.carriers.iter().find(|x| x.id == m.carrier);
            let retire = a
                .wiring
                .remove(&m.plan.id)
                .map(|w| {
                    w.roles
                        .into_iter()
                        .flatten()
                        .flat_map(|(aw, ids)| ids.into_iter().map(move |id| (aw.clone(), id)))
                        .collect()
                })
                .unwrap_or_default();
            let until = Arc::new(std::sync::atomic::AtomicU64::new(0));
            self.leaves.push((m.plan.id, until.clone()));
            if let Some(car) = car {
                a.tx.send(crate::audio::AudioMsg::Leave(crate::audio::AudioLeave {
                    program: m.plan.id,
                    until,
                    tx: car.tx.clone(),
                    retire,
                    flex: car.flex.clone(),
                }))
                .map_err(|_| "the audio thread is gone".to_owned())?;
            }
            a.busy.remove(&m.plan.id);
            a.pass_busy.remove(&m.plan.id);
            a.removed.retain(|(id, _, _)| *id != m.plan.id);
            self.targets.priorities.remove(&m.plan.service);
            self.gone.push((m.carrier, m.plan.psip.number.get(), now));
        }
        for (m, x) in p.added.iter().zip(made) {
            let car = a
                .carriers
                .iter()
                .find(|c| c.id == m.carrier)
                .ok_or("no audio for the carrier")?;
            let busy = a.busy.entry(m.plan.id).or_default().clone();
            busy.store(true, std::sync::atomic::Ordering::Relaxed);
            a.tx.send(crate::audio::AudioMsg::Join(crate::audio::AudioJoin {
                program: m.plan.id,
                number: m.plan.psip.number,
                carrier: m.carrier,
                tables: tables(m.carrier)?,
                tx: car.tx.clone(),
                stc0: car.stc0,
                follow: Some(x.wiring.follow.clone()),
                tracks: x.tracks,
                busy,
            }))
            .map_err(|_| "the audio thread is gone".to_owned())?;
            a.wiring.insert(m.plan.id, x.wiring);
            self.targets
                .priorities
                .insert(m.plan.service.clone(), x.priority);
            (x.register)();
            self.joins.push(x.join);
        }
        // (a program's PIDs rest for the guard time; older records go)
        self.gone.retain(|(_, _, at)| now < at + 2 * PID_GUARD_S);
        Ok(())
    }

    /// Sends a program's change of audio tracks to the audio thread: the tables hold the
    /// tracks as on air first; each new or recoded track's routes from the inputs are added
    /// now (its queue fills while it waits for its frame), the old ones' retired with them.
    fn apply_audio(
        &mut self,
        c: &crate::reload::plan::ProgramChange,
        now: i64,
    ) -> Result<(), String> {
        let Some(ch) = &c.audio else { return Ok(()) };
        let Some((cid, number)) = self
            .plant
            .carriers
            .iter()
            .flat_map(|k| k.programs.iter().map(move |q| (k.id, q)))
            .find(|(_, q)| q.id == c.plan.id)
            .map(|(k, q)| (k, q.psip.number))
        else {
            return Err(format!("{}: no such program", c.service));
        };
        let tables = self
            .targets
            .carriers
            .iter()
            .find(|(id, _)| *id == cid)
            .map(|(_, t)| t.clone())
            .ok_or("no tables for the carrier")?;
        let a = self
            .targets
            .audio
            .as_mut()
            .ok_or("the audio thread takes no reloads")?;
        let car = a
            .carriers
            .iter()
            .find(|x| x.id == cid)
            .ok_or("no audio for the carrier")?;
        tables.hold_audio(number, ch.before.clone());
        let wants = crate::live::audio_tracks(&c.plan);
        let mut wiring = a.wiring.get(&c.plan.id).cloned();
        // (each role's route id of each new track, by PID)
        let mut added: [Vec<(u16, u64)>; 2] = [Vec::new(), Vec::new()];
        let mut steps = std::collections::VecDeque::new();
        for st in &ch.steps {
            let pid = tb_ts::Pid::new(st.pid).map_err(|e| e.to_string())?;
            let id = crate::ids::TrackId {
                program: c.plan.id,
                pid,
            };
            let new = st.new.and_then(|k| {
                Some((
                    c.plan.audio.get(k)?.clone(),
                    c.plan.psip.audio.get(k)?.clone(),
                ))
            });
            let mut feeds = [None, None];
            let mut retire = Vec::new();
            if let Some(w) = &wiring {
                for (role, r) in w.roles.iter().enumerate() {
                    let Some((aw, ids)) = r else { continue };
                    if let Some(rid) = st.old.and_then(|o| ids.get(o)) {
                        retire.push((aw.clone(), *rid));
                    }
                    if let (Some(k), Some(_)) = (st.new, &new)
                        && let Some(want) = wants.get(k)
                    {
                        let (tx, rx) = std::sync::mpsc::sync_channel(1024);
                        added[role].push((st.pid, aw.add(*want, tx)));
                        feeds[role] = Some(rx);
                    }
                }
            }
            let flex = car.flex.as_ref().map(|f| {
                let need = new
                    .as_ref()
                    .map_or(0, |(plan, _)| crate::runtime::flex_rates(plan).1);
                (f.place(id), need)
            });
            if new.is_none() {
                a.removed.push((c.plan.id, st.pid, now));
            }
            steps.push_back(crate::audio::AudioStep {
                id,
                slot: st.new.or(st.old).unwrap_or(0),
                added: st.old.is_none(),
                new,
                after: st.after.clone(),
                feeds,
                flex,
                retire,
                made: None,
            });
        }
        // the routes' ids in the new order: a stepped track's new one, else its old one
        if let Some(w) = wiring.as_mut() {
            for (role, r) in w.roles.iter_mut().enumerate() {
                let Some((_, ids)) = r else { continue };
                let old_ids = ids.clone();
                *ids = c
                    .plan
                    .psip
                    .audio
                    .iter()
                    .filter_map(|e| {
                        let x = e.pid.pid().get();
                        added[role]
                            .iter()
                            .find(|(p, _)| *p == x)
                            .map(|(_, id)| *id)
                            .or_else(|| {
                                ch.before
                                    .iter()
                                    .position(|b| b.pid.pid().get() == x)
                                    .and_then(|o| old_ids.get(o).copied())
                            })
                    })
                    .collect();
            }
            a.wiring.insert(c.plan.id, w.clone());
        }
        let busy = a.busy.entry(c.plan.id).or_default().clone();
        busy.store(true, std::sync::atomic::Ordering::Relaxed);
        a.tx.send(crate::audio::AudioMsg::Change(crate::audio::AudioChange {
            program: c.plan.id,
            number,
            carrier: cid,
            tables,
            tx: car.tx.clone(),
            stc0: car.stc0,
            follow: wiring.map(|w| w.follow),
            steps,
            busy,
        }))
        .map_err(|_| "the audio thread is gone".to_owned())
    }

    /// Makes the carriers and the programs `p` adds, and changes the inputs: the steps that
    /// can fail. On an error nothing has been applied (what was made is dropped unstarted).
    fn make(
        &mut self,
        p: &Plan,
        new: &Plant,
        actions: &mut Vec<String>,
    ) -> Result<MadeAll, String> {
        let mut carriers = Vec::new();
        for c in &p.carriers_added {
            let f = self
                .targets
                .carrier_factory
                .as_mut()
                .ok_or("this server makes carriers only at start")?;
            carriers.push(
                f.make(c, new)
                    .map_err(|e| format!("carrier {}: {e}", c.id))?,
            );
        }
        let forget = |t: &mut Targets, carriers: &[MadeCarrier]| {
            if let Some(f) = t.factory.as_mut() {
                for c in carriers {
                    f.forget_carrier(c.link.id);
                }
            }
        };
        if let Some(f) = self.targets.factory.as_mut() {
            for c in &carriers {
                f.add_carrier(c.link.clone());
            }
        }
        let mut made = Vec::new();
        for m in &p.added {
            let made_one = self
                .targets
                .factory
                .as_mut()
                .ok_or_else(|| "this server makes programs only at start".to_owned())
                .and_then(|f| {
                    f.make(m.carrier, &m.plan, new)
                        .map_err(|e| format!("service {:?}: {e}", m.plan.service))
                });
            match made_one {
                Ok(x) => made.push(x),
                Err(e) => {
                    forget(&mut self.targets, &carriers);
                    return Err(e);
                }
            }
        }
        // passthrough made anew: its new queues and gates, given to the input set with the
        // rest (SPEC §13.4)
        let mut pass = Vec::new();
        for (cid, q) in self.pass_programs(p, new) {
            let source = self
                .targets
                .inputs
                .as_ref()
                .and_then(|i| i.lock().unwrap_or_else(|e| e.into_inner()).source_of(q.id))
                .unwrap_or_default();
            let Some(f) = self.targets.factory.as_mut() else {
                forget(&mut self.targets, &carriers);
                return Err("this server makes passthrough only at start".into());
            };
            let m = f.pass(cid, &q, new, &source);
            let tracks: Vec<crate::ids::TrackId> = q
                .psip
                .audio
                .iter()
                .map(|l| crate::ids::TrackId {
                    program: q.id,
                    pid: l.pid.pid(),
                })
                .collect();
            pass.push((q, tracks, m));
        }
        // the inputs then: on an error the input set has changed nothing
        let mut applied = Vec::new();
        if (p.inputs
            || p.gates
            || p.ready_workers.is_some()
            || p.spare_cores.is_some()
            || !made.is_empty()
            || !pass.is_empty()
            || p.programs.iter().any(|c| c.gates))
            && let Some(i) = &self.targets.inputs
        {
            let mut set = i.lock().unwrap_or_else(|e| e.into_inner());
            // (the inputs this starts take their decoders' workers when the hub has taken
            // the programs in: `ready::CardGate::hold_for_hub`)
            if !made.is_empty()
                && let Some(r) = set.ready()
            {
                r.gate().hold_for_hub();
            }
            for x in &made {
                set.add_ends(x.ends.clone());
            }
            let mut olds = Vec::new();
            for (q, _, m) in &pass {
                let setup = m.parts.as_ref().map(|x| x.setup.clone());
                if let Some(old) = set.set_pass(q.id, setup) {
                    olds.push((q.id, old));
                }
            }
            match set.apply(new) {
                Ok(done) => actions.extend(done),
                Err(e) => {
                    for (id, old) in olds {
                        set.restore_pass(id, old);
                    }
                    for x in &made {
                        set.remove_ends(x.ends.program);
                    }
                    drop(set);
                    forget(&mut self.targets, &carriers);
                    return Err(format!("the inputs could not be changed: {e:#}"));
                }
            }
            for m in &p.removed {
                set.remove_ends(m.plan.id);
            }
        }
        for (q, tracks, m) in pass {
            let (hub, audio) = match m.parts {
                Some(x) => (x.hub, x.audio),
                None => (None, Vec::new()),
            };
            let mut audio = audio.into_iter();
            applied.push(PassApplied {
                program: q.id,
                hub,
                tracks: tracks
                    .into_iter()
                    .map(|t| (t, audio.next().flatten()))
                    .collect(),
                register: m.register,
            });
        }
        Ok((carriers, made, applied))
    }

    fn apply(
        &mut self,
        p: &Plan,
        new: &Plant,
        now: i64,
        actions: &mut Vec<String>,
        last: bool,
    ) -> Result<(), String> {
        // (the muxes' settings, while no carrier runs: what is made below is made with them)
        if let (Some(ms), Some(f)) = (p.output, self.targets.factory.as_mut()) {
            f.set_pcr_interval(ms);
        }
        // the carriers and programs added are made first, and the inputs changed: on an
        // error nothing has been applied
        let (carriers, made, mut pass) = self.make(p, new, actions)?;
        // the carriers added start (their mux has no program yet: nulls until their tables)
        let mut tables_joining = Vec::new();
        let mut hub_carriers = Vec::new();
        for c in carriers {
            let l = &c.link;
            self.targets.carriers.push((l.id, l.tables.clone()));
            self.targets.ended.push((l.id, c.done.clone()));
            if let Some(a) = self.targets.audio.as_mut() {
                a.carriers.push(AudioCarrier {
                    id: l.id,
                    tx: l.tx.clone(),
                    stc0: l.stc0,
                    flex: l.flex.clone(),
                });
            }
            if let Some(f) = &l.flex {
                hub_carriers.push((l.id, c.pool_ts, f.clone()));
            }
            tables_joining.push(c.table);
            (c.start)();
        }
        self.apply_members(p, made, now)?;
        // (the new carriers' tables: their programs are held out until announced)
        if let Some(j) = &self.targets.table_joins {
            j.lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(tables_joining);
        }
        // the carriers taken off: each ends once its programs have gone
        for c in &p.carriers_removed {
            if let Some(car) = self
                .targets
                .audio
                .as_ref()
                .and_then(|a| a.carriers.iter().find(|x| x.id == c.id))
                && car.tx.send(crate::carrier::CarrierMsg::End).is_err()
            {
                tracing::warn!(
                    carrier = c.id.get(),
                    "reload: the carrier has already ended"
                );
            }
            let done = self
                .targets
                .ended
                .iter()
                .find(|(id, _)| *id == c.id)
                .map(|(_, d)| d.clone())
                .unwrap_or_default();
            self.ending.push((c.clone(), done));
            self.targets.ended.retain(|(id, _)| *id != c.id);
            self.targets.carriers.retain(|(id, _)| *id != c.id);
            if let Some(a) = self.targets.audio.as_mut() {
                a.carriers.retain(|x| x.id != c.id);
            }
            if let Some(f) = self.targets.factory.as_mut() {
                f.forget_carrier(c.id);
            }
        }
        let hub_part = !p.programs.is_empty()
            || !pass.is_empty()
            || p.statmux.is_some()
            || p.overload.is_some()
            || !p.added.is_empty()
            || !p.removed.is_empty()
            || !hub_carriers.is_empty()
            || !p.carriers_removed.is_empty()
            || p.experiment.is_some()
            || p.output.is_some();
        let hub = self
            .targets
            .hub
            .as_ref()
            .ok_or("the video hub takes no reloads")?;
        // (the video entries on air are held in the tables first: neither the table thread
        // nor the hub may make the new entry public before its frame)
        for c in p.programs.iter().filter(|c| c.pmt_video) {
            let old = self
                .plant
                .carriers
                .iter()
                .flat_map(|k| k.programs.iter().map(move |q| (k.id, q)))
                .find(|(_, q)| q.id == c.plan.id);
            if let Some((cid, q)) = old
                && let Some((_, t)) = self.targets.carriers.iter().find(|(id, _)| *id == cid)
            {
                t.hold_video(q.psip.number, q.psip.video.clone());
            }
        }
        if hub_part {
            self.hub_sent += 1;
            if let Some(i) = &self.targets.inputs
                && let Some(r) = i.lock().unwrap_or_else(|e| e.into_inner()).ready()
            {
                r.gate().hub_sent(self.hub_sent, &self.hub_progress);
            }
            let msg = crate::video::HubReload {
                seq: self.hub_sent,
                progress: self.hub_progress.clone(),
                pcr_ms: p.output,
                add: std::mem::take(&mut self.joins),
                remove: std::mem::take(&mut self.leaves),
                programs: p
                    .programs
                    .iter()
                    .map(|c| {
                        let capt = c
                            .captions
                            .then(|| crate::video::captioner(&c.plan))
                            .flatten();
                        (c.clone(), capt)
                    })
                    .collect(),
                statmux: p.statmux,
                overload: p.overload,
                experiment: p.experiment.clone(),
                carriers: hub_carriers,
                carriers_gone: p.carriers_removed.iter().map(|c| c.id).collect(),
                pass: pass.iter_mut().map(|x| (x.program, x.hub.take())).collect(),
            };
            hub.try_send(msg)
                .map_err(|e| format!("the video hub did not take the reload: {e}"))?;
        }
        for c in p.programs.iter().filter(|c| c.priority) {
            if let Some(pr) = self.targets.priorities.get(&c.service) {
                pr.set(c.plan.priority);
            }
        }
        if p.programs.iter().any(|c| c.priority)
            && let Some(i) = &self.targets.inputs
        {
            i.lock()
                .unwrap_or_else(|e| e.into_inner())
                .refresh_priorities();
        }
        // (the audio thread's mailbox takes every change while the thread runs)
        for c in p.programs.iter().filter(|c| c.audio.is_some()) {
            self.apply_audio(c, now)?;
        }
        // passthrough made anew: each track's new syncframes, then its link and series
        for x in pass {
            if !x.tracks.is_empty() {
                let a = self
                    .targets
                    .audio
                    .as_mut()
                    .ok_or("the audio thread takes no reloads")?;
                let busy = a.pass_busy.entry(x.program).or_default().clone();
                busy.store(true, std::sync::atomic::Ordering::Relaxed);
                a.tx.send(crate::audio::AudioMsg::Pass(crate::audio::AudioPass {
                    tracks: x.tracks,
                    busy,
                }))
                .map_err(|_| "the audio thread is gone".to_owned())?;
            }
            (x.register)();
        }
        // (the supervisor's desired state: the last step's, never one in between, so a
        // carrier that leaves and comes back in one reload is no drift to write)
        // (nothing of it to a supervisor that this reload replaces: the steps' plans are
        // for the new one's settings)
        if last && !self.replacing {
            self.give_device(new.device.as_ref().map(|d| d.desired.clone()));
        }
        if let (Some(t), Some(h)) = (&p.program_table, &self.targets.device)
            && !self.replacing
        {
            h.set_table(*t);
        }
        // the interfaces' multicast TTL, on the sockets of the carriers that run (a socket
        // that refuses keeps its TTL, and says so)
        if let (Some(ttls), Some(t)) = (&p.multicast_ttl, &self.targets.ttl) {
            let mut l = t.lock().unwrap_or_else(|e| e.into_inner());
            l.retain(|(_, h)| h.get().is_some());
            for (i, h) in l.iter() {
                if let Some(ttl) = i.and_then(|i| ttls.get(i))
                    && let Some(Err(e)) = h.set(*ttl)
                {
                    tracing::warn!("multicast TTL {ttl}: {e}");
                }
            }
        }
        if let Some(t) = &p.tables {
            *self
                .targets
                .tables
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(t.clone());
        }
        // (the summaries' services: as the new plan has them, a channel number, a codec and
        // the inputs among them)
        if let Some(s) = &self.targets.services {
            *s.lock().unwrap_or_else(|e| e.into_inner()) = new
                .carriers
                .iter()
                .flat_map(|c| {
                    c.programs
                        .iter()
                        .map(|q| crate::telemetry::ServiceInfo::of(c.id, q))
                })
                .collect();
        }
        Ok(())
    }
}
