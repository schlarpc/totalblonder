//! The server's telemetry (docs/SERVER.md "Telemetry"), on top of `tb-telemetry`:
//!
//! - every series of the [`Registry`] as an OpenTelemetry metric: a counter when it only grows
//!   (its name ends in `_total`), a gauge otherwise, its labels as attributes;
//! - at an interval, one wide event per carrier, service, input and the process, with every
//!   series of that entity as a field: what a counter gained over the interval, a gauge's value;
//! - the process's own statistics, read from `/proc` when asked.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tb_telemetry::opentelemetry::KeyValue;
use tb_telemetry::opentelemetry::metrics::Meter;
use tb_telemetry::{Val, Wide};

use crate::control::{Registry, Value};

/// Ticks per second of `/proc`'s CPU times (USER_HZ, 100 on every Linux architecture we run).
const USER_HZ: u64 = 100;

/// Registers the process's statistics: uptime, resident memory, CPU time, threads, open files.
pub fn register_process(reg: &mut Registry) {
    let start = Instant::now();
    let probe = |f: fn() -> u64| Value::Probe(Arc::new(f));
    reg.add(
        "process_uptime_seconds",
        vec![],
        Value::Probe(Arc::new(move || start.elapsed().as_secs())),
    );
    reg.add(
        "process_resident_bytes",
        vec![],
        probe(|| status_field("VmRSS:") * 1024),
    );
    reg.add(
        "process_cpu_milliseconds_total",
        vec![],
        probe(|| {
            std::fs::read_to_string("/proc/self/stat")
                .ok()
                .and_then(|s| cpu_ticks(&s))
                .map_or(0, |(_, t)| t * 1000 / USER_HZ)
        }),
    );
    reg.add(
        "process_threads",
        vec![],
        probe(|| status_field("Threads:")),
    );
    reg.add(
        "process_open_fds",
        vec![],
        probe(|| std::fs::read_dir("/proc/self/fd").map_or(0, |d| d.count() as u64)),
    );
}

/// A number from `/proc/self/status` (`VmRSS:` is in KiB).
fn status_field(key: &str) -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix(key))
                .and_then(|v| v.split_whitespace().next()?.parse().ok())
        })
        .unwrap_or(0)
}

/// `(comm, utime + stime)` from a `stat` file of `/proc`.
fn cpu_ticks(stat: &str) -> Option<(String, u64)> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    let comm = stat.get(open + 1..close)?.to_owned();
    // after the name: state is field 3, utime 14, stime 15
    let mut f = stat.get(close + 1..)?.split_whitespace().skip(11);
    let u: u64 = f.next()?.parse().ok()?;
    let s: u64 = f.next()?.parse().ok()?;
    Some((comm, u + s))
}

/// CPU ticks per thread name (threads of one name summed).
fn thread_ticks() -> HashMap<String, u64> {
    let mut m = HashMap::new();
    if let Ok(dir) = std::fs::read_dir("/proc/self/task") {
        for e in dir.flatten() {
            if let Ok(s) = std::fs::read_to_string(e.path().join("stat"))
                && let Some((name, t)) = cpu_ticks(&s)
            {
                *m.entry(name).or_insert(0) += t;
            }
        }
    }
    m
}

/// Exports every series of `reg` as an OpenTelemetry metric on `meter`. The returned instruments
/// must be kept as long as they are to be exported.
pub fn export_metrics(meter: &Meter, reg: &Arc<Registry>) -> Vec<Box<dyn std::any::Any + Send>> {
    let mut names: Vec<&'static str> = Vec::new();
    for s in reg.series() {
        if !names.contains(&s.name) {
            names.push(s.name);
        }
    }
    let mut keep: Vec<Box<dyn std::any::Any + Send>> = Vec::new();
    let all = reg.series();
    for name in names {
        let cumulative = all.iter().any(|s| s.name == name && s.cumulative());
        let r = reg.clone();
        // (the series of the name as they are at each export: a reload's track adds some
        // and retires others, `control::SeriesGroup`)
        let observe = move |o: &dyn tb_telemetry::opentelemetry::metrics::AsyncInstrument<u64>| {
            for (s, v) in r.samples().iter().filter(|(s, _)| s.name == name) {
                let a: Vec<KeyValue> = s
                    .labels
                    .iter()
                    .map(|(k, v)| KeyValue::new(*k, v.clone()))
                    .collect();
                o.observe(*v, &a);
            }
        };
        if cumulative {
            keep.push(Box::new(
                meter
                    .u64_observable_counter(name)
                    .with_callback(observe)
                    .build(),
            ));
        } else {
            keep.push(Box::new(
                meter
                    .u64_observable_gauge(name)
                    .with_callback(observe)
                    .build(),
            ));
        }
    }
    keep
}

