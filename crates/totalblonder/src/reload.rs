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
//! The outcome is one wide event (`config.reload`), `/healthz`, `/api/config` (the
//! generation, when, and the last reload's result) and the metrics `config_reload_total
//! {result}` and `config_generation`.

pub mod keys;
pub mod plan;

pub use keys::{Effect, KEYS, KeyChange, changed_keys};
pub use plan::{Limits, Member, Plan, ProgramChange, Refusal, TablesChange};

use std::collections::HashMap;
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
        }
    }
}

/// One reload's outcome, as reported.
#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    /// How it ended.
    pub result: Outcome,
    /// The configuration generation after it (1 at start, one more per applied reload).
    pub generation: u64,
    /// When, Unix seconds.
    pub at_unix: i64,
    /// The keys the file changed, each `where (class)`.
    pub keys: Vec<String>,
    /// What was applied.
    pub actions: Vec<String>,
    /// What needs a restart, and why (refused).
    pub refused: Vec<String>,
    /// Why it is invalid or failed: the located configuration error, the failed host checks.
    pub error: Option<String>,
}

/// The modulator writes a reload implies (SPEC §10.2, §13.4), one line each, for every report
/// of a plant with a supervisor, so an operator sees them before applying (`--reload
/// --dry-run`). `device` is the running plan's supervisor; `new` the desired state the
/// reload gives it (`None`: unchanged).
///
/// What Stream Info should list is compared, never written. In `report` mode nothing is
/// written. In `apply` mode the supervisor writes the stream table only for the slots the
/// file names (a carrier sent to the network, `clear_slots`), each only while the box names
/// it nothing or this server's owner mark, after the drift has been seen on
/// `confirm_polls` polls and within its write limits; a slot the file no longer names is
/// left as the box holds it. The RF plan is written only with `write_rf_plan`.
pub fn modulator_lines(
    device: Option<&crate::config::DevicePlan>,
    new: Option<&tb_eqam::plan::DesiredState>,
) -> Vec<String> {
    use tb_eqam::plan::SlotConfig;
    use tb_eqam::supervisor::ReconcileMode;
    let Some(d) = device else {
        return Vec::new();
    };
    let Some(n) = new else {
        return vec!["modulator: no write".into()];
    };
    let old = &d.desired;
    let mut slots = Vec::new();
    for s in tb_eqam::types::Slot::all() {
        let (a, b) = (old.streams.get(s), n.streams.get(s));
        if a == b {
            continue;
        }
        slots.push(match b {
            Some(SlotConfig::Assigned { url }) => format!(
                "slot {}: stream {url}, name {}",
                s.get(),
                n.streams.owner().name_for(s)
            ),
            Some(SlotConfig::Empty) => format!("slot {}: cleared (clear_slots)", s.get()),
            None => format!(
                "slot {}: no longer managed: left as the box holds it (its input goes absent; \
                 list it in clear_slots to clear it)",
                s.get()
            ),
        });
    }
    let rf = old.rf != n.rf;
    let mut v = Vec::new();
    if old.programs != n.programs {
        v.push("modulator: Stream Info compared with the new programs (never written)".into());
    }
    match d.supervisor.mode {
        ReconcileMode::Report => {
            for s in &slots {
                v.push(format!(
                    "modulator (report mode): no write; {s}: reported as drift"
                ));
            }
            if rf {
                v.push(
                    "modulator (report mode): no write; the RF plan's carriers_on: reported \
                     as drift"
                        .into(),
                );
            }
            if slots.is_empty() && !rf {
                v.push("modulator: no write".into());
            }
        }
        ReconcileMode::Apply => {
            for s in slots {
                v.push(format!(
                    "modulator (apply mode): stream table write: {s} (after {} polls show the \
                     drift, only while the box names the slot nothing or {}, within the write \
                     limits)",
                    d.supervisor.confirm_polls,
                    n.streams.owner()
                ));
            }
            if rf {
                v.push(if d.supervisor.write_rf_plan {
                    format!(
                        "modulator (apply mode): RF plan write (write_rf_plan): carriers_on \
                         {:?} (only while every slot is free or ours)",
                        n.rf.modules().map(|m| m.carriers_on)
                    )
                } else {
                    "modulator (apply mode): the RF plan's carriers_on differ: not written \
                     (write_rf_plan = false), reported as drift"
                        .into()
                });
            }
            if v.is_empty() {
                v.push("modulator: no write".into());
            }
        }
    }
    v
}

