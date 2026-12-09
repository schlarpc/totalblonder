//! The control API (SPEC §13.1, §13.5): plain HTTP/1.1 on a configured address, the server's
//! one listener. Every route is in [`ROUTES`], which a test holds to the OpenAPI document
//! ([`OPENAPI`], `GET /api/openapi.json`, the reference of the API).
//!
//! **Who may ask** ([`Access`], [`needs_token`]): every route under `/api/` but `GET
//! /api/channels` and `GET /api/auth`, and every method but `GET` and `HEAD` on any path,
//! needs the API's token in `Authorization: Bearer <token>` (`crate::token`, compared in
//! constant time); without it, or with another, the answer is 401 `unauthorized` with
//! `WWW-Authenticate: Bearer`, and nothing says which part was wrong. Open, with no token:
//! `/`, the web UI's files, `/guide.xml`, `/healthz`, and viewing (`/api/channels`, the
//! streams, the player). `GET /api/auth` says where the token file is.
//!
//! - `GET /api/lineup[/{path}]` and `PUT`, `PATCH`, `POST`, `DELETE` under it: the lineup
//!   read and changed (SPEC §13.5; `crate::lineup`): a write is a reload made by the main
//!   thread, written to the lineup file when it is accepted
//! - `GET /api/openapi.json` → the OpenAPI document
//! - `GET /api/channels`, `GET /stream/{program}`, `GET /player/…` → viewing
//!   (SPEC §13.6, `crate::tuner`): one origin with the API and the web UI
//!
//! - `GET /healthz` → `ok`, or `degraded: ` and why (an experiment is set, the
//!   configuration file's last reload was refused or invalid, no decoder worker can be
//!   started: `ready::ReadyWorkers::health`)
//! - `GET /api/metrics` → Prometheus text (SPEC §11.3 names)
//! - `GET /api/config` → the plan the server runs, every default and derived value with why,
//!   secrets redacted (`config::explain`), and `reload`: its generation and the last
//!   reload's report
//! - `POST /api/reload` → reloads the configuration file, as `SIGHUP` does (SPEC §13.4), and
//!   answers with the report: 200 applied or unchanged, 202 started (the server makes it in
//!   several steps, or waits before one: `GET /api/config` says how it goes on and how it
//!   ended), 409 refused (a key needs a restart), 422 invalid, 500 failed; `POST
//!   /api/reload?dry_run=1` (or `true`) → the same checks and report (result `planned` when
//!   it would apply), the modulator writes it implies, nothing applied
//!
//! A query is checked against its route's parameters ([`Route::query`], [`Query`]): a key
//! the route does not take, given twice, or with a value it does not have is 400
//! `bad_query`, never ignored.
//! - `POST /api/modulator/pause?minutes=N` (30 when not given, at most a day) and
//!   `POST /api/modulator/resume` → the modulator's supervisor stops polling and writing for
//!   that long, so a person can use the box's web UI, or goes on (SPEC §10.1); `/healthz` says
//!   degraded while it is paused
//! - `POST /api/modulator/writes/resume` → the supervisor's writes, halted by a write the
//!   box did not take (SPEC §10.2 guard 5), go on: the reconcile is tried again at once,
//!   within the write limits. Not the pause's resume, which leaves a halt standing. Why
//!   they halted is in `GET /api/state` (`modulator_writes`), and `/healthz` says degraded
//! - `POST /api/gpu/calibrate` → times the transform kernel's thread blocks on the card now,
//!   beside the running encoder, and keeps the choice in the state file for the next start
//!   (SPEC §5.6). **It disturbs the output while it runs** (on the plant: muxes skipping about
//!   190 slots per carrier); its answer begins with that warning. Off the air instead:
//!   `totalblonder --calibrate` with the server stopped. 409 while a timing runs
//! - `GET /api/state` → one JSON object: `series`, the same values as an array of
//!   `{name, labels, value}`, and one member per document a part of the server adds
//!   ([`Registry::add_doc`]; `passthrough`). (Until 2026-11-30 the whole answer was that array.)
//!
//! Served by [`crate::http`] (hyper, on a tokio runtime of its own; SPEC §13.1 has its
//! limits): each request is handed to [`handle`] on a thread of that runtime's, so the
//! handlers stay synchronous. Nothing they read can affect the stream: atomics, snapshots,
//! the registry. A reload is carried out by the server's main thread; the handler waits for
//! its report.
//!
//! The listener itself changes by a reload (`[control]`, SPEC §13.4, class *beside*;
//! [`Api`]): a new listener is bound and served first, then the old one is retired. A
//! connection of the old one that is answering a request finishes it (the reload's own, when
//! it came through the API) before it closes, so the reload that moves the API gets its
//! answer on the connection it was asked on.
//!
//! `totalblonder --reload` must reach the server whatever `[control]` says in the file on
//! disk, which may name an address the server does not have yet, or turn the API off. It
//! asks through the **reload socket** ([`ReloadSocket`]): a Unix socket in the abstract
//! namespace whose name is made from the configuration file's path, which the server and
//! `--reload` both know. It takes one word: `reload` or `dry-run`, answered with the status
//! and the report `POST /api/reload` gives, or `config`, answered as `GET /api/config` is
//! (`--reload` follows a reload in steps by it, also across a move of the control API). Who
//! may ask is [`may_ask`]: the server's own user and root, who can read the API's token file
//! and send the server `SIGHUP` anyway; nobody else, whether or not the API is served (the
//! socket takes no token, so it must not answer anyone the API would refuse).

use std::io::{BufRead, Read, Write};
use std::net::SocketAddr;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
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
    /// Other `POST` requests, by route ([`Registry::add_action`]).
    actions: Vec<(&'static str, Action)>,
    /// Writes under `/api/lineup` ([`Registry::set_lineup_write`]).
    lineup_write: Option<LineupWrite>,
    /// Other `GET` requests, by path, with their content type ([`Registry::add_page`]).
    pages: Vec<(&'static str, &'static str, Page)>,
    /// The lineup the server runs (SPEC §13.5), as its TOML file.
    lineup: Option<crate::reload::SharedLineup>,
    /// The reloads' status: the last ones kept by id (`GET /api/reloads`).
    status: Option<crate::reload::SharedStatus>,
    /// The alarms and the event log (`/api/alarms`, `/api/events`, SPEC §13.7).
    operator: Option<crate::alarms::Operator>,
    /// The live document as the watcher last made it (`GET /api/live`).
    live: Option<crate::watch::Live>,
    /// The modulator's supervisor as it last saw the box (`GET /api/modulator`).
    modulator: Option<crate::device::view::ModulatorView>,
    /// The web UI's files and the API's token, which a reload changes in place.
    doors: Doors,
    /// Viewing (SPEC §13.6): `/api/channels`, the streams, the player.
    viewing: Option<Arc<crate::tuner::Tuner>>,
}

/// What a reload changes of the control API in place (SPEC §13.4, class *beside*): the web
/// UI's directory (`[control] ui_dir`) and the API's token (`[control] token_file`). A
/// request reads them as they are when it is answered.
#[derive(Clone, Default)]
pub struct Doors {
    /// The web UI's files (`/ui/`, SPEC §13.8; none: `/ui/` answers 404).
    ui: Arc<std::sync::RwLock<Option<std::path::PathBuf>>>,
    /// The API's token and its file; none set: every route that needs the token is
    /// refused (401).
    auth: Arc<std::sync::RwLock<Option<Auth>>>,
}

impl Doors {
    fn ui(&self) -> Option<std::path::PathBuf> {
        self.ui.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn auth(&self) -> Option<Auth> {
        self.auth.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The reload's two steps (SPEC §13.4): the new token file is read, or the token made
    /// there, now (what can fail: the reload fails with nothing changed); the commit puts
    /// the new directory and token in use. `ui`: the UI's new directory, if it changes;
    /// `token`: the new token file, if it changes.
    pub fn prepare(
        &self,
        ui: Option<Option<std::path::PathBuf>>,
        token: Option<std::path::PathBuf>,
    ) -> Result<crate::reload::beside::Commit, String> {
        let auth = match token {
            Some(file) => Some(Auth {
                token: crate::token::load_or_make(&file)
                    .map_err(|e| format!("[control] token_file: {e}"))?,
                file,
            }),
            None => None,
        };
        let doors = self.clone();
        Ok(Box::new(move || {
            if let Some(dir) = ui {
                tracing::info!(
                    dir = dir.as_ref().map(|d| d.display().to_string()),
                    "control API: the web UI's directory, from a reload"
                );
                *doors.ui.write().unwrap_or_else(|e| e.into_inner()) = dir;
            }
            if let Some(a) = auth {
                tracing::info!(
                    file = %a.file.display(),
                    "control API: the token is the token file's, from a reload"
                );
                *doors.auth.write().unwrap_or_else(|e| e.into_inner()) = Some(a);
            }
        }))
    }
}

/// The API's token, and the file it was read from (`GET /api/auth` names it).
#[derive(Debug, Clone)]
pub struct Auth {
    /// The token.
    pub token: crate::token::Token,
    /// Its file (`[control] token_file`).
    pub file: std::path::PathBuf,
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

/// What a `POST` request's handler is given: the query string, and the path's `{id}` where
/// its route has one.
#[derive(Debug, Clone, Copy)]
pub struct Call<'a> {
    /// The query string (after `?`), or empty.
    pub query: &'a str,
    /// The path's `{id}` (`/api/program/{id}/source`).
    pub id: Option<&'a str>,
}

/// A `POST` request's handler: given the call, the status line and the body.
pub type Action = Arc<dyn Fn(&Call<'_>) -> (&'static str, String) + Send + Sync>;

/// A write under `/api/lineup` (SPEC §13.5.3), carried out by the server's main thread: its
/// answer, or why none came.
pub type LineupWrite =
    Arc<dyn Fn(crate::lineup::Request) -> Result<crate::lineup::Answer, String> + Send + Sync>;

/// Who may take a route (SPEC §13.1): every route says, so none is added without a choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Anyone who reaches the listener: the web UI's files, the guide, `/healthz`, viewing,
    /// and where the token is.
    Open,
    /// Only a request with the API's token (`Authorization: Bearer <token>`).
    Token,
}

const OPEN: Access = Access::Open;
const TOKEN: Access = Access::Token;

/// One route of the control API: who may take it, a method and a path template, whose
/// `{path}` is one or more segments and any other `{name}` (`{id}`, `{carrier}`) one, and the
/// query parameters it takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Route {
    /// Who may take it.
    pub access: Access,
    /// The method.
    pub method: &'static str,
    /// The path template.
    pub path: &'static str,
    /// The query parameters it takes; any other is refused (400 `bad_query`), never ignored.
    pub query: &'static [Param],
}

/// A query parameter of a route: its name and the values it takes (empty: the handler
/// checks the value).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Param {
    /// Its name.
    pub name: &'static str,
    /// The values it takes.
    pub values: &'static [&'static str],
}

const fn route(access: Access, method: &'static str, path: &'static str) -> Route {
    Route {
        access,
        method,
        path,
        query: &[],
    }
}

const fn route_q(
    access: Access,
    method: &'static str,
    path: &'static str,
    query: &'static [Param],
) -> Route {
    Route {
        access,
        method,
        path,
        query,
    }
}

/// `?dry_run=`: `1` or `true` plans only, `0` or `false` (or no `dry_run`) applies.
const DRY_RUN: Param = Param {
    name: "dry_run",
    values: &["1", "true", "0", "false"],
};
const WRITE: &[Param] = &[DRY_RUN];
/// `?format=json`: the one format of a JSON resource (the lineup file as TOML is
/// `GET /api/lineup.toml`).
const FORMAT_JSON: &[Param] = &[Param {
    name: "format",
    values: &["json"],
}];

