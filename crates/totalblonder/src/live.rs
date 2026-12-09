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
    /// How long before the hub needs it the last picture came, ms (0 for a late one;
    /// nothing until a picture was measured).
    pub slack_ms: crate::metrics::Reading,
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

/// One program's side of a live input in one role (live or standby): where the input's
/// pictures and sound go for that program, and the program's own timeline mapper session
/// (SPEC §9.5). A decoder feeds one tap, or several when programs share a network input
/// (SPEC §9.6): one decode, a mapper session and audio routes per program.
#[derive(Clone)]
pub struct TapTarget {
    /// The program.
    pub program: crate::ids::ProgramId,
    /// 0: its live input, 1: its standby input.
    pub role: usize,
    /// Its service (for the log).
    pub service: String,
    /// The program's video queue of the role.
    pub video: SyncSender<LiveEvent>,
    /// The hub takes pictures from that queue (`source::SourceStats::polled`). A program a
    /// reload adds joins the hub seconds after its input has started (8 s for the last of
    /// sixteen on nixark): until it has, a picture queued for it is shown to nobody, and a
    /// queue of 256 such pictures held every slot of the decoder's device pool, so that the
    /// decoder waited for slots, fell behind, and the program's first pictures came late
    /// (130 decoded late in one run, STATUS §1.6w). So none is queued until the hub asks.
    pub polled: Arc<std::sync::atomic::AtomicBool>,
    /// Each audio track's queue and what it asks of the input, which a reload changes.
    pub wiring: AudioWiring,
    /// Δ.
    pub delay: u64,
    /// The presentation time of an output frame and the frame period of 29.97 Hz: the grid
    /// a session's first picture is put on (`MapperConfig::grid`).
    pub grid: (u64, u64),
    /// The output's tick, if the input's sessions are locked to it (`MapperConfig::lock`).
    pub lock: Option<u64>,
    /// Where the cues of the input's subtitle track go, if the program may caption one (its
    /// live input only): the program's captioner says which track it wants there.
    pub cues: Option<crate::subtitles::CueInbox>,
}

impl TapTarget {
    /// The program and role it feeds.
    pub fn key(&self) -> (crate::ids::ProgramId, usize) {
        (self.program, self.role)
    }
}

/// The program sides a decoder feeds ([`TapTarget`]). A reload changes them (SPEC §13.4):
/// a program attached to a running input, or detached from it, without the decoder stopping;
/// the decoder takes the change at its next round. A detached tap is told its input closed.
#[derive(Clone, Default)]
pub struct Taps(Arc<std::sync::Mutex<(u64, Vec<TapTarget>)>>);

