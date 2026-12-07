//! The virtual tuner (SPEC §13.6): a desktop browser picks a channel of the headend and
//! watches it live, fed the program's packets as they go out on the cable.
//!
//! - [`Taps`]: each carrier's tap ([`tb_output::tap::Port`]) on its mux thread, by carrier;
//!   a viewer joins the tap of its carrier. The tap copies the program's packets into the
//!   viewer's ring, never waiting and never allocating per packet (`tb_output::tap`).
//! - [`Tuner`]: viewing, as routes of the control API (`crate::control::ROUTES`, its
//!   OpenAPI document; served on `[control] bind`, and on `[tuner] bind` when one is given, a
//!   listener that serves these routes alone):
//!   - `GET /stream/{program}`: the program named by its id (the lineup's `id`, unique across
//!     the plant) as a chunked `video/mp2t` response, from its single-program PAT on, every
//!     chunk whole packets; at most `max_viewers` at once (503 over it). The id is looked up
//!     in the plan that runs at each request, so a program moved to another carrier keeps its
//!     URL; a stream that runs across the move ends ([`pump`]: its program is no longer at
//!     the carrier and number it was joined at), and the next request finds it where it is
//!     now. [`pump`] moves the viewer's ring into the response as the
//!     connection takes it: a viewer that does not read fast enough loses packets in its ring
//!     (counted); nothing else waits for it. A viewer takes a task of the HTTP runtime, not
//!     a thread.
//!   - `GET /api/channels`: the programs on the air, as JSON ([`Channel`]); none while
//!     viewing is off.
//!   - the player's files from `player_dir` under `/player/` (`/player/` is `index.html`):
//!     regular files under the directory only (no listing, no `..`, no percent-encoding, no
//!     symbolic link out), with their content types and [`PLAYER_CSP`].
//!
//!   What the plan that runs says of viewing is read at each request ([`PlanFn`]): a reload
//!   turns it on or off, or changes `max_viewers`, `ring_packets` or `player_dir`, in place.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::sync::{mpsc, watch};

use tb_output::tap::{Consumer, JoinError, Joiner, Port, Viewer};

use crate::config::{Plant, TunerPlan};
use crate::control::{HttpAnswer, Payload, Series, SeriesGroup, Value, answer};
use crate::ids::CarrierId;
use crate::metrics::{Counter, Gauge};

/// Viewers that may wait to join a carrier's tap between two of its pumps (about 1 ms).
const JOINS_WAITING: usize = 16;

/// How often a viewer's thread looks at its ring.
const POLL: Duration = Duration::from_millis(10);

/// The most packets in one chunk of a stream.
const CHUNK_PACKETS: usize = 512;

/// How often a stream asks whether its program is still where it joined it: at most this long
/// after a reload puts a plan that moves the program, or another program in its place, the
/// stream ends.
const MOVED: Duration = Duration::from_millis(100);

/// A stream that has had nothing for this long ends (its carrier's thread waits for a start
/// that never comes, or the program is not on the wire).
const IDLE_END: Duration = Duration::from_secs(10);

/// The largest player file served.
const MAX_FILE: u64 = 64 << 20;

/// Every carrier's tap, by carrier: the mux threads take their [`Port`]s, viewers join them.
#[derive(Debug, Clone, Default)]
pub struct Taps(Arc<Mutex<Vec<(CarrierId, Joiner)>>>);

impl Taps {
    /// A tap for carrier `id`'s mux thread. A carrier made again (a reload that takes it off
    /// and adds it) has a new one; the old one is forgotten once its thread has ended.
    pub fn port(&self, id: CarrierId) -> Port {
        let (j, p) = tb_output::tap::port(JOINS_WAITING);
        self.lock().push((id, j));
        p
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<(CarrierId, Joiner)>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Hands `v` to carrier `id`'s tap, the newest first. `Err`: no running carrier has that
    /// id, or its tap has viewers waiting (busy).
    fn join(&self, id: CarrierId, mut v: Viewer) -> Result<(), &'static str> {
        let mut taps = self.lock();
        let mut busy = false;
        for k in (0..taps.len()).rev() {
            if taps[k].0 != id {
                continue;
            }
            match taps[k].1.join(v) {
                Ok(()) => return Ok(()),
                Err(JoinError::Busy(back)) => {
                    busy = true;
                    v = back;
                }
                Err(JoinError::Gone(back)) => {
                    taps.remove(k);
                    v = back;
                }
            }
        }
        Err(if busy {
            "the carrier's tap is busy"
        } else {
            "the carrier is not running"
        })
    }
}

/// One program on the air, as `GET /api/channels` lists it: its keys are the lineup's (and
/// `/api/live`'s) names for the same things.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Channel {
    /// The program's id (the lineup's `id`, unique across the plant): what names it in its
    /// stream's URL, wherever it is on the air.
    pub id: String,
    /// The carrier it is on now.
    pub carrier: u8,
    /// Its `program_number` on that carrier.
    pub number: u16,
    /// Its virtual channel as the lineup writes it, `major.minor` (`"50.1"`).
    pub virtual_channel: String,
    /// Its short name (the VCT's).
    pub short_name: String,
    /// Where it is watched: `/stream/<id>`, the id percent-encoded as a path segment.
    pub url: String,
}