/// Every route the control API serves, and nothing else: the dispatch goes through this
/// table, a handler registered for a path not in it is refused ([`Registry::add_action`]),
/// and a test holds it to the OpenAPI document's operations (SPEC §13.5.6).
pub const ROUTES: &[Route] = &[
    route(OPEN, "GET", "/healthz"),
    route(TOKEN, "GET", "/api/metrics"),
    route(TOKEN, "GET", "/api/state"),
    route(TOKEN, "GET", "/api/config"),
    route(TOKEN, "GET", "/api/openapi.json"),
    // where the token is (SPEC §13.1): the web UI asks it to say so when it signs in
    route(OPEN, "GET", "/api/auth"),
    route_q(TOKEN, "POST", "/api/reload", WRITE),
    // an RTMP or SRT input: where a producer sends, with the key the server made
    // (`crate::secrets`), and a new key
    route(TOKEN, "GET", "/api/inputs/{id}/publish"),
    route(TOKEN, "POST", "/api/inputs/{id}/key"),
    route(TOKEN, "GET", "/api/reloads"),
    route(TOKEN, "GET", "/api/reloads/{id}"),
    route_q(
        TOKEN,
        "POST",
        "/api/program/{id}/source",
        &[Param {
            name: "force",
            values: &["standby", "slate", "auto"],
        }],
    ),
    route_q(
        TOKEN,
        "POST",
        "/api/modulator/pause",
        &[Param {
            name: "minutes",
            values: &[],
        }],
    ),
    route(TOKEN, "POST", "/api/modulator/resume"),
    route(TOKEN, "POST", "/api/modulator/writes/resume"),
    route(TOKEN, "POST", "/api/gpu/calibrate"),
    // the operator's view (SPEC §13.7)
    route(TOKEN, "GET", "/api/live"),
    route(TOKEN, "GET", "/api/alarms"),
    route(TOKEN, "GET", "/api/modulator"),
    route_q(
        TOKEN,
        "POST",
        "/api/alarms/ack",
        &[Param {
            name: "through",
            values: &[],
        }],
    ),
    route_q(
        TOKEN,
        "POST",
        "/api/alarms/{key}/ack",
        &[Param {
            name: "seq",
            values: &[],
        }],
    ),
    route_q(
        TOKEN,
        "GET",
        "/api/events",
        &[Param {
            name: "since",
            values: &[],
        }],
    ),
    route(OPEN, "GET", "/guide.xml"),
    // the web UI (SPEC §13.8): its files, and `/` sent to it
    route(OPEN, "GET", "/"),
    route(OPEN, "GET", "/ui"),
    route(OPEN, "GET", "/ui/"),
    route(OPEN, "GET", "/ui/{path}"),
    route_q(TOKEN, "GET", "/api/lineup", FORMAT_JSON),
    route(TOKEN, "GET", "/api/lineup.toml"),
    route_q(TOKEN, "PUT", "/api/lineup", WRITE),
    route_q(TOKEN, "PATCH", "/api/lineup", WRITE),
    // the carriers and their programs, typed (for a client generated from the document);
    // the same resources as their key paths under `{path}`
    route_q(TOKEN, "GET", "/api/lineup/carrier", FORMAT_JSON),
    route_q(TOKEN, "POST", "/api/lineup/carrier", WRITE),
    route_q(TOKEN, "GET", "/api/lineup/carrier/{carrier}", FORMAT_JSON),
    route_q(TOKEN, "PUT", "/api/lineup/carrier/{carrier}", WRITE),
    route_q(TOKEN, "PATCH", "/api/lineup/carrier/{carrier}", WRITE),
    route_q(TOKEN, "DELETE", "/api/lineup/carrier/{carrier}", WRITE),
    route_q(
        TOKEN,
        "GET",
        "/api/lineup/carrier/{carrier}/program",
        FORMAT_JSON,
    ),
    route_q(
        TOKEN,
        "POST",
        "/api/lineup/carrier/{carrier}/program",
        WRITE,
    ),
    route_q(
        TOKEN,
        "GET",
        "/api/lineup/carrier/{carrier}/program/{program}",
        FORMAT_JSON,
    ),
    route_q(
        TOKEN,
        "PUT",
        "/api/lineup/carrier/{carrier}/program/{program}",
        WRITE,
    ),
    route_q(
        TOKEN,
        "PATCH",
        "/api/lineup/carrier/{carrier}/program/{program}",
        WRITE,
    ),
    route_q(
        TOKEN,
        "DELETE",
        "/api/lineup/carrier/{carrier}/program/{program}",
        WRITE,
    ),
    route_q(
        TOKEN,
        "GET",
        "/api/lineup/{path}",
        &[
            Param {
                name: "format",
                values: &["json"],
            },
            Param {
                name: "resolved",
                values: &["1", "true", "0", "false"],
            },
        ],
    ),
    // viewing (SPEC §13.6): the programs on the air, a program's stream, the player's files
    route(OPEN, "GET", "/api/channels"),
    route(OPEN, "GET", "/stream/{program}"),
    route(OPEN, "GET", "/player"),
    route(OPEN, "GET", "/player/"),
    route(OPEN, "GET", "/player/{path}"),
    route_q(TOKEN, "PUT", "/api/lineup/{path}", WRITE),
    route_q(TOKEN, "PATCH", "/api/lineup/{path}", WRITE),
    route_q(TOKEN, "POST", "/api/lineup/{path}", WRITE),
    route_q(TOKEN, "DELETE", "/api/lineup/{path}", WRITE),
];

/// The `POST` actions that answer in JSON (the others answer text).
const JSON_ACTIONS: &[&str] = &["/api/program/{id}/source"];

/// Routes outside `/api` whose query is not looked at: a monitor or a DVR may add one to
/// defeat a cache, and nothing they answer changes anything.
const QUERY_IGNORED: &[&str] = &[
    "/healthz",
    "/guide.xml",
    "/",
    "/ui",
    "/ui/",
    "/ui/{path}",
    "/player",
    "/player/",
    "/player/{path}",
];

/// A request's query, checked against its route's parameters ([`Route::query`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Query(Vec<(String, String)>);

impl Query {
    /// The value of `name`, if given.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// `?dry_run=1` or `true` was given.
    pub fn dry_run(&self) -> bool {
        matches!(self.get("dry_run"), Some("1" | "true"))
    }

    /// The query of `route` in `raw` (after `?`): every key a parameter of the route, once,
    /// with one of its values. `Err`: the 400 to answer, which names what the route takes.
    fn parse(route: &Route, raw: &str) -> Result<Query, HttpAnswer> {
        let mut got: Vec<(String, String)> = Vec::new();
        if QUERY_IGNORED.contains(&route.path) {
            return Ok(Query(got));
        }
        let takes = || {
            if route.query.is_empty() {
                format!("{} {} takes no query", route.method, route.path)
            } else {
                let each: Vec<String> = route
                    .query
                    .iter()
                    .map(|p| {
                        if p.values.is_empty() {
                            format!("{}=…", p.name)
                        } else {
                            format!("{}={}", p.name, p.values.join("|"))
                        }
                    })
                    .collect();
                format!("{} {} takes {}", route.method, route.path, each.join(", "))
            }
        };
        let bad = |what: String| {
            json_error(
                "400 Bad Request",
                "bad_query",
                &format!("{what}: {}", takes()),
            )
        };
        for kv in raw.split('&').filter(|kv| !kv.is_empty()) {
            let (k, v) = match kv.split_once('=') {
                Some((k, v)) => (decode(k), decode(v)),
                None => (decode(kv), String::new()),
            };
            let Some(p) = route.query.iter().find(|p| p.name == k) else {
                return Err(bad(format!("?{kv}: no parameter {k:?}")));
            };
            if got.iter().any(|(g, _)| *g == k) {
                return Err(bad(format!("?{raw}: {k} given twice")));
            }
            if !p.values.is_empty() && !p.values.contains(&v.as_str()) {
                let hint = if k == "format" && v == "toml" {
                    " (TOML: GET /api/lineup.toml)"
                } else {
                    ""
                };
                return Err(bad(format!("?{kv}: {k} is not {v:?}{hint}")));
            }
            got.push((k, v));
        }
        Ok(Query(got))
    }
}

/// The OpenAPI document of the control API (SPEC §13.5.6), as served.
pub const OPENAPI: &str = include_str!("../openapi.json");

/// The segments a path template matches in `path`: `Some` with the `{id}` or `{path}`
/// segments, `None` when it does not match.
fn matches(template: &str, path: &str) -> Option<Vec<String>> {
    let t: Vec<&str> = template.split('/').collect();
    let p: Vec<&str> = path.split('/').collect();
    let mut got = Vec::new();
    for (k, seg) in t.iter().enumerate() {
        match *seg {
            "{path}" => {
                let rest = p.get(k..)?;
                // (sent as one segment, its slashes encoded, as a generated client expands
                // `{path}` (RFC 6570 simple expansion): `%2F` separates. With its slashes
                // plain, each segment is decoded alone, so `a%2Fb` is one id)
                let rest: Vec<&str> = match rest {
                    [one] if one.contains("%2F") || one.contains("%2f") => {
                        one.split("%2F").flat_map(|s| s.split("%2f")).collect()
                    }
                    _ => rest.to_vec(),
                };
                if rest.is_empty() || rest.iter().any(|s| s.is_empty()) {
                    return None;
                }
                got.extend(rest.iter().map(|s| decode(s)));
                return Some(got);
            }
            ph if ph.starts_with('{') && ph.ends_with('}') => {
                let s = p.get(k).filter(|s| !s.is_empty())?;
                got.push(decode(s));
            }
            lit => {
                if p.get(k) != Some(&lit) {
                    return None;
                }
            }
        }
    }
    (t.len() == p.len()).then_some(got)
}

/// A path segment with its `%XX` escapes decoded.
fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        match (
            b[i],
            b.get(i + 1).copied().and_then(hex),
            b.get(i + 2).copied().and_then(hex),
        ) {
            (b'%', Some(h), Some(l)) => {
                out.push((h * 16 + l) as u8);
                i += 3;
            }
            (c, _, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The route of `method` and `path`, with its segments; or, when only the method is wrong,
/// the methods its path takes. The first route of [`ROUTES`] that matches is taken (a typed
/// route of the lineup before `{path}`); a route under `/api/lineup/` gives the whole key path
/// as its segments.
fn find_route(method: &str, path: &str) -> Result<(Route, Vec<String>), Vec<&'static str>> {
    let mut allow = Vec::new();
    for r in ROUTES {
        if let Some(segs) = matches(r.path, path) {
            if r.method == method {
                let segs = if r.path.starts_with("/api/lineup/") {
                    matches("/api/lineup/{path}", path).unwrap_or(segs)
                } else {
                    segs
                };
                return Ok((*r, segs));
            }
            if !allow.contains(&r.method) {
                allow.push(r.method);
            }
        }
    }
    Err(allow)
}

/// The template of the route `method path` takes, if any (the tests check each answer against
/// the document's operation of it).
pub fn route_of(method: &str, path: &str) -> Option<&'static str> {
    find_route(method, path).ok().map(|(r, _)| r.path)
}

/// A reason `/healthz` may give, asked each time: `Some(why)` while degraded.
pub type Health = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// A reload, carried out when `POST /api/reload` asks: its report, or why none came.
/// The argument is true for a dry run (`?dry_run=1` or `true`): nothing is applied.
pub type Reload = Arc<dyn Fn(bool) -> Result<crate::reload::Report, String> + Send + Sync>;

