//! The modulator's supervisor (SPEC §10) in the server: `tb-eqam`'s sans-io controller driven
//! over plain HTTP/1.0 to the box's Boa server. Every request has passed `tb_eqam::screen`
//! before it reaches [`Http::send`]: this module cannot build a request of its own.
//!
//! The box is this server's whole (SPEC §10.2): mode `apply` (the default) writes back
//! whatever of its stream table and RF plan differs from the plan; `report`, a dry run, never
//! writes the web forms.
//!
//! The same thread keeps the program-table patch in the unit (SPEC §10.4), whatever the mode:
//! when the controller says a visit is due, [`unit_link::UnitLink`] carries out the telnet
//! and FTP operations the visit asks for, one visit at a time, between two web requests.
//!
//! The modulator is not trusted to answer, to answer briefly or to answer in time. A request
//! has one deadline for everything ([`REQUEST_TIMEOUT`]): the socket is only reachable through
//! [`Timed`], which gives every read and write the time left and no more. A response longer
//! than [`MAX_RESPONSE_BYTES`] is an error.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use tb_eqam::client::{ClientConfig, Next};
use tb_eqam::controller::Controller;
use tb_eqam::plan::DesiredState;
use tb_eqam::supervisor::{Action, DeviceMetrics, Sample, SupervisorConfig};
use tb_eqam::table_patch::{PatchConfig, Report, TablePatchMetrics, Verdict};
use tb_eqam::types::{Accounts, Slot};
use tb_eqam::{Method, Request, Response, TransportFailure};

use crate::control::Registry;
use crate::metrics::{Gauge, Reading};
use crate::time::Clock;

mod unit_link;
pub mod view;
pub use unit_link::UnitLink;

/// The most bytes of a response that are read: the largest body the page reader accepts
/// (`tb_eqam::html::MAX_PAGE_BYTES`) and room for the headers. A longer response is an error,
/// so the device cannot make the server hold megabytes or parse them.
const MAX_RESPONSE_BYTES: usize = tb_eqam::html::MAX_PAGE_BYTES + (16 << 10);

/// The time one request may take from connecting to the last byte of the response (30 s;
/// SPEC §10.1).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// The most of [`REQUEST_TIMEOUT`] that connecting may use.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// A connection with a deadline. The socket is private to this type, and its `Read` and
/// `Write` set the socket timeout to the time left before every call, so no read or write,
/// and no sequence of them, can last past the deadline: a peer that stalls, or that sends a
/// byte now and then, gets [`std::io::ErrorKind::TimedOut`] when the deadline comes.
struct Timed {
    stream: TcpStream,
    deadline: Instant,
}

impl Timed {
    /// Connects to `addr`, in [`CONNECT_TIMEOUT`] and before `deadline`.
    fn connect(addr: &SocketAddr, deadline: Instant) -> std::io::Result<Self> {
        let left = Self::left(deadline)?.min(CONNECT_TIMEOUT);
        Ok(Timed {
            stream: TcpStream::connect_timeout(addr, left)?,
            deadline,
        })
    }

    /// The time left before `deadline`: never zero, an error when it has passed.
    fn left(deadline: Instant) -> std::io::Result<Duration> {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            Err(std::io::ErrorKind::TimedOut.into())
        } else {
            Ok(left)
        }
    }
}

impl Read for Timed {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = Self::left(self.deadline)?;
        self.stream.set_read_timeout(Some(left))?;
        self.stream.read(buf)
    }
}

impl Write for Timed {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let left = Self::left(self.deadline)?;
        self.stream.set_write_timeout(Some(left))?;
        self.stream.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

/// The HTTP transport: one request per connection, HTTP/1.0, 30 s for the whole request, no
/// redirects.
pub struct Http {
    addr: SocketAddr,
    host: String,
    /// The time a whole request may take.
    timeout: Duration,
}

impl Http {
    /// A transport to `base` (`http://host[:port]`).
    pub fn new(base: &str) -> std::io::Result<Self> {
        let hostport = base.trim_start_matches("http://").trim_end_matches('/');
        let with_port = if hostport.contains(':') {
            hostport.to_owned()
        } else {
            format!("{hostport}:80")
        };
        let addr = with_port
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| std::io::Error::other("no address"))?;
        Ok(Http {
            addr,
            host: hostport.to_owned(),
            timeout: REQUEST_TIMEOUT,
        })
    }

    /// Sends a screened request. The call returns within the request timeout, whatever the
    /// device does.
    pub fn send(&mut self, r: &Request) -> Result<Response, TransportFailure> {
        let fail = |e: std::io::Error| match e.kind() {
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => {
                TransportFailure::Timeout
            }
            _ => TransportFailure::Connection(e.to_string()),
        };
        let mut s = Timed::connect(&self.addr, Instant::now() + self.timeout).map_err(fail)?;
        let method = match r.method() {
            Method::Get => "GET",
            Method::Post => "POST",
        };
        let mut head = format!(
            "{method} {} HTTP/1.0\r\nHost: {}\r\n",
            // The one place the session id is written out: the request line.
            r.target().wire(),
            self.host
        );
        let body = r.body();
        if let (Some(b), Some(ct)) = (&body, r.content_type()) {
            head.push_str(&format!(
                "Content-Type: {ct}\r\nContent-Length: {}\r\n",
                b.len()
            ));
        }
        head.push_str("\r\n");
        s.write_all(head.as_bytes()).map_err(fail)?;
        if let Some(b) = &body {
            s.write_all(b).map_err(fail)?;
        }
        let mut raw = Vec::new();
        let mut buf = [0u8; 16 << 10];
        loop {
            if raw.len() > MAX_RESPONSE_BYTES {
                return Err(TransportFailure::Connection(format!(
                    "response longer than {MAX_RESPONSE_BYTES} bytes"
                )));
            }
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => raw.extend_from_slice(&buf[..n]),
                Err(e) => return Err(fail(e)),
            }
        }
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or_else(|| TransportFailure::Connection("no end of headers".into()))?;
        let status_line = String::from_utf8_lossy(&raw[..split.min(64)]).into_owned();
        let status = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse::<u16>().ok())
            .ok_or_else(|| {
                TransportFailure::Connection(format!("bad status line {status_line:?}"))
            })?;
        Ok(Response {
            status,
            body: raw[split + 4..].to_vec(),
        })
    }
}

/// Key of one device series: name and labels.
type SeriesKey = (&'static str, Vec<(&'static str, String)>);

/// The device metrics for the control API: every series [`tb_eqam::supervisor::DeviceMetrics`]
/// can report, plus the alarm count. A series the box has not reported yet has nothing
/// measured, not 0 (an RF module not yet read is not "unlocked"). The per-carrier series are
/// registered for all 16 slots, and only those of the slots the desired state assigns a
/// stream are set ([`DeviceGauges::set`]); the others have nothing, so a carrier a reload
/// adds has its series and one it takes off has none.
#[derive(Debug, Clone, Default)]
pub struct DeviceGauges {
    series: HashMap<SeriesKey, (Reading, Option<Slot>)>,
    /// `device_alarms_total`: alarms raised since start.
    alarms: Gauge,
    /// The supervisor as the control API and the watcher see it (SPEC §13.7.1).
    pub view: view::ModulatorView,
}

