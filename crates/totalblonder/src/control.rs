//! The control API (SPEC §13.1), first part: health and metrics over plain HTTP/1.1 on a
//! configured address (the bind address is the access control). Read-only but for one
//! request, the reload.
//!
//! - `GET /healthz` → `ok`, or `degraded: ` and why (an experiment is set, the
//!   configuration file's last reload was refused or invalid)
//! - `GET /api/metrics` → Prometheus text (SPEC §11.3 names)
//! - `GET /api/config` → the plan the server runs, every default and derived value with why,
//!   secrets redacted (`config::explain`), and `reload`: its generation and the last
//!   reload's report
//! - `POST /api/reload` → reloads the configuration file, as `SIGHUP` does (SPEC §13.4), and
//!   answers with the report: 200 applied or unchanged, 202 started (the server makes it in
//!   several steps, or waits before one: `GET /api/config` says how it goes on and how it
//!   ended), 409 refused (a key needs a restart), 422 invalid, 500 failed; `POST /api/reload?dry_run=1` → the same checks and report
//!   (result `planned` when it would apply), the modulator writes it implies, nothing applied
//! - `POST /api/modulator/pause?minutes=N` (30 when not given, at most a day) and
//!   `POST /api/modulator/resume` → the modulator's supervisor stops polling and writing for
//!   that long, so a person can use the box's web UI, or goes on (SPEC §10.1); `/healthz` says
//!   degraded while it is paused
//! - `POST /api/gpu/calibrate` → times the transform kernel's thread blocks on the card now,
//!   beside the running encoder, and keeps the choice in the state file for the next start
//!   (SPEC §5.6). **It disturbs the output while it runs** (on the plant: muxes skipping about
//!   190 slots per carrier); its answer begins with that warning. Off the air instead:
//!   `totalblonder --calibrate` with the server stopped. 409 while a timing runs
//! - `GET /api/state` → one JSON object: `series`, the same values as an array of
//!   `{name, labels, value}`, and one member per document a part of the server adds
//!   ([`Registry::add_doc`]; `passthrough`). (Until 2026-11-30 the whole answer was that array.)
//!
//! Deliberately small: one thread, one request per connection, a 2 s read timeout, requests
//! over 8 KiB refused. Nothing it reads can affect the stream: it only reads atomics. A reload
//! is carried out by the server's main thread; this thread waits for its report.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use crate::metrics::{Counter, Gauge, Reading};

/// A metric's value source.
#[derive(Clone)]
pub enum Value {
    /// A counter.
    Counter(Counter),
    /// A gauge.
    Gauge(Gauge),
    /// A measured value that may not exist: the series is not exported while it does not
    /// ([`Reading`]).
    Reading(Reading),
    /// Read when asked (process statistics): a counter when the name ends in `_total`.
    Probe(Arc<dyn Fn() -> u64 + Send + Sync>),
}

impl std::fmt::Debug for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Value::Counter(c) => f.debug_tuple("Counter").field(&c.get()).finish(),
            Value::Gauge(g) => f.debug_tuple("Gauge").field(&g.get()).finish(),
            Value::Reading(r) => f.debug_tuple("Reading").field(&r.get()).finish(),
            Value::Probe(p) => f.debug_tuple("Probe").field(&p()).finish(),
        }
    }
}

impl Value {
    /// The value now; `None` for a [`Reading`] with nothing measured, which no reader
    /// exports.
    pub fn get(&self) -> Option<u64> {
        match self {
            Value::Counter(c) => Some(c.get()),
            Value::Gauge(g) => Some(g.get()),
            Value::Reading(r) => r.get(),
            Value::Probe(p) => Some(p()),
        }
    }
    fn kind(&self) -> &'static str {
        match self {
            Value::Counter(_) => "counter",
            Value::Gauge(_) | Value::Reading(_) | Value::Probe(_) => "gauge",
        }
    }
}

impl Series {
    /// Whether it only ever grows (a counter, or a gauge that copies one): by the Prometheus
    /// convention, its name ends in `_total`.
    pub fn cumulative(&self) -> bool {
        matches!(self.value, Value::Counter(_)) || self.name.ends_with("_total")
    }
}

