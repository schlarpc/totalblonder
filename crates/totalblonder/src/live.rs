//! Live inputs end to end (SPEC §9): the input's socket thread (`ingest`) hands its
//! `tb_media` events to a decoder thread, which drives the sandboxed decoder
//! (`tb-decoder-client`; libav runs in a confined child process) and puts what comes back on the
//! program's presentation timeline:
//!
//! ```text
//!  socket ─► ingest thread ─InputEvent─► decoder thread ─┬─ pictures (program size) ─► LiveProvider
//!            (tb-rtmp, tb-tsin)          (Decoder, Mapper) └─ audio (48 kHz, A/52 order) ─► audio Track
//! ```
//!
//! Pictures of a stream decoded on the card's video decoder do not come to the host: the
//! worker leaves them in device memory as decoded ([`crate::surface`]), the decoder thread
//! passes them on as they are, and the hub converts them on the card. Pictures the worker
//! decoded in software (the placement, or libav's own fallback), and pictures it had no
//! device slot for, come converted to the program's size in host memory, as before.
//!
//! One `tb_timeline::Mapper` per input maps both media, so audio and video keep the producer's
//! relative timing (SPEC §5.4). Frames are handed to the mapper as if they had arrived `Δ` later
//! than they did, so its jitter buffer `J` sits on the presentation timeline. A decoded picture
//! is a whole picture, so every one may start a mapper session.
//!
//! Audio: each of the program's tracks takes one of the input's audio streams
//! ([`crate::audio_routes`]); only the streams some track takes are opened, each resampled to
//! 48 kHz in its own layout (mono, stereo, or 5.1 for anything wider), and its blocks go to
//! every track it feeds, whose own mixer makes the track's layout. A change of the source's
//! channel count is announced to the tracks again (`auto` tracks follow it).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::time::{Duration, Instant};

use tb_decoder_client::proto::wire::{AudioLayout, AudioSpec, OutputSpec, StreamOpen};
use tb_decoder_client::{
    Decoded, Decoder, DecoderPool, DeviceFrame, DeviceRegion, Event, VideoFrame,
};
use tb_media::DecodeOn;

use crate::decode::{self, Admission, Placement, Seat};
use tb_media::{InputEvent, MediaKind, Rational, StreamIndex};
use tb_timeline::{Mapper, MapperConfig, Ticks27};

use crate::audio::LiveAudio;
use crate::audio_routes::{InputAudio, TrackWant, assign_noting};
use crate::config::{AudioPlan, ProgramPlan};
use crate::ingest::{EventSink, InputStats};
use crate::metrics::Counter;
use crate::source::LiveEvent;
use crate::surface::{DevicePicture, Grant, Regions};
use crate::time::Clock;

/// Events the ingest-to-decoder queue holds at most.
const INPUT_QUEUE_EVENTS: usize = 4096;
/// Bytes the ingest-to-decoder queue holds at most: two input rings' worth. The decoder
/// thread empties the queue into the worker's ring (8 MiB) every few milliseconds without
/// blocking, so what waits here is what arrived since; the count alone would allow 4096
/// packets of megabytes each.
const INPUT_QUEUE_BYTES: usize = 16 << 20;

/// What an event weighs in the queue: its payload and a little for itself.
fn event_bytes(ev: &InputEvent) -> usize {
    64 + match ev {
        InputEvent::Packet(p) => p.data.len(),
        InputEvent::Streams(s) => s.iter().map(|i| 256 + i.extradata.len()).sum(),
        InputEvent::End(_) => 0,
    }
}

/// An event as it waits for the decoder thread: whether data of its stream was lost just
/// before it.
pub type Queued = (InputEvent, bool);

/// The ingest thread's sink: a queue to the decoder thread bounded in events and in bytes
/// (full: drop and count).
#[derive(Clone)]
pub struct ChannelSink {
    tx: SyncSender<Queued>,
    /// Bytes in the queue (shared with the [`InputQueue`], which gives them back).
    bytes: Arc<AtomicUsize>,
    /// Events dropped because the decoder thread was behind.
    pub dropped: Counter,
}

impl EventSink for ChannelSink {
    fn event(&mut self, ev: InputEvent) {
        self.event_after_loss(ev, false);
    }

    fn event_after_loss(&mut self, ev: InputEvent, after_loss: bool) {
        let n = event_bytes(&ev);
        // reserve the bytes first: the receiver can only give back what was added
        if self.bytes.fetch_add(n, Ordering::AcqRel) + n > INPUT_QUEUE_BYTES
            || self.tx.try_send((ev, after_loss)).is_err()
        {
            self.bytes.fetch_sub(n, Ordering::AcqRel);
            self.dropped.inc();
        }
    }
}

/// The decoder thread's end of the queue. Taking an event is the only way to receive one,
/// and it gives the event's bytes back to the sink's budget.
pub struct InputQueue {
    rx: Receiver<Queued>,
    bytes: Arc<AtomicUsize>,
}

impl InputQueue {
    /// The next event, if one waits, with whether data was lost just before it.
    pub fn try_recv(&self) -> Result<Queued, TryRecvError> {
        let ev = self.rx.try_recv()?;
        self.bytes.fetch_sub(event_bytes(&ev.0), Ordering::AcqRel);
        Ok(ev)
    }
}

/// Counters of a live input's decode path.
#[derive(Debug, Clone, Default)]
pub struct LiveStats {
    /// Pictures handed to the program.
    pub pictures: Counter,
    /// Audio blocks handed to the program.
    pub audio_blocks: Counter,
    /// Decoder worker exits (crashes, kills, violations).
    pub worker_exits: Counter,
    /// Mapper sessions started.
    pub sessions: Counter,
    /// Pictures decoded on the card's video decoder.
    pub device_pictures: Counter,
    /// Pictures decoded in software.
    pub host_pictures: Counter,
    /// Pictures decoded in software of an input admitted to the card: libav fell back (the
    /// decoder did not take the stream, or had no session left).
    pub fallback_pictures: Counter,
    /// Pictures handed to the program on the card, as decoded (the rest of `pictures` came
    /// converted through host memory).
    pub card_pictures: Counter,
    /// Pictures on the card that were not used: the worker described planes the hub's
    /// kernels could not read wholly inside the picture's memory.
    pub card_refused: Counter,
    /// Pictures that came out of the decoder after the hub had made the frame they were for:
    /// decoded too late to be shown at their time.
    pub late_pictures: Counter,
    /// How long before the hub needs it the last picture came, ms (0 for a late one).
    pub slack_ms: crate::metrics::Gauge,
    /// Video packets not given to the decoder because it was behind (`decode::Place::slack`).
    pub behind_packets: Counter,
    /// Jumps of the input's time stamps that were carried over (`continuity`).
    pub jumps: Counter,
    /// Moves of a locked session's map by a picture (`MapperConfig::lock`): one for each
    /// picture's time the producer's clock has drifted.
    pub clock_moves: Counter,
    /// The program's tracks that carry the main track's audio because the input has no
    /// stream in their language (`audio_routes` rule 5).
    pub main_audio_tracks: crate::metrics::Gauge,
}