impl DeviceGauges {
    /// Registers the series.
    pub fn register(reg: &mut Registry) -> Self {
        let mut all = DeviceMetrics {
            uptime_seconds: Some(0),
            rf_locked: [Some(false); 4],
            seconds_since_table_reset: Some(0),
            temperature_tenths_f: Some(0),
            table_patch: TablePatchMetrics {
                in_place: Some(false),
                seconds_since_check: Some(0),
                seconds_since_write: Some(0),
                ..TablePatchMetrics::default()
            },
            ..DeviceMetrics::default()
        };
        for s in Slot::all() {
            let i = s.index();
            all.input_present[i] = Some(false);
            all.bitrate_bps[i] = Some(0);
            all.overflow_total[i] = Some(0);
            all.timestamp_errors[i] = Some(0);
            all.ts_sync_errors[i] = Some(0);
        }
        let series = all
            .samples(&Default::default())
            .into_iter()
            .map(|x| {
                let g = reg.reading(x.name, x.labels.clone());
                let slot = x
                    .labels
                    .iter()
                    .find(|(k, _)| *k == "carrier")
                    .and_then(|(_, v)| v.parse::<u8>().ok())
                    .and_then(|n| Slot::new(n).ok());
                ((x.name, x.labels), (g, slot))
            })
            .collect();
        DeviceGauges {
            series,
            alarms: reg.gauge("device_alarms_total", vec![]),
            view: view::ModulatorView::default(),
        }
    }

    /// Every series back to nothing measured, the alarm count to 0: no supervisor runs, or a
    /// new one starts.
    fn clear(&self) {
        for (g, _) in self.series.values() {
            g.clear();
        }
        self.alarms.set(0);
        self.view.set(None);
    }

    /// Copies the samples into the registered series: a carrier's only for the slots
    /// `assigned` (the desired state's), the other slots' cleared; others are ignored. A
    /// series of the program-table patch that has no sample has nothing again (the patch
    /// turned off: whether it is in place is not known any more).
    fn set(&self, samples: Vec<Sample>, assigned: &std::collections::BTreeSet<Slot>) {
        for ((name, labels), (g, slot)) in &self.series {
            let gone = name.starts_with("device_table_patch_")
                && !samples
                    .iter()
                    .any(|x| x.name == *name && x.labels == *labels);
            if gone || slot.is_some_and(|s| !assigned.contains(&s)) {
                g.clear();
            }
        }
        for x in samples {
            if let Some((g, slot)) = self.series.get(&(x.name, x.labels))
                && slot.is_none_or(|s| assigned.contains(&s))
            {
                // Every device value is a count, a flag or a positive reading.
                g.set(x.value.max(0.0) as u64);
            }
        }
    }
}

/// The supervisor's series as the registry has them: there while a supervisor is configured,
/// and not while the modulator is off (a reload turns it on and off).
#[derive(Debug, Clone)]
pub struct DeviceSeries {
    group: crate::control::SeriesGroup,
    series: Vec<crate::control::Series>,
    gauges: DeviceGauges,
}

impl DeviceSeries {
    /// The supervisor's series ([`DeviceGauges`], and `device_paused` of `pause`), to be
    /// shown in `group` (the registry's own series, [`Registry::handle`]).
    pub fn new(group: crate::control::SeriesGroup, pause: &DevicePause) -> Self {
        let mut own = Registry::default();
        let gauges = DeviceGauges::register(&mut own);
        let p = pause.clone();
        own.add(
            "device_paused",
            vec![],
            crate::control::Value::Probe(std::sync::Arc::new(move || {
                u64::from(p.until().is_some())
            })),
        );
        DeviceSeries {
            group,
            series: own.series(),
            gauges,
        }
    }

    /// The gauges the supervisor's thread sets.
    pub fn gauges(&self) -> DeviceGauges {
        self.gauges.clone()
    }

    /// Puts the series in the registry (`on`), or takes them out.
    pub fn show(&self, on: bool) {
        let values: Vec<crate::control::Value> =
            self.series.iter().map(|s| s.value.clone()).collect();
        self.group.retire_values(&values);
        if on {
            self.group.add(self.series.clone());
        }
    }
}

/// The time a logout may take when the thread stops: a stop must not wait for a device that
/// does not answer.
const LOGOUT_TIMEOUT: Duration = Duration::from_secs(3);

/// The transport and the controller of one run. Dropping it logs the sessions out: the
/// device admits four logins of the read-only account at a time and keeps each for its idle
/// timeout (15 min), so a server that only went away would use one up at every start, and the
/// fifth start in a quarter of an hour would find none (docs/EQAM-420B.md); an
/// Administrator's visit cut short would hold the box's one Administrator session. The drop
/// runs when the thread is told to stop, when it returns early and when it panics.
struct Link {
    http: Http,
    ctl: Controller,
    t0: Instant,
}

impl Drop for Link {
    fn drop(&mut self) {
        let bye = self.ctl.end(self.t0.elapsed());
        log_out(&mut self.http, &bye);
    }
}

/// Sends the logout requests `bye`, each in [`LOGOUT_TIMEOUT`].
fn log_out(http: &mut Http, bye: &[Request]) {
    http.timeout = LOGOUT_TIMEOUT;
    for req in bye {
        match http.send(req) {
            Ok(_) => tracing::info!("device: logged out"),
            Err(e) => tracing::warn!("device: logout not sent: {e:?}"),
        }
    }
}

/// A pause of the supervisor asked for through the control API (`POST /api/modulator/pause`,
/// SPEC §13.1): until when it neither writes to the modulator nor logs in as its
/// Administrator (nor polls, when it polls as the Administrator), so a person can work at
/// the box's web UI. Shared between the control thread and the supervisor's.
#[derive(Debug, Clone, Default)]
pub struct DevicePause(std::sync::Arc<std::sync::Mutex<Option<Instant>>>);

/// `[modulator.program_table]` as the supervisor's thread takes it (SPEC §10.4): the
/// program-table patch's settings, and when a table not known to be cleared is an alarm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableSettings {
    /// The patch: kept in the unit or not, and how often it is checked.
    pub patch: PatchConfig,
    /// The alarm's limit (`None`: no alarm).
    pub uncleared_limit: Option<Duration>,
}

impl TableSettings {
    /// The settings of a plan.
    pub fn of(d: &crate::config::DevicePlan) -> Self {
        TableSettings {
            patch: d.table_patch,
            uncleared_limit: d.supervisor.table_uncleared_limit,
        }
    }
}

/// What the supervisor is to keep, as the running plan has it, each with its generation.
#[derive(Debug, Clone)]
struct Wanted {
    desired: (u64, DesiredState),
    table: (u64, TableSettings),
}

/// The supervisor's desired state, as the running plan has it: a reload that changes the
/// programs a carrier's stream carries (what the box's Stream Info should list, SPEC §10.2,
/// §13.4) replaces it, and the supervisor (or the one started again in its place) takes the
/// newest. Nothing is written to the box for it: Stream Info is read, not written. The
/// program table's settings ([`TableSettings`]) follow a reload the same way.
#[derive(Debug, Clone)]
pub struct DeviceDesired(std::sync::Arc<std::sync::Mutex<Wanted>>);

impl DeviceDesired {
    /// The state at start.
    pub fn new(d: DesiredState, table: TableSettings) -> Self {
        DeviceDesired(std::sync::Arc::new(std::sync::Mutex::new(Wanted {
            desired: (0, d),
            table: (0, table),
        })))
    }

    fn wanted(&self) -> std::sync::MutexGuard<'_, Wanted> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Replaces it (a reload).
    pub fn set(&self, d: DesiredState) {
        let mut g = self.wanted();
        g.desired = (g.desired.0 + 1, d);
    }

    /// Its generation and the state.
    pub fn get(&self) -> (u64, DesiredState) {
        self.wanted().desired.clone()
    }

