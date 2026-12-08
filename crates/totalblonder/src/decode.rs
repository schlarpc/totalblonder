//! Where each live input's video is decoded: the card's video decoder or the host's CPU. An
//! input is never refused: one the decoder has no room for is decoded in software.
//!
//! Every decoder thread holds a [`Seat`] from the one [`Admission`] of the server. A seat is
//! taken when an input's streams are announced, from what the demuxer knows of the video (an
//! MPEG-TS or HLS input knows only the codec, so the size and rate are assumed to be
//! [`ASSUMED`]'s until a picture says otherwise); the decoder thread then corrects it from the
//! first decoded picture ([`SourcePicture`]), and again whenever the picture changes kind. A
//! correction that moves the input (to the host, or out) makes the thread announce its streams
//! again with the new placement. A seat gives its share back when it is dropped.
//!
//! - **NVDEC** (CUDA) and **VA-API** (HIP, AMD): every input the card has memory for starts
//!   on the card's decoder, and the governor moves those that make it late
//!   ([`crate::placement`]). (A first place from a capacity table measured on one card, the
//!   old `placement = "table"`, was never used by default and is gone.)
//! - **Host** (`[input] decode = "cpu"`, or the reference device): every input in software.
//!
//! Whatever the placement, libav decodes on the host when the device does not take a stream
//! (its profile, or no decoder session left); the worker says so in every picture, and the
//! decoder thread counts those pictures as fallbacks.

use std::sync::{Arc, Mutex};

use tb_decoder_client::proto::wire::HwDecode;
use tb_media::{CodecId, DecodeOn, Rational, SourcePicture, StreamInfo};
use tb_timeline::admission::{Codec, InputKind};

use std::time::{Duration, Instant};

use crate::config::DecodePlan;
use crate::metrics::Gauge;
use crate::placement::{Governor, Level};

/// What an input whose size or rate nobody announced is assumed to be until its first picture:
/// 1080p at 59.94, the most an input of this server usually is, so that the estimate does not
/// let more in than the decoder holds.
pub const ASSUMED: (u32, u32, f64) = (1920, 1080, 60000.0 / 1001.0);

/// Where an input's video goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Placement {
    /// The card's video decoder.
    Device,
    /// Software in the worker.
    Host,
}

impl Placement {
    /// What the worker is asked.
    pub fn decode_on(self) -> DecodeOn {
        match self {
            Self::Device => DecodeOn::Device,
            Self::Host => DecodeOn::Host,
        }
    }

    /// For logs and wide events.
    pub fn name(self) -> &'static str {
        match self {
            Self::Device => "device",
            Self::Host => "host",
        }
    }
}

/// What the admitted inputs take, for the metrics.
#[derive(Debug, Clone, Default)]
pub struct AdmissionGauges {
    /// Inputs decoding key frames only, in software, and on the card ([`crate::placement`]).
    pub levels: [Gauge; 3],
    /// Inputs moved from one of those places to another.
    pub moves: crate::metrics::Counter,
    /// How busy the card's video decoder was over the last minute, in percent (nothing
    /// where the card does not say, or before a minute of samples).
    pub card_use: crate::metrics::Reading,
}

enum Policy {
    Host,
    Device,
}

/// The server's admission to the video decoder.
pub struct Admission {
    policy: Mutex<Policy>,
    hw: HwDecode,
    gauges: AdmissionGauges,
    /// The places as measured ([`crate::placement`]).
    governor: Mutex<Governor>,
    /// The machine's idle time as last read from `/proc/stat`: (when, idle and total ticks).
    cpu: Mutex<Option<(Instant, u64, u64)>>,
    /// The card's own word on how busy its decoder is, where it gives one.
    card_use: Option<tb_device_gpu::nvml::DecoderUse>,
}

impl std::fmt::Debug for Admission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Admission").field("hw", &self.hw).finish()
    }
}

