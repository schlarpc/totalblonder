//! Inputs (SPEC §9): the network side of each configured input. The protocol state machines
//! are pure (`tb-rtmp`, `tb-tsin`); this module owns the sockets and hands every
//! `tb_media::InputEvent` to the input's [`EventSink`] (the sandboxed decoder's client).
//!
//! One thread per input. RTMP and SRT inputs are served by the server's one listener of their
//! kind (`[listen] rtmp`, `srt`; SPEC §9.1, §13.5.1), which the input's thread joins and
//! leaves ([`Registered`]): RTMP by application and stream key, SRT by stream id. Each input
//! serves one publisher (or caller) at a time, and beside them the RTMP listener serves a few
//! connections that have not published yet, so that none of those can keep a publisher out; a
//! new publisher replaces the current one ([`run_rtmp`], [`run_srt`]). Timeouts come from the
//! session (handshake, publish, idle), so a dead publisher frees the input.

use std::collections::{HashMap, VecDeque};
use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::task::Poll;
use std::time::{Duration, Instant};

use tb_media::{EndReason, InputEvent};
use tb_rtmp::{AllowList, ServerConfig, ServerSession, StreamKey};
use tb_tsin::{TsInput, TsInputConfig};

use crate::metrics::Counter;
use crate::time::Clock;

/// Where an input's events go.
pub trait EventSink: Send {
    /// One event, in order. Must not block for long (a full decoder queue drops and counts).
    fn event(&mut self, ev: InputEvent);

    /// One event, and whether data of its stream was lost just before it (a continuity gap
    /// of an MPEG-TS input, `tb_tsin::TsEvent::after_loss`): a passthrough gate must not pass
    /// a group with a hole in it. Sinks that do not care take it as [`EventSink::event`].
    fn event_after_loss(&mut self, ev: InputEvent, after_loss: bool) {
        let _ = after_loss;
        self.event(ev);
    }
}

/// Counters of an input (SPEC §11.3 timeline/ingest rows).
#[derive(Debug, Clone, Default)]
pub struct InputStats {
    /// Connections accepted.
    pub connections: Counter,
    /// Sessions ended by a protocol violation or a timeout.
    pub errors: Counter,
    /// Packets delivered to the sink.
    pub packets: Counter,
    /// Bytes received.
    pub bytes: Counter,
    /// Packets dropped because they arrived after their air time (scheduled HLS).
    pub late: Counter,
}

/// Wraps an input's sink to report each session (`Streams` … `End`) as one `input.session`
/// wide event: its streams, what it delivered, how long it lasted and why it ended. Made on the
/// input's thread, so the event carries that thread's context (the input, the publisher).
pub struct SessionReporter<S> {
    inner: S,
    session: Option<SessionTally>,
}

struct SessionTally {
    ev: tb_telemetry::Wide,
    packets: u64,
    keyframes: u64,
    bytes: u64,
}

impl<S> SessionReporter<S> {
    /// Reports the sessions passing through to `inner`.
    pub fn new(inner: S) -> Self {
        SessionReporter {
            inner,
            session: None,
        }
    }

    fn end(&mut self, reason: Option<&EndReason>) {
        let Some(t) = self.session.take() else { return };
        t.ev.set("packets", t.packets)
            .set("keyframes", t.keyframes)
            .set("bytes", t.bytes);
        match reason {
            Some(EndReason::Closed) => {
                t.ev.outcome("closed");
            }
            Some(EndReason::Local(why)) => {
                t.ev.outcome("local").set("reason", why.clone());
            }
            Some(EndReason::Transport(why)) => {
                t.ev.outcome("transport")
                    .set("reason", why.clone())
                    .level(tracing::Level::WARN);
            }
            Some(EndReason::Protocol(why)) => {
                t.ev.outcome("protocol")
                    .set("reason", why.clone())
                    .level(tracing::Level::WARN);
            }
            None => {
                t.ev.outcome("unfinished");
            }
        }
    }
}

impl<S> Drop for SessionReporter<S> {
    fn drop(&mut self) {
        self.end(None);
    }
}

impl<S: EventSink> EventSink for SessionReporter<S> {
    fn event(&mut self, ev: InputEvent) {
        self.tally(&ev);
        self.inner.event(ev);
    }

    fn event_after_loss(&mut self, ev: InputEvent, after_loss: bool) {
        self.tally(&ev);
        self.inner.event_after_loss(ev, after_loss);
    }
}

impl<S> SessionReporter<S> {
    /// The session's wide event, from what passes through.
    fn tally(&mut self, ev: &InputEvent) {
        match ev {
            InputEvent::Streams(list) => {
                let t = self.session.get_or_insert_with(|| SessionTally {
                    ev: tb_telemetry::Wide::new("input.session"),
                    packets: 0,
                    keyframes: 0,
                    bytes: 0,
                });
                // a second Streams is a reconfiguration within the session
                t.ev.add("streams_announced", 1u64);
                for s in list {
                    let p = |k: &str| format!("stream.{}.{k}", s.index.0);
                    t.ev.set(p("codec"), format!("{:?}", s.codec));
                    if let (Some(w), Some(h)) = (s.video.width, s.video.height) {
                        t.ev.set(p("size"), format!("{w}x{h}"));
                    }
                    if let Some(r) = s.video.frame_rate {
                        t.ev.set(p("fps"), f64::from(r.num()) / f64::from(r.den()));
                    }
                    if let Some(r) = s.audio.sample_rate {
                        t.ev.set(p("sample_rate"), r);
                    }
                    if let Some(c) = s.audio.channels {
                        t.ev.set(p("channels"), c);
                    }
                }
            }
            InputEvent::Packet(p) => {
                if let Some(t) = self.session.as_mut() {
                    t.packets += 1;
                    t.keyframes += u64::from(p.keyframe);
                    t.bytes += p.data.len() as u64;
                }
            }
            InputEvent::End(r) => {
                let r = r.clone();
                self.end(Some(&r));
            }
        }
    }
}

/// What bounds the RTMP listener's loop (see [`run_rtmp`]).
#[derive(Debug, Clone, Copy)]
struct RtmpLimits {
    /// The longest the loop waits for a socket before it runs every session's timers and
    /// looks at the clock again.
    tick: Duration,
    /// A connection whose queued output has not moved for this long is closed.
    write_stall: Duration,
    /// Most connections that have not published yet; one more displaces the oldest.
    max_waiting: usize,
    /// The sessions' own limits and timeouts.
    session: ServerConfig,
}

impl Default for RtmpLimits {
    fn default() -> Self {
        Self {
            tick: Duration::from_millis(50),
            write_stall: Duration::from_secs(5),
            max_waiting: 8,
            // A publisher is through the handshake and its publish within milliseconds.
            session: ServerConfig {
                handshake_timeout: Duration::from_secs(5),
                publish_timeout: Duration::from_secs(5),
                ..ServerConfig::default()
            },
        }
    }
}

/// Most reads from one connection in one turn of the loop, so that a fast peer cannot keep
/// the loop from the other connections and from the clock.
const RTMP_READS_PER_TURN: usize = 16;
/// Most writes to one connection in one turn.
const RTMP_WRITES_PER_TURN: usize = 16;
/// The read size for a connection that has not published: the session's budget for such a
/// peer is checked after each read, so this is how far one read can pass it.
const RTMP_WAITING_READ: usize = 4 << 10;

/// The two socket calls the RTMP loop makes. Neither can block: each returns `WouldBlock`
/// instead. The loop has no other way to a socket, so no connection can hold it.
trait NonBlocking {
    /// Reads what is there, `Ok(0)` at end of file.
    fn try_read(&self, buf: &mut [u8]) -> std::io::Result<usize>;
    /// Writes what the socket takes now.
    fn try_write(&self, buf: &[u8]) -> std::io::Result<usize>;
}

impl NonBlocking for tokio::net::TcpStream {
    fn try_read(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        tokio::net::TcpStream::try_read(self, buf)
    }
    fn try_write(&self, buf: &[u8]) -> std::io::Result<usize> {
        tokio::net::TcpStream::try_write(self, buf)
    }
}

/// One RTMP connection: a socket that cannot block and its session.
struct RtmpConn<S, P = AllowList> {
    stream: S,
    peer: SocketAddr,
    sess: ServerSession<P>,
    /// Since when queued output has not moved, if it has not.
    stalled: Option<Duration>,
}

impl<S: NonBlocking, P: tb_rtmp::PublishPolicy> RtmpConn<S, P> {
    fn new(stream: S, peer: SocketAddr, sess: ServerSession<P>) -> Self {
        Self {
            stream,
            peer,
            sess,
            stalled: None,
        }
    }