/// The path of program `id`'s stream: `/stream/` and the id as one path segment, every byte
/// outside RFC 3986's unreserved characters percent-encoded (the router decodes it,
/// `crate::control`).
pub fn stream_url(id: &str) -> String {
    let mut out = String::from("/stream/");
    for b in id.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The programs of `plant`, in carrier and program order.
pub fn channels(plant: &Plant) -> Vec<Channel> {
    let mut out = Vec::new();
    for c in &plant.carriers {
        for p in &c.programs {
            out.push(Channel {
                id: p.service.clone(),
                carrier: c.id.get(),
                number: p.psip.number.get(),
                virtual_channel: p.psip.channel.number.to_string(),
                short_name: p.psip.channel.short_name.text(),
                url: stream_url(&p.service),
            });
        }
    }
    out
}

/// What the listener asks for the channels on the air, when it is asked.
pub type ChannelsFn = Arc<dyn Fn() -> Vec<Channel> + Send + Sync>;

/// A program's stream counters: (carrier, program), (packets sent, packets dropped).
type StreamCounters = ((u8, u16), (Counter, Counter));

/// The tuner's series (SPEC §11.3).
#[derive(Clone)]
struct Metrics {
    group: SeriesGroup,
    viewers: Gauge,
    refused: Counter,
    /// Per carrier and program: packets sent, packets dropped.
    streams: Arc<Mutex<Vec<StreamCounters>>>,
}

impl Metrics {
    fn new(group: SeriesGroup) -> Self {
        let (viewers, refused) = (Gauge::default(), Counter::default());
        group.add([
            Series {
                name: "tuner_viewers",
                labels: vec![],
                value: Value::Gauge(viewers.clone()),
            },
            Series {
                name: "tuner_refused_total",
                labels: vec![],
                value: Value::Counter(refused.clone()),
            },
        ]);
        Metrics {
            group,
            viewers,
            refused,
            streams: Arc::default(),
        }
    }

    /// The counters of a program's streams, made at its first viewer.
    fn stream(&self, carrier: u8, program: u16) -> (Counter, Counter) {
        let mut s = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, c)) = s.iter().find(|(k, _)| *k == (carrier, program)) {
            return c.clone();
        }
        let c = (Counter::default(), Counter::default());
        let labels = vec![
            ("carrier", carrier.to_string()),
            ("program", program.to_string()),
        ];
        self.group.add([
            Series {
                name: "tuner_packets_sent_total",
                labels: labels.clone(),
                value: Value::Counter(c.0.clone()),
            },
            Series {
                name: "tuner_packets_dropped_total",
                labels,
                value: Value::Counter(c.1.clone()),
            },
        ]);
        s.push(((carrier, program), c.clone()));
        c
    }
}

/// What the plan that runs says of viewing, asked at each request (`None`: viewing is off,
/// `[tuner] enabled = false`). A reload changes it in place.
pub type PlanFn = Arc<dyn Fn() -> Option<TunerPlan> + Send + Sync>;

/// Viewing (SPEC §13.6), as the control API serves it: the routes `GET /api/channels`,
/// `GET /stream/{carrier}/{program}` and the player's files under `/player/`
/// (`crate::control::Registry::set_viewing`).
pub struct Tuner {
    plan: PlanFn,
    taps: Taps,
    channels: ChannelsFn,
    metrics: Metrics,
    /// Streams served now.
    viewers: Arc<AtomicUsize>,
}

impl std::fmt::Debug for Tuner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tuner")
            .field("viewers", &self.viewers.load(Ordering::Relaxed))
            .finish()
    }
}

/// A count held while it is alive.
struct Held(Arc<AtomicUsize>);