impl Admission {
    /// From the configuration.
    pub fn new(plan: DecodePlan, gauges: AdmissionGauges, cpu_cores: f64) -> Arc<Self> {
        let (policy, hw) = match plan {
            DecodePlan::Host => (Policy::Host, HwDecode::Off),
            DecodePlan::Device { hw } => (
                if hw == HwDecode::Off {
                    Policy::Host
                } else {
                    Policy::Device
                },
                hw,
            ),
        };
        let card_use = (hw == HwDecode::Cuda)
            .then(|| match tb_device_gpu::nvml::DecoderUse::open() {
                Ok(u) => Some(u),
                Err(e) => {
                    tracing::warn!(
                        "the card does not say how busy its decoder is ({e}): whether it has \
                         room for another input is found by trying"
                    );
                    None
                }
            })
            .flatten();
        Arc::new(Self {
            card_use,
            policy: Mutex::new(policy),
            hw,
            gauges,
            governor: Mutex::new(Governor::new(
                crate::placement::Policy::new(cpu_cores),
                Instant::now(),
            )),
            cpu: Mutex::new(None),
        })
    }

    /// The cores kept idle from now on (a reload's `[tuning.decode] spare_cpu_cores`): an
    /// input moves to software only while more are idle.
    pub fn set_spare_cores(&self, cores: f64) {
        self.governor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_spare_cores(cores);
    }

    /// The hardware decoder the workers open.
    pub fn hw(&self) -> HwDecode {
        self.hw
    }

    /// A seat for an input's video of this kind (`None`: a codec the decoder was not measured
    /// with, which decodes on the device unbudgeted where there is one).
    pub fn seat(self: &Arc<Self>, kind: Option<InputKind>) -> Seat {
        self.seat_with(kind, true)
    }

    /// [`Admission::seat`] for an input that may (`card`) or may not use the card's decoder
    /// at all: one the card has no memory for (`surface::card_plan`) is decoded in software
    /// whatever the decoder's own capacity says.
    pub fn seat_with(self: &Arc<Self>, kind: Option<InputKind>, card: bool) -> Seat {
        let p = self.policy.lock().unwrap_or_else(|e| e.into_inner());
        // Every input the card has memory for starts on its decoder, and the governor moves
        // those that make it late (`crate::placement`). (A capacity table measured one kind
        // at a time put 15 of 50 inputs on nixark's decoder, which then stood half idle.)
        let placement = match &*p {
            _ if !card => Placement::Host,
            Policy::Host => Placement::Host,
            Policy::Device => Placement::Device,
        };
        Seat {
            admission: self.clone(),
            kind,
            placement,
            card,
            fixed: false,
        }
    }

    /// A seat at `placement`, whatever the table says: the place the governor measured
    /// ([`Place`]). It takes nothing of the table's budget.
    pub fn seat_at(self: &Arc<Self>, kind: Option<InputKind>, placement: Placement) -> Seat {
        Seat {
            admission: self.clone(),
            kind,
            placement,
            card: placement == Placement::Device,
            fixed: true,
        }
    }

    /// An input's handle on the governor: `card` if the card has memory for its decoder.
    pub fn enter(self: &Arc<Self>, name: &str, priority: Priority, card: bool) -> Place {
        Place {
            admission: self.clone(),
            name: name.to_owned(),
            priority,
            // (a server told to decode on the host has no card to move inputs to)
            card: card && self.hw != HwDecode::Off,
            id: None,
            level: None,
            pictures: 0,
            late: 0,
            last: Instant::now(),
            need_key: false,
            refused: false,
            behind: false,
            skipped: 0,
        }
    }
}

/// One input's place: given back when dropped.
#[derive(Debug)]
pub struct Seat {
    admission: Arc<Admission>,
    kind: Option<InputKind>,
    placement: Placement,
    /// The input may use the card's decoder.
    card: bool,
    /// The placement is the governor's: the table does not change it.
    fixed: bool,
}

impl Seat {
    /// Where the input's video goes.
    pub fn placement(&self) -> Placement {
        self.placement
    }

    /// The kind it was admitted as.
    pub fn kind(&self) -> Option<InputKind> {
        self.kind
    }