/// One metric series.
#[derive(Debug, Clone)]
pub struct Series {
    /// Metric name.
    pub name: &'static str,
    /// Labels.
    pub labels: Vec<(&'static str, String)>,
    /// Value.
    pub value: Value,
}

/// Every series of the process, registered at start.
#[derive(Default)]
pub struct Registry {
    /// The series registered at start, and those of programs a reload adds (a program's go
    /// when it goes: [`Registry::handle`]).
    series: SeriesGroup,
    /// Series that come and go with what a reload changes ([`SeriesGroup`]).
    groups: Vec<SeriesGroup>,
    docs: Vec<(&'static str, Doc)>,
    /// `GET /api/config`: the plan the server runs, explained (`config::explain`).
    config: Option<Doc>,
    /// Why the server is degraded, said by `/healthz` ([`Registry::degraded`]).
    degraded: Vec<String>,
    /// Reasons that come and go, asked when `/healthz` is ([`Registry::add_health`]).
    health: Vec<Health>,
    /// `POST /api/reload` ([`Registry::set_reload`]).
    reload: Option<Reload>,
    /// Other `POST` requests, by path ([`Registry::add_action`]).
    actions: Vec<(&'static str, Action)>,
}

/// Series added and retired while the server runs (an audio track a reload adds or takes
/// off, SPEC §13.4): the thread that owns what they count changes them, and every reader
/// (`/api/metrics`, the OpenTelemetry export, the summaries) sees the group as it is when
/// it reads. A retired series is gone: nothing keeps it.
#[derive(Debug, Clone, Default)]
pub struct SeriesGroup(Arc<std::sync::Mutex<Vec<Series>>>);

impl SeriesGroup {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Series>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Adds `series`.
    pub fn add(&self, series: impl IntoIterator<Item = Series>) {
        self.lock().extend(series);
    }

    /// Retires every series whose labels `which` matches.
    pub fn retire(&self, which: impl Fn(&[(&'static str, String)]) -> bool) {
        self.lock().retain(|s| !which(&s.labels));
    }

    /// The series now.
    pub fn series(&self) -> Vec<Series> {
        self.lock().clone()
    }

    /// Retires every series whose value is one of `values` (the same counter or gauge, not an
    /// equal one): a program's series, which another program with the same labels (a moved
    /// one) may have beside them for a while.
    pub fn retire_values(&self, values: &[Value]) {
        self.lock()
            .retain(|s| !values.iter().any(|v| v.same(&s.value)));
    }

    /// How many series it has.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// It has no series.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Value {
    /// The same value: the same counter or gauge (not an equal one).
    pub fn same(&self, other: &Value) -> bool {
        match (self, other) {
            (Value::Counter(a), Value::Counter(b)) => a.same(b),
            (Value::Gauge(a), Value::Gauge(b)) => a.same(b),
            (Value::Reading(a), Value::Reading(b)) => a.same(b),
            (Value::Probe(a), Value::Probe(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

/// A `POST` request's handler: given the query string, the status line and the body.
pub type Action = Arc<dyn Fn(&str) -> (&'static str, String) + Send + Sync>;

/// A reason `/healthz` may give, asked each time: `Some(why)` while degraded.
pub type Health = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// A reload, carried out when `POST /api/reload` asks: its report, or why none came.
/// The argument is true for a dry run (`?dry_run=1`): nothing is applied.
pub type Reload = Arc<dyn Fn(bool) -> Result<crate::reload::Report, String> + Send + Sync>;

/// A document of the state API made when it is asked for (`/api/state` field `name`).
pub type Doc = Arc<dyn Fn() -> serde_json::Value + Send + Sync>;

impl std::fmt::Debug for Registry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registry")
            .field("series", &self.series.series().len())
            .field("docs", &self.docs.iter().map(|d| d.0).collect::<Vec<_>>())
            .finish()
    }
}

impl Registry {
    /// Adds a counter and returns it.
    pub fn counter(&mut self, name: &'static str, labels: Vec<(&'static str, String)>) -> Counter {
        let c = Counter::default();
        self.series.add([Series {
            name,
            labels,
            value: Value::Counter(c.clone()),
        }]);
        c
    }

    /// Adds a gauge and returns it.
    pub fn gauge(&mut self, name: &'static str, labels: Vec<(&'static str, String)>) -> Gauge {
        let g = Gauge::default();
        self.series.add([Series {
            name,
            labels,
            value: Value::Gauge(g.clone()),
        }]);
        g
    }

    /// Adds a reading (nothing measured until it is set) and returns it.
    pub fn reading(&mut self, name: &'static str, labels: Vec<(&'static str, String)>) -> Reading {
        let r = Reading::default();
        self.series.add([Series {
            name,
            labels,
            value: Value::Reading(r.clone()),
        }]);
        r
    }

    /// Adds an existing value.
    pub fn add(&mut self, name: &'static str, labels: Vec<(&'static str, String)>, value: Value) {
        self.series.add([Series {
            name,
            labels,
            value,
        }]);
    }

    /// The registry's own series, to add to and retire from while the server runs: a
    /// program a reload adds registers its series here, and they are retired by value when it
    /// goes ([`SeriesGroup::retire_values`]).
    pub fn handle(&self) -> SeriesGroup {
        self.series.clone()
    }

    /// Adds a group of series that come and go ([`SeriesGroup`]).
    pub fn add_group(&mut self, g: SeriesGroup) {
        self.groups.push(g);
    }

    /// Every series now: those registered at start, then the groups', each name's series
    /// together (in the order its first series was registered). A [`Reading`] with nothing
    /// measured is among them; [`Registry::samples`] leaves it out.
    pub fn series(&self) -> Vec<Series> {
        let mut all = self.series.series();
        for g in &self.groups {
            all.extend(g.series());
        }
        let mut names: Vec<&'static str> = Vec::new();
        for s in &all {
            if !names.contains(&s.name) {
                names.push(s.name);
            }
        }
        all.sort_by_key(|s| names.iter().position(|n| *n == s.name));
        all
    }

    /// Every series that has a value now, with it: what every exporter reads. A [`Reading`]
    /// with nothing measured is left out, so "no data" is never a number.
    pub fn samples(&self) -> Vec<(Series, u64)> {
        self.series()
            .into_iter()
            .filter_map(|s| {
                let v = s.value.get()?;
                Some((s, v))
            })
            .collect()
    }

    /// Marks the server degraded for `why`: `/healthz` answers `degraded: ` and the reasons
    /// instead of `ok` (still 200: the service runs).
    pub fn degraded(&mut self, why: impl Into<String>) {
        self.degraded.push(why.into());
    }

    /// Adds a reason `/healthz` asks for each time ([`Health`]).
    pub fn add_health(&mut self, h: Health) {
        self.health.push(h);
    }

    /// Handles `POST path` with `a`.
    pub fn add_action(&mut self, path: &'static str, a: Action) {
        self.actions.push((path, a));
    }

    /// Sets what `POST /api/reload` does.
    pub fn set_reload(&mut self, r: Reload) {
        self.reload = Some(r);
    }

    /// The answer of `/healthz`.
    pub fn health(&self) -> String {
        let mut why = self.degraded.clone();
        why.extend(self.health.iter().filter_map(|h| h()));
        if why.is_empty() {
            "ok\n".to_owned()
        } else {
            format!("degraded: {}\n", why.join("; "))
        }
    }

    /// `POST /api/reload`: status, and the report as JSON.
    fn reload(&self, dry: bool) -> (&'static str, String) {
        use crate::reload::Outcome;
        let Some(r) = &self.reload else {
            return ("404 Not Found", "no reload\n".to_owned());
        };
        match r(dry) {
            Ok(rep) => (
                match rep.result {
                    Outcome::Applied | Outcome::Unchanged | Outcome::Planned => "200 OK",
                    Outcome::Started => "202 Accepted",
                    Outcome::Refused => "409 Conflict",
                    Outcome::Invalid => "422 Unprocessable Entity",
                    Outcome::Failed => "500 Internal Server Error",
                },
                format!("{}\n", rep.json()),
            ),
            Err(e) => (
                "503 Service Unavailable",
                format!("{}\n", serde_json::json!({ "error": e })),
            ),
        }
    }

    /// Adds a document to `/api/state` under `name`, made when it is asked for.
    pub fn add_doc(&mut self, name: &'static str, doc: Doc) {
        self.docs.push((name, doc));
    }

    /// Sets what `GET /api/config` answers: the plan, explained.
    pub fn set_config(&mut self, doc: Doc) {
        self.config = Some(doc);
    }

    /// Prometheus text exposition.
    pub fn prometheus(&self) -> String {
        let mut out = String::new();
        let mut typed: Vec<&str> = Vec::new();
        for (s, v) in &self.samples() {
            if !typed.contains(&s.name) {
                out.push_str(&format!("# TYPE {} {}\n", s.name, s.value.kind()));
                typed.push(s.name);
            }
            out.push_str(s.name);
            if !s.labels.is_empty() {
                out.push('{');
                for (i, (k, v)) in s.labels.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&format!(
                        "{k}=\"{}\"",
                        v.replace('\\', "\\\\").replace('"', "\\\"")
                    ));
                }
                out.push('}');
            }
            out.push_str(&format!(" {v}\n"));
        }
        out
    }

    /// JSON: an array of `{name, labels, value}`.
    pub fn json(&self) -> String {
        let v: Vec<serde_json::Value> = self
            .samples()
            .iter()
            .map(|(s, value)| {
                let labels: serde_json::Map<String, serde_json::Value> = s
                    .labels
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), serde_json::Value::String(v.clone())))
                    .collect();
                serde_json::json!({"name": s.name, "labels": labels, "value": value})
            })
            .collect();
        let mut doc = serde_json::Map::new();
        doc.insert("series".to_owned(), serde_json::Value::Array(v));
        for (name, d) in &self.docs {
            doc.insert((*name).to_owned(), d());
        }
        serde_json::Value::Object(doc).to_string()
    }
}

fn respond(mut s: TcpStream, reg: &Registry) {
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
    let mut buf = [0u8; 8192];
    let mut n = 0;
    while n < buf.len() {
        match s.read(&mut buf[n..]) {
            Ok(0) | Err(_) => break,
            Ok(k) => {
                n += k;
                if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
        }
    }
    let req = String::from_utf8_lossy(&buf[..n]);
    let mut parts = req.split_whitespace();
    let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let (status, ctype, body) = match (method, path) {
        ("GET", "/healthz") => ("200 OK", "text/plain", reg.health()),
        ("GET", "/api/metrics") => ("200 OK", "text/plain; version=0.0.4", reg.prometheus()),
        ("GET", "/api/state") => ("200 OK", "application/json", reg.json()),
        ("GET", "/api/config") => match &reg.config {
            Some(d) => ("200 OK", "application/json", d().to_string()),
            None => ("404 Not Found", "text/plain", "not found\n".to_owned()),
        },
        ("GET", _) => ("404 Not Found", "text/plain", "not found\n".to_owned()),
        ("POST", "/api/reload") => {
            let (status, body) = reg.reload(false);
            (status, "application/json", body)
        }
        ("POST", "/api/reload?dry_run=1") => {
            let (status, body) = reg.reload(true);
            (status, "application/json", body)
        }
        ("POST", p) => {
            let (p, query) = p.split_once('?').unwrap_or((p, ""));
            match reg.actions.iter().find(|(a, _)| *a == p) {
                Some((_, a)) => {
                    let (status, body) = a(query);
                    (status, "text/plain", body)
                }
                None => ("404 Not Found", "text/plain", "not found\n".to_owned()),
            }
        }
        _ => (
            "405 Method Not Allowed",
            "text/plain",
            "GET or POST\n".to_owned(),
        ),
    };
    let _ = write!(
        s,
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// Serves the registry on `addr` from a thread of its own until the process ends.
pub fn serve(addr: SocketAddr, reg: Arc<Registry>) -> std::io::Result<std::thread::JoinHandle<()>> {
    let l = TcpListener::bind(addr)?;
    tracing::info!(%addr, "control API");
    std::thread::Builder::new()
        .name("control".into())
        .spawn(move || {
            for s in l.incoming().flatten() {
                respond(s, &reg);
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prometheus_and_http() {
        let mut r = Registry::default();
        let plant = crate::config::load(crate::config::tests::EXAMPLE).unwrap();
        r.set_config(Arc::new(move || crate::config::explain::json(&plant)));
        let c = r.counter(
            "ts_packets_total",
            vec![("carrier", "1".into()), ("class", "null".into())],
        );
        c.add(5);
        r.gauge(
            "program_source",
            vec![("carrier", "1".into()), ("program", "2".into())],
        )
        .set(3);
        let text = r.prometheus();
        assert!(text.contains(
            "# TYPE ts_packets_total counter\nts_packets_total{carrier=\"1\",class=\"null\"} 5\n"
        ));
        assert!(text.contains("program_source{carrier=\"1\",program=\"2\"} 3"));
        let reg = Arc::new(r);
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let r2 = reg.clone();
        std::thread::spawn(move || {
            for s in l.incoming().flatten().take(3) {
                respond(s, &r2);
            }
        });
        for (path, want) in [
            ("/healthz", "ok"),
            ("/api/state", "\"value\":5"),
            ("/api/config", "\"carriers\""),
        ] {
            let mut s = TcpStream::connect(addr).unwrap();
            write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).unwrap();
            assert!(out.starts_with("HTTP/1.1 200"), "{out}");
            assert!(out.contains(want), "{out}");
        }
    }

    /// A reading with nothing measured is in no export: not in the Prometheus text, not in
    /// `/api/state`, not among the samples every exporter reads; once set (0 included) it
    /// is, and cleared it goes again.
    #[test]
    fn a_reading_with_nothing_measured_is_not_exported() {
        let mut r = Registry::default();
        let m = r.reading("margin_microseconds", vec![("program", "1".into())]);
        r.gauge("count", vec![]).set(0);
        assert_eq!(r.series().len(), 2);
        assert_eq!(r.samples().len(), 1);
        assert!(!r.prometheus().contains("margin_microseconds"));
        assert!(!r.json().contains("margin_microseconds"));
        assert!(r.prometheus().contains("count 0"));
        m.set(0);
        assert!(
            r.prometheus().contains(
                "# TYPE margin_microseconds gauge\nmargin_microseconds{program=\"1\"} 0\n"
            )
        );
        assert!(r.json().contains("\"margin_microseconds\""));
        m.clear();
        assert!(!r.prometheus().contains("margin_microseconds"));
        assert_eq!(r.samples().len(), 1);
    }

    /// `POST` reaches its action with the query string; health reasons that come and go are
    /// asked each time; a reload that is not set up is not found.
    #[test]
    fn posts_and_changing_health() {
        let mut r = Registry::default();
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let f = flag.clone();
        r.add_action(
            "/api/modulator/pause",
            Arc::new(move |q: &str| {
                f.store(true, std::sync::atomic::Ordering::Relaxed);
                ("200 OK", format!("got {q}\n"))
            }),
        );
        let g = flag.clone();
        r.add_health(Arc::new(move || {
            g.load(std::sync::atomic::Ordering::Relaxed)
                .then(|| "paused".to_owned())
        }));
        assert_eq!(r.health(), "ok\n");
        let reg = Arc::new(r);
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let r2 = reg.clone();
        std::thread::spawn(move || {
            for s in l.incoming().flatten().take(3) {
                respond(s, &r2);
            }
        });
        let ask = |req: &str| {
            let mut s = TcpStream::connect(addr).unwrap();
            write!(s, "{req} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).unwrap();
            out
        };
        let out = ask("POST /api/modulator/pause?minutes=5");
        assert!(
            out.starts_with("HTTP/1.1 200") && out.contains("got minutes=5"),
            "{out}"
        );
        assert_eq!(reg.health(), "degraded: paused\n");
        assert!(ask("POST /api/reload").starts_with("HTTP/1.1 404"));
        assert!(ask("POST /api/nothing").starts_with("HTTP/1.1 404"));
    }

    /// `/healthz` says why the server is degraded (an experiment is set).
    #[test]
    fn degraded_health() {
        let mut r = Registry::default();
        assert_eq!(r.health(), "ok\n");
        r.degraded("an experiment is set for e1");
        assert_eq!(r.health(), "degraded: an experiment is set for e1\n");
    }
}
