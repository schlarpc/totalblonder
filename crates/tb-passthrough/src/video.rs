//! The video gate: one per program, for MPEG-2 and H.264.
//!
//! ```text
//! packets ──► front (start codes / NAL units into access units) ──► the group in progress
//!                                                                   (from one random access
//!                                                                    point to the next)
//!   group complete ──► format ──► stamp on the grid ──► verifier ──► delivery model ──► slack
//!                                                                                      │
//!           ┌───────────── passed: Release (passing) or count the hysteresis ◄─────────┤
//!           └───────────── refused: reasons, Decode, back to the encoder ◄─────────────┘
//! ```
//!
//! A *run* is a stretch of groups stamped on one timeline from one anchor, verified with
//! state carried from group to group. It starts at a closed group, whatever the mode (in
//! transcoding the run is a shadow of what would go on air), and ends at a refused group or a
//! slip. Passthrough starts at a closed group of a run once the run has been compliant for
//! the hysteresis.
//!
//! The last access unit of a released group is kept back (the *tail*) until the next
//! group's verdict: if that group is not released, the tail goes out with the end of sequence
//! appended, so the passed-through stream ends cleanly (H.222.0 §2.1.1: the
//! sequence_end_code belongs to the last access unit).
//!
//! **Open groups.** Inside a passing run a group may refer to the group before it: an
//! MPEG-2 GOP with closed_gop 0 whose leading B pictures predict from the previous GOP's last
//! anchor (H.262 §6.3.8), or an H.264 group that starts with a non-IDR I picture whose
//! leading pictures refer to earlier ones (H.264 §8.2.1, §D.2.8; tb-h264's `GROUP-OPEN` is
//! advisory for this reason). Neither standard requires closed groups within a sequence, and
//! the decoder holds the referenced pictures, because the run releases the input's own
//! access units in their order. The first group after a switch is different: the decoder
//! has nothing before it, so it must be closed ([`Rule::EntryOpen`]): an MPEG-2 group whose
//! I picture is displayed first (closed_gop 1, or no leading B pictures), an H.264 IDR, or an
//! I picture with an exact recovery point (recovery_frame_cnt 0, exact_match_flag 1) and no
//! picture presented before it. A stream that never has such a group is never passed
//! through, and says so.
//!
//! **Picture timing.** MPEG-2 pictures are stamped by H.262 Annex C (the decoding interval
//! after a B picture is its own display duration, after an I or P picture that of the
//! previous I or P picture, C.9 to C.12), presentation continuous in display order, and every
//! B picture presented at its decoding time; repeat_first_field counts three fields (two or
//! three frames in a progressive sequence), so film cadences are stamped by their field
//! counts. H.264 access units are stamped by `tb_h264::order::PictureClock` from picture
//! order counts and pic_struct. Field-picture MPEG-2 is refused ([`Rule::M2vFieldPictures`]).
//!
//! **MPEG-2 sequence ends inside a run.** A DVD title ends its sequence at chapter and VOB
//! boundaries and starts the same sequence again. H.222.0 Annex K.3.2 allows a new sequence
//! after a sequence_end_code; H.262 Annex D.14 leaves the decoder's behavior to the
//! application and names the changes that cause trouble. A run goes on through a sequence
//! end at the end of a group when the next sequence has the same sequence header and
//! extension ([`Rule::SequenceChange`] otherwise), starts with a group the verifier accepts
//! at a sequence start (no B picture predicted from before it, `GOP-OPEN-START`), and keeps
//! the output fields alternating ([`Rule::SequenceEnd`] otherwise): then nothing a decoder
//! sees changes, and the delivery model already bounds the buffers. A new sequence's
//! vbv_delay values are checked on their own (H.262 §6.3.9).
//!
//! **Caption user data.** Receivers discard user data they do not know (A/53-4 §6.2.2).
//! A stream whose line 21 captions are only in DVD ('CC') or SCTE 20 form would lose them
//! on air, while the encoder carries the decoder's captions as A/53 captions; such a group is
//! refused ([`Rule::CaptionsForm`], SCTE 43 §7.2.2). Other unknown user data passes.

#![allow(
    clippy::result_large_err,
    reason = "internal: a reason is built once per refused group, not per access unit"
)]

use std::collections::VecDeque;

use tb_h264::au::AccessUnit;
use tb_h264::order::{OrderError, OrderKey, PictureClock, order_run};
use tb_h264::verify::{AuTiming, Config as H264Config, Verifier as H264Verifier};
use tb_m2v_verify::{Options as M2vOptions, Severity as M2vSeverity, StreamVerifier};
use tb_media::{CodecId, Packet, Rational, StreamIndex, StreamInfo};
use tb_timeline::Ticks27;

use crate::config::{
    ConfigError, DecoderFeed, DisplayAspect, GateConfig, HZ, Scan, VideoCodec, VideoTarget,
};
use crate::delivery::{
    ClaimBook, ClaimInterval, Mpeg2Buffers, MuxParams, Planner, RateClaim, Unit, es_rate_for,
    ts_rate_for,
};
use crate::h264;
use crate::m2v;
use crate::mode::{Cause, Mode, ModeControl, ModeEvent, Status};
use crate::rules::{At, Reason, Rule, RuleId, Source};
use crate::switch::{SwitchPlan, max_rap_interval};

/// The relation between the input's timestamps and the program's timeline: input time `t`
/// (27 MHz ticks, from the stream's own time base) is presented at
/// `output + (t − input)`.
///
/// Give the video and audio gates of a program the same map, so that what each passes
/// through keeps the producer's lip sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputMap {
    /// An input timestamp, 27 MHz ticks.
    pub input: i64,
    /// Its output time.
    pub output: Ticks27,
}

impl InputMap {
    /// The output time of input time `t` (27 MHz ticks).
    pub fn map(&self, t: i64) -> Ticks27 {
        Ticks27(self.output.0.saturating_add(t.saturating_sub(self.input)))
    }
}

/// An access unit for the decoder, in the input's framing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeAu {
    /// The access unit as a packet of the input stream.
    pub packet: Packet,
    /// When it arrived.
    pub arrival: Ticks27,
    /// Given after its time: held while the stream passed, and given when passthrough ended
    /// ([`DecoderFeed::WhenTranscoding`]). A decoder that has it late is not slow.
    pub held_back: bool,
}

/// An access unit released toward the multiplexer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleasedAu {
    /// The bytes: the input's, unchanged for MPEG-2; for H.264 in Annex B with a delimiter
    /// and, at a random access point, the parameter sets. The last access unit of a
    /// passed-through stream has the end of sequence appended.
    pub data: Vec<u8>,
    /// Presentation time on the program's timeline.
    pub pts: Ticks27,
    /// Decoding time on the program's timeline.
    pub dts: Ticks27,
    /// A random access point (the first access unit of a group).
    pub keyframe: bool,
    /// The first access unit of a passed-through stream: the multiplexer's parameters from
    /// it on (tb-mux `VideoAu::reconfig`).
    pub reconfig: Option<MuxParams>,
    /// The last access unit of a passed-through stream.
    pub ends_stream: bool,
    /// The transport rate its delivery was planned at, bit/s: its group's rate, which the
    /// group's claim asks the statmux for. The multiplexer sends it no faster (tb-mux
    /// `VideoAu::max_bps`), so it is delivered as planned whatever the program's grant is
    /// (the grant rises for the encoder before a switch out of passthrough). `None`: at the
    /// program's rate.
    pub max_bps: Option<u64>,
}

/// What a video gate asks of the server, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum VideoOutput {
    /// Access units for the multiplexer.
    Release(Vec<ReleasedAu>),
    /// Access units for the decoder (the encoder path).
    Decode(Vec<DecodeAu>),
    /// A switch between the encoder and passthrough.
    Switch(SwitchPlan),
    /// A change of mode or of the reasons: one log line.
    Event(ModeEvent),
}

/// An access unit from the front: bytes as released, bytes as received, packet facts, codec
/// facts, random access point.
type NewAu = (Vec<u8>, Vec<u8>, Meta, Facts, bool);

#[derive(Debug, Clone)]
struct Meta {
    arrival: Ticks27,
    pts: Option<i64>,
    dts: Option<i64>,
}

#[derive(Debug)]
enum Facts {
    M2v(m2v::AuInfo),
    H264(Box<AccessUnit>),
}

#[derive(Debug)]
struct Held {
    index: u64,
    bytes: Vec<u8>,
    orig: Vec<u8>,
    meta: Meta,
    rap: bool,
    decoded: bool,
    facts: Facts,
}

#[derive(Debug)]
struct Group {
    index: u64,
    aus: Vec<Held>,
    bytes: usize,
    fields: i64,
    loss: bool,
    /// A framing error inside the group.
    framing: Option<String>,
    /// Refused before it was complete: its access units go to the decoder as they come.
    failed: bool,
}

#[derive(Debug)]
enum Front {
    M2v {
        split: m2v::Splitter,
        /// (stream offset where a packet began, its meta)
        packets: VecDeque<(u64, Meta)>,
        pushed: u64,
        cut: u64,
        /// progressive_sequence of the last sequence header seen.
        progressive: Option<bool>,
    },
    H264(Box<h264::Front<Meta>>),
}

#[derive(Debug)]
struct Session {
    stream: StreamIndex,
    time_base: Rational,
    front: Front,
    group: Option<Group>,
    eligible: bool,
    /// The picture format last judged at a random access point, and whether it is the
    /// program's: a stream in another format is not judged group by group, only again when
    /// its format changes.
    format: Option<(FormatKey, bool)>,
}

/// A stream's picture format as its headers give it: size, scan, frame rate (reduced),
/// display aspect.
type FormatKey = (
    (u32, u32),
    Option<Scan>,
    Option<(u64, u64)>,
    Option<DisplayAspect>,
);

#[derive(Debug)]
enum Clock {
    M2v {
        clock: m2v::Clock,
        verifier: Box<StreamVerifier>,
        seq: m2v::SeqInfo,
        pictures: u32,
        /// The run's last picture: its vbv_delay, the bytes of its access unit after its
        /// picture start code, its decoding time (H.262 Annex C.3.1, checked picture by
        /// picture).
        vbv_prev: Option<(u16, usize, i64)>,
        /// The parity of the last output field so far (true: top), in an interlaced sequence.
        last_field_top: Option<bool>,
        /// The last group ended its sequence (sequence_end_code): the next one starts another.
        ended: bool,
    },
    H264 {
        clock: PictureClock,
        verifier: Box<H264Verifier>,
        sps: Vec<u8>,
    },
}

#[derive(Debug)]
struct Run {
    clock: Clock,
    /// MPEG-2: DTS = base + fields · field ticks.
    base: i64,
    /// Decoding time of the next group's first access unit.
    next_dts: i64,
    /// The buffer delay D, the elementary cap, the stream's own rate, Rx.
    d: i64,
    es_cap: u64,
    stream_bps: u64,
    rx: u64,
    /// MPEG-2: the buffers of its sequence header, for the mux's model.
    mpeg2: Option<Mpeg2Buffers>,
    /// The delivery planned so far (`delivery::Planner`).
    plan: Planner,
    slack0: Option<i64>,
    deep: u32,
    /// (input PTS, our PTS) of the last picture in display order.
    last_pts: Option<(i64, i64)>,
    /// The end of presentation so far.
    pts_end: i64,
    /// Decoding time of the last released group's first access unit (its random access
    /// point).
    last_rap: i64,
    /// Anchor: an input time and its output time.
    map: Option<InputMap>,
    /// On air.
    passing: bool,
}

