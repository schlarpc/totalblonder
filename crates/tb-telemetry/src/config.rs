//! Installing the subscriber: stderr, the wide-event layer and, when configured, OTLP.

use std::sync::Arc;
use std::time::Duration;

use tracing::Level;
use tracing_subscriber::Layer as _;
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::layer::SubscriberExt;

use crate::layer::{Sink, WideLayer};

/// What to export and where.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// The OTLP/HTTP logs URL, whole (`…/v1/logs`, or VictoriaLogs'
    /// `…/insert/opentelemetry/v1/logs`): log lines and wide events. `None`: not exported.
    pub logs: Option<String>,
    /// The OTLP/HTTP metrics URL, whole (`…/v1/metrics`, or VictoriaMetrics'
    /// `…/opentelemetry/v1/metrics`). `None`: not exported.
    pub metrics: Option<String>,
    /// The least severe log line exported (wide events are always exported).
    pub log_level: Level,
    /// How often metrics are pushed.
    pub metrics_interval: Duration,
    /// One export request's time limit.
    pub timeout: Duration,
    /// `service.name`.
    pub service_name: String,
    /// `service.instance.id` and `host.name`; `None`: the host's name.
    pub instance: Option<String>,
    /// More resource attributes.
    pub resource: Vec<(String, String)>,
    /// More HTTP headers on every request (an authorization, VictoriaLogs' `VL-Stream-Fields`).
    pub headers: Vec<(String, String)>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            logs: None,
            metrics: None,
            log_level: Level::INFO,
            metrics_interval: Duration::from_secs(10),
            timeout: Duration::from_secs(5),
            service_name: "totalblonder".into(),
            instance: None,
            resource: Vec::new(),
            headers: Vec::new(),
        }
    }
}

impl Config {
    /// The host's name (`/proc/sys/kernel/hostname`), or `unknown`.
    pub fn host_name() -> String {
        std::fs::read_to_string("/proc/sys/kernel/hostname")
            .map(|s| s.trim().to_owned())
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".into())
    }

    /// `instance`, or the host's name.
    pub fn instance_name(&self) -> String {
        self.instance.clone().unwrap_or_else(Config::host_name)
    }
}

/// Telemetry could not be set up.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// An exporter could not be built.
    #[error("telemetry: {0}")]
    Exporter(String),
    /// A subscriber was already installed.
    #[error("telemetry: a tracing subscriber is already installed")]
    AlreadyInstalled,
}

/// The installed telemetry: a handle (clones share it). When the last is dropped the
/// exporters are flushed and stopped; keep one until the process ends.
///
/// The exporters can be replaced while the process runs (a reload of the configuration,
/// docs/SPEC.md §13.4), in two steps so that the caller's transaction stays all or nothing:
/// [`Telemetry::prepare`] builds the new ones and can fail, with nothing changed;
/// [`Telemetry::replace`] cannot fail. The subscriber itself is installed once
/// ([`init`]); only where its records go changes, with one lock-free load per event
/// ([`crate::layer::Switch`]).
#[derive(Debug, Clone)]
pub struct Telemetry {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    switch: crate::layer::Switch,
    #[cfg(feature = "otlp")]
    otlp: std::sync::Mutex<crate::otlp::Otlp>,
}

/// New exporters, built and not yet in use ([`Telemetry::prepare`]). Dropped unused, they
/// are stopped on a thread of their own.
#[derive(Debug)]
pub struct Prepared {
    log_level: Level,
    #[cfg(feature = "otlp")]
    otlp: Option<crate::otlp::Otlp>,
}

impl Drop for Prepared {
    fn drop(&mut self) {
        #[cfg(feature = "otlp")]
        if let Some(o) = self.otlp.take() {
            Retired { otlp: Some(o) }.stop_in_background();
        }
    }
}

/// The exporters a [`Telemetry::replace`] took out of use. Stopping them flushes what they
/// have queued to their collector, which can take as long as the network does
/// (`Config::timeout` for each signal): [`Retired::stop_in_background`] does it on a thread
/// of its own, so neither the caller nor any thread that logs waits for it.
#[derive(Debug)]
#[must_use = "the old exporters still hold queued records: stop them"]
pub struct Retired {
    #[cfg(feature = "otlp")]
    otlp: Option<crate::otlp::Otlp>,
}

/// How long the old exporters are kept before they are flushed and stopped: an event that
/// read the old route just before the replacement is in their queue by then.
#[cfg(feature = "otlp")]
const RETIRE_GRACE: Duration = Duration::from_millis(100);

impl Retired {
    /// Flushes and stops them on a thread of their own (`telemetry-retire`), after a moment
    /// in which a record on its way to them arrives.
    pub fn stop_in_background(self) {
        #[cfg(feature = "otlp")]
        let mut me = self;
        #[cfg(feature = "otlp")]
        if let Some(mut o) = me.otlp.take() {
            if !o.exports() {
                return;
            }
            let run = move || {
                std::thread::sleep(RETIRE_GRACE);
                o.shutdown();
            };
            if let Err(e) = std::thread::Builder::new()
                .name("telemetry-retire".into())
                .spawn(run)
            {
                // (without a thread they are stopped when the process ends, unflushed)
                tracing::warn!("telemetry: no thread to stop the old exporters: {e}");
            }
        }
    }
}