/// Where a live input's output goes and in what form.
#[derive(Clone)]
pub struct LiveTarget {
    /// The program's video queue.
    pub video: SyncSender<LiveEvent>,
    /// Each audio track's queue and what it asks of the input, which a reload changes.
    pub wiring: AudioWiring,
    /// Δ.
    pub delay: u64,
    /// The presentation time of an output frame and the frame period of 29.97 Hz: the grid
    /// a session's first picture is put on (`MapperConfig::grid`).
    pub grid: (u64, u64),
    /// The output's tick, if the input's sessions are locked to it (`MapperConfig::lock`).
    pub lock: Option<u64>,
    /// The program's priority: of two inputs that cannot both be decoded whole, the one with
    /// the lower goes to key frames first ([`crate::placement`]).
    pub priority: crate::decode::Priority,
    /// Pictures decoded on the card stay there: where the hub's answer comes (how, and this
    /// decoder's exported region if the device works with regions), and this decoder's index.
    /// `None`: every picture comes through host memory.
    pub card: Option<(Arc<Regions>, usize)>,
    /// How long packets wait before the decoder ([`HOLD`]; an opted-in program's is longer,
    /// `crate::pass::decoder_hold`).
    pub hold: Duration,
    /// The program's passthrough gates, if it opted in (`crate::pass`).
    pub pass: Option<crate::pass::PassSetup>,
}

/// A live input's routes to its program's audio tracks: what each asks of the input and its
/// queue. A reload changes them (SPEC §13.4): a new or recoded track is added before its
/// step (its queue fills while its encoder waits for its frame), and the old one retired
/// once its last frame is made; the decoder thread takes the change at its next round and
/// announces the streams again ([`crate::audio_routes`]).
#[derive(Clone, Default)]
pub struct AudioWiring(Arc<std::sync::Mutex<Wiring>>);

#[derive(Default)]
struct Wiring {
    generation: u64,
    next_id: u64,
    entries: Vec<(u64, TrackWant, SyncSender<LiveAudio>)>,
}

impl AudioWiring {
    fn lock(&self) -> std::sync::MutexGuard<'_, Wiring> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Adds a track's route; its id.
    pub fn add(&self, want: TrackWant, tx: SyncSender<LiveAudio>) -> u64 {
        let mut w = self.lock();
        let id = w.next_id;
        w.next_id += 1;
        w.generation += 1;
        w.entries.push((id, want, tx));
        id
    }

    /// Retires the route `id`.
    pub fn retire(&self, id: u64) {
        let mut w = self.lock();
        w.entries.retain(|e| e.0 != id);
        w.generation += 1;
    }

    fn generation(&self) -> u64 {
        self.lock().generation
    }

    /// The generation, and each route's id, want and queue.
    fn snapshot(&self) -> (u64, Vec<u64>, Vec<TrackWant>, Vec<SyncSender<LiveAudio>>) {
        let w = self.lock();
        (
            w.generation,
            w.entries.iter().map(|e| e.0).collect(),
            w.entries.iter().map(|e| e.1).collect(),
            w.entries.iter().map(|e| e.2.clone()).collect(),
        )
    }
}

/// What each of a program's tracks asks of a live input.
pub fn audio_tracks(p: &ProgramPlan) -> Vec<TrackWant> {
    p.audio
        .iter()
        .map(|a: &AudioPlan| TrackWant {
            language: a.lang.bytes(),
            input_track: a.input_track,
            wide: a.channels == 8,
        })
        .collect()
}

/// The streams to open for the worker, with their outputs, and which tracks each audio stream
/// feeds. Audio streams no track takes are left out (their packets are not sent).
fn opens(
    list: &[tb_media::StreamInfo],
    tracks: &[TrackWant],
    placement: Placement,
    keep: bool,
) -> (
    Vec<StreamOpen>,
    HashMap<StreamIndex, Vec<usize>>,
    Vec<usize>,
) {
    let audio: Vec<InputAudio> = list
        .iter()
        .filter(|i| i.codec.kind() == MediaKind::Audio)
        .map(|i| InputAudio {
            index: i.index,
            language: i.language,
        })
        .collect();
    let mut routes: HashMap<StreamIndex, Vec<usize>> = HashMap::new();
    let (assigned, fell) = assign_noting(&audio, tracks);
    for (k, s) in assigned.into_iter().enumerate() {
        if let Some(s) = s {
            routes.entry(s).or_default().push(k);
        }
    }
    let opens = list
        .iter()
        .filter_map(|info| {
            let kind = info.codec.kind();
            let (output, decode) = match kind {
                // pictures as decoded: the hub converts them, whatever the program's format
                MediaKind::Video => (OutputSpec::Native, placement.decode_on()),
                MediaKind::Audio => {
                    let to = routes.get(&info.index)?;
                    // 7.1 stays 7.1 for a track that may carry it (else 5.1 at most)
                    let wide = to.iter().any(|&k| tracks.get(k).is_some_and(|t| t.wide));
                    (
                        OutputSpec::Audio(AudioSpec {
                            layout: if wide {
                                AudioLayout::SourceWide
                            } else {
                                AudioLayout::Source
                            },
                        }),
                        DecodeOn::Host,
                    )
                }
                MediaKind::Data => (OutputSpec::Native, DecodeOn::Host),
            };
            Some(StreamOpen {
                info: info.clone(),
                output,
                decode,
                // A picture stays on the card where the card keeps pictures: decoded there,
                // or decoded in software by a worker that uploads it itself. The rest come
                // in host memory.
                device_frames: keep && kind == MediaKind::Video,
            })
        })
        .collect();
    (opens, routes, fell)
}

