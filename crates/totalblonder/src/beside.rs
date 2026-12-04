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
    /// The state file, as its users reach it.
    pub state: crate::tables::StateSlot,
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