/// The tail of a released group.
#[derive(Debug)]
struct Tail {
    au: ReleasedAu,
    pts_end: i64,
}

/// Why the multiplexer could not follow this H.264 access unit, or any of its stream, with a
/// repeat of its last picture (SPEC §6.6): its parameter sets
/// (`tb_h264::repeat::syntax_allows`), or memory_management_control_operation 5 (§8.2.1:
/// the order counts start again, and a repeat could not be put after the picture).
pub(crate) fn no_repeat(au: &AccessUnit) -> Option<tb_h264::repeat::RepeatError> {
    let sets = match (&au.sps, &au.pps) {
        (Some(s), Some(p)) => tb_h264::repeat::syntax_allows(s, p).err(),
        _ => None,
    };
    sets.or_else(|| {
        au.picture
            .as_ref()
            .is_some_and(|p| p.mmco5)
            .then_some(tb_h264::repeat::RepeatError::Mmco5)
    })
}

/// What a group's verdict found.
struct Verdict {
    reasons: Vec<Reason>,
    stamps: Vec<(i64, i64)>,
    first_dts: i64,
    first_pts: i64,
    closed: bool,
    /// Rate needed (ts, es) and when its claim may end (the multiplexer's test of the last
    /// unit, `delivery::Delivered::by`), delivered on from the run.
    rate: Option<(u64, u64, i64)>,
    slack: i64,
    duration: i64,
    pts_end: i64,
}

/// The video gate of one program.
#[derive(Debug)]
pub struct VideoGate {
    target: VideoTarget,
    cfg: GateConfig,
    period: i64,
    field: i64,
    ctl: ModeControl,
    out: VecDeque<VideoOutput>,
    claims: ClaimBook,
    session: Option<Session>,
    run: Option<Run>,
    tail: Option<Tail>,
    map: Option<InputMap>,
    /// The earliest PTS the encoder was told it may start at, after the last passthrough.
    encoder_from: Option<i64>,
    next_group: u64,
    next_au: u64,
    /// (arrival, pts, dts) of the packet the last access unit began in.
    last_meta: Option<(i64, Option<i64>, Option<i64>)>,
    /// The server holds passthrough off for this reason ([`VideoGate::set_block`]).
    block: Option<Reason>,
    /// With [`DecoderFeed::WhenTranscoding`]: the input's packets of the last group released
    /// while passing, which the decoder has not had. Given to it when passthrough ends, so
    /// the encoder path has the pictures up to the passed stream's end: a fall back shows
    /// them (`hold`, SPEC §9.5) when nothing follows, and the decoder starts a group early.
    last_released: Vec<DecodeAu>,
}

fn scan_name(s: Scan) -> &'static str {
    match s {
        Scan::Progressive => "progressive",
        Scan::Interlaced => "interlaced",
    }
}

fn rescale(tb: Rational, t: i64) -> i64 {
    tb.rescale(t, Rational::MPEG_27M)
}

fn ms(t: i64) -> String {
    format!("{:.1} ms", t as f64 / 27_000.0)
}

fn mbps(b: u64) -> String {
    format!("{:.3} Mbit/s", b as f64 / 1e6)
}

impl VideoGate {
    /// A gate for a program with this target. `label` names the stream in events.
    pub fn new(label: &str, target: VideoTarget, cfg: GateConfig) -> Result<Self, ConfigError> {
        cfg.check()?;
        let (n, d) = target.frame_rate;
        let period = target.period().ok_or(ConfigError::FrameRate(n, d))?;
        let field = target.field_ticks().ok_or(ConfigError::FrameRate(n, d))?;
        if target.max_bps == 0 {
            return Err(ConfigError::ZeroRate);
        }
        if target.max_group.0 <= 0 || target.max_buffer_delay.0 <= 0 {
            return Err(ConfigError::NotPositive("max_group and max_buffer_delay"));
        }
        let ctl = ModeControl::new(
            label.to_string(),
            cfg.hysteresis,
            cfg.resume_after_slip,
            cfg.max_reasons,
        );
        Ok(Self {
            target,
            cfg,
            period,
            field,
            ctl,
            out: VecDeque::new(),
            claims: ClaimBook::default(),
            session: None,
            run: None,
            tail: None,
            map: None,
            encoder_from: None,
            next_group: 0,
            next_au: 0,
            last_meta: None,
            block: None,
            last_released: Vec::new(),
        })
    }

    /// The next thing to do, in order. Call after every `start`, `push`, `tick` and `end`.
    pub fn poll(&mut self) -> Option<VideoOutput> {
        self.out.pop_front()
    }

    /// The mode.
    pub fn mode(&self) -> Mode {
        self.ctl.mode()
    }

    /// The mode, the reasons and the counters.
    pub fn status(&self) -> Status {
        self.ctl.status()
    }

    /// The rate the program's passed-through stream needs at `t` (`None`: nothing claimed;
    /// the program's encoder is elastic as usual). It rises at least the claim notice before
    /// an access unit that needs it may enter the multiplexer and falls when the last one
    /// that needed it has been delivered in the multiplexer's model; it never exceeds the
    /// ceiling.
    pub fn claim_at(&self, t: Ticks27) -> Option<RateClaim> {
        self.claims.at(t)
    }

    /// Every claim not yet over.
    pub fn claims(&self) -> Vec<ClaimInterval> {
        self.claims.list()
    }

    /// The map of the current run (input time to output time), for the audio gates.
    pub fn map(&self) -> Option<InputMap> {
        self.run.as_ref().and_then(|r| r.map)
    }

    /// Anchors the next run on this map instead of on the arrival time plus the latency
    /// (`None`: arrival). The anchor is the map's time of the run's first picture, on the
    /// nearest frame of the grid.
    pub fn set_map(&mut self, map: Option<InputMap>) {
        self.map = map;
    }

    /// Holds passthrough off for a reason of the server's (`None`: no longer): the program's
    /// source is not its live input, a switch could not be carried out in time, and so on.
    /// A passing stream ends after what has been released, as at a refused group (the tail
    /// with the end of sequence, then [`SwitchPlan::ToEncoder`]), and an event says why. The
    /// run goes on in the shadow and the hysteresis keeps counting, since the stream itself
    /// is compliant: once the block is lifted the stream passes again at its next closed
    /// group. A block is said when it ends passthrough, or once when it is what keeps a
    /// compliant stream off; a block of a stream not yet compliant is not news (the status
    /// shows it).
    pub fn set_block(&mut self, now: Ticks27, reason: Option<Reason>) {
        let Some(r) = reason else {
            if let Some(b) = self.block.take() {
                self.ctl.unblock(&b.rule);
            }
            return;
        };
        if let Some(old) = self.block.take().filter(|b| b.rule != r.rule) {
            self.ctl.unblock(&old.rule);
        }
        self.block = Some(r.clone());
        if self.run.as_ref().is_some_and(|x| x.passing) {
            self.leave(now);
        }
        if let Some(ev) = self.ctl.block(now, r) {
            self.out.push_back(VideoOutput::Event(ev));
        }
    }

    /// Whether passthrough is held off ([`VideoGate::set_block`]).
    pub fn blocked(&self) -> bool {
        self.block.is_some()
    }

    /// The program's timeline moved (the map the server gives with [`VideoGate::set_map`]):
    /// the run ends as at a slip (a passing stream leaves after what has been released, and
    /// passes again after the short resume time) and the next one anchors on the map.
    pub fn reanchor(&mut self, now: Ticks27, reason: Reason) {
        let Some(run) = self.run.as_ref() else {
            return;
        };
        if run.passing {
            self.leave(now);
            let ev = self.ctl.leave(now, reason, Cause::Slip);
            self.out.push_back(VideoOutput::Event(ev));
        } else {
            self.ctl.restart_count();
        }
        self.run = None;
    }

    /// A new input session, or new streams within one (`InputEvent::Streams`): `info` is the
    /// video stream the program takes.
    pub fn start(&mut self, now: Ticks27, info: &StreamInfo) {
        if self.session.is_some() {
            self.close_session(now, Rule::StreamChanged, Cause::StreamChanged);
        }
        let mut reasons = Vec::new();
        let want = match self.target.codec {
            VideoCodec::Mpeg2 => CodecId::Mpeg2Video,
            VideoCodec::H264 => CodecId::H264,
        };
        if info.codec != want {
            reasons.push(Reason::gate(
                Rule::Codec,
                format!("{:?}", info.codec),
                format!("{want:?}"),
            ));
        }
        if self.target.sidecar_captions {
            reasons.push(Reason::gate(
                Rule::CaptionsSidecar,
                "the program inserts captions from a sidecar file",
                "no sidecar captions",
            ));
        }
        let front = match self.target.codec {
            VideoCodec::Mpeg2 => Ok(Front::M2v {
                split: m2v::Splitter::new(self.cfg.max_group_bytes),
                packets: VecDeque::new(),
                pushed: 0,
                cut: 0,
                progressive: None,
            }),
            VideoCodec::H264 => h264::Front::new(&info.extradata).map(|f| Front::H264(Box::new(f))),
        };
        let front = match front {
            Ok(f) => f,
            Err(e) => {
                reasons.push(Reason::gate(
                    Rule::Framing,
                    e,
                    "a valid AVCDecoderConfigurationRecord",
                ));
                Front::M2v {
                    split: m2v::Splitter::new(16),
                    packets: VecDeque::new(),
                    pushed: 0,
                    cut: 0,
                    progressive: None,
                }
            }
        };
        let eligible = reasons.is_empty();
        if eligible {
            if let Some(ev) = self.ctl.eligible(now) {
                self.out.push_back(VideoOutput::Event(ev));
            }
        } else if let Some(ev) = self.ctl.ineligible(now, reasons) {
            self.out.push_back(VideoOutput::Event(ev));
        }
        self.session = Some(Session {
            stream: info.index,
            time_base: info.time_base,
            front,
            group: None,
            eligible,
            format: None,
        });
    }

    /// One packet of the video stream, with its arrival time and whether input was lost just
    /// before it (a continuity gap, `tb_tsin::TsEvent::after_loss`). Packets of other streams
    /// are ignored.
    pub fn push(&mut self, now: Ticks27, packet: &Packet, arrival: Ticks27, after_loss: bool) {
        let Some(s) = self.session.as_mut() else {
            return;
        };
        if packet.stream != s.stream {
            return;
        }
        if !s.eligible {
            self.out.push_back(VideoOutput::Decode(vec![DecodeAu {
                packet: packet.clone(),
                arrival,
                held_back: false,
            }]));
            return;
        }
        let meta = Meta {
            arrival,
            pts: packet.pts,
            dts: packet.dts,
        };
        if after_loss {
            if let Some(g) = s.group.as_mut() {
                g.loss = true;
            }
            match &mut s.front {
                Front::M2v { split, .. } => split.reset(),
                Front::H264(f) => f.reset(),
            }
        }
        let aus = Self::front_push(s, &packet.data, meta);
        let errors = match &mut s.front {
            Front::H264(f) => f.take_errors(),
            Front::M2v { .. } => Vec::new(),
        };
        for au in aus {
            self.on_au(now, au);
        }
        if let Some(e) = errors.into_iter().next()
            && let Some(g) = self.session.as_mut().and_then(|s| s.group.as_mut())
        {
            g.framing.get_or_insert(e);
        }
        self.tick(now);
    }