impl Telemetry {
    /// The meter metrics are registered on, when metrics are exported: the exporters' of
    /// now. After a [`Telemetry::replace`] the instruments are registered again on the new
    /// meter; those of the old one report nothing more.
    #[cfg(feature = "otlp")]
    pub fn meter(&self) -> Option<opentelemetry::metrics::Meter> {
        self.otlp().meter()
    }

    /// Whether log lines and wide events leave the process.
    pub fn exports_logs(&self) -> bool {
        #[cfg(feature = "otlp")]
        return self.otlp().exports_logs();
        #[cfg(not(feature = "otlp"))]
        false
    }

    #[cfg(feature = "otlp")]
    fn otlp(&self) -> std::sync::MutexGuard<'_, crate::otlp::Otlp> {
        self.inner.otlp.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Builds the exporters of `cfg`, beside those in use: nothing changes yet, and on an
    /// error nothing has. No network is used here (an exporter connects when it first
    /// sends).
    pub fn prepare(&self, cfg: &Config) -> Result<Prepared, Error> {
        #[cfg(feature = "otlp")]
        let otlp = crate::otlp::Otlp::new(cfg)?;
        #[cfg(not(feature = "otlp"))]
        no_exporters(cfg)?;
        Ok(Prepared {
            log_level: cfg.log_level,
            #[cfg(feature = "otlp")]
            otlp: Some(otlp),
        })
    }

    /// Puts prepared exporters in use: from now on every record goes to them (or, with no
    /// logs endpoint, to stderr alone) and [`Telemetry::meter`] is theirs. Returns the old
    /// ones, to be stopped.
    pub fn replace(&self, new: Prepared) -> Retired {
        #[cfg(feature = "otlp")]
        {
            let mut new = new;
            let Some(otlp) = new.otlp.take() else {
                return Retired { otlp: None };
            };
            let sink = otlp.sink();
            let level = route_level(sink.is_some(), new.log_level);
            let old = std::mem::replace(&mut *self.otlp(), otlp);
            self.inner.switch.set(sink, level);
            Retired { otlp: Some(old) }
        }
        #[cfg(not(feature = "otlp"))]
        {
            self.inner
                .switch
                .set(None, route_level(false, new.log_level));
            Retired {}
        }
    }
}

/// The level the layer takes log lines at: the configured one when they are exported, INFO
/// otherwise (stderr's).
fn route_level(exported: bool, configured: Level) -> Level {
    if exported { configured } else { Level::INFO }
}

#[cfg(not(feature = "otlp"))]
fn no_exporters(cfg: &Config) -> Result<(), Error> {
    if cfg.logs.is_some() || cfg.metrics.is_some() {
        return Err(Error::Exporter(
            "built without the `otlp` feature: no exporters".into(),
        ));
    }
    Ok(())
}

impl Drop for Inner {
    fn drop(&mut self) {
        #[cfg(feature = "otlp")]
        self.otlp
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .shutdown();
    }
}

/// Installs the process's subscriber: log lines at INFO and wide events to stderr (see
/// [`WideLayer::new`] for which), and to OTLP when `cfg` names endpoints.
pub fn init(cfg: &Config) -> Result<Telemetry, Error> {
    #[cfg(feature = "otlp")]
    let otlp = crate::otlp::Otlp::new(cfg)?;
    #[cfg(feature = "otlp")]
    let sink: Option<Arc<dyn Sink>> = otlp.sink();
    #[cfg(not(feature = "otlp"))]
    let sink: Option<Arc<dyn Sink>> = {
        no_exporters(cfg)?;
        None
    };
    // The exporter's own complaints (a collector that is down) are kept to errors, at most one
    // per batch.
    let stderr_filter = Targets::new()
        .with_default(LevelFilter::INFO)
        .with_target("opentelemetry", LevelFilter::ERROR)
        .with_target("opentelemetry_sdk", LevelFilter::ERROR)
        .with_target("opentelemetry-otlp", LevelFilter::ERROR)
        .with_target("opentelemetry_otlp", LevelFilter::ERROR)
        .with_target("reqwest", LevelFilter::WARN)
        .with_target("hyper", LevelFilter::WARN);
    let fmt = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_filter(stderr_filter);
    let level = route_level(sink.is_some(), cfg.log_level);
    let layer = WideLayer::new(sink, level);
    let switch = layer.switch();
    let subscriber = tracing_subscriber::registry().with(layer).with(fmt);
    tracing::subscriber::set_global_default(subscriber).map_err(|_| Error::AlreadyInstalled)?;
    Ok(Telemetry {
        inner: Arc::new(Inner {
            switch,
            #[cfg(feature = "otlp")]
            otlp: std::sync::Mutex::new(otlp),
        }),
    })
}
