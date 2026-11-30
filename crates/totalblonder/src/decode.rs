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
//! - **NVDEC** (CUDA): [`tb_timeline::admission::DecoderBudget::place`], the decoder's
//!   capacity measured on the reference card. Over the share, inputs go to software, whatever
//!   they cost there.
//! - **VA-API** (HIP, AMD): no capacity has been measured, so every input goes to the device.
//! - **Host** (`decode = "host"`, or the reference device): every input in software, without
//!   a budget, as before admission control.
//!
//! Whatever the placement, libav decodes on the host when the device does not take a stream
//! (its profile, or no decoder session left); the worker says so in every picture, and the
//! decoder thread counts those pictures as fallbacks.

use std::sync::{Arc, Mutex};

use tb_decoder_client::proto::wire::HwDecode;
use tb_media::{CodecId, DecodeOn, Rational, SourcePicture, StreamInfo};
use tb_timeline::admission::{Codec, DecoderBudget, Grant, InputKind, Route};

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
    /// How busy the card's video decoder was over the last minute, in percent (0 where the
    /// card does not say).
    pub card_use: Gauge,
    /// Millionths of the decoder's planned capacity admitted (NVDEC only).
    pub device_ppm: Gauge,
    /// Thousandths of a core the inputs the decoder had no room for take in software (NVDEC
    /// only; an estimate from the measured table).
    pub host_millicores: Gauge,
}

enum Policy {
    Host,
    Unmeasured,
    Budget(DecoderBudget),
}

/// The server's admission to the video decoder.
pub struct Admission {
    policy: Mutex<Policy>,
    hw: HwDecode,
    gauges: AdmissionGauges,
    /// The places as measured ([`crate::placement`]).
    governor: Mutex<Governor>,
    /// The first place of an input is the card, not the table's.
    measured: bool,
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
    pub fn new(
        plan: DecodePlan,
        gauges: AdmissionGauges,
        cpu_cores: f64,
        measured: bool,
    ) -> Arc<Self> {
        let (policy, hw) = match plan {
            DecodePlan::Host => (Policy::Host, HwDecode::Off),
            DecodePlan::Device {
                hw: HwDecode::Cuda,
                share,
            } => (
                // no CPU budget: `place` never consults it
                Policy::Budget(DecoderBudget::new(share, 0.0)),
                HwDecode::Cuda,
            ),
            DecodePlan::Device { hw, .. } => (
                if hw == HwDecode::Off {
                    Policy::Host
                } else {
                    Policy::Unmeasured
                },
                hw,
            ),
        };
        let card_use = (hw == HwDecode::Cuda && measured)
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
            measured,
            cpu: Mutex::new(None),
        })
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
        let mut p = self.policy.lock().unwrap_or_else(|e| e.into_inner());
        let (placement, grant) = match (&mut *p, kind) {
            _ if !card => (Placement::Host, None),
            (Policy::Host, _) => (Placement::Host, None),
            // Measured placement: every input the card has memory for starts on its decoder,
            // and the governor moves those that make it late (`crate::placement`). The
            // table's capacity is a sum of kinds measured one at a time; on nixark it put 15
            // of 50 inputs on a decoder that then stood half idle.
            (Policy::Budget(_), _) if self.measured => (Placement::Device, None),
            (Policy::Unmeasured, _) | (Policy::Budget(_), None) => (Placement::Device, None),
            (Policy::Budget(b), Some(k)) => {
                let g = b.place(&k);
                let p = match g.route() {
                    Route::Hardware => Placement::Device,
                    Route::Software => Placement::Host,
                };
                (p, Some(g))
            }
        };
        self.publish(&p);
        Seat {
            admission: self.clone(),
            kind,
            placement,
            grant,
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
            grant: None,
            card: placement == Placement::Device,
            fixed: true,
        }
    }

    /// An input's handle on the governor: `card` if the card has memory for its decoder.
    pub fn enter(self: &Arc<Self>, name: &str, priority: i32, card: bool) -> Place {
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
            behind: false,
            skipped: 0,
        }
    }

    fn release(&self, grant: Grant) {
        let mut p = self.policy.lock().unwrap_or_else(|e| e.into_inner());
        if let Policy::Budget(b) = &mut *p {
            b.release(grant);
        }
        self.publish(&p);
    }

    fn publish(&self, p: &Policy) {
        if let Policy::Budget(b) = p {
            self.gauges
                .device_ppm
                .set((b.hardware_used() * 1e6).round() as u64);
            self.gauges
                .host_millicores
                .set((b.software_used() * 1e3).round() as u64);
        }
    }
}