    /// Admitted again as `kind` (its own share given back first, so that an input does not
    /// compete with itself). The new seat replaces this one.
    pub fn readmit(&mut self, kind: Option<InputKind>) {
        if self.fixed {
            self.kind = kind;
            return;
        }
        let new = self.admission.seat_with(kind, self.card);
        *self = new;
    }
}

/// A program's importance as its inputs' decoder threads read it: shared, because a reload
/// of the configuration may change it while they run (SPEC §13.4).
#[derive(Debug, Clone, Default)]
pub struct Priority(Arc<std::sync::atomic::AtomicI32>);

impl Priority {
    /// A priority of `p`.
    pub fn new(p: i32) -> Self {
        Priority(Arc::new(std::sync::atomic::AtomicI32::new(p)))
    }
    /// The priority now.
    pub fn get(&self) -> i32 {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }
    /// Changes it: the placement takes it at its next decision.
    pub fn set(&self, p: i32) {
        self.0.store(p, std::sync::atomic::Ordering::Relaxed);
    }
}

/// An input's place as the governor measures it ([`crate::placement`]): the input's thread
/// counts its pictures here and asks, about once a second, where it is to decode.
#[derive(Debug)]
pub struct Place {
    admission: Arc<Admission>,
    name: String,
    priority: Priority,
    card: bool,
    /// With the governor from the input's first admission on.
    id: Option<usize>,
    level: Option<Level>,
    pictures: u32,
    late: u32,
    last: Instant,
    /// Leaving key frames only: the decoder gets nothing until the next key frame.
    need_key: bool,
    /// The card's decoder did not take the input's stream ([`Place::decoded_in_software`]):
    /// the governor has it in software, and never above.
    refused: bool,
    /// The decoder delivers with no time to spare: video packets are not given to it
    /// ([`Place::slack`]).
    behind: bool,
    /// Video packets not given to the decoder while it was behind, since the last
    /// [`Place::take_skipped`].
    skipped: u64,
}

/// The placement of a level: key frames are decoded in software (two pictures a second cost
/// the cores next to nothing, and the card's decoder and memory are given back).
pub fn placement_of(level: Level) -> Placement {
    match level {
        Level::Card => Placement::Device,
        Level::Software | Level::KeyFrames => Placement::Host,
    }
}

/// With less than this to spare, a decoder is behind ([`Place::slack`]): 60 ms.
pub const BEHIND_BELOW: u64 = 60 * 27_000;
/// With this much to spare, it is ahead again: 150 ms. (Decoded at once, a packet comes out
/// 400 ms before it is needed: `live::HOLD`.)
pub const AHEAD_FROM: u64 = 150 * 27_000;

/// What becomes of a video packet ([`Place::pass`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pass {
    /// Not decoded.
    No,
    /// Decoded.
    Yes,
    /// Decoded, and the packets after it will not be: its picture is wanted at once
    /// (`Decoder::try_send_alone`).
    Alone,
}

impl Place {
    /// The governor's place for the input, once it has one.
    pub fn level(&self) -> Option<Level> {
        self.level
    }

    /// The input was admitted by the table to `placement` as an input of `kind`: where the
    /// governor starts from (or, for an input it has not moved, what it is told).
    pub fn admitted(&mut self, placement: Placement, kind: Option<InputKind>) {
        let level = match placement {
            Placement::Device => Level::Card,
            Placement::Host => Level::Software,
        };
        // a kind the table has no cost for counts as a core
        let cost = kind
            .as_ref()
            .and_then(tb_timeline::admission::software_cost)
            .unwrap_or(1.0);
        let mut g = self
            .admission
            .governor
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match self.id {
            Some(id) => g.set_cost(id, cost),
            None => {
                let top = if self.card && !self.refused {
                    Level::Card
                } else {
                    Level::Software
                };
                let id = g.enter(
                    &self.name,
                    self.priority.get(),
                    level,
                    top,
                    cost,
                    Instant::now(),
                );
                self.id = Some(id);
                self.level = g.level(id);
            }
        }
        self.admission.publish_levels(&g);
    }