    /// One turn: reads what is there (a bounded amount), runs the session's timers whether or
    /// not anything was read, and writes what the socket takes. Returns the session's events.
    /// When the session wants to close afterwards, the caller drops the connection.
    fn turn(
        &mut self,
        now: Duration,
        buf: &mut [u8],
        write_stall: Duration,
        st: &InputStats,
    ) -> Vec<InputEvent> {
        let mut ev = Vec::new();
        for _ in 0..RTMP_READS_PER_TURN {
            if self.sess.wants_close() {
                break;
            }
            match self.stream.try_read(buf) {
                Ok(0) => ev.extend(self.sess.on_eof(now)),
                Ok(n) => {
                    st.bytes.add(n as u64);
                    ev.extend(self.sess.on_bytes(now, &buf[..n]));
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) => ev.extend(self.sess.on_transport_error(now, &e.to_string())),
            }
        }
        ev.extend(self.sess.on_tick(now));
        // Also after the session closed: its last reply (a refusal) goes out if the socket
        // takes it now, and is not waited for.
        for _ in 0..RTMP_WRITES_PER_TURN {
            if self.sess.pending_output().is_empty() {
                break;
            }
            match self.stream.try_write(self.sess.pending_output()) {
                Ok(0) => break,
                Ok(n) => {
                    self.sess.consume_output(n);
                    self.stalled = None;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) => {
                    ev.extend(self.sess.on_transport_error(now, &e.to_string()));
                    break;
                }
            }
        }
        if self.sess.pending_output().is_empty() {
            self.stalled = None;
        } else {
            let since = *self.stalled.get_or_insert(now);
            if now.saturating_sub(since) >= write_stall {
                let why = format!("peer has not read for {write_stall:?}");
                ev.extend(self.sess.on_transport_error(now, &why));
            }
        }
        ev
    }
}

/// Resolves when one of the connections may be readable, or writable while it has output
/// queued. A turn of the loop then reads or writes it until `WouldBlock`, or closes it.
async fn any_ready<P: tb_rtmp::PublishPolicy>(conns: Vec<&RtmpConn<tokio::net::TcpStream, P>>) {
    std::future::poll_fn(|cx| {
        for c in &conns {
            if c.stream.poll_read_ready(cx).is_ready() {
                return Poll::Ready(());
            }
            if !c.sess.pending_output().is_empty() && c.stream.poll_write_ready(cx).is_ready() {
                return Poll::Ready(());
            }
        }
        Poll::Pending
    })
    .await;
}

/// Log lines about connections that never published (RTMP) or were refused (SRT): at most one
/// a second, so that whoever can reach the port cannot write the log at the rate it connects.
#[derive(Debug, Default)]
struct Quiet {
    next: Duration,
    held: u64,
}

impl Quiet {
    fn closed(&mut self, now: Duration, peer: SocketAddr, app: &str, why: &dyn std::fmt::Debug) {
        if self.hold(now) {
            tracing::info!(%peer, app, others = self.held, "RTMP connection closed before publishing: {why:?}");
            self.held = 0;
        }
    }

    fn refused(&mut self, now: Duration, peer: SocketAddr, why: &str) {
        if self.hold(now) {
            tracing::info!(%peer, others = self.held, "SRT caller refused: {why}");
            self.held = 0;
        }
    }

    /// Whether a line may be written now (else one more is counted as held).
    fn hold(&mut self, now: Duration) -> bool {
        if now < self.next {
            self.held += 1;
            return false;
        }
        self.next = now + Duration::from_secs(1);
        true
    }
}

// ------------------------------------------------------------------- the shared listeners

/// One input's place on a shared listener (the RTMP and the SRT listener serve every input of
/// their kind, SPEC §13.5.1 `[listen]`): its sink, which the listener's thread feeds while the
/// input runs. The input's own thread holds it ([`Registered`]) and closes it when it stops.
pub(crate) struct RouteSink {
    sink: Box<dyn EventSink>,
    st: InputStats,
    /// The input's thread's context: what the listener gives the sink is given inside it.
    span: tracing::Span,
    /// A session's `Streams` was given and its `End` not yet.
    open: bool,
    /// The input stopped: nothing more is given.
    closed: bool,
    /// SRT: the passphrase its callers must use.
    passphrase: Option<crate::config::SrtPassphrase>,
}

type Route = Arc<Mutex<RouteSink>>;

impl RouteSink {
    /// Gives one event, counted; `false` once the input has stopped.
    fn give(&mut self, ev: InputEvent, after_loss: bool) -> bool {
        if self.closed {
            return false;
        }
        match &ev {
            InputEvent::Packet(_) => self.st.packets.inc(),
            InputEvent::Streams(_) => self.open = true,
            InputEvent::End(r) => {
                self.open = false;
                if matches!(r, EndReason::Protocol(_) | EndReason::Transport(_)) {
                    self.st.errors.inc();
                }
            }
        }
        let _in = self.span.clone().entered();
        self.sink.event_after_loss(ev, after_loss);
        true
    }

    fn give_all(&mut self, evs: Vec<InputEvent>) -> bool {
        evs.into_iter().all(|e| self.give(e, false))
    }
}

fn lock(r: &Route) -> std::sync::MutexGuard<'_, RouteSink> {
    r.lock().unwrap_or_else(|e| e.into_inner())
}

/// A listener's routes, by what tells its inputs apart.
type Routes<K> = Arc<Mutex<HashMap<K, Route>>>;

/// A running shared listener.
struct Shared<K> {
    routes: Routes<K>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// The running shared listeners of one kind, by address.
type Registry<K> = LazyLock<Mutex<HashMap<SocketAddr, Shared<K>>>>;

/// The RTMP listeners, by address; routes by (application, stream key).
static RTMP: Registry<(String, String)> = LazyLock::new(Default::default);
/// The SRT listeners, by address; routes by stream id (the input's id).
static SRT: Registry<String> = LazyLock::new(Default::default);

/// An input on a shared listener. Dropped, the input is taken off: its route goes, a session
/// it has open ends with `End(Local("input stopped"))`, and the listener stops (its port
/// closed) when it was the last input on it.
pub(crate) struct Registered<K: Eq + std::hash::Hash + Clone + Send + 'static> {
    registry: &'static Registry<K>,
    addr: SocketAddr,
    key: K,
    route: Route,
}

impl<K: Eq + std::hash::Hash + Clone + Send + 'static> Drop for Registered<K> {
    fn drop(&mut self) {
        let mut reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut r = lock(&self.route);
            if r.open {
                let _ = r.give(
                    InputEvent::End(EndReason::Local("input stopped".into())),
                    false,
                );
            }
            r.closed = true;
        }
        let empty = reg.get(&self.addr).is_some_and(|s| {
            let mut routes = s.routes.lock().unwrap_or_else(|e| e.into_inner());
            if routes
                .get(&self.key)
                .is_some_and(|r| Arc::ptr_eq(r, &self.route))
            {
                routes.remove(&self.key);
            }
            routes.is_empty()
        });
        if empty && let Some(mut s) = reg.remove(&self.addr) {
            s.stop.store(true, Ordering::Relaxed);
            if let Some(t) = s.thread.take() {
                let _ = t.join();
            }
        }
    }
}

/// Puts an input on the shared listener at `addr`, starting it (`start`, which binds and
/// spawns its thread) when none runs there. Refused when another running input has `key`.
fn register<K: Eq + std::hash::Hash + Clone + Send + std::fmt::Debug + 'static>(
    registry: &'static Registry<K>,
    addr: SocketAddr,
    key: K,
    route: RouteSink,
    start: impl FnOnce(Routes<K>, Arc<AtomicBool>) -> std::io::Result<std::thread::JoinHandle<()>>,
) -> std::io::Result<Registered<K>> {
    let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
    let s = match reg.entry(addr) {
        std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
        std::collections::hash_map::Entry::Vacant(e) => {
            let routes: Routes<K> = Arc::default();
            let stop = Arc::new(AtomicBool::new(false));
            let thread = start(routes.clone(), stop.clone())?;
            e.insert(Shared {
                routes,
                stop,
                thread: Some(thread),
            })
        }
    };
    let route = Arc::new(Mutex::new(route));
    let mut routes = s.routes.lock().unwrap_or_else(|e| e.into_inner());
    if routes.contains_key(&key) {
        return Err(std::io::Error::new(
            ErrorKind::AddrInUse,
            format!("another input runs on {addr} as {key:?}"),
        ));
    }
    routes.insert(key.clone(), route.clone());
    drop(routes);
    Ok(Registered {
        registry,
        addr,
        key,
        route,
    })
}