    /// Time passes: a group that is not complete by its release deadline is refused, and
    /// claims that are over are dropped.
    pub fn tick(&mut self, now: Ticks27) {
        self.claims.prune(now);
        let Some(run) = self.run.as_ref() else {
            return;
        };
        if !run.passing {
            return;
        }
        let deadline = run.next_dts - run.d - self.cfg.claim_notice.0;
        let late = self
            .session
            .as_ref()
            .and_then(|s| s.group.as_ref())
            .is_some_and(|g| !g.failed && now.0 > deadline);
        if late {
            let reason = Reason::gate(
                Rule::Incomplete,
                format!("not complete at {}", ms(now.0)),
                format!("complete by {} (DTS − D − notice)", ms(deadline)),
            );
            self.fail_in_progress(now, vec![reason]);
        }
    }

    /// The input ended (`InputEvent::End`).
    pub fn end(&mut self, now: Ticks27) {
        if self.session.is_some() {
            self.close_session(now, Rule::InputEnded, Cause::InputEnded);
        }
    }

    // ------------------------------------------------------------------------------ input

    fn front_push(s: &mut Session, data: &[u8], meta: Meta) -> Vec<NewAu> {
        let mut out = Vec::new();
        match &mut s.front {
            Front::M2v {
                split,
                packets,
                pushed,
                cut,
                progressive,
            } => {
                packets.push_back((*pushed, meta));
                *pushed = pushed.saturating_add(data.len() as u64);
                for c in split.push(data) {
                    let start = cut.saturating_add(split.dropped);
                    *cut = cut.saturating_add(c.bytes.len() as u64);
                    while packets.len() > 1 && packets.get(1).is_some_and(|p| p.0 <= start) {
                        packets.pop_front();
                    }
                    let Some(m) = packets.front().map(|p| p.1.clone()) else {
                        continue;
                    };
                    let info = m2v::parse(&c.bytes);
                    let rap = info.seq.is_some() && !c.oversize;
                    let mut info = info;
                    info.truncated |= c.oversize;
                    if let Some(s) = info.seq {
                        *progressive = Some(s.progressive);
                    }
                    info.progressive = *progressive;
                    out.push((c.bytes.clone(), c.bytes, m, Facts::M2v(info), rap));
                }
            }
            Front::H264(f) => {
                for a in f.push(data, meta) {
                    let rap = a.out.is_random_access_candidate();
                    out.push((a.bytes, a.orig, a.meta, Facts::H264(Box::new(a.out)), rap));
                }
            }
        }
        out
    }

    fn on_au(&mut self, now: Ticks27, (bytes, orig, meta, facts, rap): NewAu) {
        let index = self.next_au;
        self.next_au += 1;
        let mut meta = meta;
        let key = (meta.arrival.0, meta.pts, meta.dts);
        if self.last_meta == Some(key) {
            meta.pts = None;
            meta.dts = None;
        } else {
            self.last_meta = Some(key);
        }
        let feed_now =
            self.cfg.decoder_feed == DecoderFeed::Always || self.ctl.mode() != Mode::Passing;
        let mut held = Held {
            index,
            bytes,
            orig,
            meta,
            rap,
            decoded: false,
            facts,
        };
        if rap {
            let complete_at = held.meta.arrival;
            if let Some(g) = self.session.as_mut().and_then(|s| s.group.take()) {
                self.close_group(now, g, complete_at);
            }
            if !self.format_at_rap(now, &held) {
                // another format: the decoder's, not held, not judged
                if !held.decoded {
                    self.decode(&mut held);
                }
                return;
            }
            // the mode may have changed: route this one by the new mode
            let feed_now =
                self.cfg.decoder_feed == DecoderFeed::Always || self.ctl.mode() != Mode::Passing;
            if feed_now {
                self.decode(&mut held);
            }
            let fields = self.fields_of(&held);
            let g = Group {
                index: self.next_group,
                bytes: held.bytes.len(),
                fields,
                aus: vec![held],
                loss: false,
                framing: None,
                failed: false,
            };
            self.next_group += 1;
            if let Some(s) = self.session.as_mut() {
                s.group = Some(g);
            }
            self.check_in_progress(now);
            return;
        }
        if feed_now {
            self.decode(&mut held);
        }
        let fields = self.fields_of(&held);
        let Some(g) = self.session.as_mut().and_then(|s| s.group.as_mut()) else {
            // before the first random access point: the decoder's alone
            if !held.decoded {
                self.decode(&mut held);
            }
            return;
        };
        if g.failed {
            if !held.decoded {
                self.decode(&mut held);
            }
            return;
        }
        g.bytes = g.bytes.saturating_add(held.bytes.len());
        g.fields = g.fields.saturating_add(fields);
        g.aus.push(held);
        self.check_in_progress(now);
    }

    fn fields_of(&self, h: &Held) -> i64 {
        match &h.facts {
            Facts::M2v(i) => {
                let prog = self
                    .run
                    .as_ref()
                    .and_then(|r| match &r.clock {
                        Clock::M2v { seq, .. } => Some(seq.progressive),
                        Clock::H264 { .. } => None,
                    })
                    .or(i.progressive)
                    .unwrap_or(true);
                i.pic.map_or(0, |p| m2v::fields(&p, prog))
            }
            Facts::H264(a) => i64::from(a.duration_fields()),
        }
    }

    /// Limits that refuse a group before it is complete: size, access units, duration.
    fn check_in_progress(&mut self, now: Ticks27) {
        let Some(g) = self.session.as_ref().and_then(|s| s.group.as_ref()) else {
            return;
        };
        let mut reasons = Vec::new();
        let at = At {
            group: Some(g.index),
            au: g.aus.last().map(|a| a.index),
        };
        if g.bytes > self.cfg.max_group_bytes || g.aus.len() > self.cfg.max_group_aus {
            reasons.push(
                Reason::gate(
                    Rule::HoldLimit,
                    format!("{} bytes in {} access units", g.bytes, g.aus.len()),
                    format!(
                        "at most {} bytes and {} access units",
                        self.cfg.max_group_bytes, self.cfg.max_group_aus
                    ),
                )
                .at(at),
            );
        }
        let dur = g.fields.saturating_mul(self.field);
        if dur > self.target.max_group.0 {
            reasons.push(
                Reason::gate(
                    Rule::GroupDuration,
                    format!("more than {}", ms(dur)),
                    format!("at most {}", ms(self.target.max_group.0)),
                )
                .at(at),
            );
        }
        if !reasons.is_empty() {
            self.fail_in_progress(now, reasons);
        }
    }

    fn decode(&mut self, h: &mut Held) {
        if h.decoded {
            return;
        }
        h.decoded = true;
        let Some(s) = self.session.as_ref() else {
            return;
        };
        self.out.push_back(VideoOutput::Decode(vec![DecodeAu {
            packet: Packet {
                stream: s.stream,
                pts: h.meta.pts,
                dts: h.meta.dts,
                duration: None,
                keyframe: h.rap,
                data: h.orig.clone(),
            },
            arrival: h.meta.arrival,
            held_back: false,
        }]));
    }

    fn decode_group(&mut self, g: &mut Group) {
        let Some(s) = self.session.as_ref() else {
            return;
        };
        let mut v = Vec::new();
        for h in g.aus.iter_mut().filter(|h| !h.decoded) {
            h.decoded = true;
            v.push(DecodeAu {
                packet: Packet {
                    stream: s.stream,
                    pts: h.meta.pts,
                    dts: h.meta.dts,
                    duration: None,
                    keyframe: h.rap,
                    data: std::mem::take(&mut h.orig),
                },
                arrival: h.meta.arrival,
                held_back: true,
            });
        }
        if !v.is_empty() {
            self.out.push_back(VideoOutput::Decode(v));
        }
    }

    /// The group in progress is refused before it is complete.
    fn fail_in_progress(&mut self, now: Ticks27, reasons: Vec<Reason>) {
        let Some(mut g) = self.session.as_mut().and_then(|s| s.group.take()) else {
            return;
        };
        self.ctl.stats.units_seen += 1;
        self.refuse(now, &mut g, reasons);
        g.failed = true;
        g.aus.clear();
        g.bytes = 0;
        if let Some(s) = self.session.as_mut() {
            s.group = Some(g);
        }
    }

    fn close_session(&mut self, now: Ticks27, rule: Rule, cause: Cause) {
        let Some(mut s) = self.session.take() else {
            return;
        };
        let rest = match &mut s.front {
            Front::M2v {
                split,
                packets,
                progressive,
                ..
            } => split
                .finish()
                .and_then(|c| {
                    let m = packets.back().map(|p| p.1.clone())?;
                    let mut info = m2v::parse(&c.bytes);
                    info.progressive = info.seq.map(|s| s.progressive).or(*progressive);
                    Some((c.bytes.clone(), c.bytes, m, Facts::M2v(info), false))
                })
                .into_iter()
                .collect::<Vec<_>>(),
            Front::H264(f) => f
                .finish()
                .into_iter()
                .map(|a| (a.bytes, a.orig, a.meta, Facts::H264(Box::new(a.out)), false))
                .collect(),
        };
        self.session = Some(s);
        for au in rest {
            self.on_au(now, au);
        }
        let reason = Reason::gate(
            rule,
            crate::rules::session_end_text(rule),
            "the input continues",
        );
        let group = self.session.as_mut().and_then(|s| s.group.take());
        match group {
            Some(mut g) if !g.failed => self.refuse_with(now, &mut g, vec![reason], cause),
            _ => {
                if self.run.as_ref().is_some_and(|r| r.passing) {
                    self.leave(now);
                    let ev = self.ctl.leave(now, reason, cause);
                    self.out.push_back(VideoOutput::Event(ev));
                } else if let Some(ev) = self.ctl.refused(now, vec![reason], cause) {
                    self.out.push_back(VideoOutput::Event(ev));
                }
                self.run = None;
            }
        }
        self.session = None;
    }

    // ------------------------------------------------------------------------------ groups

    fn refuse(&mut self, now: Ticks27, g: &mut Group, reasons: Vec<Reason>) {
        self.refuse_with(now, g, reasons, Cause::Refused);
    }

    fn refuse_with(&mut self, now: Ticks27, g: &mut Group, reasons: Vec<Reason>, cause: Cause) {
        if self.run.as_ref().is_some_and(|r| r.passing) {
            self.leave(now);
        }
        self.run = None;
        if let Some(ev) = self.ctl.refused(now, reasons, cause) {
            self.out.push_back(VideoOutput::Event(ev));
        }
        self.decode_group(g);
    }