    /// The hub's word (`surface::Regions::word`). `on`: the card has memory for this input's
    /// decoder now, and the governor may move it there, as it moves any input up. Not `on`:
    /// its decoder leaves the card (the governor has it in software from its next report).
    pub fn allow_card(&mut self, on: bool) {
        if self.admission.hw == HwDecode::Off || self.card == on {
            return;
        }
        self.card = on;
        if let Some(id) = self.id {
            let mut g = self
                .admission
                .governor
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            g.set_top(
                id,
                if on && !self.refused {
                    Level::Card
                } else {
                    Level::Software
                },
            );
        }
    }

    /// The input's pictures come from software though it was admitted to the card: the
    /// card's decoder did not take its stream (its profile, its size, no decoder session
    /// left), and libav decodes it on the host (the worker says so in every picture). From
    /// here on the governor counts it in software, where its pictures are made: its late
    /// pictures are a software decoder's (late by itself, it goes to key frames), never the
    /// card's, and it is not moved up to the card again while its thread runs (a reload that
    /// changes the input starts another). Its place here is moved with it, so that no move
    /// is read into it: the worker goes on decoding as it does. (Until 2026-12-06 such an
    /// input stayed a card input for the governor: on bagel a relayed MPEG-2 stream that
    /// VA-API refuses, late in software under load, read as "the card's decoder is behind",
    /// and the clips of two other programs were moved off the card, one every 4 s.)
    pub fn decoded_in_software(&mut self) {
        if self.refused {
            return;
        }
        self.refused = true;
        if let Some(id) = self.id {
            let mut g = self
                .admission
                .governor
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            g.set_top(id, Level::Software);
            self.level = g.level(id);
            self.admission.publish_levels(&g);
        }
    }

    /// The input starts a session: what was counted of the one before is forgotten, and the
    /// governor does not count this one's first pictures ([`Governor::session`]).
    pub fn session(&mut self) {
        self.pictures = 0;
        self.late = 0;
        self.behind = false;
        if let Some(id) = self.id {
            self.admission
                .governor
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .session(id, Instant::now());
        }
    }

    /// A picture came out of the decoder, `late` if after the hub needed it.
    pub fn picture(&mut self, late: bool) {
        self.pictures += 1;
        self.late += u32::from(late);
    }

    /// About once a second: reports the pictures counted and returns the input's new place
    /// if the governor has moved it.
    pub fn poll(&mut self, now: Instant) -> Option<Level> {
        let id = self.id?;
        if now.duration_since(self.last) < Duration::from_secs(1) {
            return None;
        }
        self.last = now;
        let (pictures, late) = (
            std::mem::take(&mut self.pictures),
            std::mem::take(&mut self.late),
        );
        let idle = self.admission.idle_cores(now);
        let mut g = self
            .admission
            .governor
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // (a reload may have changed the program's importance)
        g.set_priority(id, self.priority.get());
        if let Some(idle) = idle {
            g.set_idle(idle);
            // (at the same pace: about once a second for the server)
            if let Some(p) = self.admission.card_use.as_ref().and_then(|u| u.percent()) {
                g.set_card_use(f64::from(p), now);
            }
            self.admission
                .gauges
                .card_use
                .set_opt(g.card_use().map(|p| p.round() as u64));
        }
        let level = g.report(id, pictures, late, now);
        for m in g.take_moves() {
            self.admission.gauges.moves.inc();
            tracing::warn!(
                input = m.input,
                from = m.from.name(),
                to = m.to.name(),
                "live input moved: {}",
                m.why
            );
        }
        self.admission.publish_levels(&g);
        drop(g);
        if level == self.level {
            return None;
        }
        // Leaving key frames, the decoder gets nothing until the next one; so after a move
        // between the card and software, where the worker opens the decoder anew in the other
        // place and its pictures stop until the next key frame (SPEC §10.7: the wait keeps
        // the input on the air, which the thread says to its programs while packets are not
        // passed). Until 2026-12-06 only the first: a clip with key frames 8.3 s apart moved
        // off the card left its program without a picture and on the slate for seconds.
        let reopened = matches!((self.level, level), (Some(a), Some(b))
            if placement_of(a) != placement_of(b));
        if self.level == Some(Level::KeyFrames) || reopened {
            self.need_key = true;
        }
        self.level = level;
        level
    }