/// Waits, holding `held`, until `clock` stops.
fn hold_until_stopped<T>(held: T, clock: &dyn Clock) {
    while !clock.stopping() {
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(held);
}

/// The RTMP listener's policy: an application some input has, and in it a key some input has.
#[derive(Clone)]
struct Routed(Routes<(String, String)>);

impl tb_rtmp::PublishPolicy for Routed {
    fn check(&mut self, request: &tb_rtmp::Request<'_>) -> bool {
        let routes = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match *request {
            tb_rtmp::Request::Connect { app, .. } => routes.keys().any(|(a, _)| a == app),
            tb_rtmp::Request::Publish { app, key, .. } => {
                routes.contains_key(&(app.to_owned(), key.expose().to_owned()))
            }
        }
    }
}

/// The publisher's connection ended: says why, in the log and on the connection's event.
fn publisher_closed<S, P: tb_rtmp::PublishPolicy>(
    c: &RtmpConn<S, P>,
    wide: &tb_telemetry::Wide,
    app: &str,
) {
    if let Some(r) = c.sess.close_reason() {
        let _in = wide.enter();
        tracing::info!(peer = %c.peer, app, "RTMP session closed: {r:?}");
        wide.set("rtmp.close", format!("{r:?}"));
    }
}

/// A publisher: its connection, its wide event, the input it feeds.
struct Publisher {
    conn: RtmpConn<tokio::net::TcpStream, Routed>,
    wide: tb_telemetry::Wide,
    route: Route,
}

impl Publisher {
    fn give(&self, ev: Vec<InputEvent>) -> bool {
        let _in = self.wide.enter();
        lock(&self.route).give_all(ev)
    }
}

async fn rtmp_listener(
    listener: std::net::TcpListener,
    routes: Routes<(String, String)>,
    clock: &dyn Clock,
    limits: RtmpLimits,
) {
    type Conn = RtmpConn<tokio::net::TcpStream, Routed>;
    let listener = match listener
        .set_nonblocking(true)
        .and_then(|()| tokio::net::TcpListener::from_std(listener))
    {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("RTMP listener: {e}");
            return;
        }
    };
    let bind = listener.local_addr().ok();
    tracing::info!(?bind, "RTMP listening");
    let t0 = Instant::now();
    let policy = Routed(routes.clone());
    // (bytes before a publish are no input's)
    let unclaimed = InputStats::default();
    // Connections that have not published, oldest first, and the publishers by their input.
    let mut waiting: VecDeque<Conn> = VecDeque::new();
    let mut publishers: HashMap<(String, String), Publisher> = HashMap::new();
    let mut buf = vec![0u8; 64 << 10];
    let mut quiet = Quiet::default();
    let mut accept_after = Duration::ZERO;
    while !clock.stopping() {
        // The loop's one wait. It ends when a socket is ready, and after `tick` whatever the
        // sockets do; everything below it returns without waiting.
        let conns: Vec<&Conn> = waiting
            .iter()
            .chain(publishers.values().map(|p| &p.conn))
            .collect();
        let accepted = tokio::select! {
            biased;
            r = listener.accept(), if t0.elapsed() >= accept_after => Some(r),
            () = any_ready(conns) => None,
            () = tokio::time::sleep(limits.tick) => None,
        };
        let now = t0.elapsed();
        match accepted {
            Some(Ok((stream, peer))) => {
                let _ = stream.set_nodelay(true);
                tracing::debug!(%peer, "RTMP connection");
                if waiting.len() >= limits.max_waiting
                    && let Some(old) = waiting.pop_front()
                {
                    quiet.closed(now, old.peer, "", &"displaced by a newer connection");
                }
                let sess = ServerSession::new(limits.session, policy.clone(), now);
                waiting.push_back(RtmpConn::new(stream, peer, sess));
            }
            Some(Err(e)) => {
                // Out of descriptors, say: the same error would come back at once.
                tracing::warn!(?bind, "accept: {e}");
                accept_after = now + Duration::from_millis(200);
            }
            None => {}
        }
        let mut i = 0;
        while let Some(c) = waiting.get_mut(i) {
            let ev = c.turn(
                now,
                &mut buf[..RTMP_WAITING_READ],
                limits.write_stall,
                &unclaimed,
            );
            // A session emits events only once its publish was accepted.
            let published = c
                .sess
                .published()
                .map(|(a, k)| (a.to_owned(), k.expose().to_owned()));
            if let Some(key) = published {
                let Some(mut c) = waiting.remove(i) else {
                    break;
                };
                let route = routes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&key)
                    .cloned();
                let Some(route) = route else {
                    // (its input went between the publish and now)
                    let _ = c.sess.close_local(now, "the input stopped");
                    continue;
                };
                let app = key.0.clone();
                if let Some(mut old) = publishers.remove(&key) {
                    let end = old
                        .conn
                        .sess
                        .close_local(now, "replaced by a new publisher");
                    old.give(end);
                    publisher_closed(&old.conn, &old.wide, &app);
                }
                let wide = {
                    let _in = lock(&route).span.clone().entered();
                    tb_telemetry::wide!("rtmp.connection", peer = c.peer, "rtmp.app" = app.as_str())
                };
                lock(&route).st.connections.inc();
                let p = Publisher {
                    conn: c,
                    wide,
                    route,
                };
                {
                    let _in = p.wide.enter();
                    tracing::info!(peer = %p.conn.peer, app, "RTMP publisher connected");
                }
                p.give(ev);
                publishers.insert(key, p);
            } else if c.sess.wants_close() {
                let Some(c) = waiting.remove(i) else { break };
                quiet.closed(now, c.peer, "", &c.sess.close_reason());
            } else {
                i += 1;
            }
        }
        publishers.retain(|key, p| {
            let st = lock(&p.route).st.clone();
            let ev = p.conn.turn(now, &mut buf, limits.write_stall, &st);
            // (the input stopped: its publisher is closed, and its session was ended there)
            let live = !lock(&p.route).closed && p.give(ev);
            if !live || p.conn.sess.wants_close() {
                publisher_closed(&p.conn, &p.wide, &key.0);
                return false;
            }
            true
        });
    }
    for (_, mut p) in publishers.drain() {
        let end = p
            .conn
            .sess
            .on_transport_error(t0.elapsed(), "server stopping");
        p.give(end);
    }
}

/// Serves an RTMP input on the server's RTMP listener at `bind` (`[listen] rtmp`), for
/// application `app` and stream key `key`, until the clock stops.
///
/// One listener serves every RTMP input, on one thread, and nothing in it waits on a
/// connection: the sockets are read and written only through calls that return `WouldBlock`,
/// the one wait of the loop ends after 50 ms at the latest, and each turn runs every session's
/// timers and looks at the clock. So a peer that stops reading, stops sending, or sends
/// without end can only get its own connection closed (by the session's timeouts and budgets,
/// or after 5 s in which its queued output did not move).
///
/// A connection that has not published holds no input: up to 8 of them are served side by
/// side while the publishers go on, each with 5 s to publish and the session's budget for an
/// unauthenticated peer; a ninth displaces the oldest. `connect` is accepted for an
/// application some input has; `publish` for the application and key of one, whose publisher
/// the connection becomes. If that input has a publisher already, the new one replaces it:
/// the old session ends with `End(Local("replaced by a new publisher"))` and its connection is
/// closed. A publisher that reconnects after a network fault therefore does not wait for its
/// dead connection to time out. Anyone who replaces a publisher knows the key.
///
/// The listener starts with the first RTMP input and stops with the last (`Registered`).
pub fn run_rtmp(
    bind: SocketAddr,
    app: String,
    key: StreamKey,
    sink: Box<dyn EventSink>,
    st: InputStats,
    clock: &dyn Clock,
) {
    let route = RouteSink {
        sink,
        st,
        span: tracing::Span::current(),
        open: false,
        closed: false,
        passphrase: None,
    };
    let start = |routes, stop| -> std::io::Result<std::thread::JoinHandle<()>> {
        let listener = std::net::TcpListener::bind(bind)?;
        std::thread::Builder::new()
            .name("rtmp-listener".into())
            .spawn(move || {
                let clock = crate::time::RealClock::new(Instant::now(), stop);
                serve_rtmp(RtmpLimits::default(), listener, routes, &clock);
            })
    };
    match register(
        &RTMP,
        bind,
        (app.clone(), key.expose().to_owned()),
        route,
        start,
    ) {
        Ok(r) => hold_until_stopped(r, clock),
        Err(e) => tracing::error!(%bind, app, "RTMP listener: {e}"),
    }
}

/// The RTMP listener's loop on a listener that is already bound, with its limits given.
fn serve_rtmp(
    limits: RtmpLimits,
    listener: std::net::TcpListener,
    routes: Routes<(String, String)>,
    clock: &dyn Clock,
) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            tracing::error!("RTMP listener: {e}");
            return;
        }
    };
    rt.block_on(rtmp_listener(listener, routes, clock, limits));
}

/// Whether a datagram from `from` is the input's: any sender without a configured `source`,
/// else that address only (an IPv4 sender seen on a dual-stack socket is its IPv4 address).
fn from_source(source: Option<std::net::IpAddr>, from: SocketAddr) -> bool {
    source.is_none_or(|a| a.to_canonical() == from.ip().to_canonical())
}