    /// Passthrough ends after what has been released: the tail goes out with the end of
    /// sequence, and the encoder is told where it may start. The decoder is given the last
    /// released group if it has not had it.
    fn leave(&mut self, now: Ticks27) {
        let Some(run) = self.run.as_mut() else {
            return;
        };
        let again = std::mem::take(&mut self.last_released);
        if !again.is_empty() {
            self.out.push_back(VideoOutput::Decode(again));
        }
        run.passing = false;
        let pts_end = run.pts_end;
        let last_rap = run.last_rap;
        if let Some(mut t) = self.tail.take() {
            let end: &[u8] = match self.target.codec {
                VideoCodec::Mpeg2 => &[0, 0, 1, m2v::SEQUENCE_END],
                VideoCodec::H264 => &h264::END_OF_SEQUENCE,
            };
            // the input's own end of sequence, before any zero stuffing (H.262 §5.2.3), is
            // kept: a second one would follow it with no sequence header (§6.2.2)
            let body = t.au.data.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
            if !t.au.data.get(..body).is_some_and(|d| d.ends_with(end)) {
                t.au.data.extend_from_slice(end);
            }
            t.au.ends_stream = true;
            let last_dts = t.au.dts.0;
            self.out.push_back(VideoOutput::Release(vec![t.au]));
            self.ctl.released(1);
            let earliest = (last_dts + self.target.encoder_buffer_delay.0 + 3 * self.period)
                .max(now.0 + self.cfg.encoder_lead.0);
            let first = self.grid_up(earliest);
            self.encoder_from = Some(first);
            self.out
                .push_back(VideoOutput::Switch(SwitchPlan::ToEncoder {
                    passthrough_last_dts: Ticks27(last_dts),
                    passthrough_end: Ticks27(t.pts_end.max(pts_end)),
                    passthrough_last_rap: Ticks27(last_rap),
                    encoder_first_pts: Ticks27(first),
                }));
        }
    }

    fn grid_up(&self, t: i64) -> i64 {
        let o = self.target.origin.0;
        let k = (i128::from(t) - i128::from(o)).div_euclid(i128::from(self.period));
        let mut g = i128::from(o) + k * i128::from(self.period);
        if g < i128::from(t) {
            g += i128::from(self.period);
        }
        i64::try_from(g).unwrap_or(i64::MAX)
    }

    fn grid_down(&self, t: i64) -> i64 {
        let o = self.target.origin.0;
        let k = (i128::from(t) - i128::from(o)).div_euclid(i128::from(self.period));
        i64::try_from(i128::from(o) + k * i128::from(self.period)).unwrap_or(i64::MIN)
    }

    fn grid_near(&self, t: i64) -> i64 {
        self.grid_down(t.saturating_add(self.period / 2))
    }

    fn close_group(&mut self, now: Ticks27, mut g: Group, complete_at: Ticks27) {
        if g.failed {
            return;
        }
        self.ctl.stats.units_seen += 1;
        let gi = g.index;
        let at = |au: Option<u64>| At {
            group: Some(gi),
            au,
        };
        let mut pre = Vec::new();
        if g.loss {
            pre.push(
                Reason::gate(Rule::Loss, "input lost inside the group", "no loss").at(at(None)),
            );
        }
        if let Some(e) = g.framing.take() {
            pre.push(
                Reason::gate(
                    Rule::Framing,
                    e,
                    "NAL units that parse in the stream's framing",
                )
                .at(at(None)),
            );
        }
        let v = self.verdict(&mut g, complete_at, pre);
        let Some(v) = v else {
            // not a run start (an open group with no run): nothing to verify against
            let r = Reason::gate(
                Rule::EntryOpen,
                "the group refers to pictures before it and no run is open",
                "a closed group to start a run at",
            )
            .at(at(g.aus.first().map(|a| a.index)));
            self.refuse(now, &mut g, vec![r]);
            return;
        };
        if !v.reasons.is_empty() {
            self.refuse(now, &mut g, v.reasons);
            return;
        }
        let passing = self.run.as_ref().is_some_and(|r| r.passing);
        if passing {
            self.ctl.compliant(Ticks27(v.duration));
            self.release(&mut g, &v, None);
            self.check_slip(now, &v, true);
            return;
        }
        let enough = self.ctl.compliant(Ticks27(v.duration));
        if !self.check_slip(now, &v, false) && enough {
            self.try_enter(now, &mut g, &v);
        }
        if let Some(ev) = self.ctl.settle(now) {
            self.out.push_back(VideoOutput::Event(ev));
        }
    }

    /// True if the run was ended for its depth.
    fn check_slip(&mut self, now: Ticks27, v: &Verdict, passing: bool) -> bool {
        let Some(run) = self.run.as_mut() else {
            return false;
        };
        let slack0 = *run.slack0.get_or_insert(v.slack);
        let drift = v.slack - slack0;
        self.ctl.depth = Some((Ticks27(v.slack), Ticks27(drift)));
        let reason = if v.slack < self.cfg.min_slack.0 {
            Some(Reason::gate(
                Rule::SlipShallow,
                format!("slack {}", ms(v.slack)),
                format!("at least {}", ms(self.cfg.min_slack.0)),
            ))
        } else if drift > self.cfg.max_drift.0 {
            run.deep += 1;
            (run.deep >= self.cfg.deep_groups.max(1)).then(|| {
                Reason::gate(
                    Rule::SlipDeep,
                    format!("hold {} deeper than at the run's start", ms(drift)),
                    format!("at most {}", ms(self.cfg.max_drift.0)),
                )
            })
        } else {
            run.deep = 0;
            None
        };
        let Some(reason) = reason else {
            return false;
        };
        if passing {
            self.leave(now);
            let ev = self.ctl.leave(now, reason, Cause::Slip);
            self.out.push_back(VideoOutput::Event(ev));
        } else {
            // the shadow run re-anchors at the next closed group
            self.ctl.restart_count();
        }
        self.run = None;
        true
    }

    fn try_enter(&mut self, now: Ticks27, g: &mut Group, v: &Verdict) {
        let note = |gate: &mut Self, r: Reason| {
            // waiting: say why once, without restarting the hysteresis
            if let Some(ev) = gate.ctl.note(now, r) {
                gate.out.push_back(VideoOutput::Event(ev));
            }
        };
        if self.block.is_some() {
            if let Some(ev) = self.ctl.held_off(now) {
                self.out.push_back(VideoOutput::Event(ev));
            }
            return;
        }
        if !v.closed {
            note(
                self,
                Reason::gate(
                    Rule::EntryOpen,
                    "compliant, but the group refers to the group before it",
                    "a closed group to switch at",
                )
                .at(At {
                    group: Some(g.index),
                    au: g.aus.first().map(|a| a.index),
                }),
            );
            return;
        }
        self.ctl.unnote(&RuleId::gate(Rule::EntryOpen));
        let Some(run) = self.run.as_ref() else {
            return;
        };
        // The latest start of delivery from which the group fits the ceiling and ends within
        // a frame period of a start at DTS − D, its access units beginning by their dues
        // where the ceiling allows (`delivery::Planner::enter`): nothing of the passed stream
        // is delivered before it, and the encoder's stream is decoded by then (the switch
        // module's splice). Then its delivery from there.
        let units = self.units(g, &v.stamps);
        let ts_cap = self.ts_rate(run.es_cap);
        let link = (run.d, self.target.pcr_ms);
        let own = self.own_schedule(g, &v.stamps);
        let Some((not_before, planned)) = Planner::enter(&units, &own, link, ts_cap, self.period)
        else {
            return;
        };
        let (ts, until) = (planned.ts, planned.until);
        let last_enc = self.grid_down(not_before);
        let mut need = now.0 + self.cfg.encoder_lead.0;
        if let Some(f) = self.encoder_from {
            need = need.max(f + self.period);
        }
        if last_enc < need {
            note(
                self,
                Reason::gate(
                    Rule::SwitchLatency,
                    format!("the encoder would have to stop at {}", ms(last_enc)),
                    format!("not before {}", ms(need)),
                ),
            );
            return;
        }
        self.ctl.unnote(&RuleId::gate(Rule::SwitchLatency));
        if let Some(slack) = self.target.encoder_rap_slack {
            // the encoder's last picture is an IDR picture decoded at most `slack` before
            // `not_before`; the first passed one is decoded at the group's first DTS
            let interval = v.first_dts - not_before + slack.0;
            let limit = max_rap_interval(Ticks27(self.period)).0;
            if interval > limit {
                note(
                    self,
                    Reason::gate(
                        Rule::SwitchRapInterval,
                        format!(
                            "random access points up to {} apart (a start delay of {})",
                            ms(interval),
                            ms(v.first_dts - not_before)
                        ),
                        format!("at most {}", ms(limit)),
                    ),
                );
                return;
            }
            self.ctl.unnote(&RuleId::gate(Rule::SwitchRapInterval));
        }
        let es = self.es_rate(ts);
        let params = MuxParams {
            buffer_delay: Ticks27(run.d),
            rx_bps: run.rx,
            ts_bps: ts,
            es_bps: es,
            not_before: Ticks27(not_before),
            mpeg2: run.mpeg2,
        };
        let ev = self.ctl.enter(now);
        self.out.push_back(VideoOutput::Event(ev));
        self.out
            .push_back(VideoOutput::Switch(SwitchPlan::ToPassthrough {
                encoder_last_pts: Ticks27(last_enc),
                not_before: Ticks27(not_before),
                first_dts: Ticks27(v.first_dts),
                first_pts: Ticks27(v.first_pts),
                params,
            }));
        if let Some(r) = self.run.as_mut() {
            r.passing = true;
            r.plan = Planner::default();
            r.plan.commit(&planned);
        }
        self.release(g, v, Some((params, ts, es, until)));
    }

    /// Where each access unit of a group begins on the stream's own schedule, for a stream
    /// that codes vbv_delay (MPEG-2; `delivery::Planner::plan` plans no access unit to begin
    /// after it where the ceiling allows): the bits from picture n's start code enter the VBV
    /// from `t(n) − τ(n)` at R(n) ≤ bit_rate (H.262 Annex C.3.1), so the access unit's first
    /// byte (its sequence and GOP headers before the picture start code) `8 · h / bit_rate`
    /// before that. Measured on the plant's DVD stream (6 Mbit/s CBR, 6,308 pictures): R(n)
    /// is bit_rate to 0.2 % throughout on the pictures' own decoding times, and the VBV under
    /// that schedule holds at most 99.3 % of vbv_buffer_size, so the values are the stream's
    /// own 6 Mbit/s schedule, not the DVD's multiplex rate.
    ///
    /// `None` for the others: an H.264 stream, or MPEG-2 with vbv_delay 0xFFFF, is filled at
    /// bit_rate while its buffer has room (H.262 Annex C.3.2; H.264 Annex C), which may begin
    /// before `DTS − D`, where the multiplexer never begins; its delivery at the ceiling from
    /// `DTS − D` is the earliest there is.
    fn own_schedule(&self, g: &Group, stamps: &[(i64, i64)]) -> Vec<Option<i64>> {
        let bit_rate = self
            .run
            .as_ref()
            .and_then(|r| r.mpeg2)
            .map_or(0, |b| b.bit_rate);
        g.aus
            .iter()
            .zip(stamps)
            .map(|(a, s)| match &a.facts {
                Facts::M2v(i) => i
                    .pic
                    .filter(|p| p.vbv_delay != 0xFFFF && bit_rate > 0)
                    .and_then(|p| {
                        let head = a.bytes.windows(4).position(|w| w == [0, 0, 1, 0])?;
                        let bits = u128::from(head as u64) * 8 * HZ as u128;
                        let lead = i64::try_from(bits / u128::from(bit_rate)).ok()?;
                        Some(s.0 - i64::from(p.vbv_delay) * 300 - lead)
                    }),
                Facts::H264(_) => None,
            })
            .collect()
    }