    /// The worker is told the input's streams again within a session (where it is decoded,
    /// or which streams its programs take, changed): it opens the decoders anew, and the
    /// video's pictures stop until the next key frame. Nothing goes to the decoder until
    /// that key frame, so the input's programs are told it is sparse (SPEC §10.7).
    pub fn reopened(&mut self) {
        self.need_key = true;
    }

    /// The picture the decoder just delivered came this long before it is needed, 27 MHz
    /// ticks. (Pictures only: an input's audio is sent later than its video and has less to
    /// spare by nature.)
    ///
    /// An input's packets are decoded in their order, by one thread of the worker: when the
    /// video's decoder cannot keep up, the audio behind it waits too, and what waits is
    /// decoded even when its time has passed (the worker's input ring holds seconds). So a
    /// decoder that delivers with less than [`BEHIND_BELOW`] to spare gets no more video
    /// until it is ahead again by [`AHEAD_FROM`], and then from the next key frame: the
    /// pictures it is spared would have come too late to be shown, and the audio stays on
    /// time. The packets not decoded count as late pictures for the governor, which finds
    /// the input a place it can be decoded in.
    pub fn slack(&mut self, ticks: u64) {
        if ticks < BEHIND_BELOW {
            if !self.behind {
                tracing::info!(
                    input = %self.name,
                    level = ?self.level,
                    spare_ms = ticks / 27_000,
                    "the decoder delivers with no time to spare: key frames only until it is ahead"
                );
            }
            self.behind = true;
            self.need_key = true;
        } else if ticks >= AHEAD_FROM {
            self.behind = false;
        }
    }

    /// Video packets not given to the decoder while it was behind, since the last call.
    pub fn take_skipped(&mut self) -> u64 {
        std::mem::take(&mut self.skipped)
    }

    /// Whether a video packet goes to the decoder: every one, key frames only (the
    /// governor's lowest place, and a decoder that is behind), or from the next key frame
    /// (after a move, and a decoder that was behind).
    pub fn pass(&mut self, keyframe: bool) -> Pass {
        if keyframe {
            // (a decoder that is behind still gets key frames: by them it shows that it
            // is ahead again)
            if self.behind || self.level == Some(Level::KeyFrames) {
                return Pass::Alone;
            }
            self.need_key = false;
            return Pass::Yes;
        }
        if self.behind {
            self.skipped += 1;
            self.pictures += 1;
            self.late += 1;
            return Pass::No;
        }
        if self.level != Some(Level::KeyFrames) && !self.need_key {
            Pass::Yes
        } else {
            Pass::No
        }
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            let mut g = self
                .admission
                .governor
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            g.leave(id);
            self.admission.publish_levels(&g);
        }
    }
}

impl Admission {
    /// Cores of the machine that were idle since this was last asked, if that is a second
    /// ago or more (`/proc/stat`: the first line's idle and I/O-wait time against all of it).
    fn idle_cores(&self, now: Instant) -> Option<f64> {
        let mut last = self.cpu.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|(t, ..)| now.duration_since(t) < Duration::from_secs(1)) {
            return None;
        }
        let stat = std::fs::read_to_string("/proc/stat").ok()?;
        let f: Vec<u64> = stat
            .lines()
            .next()?
            .split_whitespace()
            .skip(1)
            .filter_map(|x| x.parse().ok())
            .collect();
        let idle = f.get(3)? + f.get(4).copied().unwrap_or(0);
        let total = f.iter().sum::<u64>();
        let before = last.replace((now, idle, total));
        let (_, i0, t0) = before?;
        let cores = std::thread::available_parallelism().map_or(1.0, |n| n.get() as f64);
        (total > t0).then(|| idle.saturating_sub(i0) as f64 / (total - t0) as f64 * cores)
    }

    fn publish_levels(&self, g: &Governor) {
        let (n, _) = g.counts();
        for (gauge, n) in self.gauges.levels.iter().zip(n) {
            gauge.set(n);
        }
    }
}