/// A page served by `GET` at a path of its own, made when it is asked for: its body, or
/// `None` while there is nothing to serve yet (answered 503).
pub type Page = Arc<dyn Fn() -> Option<String> + Send + Sync>;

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

    /// Handles `POST path` with `a`. `path` is a route's template ([`ROUTES`]); a path that
    /// is not one is refused, with an error in the log (and a panic in a debug build): the
    /// API serves no route its OpenAPI document does not have.
    pub fn add_action(&mut self, path: &'static str, a: Action) {
        if !ROUTES.iter().any(|r| r.method == "POST" && r.path == path) {
            tracing::error!(
                path,
                "control API: no such route; the handler is not served"
            );
            debug_assert!(false, "POST {path} is not in control::ROUTES");
            return;
        }
        self.actions.push((path, a));
    }

    /// Sets what a write under `/api/lineup` does (SPEC §13.5.3).
    pub fn set_lineup_write(&mut self, w: LineupWrite) {
        self.lineup_write = Some(w);
    }

    /// Sets what `POST /api/reload` does.
    pub fn set_reload(&mut self, r: Reload) {
        self.reload = Some(r);
    }

    /// Sets the alarms and the event log (`/api/alarms`, `/api/events`).
    pub fn set_operator(&mut self, op: crate::alarms::Operator) {
        self.operator = Some(op);
    }

    /// Serves the web UI's files from `dir` under `/ui/` (`None`: `/ui/` answers 404).
    pub fn set_ui(&mut self, dir: Option<std::path::PathBuf>) {
        *self.doors.ui.write().unwrap_or_else(|e| e.into_inner()) = dir;
    }

    /// What a reload changes in place: the UI's directory and the token.
    pub fn doors(&self) -> Doors {
        self.doors.clone()
    }

    /// Sets viewing: `/api/channels`, the streams and the player (none set: `/api/channels`
    /// lists nothing, the rest answer 404).
    pub fn set_viewing(&mut self, t: Arc<crate::tuner::Tuner>) {
        self.viewing = Some(t);
    }

    /// Sets the API's token and the file it was read from: the routes that need it take a
    /// request that gives it ([`needs_token`]).
    pub fn set_auth(&mut self, auth: Auth) {
        *self.doors.auth.write().unwrap_or_else(|e| e.into_inner()) = Some(auth);
    }

    /// Sets the modulator's view (`GET /api/modulator`).
    pub fn set_modulator(&mut self, view: crate::device::view::ModulatorView) {
        self.modulator = Some(view);
    }

    /// Sets the live document's slot (`GET /api/live`).
    pub fn set_live(&mut self, live: crate::watch::Live) {
        self.live = Some(live);
    }

    /// Sets the reloads' status, which `GET /api/reloads` reads.
    pub fn set_status(&mut self, s: crate::reload::SharedStatus) {
        self.status = Some(s);
    }

    /// Why the server is degraded now, each reason apart (none: `/healthz` answers `ok`).
    pub fn health_reasons(&self) -> Vec<String> {
        let mut why = self.degraded.clone();
        why.extend(self.health.iter().filter_map(|h| h()));
        why
    }

    /// The answer of `/healthz`.
    pub fn health(&self) -> String {
        let why = self.health_reasons();
        if why.is_empty() {
            "ok\n".to_owned()
        } else {
            format!("degraded: {}\n", why.join("; "))
        }
    }

    /// `POST /api/reload`: status, and the report as JSON.
    pub(crate) fn reload(&self, dry: bool) -> (&'static str, String) {
        use crate::reload::Outcome;
        let Some(r) = &self.reload else {
            return (
                "404 Not Found",
                format!(
                    "{}\n",
                    serde_json::json!({ "error": {
                        "code": "not_found",
                        "message": "this server was not started from a configuration file: no reload",
                    } })
                ),
            );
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
                format!(
                    "{}\n",
                    serde_json::json!({ "error": { "code": "busy", "message": e } })
                ),
            ),
        }
    }

    /// The joined configuration the server runs (`config::source::join`), and the store of the
    /// keys it made for it (`crate::secrets`), or why there is none.
    fn running_keys(&self) -> Result<(String, std::path::PathBuf), HttpAnswer> {
        let now = self
            .lineup
            .as_ref()
            .map(|l| l.lock().unwrap_or_else(|e| e.into_inner()).clone())
            .unwrap_or_default();
        let joined = match &now.file {
            Some(f) => {
                crate::config::source::join(&now.host, Some((f, &now.text))).map_err(|e| {
                    json_error(
                        "500 Internal Server Error",
                        "lineup_unreadable",
                        &e.to_string(),
                    )
                })?
            }
            None => now.host.clone(),
        };
        match crate::secrets::store_of(&joined) {
            Some(p) => Ok((joined, p)),
            None => Err(json_error(
                "409 Conflict",
                "no_lineup_file",
                "single-file mode: keys are in the host file's [input_secrets]",
            )),
        }
    }

    /// `GET /api/inputs/{id}/publish`: where a producer sends RTMP or SRT input `id`'s stream,
    /// and its key when the server made it (one the host file gives is not said).
    fn publish_of(&self, id: &str) -> HttpAnswer {
        let Some(cfg) = self.config.as_ref().map(|d| d()) else {
            return json_error("404 Not Found", "not_found", "this server runs no plan");
        };
        let input = cfg["inputs"]
            .as_array()
            .and_then(|l| l.iter().find(|i| i["id"] == id))
            .cloned();
        let Some(i) = input.filter(|i| matches!(i["kind"].as_str(), Some("rtmp" | "srt"))) else {
            // (an input not applied yet whose key a check made, `crate::secrets`: the review
            // before Apply says where to send, so the sender can be set up first)
            let pending = self
                .running_keys()
                .ok()
                .and_then(|(_, p)| crate::secrets::read_pending(&p).ok())
                .and_then(|k| k.get(id).cloned());
            if let Some(p) = pending {
                let port = cfg["listen"][p.kind.as_str()]
                    .as_str()
                    .and_then(|b| b.parse::<std::net::SocketAddr>().ok())
                    .map(|a| a.port());
                return answer(
                    "200 OK",
                    "application/json",
                    format!(
                        "{}\n",
                        serde_json::json!({
                            "id": id,
                            "kind": p.kind,
                            "port": port,
                            "app": null,
                            "stream_id": if p.kind == "srt" { serde_json::json!(id) } else { serde_json::Value::Null },
                            "key": p.key,
                            "key_from": "server",
                        })
                    ),
                );
            }
            return json_error(
                "404 Not Found",
                "not_found",
                &format!("no RTMP or SRT input {id:?}"),
            );
        };
        let kind = i["kind"].as_str().unwrap_or_default();
        let port = i["bind"]
            .as_str()
            .and_then(|b| b.parse::<std::net::SocketAddr>().ok())
            .map(|a| a.port());
        let made = self
            .running_keys()
            .ok()
            .and_then(|(_, p)| crate::secrets::read(&p).ok())
            .and_then(|k| k.get(id).cloned());
        let key_from = match (&made, kind, i["passphrase"].as_bool()) {
            (Some(_), _, _) => "server",
            (None, "srt", Some(false)) => "none",
            _ => "host",
        };
        answer(
            "200 OK",
            "application/json",
            format!(
                "{}\n",
                serde_json::json!({
                    "id": id,
                    "kind": kind,
                    "port": port,
                    "app": i["app"],
                    "stream_id": if kind == "srt" { serde_json::json!(id) } else { serde_json::Value::Null },
                    "key": made,
                    "key_from": key_from,
                })
            ),
        )
    }

    /// `POST /api/inputs/{id}/key`: a new key for input `id` in the server's store (the old one
    /// is refused once the reload that follows has run). The store's path and its keys before.
    fn new_key(
        &self,
        id: &str,
    ) -> Result<
        (
            std::path::PathBuf,
            std::collections::BTreeMap<String, String>,
        ),
        HttpAnswer,
    > {
        let (_, path) = self.running_keys()?;
        let mut keys = crate::secrets::read(&path)
            .map_err(|e| json_error("500 Internal Server Error", "lineup_not_written", &e))?;
        let old = keys.clone();
        if !keys.contains_key(id) {
            return Err(json_error(
                "409 Conflict",
                "host_key",
                &format!(
                    "input {id:?}: its key is in the host file's [input_secrets], or it is not \
                     an RTMP or SRT input"
                ),
            ));
        }
        let k = crate::secrets::new_key()
            .map_err(|e| json_error("500 Internal Server Error", "lineup_not_written", &e))?;
        keys.insert(id.to_owned(), k);
        crate::secrets::write(&path, &keys)
            .map_err(|e| json_error("500 Internal Server Error", "lineup_not_written", &e))?;
        Ok((path, old))
    }

    /// Adds a document to `/api/state` under `name`, made when it is asked for.
    pub fn add_doc(&mut self, name: &'static str, doc: Doc) {
        self.docs.push((name, doc));
    }

    /// Serves `page` at `GET path` (a query is not part of the path) as `content_type`. As
    /// [`Registry::add_action`], `path` must be a route of [`ROUTES`].
    pub fn add_page(&mut self, path: &'static str, content_type: &'static str, page: Page) {
        if !ROUTES.iter().any(|r| r.method == "GET" && r.path == path) {
            tracing::error!(path, "control API: no such route; the page is not served");
            debug_assert!(false, "GET {path} is not in control::ROUTES");
            return;
        }
        self.pages.push((path, content_type, page));
    }

    /// Sets the lineup the server runs (SPEC §13.5): what `--lineup` and the API read.
    pub fn set_lineup(&mut self, l: crate::reload::SharedLineup) {
        self.lineup = Some(l);
    }

    /// The lineup the server runs, as its TOML file (`None`: none set).
    pub fn lineup_text(&self) -> Option<String> {
        let l = self.lineup.as_ref()?;
        Some(l.lock().unwrap_or_else(|e| e.into_inner()).text.clone())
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

/// A request as the control API reads it.
#[derive(Debug, Clone, Default)]
pub struct HttpRequest {
    /// The method.
    pub method: String,
    /// The path, without the query.
    pub path: String,
    /// The query string, or empty.
    pub query: String,
    /// The headers, names lower-case.
    pub headers: Vec<(String, String)>,
    /// The body.
    pub body: Vec<u8>,
}

impl HttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

/// An answer: status line, content type, extra headers, body.
#[derive(Debug)]
pub struct HttpAnswer {
    /// `200 OK`, ….
    pub status: &'static str,
    /// The body's type.
    pub content_type: &'static str,
    /// More headers (`ETag`, `Allow`).
    pub headers: Vec<(&'static str, String)>,
    /// The body.
    pub body: String,
    /// A body that is not text, sent in place of `body` ([`Payload`]).
    pub other: Option<Box<Payload>>,
}

/// A body that is not text.
pub enum Payload {
    /// Bytes (a player's file).
    Bytes(Vec<u8>),
    /// A viewer's stream, chunked, until it ends (`crate::tuner::pump`).
    Stream(crate::tuner::Watching),
    /// A stream's head (its HEAD): no body, and no viewer taken.
    StreamHead,
}

impl std::fmt::Debug for Payload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Payload::Bytes(b) => write!(f, "Bytes({})", b.len()),
            Payload::Stream(_) => f.write_str("Stream"),
            Payload::StreamHead => f.write_str("StreamHead"),
        }
    }
}

pub(crate) fn answer(status: &'static str, content_type: &'static str, body: String) -> HttpAnswer {
    HttpAnswer {
        status,
        content_type,
        headers: Vec::new(),
        body,
        other: None,
    }
}

/// An error answer of the API's JSON form, `{"error": {"code", "message"}}`.
pub(crate) fn json_error(status: &'static str, code: &str, message: &str) -> HttpAnswer {
    answer(
        status,
        "application/json",
        format!(
            "{}\n",
            serde_json::json!({ "error": { "code": code, "message": message } })
        ),
    )
}

/// The answer to `req` (the dispatch: [`ROUTES`] and the registry's handlers).
pub fn handle(reg: &Registry, req: &HttpRequest) -> HttpAnswer {
    // (HEAD is a GET route's head: its body is not sent, `respond`)
    let method = if req.method == "HEAD" {
        "GET"
    } else {
        req.method.as_str()
    };
    if let Some(why) = cross_origin(req) {
        return json_error("403 Forbidden", "cross_origin", &why);
    }
    if needs_token(method, &req.path) && !authorized(reg, req) {
        return unauthorized();
    }
    let mut a = dispatch(reg, req, method);
    // a GET of the lineup, the state or the plan: its ETag, and 304 for `If-None-Match`
    // (RFC 9110 §13.1.2)
    if method == "GET"
        && a.status == "200 OK"
        && (req.path == "/api/lineup"
            || req.path == "/api/lineup.toml"
            || req.path.starts_with("/api/lineup/")
            || req.path == "/api/state"
            || req.path == "/api/config"
            || req.path == "/api/live"
            || req.path == "/api/alarms"
            || req.path == "/api/modulator")
    {
        let tag = match a.headers.iter().find(|(n, _)| *n == "ETag") {
            Some((_, t)) => t.clone(),
            None => {
                let t = crate::config::source::etag(&a.body);
                a.headers.push(("ETag", t.clone()));
                t
            }
        };
        if req
            .header("if-none-match")
            .is_some_and(|m| m.trim() == "*" || tag_matches(m, &tag))
        {
            a.status = "304 Not Modified";
            a.body.clear();
        }
    }
    a
}

/// Whether a request of `method` (a HEAD as its GET) for `path` needs the API's token (SPEC
/// §13.1): its route's [`Access`]; for a request that is no route, every method but GET, and
/// every path under `/api/`, so that what is not open says nothing (not even 404 or 405)
/// without the token.
pub fn needs_token(method: &str, path: &str) -> bool {
    match find_route(method, path) {
        Ok((r, _)) => r.access == Access::Token,
        Err(_) => method != "GET" || path == "/api" || path.starts_with("/api/"),
    }
}

/// Whether `req` gives the API's token: one `Authorization` field, scheme `Bearer` (in any
/// case, RFC 9110 §11.1), and the token, compared in constant time. With no token set,
/// nothing does.
fn authorized(reg: &Registry, req: &HttpRequest) -> bool {
    let Some(auth) = reg.doors.auth() else {
        return false;
    };
    let mut given = req.headers.iter().filter(|(n, _)| n == "authorization");
    let (Some((_, v)), None) = (given.next(), given.next()) else {
        return false;
    };
    let Some((scheme, credentials)) = v.trim().split_once(' ') else {
        return false;
    };
    scheme.eq_ignore_ascii_case("bearer") && auth.token.matches(credentials.trim().as_bytes())
}

/// The answer to a request that needs the token and did not give it, or gave another: the
/// same whichever part was wrong (RFC 6750 §3: no `error` attribute for a request with no
/// token, and none here for one with a wrong token either, so that nothing tells a guess
/// from no try).
fn unauthorized() -> HttpAnswer {
    let mut a = json_error(
        "401 Unauthorized",
        "unauthorized",
        "send Authorization: Bearer <token>, the token in [control] token_file",
    );
    a.headers.push(("WWW-Authenticate", "Bearer".to_owned()));
    a
}