    fn ts_rate(&self, es: u64) -> u64 {
        let (n, d) = self.target.frame_rate;
        ts_rate_for(es, u64::from(n), u64::from(d), self.target.pcr_ms)
    }

    fn es_rate(&self, ts: u64) -> u64 {
        let (n, d) = self.target.frame_rate;
        es_rate_for(ts, u64::from(n), u64::from(d), self.target.pcr_ms)
    }

    fn units(&self, g: &Group, stamps: &[(i64, i64)]) -> Vec<Unit> {
        let n = g.aus.len();
        g.aus
            .iter()
            .zip(stamps)
            .enumerate()
            .map(|(i, (a, s))| Unit {
                // the last may carry an end of sequence
                bytes: a.bytes.len() + if i + 1 == n { 4 } else { 0 },
                dts: s.0,
            })
            .collect()
    }

    /// Releases a verified group: the previous tail, then all but its last access unit; the
    /// last becomes the tail. `entry` is set for the first group of a passed-through stream.
    fn release(&mut self, g: &mut Group, v: &Verdict, entry: Option<(MuxParams, u64, u64, i64)>) {
        let Some(run) = self.run.as_ref() else {
            return;
        };
        let d = run.d;
        let (ts, es, end) = match entry {
            Some((_, ts, es, end)) => (ts, es, end),
            None => match v.rate {
                Some(r) => r,
                None => return,
            },
        };
        let mut out = Vec::new();
        if let Some(t) = self.tail.take() {
            out.push(t.au);
        }
        let n = g.aus.len();
        // (the decoder is idle while the stream passes: what it has not had of this group is
        // kept for when passthrough ends)
        if self.cfg.decoder_feed == DecoderFeed::WhenTranscoding
            && let Some(sess) = self.session.as_ref()
        {
            let stream = sess.stream;
            self.last_released = g
                .aus
                .iter_mut()
                .filter(|h| !h.decoded)
                .map(|h| DecodeAu {
                    packet: Packet {
                        stream,
                        pts: h.meta.pts,
                        dts: h.meta.dts,
                        duration: None,
                        keyframe: h.rap,
                        data: std::mem::take(&mut h.orig),
                    },
                    arrival: h.meta.arrival,
                    held_back: true,
                })
                .collect();
        }
        let mut tail = None;
        for (i, (a, s)) in g.aus.iter_mut().zip(&v.stamps).enumerate() {
            let au = ReleasedAu {
                data: std::mem::take(&mut a.bytes),
                pts: Ticks27(s.1),
                dts: Ticks27(s.0),
                keyframe: i == 0,
                reconfig: if i == 0 { entry.map(|e| e.0) } else { None },
                ends_stream: false,
                max_bps: Some(ts),
            };
            if i + 1 == n {
                tail = Some(Tail {
                    au,
                    pts_end: v.pts_end,
                });
            } else {
                out.push(au);
            }
        }
        let count = out.len() as u64;
        if !out.is_empty() {
            self.out.push_back(VideoOutput::Release(out));
        }
        self.ctl.released(count);
        self.tail = tail;
        self.claims.add(ClaimInterval {
            from: Ticks27(v.first_dts - d - self.cfg.claim_notice.0),
            until: Ticks27(end),
            rate: RateClaim {
                es_bps: es,
                ts_bps: ts,
            },
        });
        if let Some(r) = self.run.as_mut() {
            r.pts_end = r.pts_end.max(v.pts_end);
            r.last_rap = v.first_dts;
        }
    }

    // ------------------------------------------------------------------------------ verdict

    /// The coded widths of the program's format class, at its height: for MPEG-2 every
    /// width the compression format table of its rule set allows at the program's height,
    /// scan and frame rate (SCTE 43 Table 3, A/53 Part 4 Table 6.2; `tb_m2v_verify`'s own
    /// table, which also checks each row's aspect ratios: `BC-FORMAT`), with the program's own
    /// width; for H.264 the program's width and [`VideoTarget::h264_widths`]; without a table,
    /// the program's width alone.
    fn widths(&self) -> Vec<u32> {
        let t = &self.target;
        let mut w = match (
            t.codec,
            m2v::frame_rate_code(t.frame_rate.0, t.frame_rate.1),
        ) {
            (VideoCodec::Mpeg2, Some(frc)) => tb_m2v_verify::format_widths(
                t.m2v_profile,
                t.height,
                t.scan == Scan::Progressive,
                frc,
            ),
            (VideoCodec::H264, _) => t.h264_widths.clone(),
            _ => Vec::new(),
        };
        if !w.contains(&t.width) {
            w.push(t.width);
        }
        w
    }