/// What a summary event is about.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Entity {
    Process,
    Carrier(String),
    Service(String),
    Input(String),
}

impl Entity {
    fn event(&self) -> &'static str {
        match self {
            Entity::Process => "process.interval",
            Entity::Carrier(_) => "carrier.interval",
            Entity::Service(_) => "service.interval",
            Entity::Input(_) => "input.interval",
        }
    }
}

/// A service's description, for its summary events.
#[derive(Debug, Clone)]
pub struct ServiceInfo {
    /// The service's id.
    pub service: String,
    /// Its carrier's id.
    pub carrier: u8,
    /// Its program number on the carrier (1-based).
    pub program: usize,
    /// Its virtual channel (`50.1`).
    pub channel: String,
    /// Its formats, rung 0 first.
    pub ladder: Vec<String>,
    /// Its video codec (`mpeg2`, `h264`).
    pub codec: &'static str,
    /// Its live and standby inputs.
    pub inputs: [Option<String>; 2],
}

impl ServiceInfo {
    /// The service of program `p` on carrier `carrier`.
    pub fn of(carrier: crate::ids::CarrierId, p: &crate::config::ProgramPlan) -> Self {
        ServiceInfo {
            service: p.service.clone(),
            carrier: carrier.get(),
            program: usize::from(p.psip.number.get()),
            channel: p.psip.channel.number.to_string(),
            ladder: p.ladder.iter().map(|f| f.name().to_owned()).collect(),
            codec: p.codec.codec().name(),
            inputs: [p.live.clone(), p.standby.clone()],
        }
    }
}

/// Settings of the summary thread.
pub struct Summaries {
    /// Every series.
    pub registry: Arc<Registry>,
    /// How often.
    pub every: Duration,
    /// The services (a reload adds and takes off programs).
    pub services: Arc<std::sync::Mutex<Vec<ServiceInfo>>>,
}

