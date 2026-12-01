//! The modulator's supervisor (SPEC §10) in the server: `tb-eqam`'s sans-io controller driven
//! over plain HTTP/1.0 to the box's Boa server. Every request has passed `tb_eqam::screen`
//! before it reaches [`Http::send`]: this module cannot build a request of its own.
//!
//! Mode `report` (the default) never writes; `apply` must be configured explicitly.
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
use tb_eqam::types::{Credentials, Slot};
use tb_eqam::{Method, Request, Response, TransportFailure};

use crate::control::Registry;
use crate::metrics::{Gauge, Reading};
use crate::time::Clock;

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
}

impl DeviceGauges {
    /// Registers the series.
    pub fn register(reg: &mut Registry) -> Self {
        let mut all = DeviceMetrics {
            uptime_seconds: Some(0),
            rf_locked: [Some(false); 4],
            seconds_since_table_reset: Some(0),
            temperature_tenths_f: Some(0),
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
        }
    }

    /// Copies the samples into the registered series: a carrier's only for the slots
    /// `assigned` (the desired state's), the other slots' cleared; others are ignored.
    fn set(&self, samples: Vec<Sample>, assigned: &std::collections::BTreeSet<Slot>) {
        for (g, slot) in self.series.values() {
            if slot.is_some_and(|s| !assigned.contains(&s)) {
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

/// The time a logout may take when the thread stops: a stop must not wait for a device that
/// does not answer.
const LOGOUT_TIMEOUT: Duration = Duration::from_secs(3);

/// The transport and the controller of one run. Dropping it logs the session out: the device
/// admits four logins of the read-only account at a time and keeps each for its idle timeout
/// (15 min), so a server that only went away would use one up at every start, and the fifth
/// start in a quarter of an hour would find none (docs/EQAM-420B.md). The drop runs when the
/// thread is told to stop, when it returns early and when it panics.
struct Link {
    http: Http,
    ctl: Controller,
    t0: Instant,
}

impl Drop for Link {
    fn drop(&mut self) {
        let Some(req) = self.ctl.end(self.t0.elapsed()) else {
            return;
        };
        self.http.timeout = LOGOUT_TIMEOUT;
        match self.http.send(&req) {
            Ok(_) => tracing::info!("device: logged out"),
            Err(e) => tracing::warn!("device: logout not sent: {e:?}"),
        }
    }
}

/// A pause of the supervisor asked for through the control API (`POST /api/modulator/pause`,
/// SPEC §13.1): until when it neither polls the modulator nor writes to it, so a person can
/// use the box's web UI. Shared between the control thread and the supervisor's.
#[derive(Debug, Clone, Default)]
pub struct DevicePause(std::sync::Arc<std::sync::Mutex<Option<Instant>>>);

/// The supervisor's desired state, as the running plan has it: a reload that changes the
/// programs a carrier's stream carries (what the box's Stream Info should list, SPEC §10.2,
/// §13.4) replaces it, and the supervisor (or the one started again in its place) takes the
/// newest. Nothing is written to the box for it: Stream Info is read, not written.
#[derive(Debug, Clone)]
pub struct DeviceDesired(std::sync::Arc<std::sync::Mutex<(u64, DesiredState)>>);

impl DeviceDesired {
    /// The state at start.
    pub fn new(d: DesiredState) -> Self {
        DeviceDesired(std::sync::Arc::new(std::sync::Mutex::new((0, d))))
    }

    /// Replaces it (a reload).
    pub fn set(&self, d: DesiredState) {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        g.0 += 1;
        g.1 = d;
    }

    /// Its generation and the state.
    pub fn get(&self) -> (u64, DesiredState) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The state, if newer than generation `seen`.
    pub fn newer(&self, seen: u64) -> Option<(u64, DesiredState)> {
        let g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        (g.0 > seen).then(|| g.clone())
    }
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
    base: String,
    credentials: Credentials,
    supervisor: SupervisorConfig,
    want_desired: &DeviceDesired,
    gauges: DeviceGauges,
    pause: &DevicePause,
    clock: &dyn Clock,
) {
    let (mut seen, desired) = want_desired.get();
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
    let ctl = Controller::new(
        credentials,
        ClientConfig::default(),
        supervisor,
        desired,
        t0.elapsed(),
    );
    // From here the transport and the controller are reached through the link, which logs
    // out when this function ends, however it ends.
    let mut link = Link { http, ctl, t0 };
    let Link { http, ctl, .. } = &mut link;
    let mut alarms = 0u64;
    let mut log = |actions: Vec<Action>| {
        for a in actions {
            match &a {
                Action::Alarm(al) => {
                    alarms += 1;
                    tracing::warn!("device alarm: {al:?}");
                    let detail = format!("{al:?}");
                    let kind = detail
                        .split(['(', ' ', '{'])
                        .next()
                        .unwrap_or("")
                        .to_owned();
                    let ev = tb_telemetry::wide!("device.alarm", alarm = kind, detail = detail);
                    ev.level(tracing::Level::WARN);
                    ev.emit();
                }
                Action::Clear(k) => {
                    tracing::info!("device alarm cleared: {k:?}");
                    tb_telemetry::wide!("device.alarm_cleared", alarm = format!("{k:?}")).emit();
                }
                Action::WriteLogged(w) => {
                    tracing::warn!("device write: {w:?}");
                    let ev = tb_telemetry::wide!("device.write", detail = format!("{w:?}"));
                    ev.level(tracing::Level::WARN);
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
                Action::Job(_) => {}
            }
        }
        alarms
    };
    // the control API's pause, as the supervisor was last told it
    let mut paused: Option<Instant> = None;
    while !clock.stopping() {
        let now = t0.elapsed();
        // (a reload's desired state: the programs each stream carries, SPEC §13.4)
        if let Some((g, d)) = want_desired.newer(seen) {
            seen = g;
            assigned = d.streams.assigned();
            ctl.supervisor_mut().set_desired(d, now);
            tracing::info!("device: the desired state follows a reload");
        }
        let want = pause.until();
        if want != paused {
            // (a pause that ended, or was ended, is one until now: the next tick lifts it)
            let until = want.map_or(now, |u| now + u.saturating_duration_since(Instant::now()));
            ctl.supervisor_mut().pause(until);
            tracing::warn!(
                paused_s =
                    want.map_or(0, |u| u.saturating_duration_since(Instant::now()).as_secs()),
                "device: {}",
                if want.is_some() {
                    "supervisor paused (no polls, no writes)"
                } else {
                    "supervisor resumed"
                }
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
        gauges.set(
            ctl.supervisor().metrics().samples(ctl.client().refused()),
            &assigned,
        );
        if let Some(d) = wait {
            std::thread::sleep(d.min(Duration::from_millis(500)));
        }
    }
}

/// `--check --device`: logs in to the modulator (with the read-only account where the
/// credentials file has one), reads the status page and the four RF module pages, logs out,
/// and returns what `reconcile = "apply"` would write there now, value by value, and what it
/// would hold back and why. Nothing is written, whatever the configured mode.
pub fn dry_run(
    plan: &crate::config::DevicePlan,
    credentials: Credentials,
    limit: Duration,
) -> anyhow::Result<String> {
    use tb_eqam::request::ReadPage;
    use tb_eqam::supervisor::{Alarm, ReconcileMode};
    use tb_eqam::types::RfModule;
    use tb_eqam::write::WriteKind;
    let http = Http::new(&plan.base_url)
        .map_err(|e| anyhow::anyhow!("modulator {}: {e}", plan.base_url))?;
    let mut sup = plan.supervisor.clone();
    sup.mode = ReconcileMode::Report;
    sup.admin_reads = false;
    let t0 = Instant::now();
    let ctl = Controller::new(
        credentials,
        ClientConfig::default(),
        sup,
        plan.desired.clone(),
        t0.elapsed(),
    );
    let mut link = Link { http, ctl, t0 };
    let pages: Vec<ReadPage> = std::iter::once(ReadPage::Status)
        .chain(RfModule::all().map(ReadPage::QamConfig))
        .collect();
    let mut alarms = Vec::new();
    while !pages.iter().all(|p| link.ctl.supervisor().has_read(*p)) {
        if t0.elapsed() > limit {
            anyhow::bail!(
                "modulator {}: the pages were not all read in {} s (alarms: {alarms:?})",
                plan.base_url,
                limit.as_secs()
            );
        }
        let Link { http, ctl, .. } = &mut link;
        let step = ctl.next(t0.elapsed());
        alarms.extend(step.actions.into_iter().filter_map(|a| match a {
            Action::Alarm(a) => Some(a),
            _ => None,
        }));
        match step.next {
            Next::Send(req) => {
                let res = http.send(req);
                let acts = ctl.on_response(t0.elapsed(), res);
                alarms.extend(acts.into_iter().filter_map(|a| match a {
                    Action::Alarm(a) => Some(a),
                    _ => None,
                }));
            }
            _ => std::thread::sleep(Duration::from_millis(100)),
        }
        if let Some(a) = alarms
            .iter()
            .find(|a| matches!(a, Alarm::LoginRejected | Alarm::NoLoginLeft))
        {
            anyhow::bail!("modulator {}: {a:?}", plan.base_url);
        }
    }
    let s = link.ctl.supervisor();
    let drift = s.drift();
    let mut out = format!("modulator {}: read\n", plan.base_url);
    let managed: Vec<String> = plan
        .desired
        .streams
        .managed()
        .map(|(slot, _)| slot.to_string())
        .collect();
    for (k, form, what) in [
        (
            WriteKind::StreamTable,
            "statusedit.cgi",
            format!("stream table (slots {})", managed.join(", ")),
        ),
        (
            WriteKind::RfPlan,
            "qamconfig.cgi",
            "RF plan (modules 1, 2, 3, 4 in order)".to_owned(),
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
        match s.held_back(k) {
            Some(why) => out += &format!("{what}: differs, and apply would NOT write it: {why}\n"),
            None => out += &format!("{what}: apply would post {form} with:\n"),
        }
        out += &items.join("\n");
        out.push('\n');
    }
    for a in alarms {
        if let Alarm::NotOurs { slot, name } = a {
            out += &format!("slot {slot} holds {name:?}, which is not this server's\n");
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use tb_eqam::types::Slot;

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
        let creds = Credentials::new("Guest", "pw").unwrap();
        let runner = std::thread::spawn(move || {
            run(
                base,
                creds,
                d.supervisor,
                &DeviceDesired::new(d.desired),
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
        for line in [
            "device_reachable 1",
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
        // a later poll that reads them
        m.rf_locked[3] = Some(false);
        m.ts_sync_errors[0] = Some(0);
        g.set(m.samples(&Default::default()), &assigned);
        let text = reg.prometheus();
        for line in [
            "device_ts_sync_errors_total{carrier=\"1\"} 0",
            "device_rf_locked{module=\"4\"} 0",
        ] {
            assert!(text.lines().any(|l| l == line), "{line} missing:\n{text}");
        }
    }
}