/// Why a request that changes something is refused as coming from another origin, if it is:
/// a browser says where a request comes from (`Sec-Fetch-Site`, Fetch Metadata; `Origin`,
/// RFC 6454), and a page of another site may send a `POST` with no preflight. The API's token
/// is in no field a browser adds by itself, so such a request is refused anyway; this check is
/// kept beside it (SPEC §13.1). Refused: `Sec-Fetch-Site` `cross-site` or `same-site`, or an
/// `Origin` that is not `http://` or `https://` and this request's `Host` (`null` included):
/// `https://` is the UI served through a TLS reverse proxy that passes the `Host` on. Not
/// looked at: a `GET` or `HEAD`,
/// which change nothing and whose answer the other origin's page cannot read (no CORS header is
/// sent), and a request with neither header (curl, a script: not a browser's).
fn cross_origin(req: &HttpRequest) -> Option<String> {
    if matches!(req.method.as_str(), "GET" | "HEAD") {
        return None;
    }
    let site = req.header("sec-fetch-site").map(str::to_ascii_lowercase);
    if let Some(s) = site.as_deref()
        && matches!(s, "cross-site" | "same-site")
    {
        return Some(format!(
            "{} {}: from another site (Sec-Fetch-Site: {s})",
            req.method, req.path
        ));
    }
    let origin = req.header("origin")?.trim();
    let host = req.header("host").unwrap_or("").trim();
    let own = !host.is_empty()
        && ["http", "https"]
            .iter()
            .any(|scheme| origin.eq_ignore_ascii_case(&format!("{scheme}://{host}")));
    (!own).then(|| {
        format!(
            "{} {}: Origin {origin} is not this server's (http://{host} or https://{host})",
            req.method, req.path
        )
    })
}

/// Whether the entity tags of an `If-Match` or `If-None-Match` list name `etag` (a quoted
/// strong tag), compared weakly (RFC 9110 §8.8.3.2): `W/"x"` and a bare `x`, which clients
/// send for the body's `etag`, name `"x"`.
pub fn tag_matches(list: &str, etag: &str) -> bool {
    list.split(',').any(|t| {
        let t = t.trim();
        let t = t.strip_prefix("W/").unwrap_or(t);
        let t = t.trim_matches('"');
        !t.is_empty() && etag.trim_matches('"') == t
    })
}

fn dispatch(reg: &Registry, req: &HttpRequest, method: &str) -> HttpAnswer {
    let not_found = || {
        json_error(
            "404 Not Found",
            "not_found",
            &format!("{} {}: not found", req.method, req.path),
        )
    };
    let (r, segs) = match find_route(method, &req.path) {
        Ok(x) => x,
        Err(allow) if allow.is_empty() => return not_found(),
        Err(mut allow) => {
            if allow.contains(&"GET") {
                allow.push("HEAD");
            }
            let mut a = json_error(
                "405 Method Not Allowed",
                "method",
                &format!(
                    "{} {}: this path takes {}",
                    req.method,
                    req.path,
                    allow.join(", ")
                ),
            );
            a.headers.push(("Allow", allow.join(", ")));
            return a;
        }
    };
    let q = match Query::parse(&r, &req.query) {
        Ok(q) => q,
        Err(a) => return a,
    };
    match (r.method, r.path) {
        ("GET", "/healthz") => answer("200 OK", "text/plain", reg.health()),
        ("GET", "/api/metrics") => answer("200 OK", "text/plain; version=0.0.4", reg.prometheus()),
        ("GET", "/api/state") => answer("200 OK", "application/json", reg.json()),
        ("GET", "/api/config") => match &reg.config {
            Some(d) => answer("200 OK", "application/json", d().to_string()),
            None => not_found(),
        },
        ("GET", "/api/openapi.json") => answer("200 OK", "application/json", OPENAPI.to_owned()),
        ("GET", "/api/auth") => answer(
            "200 OK",
            "application/json",
            format!(
                "{}\n",
                serde_json::json!({
                    "token_file": reg.doors.auth().map(|a| a.file.display().to_string()),
                })
            ),
        ),
        ("POST", "/api/reload") => {
            let (status, body) = reg.reload(q.dry_run());
            let mut a = answer(status, "application/json", body);
            // (a reload that started: where it is followed)
            if status == "202 Accepted"
                && let Some(id) = serde_json::from_str::<serde_json::Value>(&a.body)
                    .ok()
                    .and_then(|j| j["id"].as_u64())
            {
                a.headers.push(("Location", format!("/api/reloads/{id}")));
            }
            a
        }
        ("GET", "/api/inputs/{id}/publish") => {
            reg.publish_of(segs.first().map_or("", String::as_str))
        }
        ("POST", "/api/inputs/{id}/key") => {
            let (path, old) = match reg.new_key(segs.first().map_or("", String::as_str)) {
                Ok(x) => x,
                Err(a) => return a,
            };
            // (the new key is taken by a reload of the files, as POST /api/reload; one that
            // is not accepted leaves the old key in force, and in the store)
            let (status, body) = reg.reload(false);
            if !matches!(status, "200 OK" | "202 Accepted") {
                let _ = crate::secrets::write(&path, &old);
            }
            let mut a = answer(status, "application/json", body);
            if status == "202 Accepted"
                && let Some(id) = serde_json::from_str::<serde_json::Value>(&a.body)
                    .ok()
                    .and_then(|j| j["id"].as_u64())
            {
                a.headers.push(("Location", format!("/api/reloads/{id}")));
            }
            a
        }
        ("GET", "/api/reloads" | "/api/reloads/{id}") => {
            let Some(st) = &reg.status else {
                return not_found();
            };
            let st = st.lock().unwrap_or_else(|e| e.into_inner());
            match segs.first() {
                None => answer("200 OK", "application/json", st.reloads_json().to_string()),
                Some(id) => match id.parse::<u64>().ok().and_then(|i| st.reload_json(i)) {
                    Some(j) => answer("200 OK", "application/json", j.to_string()),
                    None => json_error(
                        "404 Not Found",
                        "not_found",
                        &format!("no reload {id} (the last {} are kept)", crate::reload::KEPT),
                    ),
                },
            }
        }
        ("GET", "/api/live") => match reg.live.as_ref().and_then(crate::watch::Live::get) {
            Some((body, tag)) => {
                let mut a = answer("200 OK", "application/json", body);
                a.headers.push(("ETag", tag));
                a
            }
            None if reg.live.is_some() => json_error(
                "503 Service Unavailable",
                "busy",
                "the watcher has not looked at the plant yet",
            ),
            None => not_found(),
        },
        ("GET", "/" | "/ui") => {
            let mut a = answer("308 Permanent Redirect", "text/plain", "/ui/\n".to_owned());
            a.headers.push(("Location", "/ui/".to_owned()));
            a
        }
        ("GET", "/ui/" | "/ui/{path}") => ui_file(reg.doors.ui().as_deref(), &req.path),
        ("GET", "/player") => {
            let mut a = answer(
                "308 Permanent Redirect",
                "text/plain",
                "/player/\n".to_owned(),
            );
            a.headers.push(("Location", "/player/".to_owned()));
            a
        }
        ("GET", "/api/channels" | "/stream/{program}" | "/player/" | "/player/{path}") => {
            match (&reg.viewing, r.path) {
                (Some(t), "/api/channels") => t.channels(),
                (Some(t), "/stream/{program}") => t.stream(
                    segs.first().map_or("", String::as_str),
                    req.method == "HEAD",
                ),
                (Some(t), _) => t.player(&req.path),
                (None, "/api/channels") => answer("200 OK", "application/json", "[]".to_owned()),
                (None, _) => {
                    json_error("404 Not Found", "not_found", "this server sends no carrier")
                }
            }
        }
        ("GET", "/api/modulator") => match reg.modulator.as_ref().and_then(|m| m.doc()) {
            Some(doc) => answer("200 OK", "application/json", format!("{doc}\n")),
            None => json_error(
                "404 Not Found",
                "not_found",
                "the modulator's supervisor is off ([modulator] enabled = false) or not started",
            ),
        },
        (
            "GET" | "POST",
            "/api/alarms" | "/api/alarms/ack" | "/api/alarms/{key}/ack" | "/api/events",
        ) => match &reg.operator {
            Some(op) => operator(op, r.path, segs.first().map(String::as_str), &q),
            None => not_found(),
        },
        ("GET", "/api/lineup.toml") => reg.lineup_toml(),
        (m, p) if p == "/api/lineup" || p.starts_with("/api/lineup/") => {
            reg.lineup(req, m, segs, &q)
        }
        ("GET", p) => match reg.pages.iter().find(|(a, _, _)| *a == p) {
            Some((_, ctype, page)) => match page() {
                Some(body) => answer("200 OK", ctype, body),
                None => answer(
                    "503 Service Unavailable",
                    "text/plain",
                    "not ready yet\n".to_owned(),
                ),
            },
            None => not_found(),
        },
        ("POST", p) => match reg.actions.iter().find(|(a, _)| *a == p) {
            Some((_, a)) => {
                let (status, body) = a(&Call {
                    query: &req.query,
                    id: segs.first().map(String::as_str),
                });
                answer(
                    status,
                    if JSON_ACTIONS.contains(&p) {
                        "application/json"
                    } else {
                        "text/plain"
                    },
                    body,
                )
            }
            None => not_found(),
        },
        _ => not_found(),
    }
}

/// The most a file of the UI may be.
const UI_FILE_LIMIT: u64 = 4 << 20;

/// A file of the web UI (SPEC §13.8): `crate::files::find` under `/ui/`, text only (the UI is
/// HTML, CSS and JavaScript), with headers that keep it to itself: no other origin's script,
/// style, frame or connection (`Content-Security-Policy`), no type sniffing, no referrer, and
/// revalidated at each load (`no-cache`), so a new build is seen at once.
fn ui_file(dir: Option<&std::path::Path>, path: &str) -> HttpAnswer {
    let Some(dir) = dir else {
        return json_error(
            "404 Not Found",
            "not_found",
            "the web UI is not installed: set [control] ui_dir",
        );
    };
    let rel = path.strip_prefix("/ui").unwrap_or(path);
    let mut a = match crate::files::find(dir, rel, UI_FILE_LIMIT) {
        Ok((ctype, bytes)) => match String::from_utf8(bytes) {
            Ok(body) => answer("200 OK", ctype, body),
            Err(_) => json_error(
                "404 Not Found",
                "not_found",
                &format!("{path}: not a text file"),
            ),
        },
        Err(crate::files::Refused::Bad) => json_error(
            "400 Bad Request",
            "bad_request",
            &format!("{path}: no empty, `.` or `..` segment, `\\`, NUL or `%` in a path"),
        ),
        Err(crate::files::Refused::NotFound) => {
            json_error("404 Not Found", "not_found", &format!("{path}: not found"))
        }
    };
    a.headers.extend([
        (
            "Content-Security-Policy",
            "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; \
             connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
                .to_owned(),
        ),
        ("X-Content-Type-Options", "nosniff".to_owned()),
        ("Referrer-Policy", "no-referrer".to_owned()),
        ("Cache-Control", "no-cache".to_owned()),
    ]);
    a
}

/// The alarms and the events (SPEC §13.7): `GET /api/alarms`, `POST /api/alarms/ack
/// [?through=SEQ]`, `POST /api/alarms/{key}/ack[?seq=SEQ]`, `GET /api/events[?since=ID]`.
fn operator(op: &crate::alarms::Operator, path: &str, key: Option<&str>, q: &Query) -> HttpAnswer {
    let number = |name: &str| -> Result<Option<u64>, HttpAnswer> {
        match q.get(name) {
            None => Ok(None),
            Some(v) => v.parse::<u64>().map(Some).map_err(|_| {
                json_error(
                    "400 Bad Request",
                    "bad_query",
                    &format!("?{name}={v}: {name} is a whole number"),
                )
            }),
        }
    };
    let alarms = || {
        answer(
            "200 OK",
            "application/json",
            format!("{}\n", op.alarms_json()),
        )
    };
    match path {
        "/api/alarms" => alarms(),
        "/api/alarms/ack" => match number("through") {
            Ok(through) => {
                op.ack_all(through);
                alarms()
            }
            Err(a) => a,
        },
        "/api/alarms/{key}/ack" => {
            let key = key.unwrap_or("");
            let seq = match number("seq") {
                Ok(s) => s,
                Err(a) => return a,
            };
            match op.ack(key, seq) {
                Ok(()) => alarms(),
                Err(crate::alarms::AckError::NotFound) => {
                    json_error("404 Not Found", "not_found", &format!("no alarm {key:?}"))
                }
                Err(crate::alarms::AckError::Changed(now)) => json_error(
                    "409 Conflict",
                    "changed",
                    &format!(
                        "the alarm was raised again (seq {now}); read it, then acknowledge it"
                    ),
                ),
            }
        }
        _ => match number("since") {
            Ok(since) => answer(
                "200 OK",
                "application/json",
                format!("{}\n", op.events_json(since.unwrap_or(0))),
            ),
            Err(a) => a,
        },
    }
}

impl Registry {
    /// `GET /api/lineup.toml`: the lineup file that runs, as it is.
    fn lineup_toml(&self) -> HttpAnswer {
        let Some(l) = &self.lineup else {
            return json_error("404 Not Found", "not_found", "this server has no lineup");
        };
        let now = l.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let a = crate::lineup::read(&now, &[], true, false);
        let mut h = answer(a.status, a.content_type, a.body);
        if let Some(e) = a.etag {
            h.headers.push(("ETag", e));
        }
        h
    }

