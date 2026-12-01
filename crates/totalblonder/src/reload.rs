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
pub use plan::{Limits, Plan, ProgramChange, Refusal, TablesChange};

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
            Outcome::Applied | Outcome::Unchanged => None,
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
    /// The host plans are loaded for (`None`: this one, read at each reload).
    pub host: Option<Host>,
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
            text,
            plant,
            limits,
            targets,
            status,
            stats,
            host: None,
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

    fn status_generation(&self) -> u64 {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation
    }

    fn transaction(&mut self, path: &Path, now: i64) -> Report {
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
            let failed: Vec<String> = crate::check::environment_while_running(&new, &self.plant)
                .into_iter()
                .filter(|f| !f.ok)
                .map(|f| f.what)
                .collect();
            if !failed.is_empty() {
                r.error = Some(format!("host checks failed: {}", failed.join("; ")));
                return r;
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
            self.text = text;
            return r;
        }
        // 4. applied: the hub first (the one step that can fail), then the rest
        r.actions = p.describe();
        if let Err(e) = self.apply(&p) {
            r.result = Outcome::Failed;
            r.error = Some(e);
            return r;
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

    fn apply(&mut self, p: &Plan) -> Result<(), String> {
        let hub_part = !p.programs.is_empty() || p.statmux.is_some() || p.overload.is_some();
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
            };
            hub.try_send(msg)
                .map_err(|e| format!("the video hub did not take the reload: {e}"))?;
        }
        for c in p.programs.iter().filter(|c| c.priority) {
            if let Some(pr) = self.targets.priorities.get(&c.service) {
                pr.set(c.plan.priority);
            }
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