    /// The name of the MPEG-2 format table of the program's rule set.
    fn table_name(&self) -> &'static str {
        if self.target.codec == VideoCodec::H264 {
            return "SCTE 128-1 Tables 9A-9C";
        }
        match self.target.m2v_profile {
            tb_m2v_verify::Profile::A53 => "A/53 Part 4 Table 6.2",
            tb_m2v_verify::Profile::H262 => "the program's size",
            _ => "SCTE 43 Table 3",
        }
    }

    /// Judges the format at a random access point (`held`, which starts a group): true if
    /// the stream is in the program's format (or its headers do not say, and it was). The
    /// format is judged when it changes, not group by group: a stream in another format is
    /// ineligible, said once with every mismatch (size, scan and rate together), and its
    /// groups are not held or verified until its format changes.
    fn format_at_rap(&mut self, now: Ticks27, held: &Held) -> bool {
        let Some((key, reasons)) = self.format_of(held) else {
            return self
                .session
                .as_ref()
                .and_then(|s| s.format)
                .is_none_or(|f| f.1);
        };
        let ok = reasons.is_empty();
        let Some(s) = self.session.as_mut() else {
            return ok;
        };
        if s.format.is_some_and(|f| f.0 == key) {
            return ok;
        }
        s.format = Some((key, ok));
        if ok {
            if let Some(ev) = self.ctl.eligible(now) {
                self.out.push_back(VideoOutput::Event(ev));
            }
            return true;
        }
        if self.run.as_ref().is_some_and(|r| r.passing) {
            self.leave(now);
        }
        self.run = None;
        let at = At {
            group: Some(self.next_group),
            au: Some(held.index),
        };
        let reasons = reasons.into_iter().map(|r| r.at(at)).collect();
        if let Some(ev) = self.ctl.ineligible(now, reasons) {
            self.out.push_back(VideoOutput::Event(ev));
        }
        false
    }

    /// The format of a random access point's headers and every way it is not the
    /// program's (`None`: no headers to say).
    fn format_of(&self, first: &Held) -> Option<(FormatKey, Vec<Reason>)> {
        let t = &self.target;
        let mut r = Vec::new();
        let (size, scan, rate, aspect) = match &first.facts {
            Facts::M2v(i) => match i.seq {
                Some(s) => (
                    Some((s.width, s.height)),
                    Some(if s.progressive {
                        Scan::Progressive
                    } else {
                        Scan::Interlaced
                    }),
                    s.frame_rate(),
                    DisplayAspect::of_mpeg2(s.width, s.height, s.aspect),
                ),
                None => (None, None, None, None),
            },
            Facts::H264(a) => match a.sps.as_ref() {
                Some(s) => (
                    Some(s.cropped_size()),
                    Some(if s.frame_mbs_only {
                        Scan::Progressive
                    } else {
                        Scan::Interlaced
                    }),
                    s.timing().and_then(|(n, ts)| {
                        let num = u64::from(ts);
                        let den = 2 * u64::from(n);
                        (den > 0).then(|| {
                            let g = m2v::gcd(num, den);
                            (num / g, den / g)
                        })
                    }),
                    s.vui.as_ref().and_then(|v| {
                        let (w, h) = s.cropped_size();
                        DisplayAspect::of_h264(w, h, v.aspect_ratio_idc?, v.sar)
                    }),
                ),
                None => (None, None, None, None),
            },
        };
        // no headers: not this check's business (PT-GROUP-START says it)
        let size = size?;
        let widths = self.widths();
        if size.1 != t.height || !widths.contains(&size.0) {
            let list: Vec<String> = widths.iter().map(u32::to_string).collect();
            let required = match (&first.facts, widths.len()) {
                (_, n) if n > 1 => format!(
                    "a width of {} at {} lines ({}, at the program's scan and frame rate)",
                    list.join(", "),
                    t.height,
                    self.table_name()
                ),
                _ => format!("{}×{}", t.width, t.height),
            };
            r.push(Reason::gate(
                Rule::FormatSize,
                format!("{}×{}", size.0, size.1),
                required,
            ));
        }
        if scan != Some(t.scan) {
            r.push(Reason::gate(
                Rule::FormatScan,
                scan.map_or("not signaled", scan_name),
                scan_name(t.scan),
            ));
        }
        let (n, d) = t.frame_rate;
        let g0 = m2v::gcd(u64::from(n), u64::from(d));
        let want = (u64::from(n) / g0, u64::from(d) / g0);
        if rate != Some(want) {
            r.push(Reason::gate(
                Rule::FormatRate,
                rate.map_or("not signaled".to_string(), |(a, b)| format!("{a}/{b} fps")),
                format!("{}/{} fps", want.0, want.1),
            ));
        }
        if let Some(want) = t.display_aspect
            && aspect != Some(want)
        {
            r.push(Reason::gate(
                Rule::FormatAspect,
                aspect.map_or("not signaled", DisplayAspect::name),
                want.name(),
            ));
        }
        Some(((size, scan, rate, aspect), r))
    }

    /// Stamps, verifies and models a complete group. `None`: the group cannot start a run
    /// and there is none.
    fn verdict(
        &mut self,
        g: &mut Group,
        complete_at: Ticks27,
        mut reasons: Vec<Reason>,
    ) -> Option<Verdict> {
        let gi = g.index;
        let first_au = g.aus.first().map(|a| a.index);
        let at = |au: Option<u64>| At {
            group: Some(gi),
            au,
        };
        let closed = self.is_closed(g);
        if self.run.is_none() {
            if !closed {
                return None;
            }
            match self.start_run(g) {
                Ok(()) => {}
                Err(r) => {
                    reasons.push(r.at(at(first_au)));
                    return Some(self.empty_verdict(reasons, closed));
                }
            }
        }
        let field = self.field;
        // stamps
        let stamps = match self.stamp(g) {
            Ok(s) => s,
            Err(r) => {
                reasons.push(r.at(at(first_au)));
                // the verifier still says what is wrong in the pictures, on times one frame
                // apart (the run ends here, so its timing state does not matter)
                let start = self.run.as_ref().map_or(0, |r| r.next_dts);
                let rough: Vec<(i64, i64)> = (0..g.aus.len() as i64)
                    .map(|i| (start + i * 2 * field, start + (i + 4) * 2 * field))
                    .collect();
                reasons.extend(self.codec_reasons(g, &rough).into_iter().map(|r| {
                    let a = r.at;
                    r.at(At {
                        group: Some(gi),
                        au: a.au.or(first_au),
                    })
                }));
                return Some(self.empty_verdict(reasons, closed));
            }
        };
        // codec rules and the verifier
        reasons.extend(self.codec_reasons(g, &stamps).into_iter().map(|r| {
            let a = r.at;
            r.at(At {
                group: Some(gi),
                au: a.au.or(first_au),
            })
        }));
        // input timestamps against the pictures
        reasons.extend(self.timestamp_reasons(g, &stamps).into_iter().map(|r| {
            let a = r.at.au;
            r.at(at(a))
        }));
        let Some(run) = self.run.as_ref() else {
            return Some(self.empty_verdict(reasons, closed));
        };
        let first_dts = stamps.first().map_or(run.next_dts, |s| s.0);
        let first_pts = stamps.iter().map(|s| s.1).min().unwrap_or(first_dts);
        let pts_end = g
            .aus
            .iter()
            .zip(&stamps)
            .map(|(a, s)| s.1 + self.fields_of(a) * field)
            .max()
            .unwrap_or(first_pts);
        // the delivery model (`delivery::Planner`)
        let units = self.units(g, &stamps);
        let d = run.d;
        let ts_cap = self.ts_rate(run.es_cap);
        let pcr_ms = self.target.pcr_ms;
        let own = self.own_schedule(g, &stamps);
        let rate = match run
            .plan
            .plan(&units, &own, (d, pcr_ms), ts_cap, self.period)
        {
            Ok(p) => Some((p.ts, self.es_rate(p.ts), p)),
            Err(need) => {
                let need_es = need.map(|t| self.es_rate(t));
                let observed = need_es.map_or("more than 4 Gbit/s".to_string(), mbps);
                let stream_binds = run.stream_bps < self.target.max_bps
                    && need_es.is_none_or(|n| n > run.stream_bps);
                let ceiling_binds = need_es.is_none_or(|n| n > self.target.max_bps);
                if ceiling_binds || !stream_binds {
                    reasons.push(
                        Reason::gate(
                            Rule::RateCeiling,
                            format!("{observed} (D {})", ms(d)),
                            format!("at most {}", mbps(self.target.max_bps)),
                        )
                        .at(at(first_au)),
                    );
                } else {
                    reasons.push(
                        Reason::gate(
                            Rule::RateStream,
                            format!("{observed} (D {})", ms(d)),
                            format!("at most the stream's {}", mbps(run.stream_bps)),
                        )
                        .at(at(first_au)),
                    );
                }
                None
            }
        };
        let deadline = first_dts - d - self.cfg.claim_notice.0;
        let slack = deadline - complete_at.0;
        if slack < 0 {
            reasons.push(
                Reason::gate(
                    Rule::Late,
                    format!("complete {} after its release deadline", ms(-slack)),
                    "complete by DTS − D − notice",
                )
                .at(at(first_au)),
            );
        }
        let duration = g.fields.saturating_mul(field);
        if let Some(r) = self.run.as_mut()
            && let Some((_, _, p)) = &rate
        {
            r.plan.commit(p);
        }
        let rate = rate.map(|(ts, es, p)| (ts, es, p.until));
        Some(Verdict {
            reasons,
            stamps,
            first_dts,
            first_pts,
            closed,
            rate,
            slack,
            duration,
            pts_end,
        })
    }

    fn empty_verdict(&self, reasons: Vec<Reason>, closed: bool) -> Verdict {
        Verdict {
            reasons,
            stamps: Vec::new(),
            first_dts: 0,
            first_pts: 0,
            closed,
            rate: None,
            slack: 0,
            duration: 0,
            pts_end: 0,
        }
    }

    /// No picture of the group is presented before its first (an I or IDR picture), and it
    /// does not depend on the group before it (H.262 §6.3.8; H.264 §8.2.1, §D.2.8).
    fn is_closed(&self, g: &Group) -> bool {
        let Some(first) = g.aus.first() else {
            return false;
        };
        match &first.facts {
            Facts::M2v(i) => {
                let Some(p) = i.pic else { return false };
                if p.ptype != m2v::I {
                    return false;
                }
                let closed_flag = i.gop.is_some_and(|(c, _)| c);
                let leading = g.aus.iter().skip(1).any(|a| match &a.facts {
                    Facts::M2v(x) => x.pic.is_some_and(|q| q.tr < p.tr) && x.seq.is_none(),
                    Facts::H264(_) => false,
                });
                closed_flag || !leading
            }
            Facts::H264(a) => {
                if a.is_idr() {
                    return true;
                }
                let exact = a
                    .sei
                    .recovery_point
                    .is_some_and(|r| r.recovery_frame_cnt == 0 && r.exact_match && !r.broken_link);
                if !exact || !a.is_intra() {
                    return false;
                }
                let keys: Vec<OrderKey> = g
                    .aus
                    .iter()
                    .filter_map(|h| match &h.facts {
                        Facts::H264(x) => OrderKey::of(x),
                        Facts::M2v(_) => None,
                    })
                    .collect();
                let order = order_run(&keys);
                order.output_position.first() == Some(&0)
            }
        }
    }

    /// Opens a run at this (closed) group: the stream's parameters, the delay, the anchor.
    fn start_run(&mut self, g: &Group) -> Result<(), Reason> {
        let first = g
            .aus
            .first()
            .ok_or_else(|| Reason::gate(Rule::GroupStart, "empty group", "a picture"))?;
        let ft = self.field;
        let max_d = self.target.max_buffer_delay.0;
        match &first.facts {
            Facts::M2v(i) => {
                let seq = i.seq.ok_or_else(|| {
                    Reason::gate(Rule::GroupStart, "no sequence header", "a sequence header")
                })?;
                if !seq.has_ext {
                    return Err(Reason::gate(
                        Rule::GroupStart,
                        "an MPEG-1 sequence (no sequence_extension)",
                        "MPEG-2 video",
                    ));
                }
                let es_cap = self.target.max_bps.min(seq.bit_rate);
                if es_cap == 0 || seq.vbv_bits == 0 {
                    return Err(Reason::gate(
                        Rule::BufferDelay,
                        format!(
                            "bit_rate {} and vbv_buffer_size {} bits",
                            seq.bit_rate, seq.vbv_bits
                        ),
                        "both positive",
                    ));
                }
                // D = B / R, within H.222.0 §2.4.2.6's second and the configured limit
                let d = i64::try_from(u128::from(seq.vbv_bits) * HZ as u128 / u128::from(es_cap))
                    .unwrap_or(i64::MAX)
                    .min(HZ)
                    .min(max_d);
                // a trial stamp for the delay
                let mut clock = m2v::Clock::new(seq.progressive, seq.low_delay);
                let pics = m2v_pics(g);
                let rel = clock.stamp(&pics).map_err(|e| m2v_clock_reason(&e))?;
                let delay = clock.delay.unwrap_or(0);
                let first_display_in =
                    self.first_display_input(g, &rel.iter().map(|s| s.pts).collect::<Vec<_>>());
                let anchor = self.anchor(first.meta.arrival.0 + delay * ft, first_display_in);
                let base = anchor - delay * ft;
                let verifier = StreamVerifier::new(&M2vOptions {
                    profile: self.target.m2v_profile,
                    ..M2vOptions::default()
                });
                self.run = Some(Run {
                    clock: Clock::M2v {
                        clock: m2v::Clock::new(seq.progressive, seq.low_delay),
                        verifier: Box::new(verifier),
                        seq,
                        pictures: 0,
                        vbv_prev: None,
                        last_field_top: None,
                        ended: false,
                    },
                    base,
                    next_dts: base,
                    d,
                    es_cap,
                    stream_bps: seq.bit_rate,
                    // H.222.0 §2.4.2.3: Rx = 1.2 × Rmax of the stream's own profile and
                    // level (a passed 720×480 stream at Main level on a program whose
                    // encoder is at another level keeps its own T-STD)
                    rx: m2v::rmax(seq.profile_level)
                        .map_or(self.target.rx_bps, |r| r.saturating_mul(6) / 5),
                    mpeg2: Some(Mpeg2Buffers {
                        profile_and_level: seq.profile_level,
                        vbv_bits: seq.vbv_bits,
                        bit_rate: seq.bit_rate,
                    }),
                    plan: Planner::default(),
                    slack0: None,
                    deep: 0,
                    last_pts: None,
                    pts_end: anchor,
                    last_rap: base,
                    map: first_display_in.map(|i| InputMap {
                        input: i,
                        output: Ticks27(anchor),
                    }),
                    passing: false,
                });
            }
            Facts::H264(a) => {
                let sps = a.sps.as_ref().ok_or_else(|| {
                    Reason::gate(
                        Rule::GroupStart,
                        "no active SPS",
                        "an SPS at the random access point",
                    )
                })?;
                let sched = sps
                    .nal_hrd()
                    .or(sps.vcl_hrd())
                    .and_then(|h| h.schedules.first())
                    .map(|s| (s.bit_rate, s.cpb_size));
                let (stream_bps, cpb) = match sched {
                    Some(v) => v,
                    None => {
                        // H.222.0 §2.14.3.1: the level's limits (NAL: MaxBR and MaxCPB in
                        // units of cpbBrNalFactor)
                        let cs3 = sps.constraint_set(3);
                        let lim =
                            tb_h264::levels::level_limits(sps.profile_idc, sps.level_idc, cs3);
                        let (_, nal) = tb_h264::levels::cpb_br_factors(sps.profile_idc);
                        match lim {
                            Some(l) => (l.max_br * nal, l.max_cpb * nal),
                            None => (0, 0),
                        }
                    }
                };
                let es_cap = self.target.max_bps.min(stream_bps);
                if es_cap == 0 || cpb == 0 {
                    return Err(Reason::gate(
                        Rule::BufferDelay,
                        format!("BitRate {stream_bps} and CpbSize {cpb}"),
                        "both positive",
                    ));
                }
                let d = i64::try_from(u128::from(cpb) * HZ as u128 / u128::from(es_cap))
                    .unwrap_or(i64::MAX)
                    .min(max_d);
                let keys = h264_keys(g)?;
                let mut trial = PictureClock::new(ft, 0, 0);
                let delay_fields = match trial.stamp_run(&keys) {
                    Ok(_) => 0,
                    Err(OrderError::PresentedBeforeDecoded { needed, .. }) => {
                        u32::try_from(needed.div_euclid(ft) + i64::from(needed % ft != 0))
                            .unwrap_or(u32::MAX)
                    }
                    Err(e) => {
                        return Err(Reason::gate(
                            Rule::Order,
                            e.to_string(),
                            "picture order that can be stamped",
                        ));
                    }
                };
                let delay = i64::from(delay_fields) * ft;
                let mut trial = PictureClock::new(ft, delay_fields, 0);
                let rel = trial.stamp_run(&keys).map_err(|e| {
                    Reason::gate(
                        Rule::Order,
                        e.to_string(),
                        "picture order that can be stamped",
                    )
                })?;
                let pts_rel: Vec<i64> = rel.iter().map(|s| s.pts).collect();
                let first_display_in = self.first_display_input(g, &pts_rel);
                let anchor = self.anchor(first.meta.arrival.0 + delay, first_display_in);
                let start_dts = anchor - delay;
                let rx = stream_bps.saturating_mul(6) / 5;
                let verifier = H264Verifier::new(H264Config {
                    field_ticks: Some(ft),
                    ..H264Config::default()
                });
                let sps_bytes = a
                    .nals
                    .iter()
                    .find(|n| n.nal_type() == tb_h264::nal::NalType::SPS)
                    .map(|n| n.bytes.clone())
                    .unwrap_or_default();
                self.run = Some(Run {
                    clock: Clock::H264 {
                        clock: PictureClock::new(ft, delay_fields, start_dts),
                        verifier: Box::new(verifier),
                        sps: sps_bytes,
                    },
                    base: start_dts,
                    next_dts: start_dts,
                    d,
                    es_cap,
                    stream_bps,
                    rx,
                    mpeg2: None,
                    plan: Planner::default(),
                    slack0: None,
                    deep: 0,
                    last_pts: None,
                    pts_end: anchor,
                    last_rap: start_dts,
                    map: first_display_in.map(|i| InputMap {
                        input: i,
                        output: Ticks27(anchor),
                    }),
                    passing: false,
                });
            }
        }
        Ok(())
    }

    /// The presentation time of a run's first picture: on the map if one is set, else the
    /// latency after `arrival_pts` (the first access unit's arrival plus the reorder delay);
    /// on the frame grid.
    fn anchor(&self, arrival_pts: i64, input: Option<i64>) -> i64 {
        match (self.map, input) {
            (Some(m), Some(i)) => self.grid_near(m.map(i).0),
            _ => self.grid_up(arrival_pts + self.cfg.latency.0),
        }
    }

    /// The input PTS (27 MHz) of the group's first picture in display order.
    fn first_display_input(&self, g: &Group, rel_pts: &[i64]) -> Option<i64> {
        let tb = self.session.as_ref()?.time_base;
        let i = rel_pts
            .iter()
            .enumerate()
            .min_by_key(|(_, p)| **p)
            .map(|(i, _)| i)?;
        g.aus
            .get(i)
            .and_then(|a| a.meta.pts)
            .map(|p| rescale(tb, p))
    }

    fn stamp(&mut self, g: &Group) -> Result<Vec<(i64, i64)>, Reason> {
        let ft = self.field;
        let Some(run) = self.run.as_mut() else {
            return Err(Reason::gate(Rule::GroupStart, "no run", "a run"));
        };
        match &mut run.clock {
            Clock::M2v { clock, .. } => {
                let pics = m2v_pics(g);
                if pics.len() != g.aus.len() {
                    return Err(Reason::gate(
                        Rule::GroupStart,
                        "an access unit without a picture header",
                        "a picture in every access unit",
                    ));
                }
                let s = clock.stamp(&pics).map_err(|e| m2v_clock_reason(&e))?;
                run.next_dts = run.base + clock.next_dts() * ft;
                Ok(s.iter()
                    .map(|x| (run.base + x.dts * ft, run.base + x.pts * ft))
                    .collect())
            }
            Clock::H264 { clock, .. } => {
                let keys = h264_keys(g)?;
                let s = clock.stamp_run(&keys).map_err(|e| match e {
                    OrderError::PresentedBeforeDecoded { .. } => Reason::gate(
                        Rule::ReorderChange,
                        e.to_string(),
                        "no more reorder delay than the run's first group",
                    ),
                    _ => Reason::gate(
                        Rule::Order,
                        e.to_string(),
                        "picture order that can be stamped",
                    ),
                })?;
                run.next_dts = clock.next_dts();
                Ok(s.iter().map(|x| (x.dts, x.pts)).collect())
            }
        }
    }

    fn codec_reasons(&mut self, g: &Group, stamps: &[(i64, i64)]) -> Vec<Reason> {
        let mut r = Vec::new();
        let Some(run) = self.run.as_mut() else {
            return r;
        };
        let profile_idc = self.target.h264_profile_idc;
        let vbv_strict = self.target.m2v_vbv_delay == crate::config::VbvDelay::Strict;
        let level_idc = self.target.h264_level_idc;
        match &mut run.clock {
            Clock::M2v {
                verifier,
                seq,
                pictures,
                vbv_prev,
                last_field_top,
                ended,
                ..
            } => {
                let first = g.aus.first();
                if std::mem::take(ended) {
                    // a new sequence: its vbv_delay values are its own (H.262 §6.3.9 and
                    // Annex C hold within a sequence)
                    *vbv_prev = None;
                    // the output fields alternate across the sequence end too, since the
                    // program's timeline goes on (H.262 §7.12 within a sequence; Annex D.14
                    // names the parity across one as a problem for decoders)
                    if let Some(last_top) = *last_field_top
                        && let Some(top) = m2v_first_field_top(g, stamps)
                        && top == last_top
                    {
                        let f = |t: bool| if t { "top" } else { "bottom" };
                        r.push(Reason::gate(
                            Rule::SequenceEnd,
                            format!(
                                "the new sequence's first field is {} after a {} field",
                                f(top),
                                f(last_top)
                            ),
                            "output fields that alternate across the sequence end",
                        ));
                    }
                }
                if let Some(Facts::M2v(i)) = first.map(|a| &a.facts) {
                    if i.pic.is_none_or(|p| p.ptype != m2v::I) {
                        r.push(Reason::gate(
                            Rule::GroupStart,
                            "the first picture is not an I picture",
                            "an I picture",
                        ));
                    }
                    if let Some(s) = i.seq
                        && s != *seq
                    {
                        r.push(Reason::gate(
                            Rule::SequenceChange,
                            format!("{s:?}"),
                            format!("{seq:?}"),
                        ));
                    }
                }
                for (k, a) in g.aus.iter().enumerate() {
                    let Facts::M2v(i) = &a.facts else { continue };
                    let at = At {
                        group: None,
                        au: Some(a.index),
                    };
                    if let (Some(p), Some(dts)) = (i.pic, stamps.get(k).map(|s| s.0))
                        && let Some(why) =
                            vbv_delay_check(p.vbv_delay, &a.bytes, dts, seq.bit_rate, vbv_prev)
                    {
                        r.push(
                            Reason::gate(
                                Rule::M2vVbvDelay,
                                why,
                                "vbv_delay values that agree with the picture sizes and \
                                 bit_rate (H.262 Annex C.3.1: 0 < R(n) <= bit_rate)",
                            )
                            .at(at),
                        );
                    }
                    if i.truncated {
                        r.push(
                            Reason::gate(
                                Rule::Framing,
                                "a header cut short or an access unit over the size limit",
                                "whole headers",
                            )
                            .at(at),
                        );
                    }
                    if let Some(p) = i.pic {
                        if p.vbv_delay != 0xFFFF && vbv_strict {
                            r.push(
                                Reason::gate(
                                    Rule::M2vVbvStrict,
                                    format!("vbv_delay {}", p.vbv_delay),
                                    "0xFFFF",
                                )
                                .at(at),
                            );
                        }
                        if p.structure != 3 {
                            r.push(
                                Reason::gate(
                                    Rule::M2vFieldPictures,
                                    format!("picture_structure {}", p.structure),
                                    "3 (frame)",
                                )
                                .at(at),
                            );
                        }
                    }
                    if i.seq_end && k + 1 != g.aus.len() {
                        r.push(
                            Reason::gate(
                                Rule::SequenceEnd,
                                "sequence_end_code inside a group",
                                "a sequence end only before a random access point",
                            )
                            .at(at),
                        );
                    }
                }
                // captions in a form receivers discard (A/53-4 §6.2.2) would be lost on air
                let mut caps = m2v::Captions::default();
                for a in &g.aus {
                    if let Facts::M2v(i) = &a.facts {
                        caps.add(i.captions);
                    }
                }
                if (caps.dvd || caps.scte20) && !caps.a53 {
                    let form = match (caps.dvd, caps.scte20) {
                        (true, true) => "DVD ('CC') and SCTE 20 caption user data",
                        (true, false) => "DVD ('CC' 0x01 0xF8) caption user data",
                        _ => "SCTE 20 caption user data",
                    };
                    r.push(Reason::gate(
                        Rule::CaptionsForm,
                        format!("{form} and no A/53 captions"),
                        "line 21 captions carried as A/53 captions ('GA94', user_data_type_code 0x03)",
                    ));
                }
                if !seq.progressive {
                    *last_field_top = m2v_last_field_top(g, stamps).or(*last_field_top);
                }
                *ended = g.aus.last().is_some_and(|a| match &a.facts {
                    Facts::M2v(i) => i.seq_end,
                    Facts::H264(_) => false,
                });
                let data: Vec<u8> = g.aus.iter().flat_map(|a| a.bytes.iter().copied()).collect();
                let report = verifier.push_group(&data);
                let before = *pictures;
                *pictures = report.pictures;
                for (rule, n) in &report.counts {
                    let info = rule.info();
                    if info.severity == M2vSeverity::S4 {
                        continue;
                    }
                    let f = report.findings.iter().find(|f| f.rule == *rule);
                    let au = f
                        .and_then(|f| f.position.picture_coded)
                        .and_then(|p| g.aus.get(p.saturating_sub(before) as usize))
                        .map(|a| a.index);
                    r.push(Reason {
                        rule: RuleId {
                            source: Source::M2v,
                            id: info.id.to_string(),
                            clause: format!(
                                "{} p.{} ({})",
                                info.clause,
                                info.page,
                                info.severity.name()
                            ),
                        },
                        observed: f.map_or_else(|| "violated".to_string(), |f| f.message.clone()),
                        required: info.statement.to_string(),
                        at: At { group: None, au },
                        last: At { group: None, au },
                        count: *n,
                    });
                }
            }
            Clock::H264 { verifier, sps, .. } => {
                if let Some(Facts::H264(a)) = g.aus.first().map(|a| &a.facts) {
                    if let Some(s) = a.sps.as_ref() {
                        if s.profile_idc != profile_idc {
                            r.push(Reason::gate(
                                Rule::H264Profile,
                                format!("profile_idc {}", s.profile_idc),
                                format!("profile_idc {profile_idc}"),
                            ));
                        }
                        if s.level_idc > level_idc {
                            r.push(Reason::gate(
                                Rule::H264Level,
                                format!("level_idc {}", s.level_idc),
                                format!("at most {level_idc}"),
                            ));
                        }
                    }
                    let now_sps = a
                        .nals
                        .iter()
                        .find(|n| n.nal_type() == tb_h264::nal::NalType::SPS)
                        .map(|n| n.bytes.clone());
                    if let Some(b) = now_sps
                        && !sps.is_empty()
                        && b != *sps
                    {
                        r.push(Reason::gate(
                            Rule::SequenceChange,
                            "a different SPS",
                            "the SPS the run started with",
                        ));
                    }
                }
                // the syntax the mux needs for its repeats (SPEC §6.6): the first access
                // unit that denies it names the reason
                let no_repeat = g.aus.iter().find_map(|a| match &a.facts {
                    Facts::H264(au) => no_repeat(au).map(|why| (why, a.index)),
                    Facts::M2v(_) => None,
                });
                if let Some((why, index)) = no_repeat {
                    r.push(
                        Reason::gate(
                            Rule::H264Repeat,
                            format!("no repeat can follow the stream: {why}"),
                            "a stream that repeats of its last picture can follow",
                        )
                        .at(At {
                            group: None,
                            au: Some(index),
                        }),
                    );
                }
                for (a, s) in g.aus.iter().zip(stamps) {
                    let Facts::H264(au) = &a.facts else { continue };
                    verifier.push(au, AuTiming { dts: s.0, pts: s.1 });
                    if au.end_of_sequence || au.end_of_stream {
                        r.push(
                            Reason::gate(
                                Rule::SequenceEnd,
                                "end of sequence or stream NAL unit",
                                "no end inside a run",
                            )
                            .at(At {
                                group: None,
                                au: Some(a.index),
                            }),
                        );
                    }
                }
                let verdict = verifier.end_group(Some(run.next_dts));
                let mut seen: Vec<tb_h264::rules::Rule> = Vec::new();
                for f in verdict.blocking() {
                    if seen.contains(&f.rule) {
                        continue;
                    }
                    seen.push(f.rule);
                    let info = f.rule.info();
                    let n = verdict.counts.get(&f.rule).copied().unwrap_or(1);
                    let au = g.aus.iter().find(|a| match &a.facts {
                        Facts::H264(x) => x.index == f.au,
                        Facts::M2v(_) => false,
                    });
                    r.push(Reason {
                        rule: RuleId {
                            source: Source::H264,
                            id: info.id.to_string(),
                            clause: info.clause.to_string(),
                        },
                        observed: f.message.clone(),
                        required: info.statement.to_string(),
                        at: At {
                            group: None,
                            au: au.map(|a| a.index),
                        },
                        last: At {
                            group: None,
                            au: au.map(|a| a.index),
                        },
                        count: n,
                    });
                }
            }
        }
        r
    }

    fn timestamp_reasons(&mut self, g: &Group, stamps: &[(i64, i64)]) -> Vec<Reason> {
        let mut r = Vec::new();
        let tb = match self.session.as_ref() {
            Some(s) => s.time_base,
            None => return r,
        };
        let tol = self.field + 27_000 * 2;
        let Some(run) = self.run.as_mut() else {
            return r;
        };
        let mut pairs: Vec<(i64, i64, u64)> = g
            .aus
            .iter()
            .zip(stamps)
            .filter_map(|(a, s)| a.meta.pts.map(|p| (rescale(tb, p), s.1, a.index)))
            .collect();
        pairs.sort_by_key(|p| p.1);
        let mut worst: Option<(i64, u64)> = None;
        let mut last = run.last_pts;
        for (inp, ours, idx) in pairs {
            if let Some((li, lo)) = last {
                let dev = inp.saturating_sub(li).saturating_sub(ours - lo);
                if dev.saturating_abs() > tol
                    && worst.is_none_or(|w| dev.saturating_abs() > w.0.saturating_abs())
                {
                    worst = Some((dev, idx));
                }
            }
            last = Some((inp, ours));
        }
        run.last_pts = last;
        if let Some((dev, idx)) = worst {
            r.push(
                Reason::gate(
                    Rule::Timestamps,
                    format!("input step differs from the pictures' by {}", ms(dev)),
                    format!("within {}", ms(tol)),
                )
                .at(At {
                    group: None,
                    au: Some(idx),
                }),
            );
        }
        r
    }
}