impl Summaries {
    /// Which entity a series belongs to, and the labels left to name its field by.
    fn classify<'a>(&self, labels: &'a [(&'static str, String)]) -> (Entity, Vec<&'a str>) {
        let get = |k: &str| {
            labels
                .iter()
                .find(|(l, _)| *l == k)
                .map(|(_, v)| v.as_str())
        };
        let rest = |skip: &[&str]| {
            labels
                .iter()
                .filter(|(k, _)| !skip.contains(k))
                .map(|(_, v)| v.as_str())
                .collect::<Vec<_>>()
        };
        if let Some(s) = get("service") {
            // (the codec is the service's, a field of its own: not part of the names)
            return (Entity::Service(s.to_owned()), rest(&["service", "codec"]));
        }
        if let (Some(c), Some(p)) = (get("carrier"), get("program")) {
            let svc = self
                .services
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .find(|s| s.carrier.to_string() == c && s.program.to_string() == p)
                .map(|s| s.service.clone());
            if let Some(s) = svc {
                // A track's codec is a field of its own (`audio_codec.<track>`), not part of
                // every field's name.
                let mut r = rest(&["carrier", "program", "track", "codec"]);
                if let Some(t) = get("track") {
                    r.push(t);
                }
                return (Entity::Service(s), r);
            }
        }
        if let Some(c) = get("carrier") {
            return (Entity::Carrier(c.to_owned()), rest(&["carrier"]));
        }
        if let Some(i) = get("input") {
            return (Entity::Input(i.to_owned()), rest(&["input"]));
        }
        (Entity::Process, rest(&[]))
    }

    /// Runs until `stop`: one wide event per entity every `every`.
    pub fn run(self, stop: &AtomicBool) {
        let _ctx = tracing::info_span!("summaries").entered();
        // (a series' last value by name and labels: series come and go with reloads)
        type SeriesKey = (&'static str, Vec<(&'static str, String)>);
        let mut prev: std::collections::HashMap<SeriesKey, u64> = self
            .registry
            .samples()
            .into_iter()
            .map(|(s, v)| ((s.name, s.labels), v))
            .collect();
        let mut prev_threads = thread_ticks();
        let mut last = Instant::now();
        loop {
            let due = last + self.every;
            while Instant::now() < due {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100).min(due - Instant::now()));
            }
            let interval = last.elapsed();
            last = Instant::now();
            let mut by: std::collections::BTreeMap<Entity, Vec<(String, Val)>> =
                std::collections::BTreeMap::new();
            let mut codecs = HashSet::new();
            let series = self.registry.samples();
            let mut seen = std::collections::HashMap::new();
            for (s, now) in series.iter() {
                let now = *now;
                let key = (s.name, s.labels.clone());
                let before = prev.get(&key).copied().unwrap_or(0);
                seen.insert(key, now);
                let (entity, rest) = self.classify(&s.labels);
                if let Entity::Service(_) = &entity
                    && let Some(field) = codec_field(&s.labels)
                    && codecs.insert((entity.clone(), field.0.clone()))
                {
                    by.entry(entity.clone())
                        .or_default()
                        .push((field.0, Val::from(field.1)));
                }
                let cumulative = s.cumulative();
                let mut field = if cumulative {
                    s.name.strip_suffix("_total").unwrap_or(s.name).to_owned()
                } else {
                    s.name.to_owned()
                };
                for r in &rest {
                    field.push('.');
                    field.push_str(r);
                }
                let v = if cumulative {
                    now.saturating_sub(before)
                } else {
                    now
                };
                by.entry(entity).or_default().push((field, Val::U64(v)));
            }
            prev = seen;
            // the process: CPU per thread name, as a share of one core over the interval
            let threads = thread_ticks();
            let ms = interval.as_secs_f64() * 1e3;
            let mut cpu: Vec<(String, Val)> = threads
                .iter()
                .map(|(name, &t)| {
                    let d = t.saturating_sub(prev_threads.get(name).copied().unwrap_or(0));
                    let pct = (d * 1000 / USER_HZ) as f64 / ms * 100.0;
                    (format!("thread_cpu_pct.{name}"), Val::F64(pct))
                })
                .collect();
            cpu.sort_by(|a, b| a.0.cmp(&b.0));
            by.entry(Entity::Process).or_default().extend(cpu);
            prev_threads = threads;

            let services = self
                .services
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            for (entity, fields) in by {
                let ev = Wide::new(entity.event()).with("interval_s", interval.as_secs_f64());
                match &entity {
                    Entity::Process => {}
                    Entity::Carrier(c) => {
                        ev.set("carrier", c.clone());
                    }
                    Entity::Input(i) => {
                        ev.set("input", i.clone());
                        if let Some(s) = services
                            .iter()
                            .find(|s| s.inputs.iter().flatten().any(|x| x == i))
                        {
                            ev.set("service", s.service.clone());
                        }
                    }
                    Entity::Service(name) => {
                        ev.set("service", name.clone());
                        if let Some(s) = services.iter().find(|s| &s.service == name) {
                            ev.set("carrier", u64::from(s.carrier))
                                .set("program", s.program)
                                .set("channel", s.channel.clone())
                                .set("codec", s.codec);
                            let rung = fields
                                .iter()
                                .find(|(k, _)| k == "video_format_rung")
                                .and_then(|(_, v)| match v {
                                    Val::U64(n) => Some(*n as usize),
                                    _ => None,
                                })
                                .unwrap_or(0);
                            // the rung's format, with the raster and the display aspect on
                            // air (SPEC §9.4.3)
                            let dim = |name: &str| {
                                fields
                                    .iter()
                                    .find(|(k, _)| k == name)
                                    .and_then(|(_, v)| match v {
                                        Val::U64(n) => Some(*n),
                                        _ => None,
                                    })
                            };
                            if let Some(f) = s.ladder.get(rung) {
                                let aspect = match dim("video_aspect_wide") {
                                    Some(0) => " 4:3",
                                    Some(_) => " 16:9",
                                    None => "",
                                };
                                match (dim("video_raster_width"), dim("video_raster_height")) {
                                    (Some(w), Some(h)) => {
                                        ev.set("format", format!("{f} {w}x{h}{aspect}"))
                                    }
                                    _ => ev.set("format", f.clone()),
                                };
                            }
                        }
                        let source = fields
                            .iter()
                            .find(|(k, _)| k == "program_source")
                            .map(|(_, v)| v.clone());
                        if let Some(Val::U64(n)) = source {
                            let name = match n {
                                1 => "live",
                                2 => "standby",
                                3 => "slate",
                                _ => "none",
                            };
                            ev.set("source", name);
                        }
                    }
                }
                for (k, v) in fields {
                    ev.set(k, v);
                }
                ev.emit();
            }
        }
    }
}

