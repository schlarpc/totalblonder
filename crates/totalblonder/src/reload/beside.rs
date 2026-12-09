//! What a reload changes beside the signal path (SPEC §13.4, class *beside*): parts of the
//! server that no carrier's bits depend on, so a reload replaces them whole while every
//! carrier goes on untouched.
//!
//! The reload stays all or nothing through two steps. [`Beside::prepare`] makes everything
//! of the change that can fail (new exporters are built, the control API's new address is
//! bound, the new state file is written, the modulator's credentials are read) while the old
//! parts go on serving;
//! on an error the reload is *failed* and nothing has changed. The [`Commit`] it returns
//! cannot fail: it is run once the rest of the reload has been applied, and dropped unrun
//! (what was made for it is ended) when the rest fails.
//!
//! Nothing here is in the path of a thread that keeps the stream's time (the video hub's
//! tick, the muxes, the pacers, the audio thread): both steps run on the server's main
//! thread, and what they replace is read by those threads, if at all, without a lock
//! (`tb_telemetry`'s layer: one lock-free load per event).

use crate::config::{DevicePlan, Plant, TelemetryPlan};

/// What a reload changes beside the signal path: each part whole, as the new plan has it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BesideChange {
    /// `[telemetry]`, `[tuning.telemetry]`: new exporters (or none) and the summaries'
    /// interval.
    pub telemetry: Option<TelemetryPlan>,
    /// `[control]`: the control API's address (`Some(None)`: turned off).
    pub control: Option<Option<std::net::SocketAddr>>,
    /// `[control] ui_dir`: the web UI's directory (`Some(None)`: none, `/ui/` answers 404).
    pub ui: Option<Option<std::path::PathBuf>>,
    /// `[control] token_file`: the file the API's token is read from, or made in.
    pub token: Option<std::path::PathBuf>,
    /// `[state] file`: the state file's path (`Some(None)`: nothing is kept any more).
    pub state: Option<Option<std::path::PathBuf>>,
    /// `[modulator]`, `[tuning.modulator]`, but what the running supervisor takes in place
    /// (the desired state that follows the carriers, `[modulator.program_table]`): the
    /// supervisor as the new plan has it (`Some(None)`:
    /// the modulator is turned off). The running supervisor is ended and this one started
    /// as at a start of the server.
    pub supervisor: Option<Option<DevicePlan>>,
}

impl BesideChange {
    /// Nothing changes.
    pub fn is_empty(&self) -> bool {
        self.telemetry.is_none()
            && self.control.is_none()
            && self.ui.is_none()
            && self.token.is_none()
            && self.state.is_none()
            && self.supervisor.is_none()
    }

    /// One line per action, for the reload's report.
    pub fn describe(&self) -> Vec<String> {
        let mut v = Vec::new();
        if let Some(t) = &self.telemetry {
            let x = t.exporter();
            let to = |u: &Option<String>| u.clone().unwrap_or_else(|| "off".to_owned());
            v.push(format!(
                "telemetry: new exporters (logs: {}; metrics: {}, every {} s; summaries: {})",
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
            Some(Some(a)) => v.push(format!("control API: moves to {a}")),
            Some(None) => v.push("control API: turned off".to_owned()),
            None => {}
        }
        match &self.ui {
            Some(Some(d)) => v.push(format!("web UI: served from {}", d.display())),
            Some(None) => v.push("web UI: turned off".to_owned()),
            None => {}
        }
        if let Some(f) = &self.token {
            v.push(format!(
                "control API: token from {}; the old token is refused",
                f.display()
            ));
        }
        match &self.state {
            Some(Some(p)) => v.push(format!("state file: moves to {}", p.display())),
            Some(None) => v.push(
                "state file: none any more; table versions and source ids are not kept across \
                 restarts"
                    .to_owned(),
            ),
            None => {}
        }
        if self.supervisor.is_some() {
            v.push("modulator supervisor: restarts with the new settings".to_owned());
        }
        v
    }
}

/// What the modulator's supervisor of `new` may write to the box once a reload has started
/// it in place of the running one (`None`: the modulator is turned off), one line each, for
/// the reload's report and `--reload --dry-run` (SPEC §10.2, §13.4).
///
/// The new supervisor starts as one starts with the server: nothing read, no drift
/// confirmed. So the lines name everything the file asks of the box, not a difference from
/// the running plan: what of it the box already holds is not written. `totalblonder
/// --check --device` reads the box and says, value by value, what would be written now.
pub fn supervisor_lines(new: Option<&DevicePlan>) -> Vec<String> {
    use tb_eqam::plan::SlotConfig;
    use tb_eqam::supervisor::ReconcileMode;
    let Some(d) = new else {
        return vec![
            "modulator: the supervisor stops; no write".to_owned(),
        ];
    };
    let apply = d.supervisor.mode == ReconcileMode::Apply;
    let mut v = vec![format!(
        "modulator: the supervisor at {} in {} mode",
        d.base_url,
        if apply { "apply" } else { "report" },
    )];
    if !apply {
        v.push("modulator (report mode): no write; differences are reported as drift".to_owned());
        return v;
    }
    let mut empty = Vec::new();
    for (s, c) in d.desired.streams.slots() {
        match c {
            SlotConfig::Assigned { url } => v.push(format!(
                "modulator (apply mode): stream table write, where the box differs: slot {}: \
                 stream {url}, name {}",
                s.get(),
                d.desired.streams.name_text(s)
            )),
            SlotConfig::Empty => empty.push(s.to_string()),
        }
    }
    if !empty.is_empty() {
        v.push(format!(
            "modulator (apply mode): stream table write, where the box differs: slots {}: \
             cleared",
            empty.join(", ")
        ));
    }
    v.push(format!(
        "modulator (apply mode): RF plan write, where the box differs: level {} dBmV, \
         carriers on {}, each module's channel, modulation and channel plan",
        d.desired.rf.level().get(),
        crate::reload::carriers_on(&d.desired.rf)
    ));
    v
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