    /// A request under `/api/lineup` (SPEC §13.5): reads from the lineup that runs, writes
    /// through the server's main thread.
    fn lineup(&self, req: &HttpRequest, method: &str, path: Vec<String>, q: &Query) -> HttpAnswer {
        use crate::lineup::{Method, Request};
        let Some(method) = Method::parse(method) else {
            return json_error(
                "405 Method Not Allowed",
                "method",
                "GET, PUT, PATCH, POST or DELETE",
            );
        };
        let to = |a: crate::lineup::Answer| {
            let mut h = answer(a.status, a.content_type, a.body);
            if let Some(e) = a.etag {
                h.headers.push(("ETag", e));
            }
            if let Some(l) = a.location {
                h.headers.push(("Location", l));
            }
            h
        };
        if method == Method::Get {
            let Some(l) = &self.lineup else {
                return json_error("404 Not Found", "not_found", "this server has no lineup");
            };
            let now = l.lock().unwrap_or_else(|e| e.into_inner()).clone();
            return to(crate::lineup::read(
                &now,
                &path,
                false,
                matches!(q.get("resolved"), Some("1" | "true")),
            ));
        }
        let Some(w) = &self.lineup_write else {
            return json_error(
                "409 Conflict",
                "no_lineup_file",
                "this server takes no writes of its lineup",
            );
        };
        // (no type, or curl's default for `-d`, is taken as JSON: the body is parsed as JSON
        // either way, and a form is never what this API takes)
        let given = req.header("content-type");
        let ctype = given.unwrap_or("application/json");
        let toml = ctype.starts_with("application/toml");
        let json_patch = ctype.starts_with("application/json-patch+json");
        let guessed = given.is_none() || ctype.starts_with("application/x-www-form-urlencoded");
        if json_patch && !(method == Method::Patch && path.is_empty()) {
            return json_error(
                "415 Unsupported Media Type",
                "unsupported_media_type",
                "a JSON Patch goes to PATCH /api/lineup",
            );
        }
        if !(toml
            || json_patch
            || ctype.starts_with("application/json")
            || ctype.starts_with("application/merge-patch+json")
            || ctype.starts_with("application/x-www-form-urlencoded"))
            && !(method == Method::Delete && req.body.is_empty())
        {
            return json_error(
                "415 Unsupported Media Type",
                "unsupported_media_type",
                &format!(
                    "Content-Type {ctype}: application/json, application/merge-patch+json, or \
                     application/toml (a whole lineup)"
                ),
            );
        }
        if toml && !(method == Method::Put && path.is_empty()) {
            return json_error(
                "415 Unsupported Media Type",
                "unsupported_media_type",
                "TOML only for PUT /api/lineup; a part is JSON",
            );
        }
        match w(Request {
            method,
            path,
            body: req.body.clone(),
            toml,
            guessed,
            json_patch,
            if_match: req.header("if-match").map(str::to_owned),
            dry: q.dry_run(),
        }) {
            Ok(a) => to(a),
            Err(e) => json_error("503 Service Unavailable", "busy", &e),
        }
    }
}

impl crate::http::Site for Registry {
    fn label(&self) -> &'static str {
        "control API"
    }

    fn answer(&self, req: &HttpRequest) -> HttpAnswer {
        handle(self, req)
    }
}

/// A listener of the control API that is being served ([`crate::http::Listener`]).
pub type Serving = crate::http::Listener;

/// Serves the registry on `addr` (`crate::http`), until it is retired or the process ends.
/// The address is bound when this returns.
pub fn serve(addr: SocketAddr, reg: Arc<Registry>) -> std::io::Result<Serving> {
    crate::http::serve(addr, reg)
}

/// A listener served for a reload and not yet the server's: retired again unless the reload
/// takes it.
struct Fresh(Option<Serving>);

impl Drop for Fresh {
    fn drop(&mut self) {
        if let Some(s) = self.0.take() {
            s.retire();
        }
    }
}

/// The control API of a running server (`[control]`), as a reload moves it, turns it on or
/// turns it off (SPEC §13.4, class *beside*).
pub struct Api {
    site: Arc<dyn crate::http::Site>,
    serving: Arc<std::sync::Mutex<Option<Serving>>>,
}

impl Api {
    /// Serves `reg` on `addr` (`None`: the API is off). An address that cannot be bound at
    /// start is a warning, and the server runs without the API.
    pub fn start(reg: Arc<Registry>, addr: Option<SocketAddr>) -> Api {
        Api::of(reg, addr)
    }

    fn of(site: Arc<dyn crate::http::Site>, addr: Option<SocketAddr>) -> Api {
        let serving = addr.and_then(|a| match crate::http::serve(a, site.clone()) {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::warn!(addr = %a, "{} not started: {e}", site.label());
                None
            }
        });
        Api {
            site,
            serving: Arc::new(std::sync::Mutex::new(serving)),
        }
    }

    /// The address served now.
    pub fn addr(&self) -> Option<SocketAddr> {
        self.serving
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(Serving::addr)
    }

    /// Binds and serves `new` beside the listener in use (`None`: the API is turned off);
    /// the commit retires the old listener. `Err`: the address cannot be bound; the old
    /// listener serves on. Both listeners answer between the two steps. Dropped unrun, the
    /// commit retires the new listener instead.
    pub fn prepare(
        &mut self,
        new: Option<SocketAddr>,
    ) -> Result<crate::reload::beside::Commit, String> {
        let fresh = match new {
            Some(a) => Some(crate::http::serve(a, self.site.clone()).map_err(|e| {
                format!(
                    "the {} cannot listen on {a}: {e}; it stays where it is: move it to another \
                     port, or restart",
                    self.site.label()
                )
            })?),
            None => None,
        };
        let mut fresh = Fresh(fresh);
        let serving = self.serving.clone();
        let label = self.site.label();
        Ok(Box::new(move || {
            let new = fresh.0.take();
            match &new {
                Some(s) => {
                    tracing::info!(addr = %s.addr(), "{label}: moved here by a reload");
                }
                None => tracing::info!("{label}: turned off by a reload"),
            }
            let old =
                std::mem::replace(&mut *serving.lock().unwrap_or_else(|e| e.into_inner()), new);
            if let Some(old) = old {
                old.retire();
            }
        }))
    }
}