impl Report {
    /// The report of a reload asked of a server that was not started from a file.
    pub fn no_file(now: i64) -> Self {
        Report {
            result: Outcome::Failed,
            generation: 1,
            at_unix: now,
            keys: Vec::new(),
            actions: Vec::new(),
            refused: Vec::new(),
            error: Some("the server was not started from a configuration file".into()),
        }
    }

    /// The report as JSON (`/api/config`'s `reload.last`, `POST /api/reload`'s answer).
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "result": self.result.name(),
            "generation": self.generation,
            "at_unix": self.at_unix,
            "keys": self.keys,
            "actions": self.actions,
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
        for a in &self.actions {
            s.push_str(&format!("\n  applied: {a}"));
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
    /// The last reload, if there was one.
    pub last: Option<Report>,
}

impl Status {
    /// `/api/config`'s `reload` member.
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "generation": self.generation,
            "loaded_at_unix": self.loaded_unix,
            "last": self.last.as_ref().map(Report::json),
        })
    }

    /// Why `/healthz` says degraded, if it does: the file on disk is not what runs, because
    /// its last reload was not applied.
    pub fn degraded(&self) -> Option<String> {
        let last = self.last.as_ref()?;
        match last.result {
            Outcome::Applied | Outcome::Unchanged | Outcome::Planned => None,
            r => Some(format!(
                "the configuration file's last reload was {} (the server runs generation {}){}",
                r.name(),
                self.generation,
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

/// The metrics of reloads.
#[derive(Debug, Clone, Default)]
pub struct ReloadStats {
    /// Per result ([`Outcome::ALL`]): reloads that ended so (`config_reload_total{result}`).
    pub results: [Counter; 5],
    /// The generation running (`config_generation`).
    pub generation: Gauge,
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
    /// The modulator supervisor's desired state (`None`: no supervisor).
    pub device: Option<crate::device::DeviceDesired>,
    /// What makes a carrier a reload adds (`None`: carriers are made only at start).
    pub carrier_factory: Option<Box<dyn CarrierFactory>>,
    /// Where the table thread takes the carriers a reload adds.
    pub table_joins: Option<crate::tables::TableJoins>,
    /// Each running carrier's flag, set once its stream has ended.
    pub ended: Vec<(crate::ids::CarrierId, Arc<std::sync::atomic::AtomicBool>)>,
}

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

    /// A carrier taken off (or one whose reload was not applied): no program is made on it.
    fn forget_carrier(&mut self, id: crate::ids::CarrierId);
}

/// A removed audio track's PID is not given to a new track of its program for this long
/// after the reload that took it off, once that change is done: by then its PMT without
/// the PID has been repeated more than a dozen times (at most 400 ms apart, SPEC §7.2), so a
/// receiver that lost an instance has seen it, and the old stream's last frame has been
/// presented, so no decoder joins the old stream's last frames to the new one's first.
pub const PID_GUARD_S: i64 = 5;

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
    /// with its id, its transport stream id or its file is added until it has.
    ending: Vec<(
        crate::config::CarrierPlan,
        Arc<std::sync::atomic::AtomicBool>,
    )>,
    /// The host plans are loaded for (`None`: this one, read at each reload).
    pub host: Option<Host>,
    /// The experiment's file (`--experiment FILE`, GUIDE §13), read again at each reload.
    pub experiment: Option<std::path::PathBuf>,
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
            text,
            plant,
            limits,
            targets,
            status,
            stats,
            host: None,
            experiment: None,
        }
    }

    /// The plan that runs.
    pub fn plant(&self) -> &Plant {
        &self.plant
    }

    /// One reload from the file at `path`, at Unix time `now`: the whole transaction, its
    /// outcome reported (log, status, metrics) and returned.
    pub fn reload(&mut self, path: &Path, now: i64) -> Report {
        let ev = tb_telemetry::wide!("config.reload", config = path);
        let mut report = self.transaction(path, now);
        let generation = self.status_generation();
        report.generation = generation;
        ev.set("result", report.result.name())
            .set("generation", generation);
        for (k, s) in report.keys.iter().enumerate() {
            ev.set(format!("key.{k}"), s.clone());
        }
        for (k, s) in report.actions.iter().enumerate() {
            ev.set(format!("action.{k}"), s.clone());
        }
        for (k, s) in report.refused.iter().enumerate() {
            ev.set(format!("refused.{k}"), s.clone());
        }
        if let Some(e) = &report.error {
            ev.error(e);
        }
        if !matches!(report.result, Outcome::Applied | Outcome::Unchanged) {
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
        st.last = Some(report.clone());
        report
    }

    /// A dry run of a reload from the file at `path` (`--reload --dry-run`, `POST
    /// /api/reload?dry_run=1`): every check and the plan as a reload makes them, the report
    /// of what would be applied (or why not) with the modulator writes it implies; nothing is
    /// applied, and the status and the metrics of reloads do not change.
    pub fn dry_run(&mut self, path: &Path, now: i64) -> Report {
        let ids = self.ids.clone();
        let mut r = self.transaction_opt(path, now, true);
        self.ids = ids;
        r.generation = self.status_generation();
        r
    }

    fn status_generation(&self) -> u64 {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation
    }

    fn transaction(&mut self, path: &Path, now: i64) -> Report {
        self.transaction_opt(path, now, false)
    }

    fn transaction_opt(&mut self, path: &Path, now: i64, dry: bool) -> Report {
        let mut r = Report {
            result: Outcome::Invalid,
            generation: 0,
            at_unix: now,
            keys: Vec::new(),
            actions: Vec::new(),
            refused: Vec::new(),
            error: None,
        };
        // 1. the file, and every check --check and --check --env make
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) => {
                r.error = Some(format!("{}: {e}", path.display()));
                return r;
            }
        };
        let host = self.host.clone().unwrap_or_else(Host::from_env);
        let mut new = match crate::config::load_with(&text, &host) {
            Ok(p) => p,
            Err(e) => {
                r.error = Some(format!("{}: {e}", path.display()));
                return r;
            }
        };
        {
            // (offline, synthetic inputs need no decoder worker)
            let synthetic = self
                .targets
                .inputs
                .as_ref()
                .is_some_and(|i| i.lock().unwrap_or_else(|e| e.into_inner()).is_synthetic());
            let failed: Vec<String> = crate::check::environment_while_running(&new, &self.plant)
                .into_iter()
                .filter(|f| !f.ok && !(synthetic && f.what.starts_with("decoder worker")))
                .map(|f| f.what)
                .collect();
            if !failed.is_empty() {
                r.error = Some(format!("host checks failed: {}", failed.join("; ")));
                return r;
            }
        }
        // the experiment's file, read again (never part of the configuration)
        if let Some(path) = &self.experiment {
            let read = std::fs::read_to_string(path)
                .map_err(|e| e.to_string())
                .and_then(|t| crate::config::load_experiment(&t, &new).map_err(|e| e.to_string()));
            match read {
                Ok(e) => new.experiment = e,
                Err(e) => {
                    r.error = Some(format!("{} (--experiment): {e}", path.display()));
                    return r;
                }
            }
        }
        // (a program that stays where it is keeps its id; any other is a new program)
        crate::ids::carry(&self.plant, &mut new, &mut self.ids);
        // 2. what changed, and what applying it takes
        let (Ok(old_t), Ok(new_t)) = (
            toml::from_str::<toml::Table>(&self.text),
            toml::from_str::<toml::Table>(&text),
        ) else {
            r.error = Some("the file is not TOML".into());
            return r;
        };
        let changed = changed_keys(&old_t, &new_t);
        r.keys = changed
            .iter()
            .map(|c| format!("{} ({})", c.at, c.effect.name()))
            .collect();
        for c in &changed {
            if let Effect::Restart(why) = c.effect {
                r.refused.push(format!("{}: {why}", c.at));
            }
        }
        let planned = plan::plan(&self.plant, &new, &self.limits);
        let p = match planned {
            Err(more) => {
                for m in more {
                    let s = m.to_string();
                    if !r.refused.contains(&s) {
                        r.refused.push(s);
                    }
                }
                None
            }
            Ok(p) => Some(p),
        };
        // (a program's audio: one change at a time; a PID taken off rests before it is used
        // again)
        if let Some(p) = &p {
            r.refused.extend(self.audio_refusals(p, now));
            r.refused.extend(self.member_refusals(p, now));
            r.refused.extend(self.carrier_refusals(p));
            r.refused.extend(self.pass_refusals(p, &new));
        }
        // 3. anything that needs a restart: nothing is applied
        let p = match p {
            Some(p) if r.refused.is_empty() => p,
            _ => {
                r.result = Outcome::Refused;
                return r;
            }
        };
        if p.is_empty() {
            r.result = Outcome::Unchanged;
            if !dry {
                self.text = text;
            }
            return r;
        }
        let modulator = modulator_lines(self.plant.device.as_ref(), p.modulator.as_ref());
        if dry {
            r.result = Outcome::Planned;
            r.actions = p.describe();
            r.actions.extend(modulator);
            return r;
        }
        // 4. applied: what is made first (the steps that can fail), then the rest
        r.actions = p.describe();
        r.actions.extend(modulator);
        if let Err(e) = self.apply(&p, &new, now, &mut r.actions) {
            r.result = Outcome::Failed;
            r.error = Some(e);
            return r;
        }
        // (a program added: its source_id is claimed in the state file; one taken off keeps
        // its claim, so it is never given to another service, A/65 §6.3)
        if !p.added.is_empty()
            && let Some(path) = new.state.clone()
            && let Err(e) = crate::tables::StateFile::new(path)
                .claim_source_ids(&crate::runtime::source_ids(&new))
        {
            tracing::warn!("reload: the state file's source ids: {e}");
        }
        self.text = text;
        self.plant = new.clone();
        *self
            .targets
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = new;
        let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
        st.generation += 1;
        st.loaded_unix = now;
        self.stats.generation.set(st.generation);
        r.result = Outcome::Applied;
        r
    }

    /// Why `p`'s carriers added cannot be now: none is made while the server runs, or one
    /// taken off with its id, its transport stream id or its file is still ending.
    fn carrier_refusals(&mut self, p: &Plan) -> Vec<String> {
        use std::sync::atomic::Ordering::Relaxed;
        let mut v = Vec::new();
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
        for c in &p.carriers_added {
            for (e, _) in &self.ending {
                let file = matches!(
                    (&c.destination, &e.destination),
                    (
                        crate::config::Destination::File(a),
                        crate::config::Destination::File(b)
                    ) if a == b
                );
                if e.id == c.id || e.lineup.tsid() == c.lineup.tsid() || file {
                    v.push(format!(
                        "carrier {}: added while carrier {} (taken off before, with the same \
                         id, transport stream id or file) is still ending: add it once that \
                         one's stream has ended",
                        c.id, e.id
                    ));
                }
            }
        }
        v
    }

    /// Why `p`'s programs added and taken off cannot be now: the threads that would take
    /// them, a program's change still on its way, a program's PIDs given again too soon.
    fn member_refusals(&self, p: &Plan, now: i64) -> Vec<String> {
        let mut v = Vec::new();
        if p.added.is_empty() && p.removed.is_empty() {
            return v;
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
            let taken = p
                .removed
                .iter()
                .any(|r| r.carrier == m.carrier && r.plan.psip.number.get() == n);
            let recent = self
                .gone
                .iter()
                .rev()
                .find(|(c, x, _)| *c == m.carrier && *x == n)
                .filter(|(_, _, at)| now < at + PID_GUARD_S);
            if taken || recent.is_some() {
                v.push(format!(
                    "{}: program {n} on carrier {} was taken off {}; its PIDs are given to \
                     another program {PID_GUARD_S} s after (receivers must have let the old \
                     streams go)",
                    what(m, "added"),
                    m.carrier,
                    match recent {
                        Some((_, _, at)) => format!("{} s ago", now - at),
                        None => "in the same reload".into(),
                    }
                ));
            }
        }
        v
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

    /// Why `p`'s passthrough made anew cannot be now: the threads that would take it, a
    /// change of the program's tracks still on its way.
    fn pass_refusals(&self, p: &Plan, new: &Plant) -> Vec<String> {
        let progs = self.pass_programs(p, new);
        let mut v = Vec::new();
        if progs.is_empty() {
            return v;
        }
        if self.targets.factory.is_none()
            || self.targets.hub.is_none()
            || self.targets.audio.is_none()
        {
            v.push(
                "passthrough made anew: this server makes it only at start (no program \
                 factory, video hub or audio thread takes reloads)"
                    .into(),
            );
        }
        for (_, q) in &progs {
            if self.targets.audio.as_ref().is_some_and(|a| {
                a.busy
                    .get(&q.id)
                    .is_some_and(|b| b.load(std::sync::atomic::Ordering::Relaxed))
            }) {
                v.push(format!(
                    "service {:?}: passthrough made anew: the last change of the program's \
                     tracks is still going on air; reload again in a few seconds",
                    q.service
                ));
            }
        }
        v
    }

    /// Why `p`'s changes of audio tracks cannot be made now.
    fn audio_refusals(&self, p: &Plan, now: i64) -> Vec<String> {
        let mut v = Vec::new();
        for c in &p.programs {
            let Some(a) = &c.audio else { continue };
            let what = format!("service {:?}: audio tracks", c.service);
            let Some(t) = &self.targets.audio else {
                v.push(format!("{what}: the audio thread takes no reloads"));
                continue;
            };
            if t.busy
                .get(&c.plan.id)
                .is_some_and(|b| b.load(std::sync::atomic::Ordering::Relaxed))
            {
                v.push(format!(
                    "{what}: the last change of the program's tracks is still going on air \
                     (one track at a time); reload again in a few seconds"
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
                    v.push(format!(
                        "{what}: PID 0x{:04X} was taken off {} s ago; a new track takes it \
                         {PID_GUARD_S} s after (receivers must have let the old stream go)",
                        st.pid,
                        now - at
                    ));
                }
            }
        }
        v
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
        if let Some(s) = &self.targets.services {
            let mut s = s.lock().unwrap_or_else(|e| e.into_inner());
            s.retain(|x| {
                !p.removed
                    .iter()
                    .any(|m| m.plan.service == x.service && m.carrier.get() == x.carrier)
            });
            for m in &p.added {
                s.push(crate::telemetry::ServiceInfo::of(m.carrier, &m.plan));
            }
        }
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
            || !made.is_empty()
            || !pass.is_empty()
            || p.programs.iter().any(|c| c.gates))
            && let Some(i) = &self.targets.inputs
        {
            let mut set = i.lock().unwrap_or_else(|e| e.into_inner());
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
    ) -> Result<(), String> {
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
            || p.experiment.is_some();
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
            let msg = crate::video::HubReload {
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
                    .as_ref()
                    .ok_or("the audio thread takes no reloads")?;
                a.tx.send(crate::audio::AudioMsg::Pass(crate::audio::AudioPass {
                    tracks: x.tracks,
                }))
                .map_err(|_| "the audio thread is gone".to_owned())?;
            }
            (x.register)();
        }
        if let (Some(d), Some(h)) = (&p.modulator, &self.targets.device) {
            h.set(d.clone());
        }
        if let (Some(t), Some(h)) = (&p.program_table, &self.targets.device) {
            h.set_table(*t);
        }
        if let Some(t) = &p.tables {
            *self
                .targets
                .tables
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(t.clone());
        }
        Ok(())
    }
}