/// The queue an ingest thread feeds and the decoder thread drains.
pub fn input_queue() -> (ChannelSink, InputQueue) {
    let (tx, rx) = sync_channel(INPUT_QUEUE_EVENTS);
    let bytes = Arc::new(AtomicUsize::new(0));
    (
        ChannelSink {
            tx,
            bytes: Arc::clone(&bytes),
            dropped: Counter::default(),
        },
        InputQueue { rx, bytes },
    )
}

/// Snaps a source's picture times onto its nominal frame grid. Containers with millisecond
/// timestamps (FLV/RTMP) put a 23.976 Hz source's frames up to 0.5 ms off their true times;
/// the frame clock, sampling per field in film mode, then sees every other frame within a
/// millisecond of a field boundary and the 3:2 cadence wobbles. A time within a quarter period
/// of the grid is moved onto it; one further off re-anchors the grid (a cut, a jump).
#[derive(Debug, Clone, Copy)]
struct GridSnap {
    /// The period, 27 MHz ticks, as numerator / denominator (27e6 · den / num).
    p_num: i128,
    p_den: i128,
    anchor: Option<i64>,
}

impl GridSnap {
    fn new(rate: Rational) -> Self {
        GridSnap {
            p_num: 27_000_000 * i128::from(rate.den()),
            p_den: i128::from(rate.num()),
            anchor: None,
        }
    }

    fn snap(&mut self, t: i64) -> i64 {
        let Some(a) = self.anchor else {
            self.anchor = Some(t);
            return t;
        };
        let d = i128::from(t) - i128::from(a);
        // k = round(d / p) with p = p_num / p_den.
        let k = (2 * d * self.p_den + self.p_num).div_euclid(2 * self.p_num);
        let g = i128::from(a) + (k * self.p_num).div_euclid(self.p_den);
        if (i128::from(t) - g).abs() * 4 * self.p_den <= self.p_num {
            g as i64
        } else {
            self.anchor = Some(t);
            t
        }
    }
}

/// What an audio track was last told of its input: the channel count of the last `Format`
/// its queue took. Only [`TrackFormat::tell`] records one, and only when the queue took the
/// message, so a `Format` lost to a full queue is sent again with the next block (recording
/// it regardless left the track silent until the source's next change).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct TrackFormat(Option<u8>);

impl TrackFormat {
    /// Whether the track has been told of a source with this many channels.
    fn knows(self, channels: u8) -> bool {
        self.0 == Some(channels)
    }

    /// Makes sure the track knows the format before a block of it: sends `Format` if it does
    /// not. Returns whether it knows now (false: the queue is full, and the block must not be
    /// sent either: it would be mixed as the old format).
    fn tell(
        &mut self,
        tx: &SyncSender<LiveAudio>,
        channels: u8,
        format: Option<tb_audio::pipeline::InputFormat>,
    ) -> bool {
        if self.knows(channels) {
            return true;
        }
        let Some(format) = format else { return false };
        if tx.try_send(LiveAudio::Format(format)).is_err() {
            return false;
        }
        self.0 = Some(channels);
        true
    }

    /// The source went away: the next block's format is told again.
    fn forget(&mut self) {
        self.0 = None;
    }
}

/// How long an input's packets wait before they are decoded.
///
/// A live input's pictures are shown about a second after they arrive (the timeline mapper's
/// jitter buffer, `MapperConfig::jitter`). Decoded at once, each input has that second of
/// decoded pictures waiting: 190 MiB of device memory for 1080p at 59.94 Hz, where the same
/// second of packets is under a megabyte of host memory. So most of the wait is spent before
/// the decoder, and what is left after it (400 ms) is what the decoder may take to deliver:
/// its own latency, its reordering, and a busy machine. The input's time stamps are mapped as
/// if it had not waited (`delay` in [`run_decoder`]), so nothing is shown later than before.
/// The card then holds 50 inputs' pictures where it held 16.
pub const HOLD: Duration = Duration::from_millis(600);

/// 27 MHz ticks a second, signed.
const HZ_I64: i64 = 27_000_000;

/// Events held at most (an input that sends faster than real time is not held to `HOLD`).
const HELD_MAX: usize = 16_384;

fn to_ticks(pts: i64, tb: Rational) -> i64 {
    tb.rescale(pts, Rational::MPEG_27M)
}

/// Logs where an input's video goes.
fn placed(name: &str, seat: &Seat, from: &'static str) {
    let p = seat.placement();
    let kind = seat.kind().map_or_else(
        || "unbudgeted codec".to_owned(),
        |k| {
            format!(
                "{:?} {}x{}{} {:.2} fps{}",
                k.codec,
                k.w,
                k.h,
                if k.interlaced { "i" } else { "p" },
                k.fps,
                if k.bits > 8 { " 10-bit" } else { "" }
            )
        },
    );
    tracing::info!(
        input = name,
        "video admitted to the {}: {kind} ({from})",
        p.name()
    );
    tb_telemetry::wide!(
        "decode.admission",
        input = name,
        placement = p.name(),
        kind = kind,
        from = from
    )
    .emit();
}

