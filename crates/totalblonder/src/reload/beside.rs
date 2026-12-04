//! What a reload changes beside the signal path (SPEC §13.4, class *beside*): parts of the
//! server that no carrier's bits depend on, so a reload replaces them whole while every
//! carrier goes on untouched.
//!
//! The reload stays all or nothing through two steps. [`Beside::prepare`] makes everything
//! of the change that can fail (new exporters are built, the control API's new address is
//! bound, the new state file is written) while the old parts go on serving;
//! on an error the reload is *failed* and nothing has changed. The [`Commit`] it returns
//! cannot fail: it is run once the rest of the reload has been applied, and dropped unrun
//! (what was made for it is ended) when the rest fails.
//!
//! Nothing here is in the path of a thread that keeps the stream's time (the video hub's
//! tick, the muxes, the pacers, the audio thread): both steps run on the server's main
//! thread, and what they replace is read by those threads, if at all, without a lock
//! (`tb_telemetry`'s layer: one lock-free load per event).

use crate::config::{Plant, TelemetryPlan};

/// What a reload changes beside the signal path: each part whole, as the new plan has it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BesideChange {
    /// `[telemetry]`, `[tuning.telemetry]`: new exporters (or none) and the summaries'
    /// interval.
    pub telemetry: Option<TelemetryPlan>,
    /// `[control]`: the control API's address (`Some(None)`: turned off).
    pub control: Option<Option<std::net::SocketAddr>>,
    /// `[state] file`: the state file's path (`Some(None)`: nothing is kept any more).
    pub state: Option<Option<std::path::PathBuf>>,
}

impl BesideChange {
    /// Nothing changes.
    pub fn is_empty(&self) -> bool {
        self.telemetry.is_none() && self.control.is_none() && self.state.is_none()
    }

    /// One line per action, for the reload's report.
    pub fn describe(&self) -> Vec<String> {
        let mut v = Vec::new();
        if let Some(t) = &self.telemetry {
            let x = t.exporter();
            let to = |u: &Option<String>| u.clone().unwrap_or_else(|| "off".to_owned());
            v.push(format!(
                "telemetry: new exporters (logs: {}; metrics: {}, every {} s; summaries: {}); \
                 the old ones are flushed and stopped beside the server; no carrier is touched",
                to(&x.logs),
                to(&x.metrics),
                x.metrics_interval.as_secs(),
                match t.summaries {
                    Some(d) => format!("every {} s", d.as_secs()),
                    None => "off".to_owned(),
                }
            ));
        }
        match self.control {
            Some(Some(a)) => v.push(format!(
                "control API: a listener on {a} is made and served, then the old one is \
                 closed (a request it is answering is answered first); no carrier is touched"
            )),
            Some(None) => v.push(
                "control API: turned off: its listener is closed (a request it is answering \
                 is answered first); `totalblonder --reload` and SIGHUP still reload; no \
                 carrier is touched"
                    .to_owned(),
            ),
            None => {}
        }
        match &self.state {
            Some(Some(p)) => v.push(format!(
                "state file: {}: written with everything the running state holds (table \
                 versions, source ids, the card's measurements; what the file already holds \
                 is kept), then every write goes there; the old file is left as it is; no \
                 carrier is touched",
                p.display()
            )),
            Some(None) => v.push(
                "state file: none any more: table versions and source ids are not kept \
                 across restarts (the old file is left as it is); no carrier is touched"
                    .to_owned(),
            ),
            None => {}
        }
        v
    }
}

/// The second step of a change beside the signal path: puts what [`Beside::prepare`] made in
/// use. It cannot fail. Dropped without being run, it ends what was made.
pub type Commit = Box<dyn FnOnce() + Send>;

/// The parts of the server beside the signal path, as a reload reaches them.
pub trait Beside: Send {
    /// Makes everything of `change` that can fail, for the plan `new` of a server that runs
    /// `running`, while what runs goes on unchanged. `Err`: why not; nothing has changed.
    fn prepare(
        &mut self,
        change: &BesideChange,
        running: &Plant,
        new: &Plant,
    ) -> Result<Commit, String>;
}
