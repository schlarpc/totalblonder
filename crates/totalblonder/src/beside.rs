//! The parts of a running server beside the signal path, as a reload replaces them (SPEC
//! §13.4, class *beside*; [`crate::reload::beside`] has the two steps and why).
//!
//! Each part keeps its own two steps: what can fail is made while the old part serves, and
//! the commit only swaps. Here they are put together, so that a reload which changes several
//! parts makes all of them before it puts any in use: when one cannot be made, those made
//! before it are dropped unused and nothing has changed.

use crate::config::Plant;
use crate::reload::beside::{Beside, BesideChange, Commit};

/// The parts of the real-time server.
pub struct Parts {
    /// Telemetry's exporters, the metrics on their meter, the summaries' interval.
    pub exporters: crate::telemetry::Exporters,
    /// The control API's listener.
    pub api: crate::control::Api,
    /// The guide's own listener (`[control] guide_bind`).
    pub guide_api: crate::control::Api,
    /// The viewing listener (`[tuner] bind`).
    pub viewing: crate::control::Api,
    /// The state file, as its users reach it.
    pub state: crate::tables::StateSlot,
    /// The modulator's supervisor.
    pub supervisor: Supervisor,
}

/// The modulator's supervisor as a reload replaces it whole (`[modulator]`,
/// `[tuning.modulator]`; SPEC §13.4, §10.2): what its thread runs
/// ([`crate::device::Supervision`]) and its series in the registry.
pub struct Supervisor {
    /// What the supervisor's thread runs.
    pub supervision: crate::device::Supervision,
    /// Its series, in the registry while a supervisor is configured.
    pub series: crate::device::DeviceSeries,
}

impl Supervisor {
    /// Makes the supervisor of `new` (`None`: the modulator is turned off) as a start makes
    /// it (`runtime::supervisor_job`: its credentials read, its address resolved; nothing
    /// is sent to the modulator); the commit has the thread end the running supervisor,
    /// which logs out, and run this one.
    pub fn prepare(&mut self, new: Option<&crate::config::DevicePlan>) -> Result<Commit, String> {
        let job = match new {
            Some(d) => Some(crate::runtime::supervisor_job(d).map_err(|e| format!("{e:#}"))?),
            None => None,
        };
        let (supervision, series) = (self.supervision.clone(), self.series.clone());
        Ok(Box::new(move || {
            series.show(job.is_some());
            supervision.replace(job);
        }))
    }
}

impl Beside for Parts {
    fn prepare(
        &mut self,
        change: &BesideChange,
        running: &Plant,
        _new: &Plant,
    ) -> Result<Commit, String> {
        let mut commits: Vec<Commit> = Vec::new();
        if let Some(t) = &change.telemetry {
            commits.push(
                self.exporters
                    .prepare(t)
                    .map_err(|e| format!("[telemetry]: {e}"))?,
            );
        }
        if let Some(addr) = change.control {
            commits.push(
                self.api
                    .prepare(addr)
                    .map_err(|e| format!("[control]: {e}"))?,
            );
        }
        if let Some(addr) = change.guide_api {
            commits.push(
                self.guide_api
                    .prepare(addr)
                    .map_err(|e| format!("[control] guide_bind: {e}"))?,
            );
        }
        if let Some(addr) = change.viewing {
            commits.push(
                self.viewing
                    .prepare(addr)
                    .map_err(|e| format!("[tuner] bind: {e}"))?,
            );
        }
        if let Some(d) = &change.supervisor {
            commits.push(self.supervisor.prepare(d.as_ref())?);
        }
        // (the state file last: its step writes a file, so nothing of this change may fail
        // after it)
        if let Some(path) = &change.state {
            // (the source ids in use are the running plan's; those of programs this reload
            // adds are recorded once it is applied, `crate::reload`)
            commits.push(
                self.state
                    .prepare(path.clone(), &crate::runtime::source_ids(running))
                    .map_err(|e| format!("[state] file: {e}"))?,
            );
        }
        Ok(Box::new(move || {
            for c in commits {
                c();
            }
        }))
    }
}