/// The admission table's codec for a video codec.
fn codec(c: CodecId) -> Option<Codec> {
    Some(match c {
        CodecId::H264 => Codec::H264,
        CodecId::Hevc => Codec::Hevc,
        CodecId::Mpeg2Video => Codec::Mpeg2,
        CodecId::Av1 => Codec::Av1,
        CodecId::Vp9 => Codec::Vp9,
        _ => return None,
    })
}

fn fps(r: Rational) -> f64 {
    f64::from(r.num()) / f64::from(r.den())
}

/// The kind of an input's video stream from what the demuxer announced, the rest assumed
/// ([`ASSUMED`]).
pub fn announced(info: &StreamInfo) -> Option<InputKind> {
    let v = &info.video;
    let (w, h) = match (v.width, v.height) {
        (Some(w), Some(h)) => (w, h),
        _ => (ASSUMED.0, ASSUMED.1),
    };
    let r = v.frame_rate.map_or(ASSUMED.2, fps);
    Some(InputKind::new(codec(info.codec)?, w, h, r))
}

/// The kind of an input's video stream as its decoded pictures show it; the rate from the
/// bitstream, else the demuxer's, else [`ASSUMED`]'s.
pub fn decoded(info: &StreamInfo, src: &SourcePicture) -> Option<InputKind> {
    let r = src
        .frame_rate
        .or(info.video.frame_rate)
        .map_or(ASSUMED.2, fps);
    let mut k = InputKind::new(codec(info.codec)?, src.width, src.height, r);
    if src.interlaced {
        k = k.interlaced();
    }
    if src.ten_bit {
        k = k.ten_bit();
    }
    Some(k)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tb_media::{AudioHint, StreamIndex, VideoHint};

    fn info(codec: CodecId, video: VideoHint) -> StreamInfo {
        StreamInfo {
            index: StreamIndex(0),
            codec,
            time_base: Rational::MPEG_90K,
            extradata: vec![],
            video,
            audio: AudioHint::default(),
            language: None,
        }
    }

    fn cuda() -> Arc<Admission> {
        Admission::new(
            DecodePlan::Device { hw: HwDecode::Cuda },
            AdmissionGauges::default(),
            4.0,
        )
    }

    #[test]
    fn a_decoder_with_no_time_to_spare_gets_key_frames_until_it_is_ahead() {
        let mut p = cuda().enter("a", Priority::default(), true);
        let ms = |v: u64| v * 27_000;
        // on time: every packet
        p.slack(ms(400));
        assert_eq!((p.pass(true), p.pass(false)), (Pass::Yes, Pass::Yes));
        // behind: key frames, each handed out at once; the rest are not decoded and counted
        p.slack(ms(20));
        assert_eq!(
            (p.pass(false), p.pass(true), p.pass(false)),
            (Pass::No, Pass::Alone, Pass::No)
        );
        assert_eq!(p.take_skipped(), 2);
        // not ahead yet at 100 ms
        p.slack(ms(100));
        assert_eq!(p.pass(true), Pass::Alone);
        // ahead again: from the next key frame
        p.slack(ms(200));
        assert_eq!(p.pass(false), Pass::No);
        assert_eq!(p.take_skipped(), 0);
        assert_eq!((p.pass(true), p.pass(false)), (Pass::Yes, Pass::Yes));
    }

    /// SPEC §10.7: a move between the card and software makes the worker open the input's
    /// decoder anew in the other place, and its pictures stop until the next key frame. That
    /// wait keeps the input on the air ("the wait for a key frame after a move",
    /// `LiveEvent::Sparse`): the decoder is given nothing until the key frame, which is what
    /// makes the input's thread say so to its programs. Down from the card to software, and
    /// back up, as when leaving key frames. (Seen on bagel, 2026-12-06: a clip with key frames
    /// 8.3 s apart moved from the card to software while every packet still went to the
    /// reopened decoder; its program had no picture for 1 s and went to the slate for 5 s.)
    #[test]
    fn a_move_between_the_card_and_software_waits_for_a_key_frame() {
        // (spare cores below any machine's: software has room whatever the load)
        let a = Admission::new(
            DecodePlan::Device {
                hw: HwDecode::Vaapi,
            },
            AdmissionGauges::default(),
            -1000.0,
        );
        let k = InputKind::new(Codec::H264, 1280, 720, 30000.0 / 1001.0);
        let mut p = a.enter("clip", Priority::default(), true);
        p.admitted(Placement::Device, Some(k));
        assert_eq!(p.level(), Some(Level::Card));
        assert_eq!((p.pass(true), p.pass(false)), (Pass::Yes, Pass::Yes));
        let t0 = Instant::now();
        let at = |n: u64| t0 + Duration::from_secs(n);
        // late on the card past its first ten seconds: the governor moves it to software
        let mut n = 11;
        let down = loop {
            for _ in 0..30 {
                p.picture(true);
            }
            if let Some(l) = p.poll(at(n)) {
                break l;
            }
            n += 1;
            assert!(n < 60, "never moved off the card");
        };
        assert_eq!(down, Level::Software);
        assert_eq!(
            p.pass(false),
            Pass::No,
            "a packet before the key frame, moved down"
        );
        assert_eq!((p.pass(true), p.pass(false)), (Pass::Yes, Pass::Yes));
        // on time in software: once its hold is over, back up to the card
        let up = loop {
            n += 1;
            for _ in 0..30 {
                p.picture(false);
            }
            if let Some(l) = p.poll(at(n)) {
                break l;
            }
            assert!(n < 400, "never moved back up");
        };
        assert_eq!(up, Level::Card);
        assert_eq!(
            p.pass(false),
            Pass::No,
            "a packet before the key frame, moved up"
        );
        assert_eq!((p.pass(true), p.pass(false)), (Pass::Yes, Pass::Yes));
    }

    #[test]
    fn an_unannounced_size_is_assumed_large_until_a_picture_shows_it() {
        let i = info(CodecId::H264, VideoHint::default());
        let k = announced(&i).unwrap();
        assert_eq!((k.w, k.h), (1920, 1080));
        assert!((k.fps - 60000.0 / 1001.0).abs() < 1e-9);
        let src = SourcePicture {
            width: 704,
            height: 480,
            interlaced: true,
            ten_bit: false,
            frame_rate: Some(Rational::new(30000, 1001).unwrap()),
            decoded_on: DecodeOn::Device,
        };
        let k = decoded(&i, &src).unwrap();
        assert_eq!((k.w, k.h, k.interlaced), (704, 480, true));
        assert!(tb_timeline::admission::hardware_cost(&k).unwrap() < 0.01);
    }

    /// Every input the card has memory for starts on its decoder (the governor moves it),
    /// on NVIDIA and AMD alike; without the card, in software.
    #[test]
    fn inputs_start_on_the_card() {
        let k = InputKind::new(Codec::H264, 1920, 1080, 60000.0 / 1001.0);
        let a = cuda();
        let seats: Vec<Seat> = (0..50).map(|_| a.seat(Some(k))).collect();
        assert!(seats.iter().all(|s| s.placement() == Placement::Device));
        assert_eq!(a.seat_with(Some(k), false).placement(), Placement::Host);
    }

    #[test]
    fn amd_and_host_plans() {
        let k = InputKind::new(Codec::Hevc, 3840, 2160, 60.0);
        let amd = Admission::new(
            DecodePlan::Device {
                hw: HwDecode::Vaapi,
            },
            AdmissionGauges::default(),
            4.0,
        );
        assert_eq!(amd.hw(), HwDecode::Vaapi);
        let seats: Vec<Seat> = (0..50).map(|_| amd.seat(Some(k))).collect();
        assert!(seats.iter().all(|s| s.placement() == Placement::Device));
        let host = Admission::new(DecodePlan::Host, AdmissionGauges::default(), 4.0);
        assert_eq!(host.hw(), HwDecode::Off);
        assert_eq!(host.seat(Some(k)).placement(), Placement::Host);
    }
}