/// H.262 Annex C.3.1, one picture at a time: with vbv_delay coded, the bits from the end of
/// one picture start code to the end of the next enter the VBV at a constant rate R(n) between
/// a(n) = t(n) − τ(n) and a(n + 1), and 0 < R(n) ≤ bit_rate. Read in the way most favorable to
/// the stream for the 90 kHz rounding of τ (two ticks), as `tb-m2v-verify`'s whole-stream
/// check does (`VBV-DELAY-RATE`). Also: within a sequence, every vbv_delay is 0xFFFF or none
/// is (H.262 §6.3.9). `prev` is the run's last picture, updated here. Why not, if not.
fn vbv_delay_check(
    vbv_delay: u16,
    au: &[u8],
    dts: i64,
    bit_rate: u64,
    prev: &mut Option<(u16, usize, i64)>,
) -> Option<String> {
    let psc = au
        .windows(4)
        .position(|w| w == [0, 0, 1, 0])
        .map(|o| o + 4)?;
    let last = prev.replace((vbv_delay, au.len().saturating_sub(psc), dts));
    let (pv, tail, pdts) = last?;
    let coded = vbv_delay != 0xFFFF;
    if (pv != 0xFFFF) != coded {
        return Some(format!(
            "vbv_delay {pv} then {vbv_delay} in one sequence (all or none must be 0xFFFF, \
             H.262 §6.3.9)"
        ));
    }
    if !coded {
        return None;
    }
    let bits = (tail + psc) as f64 * 8.0;
    let a0 = pdts as f64 / HZ as f64 - f64::from(pv) / 90_000.0;
    let a1 = dts as f64 / HZ as f64 - f64::from(vbv_delay) / 90_000.0;
    let dt = a1 - a0;
    let slack = 2.0 / 90_000.0;
    if dt + slack <= 0.0 {
        return Some(format!(
            "vbv_delay {pv} then {vbv_delay}: the next picture start code would enter the \
             buffer {:.2} ms before this one",
            -dt * 1000.0
        ));
    }
    let r = bits / (dt + slack);
    (r > bit_rate as f64 + 400.0).then(|| {
        format!(
            "vbv_delay {pv} then {vbv_delay} imply an input rate of at least {r:.0} bit/s for \
             these {bits:.0} bits, above bit_rate {bit_rate}"
        )
    })
}