/// Receives MPEG-TS over UDP or RTP on `bind` until the clock stops. With `source`, only
/// datagrams from that address are read; the others are counted as errors and dropped
/// unparsed. UDP has no session to accept or refuse, so without it whoever can reach the port
/// is the input (on a network that is not trusted, set it or use SRT with a passphrase).
pub fn run_ts_udp(
    bind: SocketAddr,
    source: Option<std::net::IpAddr>,
    mut sink: Box<dyn EventSink>,
    st: InputStats,
    clock: &dyn Clock,
) {
    let s = match UdpSocket::bind(bind) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(%bind, "TS input: {e}");
            return;
        }
    };
    let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
    let t0 = Instant::now();
    let mut input = TsInput::new(TsInputConfig::default());
    let mut buf = vec![0u8; 65_536];
    tracing::info!(%bind, "TS input listening");
    while !clock.stopping() {
        let evs = match s.recv_from(&mut buf) {
            Ok((_, from)) if !from_source(source, from) => {
                st.errors.inc();
                input.on_tick(t0.elapsed())
            }
            Ok((n, _)) => {
                st.bytes.add(n as u64);
                input.on_datagram(t0.elapsed(), &buf[..n])
            }
            Err(_) => input.on_tick(t0.elapsed()),
        };
        for e in evs {
            if matches!(e.event, InputEvent::Packet(_)) {
                st.packets.inc();
            }
            sink.event_after_loss(e.event, e.after_loss);
        }
    }
    for e in input.finish(t0.elapsed()) {
        sink.event_after_loss(e.event, e.after_loss);
    }
}

/// Serves an SRT input on the server's SRT listener at `bind` (`[listen] srt`) until the
/// clock stops: MPEG-TS over SRT (Haivision's Secure Reliable Transport; `srt-tokio`, pure
/// Rust), from callers whose stream id is the input's `id`, with its `passphrase` if it has
/// one.
///
/// One listener serves every SRT input, with every input's latency (`[input]
/// srt_buffer_ms`; a caller may ask for more). A caller with no stream id, or one that no
/// running input has, is refused (SRT's `Notfound`). Each input serves one caller at a time:
/// a new caller with its stream id replaces the one before. Each connection is a session of
/// its own: when the caller goes (or is replaced), what it sent is finished with `End` and the
/// next caller starts a new one. Lost packets are recovered by SRT within the latency;
/// payloads are TS packets (usually 7 per datagram), read like a UDP input's.
///
/// The listener starts with the first SRT input and stops with the last (`Registered`).
pub fn run_srt(
    bind: SocketAddr,
    id: String,
    passphrase: Option<crate::config::SrtPassphrase>,
    latency: Duration,
    sink: Box<dyn EventSink>,
    st: InputStats,
    clock: &dyn Clock,
) {
    let route = RouteSink {
        sink,
        st,
        span: tracing::Span::current(),
        open: false,
        closed: false,
        passphrase,
    };
    let start = |routes, stop: Arc<AtomicBool>| -> std::io::Result<std::thread::JoinHandle<()>> {
        let (ready, said) = std::sync::mpsc::channel();
        let stop2 = stop.clone();
        let t = std::thread::Builder::new()
            .name("srt-listener".into())
            .spawn(move || {
                let clock = crate::time::RealClock::new(Instant::now(), stop2);
                serve_srt(bind, latency, routes, &clock, &ready);
            })?;
        match said.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(t),
            Ok(Err(e)) => {
                let _ = t.join();
                Err(e)
            }
            Err(_) => {
                stop.store(true, Ordering::Relaxed);
                Err(std::io::Error::other(
                    "the SRT listener did not start in 5 s",
                ))
            }
        }
    };
    match register(&SRT, bind, id.clone(), route, start) {
        Ok(r) => hold_until_stopped(r, clock),
        Err(e) => tracing::error!(%bind, id, "SRT listener: {e}"),
    }
}

/// The SRT listener's loop: binds, says so on `ready`, and hands each caller to its input's
/// driver until the clock stops.
fn serve_srt(
    bind: SocketAddr,
    latency: Duration,
    routes: Routes<String>,
    clock: &dyn Clock,
    ready: &std::sync::mpsc::Sender<std::io::Result<()>>,
) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    rt.block_on(async {
        use futures_util::StreamExt;
        use srt_tokio::access::{RejectReason, ServerRejectReason};
        let (mut listener, mut incoming) = match srt_tokio::SrtListener::builder()
            .latency(latency)
            .bind(bind)
            .await
        {
            Ok(l) => l,
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };
        let _ = ready.send(Ok(()));
        tracing::info!(%bind, "SRT listening");
        let done = Arc::new(AtomicBool::new(false));
        let mut drivers: HashMap<String, (CallerTx, tokio::task::JoinHandle<()>)> = HashMap::new();
        let mut quiet = Quiet::default();
        let t0 = Instant::now();
        while !clock.stopping() {
            let req =
                match tokio::time::timeout(Duration::from_millis(200), incoming.incoming().next())
                    .await
                {
                    Ok(Some(r)) => r,
                    Ok(None) => break,
                    Err(_) => continue,
                };
            let remote = req.remote();
            let sid = req.stream_id().map(|s| s.to_string());
            let route = sid.as_ref().and_then(|s| {
                routes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(s)
                    .cloned()
            });
            let (Some(sid), Some(route)) = (sid.clone(), route) else {
                quiet.refused(
                    t0.elapsed(),
                    remote,
                    &format!("stream id {sid:?}: no such input"),
                );
                let _ = req
                    .reject(RejectReason::Server(ServerRejectReason::Notfound))
                    .await;
                continue;
            };
            let key =
                lock(&route)
                    .passphrase
                    .as_ref()
                    .map(|p| srt_protocol::settings::KeySettings {
                        key_size: srt_protocol::options::KeySize::AES128,
                        passphrase: srt_protocol::options::Passphrase::from(p.expose()),
                    });
            let socket = match tokio::time::timeout(Duration::from_secs(5), req.accept(key)).await {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    quiet.refused(t0.elapsed(), remote, &format!("{sid}: {e}"));
                    continue;
                }
                Err(_) => {
                    quiet.refused(t0.elapsed(), remote, &format!("{sid}: no handshake in 5 s"));
                    continue;
                }
            };
            // (the input's one caller: a new one replaces it, through its driver)
            let tx = match drivers.get(&sid) {
                Some((tx, h)) if !h.is_finished() && !tx.is_closed() => tx.clone(),
                _ => {
                    let (tx, rx) = tokio::sync::mpsc::channel(2);
                    let h = tokio::spawn(srt_driver(route, rx, done.clone()));
                    drivers.insert(sid, (tx.clone(), h));
                    tx
                }
            };
            let _ = tx.send((socket, remote)).await;
        }
        done.store(true, Ordering::Relaxed);
        for (_, (tx, h)) in drivers.drain() {
            drop(tx);
            let _ = h.await;
        }
        listener.close().await;
    });
}

/// Where the SRT listener hands an input's callers.
type CallerTx = tokio::sync::mpsc::Sender<(srt_tokio::SrtSocket, SocketAddr)>;

/// What an input's driver waits for: a new caller, or its caller's next datagram.
enum Got<T> {
    Caller(Option<Box<(srt_tokio::SrtSocket, SocketAddr)>>),
    /// `None`: nothing within 100 ms; `Some(None)`: the caller went.
    Data(Option<Option<T>>),
}