/// One input's place: given back when dropped.
#[derive(Debug)]
pub struct Seat {
    admission: Arc<Admission>,
    kind: Option<InputKind>,
    placement: Placement,
    grant: Option<Grant>,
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
        if let Some(g) = self.grant.take() {
            self.admission.release(g);
        }
        let new = self.admission.seat_with(kind, self.card);
        *self = new;
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        if let Some(g) = self.grant.take() {
            self.admission.release(g);
        }
    }
}

/// An input's place as the governor measures it ([`crate::placement`]): the input's thread
/// counts its pictures here and asks, about once a second, where it is to decode.
#[derive(Debug)]
pub struct Place {
    admission: Arc<Admission>,
    name: String,
    priority: i32,
    card: bool,
    /// With the governor from the input's first admission on.
    id: Option<usize>,
    level: Option<Level>,
    pictures: u32,
    late: u32,
    last: Instant,
    /// Leaving key frames only: the decoder gets nothing until the next key frame.
    need_key: bool,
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
                let top = if self.card {
                    Level::Card
                } else {
                    Level::Software
                };
                let id = g.enter(&self.name, self.priority, level, top, cost, Instant::now());
                self.id = Some(id);
                self.level = g.level(id);
            }
        }
        self.admission.publish_levels(&g);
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
        if let Some(idle) = idle {
            g.set_idle(idle);
            // (at the same pace: about once a second for the server)
            if let Some(p) = self.admission.card_use.as_ref().and_then(|u| u.percent()) {
                g.set_card_use(f64::from(p), now);
            }
            self.admission
                .gauges
                .card_use
                .set(g.card_use().map_or(0, |p| p.round() as u64));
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
        if self.level == Some(Level::KeyFrames) {
            self.need_key = true;
        }
        self.level = level;
        level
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

    fn cuda(share: f64) -> Arc<Admission> {
        Admission::new(
            DecodePlan::Device {
                hw: HwDecode::Cuda,
                share,
            },
            AdmissionGauges::default(),
            4.0,
            false,
        )
    }

    #[test]
    fn a_decoder_with_no_time_to_spare_gets_key_frames_until_it_is_ahead() {
        let mut p = cuda(1.0).enter("a", 0, true);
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

    #[test]
    fn seats_hold_the_budget_until_dropped_and_readmission_does_not_count_twice() {
        let a = cuda(0.10);
        let k = InputKind::new(Codec::H264, 1920, 1080, 60000.0 / 1001.0); // 6.4 %
        let mut s1 = a.seat(Some(k));
        assert_eq!(s1.placement(), Placement::Device);
        // a second one does not fit in 10 %: it is decoded in software
        let s2 = a.seat(Some(k));
        assert_eq!(s2.placement(), Placement::Host);
        drop(s2);
        // the same input again: its own share is not in the way
        s1.readmit(Some(k));
        assert_eq!(s1.placement(), Placement::Device);
        drop(s1);
        assert_eq!(a.seat(Some(k)).placement(), Placement::Device);
        assert_eq!(a.gauges.device_ppm.get(), 0);
    }

    #[test]
    fn a_full_decoder_sends_everything_else_to_the_cpu() {
        let a = cuda(0.05);
        let sd = InputKind::new(Codec::Mpeg2, 704, 480, 30000.0 / 1001.0).interlaced();
        let big = InputKind::new(Codec::Hevc, 3840, 2160, 30000.0 / 1001.0);
        // 0.9 % each: five fit in 5 %
        let on: Vec<Seat> = (0..5).map(|_| a.seat(Some(sd))).collect();
        assert!(on.iter().all(|s| s.placement() == Placement::Device));
        assert_eq!(a.seat(Some(sd)).placement(), Placement::Host);
        // even 2160p HEVC, a core of software decode: never refused
        let host = a.seat(Some(big));
        assert_eq!(host.placement(), Placement::Host);
        assert!(a.gauges.host_millicores.get() > 1000);
    }

    #[test]
    fn amd_and_host_plans_have_no_budget() {
        let k = InputKind::new(Codec::Hevc, 3840, 2160, 60.0);
        let amd = Admission::new(
            DecodePlan::Device {
                hw: HwDecode::Vaapi,
                share: 0.01,
            },
            AdmissionGauges::default(),
            4.0,
            false,
        );
        assert_eq!(amd.hw(), HwDecode::Vaapi);
        let seats: Vec<Seat> = (0..50).map(|_| amd.seat(Some(k))).collect();
        assert!(seats.iter().all(|s| s.placement() == Placement::Device));
        let host = Admission::new(DecodePlan::Host, AdmissionGauges::default(), 4.0, false);
        assert_eq!(host.hw(), HwDecode::Off);
        assert_eq!(host.seat(Some(k)).placement(), Placement::Host);
    }
}