impl Held {
    /// One more of `n`, unless it is at `max`.
    fn take(n: &Arc<AtomicUsize>, max: usize) -> Option<Self> {
        n.try_update(Ordering::AcqRel, Ordering::Acquire, |v| {
            (v < max).then_some(v + 1)
        })
        .ok()
        .map(|_| Held(n.clone()))
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// An error in the control API's JSON form, `{"error": {"code", "message"}}`, with its codes
/// (SPEC §13.5.6).
fn error(status: &'static str, code: &str, message: &str) -> HttpAnswer {
    crate::control::json_error(status, code, message)
}

fn busy(why: &str) -> HttpAnswer {
    error("503 Service Unavailable", "busy", why)
}

fn not_found(why: &str) -> HttpAnswer {
    error("404 Not Found", "not_found", why)
}

/// Why viewing answers nothing.
const OFF: &str = "viewing is off ([tuner] enabled = false)";

/// The Content-Security-Policy of the player's files: its own scripts, its WebAssembly
/// (`'wasm-unsafe-eval'`, to compile the decoder), its worker and audio worklet, its own style,
/// and framed only by its own origin (the web UI's viewer embeds it).
pub const PLAYER_CSP: &str = "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; \
                              worker-src 'self'; style-src 'self'; img-src 'self' data:; \
                              connect-src 'self'; frame-ancestors 'self'; base-uri 'none'; \
                              form-action 'none'";

impl Tuner {
    /// Viewing on `taps`, as `plan` says, of the programs `channels` lists; its series go into
    /// `group`.
    pub fn new(taps: Taps, plan: PlanFn, channels: ChannelsFn, group: SeriesGroup) -> Self {
        Tuner {
            plan,
            taps,
            channels,
            metrics: Metrics::new(group),
            viewers: Arc::default(),
        }
    }

    /// `GET /api/channels`: the programs on the air; none while viewing is off.
    pub fn channels(&self) -> HttpAnswer {
        let list = if (self.plan)().is_some() {
            (self.channels)()
        } else {
            Vec::new()
        };
        let mut a = answer(
            "200 OK",
            "application/json",
            serde_json::to_string(&list).unwrap_or_default(),
        );
        a.headers.push(("Cache-Control", "no-cache".to_owned()));
        a
    }

    /// `GET /stream/{program}`: program `id`'s stream, from the carrier it is on now
    /// (`head_only`: its HEAD, which takes no viewer).
    pub fn stream(&self, id: &str, head_only: bool) -> HttpAnswer {
        let Some(plan) = (self.plan)() else {
            return not_found(OFF);
        };
        let Some((carrier, program)) = (self.channels)()
            .iter()
            .find(|c| c.id == id)
            .map(|c| (c.carrier, c.number))
        else {
            return not_found(&format!(
                "no program {id:?} on the air (GET /api/channels lists them)"
            ));
        };
        let mut a = answer("200 OK", "video/mp2t", String::new());
        a.headers.push(("Cache-Control", "no-store".to_owned()));
        if head_only {
            a.other = Some(Box::new(Payload::StreamHead));
            return a;
        }
        let Some(held) = Held::take(&self.viewers, usize::from(plan.max_viewers)) else {
            self.metrics.refused.inc();
            return busy("too many viewers ([tuner] max_viewers)");
        };
        let (v, ring) = Viewer::new(program, plan.ring_packets as usize);
        if let Err(why) = self.taps.join(CarrierId::new(carrier), v) {
            return busy(why);
        }
        self.metrics
            .viewers
            .set(self.viewers.load(Ordering::Acquire) as u64);
        tracing::info!(id, carrier, program, "tuner: a viewer");
        let (sent, dropped) = self.metrics.stream(carrier, program);
        // (the stream is of this program while the plan that runs has it at this carrier and
        // number; a reload that moves it, renumbers it or puts another program there ends it)
        let still = {
            let (channels, id) = (self.channels.clone(), id.to_owned());
            Box::new(move || {
                channels()
                    .iter()
                    .any(|c| c.id == id && (c.carrier, c.number) == (carrier, program))
            })
        };
        a.other = Some(Box::new(Payload::Stream(Watching {
            ring,
            sent,
            dropped,
            held,
            gauge: self.metrics.viewers.clone(),
            still,
            carrier,
            program,
        })));
        a
    }

    /// `GET /player/…`: the player's file at `path` (under `/player`: `/` is `index.html`),
    /// with [`PLAYER_CSP`].
    pub fn player(&self, path: &str) -> HttpAnswer {
        let Some(plan) = (self.plan)() else {
            return not_found(OFF);
        };
        let mut a = match &plan.player_dir {
            Some(dir) => player_file(dir, path),
            None => not_found(
                "the player is not installed: set [tuner] player_dir (the Nix package sets it)",
            ),
        };
        a.headers.extend([
            ("Content-Security-Policy", PLAYER_CSP.to_owned()),
            ("X-Content-Type-Options", "nosniff".to_owned()),
            ("Referrer-Policy", "no-referrer".to_owned()),
            ("Cache-Control", "no-cache".to_owned()),
        ]);
        a
    }
}

/// Viewing as `plan` has it, on taps `taps`, served alone on a listener of 127.0.0.1 (a
/// viewing listener, as `[tuner] bind`): its address. For tests.
#[cfg(test)]
pub(crate) fn serve_alone(
    plan: &TunerPlan,
    taps: Taps,
    channels: ChannelsFn,
    group: SeriesGroup,
) -> std::net::SocketAddr {
    let plan = plan.clone();
    let mut reg = crate::control::Registry::default();
    reg.set_viewing(Arc::new(Tuner::new(
        taps,
        Arc::new(move || Some(plan.clone())),
        channels,
        group,
    )));
    let site = Arc::new(crate::control::ViewingOnly(Arc::new(reg)));
    let l = crate::http::serve(([127, 0, 0, 1], 0).into(), site).unwrap_or_else(|e| panic!("{e}"));
    let a = l.addr();
    std::mem::forget(l);
    a
}

/// A viewer's stream as its request hands it to the server: its ring, its counters, and its
/// place among `max_viewers`, given back when it ends.
pub struct Watching {
    ring: Consumer,
    sent: Counter,
    dropped: Counter,
    held: Held,
    gauge: Gauge,
    /// Whether the program is still where the stream was joined (asked every [`MOVED`]).
    still: Box<dyn Fn() -> bool + Send + Sync>,
    carrier: u8,
    program: u16,
}

/// Why a stream ends when its program moves.
const MOVED_AWAY: &str =
    "the program moved, or left the plan that runs (its URL leads to where it is now)";

/// A stream's socket send buffer: what a viewer falls behind by in the kernel before its ring
/// fills. Small, so that falling behind shows in the ring's drop count (and the kernel holds
/// little per viewer); the ring is what absorbs a network's jitter.
pub const SEND_BUFFER: usize = 256 << 10;

/// Moves a viewer's ring into its response's body (`out`, of one chunk) until the stream
/// ends, the viewer goes, or the listener is retired. A chunk is at most [`CHUNK_PACKETS`]
/// whole packets; while the body has no room (the viewer is behind) nothing is taken from
/// the ring, which fills and drops, and the drops are counted every [`POLL`]. The stream ends,
/// its body closed whole, when the plan that runs no longer has its program at the carrier
/// and number it joined (asked every [`MOVED`]): the program moved to another carrier, was
/// renumbered, or another program took its place, whose packets would otherwise go on under
/// this program's URL. It does not follow the program: the new place's packets are another
/// transport stream (its own PAT, continuity counters and time base), and a client asks the
/// same URL again to get them.
pub async fn pump(w: Watching, out: mpsc::Sender<Bytes>, mut retire: watch::Receiver<bool>) {
    let Watching {
        mut ring,
        sent,
        dropped,
        held,
        gauge,
        still,
        carrier,
        program,
    } = w;
    let mut asked = Instant::now();
    // (whether the program has left the carrier and number the stream joined, asked at most
    // every MOVED)
    let mut moved = || {
        if asked.elapsed() < MOVED {
            return false;
        }
        asked = Instant::now();
        !still()
    };
    let mut seen_dropped = 0;
    let mut count_drops = |ring: &Consumer| {
        let d = ring.dropped();
        dropped.add(d - seen_dropped);
        seen_dropped = d;
    };
    let mut tick = tokio::time::interval(POLL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last = Instant::now();
    let why = 'stream: loop {
        // room for a chunk in the body
        let room = loop {
            tokio::select! {
                r = out.reserve() => match r {
                    Ok(p) => break p,
                    Err(_) => break 'stream "the viewer closed",
                },
                _ = tick.tick() => {
                    count_drops(&ring);
                    if moved() {
                        break 'stream MOVED_AWAY;
                    }
                }
                r = retire.wait_for(|r| *r) => if r.is_ok() {
                    break 'stream "the listener was retired";
                },
            }
        };
        // a chunk
        let mut buf = Vec::with_capacity(CHUNK_PACKETS * 188);
        loop {
            if moved() {
                break 'stream MOVED_AWAY;
            }
            let n = ring.pop(&mut buf, CHUNK_PACKETS);
            count_drops(&ring);
            if n > 0 {
                sent.add(n as u64);
                last = Instant::now();
                room.send(Bytes::from(buf));
                break;
            }
            if ring.ended() {
                break 'stream "the program or its carrier ended";
            }
            if last.elapsed() > IDLE_END {
                break 'stream "nothing to send";
            }
            tick.tick().await;
        }
    };
    count_drops(&ring);
    drop(ring);
    tracing::info!(carrier, program, "tuner: a viewer left: {why}");
    let viewers = held.0.clone();
    drop(held);
    gauge.set(viewers.load(Ordering::Acquire) as u64);
}

/// The player's file at request path `path` (`/player/…`) under `dir` (`crate::files::find`:
/// `/player/` is `index.html`, regular files under the directory only).
fn player_file(dir: &Path, path: &str) -> HttpAnswer {
    let rel = path.strip_prefix("/player").unwrap_or(path);
    match crate::files::find(dir, rel, MAX_FILE) {
        Ok((ctype, body)) => {
            let mut a = answer("200 OK", ctype, String::new());
            a.other = Some(Box::new(Payload::Bytes(body)));
            a
        }
        Err(crate::files::Refused::Bad) => error(
            "400 Bad Request",
            "bad_request",
            &format!("{path}: no empty, `.` or `..` segment, `\\`, NUL or `%` in a path"),
        ),
        Err(crate::files::Refused::NotFound) => not_found(&format!("{path}: not found")),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::SocketAddr;
    use std::net::TcpStream;
    use std::path::PathBuf;

    /// A section with its CRC in one packet of `pid`.
    fn psi(pid: u16, table_id: u8, ext: u16, body: &[u8]) -> [u8; 188] {
        let len = 5 + body.len() + 4;
        let mut s = vec![
            table_id,
            0xB0 | (len >> 8) as u8,
            len as u8,
            (ext >> 8) as u8,
            ext as u8,
            0xC1,
            0,
            0,
        ];
        s.extend_from_slice(body);
        let crc = tb_ts::crc32_mpeg2(&s);
        s.extend_from_slice(&crc.to_be_bytes());
        let mut p = [0xFF; 188];
        p[..5].copy_from_slice(&[0x47, 0x40 | (pid >> 8) as u8, pid as u8, 0x10, 0]);
        p[5..5 + s.len()].copy_from_slice(&s);
        p
    }

    fn es(pid: u16, cc: u8) -> [u8; 188] {
        let mut p = [cc; 188];
        p[..4].copy_from_slice(&[0x47, 0x40 | (pid >> 8) as u8, pid as u8, 0x10 | (cc & 15)]);
        p
    }

    /// A carrier's packets: its PAT (transport_stream_id `tsid`), programs 1 (PMT 0x30, video
    /// 0x31) and 2 (PMT 0x40, video 0x41). (ten video packets of each program a millisecond:
    /// about 15 Mbit/s each)
    fn carrier_packets(tsid: u16, cc: u8) -> Vec<[u8; 188]> {
        let mut v = vec![
            psi(0, 0x00, tsid, &[0, 1, 0xE0, 0x30, 0, 2, 0xE0, 0x40]),
            psi(
                0x30,
                0x02,
                1,
                &[0xE0, 0x31, 0xF0, 0, 0x02, 0xE0, 0x31, 0xF0, 0],
            ),
            psi(
                0x40,
                0x02,
                2,
                &[0xE0, 0x41, 0xF0, 0, 0x02, 0xE0, 0x41, 0xF0, 0],
            ),
        ];
        for k in 0..10 {
            v.extend([
                es(0x31, cc.wrapping_add(k)),
                es(0x41, cc.wrapping_add(k)),
                es(0x1FFF, k),
            ]);
        }
        v
    }

    /// A tuner on 127.0.0.1 with carrier 1 running (a thread that pumps its tap as a mux
    /// thread does, every millisecond, until `stop`; its transport_stream_id is 7), and
    /// carrier 2 too (tsid 8) when asked. The programs listed are [`listed`] at first; a
    /// test may change them, as a reload does the plan that runs.
    struct Bench {
        /// The control API's listener.
        addr: SocketAddr,
        /// The viewing listener's (`[tuner] bind`).
        viewing: SocketAddr,
        /// Viewing is on (`[tuner] enabled`), as the plan that runs says.
        on: Arc<std::sync::atomic::AtomicBool>,
        /// The programs on the air, as the plan that runs lists them.
        list: Arc<Mutex<Vec<Channel>>>,
        group: SeriesGroup,
        stop: Arc<std::sync::atomic::AtomicBool>,
    }

    fn channel(id: &str, carrier: u8, number: u16, name: &str) -> Channel {
        Channel {
            id: id.into(),
            carrier,
            number,
            virtual_channel: format!("20.{number}"),
            short_name: name.into(),
            url: stream_url(id),
        }
    }

    /// alpha (carrier 1, program 1), beta (1, 2), gamma (2, 1).
    fn listed() -> Vec<Channel> {
        vec![
            channel("alpha", 1, 1, "Alpha"),
            channel("beta", 1, 2, "Beta"),
            channel("gamma", 2, 1, "Gamma"),
        ]
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    fn bench(max_viewers: u16, player_dir: Option<PathBuf>) -> Bench {
        bench_with_ring(max_viewers, player_dir, 256)
    }

    fn bench_with_ring(max_viewers: u16, player_dir: Option<PathBuf>, ring_packets: u32) -> Bench {
        bench_of(max_viewers, player_dir, ring_packets, &[1])
    }

    fn bench_of(
        max_viewers: u16,
        player_dir: Option<PathBuf>,
        ring_packets: u32,
        carriers: &[u8],
    ) -> Bench {
        let taps = Taps::default();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        for &c in carriers {
            let mut port = taps.port(CarrierId::new(c));
            let s = stop.clone();
            std::thread::spawn(move || {
                let mut cc = 0u8;
                while !s.load(Ordering::Relaxed) {
                    if port.poll() {
                        for p in carrier_packets(6 + u16::from(c), cc) {
                            port.feed(&p);
                        }
                        cc = cc.wrapping_add(1);
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
        }
        let group = SeriesGroup::default();
        let plan = TunerPlan {
            bind: None,
            max_viewers,
            ring_packets,
            player_dir,
        };
        let on = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let o = on.clone();
        let plan: PlanFn = Arc::new(move || o.load(Ordering::Relaxed).then(|| plan.clone()));
        let list = Arc::new(Mutex::new(listed()));
        let l = list.clone();
        let channels: ChannelsFn = Arc::new(move || l.lock().unwrap().clone());
        let mut reg = crate::control::Registry::default();
        reg.set_viewing(Arc::new(Tuner::new(taps, plan, channels, group.clone())));
        let reg = Arc::new(reg);
        let free = || -> SocketAddr { "127.0.0.1:0".parse().unwrap() };
        let api = crate::control::serve(free(), reg.clone()).unwrap();
        let viewing =
            crate::http::serve(free(), Arc::new(crate::control::ViewingOnly(reg))).unwrap();
        let (addr, v) = (api.addr(), viewing.addr());
        std::mem::forget((api, viewing));
        Bench {
            addr,
            viewing: v,
            on,
            list,
            group,
            stop,
        }
    }

    /// A request; the status line, the headers (lower-cased names) and the stream.
    fn get(addr: SocketAddr, path: &str) -> (String, Vec<(String, String)>, TcpStream) {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(s, "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            s.read_exact(&mut b).unwrap();
            head.push(b[0]);
        }
        let head = String::from_utf8(head).unwrap();
        let mut lines = head.lines();
        let status = lines.next().unwrap().to_owned();
        let headers = lines
            .filter_map(|l| l.split_once(": "))
            .map(|(k, v)| (k.to_ascii_lowercase(), v.to_owned()))
            .collect();
        (status, headers, s)
    }

    fn header<'a>(h: &'a [(String, String)], k: &str) -> Option<&'a str> {
        h.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str())
    }

    fn body(h: &[(String, String)], mut s: TcpStream) -> Vec<u8> {
        let n: usize = header(h, "content-length").unwrap().parse().unwrap();
        let mut b = vec![0; n];
        s.read_exact(&mut b).unwrap();
        b
    }

    /// The player's headers: its CSP (its WebAssembly, its worker, framed by its own origin
    /// only), nosniff.
    fn player_headers(h: &[(String, String)]) {
        let csp = header(h, "content-security-policy").unwrap();
        for want in [
            "'wasm-unsafe-eval'",
            "worker-src 'self'",
            "frame-ancestors 'self'",
        ] {
            assert!(csp.contains(want), "{csp}");
        }
        assert_eq!(header(h, "x-content-type-options"), Some("nosniff"));
    }

    /// One chunk of a chunked body: its data (empty at the end).
    fn chunk(s: &mut TcpStream) -> Vec<u8> {
        let mut line = Vec::new();
        let mut b = [0u8; 1];
        while !line.ends_with(b"\r\n") {
            s.read_exact(&mut b).unwrap();
            line.push(b[0]);
        }
        let n = usize::from_str_radix(std::str::from_utf8(&line[..line.len() - 2]).unwrap(), 16)
            .unwrap();
        let mut data = vec![0; n + 2];
        s.read_exact(&mut data).unwrap();
        assert_eq!(&data[n..], b"\r\n");
        data.truncate(n);
        data
    }

    fn series(g: &SeriesGroup, name: &str, labels: &[(&str, &str)]) -> Option<u64> {
        g.series()
            .into_iter()
            .find(|s| {
                s.name == name
                    && labels
                        .iter()
                        .all(|(k, v)| s.labels.iter().any(|(a, b)| a == k && b == v))
            })
            .and_then(|s| s.value.get())
    }

    /// `GET /api/channels`: the contract's fields, one element per program.
    #[test]
    fn channels_as_json() {
        let b = bench(2, None);
        let (status, h, s) = get(b.addr, "/api/channels");
        assert_eq!(status, "HTTP/1.1 200 OK");
        assert_eq!(header(&h, "content-type"), Some("application/json"));
        let v: serde_json::Value = serde_json::from_slice(&body(&h, s)).unwrap();
        assert_eq!(
            v[1],
            serde_json::json!({"id": "beta", "carrier": 1, "number": 2,
                               "virtual_channel": "20.2", "short_name": "Beta",
                               "url": "/stream/beta"})
        );
        assert_eq!(v.as_array().unwrap().len(), 3);
    }

    /// A stream: chunked `video/mp2t`, each chunk whole packets, from the program's own PAT
    /// on; its PMT and video; no packet of the other program, no null.
    #[test]
    fn a_stream_is_whole_packets_of_its_program() {
        let b = bench(2, None);
        let (status, h, mut s) = get(b.addr, "/stream/beta");
        assert_eq!(status, "HTTP/1.1 200 OK");
        assert_eq!(header(&h, "content-type"), Some("video/mp2t"));
        assert_eq!(header(&h, "transfer-encoding"), Some("chunked"));
        let mut all = Vec::new();
        while all.len() < 30 * 188 {
            let c = chunk(&mut s);
            assert_eq!(c.len() % 188, 0, "a chunk of whole packets");
            all.extend(c);
        }
        let pids: Vec<u16> = all
            .chunks(188)
            .map(|p| {
                assert_eq!(p[0], 0x47);
                u16::from_be_bytes([p[1] & 0x1F, p[2]])
            })
            .collect();
        assert_eq!(pids[..3], [0x00, 0x40, 0x41]);
        assert!(
            pids.iter().all(|p| [0x00, 0x40, 0x41].contains(p)),
            "{pids:?}"
        );
        // the PAT lists program 2 alone
        assert_eq!(&all[13..17], &[0, 2, 0xE0, 0x40]);
        drop(s);
        let labels = [("carrier", "1"), ("program", "2")];
        // (the viewer's thread counts a write after it returns, so the client can have the
        // packets a moment before the count: wait for it)
        let t = Instant::now();
        while series(&b.group, "tuner_packets_sent_total", &labels).unwrap_or(0) < 30 {
            assert!(
                t.elapsed() < Duration::from_secs(5),
                "30 packets counted sent"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(series(&b.group, "tuner_packets_dropped_total", &labels).is_some());
    }

    /// The PAT a stream begins with: its transport_stream_id and the one program it lists.
    fn first_pat(s: &mut TcpStream) -> (u16, u16) {
        let c = chunk(s);
        assert_eq!(c[..3], [0x47, 0x40, 0x00], "a stream begins with its PAT");
        (
            u16::from_be_bytes([c[8], c[9]]),
            u16::from_be_bytes([c[13], c[14]]),
        )
    }

    /// A stream's URL names the program, not its place (SPEC §13.6): a reload that moves
    /// beta from carrier 1 to carrier 2, and puts delta at beta's old number on carrier 1,
    /// ends the stream of beta that runs across it (its body closed whole), even though
    /// carrier 1 goes on carrying a program 2, which is delta's now; the same URL then gives
    /// beta from carrier 2, and delta has its own. A stream whose program stays (alpha) goes
    /// on. An id is one path segment, percent-encoded.
    #[test]
    fn a_program_that_moves_keeps_its_url() {
        let b = bench_of(4, None, 8192, &[1, 2]);
        let (status, _, mut alpha) = get(b.addr, "/stream/alpha");
        assert_eq!(status, "HTTP/1.1 200 OK");
        let (status, _, mut beta) = get(b.addr, "/stream/beta");
        assert_eq!(status, "HTTP/1.1 200 OK");
        assert_eq!(first_pat(&mut beta), (7, 2), "carrier 1's program 2");
        // the reload
        {
            let mut l = b.list.lock().unwrap();
            l[1] = channel("beta", 2, 2, "Beta");
            l.push(channel("delta", 1, 2, "Delta"));
        }
        let t = Instant::now();
        loop {
            assert!(
                t.elapsed() < Duration::from_secs(5),
                "the moved program's stream ends"
            );
            if chunk(&mut beta).is_empty() {
                break;
            }
        }
        let (status, _, mut beta) = get(b.addr, "/stream/beta");
        assert_eq!(status, "HTTP/1.1 200 OK");
        assert_eq!(first_pat(&mut beta), (8, 2), "carrier 2's program 2");
        let (status, _, mut delta) = get(b.addr, "/stream/delta");
        assert_eq!(status, "HTTP/1.1 200 OK");
        assert_eq!(first_pat(&mut delta), (7, 2));
        // alpha did not move: its stream goes on
        for _ in 0..20 {
            assert!(!chunk(&mut alpha).is_empty(), "alpha's stream goes on");
        }
        // an id that is not a path segment as it is
        assert_eq!(stream_url("news/2 ü"), "/stream/news%2F2%20%C3%BC");
        b.list
            .lock()
            .unwrap()
            .push(channel("news/2 ü", 2, 1, "News"));
        let (status, _, mut news) = get(b.addr, &stream_url("news/2 ü"));
        assert_eq!(status, "HTTP/1.1 200 OK");
        assert_eq!(first_pat(&mut news), (8, 1));
    }

    /// Over `max_viewers`, 503 and counted; a viewer that leaves makes room. A program not on
    /// the air, or a carrier not running, is not served.
    #[test]
    fn the_viewer_limit() {
        let b = bench(1, None);
        let (status, h, mut first) = get(b.addr, "/stream/alpha");
        assert_eq!(status, "HTTP/1.1 200 OK");
        let _ = chunk(&mut first);
        assert_eq!(series(&b.group, "tuner_viewers", &[]), Some(1));
        let (status, _, _) = get(b.addr, "/stream/beta");
        assert_eq!(status, "HTTP/1.1 503 Service Unavailable");
        assert_eq!(series(&b.group, "tuner_refused_total", &[]), Some(1));
        drop((h, first));
        // the first viewer's thread sees its socket closed at its next write
        let t = Instant::now();
        loop {
            let (status, _, _) = get(b.addr, "/stream/beta");
            if status == "HTTP/1.1 200 OK" {
                break;
            }
            assert!(t.elapsed() < Duration::from_secs(10), "no room made");
            std::thread::sleep(Duration::from_millis(50));
        }
        let (status, _, _) = get(b.addr, "/stream/nine");
        assert_eq!(status, "HTTP/1.1 404 Not Found");
        let (status, _, _) = get(b.addr, "/stream/gamma");
        assert_eq!(
            status, "HTTP/1.1 503 Service Unavailable",
            "carrier 2 has no tap"
        );
    }

    /// A viewer that never reads does not hold the others back: its ring fills and drops, the
    /// other viewer goes on.
    #[test]
    fn a_slow_viewer_does_not_slow_the_others() {
        // The production ring (8192 packets, about half a second): with the bench's 256 the
        // reading viewer, too, dropped packets when the test thread was descheduled for a few
        // milliseconds on a loaded builder (nix flake check: 20 dropped). The stuck viewer fills
        // any ring, since the bench feeds faster than real time.
        let b = bench_with_ring(2, None, 8192);
        let (_, _, stuck) = get(b.addr, "/stream/alpha");
        // (a small receive window, so the socket's buffers hold little)
        rustix::net::sockopt::set_socket_recv_buffer_size(&stuck, 4096).unwrap();
        let (_, _, mut reader) = get(b.addr, "/stream/beta");
        let mut n = 0;
        // (the stuck viewer's socket buffers fill, then its ring)
        let labels = [("carrier", "1"), ("program", "1")];
        let dropped = || series(&b.group, "tuner_packets_dropped_total", &labels).unwrap_or(0);
        let t = Instant::now();
        while dropped() == 0 {
            assert!(
                t.elapsed() < Duration::from_secs(20),
                "the stuck viewer's ring drops"
            );
            n += chunk(&mut reader).len() / 188;
        }
        // the reader got everything meanwhile: nothing dropped for it
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(1) {
            n += chunk(&mut reader).len() / 188;
        }
        assert!(n > 1000, "{n}");
        let theirs = [("carrier", "1"), ("program", "2")];
        assert_eq!(
            series(&b.group, "tuner_packets_dropped_total", &theirs),
            Some(0)
        );
        drop(stuck);
    }

    /// The player's files: `/` is index.html, content types, the isolation headers; no
    /// listing, no traversal, no link out of the directory; no directory: 404 with a word.
    #[test]
    fn the_player_files() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("player");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("index.html"), "<html>").unwrap();
        std::fs::write(root.join("player.js"), "x").unwrap();
        std::fs::write(root.join("decoder.wasm"), b"\0asm").unwrap();
        std::fs::write(d.path().join("secret"), "no").unwrap();
        std::os::unix::fs::symlink(d.path().join("secret"), root.join("out")).unwrap();
        let b = bench(1, Some(root));
        let fetch = |p: &str| {
            let (status, h, s) = get(b.addr, p);
            if status.contains(" 200 ") {
                player_headers(&h);
            }
            let ct = header(&h, "content-type").unwrap().to_owned();
            (status, ct, body(&h, s))
        };
        let (status, ct, page) = fetch("/player/");
        assert_eq!(
            (status.as_str(), ct.as_str(), page.as_slice()),
            (
                "HTTP/1.1 200 OK",
                "text/html; charset=utf-8",
                b"<html>".as_slice()
            )
        );
        assert_eq!(fetch("/player/player.js?v=1").1, "text/javascript");
        assert_eq!(fetch("/player/decoder.wasm").1, "application/wasm");
        for bad in [
            "/player/sub",
            "/player/sub/",
            "/player/../secret",
            "/player/sub/../../secret",
            "/player/%2e%2e/secret",
            "/player/out",
            "/player//etc/passwd",
            "/player/nothing",
        ] {
            let (status, _, got) = fetch(bad);
            assert!(
                status.contains("404") || status.contains("400"),
                "{bad}: {status}"
            );
            assert_ne!(got, b"no", "{bad}");
        }
        let (status, _, _) = get(b.addr, "/player/../../etc/passwd");
        assert!(status.contains("400"));
        // POST: refused
        let mut s = TcpStream::connect(b.addr).unwrap();
        write!(
            s,
            "POST /player/ HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        assert!(out.starts_with("HTTP/1.1 405"), "{out}");
        // no directory
        let b = bench(1, None);
        let (status, h, s) = get(b.addr, "/player/");
        assert_eq!(status, "HTTP/1.1 404 Not Found");
        assert!(String::from_utf8(body(&h, s)).unwrap().contains("player"));
    }

    /// The listener answers as the control API does where that applies: errors in its JSON
    /// form with its codes, HEAD as a GET's head, a query refused where nothing takes one,
    /// 405 with `Allow`, a head over 8 KiB 431; a request line that is none is 400.
    #[test]
    fn answers_as_the_api_does() {
        let b = bench(1, None);
        let raw = |req: &str| {
            let mut s = TcpStream::connect(b.addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let req = req.replacen("\r\n", "\r\nHost: 127.0.0.1\r\nConnection: close\r\n", 1);
            s.write_all(req.as_bytes()).unwrap();
            let mut out = Vec::new();
            let _ = s.read_to_end(&mut out);
            String::from_utf8_lossy(&out).into_owned()
        };
        let code = |out: &str| -> String {
            let body = out.split_once("\r\n\r\n").unwrap().1;
            let v: serde_json::Value = serde_json::from_str(body).unwrap();
            assert!(v["error"]["message"].is_string(), "{body}");
            v["error"]["code"].as_str().unwrap().to_owned()
        };
        // (the head without its Date, which may change between two answers)
        let undated = |out: &str| -> String {
            let head = out.split_once("\r\n\r\n").map_or(out, |(h, _)| h);
            head.lines()
                .filter(|l| !l.starts_with("Date:"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        // errors: the API's shape and codes
        let out = raw("GET /stream/nine HTTP/1.1\r\n\r\n");
        assert!(out.starts_with("HTTP/1.1 404"), "{out}");
        assert_eq!(code(&out), "not_found");
        let out = raw("GET /api/channels?x=1 HTTP/1.1\r\n\r\n");
        assert!(out.starts_with("HTTP/1.1 400"), "{out}");
        assert_eq!(code(&out), "bad_query");
        let out = raw("GET /stream/alpha?from=0 HTTP/1.1\r\n\r\n");
        assert_eq!(code(&out), "bad_query");
        let out = raw("DELETE /api/channels HTTP/1.1\r\n\r\n");
        assert!(out.starts_with("HTTP/1.1 405"), "{out}");
        assert!(out.contains("\r\nAllow: GET, HEAD\r\n"), "{out}");
        assert_eq!(code(&out), "method");
        let out = raw(&format!(
            "GET /player/ HTTP/1.1\r\nX: {}\r\n\r\n",
            "a".repeat(9000)
        ));
        assert!(out.starts_with("HTTP/1.1 431"), "{out}");
        assert_eq!(code(&out), "too_large");
        let out = raw("nonsense\r\n\r\n");
        assert!(out.starts_with("HTTP/1.1 400"), "{out}");
        // HEAD: GET's head, no body; a stream's takes no viewer
        let got = raw("GET /api/channels HTTP/1.1\r\n\r\n");
        let head = raw("HEAD /api/channels HTTP/1.1\r\n\r\n");
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(head.ends_with("\r\n\r\n"), "{head}");
        assert_eq!(undated(&head), undated(&got));
        let head = raw("HEAD /stream/alpha HTTP/1.1\r\n\r\n");
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(head.contains("Content-Type: video/mp2t"), "{head}");
        assert!(head.ends_with("\r\n\r\n"), "{head}");
        assert_eq!(series(&b.group, "tuner_refused_total", &[]), Some(0));
        let (status, _, _) = get(b.addr, "/stream/alpha");
        assert_eq!(status, "HTTP/1.1 200 OK", "the HEAD held no viewer");
        let head = raw("HEAD /stream/nine HTTP/1.1\r\n\r\n");
        assert!(
            head.starts_with("HTTP/1.1 404") && head.ends_with("\r\n\r\n"),
            "{head}"
        );
    }

    /// One origin (SPEC §13.6): viewing's routes are the control API's, and the viewing
    /// listener (`[tuner] bind`) serves them and nothing else. With viewing off (`[tuner]
    /// enabled = false`, read from the plan that runs at each request) the channels are none
    /// and a stream or the player is 404; on again, a stream is served at once.
    #[test]
    fn viewing_is_the_control_api_s_and_its_own_listener_s() {
        let b = bench(2, None);
        for addr in [b.addr, b.viewing] {
            let (status, h, s) = get(addr, "/api/channels");
            assert_eq!(status, "HTTP/1.1 200 OK");
            let v: serde_json::Value = serde_json::from_slice(&body(&h, s)).unwrap();
            assert_eq!(v.as_array().unwrap().len(), 3);
            let (status, _, mut s) = get(addr, "/stream/beta");
            assert_eq!(status, "HTTP/1.1 200 OK");
            assert_eq!(chunk(&mut s).len() % 188, 0);
        }
        // the viewing listener: nothing of the API
        for path in ["/healthz", "/api/state", "/ui/", "/guide.xml", "/"] {
            let (status, _, _) = get(b.viewing, path);
            assert_eq!(status, "HTTP/1.1 404 Not Found", "{path}");
        }
        assert_eq!(get(b.addr, "/healthz").0, "HTTP/1.1 200 OK");
        // viewing off, then on
        b.on.store(false, Ordering::Relaxed);
        let (status, h, s) = get(b.addr, "/api/channels");
        assert_eq!(status, "HTTP/1.1 200 OK");
        assert_eq!(body(&h, s), b"[]");
        for path in ["/stream/alpha", "/player/"] {
            let (status, h, s) = get(b.addr, path);
            assert_eq!(status, "HTTP/1.1 404 Not Found", "{path}");
            let text = String::from_utf8(body(&h, s)).unwrap();
            assert!(text.contains("viewing is off"), "{text}");
        }
        b.on.store(true, Ordering::Relaxed);
        // (the two streams of the first loop hold both places of max_viewers = 2 until their
        // threads see the clients gone: wait for that, or the request below is a fair 503)
        let t = Instant::now();
        while series(&b.group, "tuner_viewers", &[]).unwrap_or(0) > 0 {
            assert!(
                t.elapsed() < Duration::from_secs(10),
                "the viewers' places were freed"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(get(b.addr, "/stream/alpha").0, "HTTP/1.1 200 OK");
    }
}