/// One SRT input's sessions: its caller's datagrams read as MPEG-TS into its route, a new
/// caller replacing the one before, until the input stops (its route closed) or the listener
/// does (`done`).
async fn srt_driver(
    route: Route,
    mut callers: tokio::sync::mpsc::Receiver<(srt_tokio::SrtSocket, SocketAddr)>,
    done: Arc<AtomicBool>,
) {
    use futures_util::StreamExt;
    let t0 = Instant::now();
    let span = lock(&route).span.clone();
    let give = |evs: Vec<tb_tsin::TsEvent>| -> bool {
        let mut r = lock(&route);
        evs.into_iter().all(|e| r.give(e.event, e.after_loss))
    };
    let mut cur: Option<(srt_tokio::SrtSocket, TsInput, SocketAddr)> = None;
    while !done.load(Ordering::Relaxed) && !lock(&route).closed {
        let got = {
            let next = async {
                match cur.as_mut() {
                    Some((s, _, _)) => s.next().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                c = callers.recv() => Got::Caller(c.map(Box::new)),
                d = tokio::time::timeout(Duration::from_millis(100), next) => Got::Data(d.ok()),
            }
        };
        let evs = match got {
            Got::Caller(None) => break,
            Got::Caller(Some(c)) => {
                let (socket, remote) = *c;
                let mut evs = Vec::new();
                if let Some((_, mut input, was)) = cur.take() {
                    let _in = span.enter();
                    tracing::info!(%was, by = %remote, "SRT caller replaced");
                    evs = input.finish(t0.elapsed());
                }
                lock(&route).st.connections.inc();
                {
                    let _in = span.enter();
                    tracing::info!(peer = %remote, "SRT caller connected");
                }
                cur = Some((socket, TsInput::new(TsInputConfig::default()), remote));
                evs
            }
            Got::Data(Some(Some(Ok((_, data))))) => match cur.as_mut() {
                Some((_, input, _)) => {
                    lock(&route).st.bytes.add(data.len() as u64);
                    input.on_datagram(t0.elapsed(), &data)
                }
                None => Vec::new(),
            },
            Got::Data(Some(r)) => {
                // (the caller went, or its connection failed)
                let Some((_, mut input, peer)) = cur.take() else {
                    continue;
                };
                let _in = span.enter();
                match r {
                    Some(Err(e)) => tracing::warn!(%peer, "SRT receive: {e}"),
                    _ => tracing::info!(%peer, "SRT caller gone"),
                }
                input.finish(t0.elapsed())
            }
            Got::Data(None) => match cur.as_mut() {
                Some((_, input, _)) => input.on_tick(t0.elapsed()),
                None => Vec::new(),
            },
        };
        if !give(evs) {
            return;
        }
    }
    if let Some((_, mut input, _)) = cur.take() {
        give(input.finish(t0.elapsed()));
    }
}

/// One pass over a file input's file, in whichever container it is (`tb_container::sniff`):
/// MPEG-TS through `tb-tsin`, Matroska and MP4 through `tb-container`.
enum FilePass {
    Ts {
        r: std::io::BufReader<std::fs::File>,
        demux: Box<tb_tsin::Demuxer>,
        buf: Vec<u8>,
        flushed: bool,
    },
    Mkv(tb_container::mkv::Mkv<std::io::BufReader<std::fs::File>>),
    Mp4(tb_container::mp4::Mp4<std::io::BufReader<std::fs::File>>),
}

impl FilePass {
    /// Opens `path` for a pass: its container by its first bytes.
    fn open(path: &std::path::Path) -> Result<(Self, Vec<tb_container::Skipped>), String> {
        use std::io::{BufReader, Read};
        let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
        let mut head = [0u8; 377];
        let mut n = 0;
        while n < head.len() {
            match f.read(&mut head[n..]) {
                Ok(0) => break,
                Ok(k) => n += k,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        let f = std::fs::File::open(path).map_err(|e| e.to_string())?;
        let r = BufReader::with_capacity(1 << 20, f);
        match tb_container::sniff(&head[..n]) {
            // (an MPEG-TS file is read as before: from its first byte, whatever it is)
            Some(tb_container::Container::MpegTs) | None => Ok((
                FilePass::Ts {
                    r,
                    demux: Box::new(tb_tsin::Demuxer::new(tb_tsin::DemuxConfig::default())),
                    buf: vec![0u8; 188 * 512],
                    flushed: false,
                },
                Vec::new(),
            )),
            Some(tb_container::Container::Matroska) => {
                Ok((FilePass::Mkv(tb_container::mkv::Mkv::new(r)), Vec::new()))
            }
            Some(tb_container::Container::Mp4) => {
                let m = tb_container::mp4::Mp4::open(r).map_err(|e| e.to_string())?;
                let skipped = m.skipped().to_vec();
                Ok((FilePass::Mp4(m), skipped))
            }
        }
    }

    /// The tracks a Matroska file leaves out (known once its tracks are read).
    fn skipped(&self) -> Vec<tb_container::Skipped> {
        match self {
            FilePass::Mkv(m) => m.skipped().to_vec(),
            _ => Vec::new(),
        }
    }

    /// The next events, with whether data was lost before each; `None` at the end of the
    /// file.
    fn next(&mut self, st: &InputStats) -> Result<Option<Vec<(InputEvent, bool)>>, String> {
        match self {
            FilePass::Ts {
                r,
                demux,
                buf,
                flushed,
            } => {
                if *flushed {
                    return Ok(None);
                }
                match std::io::Read::read(r, buf) {
                    Ok(0) => {
                        demux.flush();
                        *flushed = true;
                    }
                    Ok(n) => {
                        st.bytes.add(n as u64);
                        demux.push_bytes(&buf[..n]);
                    }
                    Err(e) => return Err(e.to_string()),
                }
                Ok(Some(
                    demux
                        .take_events()
                        .into_iter()
                        .map(|e| (e.event, e.after_loss))
                        .collect(),
                ))
            }
            FilePass::Mkv(m) => Self::batch(|| m.next_event(), st),
            FilePass::Mp4(m) => Self::batch(|| m.next_event(), st),
        }
    }

    fn batch(
        mut next: impl FnMut() -> Result<Option<InputEvent>, tb_container::ContainerError>,
        st: &InputStats,
    ) -> Result<Option<Vec<(InputEvent, bool)>>, String> {
        let mut v = Vec::new();
        while v.len() < 64 {
            match next().map_err(|e| e.to_string())? {
                Some(e) => {
                    if let InputEvent::Packet(p) = &e {
                        st.bytes.add(p.data.len() as u64);
                    }
                    v.push((e, false));
                }
                None if v.is_empty() => return Ok(None),
                None => break,
            }
        }
        Ok(Some(v))
    }
}

/// Says once which tracks of a file input are not read: bitmap subtitles (PGS, VobSub, DVB)
/// as a warning, since a program that captions the input's subtitles cannot use them.
fn report_skipped(path: &std::path::Path, skipped: &[tb_container::Skipped]) {
    for s in skipped {
        let lang = s.language.map_or_else(
            || "und".to_owned(),
            |l| String::from_utf8_lossy(&l).into_owned(),
        );
        if s.bitmap {
            tracing::warn!(
                path = %path.display(),
                track = s.track,
                language = lang,
                "file input: a bitmap subtitle track ({}) is not read",
                s.what
            );
        } else {
            tracing::info!(
                path = %path.display(),
                track = s.track,
                language = lang,
                "file input: a track is not carried ({})",
                s.what
            );
        }
    }
}

/// Plays a file as an input, looped, paced by its own time stamps (a standby source, SPEC
/// §9.5 level 2, or a live input). The file is MPEG-TS, Matroska / WebM or MP4, told by its
/// first bytes (`tb_container::sniff`); the containers other than MPEG-TS are read in pure
/// Rust by `tb-container`, and their text subtitle tracks come out as `Text` streams. The
/// passes are one session: at the loop point the file's stamps jump back and nothing else
/// happens, as with a source that splices its content, and the input goes on across the jump
/// (`continuity`). Each pass is paced on from where the one before ended.
///
/// With a `speed` (film mode, `crate::speed`), every time stamp of the file is at that speed
/// before anything else sees it, the pacing included: the file is played slower or faster.
pub fn run_file(
    path: std::path::PathBuf,
    speed: Option<crate::speed::Speed>,
    mut sink: Box<dyn EventSink>,
    st: InputStats,
    clock: &dyn Clock,
) {
    // Events are handed over this far ahead of their time stamps (the decoder and mapper
    // absorb it as arrival jitter).
    let lead = Duration::from_millis(300);
    // When the pass before ends: one step after its last packet was due.
    let mut goes_on: Option<Instant> = None;
    let mut reported = false;
    while !clock.stopping() {
        let (mut pass, mut skipped) = match FilePass::open(&path) {
            Ok(p) => p,
            Err(e) => {
                tracing::error!(path = %path.display(), "file input: {e}");
                std::thread::sleep(Duration::from_secs(5));
                continue;
            }
        };
        st.connections.inc();
        let mut origin: Option<(Instant, i64)> = None;
        let start = goes_on.unwrap_or_else(Instant::now);
        // The stream the passes are joined by, which is the one the input's time stamps are
        // carried on by across the loop (`continuity`: the video, if the file has one): when
        // its first and its last packet of this pass were due, and its step. A file whose
        // sound is shorter than its pictures (or begins before them) is as long as its
        // pictures to the time stamps; paced by another stream it ran that much off them,
        // every pass: 8 ms in 24 s, a clock 333 parts per million fast.
        let mut video: Option<tb_media::StreamIndex> = None;
        let mut has_streams = false;
        let mut bases: std::collections::HashMap<tb_media::StreamIndex, tb_media::Rational> =
            Default::default();
        let mut first: Option<(tb_media::StreamIndex, Instant, Instant, Duration)> = None;
        let mut delivered = 0u64;
        let mut speed_bases = crate::speed::StreamBases::default();
        let mut deliver = |events: Vec<(InputEvent, bool)>,
                           sink: &mut dyn EventSink,
                           origin: &mut Option<(Instant, i64)>|
         -> bool {
            for (e, after_loss) in events {
                if let InputEvent::Streams(list) = &e {
                    has_streams = true;
                    video = list
                        .iter()
                        .find(|i| i.codec.kind() == tb_media::MediaKind::Video)
                        .map(|i| i.index);
                    bases = list.iter().map(|i| (i.index, i.time_base)).collect();
                }
                if let InputEvent::Packet(p) = &e
                    && let Some(t) = p.dts.or(p.pts)
                {
                    // (an MPEG-TS stream's 90 kHz is 300 ticks of 27 MHz, as before)
                    let tb = bases
                        .get(&p.stream)
                        .copied()
                        .unwrap_or(tb_media::Rational::MPEG_90K);
                    let t = tb.rescale(t, tb_media::Rational::MPEG_27M);
                    let (o_wall, o_t) = *origin.get_or_insert((start, t));
                    let due = o_wall + Duration::from_nanos((t - o_t).max(0) as u64 * 1000 / 27);
                    match &mut first {
                        Some((s, _, was, step)) if *s == p.stream => {
                            let d = due.saturating_duration_since(*was);
                            if !d.is_zero() && d <= Duration::from_millis(200) {
                                *step = d;
                            }
                            *was = (*was).max(due);
                        }
                        Some(_) => {}
                        // (a file with no video, or none announced: its first stream)
                        None if video.is_none_or(|v| v == p.stream) || !has_streams => {
                            first = Some((p.stream, due, due, Duration::from_nanos(33_366_667)));
                        }
                        None => {}
                    }
                    while Instant::now() + lead < due {
                        if clock.stopping() {
                            return false;
                        }
                        std::thread::sleep(
                            (due - lead - Instant::now()).min(Duration::from_millis(20)),
                        );
                    }
                    st.packets.inc();
                    delivered += 1;
                }
                sink.event_after_loss(e, after_loss);
            }
            true
        };
        loop {
            match pass.next(&st) {
                Ok(Some(mut events)) => {
                    if let Some(s) = speed {
                        s.events(&mut events, &mut speed_bases);
                    }
                    if !reported {
                        skipped.extend(pass.skipped());
                        if events
                            .iter()
                            .any(|(e, _)| matches!(e, InputEvent::Streams(_)))
                        {
                            report_skipped(&path, &skipped);
                            reported = true;
                        }
                    }
                    if !deliver(events, sink.as_mut(), &mut origin) {
                        return;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!(path = %path.display(), "file input: {e}");
                    st.errors.inc();
                    break;
                }
            }
        }
        if delivered == 0 {
            // (a file with nothing to play is not read again at once)
            std::thread::sleep(Duration::from_secs(5));
        }
        // A file that is behind the wall clock (a slow disk, a stopped machine) starts its
        // next pass now, not in the past.
        // The next pass begins so that the joining stream's first packet comes one step
        // after its last: as far before that as its first packet was after this pass's
        // start.
        goes_on = first
            .map(|(_, began, was, step)| was + step - began.saturating_duration_since(start))
            .filter(|t| {
                t.checked_duration_since(Instant::now()).is_some() || {
                    Instant::now().duration_since(*t) < Duration::from_secs(1)
                }
            });
    }
    sink.event(InputEvent::End(EndReason::Closed));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use tb_rtmp::amf0::Amf0Value;
    use tb_rtmp::chunk::ChunkEncoder;
    use tb_rtmp::handshake::{ClientHandshake, PACKET_SIZE};
    use tb_rtmp::message::{Command, UserControl};
    use tb_rtmp::{ChunkStreamId, Message, MessageStreamId, MessageType, RtmpTime};

    struct Collect(Arc<Mutex<Vec<InputEvent>>>);
    impl EventSink for Collect {
        fn event(&mut self, ev: InputEvent) {
            if let Ok(mut v) = self.0.lock() {
                v.push(ev);
            }
        }
    }

    /// An RTMP listener on a free port of 127.0.0.1, application "live", key "k".
    struct Server {
        addr: SocketAddr,
        got: Arc<Mutex<Vec<InputEvent>>>,
        stop: Arc<AtomicBool>,
        thread: std::thread::JoinHandle<()>,
    }

    impl Server {
        fn start(limits: RtmpLimits) -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let clock = crate::time::RealClock::new(Instant::now(), stop.clone());
            let got = Arc::new(Mutex::new(Vec::new()));
            // Bound here, so the port is the listener's from the start.
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            // (one input: application "live", key "k")
            let routes: Routes<(String, String)> = Arc::default();
            routes.lock().unwrap().insert(
                ("live".into(), "k".into()),
                Arc::new(Mutex::new(RouteSink {
                    sink: Box::new(Collect(got.clone())),
                    st: InputStats::default(),
                    span: tracing::Span::none(),
                    open: false,
                    closed: false,
                    passphrase: None,
                })),
            );
            let thread = std::thread::spawn(move || serve_rtmp(limits, listener, routes, &clock));
            Server {
                addr,
                got,
                stop,
                thread,
            }
        }

        fn connect(&self) -> TcpStream {
            TcpStream::connect(self.addr).unwrap()
        }

        fn events(&self) -> Vec<InputEvent> {
            self.got.lock().unwrap().clone()
        }

        /// Waits until the events satisfy `f`, at most `within`.
        fn wait_for(&self, what: &str, within: Duration, f: impl Fn(&[InputEvent]) -> bool) {
            let t = Instant::now();
            while !f(&self.events()) {
                assert!(t.elapsed() < within, "{what}: {:?}", kinds(&self.events()));
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        /// Stops the listener, which has a second to notice: its loop is not held by anything.
        fn stop(self) {
            self.stop.store(true, Ordering::Relaxed);
            let t = Instant::now();
            while !self.thread.is_finished() {
                assert!(
                    t.elapsed() < Duration::from_secs(1),
                    "the listener is stuck"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            self.thread.join().unwrap();
        }
    }

    /// The events as letters: S(treams), P(acket), and the End reasons.
    fn kinds(ev: &[InputEvent]) -> String {
        ev.iter()
            .map(|e| match e {
                InputEvent::Streams(_) => 'S',
                InputEvent::Packet(_) => 'P',
                InputEvent::End(EndReason::Closed) => 'C',
                InputEvent::End(EndReason::Local(_)) => 'L',
                InputEvent::End(EndReason::Transport(_)) => 'T',
                InputEvent::End(EndReason::Protocol(_)) => 'X',
            })
            .collect()
    }

    /// What a publisher sends, built without reading the replies (the server needs none).
    struct Client {
        enc: ChunkEncoder,
    }

    impl Client {
        /// C0, C1 and C2.
        fn handshake() -> Vec<u8> {
            let (_, mut b) = ClientHandshake::start(1, 0);
            b.extend_from_slice(&[0x5A; PACKET_SIZE]);
            b
        }

        fn message(&mut self, m: &Message) -> Vec<u8> {
            let mut b = Vec::new();
            self.enc.write(m, &mut b).unwrap();
            b
        }

        fn command(
            &mut self,
            stream: u32,
            name: &str,
            object: Amf0Value,
            arg: Amf0Value,
        ) -> Vec<u8> {
            let c = Command {
                name: name.into(),
                transaction: 1.0,
                object,
                args: vec![arg],
            };
            let csid = ChunkStreamId::new(if stream == 0 { 3 } else { 8 }).unwrap();
            self.message(&c.to_message(csid, MessageStreamId(stream)))
        }

        /// The handshake, `connect` to "live", `createStream`, and `publish` of `key`.
        fn publish(key: &str) -> (Self, Vec<u8>) {
            let mut c = Client {
                enc: ChunkEncoder::new(),
            };
            let mut b = Self::handshake();
            let app = Amf0Value::object([("app", Amf0Value::string("live"))]);
            b.extend(c.command(0, "connect", app, Amf0Value::Null));
            b.extend(c.command(0, "createStream", Amf0Value::Null, Amf0Value::Null));
            b.extend(c.command(1, "publish", Amf0Value::Null, Amf0Value::string(key)));
            (c, b)
        }

        fn media(&mut self, video: bool, ts: u32, payload: &[u8]) -> Vec<u8> {
            self.message(&Message {
                csid: ChunkStreamId::new(if video { 6 } else { 4 }).unwrap(),
                timestamp: RtmpTime(ts),
                type_id: if video {
                    MessageType::VIDEO
                } else {
                    MessageType::AUDIO
                },
                stream: MessageStreamId(1),
                payload: payload.to_vec(),
            })
        }

        /// AVC and AAC sequence headers: both tracks known, so `Streams` follows at once.
        fn headers(&mut self) -> Vec<u8> {
            let mut b = self.media(true, 0, &[0x17, 0, 0, 0, 0, 1, 0x64, 0, 0x1F]);
            b.extend(self.media(false, 0, &[0xAF, 0, 0x12, 0x10]));
            b
        }

        fn frame(&mut self, ts: u32) -> Vec<u8> {
            self.media(true, ts, &[0x17, 1, 0, 0, 0, 0, 0, 0, 1, 0x65])
        }

        fn ping(&mut self, n: u32) -> Vec<u8> {
            self.message(&UserControl::PingRequest(n).to_message())
        }
    }

    /// Reads until the server closes the connection; panics if it has not within `within`.
    fn expect_closed(s: &mut TcpStream, within: Duration) {
        s.set_read_timeout(Some(within)).unwrap();
        let mut buf = [0u8; 4096];
        loop {
            match s.read(&mut buf) {
                Ok(0) => return,
                Ok(_) => {}
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    panic!("the server did not close the connection")
                }
                Err(_) => return, // reset
            }
        }
    }

    /// Writes pings without ever reading until the server closes the connection; `false` if
    /// it has not after `within`.
    fn flood_pings(mut s: TcpStream, mut c: Client, within: Duration) -> bool {
        s.set_write_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let t = Instant::now();
        let mut n = 0;
        while t.elapsed() < within {
            let mut b = Vec::new();
            for _ in 0..1000 {
                n += 1;
                b.extend(c.ping(n));
            }
            match s.write_all(&b) {
                Ok(()) => {}
                // Its buffers are full and the server takes no more: still open.
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(_) => return true,
            }
        }
        false
    }

    /// The audit's first finding. A client completes the handshake, then sends ping requests
    /// without end and never reads. The old loop answered each one with a blocking write and
    /// was stuck in it for good once the client's buffers were full: the input was dead and
    /// did not see the server stopping. Now the client is closed (it has an unauthenticated
    /// peer's budget), a real publisher is served meanwhile, and the listener stops.
    #[test]
    fn rtmp_peer_that_never_reads_cannot_hold_the_listener() {
        let srv = Server::start(RtmpLimits::default());
        let mut hostile = srv.connect();
        hostile.write_all(&Client::handshake()).unwrap();
        let client = Client {
            enc: ChunkEncoder::new(),
        };
        let flood =
            std::thread::spawn(move || flood_pings(hostile, client, Duration::from_secs(10)));
        let mut real = srv.connect();
        let (mut c, bytes) = Client::publish("k");
        real.write_all(&bytes).unwrap();
        real.write_all(&c.headers()).unwrap();
        real.write_all(&c.frame(0)).unwrap();
        srv.wait_for("the real publisher", Duration::from_secs(3), |e| {
            kinds(e) == "SP"
        });
        assert!(flood.join().unwrap(), "the flooding client was not closed");
        srv.stop();
    }

    /// The same client with the key: it publishes, then floods and never reads. No budget
    /// applies to a publisher, so this is the write that used to block forever. The session's
    /// output queue fills and the session ends; the listener goes on and stops when asked.
    #[test]
    fn rtmp_publisher_that_never_reads_is_closed() {
        let srv = Server::start(RtmpLimits::default());
        let mut hostile = srv.connect();
        let (mut c, bytes) = Client::publish("k");
        hostile.write_all(&bytes).unwrap();
        hostile.write_all(&c.headers()).unwrap();
        srv.wait_for("publish", Duration::from_secs(3), |e| kinds(e) == "S");
        let flood = std::thread::spawn(move || flood_pings(hostile, c, Duration::from_secs(20)));
        srv.wait_for("the end of its session", Duration::from_secs(20), |e| {
            kinds(e) == "SL"
        });
        assert!(
            flood.join().unwrap(),
            "the flooding publisher was not closed"
        );
        // The input is free: the next publisher is served.
        let mut next = srv.connect();
        let (mut c, bytes) = Client::publish("k");
        next.write_all(&bytes).unwrap();
        next.write_all(&c.headers()).unwrap();
        srv.wait_for("the next publisher", Duration::from_secs(3), |e| {
            kinds(e) == "SLS"
        });
        srv.stop();
    }

    /// A socket that takes no output, and gives `input` once.
    struct Stuck {
        input: RefCell<Vec<u8>>,
        writable: Cell<bool>,
    }

    impl NonBlocking for Stuck {
        fn try_read(&self, buf: &mut [u8]) -> std::io::Result<usize> {
            let mut input = self.input.borrow_mut();
            if input.is_empty() {
                return Err(ErrorKind::WouldBlock.into());
            }
            let n = input.len().min(buf.len());
            buf[..n].copy_from_slice(&input[..n]);
            input.drain(..n);
            Ok(n)
        }
        fn try_write(&self, buf: &[u8]) -> std::io::Result<usize> {
            if self.writable.get() {
                Ok(buf.len())
            } else {
                Err(ErrorKind::WouldBlock.into())
            }
        }
    }

    fn stuck_conn(input: Vec<u8>, writable: bool) -> RtmpConn<Stuck> {
        let limits = RtmpLimits::default();
        let stream = Stuck {
            input: RefCell::new(input),
            writable: Cell::new(writable),
        };
        let policy = AllowList::new().allow("live", "k");
        let sess = ServerSession::new(limits.session, policy, Duration::ZERO);
        RtmpConn::new(stream, "127.0.0.1:1".parse().unwrap(), sess)
    }

    /// One connection's turn, with the socket stood in for: output that does not move for the
    /// stall time closes the connection, and the session's timers run on a turn in which the
    /// socket gave nothing and took nothing.
    #[test]
    fn rtmp_turn_enforces_the_write_stall_and_runs_the_timers() {
        let st = InputStats::default();
        let stall = Duration::from_secs(2);
        let mut buf = vec![0u8; 4096];
        let ms = Duration::from_millis;
        // The handshake's reply is queued and the peer takes none of it.
        let mut c = stuck_conn(Client::handshake(), false);
        c.turn(ms(100), &mut buf, stall, &st);
        assert!(!c.sess.pending_output().is_empty() && !c.sess.wants_close());
        c.turn(ms(2099), &mut buf, stall, &st);
        assert!(!c.sess.wants_close());
        c.turn(ms(2100), &mut buf, stall, &st);
        assert_eq!(
            c.sess.close_reason(),
            Some(&tb_rtmp::CloseReason::Transport(
                "peer has not read for 2s".into()
            ))
        );
        // Output that moves again is not a stall.
        let mut c = stuck_conn(Client::handshake(), false);
        c.turn(ms(0), &mut buf, stall, &st);
        c.stream.writable.set(true);
        c.turn(ms(1900), &mut buf, stall, &st);
        assert!(c.sess.pending_output().is_empty() && c.stalled.is_none());
        c.turn(ms(4000), &mut buf, stall, &st);
        assert!(!c.sess.wants_close());
        // A silent peer: nothing to read, nothing to write, and the timeout still fires.
        let mut c = stuck_conn(Vec::new(), true);
        c.turn(ms(4999), &mut buf, stall, &st);
        assert!(!c.sess.wants_close());
        c.turn(ms(5000), &mut buf, stall, &st);
        assert_eq!(
            c.sess.close_reason(),
            Some(&tb_rtmp::CloseReason::Timeout("handshake"))
        );
    }

    /// The audit's second finding. Connections that send nothing used to be served one at a
    /// time, each holding the input for the 15 s publish timeout. Now they wait side by side:
    /// with more of them open than there are places, a publisher is served at once, and the
    /// oldest idle connections were displaced.
    #[test]
    fn rtmp_idle_connections_do_not_keep_a_publisher_out() {
        let limits = RtmpLimits::default();
        let srv = Server::start(limits);
        let mut idle: Vec<TcpStream> = (0..limits.max_waiting + 4).map(|_| srv.connect()).collect();
        let t = Instant::now();
        let mut real = srv.connect();
        let (mut c, bytes) = Client::publish("k");
        real.write_all(&bytes).unwrap();
        real.write_all(&c.headers()).unwrap();
        srv.wait_for("the publisher", Duration::from_secs(2), |e| kinds(e) == "S");
        assert!(t.elapsed() < limits.session.publish_timeout);
        // The first four gave way to later ones; the rest are closed by their publish timeout.
        for s in &mut idle[..4] {
            expect_closed(s, Duration::from_secs(1));
        }
        // More idle connections do not displace the publisher.
        let _more: Vec<TcpStream> = (0..limits.max_waiting + 4).map(|_| srv.connect()).collect();
        real.write_all(&c.frame(0)).unwrap();
        srv.wait_for("its frame", Duration::from_secs(2), |e| kinds(e) == "SP");
        srv.stop();
    }

    /// Only a connection that presents the key takes the publisher's place: a wrong key is
    /// refused and the publisher goes on; the right key replaces it, and the old session ends
    /// with `End(Local)` before the new one's `Streams`.
    #[test]
    fn rtmp_new_publisher_replaces_the_old_and_a_wrong_key_does_not() {
        let srv = Server::start(RtmpLimits::default());
        let mut first = srv.connect();
        let (mut c1, bytes) = Client::publish("k");
        first.write_all(&bytes).unwrap();
        first.write_all(&c1.headers()).unwrap();
        srv.wait_for("the first publisher", Duration::from_secs(3), |e| {
            kinds(e) == "S"
        });
        let mut wrong = srv.connect();
        let (mut cw, bytes) = Client::publish("K");
        wrong.write_all(&bytes).unwrap();
        // It may already be refused when its media is written.
        let _ = wrong.write_all(&cw.headers());
        expect_closed(&mut wrong, Duration::from_secs(3));
        first.write_all(&c1.frame(0)).unwrap();
        srv.wait_for("the first publisher's frame", Duration::from_secs(3), |e| {
            kinds(e) == "SP"
        });
        let mut second = srv.connect();
        let (mut c2, bytes) = Client::publish("k");
        second.write_all(&bytes).unwrap();
        second.write_all(&c2.headers()).unwrap();
        srv.wait_for("the replacement", Duration::from_secs(3), |e| {
            kinds(e) == "SPLS"
        });
        assert_eq!(
            srv.events()[2],
            InputEvent::End(EndReason::Local("replaced by a new publisher".into()))
        );
        expect_closed(&mut first, Duration::from_secs(3));
        second.write_all(&c2.frame(0)).unwrap();
        srv.wait_for(
            "the second publisher's frame",
            Duration::from_secs(3),
            |e| kinds(e) == "SPLSP",
        );
        srv.stop();
    }

    /// A real ffmpeg publishes to the listener (skipped when ffmpeg is absent).
    #[test]
    fn rtmp_publish_from_ffmpeg() {
        if std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_err()
        {
            {
                let why = String::from("ffmpeg not found: skipped");
                assert!(
                    std::env::var_os("TB_ALLOW_SKIP").is_some(),
                    "this test cannot run here: {why} (TB_ALLOW_SKIP=1 lets it skip)"
                );
                eprintln!("SKIPPED, NOT A PASS: {why}")
            };
            return;
        }
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let clock = crate::time::RealClock::new(Instant::now(), stop.clone());
        let got = Arc::new(Mutex::new(Vec::new()));
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let g2 = got.clone();
        let h = std::thread::spawn(move || {
            run_rtmp(
                addr,
                "live".into(),
                "k".into(),
                Box::new(Collect(g2)),
                InputStats::default(),
                &clock,
            )
        });
        std::thread::sleep(Duration::from_millis(200));
        let out = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x240:rate=30",
                "-t",
                "2",
            ])
            .args([
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "30",
                "-f",
                "flv",
            ])
            .arg(format!("rtmp://127.0.0.1:{port}/live/k"))
            .output()
            .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        h.join().unwrap();
        let v = got.lock().unwrap();
        if !out.status.success() {
            // An ffmpeg without the FLV muxer or RTMP protocol: nothing to check.
            eprintln!("ffmpeg failed: {}", String::from_utf8_lossy(&out.stderr));
            return;
        }
        assert!(
            matches!(v.first(), Some(InputEvent::Streams(_))),
            "{:?}",
            v.first()
        );
        assert!(
            v.iter()
                .filter(|e| matches!(e, InputEvent::Packet(_)))
                .count()
                >= 50
        );
        assert!(matches!(v.last(), Some(InputEvent::End(_))));
    }

    /// An input run as the server runs it, on a shared listener: its events and its stop.
    struct Running {
        got: Arc<Mutex<Vec<InputEvent>>>,
        stop: Arc<AtomicBool>,
        thread: std::thread::JoinHandle<()>,
    }

    impl Running {
        fn start(f: impl FnOnce(Box<dyn EventSink>, &dyn Clock) + Send + 'static) -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let got = Arc::new(Mutex::new(Vec::new()));
            let (s2, g2) = (stop.clone(), got.clone());
            let thread = std::thread::spawn(move || {
                let clock = crate::time::RealClock::new(Instant::now(), s2);
                f(Box::new(Collect(g2)), &clock);
            });
            Running { got, stop, thread }
        }
        fn kinds(&self) -> String {
            kinds(&self.got.lock().unwrap())
        }
        fn wait_for(&self, what: &str, want: &str) {
            let t = Instant::now();
            while !self.kinds().starts_with(want) {
                assert!(
                    t.elapsed() < Duration::from_secs(5),
                    "{what}: {}",
                    self.kinds()
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        /// Stops the input (as a reload or the server's stop does): its thread ends.
        fn stop(self) -> String {
            self.stop.store(true, Ordering::Relaxed);
            let got = self.got.clone();
            self.thread.join().unwrap();
            kinds(&got.lock().unwrap())
        }
    }

    fn free_port(udp: bool) -> SocketAddr {
        if udp {
            UdpSocket::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
        } else {
            TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
        }
    }

    /// The one RTMP listener (SPEC §13.5.1 `[listen] rtmp`) serves every RTMP input, each by
    /// its application and key: a publish goes to its own input only, a key no input has is
    /// refused, an input that stops ends its session (`End(Local)`) and closes its publisher
    /// while the others go on, and the port closes with the last input.
    #[test]
    fn one_rtmp_listener_serves_every_input_by_its_key() {
        let addr = free_port(false);
        let input = |key: &'static str| {
            Running::start(move |sink, clock| {
                run_rtmp(
                    addr,
                    "live".into(),
                    key.into(),
                    sink,
                    InputStats::default(),
                    clock,
                )
            })
        };
        let (a, b) = (input("ka"), input("kb"));
        std::thread::sleep(Duration::from_millis(200));
        let publish = |key: &str| {
            let mut s = TcpStream::connect(addr).unwrap();
            let (mut c, bytes) = Client::publish(key);
            s.write_all(&bytes).unwrap();
            let _ = s.write_all(&c.headers());
            (s, c)
        };
        let (mut sa, _) = publish("ka");
        a.wait_for("a's publisher", "S");
        assert_eq!(b.kinds(), "");
        let (mut sb, mut cb) = publish("kb");
        b.wait_for("b's publisher", "S");
        let (mut sc, _) = publish("kc");
        expect_closed(&mut sc, Duration::from_secs(3));
        assert_eq!((a.kinds(), b.kinds()), ("S".into(), "S".into()));
        // a stops: its session ends, its publisher is closed, b goes on
        assert_eq!(a.stop(), "SL");
        expect_closed(&mut sa, Duration::from_secs(3));
        sb.write_all(&cb.frame(0)).unwrap();
        b.wait_for("b's frame", "SP");
        // b, the last: the port closes
        assert_eq!(b.stop(), "SPL");
        expect_closed(&mut sb, Duration::from_secs(3));
        assert!(
            TcpStream::connect(addr).is_err(),
            "the RTMP listener's port is still open"
        );
    }

    /// The one SRT listener (SPEC §13.5.1 `[listen] srt`) serves every SRT input, each by its
    /// stream id (the input's id) and with its own passphrase: a caller reaches its input only,
    /// one with an unknown stream id or without the input's passphrase is refused, and an
    /// input that stops leaves the others on.
    #[test]
    fn one_srt_listener_serves_every_input_by_its_stream_id() {
        const PASS: &str = "correct horse battery";
        let addr = free_port(true);
        let input = |id: &'static str, pass: Option<&'static str>| {
            Running::start(move |sink, clock| {
                let p = pass.and_then(|p| crate::config::SrtPassphrase::new(p.into()));
                let ms = Duration::from_millis(120);
                run_srt(addr, id.into(), p, ms, sink, InputStats::default(), clock)
            })
        };
        let (a, b) = (input("a", Some(PASS)), input("b", None));
        std::thread::sleep(Duration::from_millis(300));
        let ts = include_bytes!("../../tb-player/src/testdata/server_mpeg2_captions.ts");
        // (a runtime of its own threads: a caller's socket sends from its tasks)
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let call = |id: &str, pass: Option<&str>| {
            rt.block_on(async {
                let mut b = srt_tokio::SrtSocket::builder().latency(Duration::from_millis(120));
                if let Some(p) = pass {
                    b = b.encryption(16, p);
                }
                tokio::time::timeout(Duration::from_secs(3), b.call(addr, Some(id)))
                    .await
                    .ok()
                    .and_then(Result::ok)
            })
        };
        let send = |s: &mut srt_tokio::SrtSocket| {
            rt.block_on(async {
                use futures_util::SinkExt;
                // (paced: a burst is more than SRT's sender takes at once, and it drops the rest)
                for d in ts[..188 * 7 * 200].chunks(188 * 7) {
                    s.send((Instant::now(), bytes::Bytes::copy_from_slice(d)))
                        .await
                        .unwrap();
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
        };
        let mut cb = call("b", None).expect("b's caller");
        send(&mut cb);
        b.wait_for("b's caller", "S");
        assert_eq!(a.kinds(), "");
        assert!(call("zz", None).is_none(), "an unknown stream id was taken");
        assert!(call("a", None).is_none(), "a's passphrase was not asked");
        let mut ca = call("a", Some(PASS)).expect("a's caller");
        send(&mut ca);
        a.wait_for("a's caller", "S");
        let ka = a.stop();
        assert!(ka.starts_with('S') && ka.ends_with('L'), "{ka}");
        let mut cb2 = call("b", None).expect("b's caller, after a stopped");
        send(&mut cb2);
        let kb = b.stop();
        // (the second caller replaced the first: that session ended, another began)
        assert!(kb.matches('S').count() >= 2, "{kb}");
        drop((ca, cb, cb2));
    }

    #[test]
    fn a_ts_udp_source_admits_that_address_only() {
        let from = |s: &str| s.parse::<SocketAddr>().unwrap();
        assert!(from_source(None, from("203.0.113.9:4000")));
        let only = Some("192.0.2.10".parse().unwrap());
        assert!(from_source(only, from("192.0.2.10:5000")));
        assert!(from_source(only, from("[::ffff:192.0.2.10]:5000")));
        assert!(!from_source(only, from("192.0.2.11:5000")));
        assert!(!from_source(only, from("10.42.20.2:5000")));
    }
}