/// The decoder thread of one live input, until the clock stops.
pub fn run_decoder(
    pool: &DecoderPool,
    admission: &Arc<Admission>,
    name: &str,
    rx: &InputQueue,
    target: LiveTarget,
    stats: LiveStats,
    clock: &dyn Clock,
) {
    // How pictures stay on the card is the hub's to say, once its device is up.
    let mut on_card = true;
    let (region, keep) = match &target.card {
        None => (None, false),
        Some((regions, index)) => loop {
            match regions.get(*index, Duration::from_millis(50)) {
                Some(Grant::Software) => {
                    on_card = false;
                    break (None, false);
                }
                Some(Grant::Host) => break (None, false),
                Some(Grant::Surfaces) => break (None, true),
                Some(Grant::Region(r)) => break (Some((r, *index)), true),
                None if clock.stopping() => return,
                None => {}
            }
        },
    };
    let region_index = region.map(|(_, i)| i);
    let spawned = pool.spawn_on(
        name,
        region.map(|(r, _)| DeviceRegion {
            handle: r.handle,
            len: r.len,
        }),
    );
    let mut dec: Decoder = match spawned {
        Ok(d) => d,
        Err(e) => {
            tracing::error!(input = name, "decoder: {e}");
            return;
        }
    };
    // The worker running now: one `decoder.worker` wide event per worker, from ready to exit,
    // with what it decoded.
    let mut worker: Option<(tb_telemetry::Wide, u64, u64)> = None;
    // the session's streams, announced again when its video moves to the other decoder
    let mut streams: Option<Vec<tb_media::StreamInfo>> = None;
    // audio stream -> the tracks it feeds; the streams the worker has open
    let mut routes: HashMap<StreamIndex, Vec<usize>> = HashMap::new();
    let mut opened: std::collections::HashSet<StreamIndex> = Default::default();
    // where the session's video is decoded, and the stream that decides it
    let mut seat: Option<Seat> = None;
    let mut video_info: Option<tb_media::StreamInfo> = None;
    // the session's fallback has been logged
    let mut fell_back = false;
    // the input's place as measured, and whether the governor has moved it from the table's
    let mut load = admission.enter(name, target.priority.clone(), on_card);
    let mut moved = false;
    // The input's stamps, carried on across its jumps, and its runs (`continuity`).
    let mut cont = crate::continuity::Continuity::new();
    // the worker has the session's streams (they were announced and the session has not
    // ended)
    let mut session_open = false;
    // The decoder is given key frames only, and whether the program has been told
    // (`LiveEvent::Sparse`).
    let mut sparse = false;
    let mut sparse_told = false;
    let announce = |dec: &mut Decoder,
                    list: &[tb_media::StreamInfo],
                    placement: Placement,
                    routes: &mut HashMap<StreamIndex, Vec<usize>>,
                    opened: &mut std::collections::HashSet<StreamIndex>,
                    wants: &[TrackWant]| {
        let (o, r, fell) = opens(list, wants, placement, keep);
        *opened = o.iter().map(|s| s.info.index).collect();
        if r.is_empty() && !wants.is_empty() {
            // (an input in a codec the server does not read, DTS for one, comes without its
            // audio streams: say so, the program is silent)
            tracing::warn!(
                input = name,
                tracks = wants.len(),
                "the input has no audio stream the server can decode: the program's audio \
                 is silent (AC-3, E-AC-3, AAC, MPEG audio and Opus are read)"
            );
        }
        if r != *routes {
            let mut desc: Vec<String> = r
                .iter()
                .map(|(s, ks)| {
                    let tracks: Vec<String> = ks.iter().map(|k| (k + 1).to_string()).collect();
                    format!("stream {} -> track {}", s.0, tracks.join("+"))
                })
                .collect();
            desc.sort();
            tracing::info!(input = name, "audio routes: {}", desc.join(", "));
            // A second language the input does not carry: the track airs the main audio
            // under its own language's label. Said once per change of the routes.
            stats.main_audio_tracks.set(fell.len() as u64);
            if !fell.is_empty() {
                let which: Vec<String> = fell
                    .iter()
                    .map(|&k| {
                        let l = wants.get(k).map(|t| t.language).unwrap_or(*b"und");
                        format!("track {} ({})", k + 1, String::from_utf8_lossy(&l))
                    })
                    .collect();
                tracing::warn!(
                    input = name,
                    "the input has no audio in the language of {}: they carry the main \
                     track's audio (audio_tracks_on_main_audio)",
                    which.join(", ")
                );
            }
            tb_telemetry::wide!("live.audio_routes", input = name, routes = desc.join(", ")).emit();
        }
        *routes = r;
        let _ = dec.try_send_streams(o);
    };
    let mut mapper = Mapper::new(MapperConfig {
        grid: Some((Ticks27(target.grid.0 as i64), Ticks27(target.grid.1 as i64))),
        lock: target.lock.map(|u| Ticks27(u as i64)),
        ..MapperConfig::default()
    });
    let mut bases: HashMap<StreamIndex, (Rational, MediaKind)> = HashMap::new();
    let mut grids: HashMap<StreamIndex, GridSnap> = HashMap::new();
    // the tracks' routes as last taken (a reload changes them), and the channel count each
    // track was last told of
    let (mut wiring_gen, mut wiring_ids, mut wants, mut audio_tx) = target.wiring.snapshot();
    let mut format_sent = vec![TrackFormat::default(); audio_tx.len()];
    // The input's time is counted as if nothing were held (`HOLD`).
    let delay = target
        .delay
        .saturating_sub(HOLD.as_nanos() as u64 * 27 / 1000);
    // Every event, held with its arrival (also on the process clock, to keep the order with
    // `vheld`).
    let mut held: std::collections::VecDeque<(Instant, u64, InputEvent)> = Default::default();
    // An opted-in program's gates: every packet at its arrival (`crate::pass`).
    let mut pass = target.pass.clone().and_then(|s| {
        crate::pass::PassPath::new(s)
            .map_err(|e| tracing::error!(input = name, "passthrough gates: {e}"))
            .ok()
    });
    // With a decoder idle while the video passes (`DecoderFeed::WhenTranscoding`), the video
    // packets go to the decoder only as the video gate gives them back: held here by their
    // own arrival, so a group given at the end of a passthrough, which arrived earlier, is
    // decoded as soon as it is due. And whether the program was told the decoder is idle.
    let gated = pass
        .as_ref()
        .is_some_and(crate::pass::PassPath::decoder_gated);
    let mut vheld: std::collections::VecDeque<(u64, tb_media::Packet)> = Default::default();
    let hold_ticks = u64::try_from(target.hold.as_nanos() * 27 / 1000).unwrap_or(u64::MAX);
    let mut paused_told = false;
    // The latest input time (27 MHz) of a packet the gate held back while the video passed
    // and gave when passthrough ended: the decoder has those late by design, not because it
    // is slow.
    let mut held_back_upto: Option<i64> = None;
    // What the arriving side knows of the session (the time stamps are carried on across
    // jumps as the packets arrive, so the gates and the decoder see the same times): the
    // streams' time bases, the video stream, the streams announced and whether the session
    // is open; and the input sessions announced on each side, so the mapper is held to a map
    // only from the session it was made in.
    let mut arr_bases: HashMap<StreamIndex, Rational> = HashMap::new();
    let mut arr_video: Option<StreamIndex> = None;
    let mut arr_streams: Option<Vec<tb_media::StreamInfo>> = None;
    let mut arr_open = false;
    let mut dec_epoch: u64 = 0;
    while !clock.stopping() {
        // Everything the socket delivered waits its turn here (never blocking the socket's
        // thread), and goes to the worker when it has been held long enough.
        loop {
            match rx.try_recv() {
                Ok((mut ev, loss)) => {
                    let arrived = Instant::now();
                    let now = clock.now();
                    match &mut ev {
                        InputEvent::Streams(s) if arr_open && arr_streams.as_ref() == Some(s) => {}
                        InputEvent::Streams(s) => {
                            cont.announced();
                            arr_open = true;
                            arr_streams = Some(s.clone());
                            arr_bases = s.iter().map(|i| (i.index, i.time_base)).collect();
                            arr_video = s
                                .iter()
                                .find(|i| i.codec.kind() == MediaKind::Video)
                                .map(|i| i.index);
                            if let Some(p) = pass.as_mut() {
                                p.streams(now, s);
                            }
                        }
                        InputEvent::Packet(p) => {
                            if let Some(&tb) = arr_bases.get(&p.stream) {
                                let video = arr_video == Some(p.stream);
                                cont.stamp(p, tb, video, arr_video.is_some(), arrived);
                                stats.jumps.add(std::mem::take(&mut cont.jumps));
                                if let Some(g) = pass.as_mut() {
                                    g.packet(now, p, tb, loss);
                                }
                                if gated && video {
                                    // (the gate gives it back for the decoder: `vheld`)
                                    continue;
                                }
                            }
                        }
                        InputEvent::End(_) => {
                            arr_open = false;
                            if let Some(p) = pass.as_mut() {
                                p.end(now);
                            }
                        }
                    }
                    held.push_back((arrived, now, ev));
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }
        if let Some(p) = pass.as_mut() {
            p.tick(clock.now(), &mapper, dec_epoch);
            if let Some(pin) = p.pin(dec_epoch) {
                mapper.pin(pin);
            }
            for d in p.take_decodes() {
                if d.held_back
                    && let (Some(t), Some(&tb)) = (
                        d.packet.pts.or(d.packet.dts),
                        arr_bases.get(&d.packet.stream),
                    )
                {
                    let t = to_ticks(t, tb);
                    held_back_upto = Some(held_back_upto.map_or(t, |u| u.max(t)));
                }
                let at = d.arrival.0.max(0) as u64;
                let k = vheld.partition_point(|(a, _)| *a <= at);
                vheld.insert(k, (at, d.packet));
            }
            // the program is told when the decoder rests and when it is fed again
            let rest = gated && p.video_passing();
            if rest != paused_told && target.video.try_send(LiveEvent::Paused(rest)).is_ok() {
                paused_told = rest;
            }
        }
        loop {
            // the earlier of the two queues' heads, when it is due
            let now = clock.now();
            let h = held
                .front()
                .map(|(at, arr, _)| (*arr, at.elapsed() >= target.hold || held.len() > HELD_MAX));
            let v = vheld.front().map(|(arr, _)| {
                (
                    *arr,
                    now.saturating_sub(*arr) >= hold_ticks || vheld.len() > HELD_MAX,
                )
            });
            let from_v = match (h, v) {
                (Some((ha, hd)), Some((va, vd))) => {
                    if va < ha {
                        vd.then_some(true)
                    } else {
                        hd.then_some(false)
                    }
                }
                (Some((_, hd)), None) => hd.then_some(false),
                (None, Some((_, vd))) => vd.then_some(true),
                (None, None) => None,
            };
            let next = match from_v {
                Some(true) => vheld.pop_front().map(|(_, p)| InputEvent::Packet(p)),
                Some(false) => held.pop_front().map(|(_, _, ev)| ev),
                None => None,
            };
            match next {
                Some(ev) => {
                    match &ev {
                        // the same streams again in a session that has not ended (a file
                        // played again from its start): the decoders go on
                        InputEvent::Streams(s) if session_open && streams.as_ref() == Some(s) => {
                            continue;
                        }
                        InputEvent::Streams(s) => {
                            // the previous session's share first, so it is not in the way
                            drop(seat.take());
                            dec_epoch += 1;
                            load.session();
                            session_open = true;
                            fell_back = false;
                            video_info = s
                                .iter()
                                .find(|i| i.codec.kind() == MediaKind::Video)
                                .cloned();
                            seat = video_info.as_ref().map(|i| {
                                let kind = decode::announced(i);
                                // where the governor has it, if it has moved it; else by
                                // the table
                                let st = match load.level() {
                                    Some(l) if moved => {
                                        admission.seat_at(kind, decode::placement_of(l))
                                    }
                                    _ => {
                                        // TODO: with `placement = "measured"` every input starts on the card, and 50 of them
                                        // overload its decoder for the first minute and a half (late pictures, sound filled
                                        // in) until the governor has moved ten to software, one every 4 s. The server now
                                        // knows how busy the decoder is (`Governor::card_use`) and what each kind of input
                                        // took of it: an input should start in software when the card is at
                                        // `Policy::card_full`, or by the places of the last run. This is the largest fault a
                                        // viewer sees at 50 programs, and the scale gate's settling time hides it.
                                        let st = admission.seat_with(kind, on_card);
                                        load.admitted(st.placement(), kind);
                                        st
                                    }
                                };
                                placed(name, &st, "announced");
                                st
                            });
                            let placement = seat.as_ref().map_or(Placement::Host, Seat::placement);
                            announce(&mut dec, s, placement, &mut routes, &mut opened, &wants);
                            streams = Some(s.clone());
                            bases = s
                                .iter()
                                .map(|i| (i.index, (i.time_base, i.codec.kind())))
                                .collect();
                            grids = s
                                .iter()
                                .filter_map(|i| {
                                    i.video.frame_rate.map(|r| (i.index, GridSnap::new(r)))
                                })
                                .collect();
                        }
                        InputEvent::End(_) => {
                            // (the program forgets with the session: it is told again)
                            dec_epoch += 1;
                            // (a session that ends is not sparse: told again as it is, it
                            // would keep a dead input's last picture up as if it were live)
                            sparse = false;
                            sparse_told = false;
                            session_open = false;
                            seat = None;
                            let _ = mapper.closed();
                            let _ = target.video.try_send(LiveEvent::Closed);
                            for a in &audio_tx {
                                let _ = a.try_send(LiveAudio::Closed);
                            }
                            format_sent.iter_mut().for_each(TrackFormat::forget);
                        }
                        // a stream no track takes is not decoded
                        InputEvent::Packet(p) if !opened.contains(&p.stream) => continue,
                        // an input decoded by its key frames only: the governor has it
                        // there, or its decoder is behind
                        InputEvent::Packet(p)
                            if video_info.as_ref().is_some_and(|i| i.index == p.stream) =>
                        {
                            let pass = load.pass(p.keyframe);
                            sparse = pass != decode::Pass::Yes;
                            if sparse && !sparse_told {
                                // before the gap, not after it
                                sparse_told =
                                    target.video.try_send(LiveEvent::Sparse(true)).is_ok();
                            }
                            match pass {
                                decode::Pass::No => continue,
                                decode::Pass::Yes => {}
                                decode::Pass::Alone => {
                                    if let InputEvent::Packet(p) = ev {
                                        let _ = dec.try_send_alone(p);
                                    }
                                    continue;
                                }
                            }
                        }
                        InputEvent::Packet(_) => {}
                    }
                    if !matches!(ev, InputEvent::Streams(_)) {
                        let _ = dec.try_send(ev);
                    }
                }
                None => break,
            }
        }
        if sparse != sparse_told && target.video.try_send(LiveEvent::Sparse(sparse)).is_ok() {
            sparse_told = sparse;
        }
        // What the worker made: a bounded batch (until the deadline, and no more frames than
        // the decoder's budget), so that this loop comes round to the input queue, the
        // events and the stop flag whatever the worker sends.
        let deadline = Instant::now() + Duration::from_millis(5);
        let mut reannounce = false;
        // a reload's new routes: each kept track keeps what it was told
        if target.wiring.generation() != wiring_gen {
            let (g, ids, w, tx) = target.wiring.snapshot();
            format_sent = ids
                .iter()
                .map(|id| {
                    wiring_ids
                        .iter()
                        .position(|o| o == id)
                        .and_then(|k| format_sent.get(k).copied())
                        .unwrap_or_default()
                })
                .collect();
            (wiring_gen, wiring_ids, wants, audio_tx) = (g, ids, w, tx);
            // (the worker is told again only when the streams it must open change: a track
            // that takes a stream already open needs only its route)
            if let (Some(list), Some(st)) = (&streams, &seat) {
                let (o, r, _) = opens(list, &wants, st.placement(), keep);
                let open: std::collections::HashSet<StreamIndex> =
                    o.iter().map(|s| s.info.index).collect();
                if open == opened {
                    routes = r;
                } else {
                    reannounce = true;
                }
            }
        }
        for d in dec.frames(deadline) {
            let now = clock.now();
            // TODO: this is when the picture came out of the decoder, not when the input sent it, and
            // the time line takes it for the input's clock. A decoder in software is tens of
            // milliseconds slower for a minute at a time under load, and a locked session
            // (`MapperConfig::lock`) is then moved by a picture though no clock drifted: on nixark
            // with 50 inputs, the six 10-bit HEVC inputs in software were moved 38 to 54 times an
            // hour (`input_clock_moves_total`), each move up to 17 ms of lip sync for a minute. The
            // reference should be the packet's arrival (the instant it is held with, `held`). Tried
            // once and taken out: with every picture's arrival its packet's, a source that starts
            // with a burst (a file, a GOP cache) put the session's first pictures up to half a
            // second early, the depth read one and a half times J, and the lock began by slewing
            // half a second. It needs the packet times for the lock's depth only, beside the real
            // ones for the session's start and the mapper's depth checks.
            let arrival = Ticks27((now + delay) as i64);
            let Some(&(tb, _)) = bases.get(&d.stream()) else {
                continue;
            };
            match d {
                Decoded::Video(_) | Decoded::DeviceVideo(_) => {
                    // in host memory, converted to the program's size; or on the card
                    enum Pic {
                        Host(VideoFrame),
                        Card(DeviceFrame),
                    }
                    let (pic, src, pts, stream) = match d {
                        Decoded::Video(f) => {
                            let d = &f.desc;
                            let v = (d.source, d.pts, d.stream);
                            (Pic::Host(f), v.0, v.1, v.2)
                        }
                        Decoded::DeviceVideo(f) => {
                            let d = &f.desc;
                            let v = (d.source, d.pts, d.stream);
                            (Pic::Card(f), v.0, v.1, v.2)
                        }
                        Decoded::Audio(_) => continue,
                    };
                    match src.decoded_on {
                        DecodeOn::Device => stats.device_pictures.inc(),
                        DecodeOn::Host => stats.host_pictures.inc(),
                    }
                    if let Some(st) = seat.as_mut() {
                        if st.placement() == Placement::Device && src.decoded_on == DecodeOn::Host {
                            stats.fallback_pictures.inc();
                            if !fell_back {
                                fell_back = true;
                                tracing::warn!(
                                    input = name,
                                    // TODO: the governor still counts this input as on the card (its place is where it was
                                    // admitted, not where its pictures are decoded): it is no candidate to come down when
                                    // the card is full and is one to go up when it has room, and neither means anything
                                    // for it. On nixark this is the 10-bit HEVC clip, which the card's decoder never takes.
                                    // Its place should be software from the first picture that says so.
                                    "admitted to the video decoder, decoded in software: the \
                                     decoder did not take the stream"
                                );
                                let ev = tb_telemetry::wide!(
                                    "decode.fallback",
                                    input = name,
                                    width = src.width,
                                    height = src.height
                                );
                                ev.level(tracing::Level::WARN);
                                ev.emit();
                            }
                        }
                        // the input as it really is: admitted again when it is not the kind
                        // it was admitted as (an estimate, or the source changed)
                        let kind = video_info.as_ref().and_then(|i| decode::decoded(i, &src));
                        if kind.is_some() && kind != st.kind() {
                            let was = st.placement();
                            st.readmit(kind);
                            if !moved {
                                load.admitted(st.placement(), kind);
                            }
                            placed(name, st, "decoded");
                            // announced again after this batch (the worker reopens the
                            // decoder; pictures again from the next key frame)
                            reannounce |= st.placement() != was;
                        }
                    }
                    let Some(pts) = pts else { continue };
                    let mut ticks = to_ticks(pts, tb);
                    // A demuxer that knows no frame rate (MPEG-TS, HLS) announced none: the
                    // rate the bitstream itself gives makes the grid then.
                    if !grids.contains_key(&stream)
                        && let Some(r) = src.frame_rate
                    {
                        grids.insert(stream, GridSnap::new(r));
                    }
                    if let Some(g) = grids.get_mut(&stream) {
                        ticks = g.snap(ticks);
                    }
                    let was = mapper.lock_target();
                    let pinned = mapper.pinned().is_some();
                    // A picture of a packet the gate held back while the video passed comes
                    // in a burst when passthrough ends, long after its packet arrived: its
                    // arrival is taken as the map has it (the jitter buffer's depth), so the
                    // burst does not read as a jump of the input's time and end the session
                    // (which would anchor the program anew).
                    let held_back = held_back_upto.is_some_and(|u| ticks <= u + HZ_I64 / 24);
                    let arrival = match mapper.pinned() {
                        Some((i, o)) if held_back => Ticks27(
                            o.0.saturating_add(ticks - i.0)
                                .saturating_sub(MapperConfig::default().jitter.0),
                        ),
                        _ => arrival,
                    };
                    let m = mapper.frame(Ticks27(ticks), arrival, true);
                    if pinned
                        && m.ended().is_some()
                        && let Some(p) = pass.as_mut()
                    {
                        // the decoded input left the program's map (its depth, a jump, a
                        // stall): the program anchors anew
                        p.mapper_ended(clock.now());
                    }
                    if let (Some(a), Some(b)) = (was, mapper.lock_target())
                        && a != b
                        && m.ended().is_none()
                    {
                        stats.clock_moves.inc();
                    }
                    if matches!(m, tb_timeline::Mapped::Started { .. }) {
                        stats.sessions.inc();
                    }
                    let Some(at) = m.at() else { continue };
                    let (made, on_card) = match pic {
                        // decoded in software: copied out of the worker's shared memory as
                        // decoded; the hub uploads and converts it
                        Pic::Host(f) => (DevicePicture::from_host(&f), false),
                        // on the card, as decoded: the hub converts it where it is
                        Pic::Card(f) => (DevicePicture::from_frame(f, region_index), true),
                    };
                    let pic = match made {
                        Ok(mut p) => {
                            p.media = cont
                                .media(ticks)
                                .map(|(run, ms)| crate::surface::MediaAt { run, ms });
                            Arc::new(p)
                        }
                        Err(e) => {
                            if stats.card_refused.get() == 0 {
                                tracing::warn!(input = name, "a picture is not used: {e}");
                            }
                            stats.card_refused.inc();
                            continue;
                        }
                    };
                    // The hub makes the frame presented at `at` when the clock reads
                    // `at − Δ`: a picture that comes after that was decoded too late.
                    let needed = (at.0.max(0) as u64).saturating_sub(target.delay);
                    let slack = needed.saturating_sub(clock.now());
                    // (a picture of a time a passed stream is shown in, decoded when the
                    // passthrough ended, is no encoder's: not late, and not the decoder's
                    // measure)
                    if !pass
                        .as_ref()
                        .is_some_and(|p| p.passed_over(at.0.max(0) as u64))
                        // (a frame period of slack for the snap to the input's grid)
                        && !held_back
                    {
                        stats.slack_ms.set(slack / 27_000);
                        if slack == 0 {
                            stats.late_pictures.inc();
                        }
                        load.picture(slack == 0);
                        load.slack(slack);
                    }
                    if target
                        .video
                        .try_send(LiveEvent::Frame {
                            at: at.0.max(0) as u64,
                            pic,
                        })
                        .is_ok()
                    {
                        stats.pictures.inc();
                        if on_card {
                            stats.card_pictures.inc();
                        }
                        if let Some(w) = worker.as_mut() {
                            w.1 += 1;
                        }
                    }
                }
                Decoded::Audio(a) => {
                    let Some(ks) = routes.get(&a.desc.stream) else {
                        continue;
                    };
                    let Some(pts) = a.desc.pts else { continue };
                    let planes: Vec<Vec<f32>> = (0..usize::from(a.desc.channels))
                        .filter_map(|c| a.channel(c))
                        .collect();
                    // a passed track's loudness is measured on its decoded sound, passing or
                    // not (`tb_passthrough::loudness`)
                    if let Some(p) = pass.as_mut() {
                        p.decoded_audio(ks, to_ticks(pts, tb), &planes, a.desc.sample_rate);
                    }
                    // Audio follows the video's session; before the first picture it waits.
                    let Some(at) = mapper.map(Ticks27(to_ticks(pts, tb))) else {
                        continue;
                    };
                    let mut fmt = None;
                    if ks.iter().any(|&k| {
                        format_sent
                            .get(k)
                            .is_some_and(|f| !f.knows(a.desc.channels))
                    }) {
                        use tb_audio::layout::{InputLayout, Speaker};
                        // The worker resamples to mono, stereo or 5.1 (A/52 order), or 7.1
                        // (A/52 order, the rear surrounds, LFE) for a track that takes it.
                        let layout = match a.desc.channels {
                            8 => InputLayout::new(&[
                                Speaker::FrontLeft,
                                Speaker::FrontCenter,
                                Speaker::FrontRight,
                                Speaker::SideLeft,
                                Speaker::SideRight,
                                Speaker::BackLeft,
                                Speaker::BackRight,
                                Speaker::Lfe,
                            ]),
                            6 => InputLayout::new(&[
                                Speaker::FrontLeft,
                                Speaker::FrontCenter,
                                Speaker::FrontRight,
                                Speaker::SideLeft,
                                Speaker::SideRight,
                                Speaker::Lfe,
                            ]),
                            n => InputLayout::default_for(usize::from(n)),
                        };
                        let (Ok(layout), Ok(rate)) = (
                            layout,
                            tb_audio::resample::InputRate::new(a.desc.sample_rate),
                        ) else {
                            continue;
                        };
                        fmt = Some(tb_audio::pipeline::InputFormat { rate, layout });
                    }
                    for &k in ks {
                        let (Some(tx), Some(told)) = (audio_tx.get(k), format_sent.get_mut(k))
                        else {
                            continue;
                        };
                        if !told.tell(tx, a.desc.channels, fmt) {
                            continue;
                        }
                        if tx
                            .try_send(LiveAudio::Block {
                                at: at.0.max(0) as u64,
                                planes: planes.clone(),
                            })
                            .is_ok()
                        {
                            stats.audio_blocks.inc();
                            if let Some(w) = worker.as_mut() {
                                w.2 += 1;
                            }
                        }
                    }
                }
            }
        }
        // Where the governor has the input now: a move makes the worker open its decoder
        // anew in the other place (pictures again from the next key frame).
        stats.behind_packets.add(load.take_skipped());
        if let Some(level) = load.poll(Instant::now())
            && let Some(st) = seat.as_mut()
        {
            moved = true;
            let was = st.placement();
            *st = admission.seat_at(st.kind(), decode::placement_of(level));
            placed(name, st, "measured");
            reannounce |= st.placement() != was;
        }
        if reannounce && let (Some(list), Some(st)) = (&streams, &seat) {
            announce(
                &mut dec,
                list,
                st.placement(),
                &mut routes,
                &mut opened,
                &wants,
            );
        }
        let _ = mapper.poll(Ticks27((clock.now() + delay) as i64));
        for e in dec.events() {
            match e {
                Event::Exited { class, generation } => {
                    stats.worker_exits.inc();
                    tracing::warn!(input = name, "decoder worker exited: {class:?}");
                    let _ = target.video.try_send(LiveEvent::Closed);
                    sparse_told = false;
                    let (ev, pictures, blocks) = worker.take().unwrap_or_else(|| {
                        (
                            tb_telemetry::wide!("decoder.worker", generation = generation),
                            0,
                            0,
                        )
                    });
                    ev.set("exit", format!("{class:?}"))
                        .set("pictures", pictures)
                        .set("audio_blocks", blocks);
                    if !matches!(class, tb_decoder_client::proto::supervise::ExitClass::Clean) {
                        ev.level(tracing::Level::WARN);
                    }
                }
                Event::Started {
                    generation,
                    confinement,
                } => {
                    tracing::info!(
                        input = name,
                        generation,
                        "decoder worker started: {confinement:?}"
                    );
                    worker = Some((
                        tb_telemetry::wide!(
                            "decoder.worker",
                            generation = generation,
                            confinement = format!("{confinement:?}"),
                        ),
                        0,
                        0,
                    ));
                }
                Event::CircuitOpen { for_ } => {
                    tracing::error!(input = name, "decoder failing; paused for {for_:?}");
                    tb_telemetry::wide!(
                        "decoder.circuit_open",
                        paused_ms = tb_telemetry::Val::ms(for_)
                    )
                    .emit();
                }
                Event::Violation { what } => {
                    tb_telemetry::wide!("decoder.violation", what = what)
                        .level(tracing::Level::ERROR);
                }
                other => tracing::debug!(input = name, "decoder: {other:?}"),
            }
        }
    }
    dec.shutdown(Duration::from_secs(1));
    if let Some((ev, pictures, blocks)) = worker.take() {
        ev.set("exit", "shutdown")
            .set("pictures", pictures)
            .set("audio_blocks", blocks);
    }
}

/// Counters of an input's socket side, re-exported for registration.
pub type SocketStats = InputStats;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn millisecond_times_snap_to_the_film_grid() {
        let rate = Rational::new(24_000, 1001).unwrap();
        let mut g = GridSnap::new(rate);
        // FLV milliseconds of a 23.976 Hz source, in 27 MHz ticks.
        let mut out = Vec::new();
        for n in 0..200i64 {
            let ms = (n * 1001 + 12) / 24; // rounded to the millisecond
            out.push(g.snap(ms * 27_000));
        }
        let p = 1_126_125; // 1001/24000 s
        for w in out.windows(2) {
            assert_eq!(w[1] - w[0], p);
        }
        // A jump half a period off the grid re-anchors.
        let t = out[199] + 1000 * p + p / 2;
        assert_eq!(g.snap(t), t);
        assert_eq!(g.snap(t + p + 13_000), t + p);
    }

    /// A `Format` that a full queue refused is not recorded: the track is told again with the
    /// next block, and no block goes out before its format.
    #[test]
    fn a_format_lost_to_a_full_queue_is_sent_again() {
        use tb_audio::layout::InputLayout;
        use tb_audio::pipeline::InputFormat;
        use tb_audio::resample::InputRate;
        let format = Some(InputFormat {
            rate: InputRate::new(48_000).unwrap(),
            layout: InputLayout::default_for(2).unwrap(),
        });
        let (tx, rx) = sync_channel(1);
        tx.try_send(LiveAudio::Closed).unwrap();
        let mut told = TrackFormat::default();
        // the queue is full: nothing is recorded, and the caller sends no block
        assert!(!told.tell(&tx, 2, format));
        assert_eq!(told, TrackFormat(None));
        assert!(matches!(rx.try_recv(), Ok(LiveAudio::Closed)));
        // room again: the format goes out with the next block and is recorded
        assert!(told.tell(&tx, 2, format));
        assert!(told.knows(2));
        assert!(matches!(rx.try_recv(), Ok(LiveAudio::Format(f)) if Some(f) == format));
        // known: nothing more is sent
        assert!(told.tell(&tx, 2, format));
        assert!(rx.try_recv().is_err());
        // another channel count is another format; without one to send, the block waits
        assert!(!told.tell(&tx, 6, None));
        assert!(told.knows(2));
        told.forget();
        assert!(!told.knows(2));
    }

    /// The queue to the decoder thread is bounded in bytes, not only in events: large packets
    /// are dropped and counted once the budget is spent, and taking events gives it back.
    #[test]
    fn the_input_queue_is_bounded_in_bytes() {
        use tb_media::{Packet, StreamIndex};
        let packet = |n: usize| {
            InputEvent::Packet(Packet {
                stream: StreamIndex(0),
                pts: None,
                dts: None,
                duration: None,
                keyframe: false,
                data: vec![0; n],
            })
        };
        let (mut sink, rx) = input_queue();
        // 4096 packets of 1 MiB would be 4 GiB: the queue takes 16 MiB of them
        for _ in 0..INPUT_QUEUE_EVENTS {
            sink.event(packet(1 << 20));
        }
        let held = sink.bytes.load(Ordering::Acquire);
        assert!(held <= INPUT_QUEUE_BYTES, "{held}");
        assert_eq!(held, 15 * ((1 << 20) + 64));
        assert_eq!(sink.dropped.get(), INPUT_QUEUE_EVENTS as u64 - 15);
        // a small event still fits beside them; one that does not is dropped whole
        sink.event(InputEvent::End(tb_media::EndReason::Closed));
        sink.event(packet(2 << 20));
        assert_eq!(sink.dropped.get(), INPUT_QUEUE_EVENTS as u64 - 15 + 1);
        // the decoder thread takes them: the bytes come back
        let mut n = 0;
        while rx.try_recv().is_ok() {
            n += 1;
        }
        assert_eq!(n, 16);
        assert_eq!(sink.bytes.load(Ordering::Acquire), 0);
        sink.event(packet(8 << 20));
        assert!(rx.try_recv().is_ok());
        // small packets are bounded by the count as before
        for _ in 0..2 * INPUT_QUEUE_EVENTS {
            sink.event(packet(100));
        }
        let mut n = 0;
        while rx.try_recv().is_ok() {
            n += 1;
        }
        assert_eq!(n, INPUT_QUEUE_EVENTS);
        assert_eq!(sink.bytes.load(Ordering::Acquire), 0);
    }
}