    /// The state, if newer than generation `seen`.
    pub fn newer(&self, seen: u64) -> Option<(u64, DesiredState)> {
        let g = self.wanted();
        (g.desired.0 > seen).then(|| g.desired.clone())
    }

    /// Replaces the program table's settings (a reload).
    pub fn set_table(&self, t: TableSettings) {
        let mut g = self.wanted();
        g.table = (g.table.0 + 1, t);
    }

    /// The program table's settings and their generation.
    pub fn table(&self) -> (u64, TableSettings) {
        self.wanted().table
    }
}

/// What the supervisor's thread runs, as the running plan has it (`[modulator]`): a
/// supervisor with its settings and desired state, or none (the modulator is off). A reload
/// that changes how the modulator is reached or supervised (its address, mode, RF plan,
/// credentials file; on and off) replaces it whole (SPEC §13.4, §10.2): the thread ends the
/// supervisor it runs, which logs its session out, and starts one with the new settings
/// exactly as a start of the server does ([`supervise`]).
///
/// So a reload writes nothing to the box that a restart with the same file would not: the
/// new supervisor begins as one begins at a start, with no drift confirmed and nothing
/// read; every guard of `tb_eqam::supervisor` stands between it and a write (report mode
/// writes nothing; apply mode writes the box back to the plan after `confirm_polls` polls,
/// within the write limits, and stops writing at a write that does not read back).
#[derive(Debug, Clone, Default)]
pub struct Supervision {
    job: std::sync::Arc<std::sync::Mutex<(u64, Option<Job>)>>,
    writes: DeviceWrites,
}

/// A supervisor to run: what it is started with, and its desired state.
type Job = (Supervised, DeviceDesired);