/// The reload socket's name for the server that runs the configuration file at `config`:
/// `totalblonder/reload/` and a hash of the path, made absolute and not resolved (the NixOS
/// unit's file is a link whose target changes with every configuration; its path does not).
fn reload_socket_name(config: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::path::absolute(config).unwrap_or_else(|_| config.to_owned());
    // FNV-1a, 64 bits: the name must be the same in every build of the server
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in path.as_os_str().as_bytes() {
        h = (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("totalblonder/reload/{h:016x}").into_bytes()
}

fn reload_socket_addr(config: &Path) -> std::io::Result<std::os::unix::net::SocketAddr> {
    std::os::unix::net::SocketAddr::from_abstract_name(reload_socket_name(config))
}

/// Whether a user may ask through the reload socket (SPEC §13.1 has the table): `peer` is
/// the user at the other end, `server` the server's own.
///
/// - The server's own user and root: always. They can send the server `SIGHUP` anyway, and
///   read the API's token file (mode 0600, the server's).
/// - Any other local user: never. The control API takes a reload only with its token
///   (2026-12-07), which such a user cannot read; the socket takes no token, so answering
///   them would open what the API keeps shut. (Until then the API had no credential and the
///   socket answered every local user while the API was served.)
pub fn may_ask(peer: u32, server: u32) -> bool {
    peer == server || peer == 0
}

/// What a request on the reload socket came to ([`ReloadSocket::ask`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Asked {
    /// The server answered: the status (`200 OK`, …) and the body.
    Answer(String, String),
    /// A server runs this file and refused this user ([`may_ask`]): why, in its words.
    /// There is nothing to fall back to: its control API is off.
    Refused(String),
    /// No server answers there: none runs this file by this path.
    NoServer,
}

/// The reload socket of a running server (the module documentation has why): `--reload`
/// reaches the server that runs a configuration file by the file's path alone.
#[derive(Debug)]
pub struct ReloadSocket;

impl ReloadSocket {
    /// Serves reloads of the server that runs `config` (`reg`'s reload, [`Registry::
    /// set_reload`]) from a thread of its own until the process ends, to the users
    /// [`may_ask`] names. `Err`: the name is taken (another server runs this very file).
    pub fn serve(config: &Path, reg: Arc<Registry>) -> std::io::Result<ReloadSocket> {
        Self::serve_as(config, reg, rustix::process::geteuid().as_raw())
    }

    /// [`ReloadSocket::serve`] by a server whose user is `server` (a test names another).
    fn serve_as(config: &Path, reg: Arc<Registry>, server: u32) -> std::io::Result<ReloadSocket> {
        let l = UnixListener::bind_addr(&reload_socket_addr(config)?)?;
        std::thread::Builder::new()
            .name("reload-socket".into())
            .spawn(move || {
                for s in l.incoming().flatten() {
                    Self::answer(s, &reg, server);
                }
            })?;
        tracing::info!(config = %config.display(), "reload socket (totalblonder --reload)");
        Ok(ReloadSocket)
    }

    /// One request: a line `reload`, `dry-run`, `config` or `lineup`; the answer is the status line of
    /// the API's answer and its body. Who is answered: [`may_ask`], by the credentials the
    /// kernel gives for the other end (`SO_PEERCRED`); one whose credentials cannot be read
    /// is refused.
    fn answer(s: UnixStream, reg: &Registry, server: u32) {
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
        let allowed = rustix::net::sockopt::socket_peercred(&s)
            .is_ok_and(|c| may_ask(c.uid.as_raw(), server));
        let mut line = String::new();
        let _ = std::io::BufReader::new(&s).take(64).read_line(&mut line);
        let (status, body) = match (allowed, line.trim()) {
            (false, _) => (
                "403 Forbidden",
                "run this as root (sudo) or as the server's user\n".to_owned(),
            ),
            (true, "reload") => reg.reload(false),
            (true, "dry-run") => reg.reload(true),
            // (what `GET /api/config` answers: `--reload` follows a reload in steps by it)
            (true, "config") => match &reg.config {
                Some(d) => ("200 OK", d().to_string()),
                None => ("404 Not Found", "not found\n".to_owned()),
            },
            // (the lineup that runs, as its file: `--lineup`, SPEC §13.5.4)
            (true, "lineup") => match reg.lineup_text() {
                Some(t) => ("200 OK", t),
                None => ("404 Not Found", "not found\n".to_owned()),
            },
            (true, _) => (
                "400 Bad Request",
                "reload, dry-run, config or lineup\n".to_owned(),
            ),
        };
        let _ = (&s).write_all(format!("{status}\n{body}").as_bytes());
    }

    /// Asks the server that runs `config` through its reload socket: `word` is `reload`,
    /// `dry-run`, or `config` (the plan and the reload's status, as `GET /api/config`
    /// gives them: a reload in steps is followed by it). A refusal by the server and no
    /// server at all are told apart ([`Asked`]): only the second is a reason to look for
    /// the server elsewhere.
    pub fn ask(config: &Path, word: &str) -> Asked {
        let Some(mut s) = reload_socket_addr(config)
            .ok()
            .and_then(|a| UnixStream::connect_addr(&a).ok())
        else {
            return Asked::NoServer;
        };
        let mut out = String::new();
        let read = s
            .set_read_timeout(Some(Duration::from_secs(90)))
            .and_then(|()| s.write_all(format!("{word}\n").as_bytes()))
            .and_then(|()| s.read_to_string(&mut out));
        match (read, out.split_once('\n')) {
            (Ok(_), Some((status, body))) if status.starts_with("403") => {
                Asked::Refused(body.trim().to_owned())
            }
            (Ok(_), Some((status, body))) => Asked::Answer(status.to_owned(), body.to_owned()),
            // (a server that took the connection and said nothing whole: not "no server")
            _ => Asked::Refused("the server's reload socket gave no answer".to_owned()),
        }
    }
}

/// The token of the tests' registries, and what gives it.
#[cfg(test)]
pub(crate) mod testing {
    /// The token every test's registry takes ([`auth`]).
    pub(crate) const TOKEN: &str = "test-token-0123456789";

    /// The `Authorization` field a test's request gives.
    pub(crate) const HEADER: &str = "Authorization: Bearer test-token-0123456789";

    /// The tests' token, as from a file of that name.
    pub(crate) fn auth() -> super::Auth {
        super::Auth {
            token: crate::token::Token::new(TOKEN),
            file: "/test/api-token".into(),
        }
    }

    /// `req` with the tests' token.
    pub(crate) fn with_token(mut req: super::HttpRequest) -> super::HttpRequest {
        req.headers
            .push(("authorization".into(), format!("Bearer {TOKEN}")));
        req
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{HEADER, with_token};
    use super::*;
    use std::net::TcpStream;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A registry that takes the tests' token ([`testing::auth`]).
    fn authed() -> Registry {
        let mut r = Registry::default();
        r.set_auth(testing::auth());
        r
    }

    /// [`handle`] of `req` with the tests' token.
    fn handle_t(reg: &Registry, req: &HttpRequest) -> HttpAnswer {
        handle(reg, &with_token(req.clone()))
    }

    #[test]
    fn prometheus_and_http() {
        let mut r = authed();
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
        r.add_page(
            "/guide.xml",
            "application/xml",
            Arc::new(|| Some("<tv/>".into())),
        );
        let reg = Arc::new(r);
        let addr = serve(free_addr(), reg.clone()).unwrap().addr();
        for (path, status, want) in [
            ("/healthz", 200, "ok"),
            ("/api/state", 200, "\"value\":5"),
            ("/api/config", 200, "\"carriers\""),
            ("/guide.xml?x=1", 200, "application/xml\r\n"),
            ("/nothing", 404, "not found"),
        ] {
            let mut s = TcpStream::connect(addr).unwrap();
            write!(
                s,
                "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n{HEADER}\r\n\r\n"
            )
            .unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).unwrap();
            assert!(out.starts_with(&format!("HTTP/1.1 {status}")), "{out}");
            assert!(out.contains(want), "{out}");
            // (each answer of a route is the OpenAPI document's, SPEC §13.5.6)
            let route = path.split('?').next().unwrap_or("");
            if ROUTES.iter().any(|r| r.method == "GET" && r.path == route) {
                let (head, body) = out.split_once("\r\n\r\n").unwrap();
                let ctype = head
                    .lines()
                    .find_map(|l| l.strip_prefix("Content-Type: "))
                    .unwrap();
                let st = &head.lines().next().unwrap()["HTTP/1.1 ".len()..];
                crate::openapi_check::check_answer("GET", route, st, ctype, body);
            }
        }
    }

    /// A head over 8 KiB is 431 however it arrives, and a body over 1 MiB is 413 that the
    /// client reads (the server drops the rest of the body rather than reset the connection).
    /// The UI reviewer's validator, 2026-12-06: a 9 KB head that came whole was answered 200,
    /// and the 413 was a connection reset.
    #[test]
    fn a_request_too_large_is_answered() {
        let reg = Arc::new(authed());
        let addr = serve(free_addr(), reg.clone()).unwrap().addr();
        let mut s = TcpStream::connect(addr).unwrap();
        let head = format!(
            "GET /healthz HTTP/1.1\r\nConnection: close\r\nX: {}\r\n\r\n",
            "y".repeat(9000)
        );
        s.write_all(head.as_bytes()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        assert!(out.starts_with("HTTP/1.1 431"), "{out}");
        let mut s = TcpStream::connect(addr).unwrap();
        let n = crate::http::BODY_LIMIT + 10;
        s.write_all(format!("PUT /api/lineup HTTP/1.1\r\nContent-Length: {n}\r\n\r\n").as_bytes())
            .unwrap();
        let _ = s.write_all(&vec![b'x'; n]);
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        assert!(out.starts_with("HTTP/1.1 413"), "{out}");
    }

    /// A page with nothing to serve yet is 503.
    #[test]
    fn a_page_not_ready_is_503() {
        let mut r = authed();
        r.add_page("/guide.xml", "application/xml", Arc::new(|| None));
        let req = HttpRequest {
            method: "GET".into(),
            path: "/guide.xml".into(),
            ..HttpRequest::default()
        };
        let a = handle_t(&r, &req);
        assert_eq!(
            (a.status, a.body.as_str()),
            ("503 Service Unavailable", "not ready yet\n")
        );
    }

    /// A reading with nothing measured is in no export: not in the Prometheus text, not in
    /// `/api/state`, not among the samples every exporter reads; once set (0 included) it
    /// is, and cleared it goes again.
    #[test]
    fn a_reading_with_nothing_measured_is_not_exported() {
        let mut r = authed();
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
        let mut r = authed();
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let f = flag.clone();
        r.add_action(
            "/api/modulator/pause",
            Arc::new(move |c: &Call<'_>| {
                f.store(true, std::sync::atomic::Ordering::Relaxed);
                ("200 OK", format!("got {}\n", c.query))
            }),
        );
        let g = flag.clone();
        r.add_health(Arc::new(move || {
            g.load(std::sync::atomic::Ordering::Relaxed)
                .then(|| "paused".to_owned())
        }));
        assert_eq!(r.health(), "ok\n");
        let reg = Arc::new(r);
        let addr = serve(free_addr(), reg.clone()).unwrap().addr();
        let ask = |req: &str| {
            let mut s = TcpStream::connect(addr).unwrap();
            write!(
                s,
                "{req} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n{HEADER}\r\n\r\n"
            )
            .unwrap();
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

    fn get(addr: SocketAddr, req: &str) -> std::io::Result<String> {
        let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(1))?;
        write!(
            s,
            "{req} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n{HEADER}\r\n\r\n"
        )?;
        let mut out = String::new();
        s.read_to_string(&mut out)?;
        Ok(out)
    }

    fn closed(addr: SocketAddr) -> bool {
        let until = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < until {
            if TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    fn free_addr() -> SocketAddr {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
    }

    /// SPEC §13.4, class *beside*: the control API moves by a reload. The reload that moves
    /// it, asked through the API itself, is answered on the connection it came on; then the
    /// old address is closed and the new one serves. An address that cannot be bound fails
    /// with the old listener still serving; a move that is not committed leaves the old
    /// listener alone and closes the new one; turned off, nothing listens.
    #[test]
    fn the_listener_moves_and_answers_the_reload_that_moves_it() {
        let (a, b) = (free_addr(), free_addr());
        let api: Arc<std::sync::Mutex<Option<Api>>> = Arc::default();
        let mut r = authed();
        let moved = api.clone();
        r.set_reload(Arc::new(move |_| {
            // (the main thread's part: the new listener, then the old one retired)
            let mut g = moved.lock().unwrap();
            let commit = g.as_mut().unwrap().prepare(Some(b))?;
            commit();
            let mut rep = crate::reload::Report::no_file(0);
            rep.result = crate::reload::Outcome::Applied;
            Ok(rep)
        }));
        let reg = Arc::new(r);
        *api.lock().unwrap() = Some(Api::start(reg.clone(), Some(a)));
        assert!(get(a, "GET /healthz").unwrap().ends_with("ok\n"));
        assert!(get(b, "GET /healthz").is_err());
        let out = get(a, "POST /api/reload").unwrap();
        assert!(
            out.starts_with("HTTP/1.1 200") && out.contains("\"result\":\"applied\""),
            "the reload that moves the API is answered: {out}"
        );
        assert!(closed(a), "the old address is closed");
        assert!(get(b, "GET /healthz").unwrap().ends_with("ok\n"));
        assert_eq!(api.lock().unwrap().as_ref().unwrap().addr(), Some(b));

        // an address that is taken: nothing changes
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let t = taken.local_addr().unwrap();
        let e = api.lock().unwrap().as_mut().unwrap().prepare(Some(t));
        assert!(e.is_err_and(|e| e.contains("cannot listen")));
        assert!(get(b, "GET /healthz").unwrap().ends_with("ok\n"));

        // made and not committed (the rest of the reload failed): the new one is closed
        let c = free_addr();
        let commit = api
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .prepare(Some(c))
            .unwrap();
        assert!(get(c, "GET /healthz").unwrap().ends_with("ok\n"));
        drop(commit);
        assert!(closed(c));
        assert!(get(b, "GET /healthz").unwrap().ends_with("ok\n"));

        // off, and on again
        let commit = api.lock().unwrap().as_mut().unwrap().prepare(None).unwrap();
        commit();
        assert!(closed(b));
        assert_eq!(api.lock().unwrap().as_ref().unwrap().addr(), None);
        let commit = api
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .prepare(Some(a))
            .unwrap();
        commit();
        assert!(get(a, "GET /healthz").unwrap().ends_with("ok\n"));
    }

    /// The reload socket is found by the configuration file's path, whatever the file
    /// says: a reload and a dry run are answered with the API's status and report; another
    /// path finds no server; a name that is taken is an error.
    #[test]
    fn the_reload_socket_is_found_by_the_files_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let reg = reload_registry();
        assert_eq!(ReloadSocket::ask(&path, "reload"), Asked::NoServer);
        ReloadSocket::serve(&path, reg.clone()).unwrap();
        let Asked::Answer(status, body) = ReloadSocket::ask(&path, "dry-run") else {
            panic!("no answer");
        };
        assert!(
            status.starts_with("200") && body.contains("\"planned\""),
            "{status} {body}"
        );
        let Asked::Answer(status, body) = ReloadSocket::ask(&path, "reload") else {
            panic!("no answer");
        };
        assert!(
            status.starts_with("409") && body.contains("\"refused\""),
            "{status} {body}"
        );
        // (the plan and the reload's status, when the server has them)
        let Asked::Answer(status, _) = ReloadSocket::ask(&path, "config") else {
            panic!("no answer");
        };
        assert!(status.starts_with("404"), "{status}");
        assert_eq!(
            ReloadSocket::ask(&dir.path().join("other.toml"), "reload"),
            Asked::NoServer
        );
        assert!(ReloadSocket::serve(&path, reg).is_err());
    }

    /// A registry whose reload answers `planned` to a dry run and `refused` otherwise.
    fn reload_registry() -> Arc<Registry> {
        let mut r = authed();
        r.set_reload(Arc::new(|dry| {
            let mut rep = crate::reload::Report::no_file(0);
            rep.result = if dry {
                crate::reload::Outcome::Planned
            } else {
                crate::reload::Outcome::Refused
            };
            Ok(rep)
        }));
        Arc::new(r)
    }

    /// SPEC §13.1, who may reload through the socket, every case of its table: the
    /// server's own user and root; no other local user (the API takes a reload only with its
    /// token, which such a user cannot read).
    #[test]
    fn who_may_ask_the_reload_socket() {
        let (server, other) = (990, 1000);
        assert!(may_ask(server, server), "the server's user");
        assert!(may_ask(0, server), "root");
        assert!(!may_ask(other, server), "another user");
        // (a server that runs as root: every user is root's or another)
        assert!(may_ask(0, 0) && !may_ask(other, 0));
    }

    /// The same through the socket, with the kernel's credentials: this test's user asks a
    /// server whose user is another (the socket is served as that user's). It is refused,
    /// in words, for every word, and that is not "no server": the client must not look for
    /// the server elsewhere. (A test cannot become a second user; the other cases are
    /// `may_ask`'s test.)
    #[test]
    fn another_user_is_refused() {
        let me = rustix::process::geteuid().as_raw();
        if me == 0 {
            // (root is answered always: nothing to show as root)
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        ReloadSocket::serve_as(&path, reload_registry(), me + 1).unwrap();
        for word in ["reload", "dry-run", "config", "lineup"] {
            let Asked::Refused(why) = ReloadSocket::ask(&path, word) else {
                panic!("{word}: answered another user");
            };
            assert!(
                why.contains("server's user") && why.contains("sudo"),
                "{why}"
            );
        }
        // the server's own user is answered
        let mine = tempfile::tempdir().unwrap();
        let path = mine.path().join("config.toml");
        ReloadSocket::serve_as(&path, reload_registry(), me).unwrap();
        let Asked::Answer(status, body) = ReloadSocket::ask(&path, "dry-run") else {
            panic!("refused the server's own user");
        };
        assert!(
            status.starts_with("200") && body.contains("\"planned\""),
            "{status}"
        );
    }

    /// Finding 14 of the review of 2026-12-06: a reload that starts (202) names where it is
    /// followed: `Location: /api/reloads/{id}`.
    #[test]
    fn a_started_reload_says_where_it_is_followed() {
        let mut r = authed();
        r.set_reload(Arc::new(|_| {
            let mut rep = crate::reload::Report::no_file(0);
            rep.result = crate::reload::Outcome::Started;
            rep.id = Some(7);
            Ok(rep)
        }));
        let a = handle_t(
            &r,
            &HttpRequest {
                method: "POST".into(),
                path: "/api/reload".into(),
                ..HttpRequest::default()
            },
        );
        assert_eq!(a.status, "202 Accepted");
        assert!(
            a.headers
                .iter()
                .any(|(n, v)| *n == "Location" && v == "/api/reloads/7"),
            "{:?}",
            a.headers
        );
    }

    /// The operator's routes (SPEC §13.7), every answer checked against the document: the
    /// alarms read, one acknowledged by the raise it names (409 `changed` for an older one,
    /// 404 for no such key), all acknowledged through a seq; the events after an id; a query
    /// that is no number refused; the live document 503 until the watcher has looked, then
    /// with its ETag and 304.
    #[test]
    fn the_operator_s_routes() {
        use crate::alarms::{Condition, Operator, Severity};
        let mut r = authed();
        let op = Operator::default();
        let live = crate::watch::Live::default();
        r.set_operator(op.clone());
        r.set_live(live.clone());
        let cond = |key: &str| Condition {
            key: key.into(),
            severity: Severity::Major,
            origin: "program",
            title: "t".into(),
            detail: "d".into(),
        };
        op.sync_at(&[cond("source:a/b"), cond("gpu")], 1);
        op.sync_at(&[cond("gpu")], 2);
        op.sync_at(&[cond("gpu"), cond("source:a/b")], 3);
        let ask = |method: &str, path: &str, query: &str, inm: Option<&str>| {
            let req = HttpRequest {
                method: method.into(),
                path: path.into(),
                query: query.into(),
                headers: inm
                    .map(|t| vec![("if-none-match".to_owned(), t.to_owned())])
                    .unwrap_or_default(),
                body: Vec::new(),
            };
            let a = handle_t(&r, &req);
            let route = route_of(method, path).unwrap();
            crate::openapi_check::check_answer(method, route, a.status, a.content_type, &a.body);
            a
        };
        let a = ask("GET", "/api/alarms", "", None);
        let doc: serde_json::Value = serde_json::from_str(&a.body).unwrap();
        assert_eq!(
            (doc["new"].as_u64(), doc["cleared"].as_u64()),
            (Some(2), Some(0))
        );
        let seq = doc["alarms"][0]["seq"].as_u64().unwrap();
        assert_eq!(doc["alarms"][0]["key"], "source:a/b");
        // (the key's slash encoded, as a client sends it)
        let path = "/api/alarms/source%3Aa%2Fb/ack";
        assert_eq!(
            ask("POST", path, &format!("seq={}", seq - 2), None).status,
            "409 Conflict"
        );
        assert_eq!(ask("POST", path, "seq=x", None).status, "400 Bad Request");
        let a = ask("POST", path, &format!("seq={seq}"), None);
        assert_eq!(a.status, "200 OK");
        assert!(a.body.contains("\"acknowledged\":1"), "{}", a.body);
        assert_eq!(
            ask("POST", "/api/alarms/nothing/ack", "", None).status,
            "404 Not Found"
        );
        // (through 0: nothing acknowledged, gpu still new)
        assert!(
            ask("POST", "/api/alarms/ack", "through=0", None)
                .body
                .contains("\"new\":1")
        );
        let a = ask("POST", "/api/alarms/ack", "", None);
        assert!(a.body.contains("\"new\":0"), "{}", a.body);
        let a = ask("GET", "/api/events", "since=2", None);
        let ev: serde_json::Value = serde_json::from_str(&a.body).unwrap();
        assert_eq!(ev["events"][0]["id"], 3);
        assert_eq!(
            ask("GET", "/api/events", "since=-1", None).status,
            "400 Bad Request"
        );
        assert_eq!(
            ask("GET", "/api/events", "after=1", None).status,
            "400 Bad Request"
        );
        assert_eq!(
            ask("GET", "/api/live", "", None).status,
            "503 Service Unavailable"
        );
        live.set_body("{}".into());
        let a = handle_t(
            &r,
            &HttpRequest {
                method: "GET".into(),
                path: "/api/live".into(),
                ..HttpRequest::default()
            },
        );
        let tag = a
            .headers
            .iter()
            .find(|(n, _)| *n == "ETag")
            .unwrap()
            .1
            .clone();
        assert_eq!(
            ask("GET", "/api/live", "", Some(&tag)).status,
            "304 Not Modified"
        );
    }

    /// SPEC §13.4, class *beside*: a reload changes the web UI's directory and the API's
    /// token in place, with the listener and every request in flight untouched. A token file
    /// that holds no token fails the reload's first step, and nothing changes; one that is
    /// not there is made. Once the commit has run, the old token is refused and the new one
    /// taken, `/api/auth` names the new file, and `/ui/` serves the new directory (or 404
    /// with none); before it, all of it is as it was.
    #[test]
    fn a_reload_changes_the_ui_and_the_token_in_place() {
        let d = tempfile::tempdir().unwrap();
        let (one, two) = (d.path().join("one"), d.path().join("two"));
        for (dir, text) in [(&one, "one"), (&two, "two")] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("index.html"), text).unwrap();
        }
        let mut r = authed();
        r.set_ui(Some(one.clone()));
        let doors = r.doors();
        let get = |r: &Registry, path: &str, token: Option<&str>| {
            let mut req = HttpRequest {
                method: "GET".into(),
                path: path.into(),
                ..HttpRequest::default()
            };
            if let Some(t) = token {
                req.headers
                    .push(("authorization".into(), format!("Bearer {t}")));
            }
            handle(r, &req)
        };
        let page = |r: &Registry| get(r, "/ui/", None).body;
        let takes =
            |r: &Registry, t: &str| get(r, "/api/config", Some(t)).status != "401 Unauthorized";
        assert_eq!(page(&r), "one");
        assert!(takes(&r, testing::TOKEN));

        // a token file that holds no token: refused at the first step, nothing changes
        let bad = d.path().join("bad-token");
        std::fs::write(&bad, "").unwrap();
        assert!(doors.prepare(Some(Some(two.clone())), Some(bad)).is_err());
        assert_eq!(page(&r), "one");
        assert!(takes(&r, testing::TOKEN));

        // a new file, made by the first step; nothing in use until the commit
        let file = d.path().join("keys").join("api-token");
        let commit = doors.prepare(Some(Some(two)), Some(file.clone())).unwrap();
        let new = std::fs::read_to_string(&file).unwrap().trim().to_owned();
        assert_eq!(new.len(), crate::token::CHARS);
        assert_eq!(page(&r), "one");
        assert!(takes(&r, testing::TOKEN) && !takes(&r, &new));
        commit();
        assert_eq!(page(&r), "two");
        assert!(!takes(&r, testing::TOKEN) && takes(&r, &new));
        let auth = get(&r, "/api/auth", None).body;
        assert!(auth.contains(&file.display().to_string()), "{auth}");

        // no UI any more; the token untouched
        doors.prepare(Some(None), None).unwrap()();
        assert_eq!(get(&r, "/ui/", None).status, "404 Not Found");
        assert!(takes(&r, &new));
    }

    /// The web UI's files (SPEC §13.8): `/` and `/ui` are sent to `/ui/`, which is
    /// index.html; a file by its path, with its type and the headers that keep the page to
    /// itself; no listing, no traversal, no link out, nothing but text; a query is not looked
    /// at; with no directory, 404 in words. Every answer is the document's.
    #[test]
    fn the_ui_s_files() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("ui");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("index.html"), "<html>").unwrap();
        std::fs::write(root.join("main.js"), "export {}").unwrap();
        std::fs::write(root.join("blob.png"), [0xff, 0xfe, 0x00]).unwrap();
        std::fs::write(d.path().join("secret"), "no").unwrap();
        std::os::unix::fs::symlink(d.path().join("secret"), root.join("out")).unwrap();
        let mut r = authed();
        r.set_ui(Some(root));
        let get = |r: &Registry, path: &str, query: &str| {
            let a = handle_t(
                r,
                &HttpRequest {
                    method: "GET".into(),
                    path: path.into(),
                    query: query.into(),
                    ..HttpRequest::default()
                },
            );
            if let Some(t) = route_of("GET", path) {
                crate::openapi_check::check_answer("GET", t, a.status, a.content_type, &a.body);
            }
            a
        };
        for p in ["/", "/ui"] {
            let a = get(&r, p, "");
            assert_eq!(a.status, "308 Permanent Redirect");
            assert!(a.headers.contains(&("Location", "/ui/".to_owned())));
        }
        let a = get(&r, "/ui/", "v=2");
        assert_eq!((a.status, a.body.as_str()), ("200 OK", "<html>"));
        assert_eq!(a.content_type, "text/html; charset=utf-8");
        for h in [
            "Content-Security-Policy",
            "X-Content-Type-Options",
            "Cache-Control",
        ] {
            assert!(a.headers.iter().any(|(n, _)| *n == h), "{h}");
        }
        let csp = &a
            .headers
            .iter()
            .find(|(n, _)| *n == "Content-Security-Policy")
            .unwrap()
            .1;
        assert!(csp.contains("default-src 'self'") && csp.contains("frame-ancestors 'none'"));
        assert_eq!(get(&r, "/ui/main.js", "").content_type, "text/javascript");
        for bad in [
            "/ui/sub",
            "/ui/sub/",
            "/ui/../secret",
            "/ui/sub/../../secret",
            "/ui/%2e%2e/secret",
            "/ui/out",
            "/ui//etc/passwd",
            "/ui/nothing",
            "/ui/blob.png",
        ] {
            let a = get(&r, bad, "");
            assert!(
                a.status.starts_with("404") || a.status.starts_with("400"),
                "{bad}: {}",
                a.status
            );
            assert_ne!(a.body, "no", "{bad}");
        }
        let a = get(&authed(), "/ui/", "");
        assert!(
            a.status.starts_with("404") && a.body.contains("ui_dir"),
            "{}",
            a.body
        );
    }

    /// Every path of the API the shipped UI's scripts name is a route of [`ROUTES`] (with its
    /// `${…}` parts as a placeholder): the UI cannot call an endpoint that does not exist, and
    /// a route renamed breaks this test, not the page.
    #[test]
    fn the_ui_calls_only_routes_that_exist() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let mut seen = 0;
        for e in std::fs::read_dir(&dir).unwrap() {
            let p = e.unwrap().path();
            if p.extension().is_none_or(|x| x != "js") {
                continue;
            }
            let text = std::fs::read_to_string(&p).unwrap();
            for (i, _) in text.match_indices("/api/") {
                let q = text[..i].chars().last().unwrap_or(' ');
                if !matches!(q, '\'' | '`' | '"') {
                    continue;
                }
                let rest = &text[i..];
                let end = rest.find([q, '?', ' ']).unwrap_or(rest.len());
                let mut path = String::new();
                let mut it = rest[..end].split("${");
                path.push_str(it.next().unwrap_or(""));
                for part in it {
                    path.push('x');
                    path.push_str(part.split_once('}').map_or("", |(_, b)| b));
                }
                let path = path.trim_end_matches('/');
                assert!(
                    ROUTES.iter().any(|r| matches(r.path, path).is_some()),
                    "{}: {path} is no route",
                    p.display()
                );
                seen += 1;
            }
        }
        assert!(seen >= 10, "only {seen} paths found: the scan is broken");
    }

    /// Finding (2026-12-06, with the web UI): a page of another site, open in the operator's
    /// browser, can make the control API act. A browser sends a cross-site `POST` with no
    /// preflight when it has no body or a form's type, and says where it comes from
    /// (`Origin`, `Sec-Fetch-Site`); the API carried it out: a program forced to its slate
    /// from `http://evil.example`. A request that a browser marks as from another origin must
    /// be refused (403 `cross_origin`) and change nothing; one from the UI's own origin, and
    /// one with neither header (curl, scripts), are carried out as before.
    #[test]
    fn a_request_from_another_site_changes_nothing() {
        let done = Arc::new(AtomicBool::new(false));
        let mut r = authed();
        let d = done.clone();
        r.add_action(
            "/api/program/{id}/source",
            Arc::new(move |_: &Call<'_>| {
                d.store(true, Ordering::Relaxed);
                ("200 OK", "{}\n".to_owned())
            }),
        );
        let post = |headers: &[(&str, &str)]| {
            done.store(false, Ordering::Relaxed);
            let mut h: Vec<(String, String)> = vec![("host".into(), "127.0.0.1:8090".into())];
            h.extend(
                headers
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned())),
            );
            let a = handle_t(
                &r,
                &HttpRequest {
                    method: "POST".into(),
                    path: "/api/program/news/source".into(),
                    query: "force=slate".into(),
                    headers: h,
                    body: Vec::new(),
                },
            );
            (a.status, done.load(Ordering::Relaxed))
        };
        for cross in [
            &[("origin", "http://evil.example")][..],
            &[
                ("origin", "http://evil.example"),
                ("sec-fetch-site", "cross-site"),
            ][..],
            &[("sec-fetch-site", "cross-site")][..],
            &[("origin", "null")][..],
            &[("origin", "http://127.0.0.1:9999")][..],
        ] {
            assert_eq!(post(cross), ("403 Forbidden", false), "{cross:?}");
        }
        for fine in [
            &[][..],
            &[
                ("origin", "http://127.0.0.1:8090"),
                ("sec-fetch-site", "same-origin"),
            ][..],
            &[("sec-fetch-site", "same-origin")][..],
            &[("sec-fetch-site", "none")][..],
        ] {
            assert_eq!(post(fine), ("200 OK", true), "{fine:?}");
        }
    }

    /// Finding (2026-12-07): the UI served through a TLS reverse proxy (Caddy, say
    /// `https://headend.example.com`, the `Host` passed through) is its own origin to the
    /// browser, `https://` and the `Host` (RFC 6454 §4: the scheme is the URI's). Its writes
    /// must be carried out; they were refused 403 `cross_origin`, since only an `http://` origin
    /// was taken as the server's own. Another host's `https://` origin is still refused.
    #[test]
    fn a_write_from_the_ui_through_an_https_proxy_is_carried_out() {
        let done = Arc::new(AtomicBool::new(false));
        let mut r = authed();
        let d = done.clone();
        r.add_action(
            "/api/program/{id}/source",
            Arc::new(move |_: &Call<'_>| {
                d.store(true, Ordering::Relaxed);
                ("200 OK", "{}\n".to_owned())
            }),
        );
        let post = |origin: &str| {
            done.store(false, Ordering::Relaxed);
            let a = handle_t(
                &r,
                &HttpRequest {
                    method: "POST".into(),
                    path: "/api/program/news/source".into(),
                    query: "force=slate".into(),
                    headers: vec![
                        ("host".into(), "headend.example.com".into()),
                        ("origin".into(), origin.into()),
                        ("sec-fetch-site".into(), "same-origin".into()),
                    ],
                    body: Vec::new(),
                },
            );
            (a.status, done.load(Ordering::Relaxed))
        };
        assert_eq!(post("https://headend.example.com"), ("200 OK", true));
        assert_eq!(post("https://evil.example"), ("403 Forbidden", false));
    }

    /// SPEC §13.1 (2026-12-07): DNS rebinding. A page of `http://evil.example:PORT`, whose
    /// name its owner then makes resolve to this server, is same-origin to the browser with
    /// the API: its requests carry `Host: evil.example:PORT`, an `Origin` that agrees with it
    /// and `Sec-Fetch-Site: same-origin`, and the page reads every answer. The name is no
    /// longer checked (no 421): the page is answered what is open to anyone (`/healthz`), and
    /// refused (401) every route that needs the token, a read and a write, the write run not,
    /// since the token is in no field the browser adds by itself and the page's origin keeps
    /// none.
    #[test]
    fn a_page_by_a_rebound_name_reaches_only_what_is_open() {
        let done = Arc::new(AtomicBool::new(false));
        let mut r = authed();
        let d = done.clone();
        r.add_action(
            "/api/program/{id}/source",
            Arc::new(move |_: &Call<'_>| {
                d.store(true, Ordering::Relaxed);
                ("200 OK", "{}\n".to_owned())
            }),
        );
        let addr = serve(free_addr(), Arc::new(r)).unwrap().addr();
        let ask = |req: &str| {
            let mut s = TcpStream::connect(addr).unwrap();
            let host = format!("evil.example:{}", addr.port());
            write!(
                s,
                "{req} HTTP/1.1\r\nHost: {host}\r\nOrigin: http://{host}\r\n\
                 Sec-Fetch-Site: same-origin\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).unwrap();
            out
        };
        assert!(ask("GET /healthz").starts_with("HTTP/1.1 200"));
        for req in [
            "GET /api/state",
            "POST /api/program/news/source?force=slate",
        ] {
            let out = ask(req);
            assert!(out.starts_with("HTTP/1.1 401"), "{req}: {out}");
        }
        assert!(!done.load(Ordering::Relaxed), "the write changed nothing");
    }

    /// The open routes of SPEC §13.1, as the owner listed them (2026-12-07): every `GET` (and
    /// so `HEAD`) here, and nothing else.
    const OPEN_ROUTES: &[&str] = &[
        "/",
        "/ui",
        "/ui/",
        "/ui/{path}",
        "/player",
        "/player/",
        "/player/{path}",
        "/stream/{program}",
        "/api/channels",
        "/guide.xml",
        "/healthz",
        "/api/auth",
    ];

    /// SPEC §13.1, who may take each route: every route of [`ROUTES`] is open or needs the
    /// token, by its [`Access`], and exactly one; the open ones are [`OPEN_ROUTES`]' `GET`s, every one
    /// of which is a route. Stated again from the rule, apart from the table: a route needs
    /// the token if its method is not GET, or its path is under `/api/` but `/api/channels`
    /// and `/api/auth`. A route added to the table must say which it is (the field has no
    /// default), and one added open must be added here.
    #[test]
    fn every_route_is_open_or_needs_the_token() {
        let rule = |r: &Route| {
            r.method != "GET"
                || r.path.starts_with("/api/") && r.path != "/api/channels" && r.path != "/api/auth"
        };
        for r in ROUTES {
            let open = r.method == "GET" && OPEN_ROUTES.contains(&r.path);
            assert_eq!(
                r.access,
                if open { Access::Open } else { Access::Token },
                "{} {}",
                r.method,
                r.path
            );
            assert_eq!(rule(r), !open, "{} {}: the rule", r.method, r.path);
            assert_eq!(
                needs_token(r.method, r.path),
                !open,
                "{} {}",
                r.method,
                r.path
            );
        }
        for p in OPEN_ROUTES {
            assert!(
                ROUTES.iter().any(|r| r.method == "GET" && r.path == *p),
                "GET {p} is no route"
            );
        }
        // what is no route: every method but GET, and every path under /api/
        assert!(needs_token("GET", "/api/nothing"));
        assert!(needs_token("GET", "/api"));
        assert!(needs_token("GET", "/api/channels/"));
        assert!(needs_token("DELETE", "/healthz"));
        assert!(needs_token("POST", "/nothing"));
        assert!(needs_token("OPTIONS", "/ui/"));
        assert!(!needs_token("GET", "/nothing"));
    }

    /// A server with the tests' token, and a request to it: the status line, the head and
    /// the body.
    fn ask_with(addr: SocketAddr, head: &str) -> (String, String, String) {
        let mut s = TcpStream::connect(addr).unwrap();
        let (line, rest) = head.split_once("\r\n").unwrap_or((head, ""));
        let rest = if rest.is_empty() {
            String::new()
        } else {
            format!("{rest}\r\n")
        };
        write!(
            s,
            "{line} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n{rest}\r\n"
        )
        .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        let (h, body) = out.split_once("\r\n\r\n").unwrap_or((&out, ""));
        (
            h.lines().next().unwrap_or("").to_owned(),
            h.to_owned(),
            body.to_owned(),
        )
    }

    fn served_with_token() -> (SocketAddr, Arc<AtomicBool>) {
        let done = Arc::new(AtomicBool::new(false));
        let mut r = authed();
        r.set_auth(testing::auth());
        let d = done.clone();
        r.add_action(
            "/api/program/{id}/source",
            Arc::new(move |_: &Call<'_>| {
                d.store(true, Ordering::Relaxed);
                ("200 OK", "{}\n".to_owned())
            }),
        );
        r.add_page(
            "/guide.xml",
            "application/xml",
            Arc::new(|| Some("<tv/>".into())),
        );
        let addr = serve(free_addr(), Arc::new(r)).unwrap().addr();
        (addr, done)
    }

    /// SPEC §13.1: a route that needs the token is refused without it, with a wrong one, and
    /// with an `Authorization` field that is not `Bearer <token>` (another scheme, no
    /// credentials, two fields): 401, `WWW-Authenticate: Bearer`, the API's JSON error
    /// `unauthorized`, the same answer for each, and nothing done. With the token (the
    /// scheme in any case) it is answered. A path under `/api/` that is no route, and a
    /// method a path does not take, are 401 too without the token, and 404 and 405 with it.
    #[test]
    fn a_route_that_needs_the_token_is_refused_without_it() {
        let (addr, done) = served_with_token();
        let t = testing::TOKEN;
        let mut answers = std::collections::BTreeSet::new();
        for (req, why) in [
            ("GET /api/state".to_owned(), "no token"),
            ("HEAD /api/state".to_owned(), "no token, HEAD"),
            ("GET /api/openapi.json".to_owned(), "no token"),
            (
                "POST /api/program/news/source?force=slate".to_owned(),
                "no token",
            ),
            (
                "POST /api/program/news/source?force=slate\r\nAuthorization: Bearer nope"
                    .to_owned(),
                "a wrong token",
            ),
            (
                format!("GET /api/state\r\nAuthorization: Bearer {t}x"),
                "the token and more",
            ),
            (
                format!(
                    "GET /api/state\r\nAuthorization: Bearer {}",
                    &t[..t.len() - 1]
                ),
                "the token less its last character",
            ),
            (
                format!("GET /api/state\r\nAuthorization: Basic {t}"),
                "another scheme",
            ),
            (format!("GET /api/state\r\nAuthorization: {t}"), "no scheme"),
            (
                "GET /api/state\r\nAuthorization: Bearer".to_owned(),
                "no credentials",
            ),
            (
                "GET /api/state\r\nAuthorization: Bearer ".to_owned(),
                "empty credentials",
            ),
            (
                format!("GET /api/state\r\nAuthorization: Bearer {t}\r\nAuthorization: Bearer {t}"),
                "two fields",
            ),
            (format!("GET /api/state\r\nX-Token: {t}"), "elsewhere"),
            ("GET /api/nothing".to_owned(), "no route under /api/"),
            (
                "DELETE /healthz".to_owned(),
                "a method the path does not take",
            ),
        ] {
            let (status, head, body) = ask_with(addr, &req);
            assert_eq!(status, "HTTP/1.1 401 Unauthorized", "{why}: {req}");
            assert!(
                head.contains("\r\nWww-Authenticate: Bearer\r\n")
                    || head.contains("\r\nWWW-Authenticate: Bearer\r\n"),
                "{why}: {head}"
            );
            if !req.starts_with("HEAD ") {
                let v: serde_json::Value = serde_json::from_str(&body).unwrap();
                assert_eq!(v["error"]["code"], "unauthorized", "{why}");
                answers.insert(body);
            }
        }
        assert_eq!(
            answers.len(),
            1,
            "one answer whatever was wrong: {answers:?}"
        );
        let body = answers.into_iter().next().unwrap();
        assert!(!body.contains(t), "the answer says nothing of the token");
        crate::openapi_check::check_answer(
            "GET",
            "/api/state",
            "401 Unauthorized",
            "application/json",
            &body,
        );
        assert!(
            !done.load(Ordering::Relaxed),
            "nothing was done without the token"
        );
        // with it: answered
        for (req, want) in [
            (format!("GET /api/state\r\n{HEADER}"), "200"),
            (format!("HEAD /api/state\r\n{HEADER}"), "200"),
            (
                format!("GET /api/state\r\nAuthorization: bearer {t}"),
                "200",
            ),
            (
                format!("GET /api/state\r\nAuthorization: BEARER  {t}"),
                "200",
            ),
            (format!("GET /api/openapi.json\r\n{HEADER}"), "200"),
            (format!("GET /api/nothing\r\n{HEADER}"), "404"),
            (format!("DELETE /healthz\r\n{HEADER}"), "405"),
        ] {
            let (status, _, _) = ask_with(addr, &req);
            assert!(
                status.starts_with(&format!("HTTP/1.1 {want}")),
                "{req}: {status}"
            );
        }
        assert!(!done.load(Ordering::Relaxed));
        let (status, _, _) = ask_with(
            addr,
            &format!("POST /api/program/news/source?force=slate\r\n{HEADER}"),
        );
        assert_eq!(status, "HTTP/1.1 200 OK");
        assert!(
            done.load(Ordering::Relaxed),
            "the write was done with the token"
        );
    }

    /// SPEC §13.1: the open routes answer without a token (and a wrong one changes nothing
    /// for them): the web UI's files, `/`, the guide, `/healthz`, viewing, and where the
    /// token is, which names the file and never says the token.
    #[test]
    fn the_open_routes_answer_without_a_token() {
        let dir = tempfile::tempdir().unwrap();
        let (ui, player) = crate::http_answers::files(dir.path());
        let mut r = authed();
        r.set_auth(testing::auth());
        r.set_ui(Some(ui));
        r.add_page(
            "/guide.xml",
            "application/xml",
            Arc::new(|| Some("<tv/>".into())),
        );
        let taps = crate::tuner::Taps::default();
        let stop = Arc::new(AtomicBool::new(false));
        crate::http_answers::pumped(&taps, &stop);
        let plan = crate::config::TunerPlan {
            max_viewers: 2,
            ring_packets: 8192,
            player_dir: Some(player),
        };
        r.set_viewing(Arc::new(crate::tuner::Tuner::new(
            taps,
            Arc::new(move || plan.clone()),
            crate::http_answers::channels(),
            SeriesGroup::default(),
        )));
        let addr = serve(free_addr(), Arc::new(r)).unwrap().addr();
        for (path, want) in [
            ("/", "308"),
            ("/ui", "308"),
            ("/ui/", "200"),
            ("/ui/main.js", "200"),
            ("/player", "308"),
            ("/player/", "200"),
            ("/player/player.js", "200"),
            ("/api/channels", "200"),
            ("/guide.xml", "200"),
            ("/healthz", "200"),
            ("/api/auth", "200"),
        ] {
            for extra in ["", "\r\nAuthorization: Bearer wrong"] {
                for method in ["GET", "HEAD"] {
                    let (status, _, body) = ask_with(addr, &format!("{method} {path}{extra}"));
                    assert!(
                        status.starts_with(&format!("HTTP/1.1 {want}")),
                        "{method} {path}{extra}: {status}"
                    );
                    if path == "/api/auth" && method == "GET" {
                        assert_eq!(body, "{\"token_file\":\"/test/api-token\"}\n");
                        crate::openapi_check::check_answer(
                            "GET",
                            "/api/auth",
                            "200 OK",
                            "application/json",
                            &body,
                        );
                    }
                }
            }
        }
        // a stream, no token: its head and its first packets
        let mut s = TcpStream::connect(addr).unwrap();
        write!(s, "GET /stream/alpha HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
        let mut b = [0u8; 15];
        s.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"HTTP/1.1 200 OK");
        stop.store(true, Ordering::Relaxed);
    }

    /// `/healthz` says why the server is degraded (an experiment is set).
    #[test]
    fn degraded_health() {
        let mut r = authed();
        assert_eq!(r.health(), "ok\n");
        r.degraded("an experiment is set for e1");
        assert_eq!(r.health(), "degraded: an experiment is set for e1\n");
    }
}