/// The picture of the group shown first (`first`) or last, by its stamp.
fn m2v_display_end(g: &Group, stamps: &[(i64, i64)], first: bool) -> Option<m2v::PicInfo> {
    let pics = g
        .aus
        .iter()
        .zip(stamps)
        .filter_map(|(a, s)| match &a.facts {
            Facts::M2v(i) => i.pic.map(|p| (s.1, p)),
            Facts::H264(_) => None,
        });
    if first {
        pics.min_by_key(|x| x.0).map(|x| x.1)
    } else {
        pics.max_by_key(|x| x.0).map(|x| x.1)
    }
}

/// Whether the first field the group outputs is the top field (H.262 §6.3.10).
fn m2v_first_field_top(g: &Group, stamps: &[(i64, i64)]) -> Option<bool> {
    m2v_display_end(g, stamps, true).map(|p| p.tff)
}

/// Whether the last field the group outputs is the top field: a frame of two fields ends on
/// the other parity than it starts, one of three (repeat_first_field) on the same.
fn m2v_last_field_top(g: &Group, stamps: &[(i64, i64)]) -> Option<bool> {
    m2v_display_end(g, stamps, false).map(|p| if p.rff { p.tff } else { !p.tff })
}

fn m2v_pics(g: &Group) -> Vec<m2v::PicInfo> {
    g.aus
        .iter()
        .filter_map(|a| match &a.facts {
            Facts::M2v(i) => i.pic,
            Facts::H264(_) => None,
        })
        .collect()
}

fn h264_keys(g: &Group) -> Result<Vec<OrderKey>, Reason> {
    g.aus
        .iter()
        .map(|a| match &a.facts {
            Facts::H264(x) => OrderKey::of(x).ok_or_else(|| {
                Reason::gate(
                    Rule::Order,
                    "a picture whose slice header does not parse",
                    "parsable pictures",
                )
                .at(At {
                    group: None,
                    au: Some(a.index),
                })
            }),
            Facts::M2v(_) => Err(Reason::gate(Rule::Order, "not H.264", "H.264")),
        })
        .collect()
}

fn m2v_clock_reason(e: &m2v::ClockError) -> Reason {
    match e {
        m2v::ClockError::DuplicateTr(tr) => Reason::gate(
            Rule::M2vTiming,
            format!("two pictures with temporal_reference {tr}"),
            "one picture per temporal_reference in a group",
        ),
        m2v::ClockError::BNotAtDecode { index, off } => Reason::gate(
            Rule::M2vTiming,
            format!("B picture {index} of the group presented {off} fields from its decoding"),
            "a B picture presented when it is decoded",
        ),
        m2v::ClockError::NeedsDelay { index, needed } => Reason::gate(
            Rule::ReorderChange,
            format!("picture {index} of the group needs a delay of {needed} fields"),
            "no more than the run's delay",
        ),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests")]
mod no_repeat_tests {
    use std::sync::Arc;

    use tb_h264::au::{AccessUnit, Assembler};
    use tb_h264::nal::{Nal, split_annex_b};
    use tb_h264::repeat::RepeatError;
    use tb_h264::sps::PocType;

    use super::no_repeat;

    /// The first access unit of the H.264 fixture (an IDR picture with its SPS and PPS).
    fn idr() -> AccessUnit {
        let data = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/sd_ibbp_hrd.264"
        ))
        .unwrap();
        let mut asm = Assembler::new();
        let mut aus = Vec::new();
        for n in split_annex_b(&data).0 {
            aus.extend(asm.push(Nal::new(n.to_vec()).unwrap()));
        }
        aus.into_iter().next().unwrap()
    }

    /// The fixture can be followed by repeats; every kind of stream the multiplexer's repeats
    /// cannot follow is named (SPEC §6.6, PT-H264-REPEAT).
    #[test]
    fn streams_with_no_repeat_are_named() {
        let a = idr();
        assert_eq!(no_repeat(&a), None);
        let with_sps = |f: &dyn Fn(&mut tb_h264::sps::Sps)| {
            let mut b = a.clone();
            let mut s = (**b.sps.as_ref().unwrap()).clone();
            f(&mut s);
            b.sps = Some(Arc::new(s));
            no_repeat(&b)
        };
        assert_eq!(
            with_sps(&|s| {
                s.poc = PocType::Type1 {
                    delta_pic_order_always_zero: true,
                    offset_for_non_ref_pic: 0,
                    offset_for_top_to_bottom_field: 0,
                    offset_for_ref_frame: vec![2],
                }
            }),
            Some(RepeatError::PocType1)
        );
        assert_eq!(with_sps(&|s| s.vui = None), Some(RepeatError::NoTiming));
        let mut b = a.clone();
        let mut p = (**b.pps.as_ref().unwrap()).clone();
        p.num_slice_groups = 2;
        b.pps = Some(Arc::new(p));
        assert_eq!(no_repeat(&b), Some(RepeatError::SliceGroups));
        let mut b = a.clone();
        if let Some(p) = b.picture.as_mut() {
            p.mmco5 = true;
        }
        assert_eq!(no_repeat(&b), Some(RepeatError::Mmco5));
    }
}