impl Supervision {
    /// The supervisor of the start (`None`: the modulator is off).
    pub fn new(job: Option<Job>) -> Self {
        Supervision {
            job: std::sync::Arc::new(std::sync::Mutex::new((0, job))),
            writes: DeviceWrites::default(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, (u64, Option<Job>)> {
        self.job.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Replaces the supervisor whole (a reload; `None`: it stops and none is started). A
    /// halt of the old one's writes ends with it: the new one starts with none.
    pub fn replace(&self, job: Option<Job>) {
        let mut g = self.lock();
        *g = (g.0 + 1, job);
        self.writes.publish(None);
        self.writes.take_resume();
    }

    /// The running supervisor's writes: why they halted, and the operator's resume.
    pub fn writes(&self) -> DeviceWrites {
        self.writes.clone()
    }

    /// Its generation (one more per [`Supervision::replace`]) and the supervisor to run.
    pub fn get(&self) -> (u64, Option<Job>) {
        self.lock().clone()
    }

    /// The generation alone.
    pub fn generation(&self) -> u64 {
        self.lock().0
    }

    /// Whether a supervisor is to run.
    pub fn is_on(&self) -> bool {
        self.lock().1.is_some()
    }

    /// Gives the running supervisor a new desired state ([`DeviceDesired::set`]); nothing
    /// when there is none.
    pub fn set(&self, d: DesiredState) {
        if let Some((_, want)) = &self.lock().1 {
            want.set(d);
        }
    }

    /// Gives the running supervisor the program table's settings
    /// ([`DeviceDesired::set_table`]); nothing when there is none.
    pub fn set_table(&self, t: TableSettings) {
        if let Some((_, want)) = &self.lock().1 {
            want.set_table(t);
        }
    }
}

/// The supervisor's thread for the life of the server: runs the supervisor [`Supervision`]
/// names, and when a reload replaces it, ends that one (its session logged out) and runs
/// the new one; with none, waits. Returns when the clock stops, and when a supervisor
/// ended by itself (it could not start): the caller starts this again after a wait
/// (`Crew::respawn`).
pub fn supervise(sup: &Supervision, gauges: &DeviceGauges, pause: &DevicePause, clock: &dyn Clock) {
    while !clock.stopping() {
        let (generation, job) = sup.get();
        let replaced = || sup.generation() != generation;
        match job {
            Some((setup, want)) => {
                let writes = sup.writes();
                run_until(
                    setup,
                    &want,
                    gauges.clone(),
                    pause,
                    &writes,
                    clock,
                    &replaced,
                );
                writes.publish(None);
                // (what the old supervisor measured is not the new one's)
                gauges.clear();
                if !replaced() {
                    return;
                }
                tracing::info!("device: the supervisor's settings follow a reload");
            }
            None => {
                while !clock.stopping() && !replaced() {
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
    }
}

/// The supervisor's writes as the control API sees them (SPEC §10.2 guard 5): why they are
/// halted, as the supervisor's thread last published it, and a resume an operator asked for
/// (`POST /api/modulator/writes/resume`), which the thread takes between two requests. A
/// halt is not a pause ([`DevicePause`]): a pause stops reading and writing for a person at
/// the box and ends by itself; a halt stops only writing, because the box did not take a
/// write, and ends only when a person asks.
#[derive(Debug, Clone, Default)]
pub struct DeviceWrites(std::sync::Arc<std::sync::Mutex<WritesState>>);

#[derive(Debug, Default)]
struct WritesState {
    /// Why writes are halted (the JSON of [`halt_view`]), `None` while they are not.
    halted: Option<serde_json::Value>,
    /// A resume asked for and not yet taken.
    resume: bool,
}

impl DeviceWrites {
    fn state(&self) -> std::sync::MutexGuard<'_, WritesState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Why writes are halted, while they are: `reason` (`write_failed`,
    /// `same_drift_returned`), `form` (`statusedit`, `qamconfig`), `outcome`, `error`,
    /// `posts`, `mismatches` (each `what`, `expected`, `observed`: the values the write
    /// meant and the box read back, or the drift that kept returning) and `since_unix`.
    pub fn halted(&self) -> Option<serde_json::Value> {
        self.state().halted.clone()
    }

    /// Asks the supervisor's thread to resume its writes; `false` (and nothing asked) when
    /// they are not halted.
    pub fn resume(&self) -> bool {
        let mut s = self.state();
        s.resume = s.halted.is_some();
        s.resume
    }

    /// Whether a resume was asked for (and not yet taken).
    pub fn resume_asked(&self) -> bool {
        self.state().resume
    }

    fn publish(&self, halted: Option<serde_json::Value>) {
        self.state().halted = halted;
    }

    fn take_resume(&self) -> bool {
        std::mem::take(&mut self.state().resume)
    }
}

/// The JSON of a halt ([`DeviceWrites::halted`]), halted since `since_unix`.
fn halt_view(h: &tb_eqam::supervisor::HaltReason, since_unix: i64) -> serde_json::Value {
    use tb_eqam::supervisor::HaltReason;
    use tb_eqam::write::{WriteError, WriteOutcome};
    let items = |mm: &[tb_eqam::write::Mismatch]| -> Vec<serde_json::Value> {
        mm.iter()
            .map(|m| {
                serde_json::json!({
                    "what": m.what, "expected": m.expected, "observed": m.observed,
                })
            })
            .collect()
    };
    match h {
        HaltReason::SameDriftReturned { kind, drift } => serde_json::json!({
            "reason": "same_drift_returned",
            "form": kind.as_str(),
            "outcome": null,
            "error": "the same drift came back after every write: something else changes the box",
            "posts": null,
            "mismatches": items(drift),
            "since_unix": since_unix,
        }),
        HaltReason::WriteFailed(r) => {
            let (outcome, e) = match &r.outcome {
                WriteOutcome::Failed(e) => ("failed", Some(e)),
                WriteOutcome::Aborted(e) => ("aborted", Some(e)),
                WriteOutcome::Verified | WriteOutcome::AlreadyInPlace => ("verified", None),
            };
            let mm = match e {
                Some(WriteError::ReadBack(mm)) => items(mm),
                _ => Vec::new(),
            };
            serde_json::json!({
                "reason": "write_failed",
                "form": r.kind.as_str(),
                "outcome": outcome,
                "error": e.map(ToString::to_string),
                "posts": r.posts,
                "mismatches": mm,
                "since_unix": since_unix,
            })
        }
    }
}

/// What the supervisor's thread is started with.
#[derive(Debug, Clone)]
pub struct Supervised {
    /// The web interface, `http://host[:port]`.
    pub base: String,
    /// The accounts: the pages are polled with the read-only one where there is one; the
    /// Administrator writes, checks the configuration mode, and keeps the program-table
    /// patch over telnet and FTP.
    pub accounts: Accounts,
    /// The supervisor's settings.
    pub supervisor: SupervisorConfig,
    /// The unit's telnet and FTP addresses, when they are not ports 23 and 21 of the web
    /// interface's host (a test's).
    pub unit: Option<(SocketAddr, SocketAddr)>,
}

/// Logs what a visit for the program-table patch found. A visit that found the patch in
/// place and the table cleared, and wrote nothing, is routine. A visit that wrote says so
/// and does not call the table cleared (its write has its own line, and its effect is the
/// next visit's to see). A refusal or a failure is a warning here too (the alarm, raised
/// once, is the controller's).
fn log_visit(report: &Report, took: Duration) {
    let table = report.table();
    let ev = tb_telemetry::wide!(
        "device.table_patch_visit",
        verdict = format!("{:?}", report.verdict()),
        wrote = report.wrote().is_some(),
        left_behind = report.left_behind(),
        ms = took.as_millis() as u64,
    );
    if let Some(t) = table {
        ev.set("largest_counter", t.largest_counter)
            .set("past_end_bytes", t.past_end_bytes)
            .set("past_block", t.past_block);
    }
    let tidy = matches!(report.verdict(), Verdict::InPlace) && !report.left_behind();
    if tidy && report.confirms_cleared() {
        tracing::info!(
            "device: program-table patch in place, the table cleared ({} ms)",
            took.as_millis()
        );
    } else if tidy && report.wrote().is_some() {
        tracing::info!(
            "device: program-table patch written by this visit, its effect to be seen by the \
             next ({} ms)",
            took.as_millis()
        );
    } else {
        ev.level(tracing::Level::WARN);
        tracing::warn!(
            "device: program-table patch visit: {:?}, table {table:?}, file left in /tmp: {} \
             ({} ms)",
            report.verdict(),
            report.left_behind(),
            took.as_millis()
        );
    }
    ev.emit();
}

impl DevicePause {
    /// Pauses for `d` from now (a pause in force is replaced); returns its end.
    pub fn pause_for(&self, d: Duration) -> Instant {
        let until = Instant::now() + d;
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(until);
        until
    }

    /// Ends the pause now.
    pub fn resume(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// The pause's end, while one is in force.
    pub fn until(&self) -> Option<Instant> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .filter(|u| *u > Instant::now())
    }
}

/// Runs the controller until the clock stops, then logs out; `pause` is the control API's
/// pause.
pub fn run(
    setup: Supervised,
    want_desired: &DeviceDesired,
    gauges: DeviceGauges,
    pause: &DevicePause,
    clock: &dyn Clock,
) {
    run_until(
        setup,
        want_desired,
        gauges,
        pause,
        &DeviceWrites::default(),
        clock,
        &|| false,
    );
}

/// [`run`], which also ends (and logs out) once `replaced` says the supervisor's settings
/// have been replaced: looked at between two requests, and every half second while it waits.
fn run_until(
    setup: Supervised,
    want_desired: &DeviceDesired,
    gauges: DeviceGauges,
    pause: &DevicePause,
    writes: &DeviceWrites,
    clock: &dyn Clock,
    replaced: &dyn Fn() -> bool,
) {
    let Supervised {
        base,
        accounts,
        supervisor,
        unit,
    } = setup;
    let (mut seen, desired) = want_desired.get();
    let (mut seen_table, table) = want_desired.table();
    let admin = accounts.admin.username().to_owned();
    match &accounts.read_only {
        Some(r) => tracing::info!(
            "device: polls as {}, writes as {admin}; {admin} logs in only to write and to \
             check the configuration mode",
            r.username()
        ),
        None => tracing::warn!(
            "device: no read-only account in the credentials file (lines 3 and 4): polls and \
             writes as {admin}, holding the box's one Administrator session"
        ),
    }
    // The telnet and FTP side, for the program-table patch. Its drop closes a session that
    // is open, however this function ends.
    let mut unit = match unit {
        Some((telnet, ftp)) => Some(UnitLink::at(telnet, ftp)),
        None => match UnitLink::new(&base) {
            Ok(u) => Some(u),
            Err(e) => {
                tracing::error!(base, "device: telnet and FTP: {e}");
                None
            }
        },
    };
    // the slots whose series are set (a reload's carriers added and taken off move them)
    let mut assigned = desired.streams.assigned();
    let http = match Http::new(&base) {
        Ok(h) => h,
        Err(e) => {
            tracing::error!(base, "device: {e}");
            return;
        }
    };
    let t0 = Instant::now();
    let read_only_polls = accounts.polls_read_only();
    let ctl = Controller::new(
        accounts,
        ClientConfig::default(),
        SupervisorConfig {
            table_uncleared_limit: table.uncleared_limit,
            ..supervisor
        },
        desired,
        t0.elapsed(),
    )
    .with_table_patch(table.patch, t0.elapsed());
    // From here the transport and the controller are reached through the link, which logs
    // out when this function ends, however it ends.
    let mut link = Link { http, ctl, t0 };
    let Link { http, ctl, .. } = &mut link;
    let mut alarms = 0u64;
    let notes = gauges.view.clone();
    let mut log = |actions: Vec<Action>| {
        for a in actions {
            match &a {
                Action::Alarm(al) => {
                    alarms += 1;
                    // A write that failed, or did not read back, stops the supervisor's
                    // writes until a person resumes them: an error, not a warning.
                    let stops = matches!(
                        al,
                        tb_eqam::supervisor::Alarm::WritesHalted(_)
                            | tb_eqam::supervisor::Alarm::WriteAborted(_)
                    );
                    if stops {
                        tracing::error!("device alarm: {al:?}");
                    } else {
                        tracing::warn!("device alarm: {al:?}");
                    }
                    let detail = format!("{al:?}");
                    let kind = detail
                        .split(['(', ' ', '{'])
                        .next()
                        .unwrap_or("")
                        .to_owned();
                    let ev = tb_telemetry::wide!("device.alarm", alarm = kind, detail = detail);
                    ev.level(if stops {
                        tracing::Level::ERROR
                    } else {
                        tracing::Level::WARN
                    });
                    ev.emit();
                }
                Action::Clear(k) => {
                    tracing::info!("device alarm cleared: {k:?}");
                    tb_telemetry::wide!("device.alarm_cleared", alarm = format!("{k:?}")).emit();
                }
                Action::WriteLogged(w) => {
                    use tb_eqam::write::WriteOutcome;
                    let (level, line) = view::write_line(w);
                    notes.note(level, line);
                    let failed = matches!(
                        w.outcome,
                        WriteOutcome::Aborted(_) | WriteOutcome::Failed(_)
                    );
                    if failed {
                        tracing::error!("device write FAILED: {w:?}");
                    } else {
                        tracing::warn!("device write: {w:?}");
                    }
                    let ev = tb_telemetry::wide!(
                        "device.write",
                        form = w.kind.as_str(),
                        failed = failed,
                        detail = format!("{w:?}")
                    );
                    ev.level(if failed {
                        tracing::Level::ERROR
                    } else {
                        tracing::Level::WARN
                    });
                    ev.emit();
                }
                Action::EventLogLine(l) => {
                    tb_telemetry::wide!(
                        "device.event_log",
                        time = l.time().to_owned(),
                        severity = format!("{:?}", l.severity()),
                        message = l.message().to_owned(),
                    )
                    .emit();
                }
                Action::RateLimited { until } => {
                    tracing::info!("device write held back until {until:?}")
                }
                Action::TablePatchWritten { wrote, table } => {
                    // The one write this server makes to the unit's memory, said once.
                    let (largest, past_end) =
                        table.map_or((0, 0), |t| (t.largest_counter, t.past_end_bytes));
                    tracing::warn!(
                        "device write: program-table patch: {:#010x} over {:#010x} at {:#x} in \
                         the running mux_sync (the table's largest counter was {largest}, its \
                         writes {past_end} bytes past the table's end)",
                        wrote.new,
                        wrote.old,
                        wrote.site
                    );
                    let ev = tb_telemetry::wide!(
                        "device.table_patch_write",
                        site = format!("{:#x}", wrote.site),
                        old = format!("{:#010x}", wrote.old),
                        new = format!("{:#010x}", wrote.new),
                        largest_counter = largest,
                        past_end_bytes = past_end,
                    );
                    ev.level(tracing::Level::WARN);
                    ev.emit();
                }
                Action::Job(_) => {}
            }
        }
        alarms
    };
    // the control API's pause, as the supervisor was last told it
    let mut paused: Option<Instant> = None;
    // when the writes halted (Unix seconds), while they are
    let mut halted_since: Option<i64> = None;
    while !clock.stopping() && !replaced() {
        let now = t0.elapsed();
        // an operator's resume of halted writes (SPEC §10.2 guard 5): the reconcile is
        // tried again at once, within the write limits
        if writes.take_resume() && ctl.supervisor().halted().is_some() {
            let why = format!("{:?}", ctl.supervisor().halted());
            let acts = ctl.supervisor_mut().resume_writes();
            gauges.alarms.set(log(acts));
            tracing::warn!("device: writes resumed by the operator (they had halted: {why})");
            gauges.view.note(
                crate::alarms::Level::Info,
                "modulator writes resumed by the operator".to_owned(),
            );
        }
        // (a reload's desired state: the programs each stream carries, SPEC §13.4)
        if let Some((g, d)) = want_desired.newer(seen) {
            seen = g;
            assigned = d.streams.assigned();
            ctl.supervisor_mut().set_desired(d, now);
            tracing::info!("device: the desired state follows a reload");
        }
        // (a reload's [modulator.program_table])
        let (g, t) = want_desired.table();
        if g > seen_table {
            seen_table = g;
            let mut acts = ctl.set_table_patch(t.patch, now);
            acts.extend(
                ctl.supervisor_mut()
                    .set_table_uncleared_limit(t.uncleared_limit),
            );
            gauges.alarms.set(log(acts));
            tracing::info!(
                patch = t.patch.enabled,
                check_interval_s = t.patch.check_interval.as_secs(),
                alarm_after_s = t.uncleared_limit.map(|d| d.as_secs()),
                "device: the program table's settings follow a reload"
            );
        }
        let want = pause.until();
        if want != paused {
            // (a pause that ended, or was ended, is one until now: the next tick lifts it)
            let until = want.map_or(now, |u| now + u.saturating_duration_since(Instant::now()));
            ctl.supervisor_mut().pause(until);
            let held = if read_only_polls {
                "no writes, no Administrator logins; polls go on"
            } else {
                "no polls, no writes"
            };
            tracing::warn!(
                paused_s =
                    want.map_or(0, |u| u.saturating_duration_since(Instant::now()).as_secs()),
                "device: {}",
                if want.is_some() {
                    format!("supervisor paused ({held})")
                } else {
                    "supervisor resumed".to_owned()
                }
            );
            gauges.view.note(
                crate::alarms::Level::Info,
                match want {
                    Some(u) => format!(
                        "modulator supervisor paused for {} s ({held})",
                        u.saturating_duration_since(Instant::now()).as_secs()
                    ),
                    None => "modulator supervisor resumed".to_owned(),
                },
            );
            paused = want;
        }
        let step = ctl.next(now);
        let n = log(step.actions);
        gauges.alarms.set(n);
        let wait = match step.next {
            Next::Send(req) => {
                // The kind, not the target: the target's query carries the session id
                // (and a `Target` would print it redacted anyway).
                tracing::debug!(kind = ?req.kind(), "device request");
                let ev = tb_telemetry::wide!(
                    "device.request",
                    method = format!("{:?}", req.method()),
                    kind = format!("{:?}", req.kind()),
                );
                let res = http.send(req);
                match &res {
                    Ok(r) => {
                        ev.set("status", r.status).set("bytes", r.body.len());
                        if r.status >= 400 {
                            ev.outcome("http_error").level(tracing::Level::WARN);
                        }
                    }
                    Err(e) => {
                        ev.outcome("transport").set("error", format!("{e:?}"));
                        ev.level(tracing::Level::WARN);
                    }
                }
                drop(ev);
                let acts = ctl.on_response(t0.elapsed(), res);
                gauges.alarms.set(log(acts));
                None
            }
            Next::WaitUntil(t) => Some(t.saturating_sub(now)),
            Next::Idle | Next::AwaitingResponse => Some(Duration::from_secs(1)),
        };
        // A visit for the program-table patch, when one is due: the whole of it here,
        // between two web requests (a few seconds; it ends early when the server stops).
        if let Some(link) = unit.as_mut()
            && let Some(visit) = ctl.table_patch_run(t0.elapsed())
        {
            let began = Instant::now();
            let report = link.visit(visit, &|| clock.stopping() || replaced());
            log_visit(&report, began.elapsed());
            let acts = ctl.table_patch_finished(t0.elapsed(), &report);
            gauges.alarms.set(log(acts));
        }
        gauges.set(
            ctl.supervisor().metrics().samples(ctl.client().refused()),
            &assigned,
        );
        // why the writes are halted, as the control API shows it (`/api/state`'s
        // `modulator_writes`, `/api/modulator`'s `halted`)
        match ctl.supervisor().halted() {
            Some(h) => {
                let since = *halted_since.get_or_insert_with(|| {
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs() as i64)
                });
                writes.publish(Some(halt_view(h, since)));
            }
            None => {
                halted_since = None;
                writes.publish(None);
            }
        }
        gauges.view.set(Some(view::snapshot(
            ctl.supervisor(),
            &want_desired.get().1,
            &base,
            pause.until(),
            view::Writes {
                halted: writes.halted(),
                resume_asked: writes.resume_asked(),
            },
            t0.elapsed(),
        )));
        if let Some(d) = wait {
            std::thread::sleep(d.min(Duration::from_millis(500)));
        }
    }
}

/// The client and a supervisor that is never advanced, for `--check --device`: the
/// supervisor only compares what the client reads, so it asks for no read and no write. Its
/// drop logs the session out.
struct Look {
    http: Http,
    client: tb_eqam::client::Client,
    sup: tb_eqam::supervisor::Supervisor,
    t0: Instant,
}

impl Drop for Look {
    fn drop(&mut self) {
        let bye = self.client.end(self.t0.elapsed());
        log_out(&mut self.http, &bye);
    }
}

/// `--check --device`: logs in to the modulator (with the read-only account where the
/// credentials file has one), reads the status page and the four RF module pages, logs out,
/// and returns which account polls and which writes, and what the supervisor would write
/// there now, value by value: the whole box is compared with the plan. With the
/// program-table patch on, it then looks at the patch over telnet and FTP as the
/// Administrator, with a visit that has no writing step, and says whether the server would
/// write it. Nothing is written, and no Administrator logs in to the web interface. `unit`
/// is as in [`Supervised`].
pub fn dry_run(
    plan: &crate::config::DevicePlan,
    accounts: Accounts,
    unit: Option<(SocketAddr, SocketAddr)>,
    limit: Duration,
) -> anyhow::Result<String> {
    use tb_eqam::client::{Client, Job};
    use tb_eqam::request::ReadPage;
    use tb_eqam::supervisor::{Alarm, Supervisor};
    use tb_eqam::types::RfModule;
    use tb_eqam::write::WriteKind;
    let http = Http::new(&plan.base_url)
        .map_err(|e| anyhow::anyhow!("modulator {}: {e}", plan.base_url))?;
    let admin = accounts.admin.clone();
    let accounts_line = accounts_line(&accounts);
    let t0 = Instant::now();
    let mut look = Look {
        http,
        client: Client::new(accounts, ClientConfig::default()),
        sup: Supervisor::new(plan.supervisor.clone(), plan.desired.clone(), t0.elapsed()),
        t0,
    };
    let pages: Vec<ReadPage> = std::iter::once(ReadPage::Status)
        .chain(RfModule::all().map(ReadPage::QamConfig))
        .collect();
    for p in &pages {
        look.client.submit(Job::Read(*p));
    }
    let mut alarms = Vec::new();
    while !pages.iter().all(|p| look.sup.has_read(*p)) {
        if t0.elapsed() > limit {
            anyhow::bail!(
                "modulator {}: the pages were not all read in {} s (alarms: {alarms:?})",
                plan.base_url,
                limit.as_secs()
            );
        }
        let Look {
            http, client, sup, ..
        } = &mut look;
        let mut events = client.drain_events();
        match client.next(t0.elapsed()) {
            Next::Send(req) => {
                let res = http.send(req);
                events.extend(client.on_response(t0.elapsed(), res));
            }
            Next::Idle => anyhow::bail!(
                "modulator {}: the pages could not be read (alarms: {alarms:?})",
                plan.base_url
            ),
            _ => std::thread::sleep(Duration::from_millis(100)),
        }
        for ev in events {
            alarms.extend(
                sup.on_event(t0.elapsed(), ev)
                    .into_iter()
                    .filter_map(|a| match a {
                        Action::Alarm(a) => Some(a),
                        _ => None,
                    }),
            );
        }
        if let Some(a) = alarms
            .iter()
            .find(|a| matches!(a, Alarm::LoginRejected | Alarm::NoLoginLeft))
        {
            anyhow::bail!("modulator {}: {a:?}", plan.base_url);
        }
    }
    let drift = look.sup.drift();
    let mut out = format!("modulator {}: read\n{accounts_line}\n", plan.base_url);
    for (k, form, what) in [
        (
            WriteKind::RfPlan,
            "qamconfig.cgi",
            "RF plan (modules 1, 2, 3, 4 in order)",
        ),
        (
            WriteKind::StreamTable,
            "statusedit.cgi",
            "stream table (all 16 slots)",
        ),
    ] {
        let items: Vec<String> = drift
            .iter()
            .filter(|(kind, _)| *kind == k)
            .map(|(_, m)| format!("  {}: {:?} -> {:?}", m.what, m.observed, m.expected))
            .collect();
        if items.is_empty() {
            out += &format!("{what}: as configured; apply writes nothing\n");
            continue;
        }
        out += &format!("{what}: apply would post {form} with:\n");
        out += &items.join("\n");
        out.push('\n');
    }
    for a in alarms {
        if let Alarm::NotMpts(m) = a {
            out += &format!(
                "the box is in {m:?} mode, not MPTS: apply writes nothing until it is set to \
                 MPTS by hand (SPEC §10.3)\n"
            );
        }
    }
    drop(look);
    out += &match plan.table_patch.enabled {
        false => "program-table patch: off ([modulator.program_table] patch = false)\n".into(),
        true => {
            let mut unit = match unit {
                Some((telnet, ftp)) => UnitLink::at(telnet, ftp),
                None => UnitLink::new(&plan.base_url)
                    .map_err(|e| anyhow::anyhow!("modulator {}: {e}", plan.base_url))?,
            };
            let look = tb_eqam::table_patch::Run::new(admin, tb_eqam::table_patch::Intent::Check);
            patch_line(&unit.visit(look, &|| false))
        }
    };
    Ok(out)
}

/// Which account polls and which writes (`--check --device`, `--check`).
pub fn accounts_line(a: &Accounts) -> String {
    let admin = a.admin.username();
    match &a.read_only {
        Some(r) => format!(
            "polls as {:?}; writes as {admin:?}, logged in only to write and to check the \
             configuration mode",
            r.username()
        ),
        None => format!(
            "polls and writes as {admin:?} (no read-only account on lines 3 and 4): holds the \
             box's one Administrator session"
        ),
    }
}

/// What a look at the program-table patch found, for `--check --device`.
fn patch_line(report: &Report) -> String {
    let table = match report.table() {
        Some(t) if t.cleared() => "the table is cleared".to_owned(),
        Some(t) => format!(
            "the table's largest counter is {} (a cleared table has at most 16), its writes \
             {} bytes past the table's end{}",
            t.largest_counter,
            t.past_end_bytes,
            if t.past_block {
                ", PAST THE 256 KB BLOCK it sits in"
            } else {
                ""
            }
        ),
        None => "the table was not read".to_owned(),
    };
    let left = if report.left_behind() {
        "; /tmp/pokeword could NOT be removed from the box"
    } else {
        ""
    };
    match report.verdict() {
        Verdict::InPlace => {
            format!(
                "program-table patch: in place; {table}; the server would write nothing{left}\n"
            )
        }
        Verdict::Unpatched => format!(
            "program-table patch: NOT in place (the firmware's instruction is there, every \
             guard holds); {table}; the server would write one word{left}\n"
        ),
        Verdict::Refused(r) => format!(
            "program-table patch: a guard does not hold: {r:?}; the server would write \
             nothing{left}\n"
        ),
        Verdict::Failed(f) => {
            format!("program-table patch: could not be looked at: {f:?}{left}\n")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use tb_eqam::types::{Credentials, Slot};

    /// A transport to a server on a local socket that takes one connection, reads the request
    /// and then runs `answer` on the connection.
    fn serve_once(
        answer: impl FnOnce(&mut TcpStream) + Send + 'static,
    ) -> (Http, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut seen = Vec::new();
            let mut buf = [0u8; 1024];
            while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut buf) {
                    Ok(n) if n > 0 => seen.extend_from_slice(&buf[..n]),
                    _ => break,
                }
            }
            answer(&mut s);
        });
        (Http::new(&base).unwrap(), server)
    }

    fn login_page() -> Request {
        tb_eqam::screen(tb_eqam::RequestDraft::login_page()).unwrap()
    }

    /// The deadline was only looked at before each read, and each read had 30 s of its own:
    /// a device that went quiet after the first bytes held the request for up to a minute.
    /// Here the whole request has 300 ms; the old code would wait for the read timeout.
    #[test]
    fn a_request_cannot_outlive_its_deadline() {
        let limit = Duration::from_millis(300);
        // Far more than the deadline, far less than a read timeout of the old kind.
        let slack = Duration::from_secs(10);

        // The device answers the first bytes and then says nothing, keeping the connection.
        let (hold, held) = std::sync::mpsc::channel::<()>();
        let (mut http, server) = serve_once(move |s| {
            let _ = s.write_all(b"HTTP/1.0 200 OK\r\n\r\n<html>");
            let _ = held.recv();
        });
        http.timeout = limit;
        let start = Instant::now();
        assert_eq!(http.send(&login_page()), Err(TransportFailure::Timeout));
        let took = start.elapsed();
        assert!(took >= limit && took < slack, "{took:?}");
        drop(hold);
        server.join().unwrap();

        // The device sends a byte every 20 ms for as long as anyone listens: every read
        // succeeds at once, and the request still ends at its deadline.
        let (mut http, server) = serve_once(|s| {
            let _ = s.write_all(b"HTTP/1.0 200 OK\r\n\r\n");
            let end = Instant::now() + Duration::from_secs(30);
            while Instant::now() < end && s.write_all(b"x").is_ok() {
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        http.timeout = limit;
        let start = Instant::now();
        assert_eq!(http.send(&login_page()), Err(TransportFailure::Timeout));
        let took = start.elapsed();
        assert!(took >= limit && took < slack, "{took:?}");
        server.join().unwrap();

        // A deadline that has passed fails before anything is sent.
        let (mut http, server) = serve_once(|_| {});
        http.timeout = Duration::ZERO;
        assert_eq!(http.send(&login_page()), Err(TransportFailure::Timeout));
        // Let the server thread go: it is still waiting for a connection.
        drop(TcpStream::connect(http.addr));
        server.join().unwrap();
    }

    #[test]
    fn a_response_longer_than_a_page_is_refused() {
        // The longest page the reader accepts comes through whole.
        let (mut http, server) = serve_once(|s| {
            let _ = s.write_all(b"HTTP/1.0 200 OK\r\nServer: Boa\r\n\r\n");
            let _ = s.write_all(&vec![b'x'; tb_eqam::html::MAX_PAGE_BYTES]);
        });
        let r = http.send(&login_page()).unwrap();
        assert_eq!(
            (r.status, r.body.len()),
            (200, tb_eqam::html::MAX_PAGE_BYTES)
        );
        server.join().unwrap();
        // More than that is an error, however much the device goes on to send.
        let (mut http, server) = serve_once(|s| {
            let _ = s.write_all(b"HTTP/1.0 200 OK\r\n\r\n");
            let chunk = vec![b'x'; 64 << 10];
            for _ in 0..64 {
                if s.write_all(&chunk).is_err() {
                    break;
                }
            }
        });
        match http.send(&login_page()) {
            Err(TransportFailure::Connection(e)) => assert!(e.contains("longer than"), "{e}"),
            other => panic!("{other:?}"),
        }
        server.join().unwrap();
    }

    /// The supervisor's thread logs out when it is told to stop: a device that admits a few
    /// logins at a time gets the place back. The fake device here logs every request line.
    #[test]
    fn the_session_is_logged_out_when_the_thread_stops() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        const LOGIN: &str = "<html><head><title>Login</title></head><body><form>\
            <input type=\"hidden\" name=\"session_id\" value=\"123456789\"></form></body></html>";
        const WELCOME: &str = "<html><head><title>Welcome</title><meta http-equiv=\"refresh\" \
            content=\"1;url=status.cgi?session_id=123456789\"></head><body></body></html>";
        const OTHER: &str = "<html><head><title>Logged Out</title></head><body></body></html>";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let (stop, done) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let (seen, over) = (lines.clone(), done.clone());
        let server = std::thread::spawn(move || {
            while !over.load(Ordering::Relaxed) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut buf) {
                        Ok(n) if n > 0 => head.extend_from_slice(&buf[..n]),
                        _ => break,
                    }
                }
                let line = String::from_utf8_lossy(&head)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_owned();
                let page = if line.starts_with("GET /cgi-bin/login.cgi") {
                    LOGIN
                } else if line.starts_with("POST /cgi-bin/login.cgi") {
                    WELCOME
                } else {
                    OTHER
                };
                seen.lock().unwrap().push(line);
                let _ = s.write_all(format!("HTTP/1.0 200 OK\r\n\r\n{page}").as_bytes());
            }
        });
        let d = crate::config::load(&crate::config::tests::example_with_modulator())
            .unwrap()
            .device
            .unwrap();
        let clock = crate::time::RealClock::new(Instant::now(), stop.clone());
        let accounts = Accounts {
            admin: Credentials::new("Admin", "pw").unwrap(),
            read_only: Some(Credentials::new("Guest", "pw").unwrap()),
        };
        let table = TableSettings::of(&d);
        let runner = std::thread::spawn(move || {
            run(
                Supervised {
                    base,
                    accounts,
                    supervisor: d.supervisor,
                    unit: None,
                },
                &DeviceDesired::new(d.desired, table),
                DeviceGauges::default(),
                &DevicePause::default(),
                &clock,
            )
        });
        let posted = |l: &Mutex<Vec<String>>| {
            l.lock()
                .unwrap()
                .iter()
                .any(|x| x.starts_with("POST /cgi-bin/login.cgi"))
        };
        let until = Instant::now() + Duration::from_secs(20);
        while !posted(&lines) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(posted(&lines), "no login: {:?}", lines.lock().unwrap());
        stop.store(true, Ordering::Relaxed);
        runner.join().unwrap();
        done.store(true, Ordering::Relaxed);
        server.join().unwrap();
        let lines = lines.lock().unwrap();
        assert_eq!(
            lines.last().map(String::as_str),
            Some("GET /cgi-bin/status.cgi?logout=1&session_id=123456789 HTTP/1.0"),
            "{lines:?}"
        );
    }

    /// A stand-in for the box's web interface that logs every request line (and the login's
    /// user): its address, the lines, and the flag that ends it.
    fn box_stub() -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        const LOGIN: &str = "<html><head><title>Login</title></head><body><form>\
            <input type=\"hidden\" name=\"session_id\" value=\"123456789\"></form></body></html>";
        const WELCOME: &str = "<html><head><title>Welcome</title><meta http-equiv=\"refresh\" \
            content=\"1;url=status.cgi?session_id=123456789\"></head><body></body></html>";
        const OTHER: &str = "<html><head><title>Logged Out</title></head><body></body></html>";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let done = Arc::new(AtomicBool::new(false));
        let (seen, over) = (lines.clone(), done.clone());
        std::thread::spawn(move || {
            while !over.load(Ordering::Relaxed) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                s.set_read_timeout(Some(Duration::from_millis(300)))
                    .unwrap();
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                // (the whole request: a POST's body follows its head)
                while let Ok(n) = s.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    head.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&head);
                    if text.starts_with("GET") && text.contains("\r\n\r\n") {
                        break;
                    }
                }
                let text = String::from_utf8_lossy(&head).into_owned();
                let mut line = text.lines().next().unwrap_or("").to_owned();
                let page = if line.starts_with("GET /cgi-bin/login.cgi") {
                    LOGIN
                } else if line.starts_with("POST /cgi-bin/login.cgi") {
                    let user = text
                        .split(['&', '\n'])
                        .find_map(|f| f.trim().strip_prefix("txtUserName="))
                        .unwrap_or("?");
                    line = format!("{line} user={user}");
                    WELCOME
                } else {
                    OTHER
                };
                seen.lock().unwrap().push(line);
                let _ = s.write_all(format!("HTTP/1.0 200 OK\r\n\r\n{page}").as_bytes());
            }
        });
        (base, lines, done)
    }

    /// SPEC §13.4, §10.2: a reload replaces the supervisor whole. The thread ends the
    /// supervisor it runs, which logs its session out of the old address, and starts one
    /// with the new settings: it logs in at the new address with the new account, and the
    /// old address hears nothing more. With none to run it waits, and starts one when it is
    /// given one. No request but the logins is a POST: nothing is written.
    #[test]
    fn a_replaced_supervisor_logs_out_and_starts_again_elsewhere() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let (base_a, lines_a, done_a) = box_stub();
        let (base_b, lines_b, done_b) = box_stub();
        let d = crate::config::load(&crate::config::tests::example_with_modulator())
            .unwrap()
            .device
            .unwrap();
        let job = |base: &str, user: &str| -> Job {
            (
                Supervised {
                    base: base.to_owned(),
                    accounts: Accounts {
                        admin: Credentials::new("Admin", "pw").unwrap(),
                        read_only: (user != "Admin").then(|| Credentials::new(user, "pw").unwrap()),
                    },
                    supervisor: d.supervisor.clone(),
                    unit: None,
                },
                DeviceDesired::new(d.desired.clone(), TableSettings::of(&d)),
            )
        };
        let sup = Supervision::new(Some(job(&base_a, "Guest")));
        let stop = Arc::new(AtomicBool::new(false));
        let clock = crate::time::RealClock::new(Instant::now(), stop.clone());
        let s2 = sup.clone();
        let runner = std::thread::spawn(move || {
            supervise(
                &s2,
                &DeviceGauges::default(),
                &DevicePause::default(),
                &clock,
            )
        });
        let wait = |l: &std::sync::Mutex<Vec<String>>, what: &str| {
            let until = Instant::now() + Duration::from_secs(20);
            while Instant::now() < until {
                if l.lock().unwrap().iter().any(|x| x.contains(what)) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            false
        };
        assert!(wait(
            &lines_a,
            "POST /cgi-bin/login.cgi HTTP/1.0 user=Guest"
        ));
        assert!(lines_b.lock().unwrap().is_empty());
        // replaced: to the other address, with another account
        sup.replace(Some(job(&base_b, "Admin")));
        assert!(wait(&lines_a, "logout=1"), "{:?}", lines_a.lock().unwrap());
        assert!(wait(
            &lines_b,
            "POST /cgi-bin/login.cgi HTTP/1.0 user=Admin"
        ));
        let heard = lines_a.lock().unwrap().len();
        // none: logged out of B, and nobody is asked anything
        sup.replace(None);
        assert!(wait(&lines_b, "logout=1"), "{:?}", lines_b.lock().unwrap());
        let quiet = lines_b.lock().unwrap().len();
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(
            lines_a.lock().unwrap().len(),
            heard,
            "the old address hears nothing more"
        );
        assert_eq!(lines_b.lock().unwrap().len(), quiet);
        // and one again
        sup.replace(Some(job(&base_a, "Guest")));
        let until = Instant::now() + Duration::from_secs(20);
        while lines_a.lock().unwrap().len() == heard && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(lines_a.lock().unwrap().len() > heard);
        stop.store(true, Ordering::Relaxed);
        runner.join().unwrap();
        for l in [&lines_a, &lines_b] {
            let l = l.lock().unwrap();
            assert!(
                l.iter()
                    .all(|x| !x.starts_with("POST") || x.starts_with("POST /cgi-bin/login.cgi")),
                "{l:?}"
            );
        }
        done_a.store(true, Ordering::Relaxed);
        done_b.store(true, Ordering::Relaxed);
    }

    #[test]
    fn example_plan_exports_every_device_series() {
        let plant = crate::config::load(&crate::config::tests::example_with_modulator()).unwrap();
        let d = plant.device.unwrap();
        // The example's carrier 1 carries two programs: MPEG-2 video and one AC-3 track each.
        let p = &d.desired.programs[&Slot::new(1).unwrap()];
        assert_eq!(
            p.iter()
                .map(|p| (p.program_number, p.pmt_pid))
                .collect::<Vec<_>>(),
            [(1, 0x30), (2, 0x40)]
        );
        assert_eq!(p[0].streams[0].pid, 0x31);
        assert_eq!(p[0].streams[0].kind, "MPEG-2 Video");
        let mut reg = Registry::default();
        let g = DeviceGauges::register(&mut reg);
        // (before the first poll nothing is measured: no series reads as a 0)
        let before = reg.prometheus();
        assert!(
            before
                .lines()
                .filter(|l| !l.starts_with('#'))
                .all(|l| l == "device_alarms_total 0"),
            "{before}"
        );
        let mut m = DeviceMetrics {
            reachable: true,
            temperature_tenths_f: Some(804),
            ..DeviceMetrics::default()
        };
        m.timestamp_errors[0] = Some(83);
        m.timestamp_errors[15] = Some(5); // slot 16 is not configured: not exported
        let assigned = d.desired.streams.assigned();
        g.set(m.samples(&Default::default()), &assigned);
        let text = reg.prometheus();
        // (the program-table patch: off, never checked)
        assert!(text.lines().any(|l| l == "device_table_patch_enabled 0"));
        assert!(!text.contains("device_table_patch_in_place"), "{text}");
        assert!(!text.contains("device_table_patch_seconds_since"), "{text}");
        for line in [
            "device_reachable 1",
            "device_table_patch_writes_total 0",
            "device_table_patch_runs_total{result=\"written\"} 0",
            "device_table_patch_trouble{reason=\"firmware\"} 0",
            "device_timestamp_errors_total{carrier=\"1\"} 83",
            "device_refused_total{rule=\"admin_page\"} 0",
            "device_temperature_decifahrenheit 804",
            "device_alarms_active 0",
            "device_alarms_total 0",
        ] {
            assert!(text.lines().any(|l| l == line), "{line} missing:\n{text}");
        }
        assert!(!text.contains("carrier=\"16\""));
        // (not read from the box: not exported, rather than an unlocked module or 0 errors)
        assert!(!text.contains("device_rf_locked"), "{text}");
        assert!(!text.contains("device_ts_sync_errors_total"), "{text}");
        // a later poll that reads them; the patch confirmed in place, with trouble before
        m.rf_locked[3] = Some(false);
        m.ts_sync_errors[0] = Some(0);
        m.table_patch = TablePatchMetrics {
            enabled: true,
            in_place: Some(true),
            seconds_since_check: Some(12),
            ..TablePatchMetrics::default()
        };
        g.set(m.samples(&Default::default()), &assigned);
        let text = reg.prometheus();
        for line in [
            "device_table_patch_enabled 1",
            "device_table_patch_in_place 1",
            "device_table_patch_seconds_since_check 12",
            "device_ts_sync_errors_total{carrier=\"1\"} 0",
            "device_rf_locked{module=\"4\"} 0",
        ] {
            assert!(text.lines().any(|l| l == line), "{line} missing:\n{text}");
        }
        // turned off by a reload: whether it is in place is not known any more
        m.table_patch = TablePatchMetrics::default();
        g.set(m.samples(&Default::default()), &assigned);
        let text = reg.prometheus();
        assert!(text.lines().any(|l| l == "device_table_patch_enabled 0"));
        assert!(!text.contains("device_table_patch_in_place"), "{text}");
        assert!(
            !text.contains("device_table_patch_seconds_since_check"),
            "{text}"
        );
    }
}