/// A track's codec as a wide-event field: `audio_codec.<track>` = `ac3` or `eac3`, from a
/// series labeled with both.
fn codec_field(labels: &[(&'static str, String)]) -> Option<(String, String)> {
    let get = |k: &str| labels.iter().find(|(l, _)| *l == k).map(|(_, v)| v);
    let (track, codec) = (get("track")?, get("codec")?);
    Some((format!("audio_codec.{track}"), codec.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_lines() {
        let s = "1234 (mux-1 (x)) S 1 2 3 4 5 6 7 8 9 10 250 50 0 0 20 0 9 0 100 0 0";
        assert_eq!(cpu_ticks(s), Some(("mux-1 (x)".into(), 300)));
    }

    #[test]
    fn series_fall_to_their_entities() {
        let s = Summaries {
            registry: Arc::new(Registry::default()),
            every: Duration::from_secs(10),
            services: Arc::new(std::sync::Mutex::new(vec![ServiceInfo {
                service: "bars".into(),
                carrier: 1,
                program: 2,
                channel: "50.2".into(),
                ladder: vec!["720p".into()],
                codec: "h264",
                inputs: [Some("cam".into()), None],
            }])),
        };
        let l = |v: &[(&'static str, &str)]| -> Vec<(&'static str, String)> {
            v.iter().map(|(k, v)| (*k, (*v).to_owned())).collect()
        };
        let cases = [
            (
                l(&[("carrier", "1"), ("class", "null")]),
                Entity::Carrier("1".into()),
                vec!["null"],
            ),
            (
                l(&[("carrier", "1"), ("program", "2")]),
                Entity::Service("bars".into()),
                vec![],
            ),
            (
                l(&[("carrier", "1"), ("program", "2"), ("track", "0")]),
                Entity::Service("bars".into()),
                vec!["0"],
            ),
            (
                l(&[
                    ("carrier", "1"),
                    ("program", "2"),
                    ("track", "1"),
                    ("codec", "eac3"),
                ]),
                Entity::Service("bars".into()),
                vec!["1"],
            ),
            (
                l(&[("service", "bars")]),
                Entity::Service("bars".into()),
                vec![],
            ),
            (
                l(&[("service", "bars"), ("codec", "h264")]),
                Entity::Service("bars".into()),
                vec![],
            ),
            (l(&[("input", "cam")]), Entity::Input("cam".into()), vec![]),
            (l(&[]), Entity::Process, vec![]),
        ];
        for (labels, entity, rest) in cases {
            let (e, r) = s.classify(&labels);
            assert_eq!(e, entity, "{labels:?}");
            assert_eq!(r, rest, "{labels:?}");
        }
        let track = l(&[("track", "1"), ("codec", "eac3")]);
        assert_eq!(
            codec_field(&track),
            Some(("audio_codec.1".into(), "eac3".into()))
        );
        assert_eq!(codec_field(&l(&[("track", "1")])), None);
    }
}