impl Taps {
    /// Taps for `list`.
    pub fn new(list: Vec<TapTarget>) -> Self {
        Taps(Arc::new(std::sync::Mutex::new((1, list))))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, (u64, Vec<TapTarget>)> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The taps from now on.
    pub fn set(&self, list: Vec<TapTarget>) {
        let mut g = self.lock();
        g.0 += 1;
        g.1 = list;
    }

    /// The programs and roles fed now.
    pub fn keys(&self) -> Vec<(crate::ids::ProgramId, usize)> {
        self.lock().1.iter().map(TapTarget::key).collect()
    }

    fn generation(&self) -> u64 {
        self.lock().0
    }

    pub(crate) fn snapshot(&self) -> (u64, Vec<TapTarget>) {
        let g = self.lock();
        (g.0, g.1.clone())
    }
}

/// What a live input's decoder thread is given: the program sides it feeds and how it
/// decodes.
#[derive(Clone)]
pub struct LiveTarget {
    /// The program sides it feeds.
    pub taps: Taps,
    /// The input's priority (its programs' highest): of two inputs that cannot both be
    /// decoded whole, the one with the lower goes to key frames first ([`crate::placement`]).
    pub priority: crate::decode::Priority,
    /// Pictures decoded on the card stay there: where the hub's answer comes (how, and this
    /// decoder's exported region if the device works with regions), and this decoder's index.
    /// `None`: every picture comes through host memory. With the index, its hold on the
    /// region, which every picture in it keeps.
    pub card: Option<(Arc<Regions>, usize, crate::surface::RegionLease)>,
    /// How long packets wait before the decoder ([`HOLD`]; an opted-in program's is longer,
    /// `crate::pass::decoder_hold`).
    pub hold: Duration,
    /// The program's passthrough gates, if it opted in (`crate::pass`). Its input then feeds
    /// that program alone (one tap).
    pub pass: Option<crate::pass::PassSetup>,
    /// The server is stopping. The decoder's clock stopping without it is a detach (a reload
    /// took the input away): the decoder ends its passthrough through the gates' normal end
    /// first (the input's session ends), then tells its programs the input closed.
    pub server_stop: Arc<std::sync::atomic::AtomicBool>,
    /// Every audio stream of the input is decoded, whether a program takes it or not (a
    /// network input, which a reload may attach programs to: [`opens`]).
    pub all_audio: bool,
    /// Where the input's audio streams are said as it announces them, under its id: the
    /// languages, in its order ([`AudioSeen`]).
    pub seen: Option<(AudioSeen, String)>,
    /// Film mode: the input is played at this speed (`crate::speed`). Its reader scaled the
    /// time stamps; here the frame rate its pictures say is scaled as well, and its sound is
    /// stretched to the new length with its pitch kept ([`Stretched`]).
    pub speed: Option<crate::speed::Speed>,
}

/// One audio stream of an input played at another speed (film mode): its sound stretched to
/// the speed's length with the pitch kept (`tb_audio::stretch`), and placed on the input's
/// scaled clock from where the stretch began.
struct Stretched {
    stretch: tb_audio::stretch::Stretch,
    /// The scaled time of the stretch's first input sample, 27 MHz ticks.
    t0: i64,
    rate: u32,
    channels: u8,
}

/// More than this between a block's time and where the stretch expects it (27 MHz ticks,
/// 20 ms) is a discontinuity: the stretch begins again.
const STRETCH_JUMP: i64 = 540_000;

impl Stretched {
    /// A block of a stream at `speed`: its time (scaled) and samples at the stream's rate.
    /// Returns the stretched sound that is ready, with its time; `None` while the stretch
    /// waits for more.
    fn block(
        slot: &mut Option<Stretched>,
        speed: crate::speed::Speed,
        pts: i64,
        planes: &[Vec<f32>],
        rate: u32,
    ) -> Option<(i64, Vec<Vec<f32>>)> {
        let channels = u8::try_from(planes.len()).unwrap_or(u8::MAX);
        let rate = rate.max(1);
        // where the stretch expects this block: its input so far at the speed's length
        let expected = |s: &Stretched| {
            let n = i128::from(s.stretch.input_samples());
            let d = n * 27_000_000 * i128::from(speed.den())
                / (i128::from(s.rate) * i128::from(speed.num()));
            i128::from(s.t0) + d
        };
        let fits = slot.as_ref().is_some_and(|s| {
            s.rate == rate
                && s.channels == channels
                && (expected(s) - i128::from(pts)).abs() <= i128::from(STRETCH_JUMP)
        });
        if !fits {
            *slot = Some(Stretched {
                stretch: tb_audio::stretch::Stretch::new(planes.len(), speed.num(), speed.den()),
                t0: pts,
                rate,
                channels,
            });
        }
        let s = slot.as_mut()?;
        let from = s.stretch.output_samples();
        let mut out = vec![Vec::new(); planes.len()];
        s.stretch.push(planes, &mut out);
        if out.first().is_none_or(Vec::is_empty) {
            return None;
        }
        let at = i128::from(s.t0) + i128::from(from) * 27_000_000 / i128::from(rate);
        Some((i64::try_from(at).unwrap_or(i64::MAX), out))
    }
}

/// Each input's audio streams as it last announced them, by input id: their languages in its
/// order (`None`: a stream without one). The programs whose audio follows their input take
/// their tracks from it (`crate::reload`, SPEC §8.3).
pub type AudioSeen = Arc<std::sync::Mutex<HashMap<String, Vec<Option<[u8; 3]>>>>>;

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

/// Which of a program's tracks each of the input's audio streams feeds, and the tracks that
/// carry the main audio for want of their language ([`crate::audio_routes`]).
fn routes_of(
    list: &[tb_media::StreamInfo],
    tracks: &[TrackWant],
) -> (HashMap<StreamIndex, Vec<usize>>, Vec<usize>) {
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
    (routes, fell)
}

/// A program's routes from the input's audio streams to its tracks, and what its tracks ask.
type TapWants<'a> = (&'a HashMap<StreamIndex, Vec<usize>>, &'a [TrackWant]);

/// The streams to open for the worker, with their outputs, for the routes of every program
/// the input feeds (each with what its tracks ask). Audio streams no track of any program
/// takes are left out (their packets are not sent), unless `all_audio`: a network input,
/// which a reload may attach another program to, decodes every audio stream it carries, so
/// a program attached later finds its streams open and the decoder is not told again (which
/// would start its video again at the next key frame, for every program it feeds).
fn opens(
    list: &[tb_media::StreamInfo],
    taps: &[TapWants<'_>],
    placement: Placement,
    keep: bool,
    all_audio: bool,
) -> Vec<StreamOpen> {
    list.iter()
        .filter_map(|info| {
            let kind = info.codec.kind();
            let (output, decode) = match kind {
                // pictures as decoded: the hub converts them, whatever the program's format
                MediaKind::Video => (OutputSpec::Native, placement.decode_on()),
                MediaKind::Audio => {
                    let mut taken = false;
                    let mut wide = false;
                    for (routes, tracks) in taps {
                        if let Some(to) = routes.get(&info.index) {
                            taken = true;
                            // 7.1 stays 7.1 for a track that may carry it (else 5.1 at most)
                            wide |= to.iter().any(|&k| tracks.get(k).is_some_and(|t| t.wide));
                        }
                    }
                    if !taken && !all_audio {
                        return None;
                    }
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
        .collect()
}

/// One program's side of a decoder while it runs: its target, its own mapper session, its
/// tracks' routes and what each track was last told.
struct Tap {
    t: TapTarget,
    mapper: Mapper,
    /// Audio stream → the tracks it feeds.
    routes: HashMap<StreamIndex, Vec<usize>>,
    /// The tracks' routes as last taken (a reload changes them).
    wiring_gen: u64,
    wiring_ids: Vec<u64>,
    wants: Vec<TrackWant>,
    audio_tx: Vec<SyncSender<LiveAudio>>,
    /// The channel count each track was last told of.
    format_sent: Vec<TrackFormat>,
    /// The program has been told its pictures are sparse (`LiveEvent::Sparse`).
    sparse_told: bool,
    /// Its subtitle track, read from the packets as they arrive.
    subs: crate::subtitles::TrackFeed,
}

impl Tap {
    fn new(t: TapTarget) -> Self {
        let mapper = Mapper::new(MapperConfig {
            grid: Some((Ticks27(t.grid.0 as i64), Ticks27(t.grid.1 as i64))),
            lock: t.lock.map(|u| Ticks27(u as i64)),
            ..MapperConfig::default()
        });
        let (wiring_gen, wiring_ids, wants, audio_tx) = t.wiring.snapshot();
        Tap {
            format_sent: vec![TrackFormat::default(); audio_tx.len()],
            t,
            mapper,
            routes: HashMap::new(),
            wiring_gen,
            wiring_ids,
            wants,
            audio_tx,
            sparse_told: false,
            subs: Default::default(),
        }
    }

    /// The input's session ended for this program: its mapper session, its pictures and
    /// its tracks' sources.
    fn closed(&mut self) {
        let _ = self.mapper.closed();
        let _ = self.t.video.try_send(LiveEvent::Closed);
        for a in &self.audio_tx {
            let _ = a.try_send(LiveAudio::Closed);
        }
        self.format_sent.iter_mut().for_each(TrackFormat::forget);
        self.sparse_told = false;
    }

    /// Takes a reload's new routes, if there are: each kept track keeps what it was told.
    /// Returns whether they changed.
    fn take_wiring(&mut self) -> bool {
        if self.t.wiring.generation() == self.wiring_gen {
            return false;
        }
        let (g, ids, w, tx) = self.t.wiring.snapshot();
        self.format_sent = ids
            .iter()
            .map(|id| {
                self.wiring_ids
                    .iter()
                    .position(|o| o == id)
                    .and_then(|k| self.format_sent.get(k).copied())
                    .unwrap_or_default()
            })
            .collect();
        (self.wiring_gen, self.wiring_ids, self.wants, self.audio_tx) = (g, ids, w, tx);
        true
    }
}

/// The streams to open for `list` with every tap's routes, which are set here.
fn tap_opens(
    list: &[tb_media::StreamInfo],
    taps: &mut [Tap],
    placement: Placement,
    (keep, all_audio): (bool, bool),
) -> (Vec<StreamOpen>, Vec<Vec<usize>>) {
    let mut fell = Vec::new();
    for t in taps.iter_mut() {
        let (r, f) = routes_of(list, &t.wants);
        t.routes = r;
        fell.push(f);
    }
    let all: Vec<TapWants<'_>> = taps
        .iter()
        .map(|t| (&t.routes, t.wants.as_slice()))
        .collect();
    (opens(list, &all, placement, keep, all_audio), fell)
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

/// How long an input has sent nothing when its programs are told it is away
/// (`LiveEvent::Away`): what its decoder was given before is then not the input as it is,
/// and the allowance of an input at key frames only (`LiveEvent::Sparse`) ends, so that the
/// fallback chain moves down after its `hold`, as for any input that stops (SPEC §9.5,
/// §10.7). An input at key frames only still sends every packet (only its decoder is spared
/// them), so a gap of arrivals is the input's own. The packet hold's length: the packets that
/// arrived before the gap are all with the decoder by then.
pub const AWAY: Duration = HOLD;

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

/// The most a detached input's decoder takes to end its passthrough through the gates'
/// normal end (its held packets and the gates' latency), after which it ends regardless.
const DRAIN_MAX: Duration = Duration::from_secs(8);

/// What a decoded picture says of the input's seat (`seat`, its place with the governor
/// `load`): whether it was decoded where it was admitted (a picture of a stream admitted to
/// the card that came from software is a fallback: counted, and said once a session, with
/// `fell_back`), and the input's kind as it really is: admitted again when it is not the
/// kind it was admitted as (an estimate, or the source changed). Returns the kind the
/// picture shows, if any, and whether the worker must be told the streams again (the seat's
/// placement changed: the worker reopens the decoder, pictures again from the next key
/// frame).
#[allow(
    clippy::too_many_arguments,
    reason = "the decoder thread's own state, lent for one picture"
)]
fn seat_by_picture(
    name: &str,
    st: &mut Seat,
    load: &mut decode::Place,
    moved: bool,
    video_info: Option<&tb_media::StreamInfo>,
    src: &tb_media::SourcePicture,
    fell_back: &mut bool,
    stats: &LiveStats,
) -> (Option<tb_timeline::admission::InputKind>, bool) {
    if st.placement() == Placement::Device && src.decoded_on == DecodeOn::Host {
        stats.fallback_pictures.inc();
        // (the governor counts it where its pictures are made, from the first that says so)
        load.decoded_in_software();
        if !*fell_back {
            *fell_back = true;
            tracing::warn!(
                input = name,
                "decoded in software: the video decoder did not take the stream"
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
    let kind = video_info.and_then(|i| decode::decoded(i, src));
    let mut again = false;
    if kind.is_some() && kind != st.kind() {
        let was = st.placement();
        st.readmit(kind);
        if !moved {
            load.admitted(st.placement(), kind);
        }
        placed(name, st, "decoded");
        again = st.placement() != was;
    }
    (kind, again)
}

/// The decoder thread of one live input, until the clock stops. It feeds the program sides
/// in `target.taps` (one, or several programs sharing the input), each with its own mapper
/// session and audio routes. Its clock stopping while the server does not is a detach: an
/// input that passes through ends its session through the gates first (the passing stream
/// leaves passthrough through its normal switch), then every program is told the input
/// closed.
pub fn run_decoder(
    pool: &DecoderPool,
    admission: &Arc<Admission>,
    name: &str,
    rx: &InputQueue,
    target: LiveTarget,
    stats: LiveStats,
    clock: &dyn Clock,
) {
    let detached = || clock.stopping() && !target.server_stop.load(Ordering::Relaxed);
    let mut taps: Vec<Tap> = Vec::new();
    let mut taps_gen = 0;
    let end_taps = |taps: &mut Vec<Tap>| {
        if !target.server_stop.load(Ordering::Relaxed) {
            for t in taps.iter_mut() {
                t.closed();
            }
        }
    };
    // How pictures stay on the card is the hub's to say, once its device is up.
    let mut on_card = true;
    let keep = match &target.card {
        None => false,
        Some((regions, index, _)) => loop {
            match regions.get(*index, Duration::from_millis(50)) {
                Some(Grant::Software) => {
                    on_card = false;
                    break false;
                }
                Some(Grant::Host) => break false,
                Some(Grant::Surfaces | Grant::Region(_)) => break true,
                None if clock.stopping() => return,
                None => {}
            }
        },
    };
    // Where regions are made on air (SPEC §13.4, "Picture regions on air") the decoder has
    // the region the hub has for it now, takes another when the hub has another, and
    // without one hands its pictures over through host memory. This thread keeps a hold on
    // every region its decoder still has a pool or a picture in.
    let on_air = target.card.as_ref().is_some_and(|(g, _, _)| g.on_air());
    let keep = keep || on_air;
    let place = target.card.as_ref().map(|(_, _, lease)| lease.clone());
    let mut region_now: Option<u32> = None;
    let mut region_holds: Vec<(u32, crate::surface::RegionLease)> = Vec::new();
    let as_region = |r: crate::surface::RegionHandle| DeviceRegion {
        id: r.id,
        handle: r.handle,
        len: r.len,
    };
    let spawned = if on_air {
        let first = target
            .card
            .as_ref()
            .and_then(|(g, index, _)| g.region_of(*index));
        if let Some((r, hold)) = &first {
            region_now = Some(r.id);
            region_holds.push((r.id, hold.clone()));
        }
        pool.spawn_for_regions(name, first.map(|(r, _)| as_region(r)))
    } else {
        pool.spawn_on(name, None)
    };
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
    // the streams the worker has open
    let mut opened: std::collections::HashSet<StreamIndex> = Default::default();
    // where the session's video is decoded, and the stream that decides it
    let mut seat: Option<Seat> = None;
    let mut video_info: Option<tb_media::StreamInfo> = None;
    // the session's fallback has been logged
    let mut fell_back = false;
    // the input's place as measured, and whether the governor has moved it from the table's
    let mut load = admission.enter(name, target.priority.clone(), on_card);
    let mut reported = Instant::now();
    let mut decoded_kind: Option<tb_timeline::admission::InputKind> = None;
    // the last picture decoded was decoded on the card: its decoder there is open and has
    // its memory (what the hub ends the decoder's promise on, `admit`)
    let mut decoded_on_card = false;
    let mut moved = false;
    // The input's stamps, carried on across its jumps, and its runs (`continuity`).
    let mut cont = crate::continuity::Continuity::new();
    // the worker has the session's streams (they were announced and the session has not
    // ended)
    let mut session_open = false;
    // The decoder is given key frames only.
    let mut sparse = false;
    let modes = (keep, target.all_audio);
    // the streams last announced to the worker
    let mut announced: Vec<StreamOpen> = Vec::new();
    let announce = |dec: &mut Decoder,
                    list: &[tb_media::StreamInfo],
                    placement: Placement,
                    taps: &mut [Tap],
                    (opened, announced): (
        &mut std::collections::HashSet<StreamIndex>,
        &mut Vec<StreamOpen>,
    )| {
        let before: Vec<HashMap<StreamIndex, Vec<usize>>> =
            taps.iter().map(|t| t.routes.clone()).collect();
        let (o, fell) = tap_opens(list, taps, placement, modes);
        *opened = o.iter().map(|s| s.info.index).collect();
        announced.clone_from(&o);
        for ((t, was), fell) in taps.iter().zip(&before).zip(fell) {
            if t.routes.is_empty() && !t.wants.is_empty() {
                // (an input in a codec the server does not read, DTS for one, comes without
                // its audio streams: say so, the program is silent)
                tracing::warn!(
                    input = name,
                    service = t.t.service,
                    tracks = t.wants.len(),
                    "the input has no audio stream the server can decode: the program's \
                     audio is silent (AC-3, E-AC-3, AAC, MPEG audio and Opus are read)"
                );
            }
            if t.routes != *was {
                let mut desc: Vec<String> = t
                    .routes
                    .iter()
                    .map(|(s, ks)| {
                        let tracks: Vec<String> = ks.iter().map(|k| (k + 1).to_string()).collect();
                        format!("stream {} -> track {}", s.0, tracks.join("+"))
                    })
                    .collect();
                desc.sort();
                tracing::info!(
                    input = name,
                    service = t.t.service,
                    "audio routes: {}",
                    desc.join(", ")
                );
                // A second language the input does not carry: the track airs the main audio
                // under its own language's label. Said once per change of the routes.
                stats.main_audio_tracks.set(fell.len() as u64);
                if !fell.is_empty() {
                    let which: Vec<String> = fell
                        .iter()
                        .map(|&k| {
                            let l = t.wants.get(k).map(|w| w.language).unwrap_or(*b"und");
                            format!("track {} ({})", k + 1, String::from_utf8_lossy(&l))
                        })
                        .collect();
                    tracing::warn!(
                        input = name,
                        service = t.t.service,
                        "the input has no audio in the language of {}: they carry the main \
                         track's audio (audio_tracks_on_main_audio)",
                        which.join(", ")
                    );
                }
                tb_telemetry::wide!(
                    "live.audio_routes",
                    input = name,
                    service = t.t.service.as_str(),
                    routes = desc.join(", ")
                )
                .emit();
            }
        }
        let _ = dec.try_send_streams(o);
    };
    let mut bases: HashMap<StreamIndex, (Rational, MediaKind)> = HashMap::new();
    let mut grids: HashMap<StreamIndex, GridSnap> = HashMap::new();
    // Film mode: each audio stream's stretch (`Stretched`).
    let mut stretched: HashMap<StreamIndex, Option<Stretched>> = HashMap::new();
    // The input's time is counted as if nothing were held (`HOLD`): every tap has the
    // output's Δ.
    let delay = |t: &TapTarget| t.delay.saturating_sub(HOLD.as_nanos() as u64 * 27 / 1000);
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
    // Detached while the program passes through: until when the gates may take to end.
    let mut draining: Option<Instant> = None;
    let mut idle_since: Option<Instant> = None;
    // When the socket's thread last handed anything over (`AWAY`).
    let mut arrived_last = Instant::now();
    loop {
        if clock.stopping() {
            if !detached() || pass.is_none() {
                break;
            }
            match draining {
                None => {
                    // the input's session ends here, as if the producer had closed it
                    let now = clock.now();
                    draining = Some(Instant::now() + DRAIN_MAX);
                    if arr_open {
                        arr_open = false;
                        if let Some(p) = pass.as_mut() {
                            p.end(now);
                        }
                        held.push_back((
                            Instant::now(),
                            now,
                            InputEvent::End(tb_media::EndReason::Closed),
                        ));
                    }
                }
                Some(until) => {
                    let idle = pass.as_ref().is_none_or(crate::pass::PassPath::idle)
                        && held.is_empty()
                        && vheld.is_empty();
                    // (idle for a second: the last group given to the decoder is decoded)
                    match (idle, idle_since) {
                        (false, _) => idle_since = None,
                        (true, None) => idle_since = Some(Instant::now()),
                        (true, Some(_)) => {}
                    }
                    if idle_since.is_some_and(|s| s.elapsed() >= Duration::from_secs(1))
                        || Instant::now() >= until
                    {
                        break;
                    }
                }
            }
        }
        // the program sides fed: a reload attaches and detaches programs
        if target.taps.generation() != taps_gen {
            let (g, list) = target.taps.snapshot();
            taps_gen = g;
            let mut next: Vec<Tap> = Vec::with_capacity(list.len());
            for t in list {
                match taps.iter().position(|x| x.t.key() == t.key()) {
                    Some(k) => next.push(taps.swap_remove(k)),
                    None => {
                        tracing::info!(
                            input = name,
                            service = t.service,
                            role = ["live", "standby"][t.role.min(1)],
                            "a program is attached to the input"
                        );
                        next.push(Tap::new(t));
                    }
                }
            }
            for mut gone in taps.drain(..) {
                tracing::info!(
                    input = name,
                    service = gone.t.service,
                    "a program is detached from the input"
                );
                gone.closed();
            }
            taps = next;
            // (the worker is told again only when the streams it must open change: a
            // program that takes streams already open needs only its routes. Not when the
            // last program has been detached: the runner ends, and the worker told again
            // would open its decoders anew in the middle of a group and decode what follows
            // without its parameter sets until the next key frame, seen on the plant as
            // `non-existing PPS 0 referenced` for 0.4 s after a program on an H.264 file was
            // taken off. The packets are whole access units either way: a reload changes the
            // taps, never the packets on their way to the worker.)
            if !taps.is_empty()
                && let (Some(list), Some(st)) = (&streams, &seat)
            {
                let (o, _) = tap_opens(list, &mut taps, st.placement(), modes);
                if o != announced {
                    load.reopened();
                    announce(
                        &mut dec,
                        list,
                        st.placement(),
                        &mut taps,
                        (&mut opened, &mut announced),
                    );
                }
            }
        }
        // Everything the socket delivered waits its turn here (never blocking the socket's
        // thread), and goes to the worker when it has been held long enough.
        while draining.is_none() {
            match rx.try_recv() {
                Ok((mut ev, loss)) => {
                    let arrived = Instant::now();
                    arrived_last = arrived;
                    let now = clock.now();
                    match &mut ev {
                        InputEvent::Streams(s) if arr_open && arr_streams.as_ref() == Some(s) => {}
                        InputEvent::Streams(s) => {
                            if let Some((seen, name)) = &target.seen {
                                let langs = s
                                    .iter()
                                    .filter(|i| i.codec.kind() == MediaKind::Audio)
                                    .map(|i| i.language)
                                    .collect();
                                seen.lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .insert(name.clone(), langs);
                            }
                            cont.announced();
                            for t in taps.iter_mut() {
                                t.subs.streams(s, t.t.cues.as_ref());
                            }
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
                                let text = arr_streams.as_ref().is_some_and(|l| {
                                    l.iter().any(|s| {
                                        s.index == p.stream && s.codec == tb_media::CodecId::Text
                                    })
                                });
                                if text {
                                    // (subtitles are sparse: they follow, never decide)
                                    cont.follow(p, tb);
                                } else {
                                    cont.stamp(p, tb, video, arr_video.is_some(), arrived);
                                }
                                stats.jumps.add(std::mem::take(&mut cont.jumps));
                                // a subtitle track's cues go to the programs that caption it
                                if let Some(list) = &arr_streams {
                                    for t in taps.iter_mut() {
                                        if let Some(inbox) = &t.t.cues {
                                            t.subs.packet(
                                                p,
                                                inbox,
                                                list,
                                                &cont,
                                                (name, &t.t.service),
                                            );
                                        }
                                    }
                                }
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
                Err(TryRecvError::Disconnected) => {
                    end_taps(&mut taps);
                    return;
                }
            }
        }
        // The input has sent nothing for `AWAY`: its programs are not told it is sparse, and
        // one that was is told it is away (below).
        let quiet = arrived_last.elapsed() >= AWAY;
        if let Some(p) = pass.as_mut() {
            // (an input with passthrough feeds its program alone: the first tap)
            if let Some(t0) = taps.first_mut() {
                p.tick(clock.now(), &t0.mapper, dec_epoch);
                if let Some(pin) = p.pin(dec_epoch) {
                    t0.mapper.pin(pin);
                }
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
            if rest != paused_told
                && let Some(t0) = taps.first()
                && t0.t.video.try_send(LiveEvent::Paused(rest)).is_ok()
            {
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
                            decoded_on_card = false;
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
                                // (a stream that does not say its size and rate, an MPEG-TS
                                // one among them, is taken at the largest until its pictures
                                // are decoded: said so, not as what it announced)
                                let v = &i.video;
                                let assumed = v.width.is_none()
                                    || v.height.is_none()
                                    || v.frame_rate.is_none();
                                placed(
                                    name,
                                    &st,
                                    if assumed {
                                        "assumed until decoded"
                                    } else {
                                        "announced"
                                    },
                                );
                                st
                            });
                            let placement = seat.as_ref().map_or(Placement::Host, Seat::placement);
                            announce(
                                &mut dec,
                                s,
                                placement,
                                &mut taps,
                                (&mut opened, &mut announced),
                            );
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
                            session_open = false;
                            seat = None;
                            for t in &mut taps {
                                t.closed();
                            }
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
                            if sparse && !quiet {
                                // before the gap, not after it
                                for t in taps.iter_mut().filter(|t| !t.sparse_told) {
                                    t.sparse_told =
                                        t.t.video.try_send(LiveEvent::Sparse(true)).is_ok();
                                }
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
        for t in &mut taps {
            if quiet {
                // An input at key frames only that stops altogether: its last picture is no
                // longer the input as it is. Until 2026-12-06 the allowance lasted until the
                // session ended, after the transport's idle timeout (5 s for UDP and RTP) and
                // the packet hold: on bagel a relay stopped under load left its program on
                // the frozen picture for 7 s before it moved to its standby. Told again once
                // packets come.
                if t.sparse_told && t.t.video.try_send(LiveEvent::Away).is_ok() {
                    t.sparse_told = false;
                }
            } else if t.sparse_told != sparse
                && t.t.video.try_send(LiveEvent::Sparse(sparse)).is_ok()
            {
                t.sparse_told = sparse;
            }
        }
        // What the worker made: a bounded batch (until the deadline, and no more frames than
        // the decoder's budget), so that this loop comes round to the input queue, the
        // events and the stop flag whatever the worker sends.
        let deadline = Instant::now() + Duration::from_millis(5);
        let mut reannounce = false;
        // a reload's new routes: each kept track keeps what it was told
        let mut rewired = false;
        for t in &mut taps {
            rewired |= t.take_wiring();
        }
        if rewired && let (Some(list), Some(st)) = (&streams, &seat) {
            // (the worker is told again only when the streams it must open change: a track
            // that takes a stream already open needs only its route)
            let (o, _) = tap_opens(list, &mut taps, st.placement(), modes);
            reannounce |= o != announced;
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
                    let (pic, mut src, pts, stream) = match d {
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
                    // (film mode: the rate the bitstream says, at the input's speed)
                    if let Some(sp) = target.speed {
                        src.frame_rate = src.frame_rate.and_then(|r| {
                            let (n, d) = sp.rate(r.num(), r.den())?;
                            Rational::new(n, d).ok()
                        });
                    }
                    decoded_on_card = src.decoded_on == DecodeOn::Device;
                    if let Some(st) = seat.as_mut() {
                        let (kind, again) = seat_by_picture(
                            name,
                            st,
                            &mut load,
                            moved,
                            video_info.as_ref(),
                            &src,
                            &mut fell_back,
                            &stats,
                        );
                        if kind.is_some() {
                            decoded_kind = kind;
                        }
                        reannounce |= again;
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
                    // A picture of a packet the gate held back while the video passed comes
                    // in a burst when passthrough ends, long after its packet arrived: its
                    // arrival is taken as the map has it (the jitter buffer's depth), so the
                    // burst does not read as a jump of the input's time and end the session
                    // (which would anchor the program anew).
                    let held_back = held_back_upto.is_some_and(|u| ticks <= u + HZ_I64 / 24);
                    // each program's own map of the picture
                    let mut ats: Vec<Option<u64>> = Vec::with_capacity(taps.len());
                    for (k, t) in taps.iter_mut().enumerate() {
                        let arrival = Ticks27((now + delay(&t.t)) as i64);
                        let was = t.mapper.lock_target();
                        let pinned = t.mapper.pinned().is_some();
                        let arrival = match t.mapper.pinned() {
                            Some((i, o)) if held_back => Ticks27(
                                o.0.saturating_add(ticks - i.0)
                                    .saturating_sub(MapperConfig::default().jitter.0),
                            ),
                            _ => arrival,
                        };
                        let m = t.mapper.frame(Ticks27(ticks), arrival, true);
                        if k == 0
                            && pinned
                            && m.ended().is_some()
                            && let Some(p) = pass.as_mut()
                        {
                            // the decoded input left the program's map (its depth, a jump, a
                            // stall): the program anchors anew
                            p.mapper_ended(clock.now());
                        }
                        if let (Some(a), Some(b)) = (was, t.mapper.lock_target())
                            && a != b
                            && m.ended().is_none()
                        {
                            stats.clock_moves.inc();
                        }
                        if matches!(m, tb_timeline::Mapped::Started { .. }) {
                            stats.sessions.inc();
                        }
                        ats.push(m.at().map(|a| a.0.max(0) as u64));
                    }
                    let Some(first_at) = ats.iter().flatten().copied().next() else {
                        continue;
                    };
                    let (made, on_card) = match pic {
                        // decoded in software: copied out of the worker's shared memory as
                        // decoded; the hub uploads and converts it
                        Pic::Host(f) => (DevicePicture::from_host(&f), false),
                        // on the card, as decoded: the hub converts it where it is (for each
                        // program that shows it, from the one picture)
                        Pic::Card(f) => {
                            let held = match f.place() {
                                tb_decoder_client::Place::Region { region, .. } => region_holds
                                    .iter()
                                    .find(|h| h.0 == region)
                                    .map(|h| h.1.clone()),
                                tb_decoder_client::Place::Surface(_) => None,
                            };
                            (DevicePicture::from_frame(f, place.clone(), held), true)
                        }
                    };
                    let pic = match made {
                        Ok(mut p) => {
                            p.media = cont
                                .media(ticks)
                                .map(|(run, ms)| crate::surface::MediaAt { run, ms });
                            if let Some(sp) = target.speed {
                                p.rate = p.rate.and_then(|(n, d)| sp.rate(n, d));
                            }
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
                    let needed = first_at.saturating_sub(taps.first().map_or(0, |t| t.t.delay));
                    let slack = needed.saturating_sub(clock.now());
                    // (a picture of a time a passed stream is shown in, decoded when the
                    // passthrough ended, is no encoder's: not late, and not the decoder's
                    // measure)
                    if !pass.as_ref().is_some_and(|p| p.passed_over(first_at))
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
                    let mut sent = false;
                    for (t, at) in taps.iter().zip(&ats) {
                        let Some(at) = *at else { continue };
                        if !t.t.polled.load(Ordering::Relaxed) {
                            continue;
                        }
                        if t.t
                            .video
                            .try_send(LiveEvent::Frame {
                                at,
                                pic: Arc::clone(&pic),
                            })
                            .is_ok()
                        {
                            sent = true;
                        }
                    }
                    if sent {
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
                    let Some(pts) = a.desc.pts else { continue };
                    let pts = to_ticks(pts, tb);
                    let planes: Vec<Vec<f32>> = (0..usize::from(a.desc.channels))
                        .filter_map(|c| a.channel(c))
                        .collect();
                    // (film mode: the sound to the speed's length, its pitch kept)
                    let (pts, planes) = match target.speed {
                        None => (pts, planes),
                        Some(sp) => match Stretched::block(
                            stretched.entry(a.desc.stream).or_default(),
                            sp,
                            pts,
                            &planes,
                            a.desc.sample_rate,
                        ) {
                            Some(b) => b,
                            None => continue,
                        },
                    };
                    // a passed track's loudness is measured on its decoded sound, passing or
                    // not (`tb_passthrough::loudness`)
                    if let Some(p) = pass.as_mut()
                        && let Some(ks) = taps.first().and_then(|t| t.routes.get(&a.desc.stream))
                    {
                        p.decoded_audio(ks, pts, &planes, a.desc.sample_rate);
                    }
                    let mut fmt = None;
                    let mut fmt_made = false;
                    for t in &mut taps {
                        let Some(ks) = t.routes.get(&a.desc.stream) else {
                            continue;
                        };
                        // Audio follows the video's session; before the first picture it
                        // waits.
                        let Some(at) = t.mapper.map(Ticks27(pts)) else {
                            continue;
                        };
                        if !fmt_made
                            && ks.iter().any(|&k| {
                                t.format_sent
                                    .get(k)
                                    .is_some_and(|f| !f.knows(a.desc.channels))
                            })
                        {
                            fmt_made = true;
                            fmt = input_format(a.desc.channels, a.desc.sample_rate);
                        }
                        for &k in ks {
                            let (Some(tx), Some(told)) =
                                (t.audio_tx.get(k), t.format_sent.get_mut(k))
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
        }
        // Where the governor has the input now: a move makes the worker open its decoder
        // anew in the other place (pictures again from the next key frame).
        stats.behind_packets.add(load.take_skipped());
        // What the hub admits decoders by (`admit`): this input's kind and where it is
        // decoded, about once a second; and its leave to go onto the card, when the card has
        // memory for a decoder it had none for at the start.
        if let Some((regions, index, _)) = &target.card
            && reported.elapsed() >= Duration::from_secs(1)
        {
            reported = Instant::now();
            // (host pictures' buffers that nobody will take again are freed here, on a
            // decoder's thread: `surface::trim_host_bufs`)
            crate::surface::trim_host_bufs();
            // (the kind of pictures that were decoded: until one is, the seat's kind is what
            // the stream announces or what is assumed of an input that says nothing, 1080
            // lines at 59.94 Hz, and neither is what its pictures need)
            let kind = decoded_kind;
            regions.report(
                *index,
                kind.as_ref()
                    .map_or(crate::admit::UNKNOWN, crate::admit::kind_key),
                // (on the card: placed there, and its pictures come from there. Placed
                // there alone is not yet a decoder: the worker opens it at the next key
                // frame, and a stream the card does not take is decoded in software)
                decoded_on_card
                    && seat
                        .as_ref()
                        .is_some_and(|s| s.placement() == Placement::Device),
                kind.as_ref().map_or(0, crate::admit::region_need),
                target.priority.get(),
            );
            // The region the hub has for this decoder now: another one, a first one, or
            // none any more. The worker is told to ask for its pools anew; the region
            // before stays the decoder's while a pool or a picture is in it.
            if on_air {
                let now_has = regions.region_of(*index);
                if now_has.as_ref().map(|(r, _)| r.id) != region_now {
                    let was = region_now;
                    region_now = now_has.as_ref().map(|(r, _)| r.id);
                    if let Some((r, hold)) = &now_has {
                        region_holds.push((r.id, hold.clone()));
                    }
                    match dec.set_region(now_has.map(|(r, _)| as_region(r))) {
                        Ok(()) => tracing::info!(
                            input = name,
                            region = ?region_now,
                            before = ?was,
                            "the decoder's picture region changed"
                        ),
                        Err(e) => tracing::error!(input = name, "picture region: {e}"),
                    }
                }
                region_holds.retain(|(id, _)| Some(*id) == region_now || dec.has_region(*id));
            }
            match regions.word(*index) {
                Some(true) if !on_card => {
                    on_card = true;
                    load.allow_card(true);
                    tracing::info!(
                        input = name,
                        "the card has memory for this input's decoder now"
                    );
                }
                Some(false) if on_card => {
                    on_card = false;
                    load.allow_card(false);
                    tracing::warn!(
                        input = name,
                        "this input's decoder leaves the card: its memory is needed for a \
                         program's session"
                    );
                }
                _ => {}
            }
        }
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
            // (the worker opens the decoders anew: the video waits for its next key frame,
            // and the programs are told so while it waits)
            load.reopened();
            announce(
                &mut dec,
                list,
                st.placement(),
                &mut taps,
                (&mut opened, &mut announced),
            );
        }
        for t in &mut taps {
            let _ = t.mapper.poll(Ticks27((clock.now() + delay(&t.t)) as i64));
        }
        for e in dec.events() {
            match e {
                Event::Exited { class, generation } => {
                    stats.worker_exits.inc();
                    crate::memory::card_context_event();
                    tracing::warn!(input = name, "decoder worker exited: {class:?}");
                    for t in &mut taps {
                        let _ = t.t.video.try_send(LiveEvent::Closed);
                        t.sparse_told = false;
                    }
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
                    crate::memory::card_context_event();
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
    end_taps(&mut taps);
    dec.shutdown(Duration::from_secs(1));
    if let Some((ev, pictures, blocks)) = worker.take() {
        ev.set("exit", "shutdown")
            .set("pictures", pictures)
            .set("audio_blocks", blocks);
    }
}

/// The source format of decoded sound of `channels` channels at `rate` Hz, as the worker
/// gives it: mono, stereo or 5.1 (A/52 order), or 7.1 (A/52 order, the rear surrounds, LFE)
/// for a track that takes it.
fn input_format(channels: u8, rate: u32) -> Option<tb_audio::pipeline::InputFormat> {
    use tb_audio::layout::{InputLayout, Speaker};
    let layout = match channels {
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
    let (Ok(layout), Ok(rate)) = (layout, tb_audio::resample::InputRate::new(rate)) else {
        return None;
    };
    Some(tb_audio::pipeline::InputFormat { rate, layout })
}

/// The picture size of a synthetic input ([`run_synthetic`]).
const SYN_SIZE: (u32, u32) = (720, 480);

/// The streams a synthetic input announces: a video stream and an English stereo sound.
fn synthetic_streams() -> Vec<tb_media::StreamInfo> {
    let base = Rational::MPEG_27M;
    vec![
        tb_media::StreamInfo {
            index: StreamIndex(0),
            codec: tb_media::CodecId::H264,
            time_base: base,
            extradata: Vec::new(),
            video: tb_media::VideoHint::default(),
            audio: tb_media::AudioHint::default(),
            language: None,
        },
        tb_media::StreamInfo {
            index: StreamIndex(1),
            codec: tb_media::CodecId::Ac3,
            time_base: base,
            extradata: Vec::new(),
            video: tb_media::VideoHint::default(),
            audio: tb_media::AudioHint::default(),
            language: Some(*b"eng"),
        },
    ]
}

/// Picture `k` of the synthetic input whose name gives `seed`: an NV12 picture of
/// [`SYN_SIZE`], a gradient that moves a little every picture, tinted by the input; flagged
/// interlaced (top field first) when `interlaced`.
fn synthetic_picture(seed: u32, k: u64, rate: Rational, interlaced: bool) -> Option<DevicePicture> {
    let (w, h) = SYN_SIZE;
    let desc = tb_media::VideoFrameDesc {
        stream: StreamIndex(0),
        pts: None,
        width: w,
        height: h,
        format: tb_media::PixelFormat::Nv12,
        planes: vec![
            tb_media::Plane {
                offset: 0,
                stride: w,
            },
            tb_media::Plane {
                offset: w * h,
                stride: w,
            },
        ],
        interlaced,
        top_field_first: interlaced,
        matrix: tb_media::Matrix::Unspecified,
        range: tb_media::Range::Limited,
        sample_aspect: None,
        cc_data: Vec::new(),
        corrupt: false,
        active: None,
        source: tb_media::SourcePicture {
            width: w,
            height: h,
            interlaced,
            ten_bit: false,
            frame_rate: Some(rate),
            decoded_on: DecodeOn::Host,
        },
    };
    let (wu, hu) = (w as usize, h as usize);
    let mut bytes = vec![0u8; wu * hu * 3 / 2];
    let shift = (k * 4) as usize;
    for (y, row) in bytes[..wu * hu].chunks_exact_mut(wu).enumerate() {
        for (x, b) in row.iter_mut().enumerate() {
            *b = (16 + ((x + y + shift) % 200)) as u8;
        }
    }
    let (u, v) = ((seed & 0x7F) as u8 + 64, ((seed >> 7) & 0x7F) as u8 + 64);
    for c in bytes[wu * hu..].as_chunks_mut::<2>().0 {
        c[0] = u;
        c[1] = v;
    }
    DevicePicture::from_bytes(&desc, bytes).ok()
}

/// Offline only (`runtime::Mode::Offline` with synthetic inputs, for tests): an input played
/// as a synthetic source on the virtual clock, deterministic: 720×480 pictures at 29.97 Hz, or
/// at 23.976 Hz (a film source) for an input whose id ends in `24p`, at 25 Hz for one ending in
/// `25p`, and 25 Hz interlaced pictures (50 fields a second) for one ending in `50i` (a moving
/// gradient tinted by the input's name), and an English stereo tone (its pitch by the name), from when it
/// starts until `own` is set. Its pictures say their place in it as a file input's do (run 1,
/// from its first picture), and it says it has no text subtitle track: a file input's
/// subtitle files caption it as they would the file. It feeds its taps as a decoder thread
/// does: each program's own mapper session and audio routes, attached and detached by a
/// reload ([`Taps`]), and tells each program the input closed when it ends. So an offline run
/// plays what a reload does to inputs on the program side (the fallback chain, the audio
/// routes, the hub, the mux) byte for byte; the socket and the decoder are not in it.
pub fn run_synthetic(
    name: &str,
    taps: &Taps,
    own: &std::sync::atomic::AtomicBool,
    stats: &LiveStats,
    clock: &dyn Clock,
) {
    // (27 MHz: 1001/30 ms, or 1001/24 ms)
    let (period, rate, interlaced) = if name.ends_with("24p") {
        (1_126_125, Rational::new(24_000, 1001), false)
    } else if name.ends_with("25p") {
        (1_080_000, Rational::new(25, 1), false)
    } else if name.ends_with("50i") {
        (1_080_000, Rational::new(25, 1), true)
    } else {
        (900_900, Rational::new(30_000, 1001), false)
    };
    let Ok(rate) = rate else { return };
    let seed = name
        .bytes()
        .fold(7u32, |a, b| a.wrapping_mul(31).wrapping_add(u32::from(b)));
    let tone = 300.0 + f64::from(seed % 600);
    let streams = synthetic_streams();
    let t0 = clock.now();
    let mut list: Vec<Tap> = Vec::new();
    let mut taps_gen = 0;
    let mut k: u64 = 0;
    let fmt = input_format(2, 48_000);
    loop {
        if !clock.sleep_until(t0 + k * period) || own.load(Ordering::Relaxed) {
            break;
        }
        if taps.generation() != taps_gen {
            let (g, now) = taps.snapshot();
            taps_gen = g;
            let mut next = Vec::with_capacity(now.len());
            for t in now {
                match list.iter().position(|x| x.t.key() == t.key()) {
                    Some(i) => next.push(list.swap_remove(i)),
                    None => {
                        let mut tap = Tap::new(t);
                        tap.routes = routes_of(&streams, &tap.wants).0;
                        tap.subs.streams(&streams, tap.t.cues.as_ref());
                        next.push(tap);
                    }
                }
            }
            for mut gone in list.drain(..) {
                gone.closed();
            }
            list = next;
        }
        for t in &mut list {
            if t.take_wiring() {
                t.routes = routes_of(&streams, &t.wants).0;
            }
        }
        let now = clock.now();
        let ticks = (k * period) as i64;
        let pic = synthetic_picture(seed, k, rate, interlaced).map(|mut p| {
            p.media = Some(crate::surface::MediaAt {
                run: 1,
                ms: (k * period / 27_000) as i64,
            });
            Arc::new(p)
        });
        // the sound of this picture period, 48 kHz
        let s0 = k * period * 48_000 / 27_000_000;
        let s1 = (k + 1) * period * 48_000 / 27_000_000;
        let plane: Vec<f32> = (s0..s1)
            .map(|n| (0.1 * (n as f64 * tone * std::f64::consts::TAU / 48_000.0).sin()) as f32)
            .collect();
        for t in &mut list {
            let arrival = Ticks27((now + t.t.delay) as i64);
            let m = t.mapper.frame(Ticks27(ticks), arrival, true);
            if matches!(m, tb_timeline::Mapped::Started { .. }) {
                stats.sessions.inc();
            }
            if let (Some(at), Some(pic)) = (m.at(), &pic)
                && t.t
                    .video
                    .try_send(LiveEvent::Frame {
                        at: at.0.max(0) as u64,
                        pic: Arc::clone(pic),
                    })
                    .is_ok()
            {
                stats.pictures.inc();
            }
            let Some(at) = t.mapper.map(Ticks27(ticks)) else {
                continue;
            };
            for ks in t.routes.values() {
                for &j in ks {
                    let (Some(tx), Some(told)) = (t.audio_tx.get(j), t.format_sent.get_mut(j))
                    else {
                        continue;
                    };
                    if told.tell(tx, 2, fmt)
                        && tx
                            .try_send(LiveAudio::Block {
                                at: at.0.max(0) as u64,
                                planes: vec![plane.clone(), plane.clone()],
                            })
                            .is_ok()
                    {
                        stats.audio_blocks.inc();
                    }
                }
            }
            let _ = t.mapper.poll(arrival);
        }
        k += 1;
    }
    for t in &mut list {
        t.closed();
    }
}

/// Counters of an input's socket side, re-exported for registration.
pub type SocketStats = InputStats;

#[cfg(test)]
mod tests {
    use super::*;

    /// SPEC §10.7: an input whose stream the card's decoder does not take is decoded in
    /// software (libav's fallback, which the worker reports in every picture), and the
    /// governor must count it there: its late pictures are a software decoder's, and they
    /// must not move another input, on time on the card, off it. (Seen on bagel, 2026-12-06:
    /// a relayed MPEG-2 stream, admitted to the card and decoded in software since VA-API
    /// refuses its profile, was late under load; the governor read "the card's decoder is
    /// behind" and moved the clips of two other programs off the card, one every 4 s, each
    /// time reopening their decoders: one of them, on the other carrier, went to its slate.)
    #[test]
    fn a_stream_the_card_does_not_take_is_counted_in_software() {
        use crate::decode::{Admission, AdmissionGauges, Priority};
        use crate::placement::Level;
        use tb_media::{AudioHint, CodecId, SourcePicture, StreamInfo, VideoHint};
        use tb_timeline::admission::{Codec, InputKind};
        // (spare cores below any machine's: software has room whatever the load)
        let a = Admission::new(
            crate::config::DecodePlan::Device {
                hw: tb_decoder_client::proto::wire::HwDecode::Vaapi,
            },
            AdmissionGauges::default(),
            -1000.0,
        );
        let mpeg2 = StreamInfo {
            index: StreamIndex(0),
            codec: CodecId::Mpeg2Video,
            time_base: Rational::MPEG_90K,
            extradata: vec![],
            video: VideoHint::default(),
            audio: AudioHint::default(),
            language: None,
        };
        // the relay, admitted to the card as its stream announced it
        let mut feed = a.enter("feed", Priority::default(), true);
        let announced = decode::announced(&mpeg2);
        let mut seat = a.seat_with(announced, true);
        assert_eq!(seat.placement(), Placement::Device);
        feed.admitted(seat.placement(), announced);
        // a clip on the card
        let mut clip = a.enter("clip", Priority::default(), true);
        clip.admitted(
            Placement::Device,
            Some(InputKind::new(Codec::H264, 1280, 720, 30000.0 / 1001.0)),
        );
        // the relay's first picture: decoded in software, the card refused the stream
        let src = SourcePicture {
            width: 1920,
            height: 1080,
            interlaced: true,
            ten_bit: false,
            frame_rate: Some(Rational::new(30000, 1001).unwrap()),
            decoded_on: DecodeOn::Host,
        };
        let stats = LiveStats::default();
        let mut fell_back = false;
        let _ = seat_by_picture(
            "feed",
            &mut seat,
            &mut feed,
            false,
            Some(&mpeg2),
            &src,
            &mut fell_back,
            &stats,
        );
        assert!(fell_back);
        assert_eq!(stats.fallback_pictures.get(), 1);
        // a busy machine: the relay's software decoder is late, the clip's pictures on time
        let t0 = Instant::now();
        for n in 11..60 {
            for _ in 0..30 {
                feed.picture(true);
                clip.picture(false);
            }
            let now = t0 + Duration::from_secs(n);
            let _ = feed.poll(now);
            assert_eq!(
                clip.poll(now),
                None,
                "the clip, decoded on the card in time, was moved at {n} s"
            );
        }
        assert_eq!(clip.level(), Some(Level::Card));
        // the relay, late in software by itself, is given key frames only
        assert_eq!(feed.level(), Some(Level::KeyFrames));
    }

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
