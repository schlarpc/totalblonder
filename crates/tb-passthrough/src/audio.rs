//! The audio gate: one per audio track, for AC-3 and E-AC-3.
//!
//! Payloads are cut into syncframes by their length fields (`tb_ac3::inspect::frame_length`),
//! and the syncframes into access units: an access unit starts at an AC-3 frame or at E-AC-3
//! independent substream 0 and holds the substream frames that follow it (A/52 §E2.3.1.2,
//! §G3.3), so a 7.1 access unit is independent substream 0 with dependent substream 0 (A/53-6
//! §7.2.8.4). An access unit is known to be whole when the next one begins, or when the input
//! packet ends with it (a PES payload holds whole access units, §G3.3).
//!
//! Each access unit is checked on its own: framing, CRCs and substream order
//! (`tb_ac3::inspect::inspect_access_unit`), the broadcast rules of the program's
//! service_type (`tb_ac3::broadcast::check_access_unit`: 48 kHz, bsid, rate limits, no 1+1,
//! dialnorm not 0, E-AC-3 six blocks; on service_type 0x02 and 0x03 independent substream 0
//! alone, at most 5.1; on 0x07 up to 7.1 with a dependent substream), the track's codec, rate
//! (at most the configured rate, and constant within a run), layout and dialnorm policy, and
//! its continuity against the input's timestamps.
//!
//! Access units are each decodable alone, so they are the unit of verification: a run starts
//! at any compliant access unit and ends at the first that is not. Access unit `j` of a run is
//! presented at `anchor + j · 32 ms` on the program's audio grid (SPEC §5.2), from its count,
//! not from the input's timestamps. A released access unit is the input's bytes, whole.
//!
//! **Lip sync.** The anchor is the program's map ([`crate::ProgramMap`]: the pictures' or
//! the decoded pictures') at the run's first frame, put on the grid frame nearest the middle
//! of the lip-sync window ([`GateConfig::max_sound_lead`], [`GateConfig::max_sound_lag`]:
//! 15 ms ahead and 45 ms behind, ATSC IS-191), so a new anchor is 1 ms ahead to 31 ms behind
//! its place, plus the input's timestamp resolution (1 ms for RTMP, 11 µs for MPEG-TS).
//! Without a map the anchor is the arrival plus the latency, which keeps no sync with a
//! picture.
//!
//! Passed frames are on our exact 32 ms grid: they cannot follow a map that moves (a mapper
//! following the producer's clock moves in small steps). So a run keeps its anchor while
//! every frame is within the window of its place on the map now, and the measured offset is
//! the status's `sync`. Beyond the window the run ends: a passing track goes to the encoder at
//! the next frame and comes back after the short resume time, anchored on the map now
//! ([`Rule::AudioSync`]).

use std::collections::VecDeque;

use tb_ac3::broadcast;
use tb_ac3::config::Codec as Ac3Codec;
use tb_ac3::inspect::{self, InspectError};
use tb_media::{CodecId, Packet, Rational, StreamIndex, StreamInfo};
use tb_timeline::Ticks27;

use crate::config::{
    AudioCodec, AudioTarget, ConfigError, DecoderFeed, DescribedChannels, DescribedRate,
    DialnormPolicy, GateConfig,
};
use crate::loudness::{Judgment, Meter};
use crate::mode::{Cause, Mode, ModeControl, ModeEvent, Status};
use crate::rules::{At, Reason, Rule};
use crate::switch::AudioSwitch;
use crate::video::{DecodeAu, InputMap};

/// One syncframe on the program's audio grid: 1536 samples at 48 kHz.
pub const FRAME_TICKS: i64 = 864_000;

/// The most bytes buffered while looking for frames (a few of the largest E-AC-3 frames).
const MAX_BUFFER: usize = 4 * broadcast::EAC3_MAX_FRAME_BYTES;

/// The frames of a run's start its depth is measured over: 4 s.
const SETTLE_FRAMES: i64 = 125;

/// The largest step of the input's audio time stamps that anchors the track again rather
/// than refusing it ([`Rule::AudioStep`]): 250 ms, half the timeline mapper's jump threshold
/// (`tb_timeline::MapperConfig::reset_threshold`), well beyond what a loop of a file or a
/// splice steps by, and short of a discontinuity of the input's time line.
const MAX_STEP: i64 = 6_750_000;

/// How far a forward step may be from a whole number of frames and still be taken for frames
/// missing: 4 ms (the stamps of RTMP are whole milliseconds; a step of a frame and a bit is
/// a gap).
const WHOLE_FRAMES_SLACK: i64 = 108_000;

/// Frames in a row anchored out of the lip-sync window before the track says it waits for it:
/// 2 s (at a start the map and the pictures' placement settle within that).
const OFF_WINDOW_FRAMES: u32 = 63;

/// What the input's time stamp of an access unit says against the frame count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Continuity {
    /// Within half a frame of the count.
    Continuous,
    /// A step with nothing missing: back by any amount up to [`MAX_STEP`], or forward by up
    /// to it and not a whole number of frames.
    Step,
    /// Frames missing (forward by whole frames) or a step beyond [`MAX_STEP`].
    Gap(&'static str),
}

/// [`Continuity`] of a deviation `dev` (27 MHz ticks) of a time stamp from the frame count's.
fn continuity(dev: i64) -> Continuity {
    if dev.saturating_abs() <= FRAME_TICKS / 2 {
        return Continuity::Continuous;
    }
    if dev.saturating_abs() > MAX_STEP {
        return Continuity::Gap("a jump");
    }
    let off = dev.rem_euclid(FRAME_TICKS);
    if dev > 0 && off.min(FRAME_TICKS - off) <= WHOLE_FRAMES_SLACK {
        return Continuity::Gap("whole frames missing");
    }
    Continuity::Step
}

/// An access unit released toward the multiplexer: one syncframe, or for 7.1 E-AC-3 the
/// frames of independent substream 0 and its dependent substream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleasedFrame {
    /// The access unit, unchanged.
    pub data: Vec<u8>,
    /// Presentation time on the program's timeline.
    pub pts: Ticks27,
}

/// What an audio gate asks of the server, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum AudioOutput {
    /// A frame for the multiplexer.
    Release(ReleasedFrame),
    /// Frames for the decoder (the encoder path).
    Decode(Vec<DecodeAu>),
    /// A switch at a frame boundary.
    Switch(AudioSwitch),
    /// A change of mode or of the reasons.
    Event(ModeEvent),
}

/// A cut frame: its bytes (empty for a framing error), input time, arrival, a reason found
/// while cutting.
type CutFrame = (Vec<u8>, Option<i64>, Ticks27, Option<Reason>);

#[derive(Debug)]
struct Session {
    stream: StreamIndex,
    time_base: Rational,
    buf: Vec<u8>,
    /// Input time (27 MHz) and arrival of the frame at the start of `buf`.
    head: Option<(Option<i64>, Ticks27)>,
    /// Input was lost: the next frame is refused.
    lost: bool,
    eligible: bool,
    /// The access unit being put together: its frames so far, the input time and arrival of
    /// its first, a reason found while cutting it.
    au: Vec<u8>,
    au_head: (Option<i64>, Ticks27),
    au_pre: Option<Reason>,
}

#[derive(Debug)]
struct Run {
    anchor: i64,
    frames: i64,
    /// Input time (27 MHz) of the run's last frame and its number.
    last_in: Option<(i64, i64)>,
    bit_rate: u32,
    slack0: i64,
    deep: u32,
    passing: bool,
}

/// The audio gate of one track.
#[derive(Debug)]
pub struct AudioGate {
    target: AudioTarget,
    cfg: GateConfig,
    ctl: ModeControl,
    out: VecDeque<AudioOutput>,
    session: Option<Session>,
    run: Option<Run>,
    map: Option<InputMap>,
    next_frame: u64,
    /// The server holds passthrough off for this reason ([`AudioGate::set_block`]).
    block: Option<Reason>,
    /// The measurement of a measured dialnorm policy ([`crate::loudness`]).
    loud: Option<Meter>,
    /// Where the program's pictures are shown against their places on its map: the least and
    /// the greatest offset ([`AudioGate::set_placement`]).
    placement: (i64, i64),
    /// Frames in a row whose new anchor put them out of the lip-sync window.
    off_window: u32,
}

/// The access unit put together so far, with its input time, arrival and reason; the session
/// starts the next one empty.
fn take_au(s: &mut Session) -> CutFrame {
    let (pts, arrival) = s.au_head;
    (std::mem::take(&mut s.au), pts, arrival, s.au_pre.take())
}

fn ms(t: i64) -> String {
    format!("{:.1} ms", t as f64 / 27_000.0)
}

impl AudioGate {
    /// A gate for a track with this target. `label` names the stream in events.
    pub fn new(label: &str, target: AudioTarget, cfg: GateConfig) -> Result<Self, ConfigError> {
        cfg.check()?;
        if target.max_bps == 0 {
            return Err(ConfigError::ZeroRate);
        }
        let loud = match target.dialnorm {
            DialnormPolicy::Measured(m) if !m.valid() => return Err(ConfigError::Measure),
            DialnormPolicy::Measured(m) => Some(Meter::new(m)),
            DialnormPolicy::Exactly(_) | DialnormPolicy::Range(..) => None,
        };
        let ctl = ModeControl::new(
            label.to_string(),
            cfg.hysteresis,
            cfg.resume_after_slip,
            cfg.max_reasons,
        );
        Ok(Self {
            target,
            cfg,
            ctl,
            out: VecDeque::new(),
            session: None,
            run: None,
            map: None,
            next_frame: 0,
            block: None,
            loud,
            placement: (0, 0),
            off_window: 0,
        })
    }

    /// The next thing to do, in order.
    pub fn poll(&mut self) -> Option<AudioOutput> {
        self.out.pop_front()
    }

    /// The mode.
    pub fn mode(&self) -> Mode {
        self.ctl.mode()
    }

    /// The mode, the reasons and the counters; the measured loudness, with a measured
    /// dialnorm policy.
    pub fn status(&self) -> Status {
        let mut st = self.ctl.status();
        st.loudness = self.loud.as_ref().and_then(Meter::status);
        st
    }

    /// The track's sound as the decoder made it, at 48 kHz: `planes` in A/52 order with the
    /// LFE last (mono, stereo, 5.1 or 7.1), the first sample at input time `pts` (27 MHz, the
    /// time base the packets' time stamps are rescaled to). With a measured dialnorm policy
    /// it is measured ([`crate::loudness`]); otherwise it is not needed. Without dynamic range
    /// control applied: dialnorm states the coded content's loudness.
    pub fn measure(&mut self, pts: i64, planes: &[&[f32]]) {
        if let Some(m) = self.loud.as_mut() {
            m.push(pts, planes);
        }
    }

    /// The program's map now ([`crate::ProgramMap`]): the next run anchors on it, and a
    /// run's frames are kept within the lip-sync window of it.
    pub fn set_map(&mut self, map: Option<InputMap>) {
        self.map = map;
    }

    /// Where the program's pictures are shown against their places on its map now: from `lo`
    /// to `hi` after it (negative: before). Passed pictures are on the map exactly (0, 0); the
    /// encoder's are shown at the output's ticks, up to most of a tick from their times
    /// (`tb_timeline::FrameClock::placed`, over a cadence for an input at another rate). The
    /// lip-sync window holds the sound against the pictures where they are shown: an anchor
    /// puts the middle of that range in the middle of the window, and a frame is in the window
    /// when the whole range is. Default (0, 0).
    pub fn set_placement(&mut self, lo: Ticks27, hi: Ticks27) {
        self.placement = (lo.0.min(hi.0), lo.0.max(hi.0));
    }

    /// Whether a run is going on (anchored on a map or on its arrival).
    pub fn running(&self) -> bool {
        self.run.is_some()
    }

    /// Holds passthrough off for a reason of the server's (`None`: no longer). A passing
    /// track goes back to the encoder at the next frame ([`AudioSwitch::ToEncoder`]); the
    /// run goes on and the hysteresis keeps counting. A block is said when it ends
    /// passthrough, or once when it is what keeps a compliant track off; a block of a track
    /// not yet compliant is not news (the status shows it).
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
        let passing = self.run.as_ref().is_some_and(|x| x.passing);
        if passing && let Some(run) = self.run.as_mut() {
            run.passing = false;
            let at = run.anchor + run.frames * FRAME_TICKS;
            self.out
                .push_back(AudioOutput::Switch(AudioSwitch::ToEncoder {
                    at: Ticks27(at),
                }));
        }
        if let Some(ev) = self.ctl.block(now, r) {
            self.out.push_back(AudioOutput::Event(ev));
        }
    }

    /// Whether passthrough is held off ([`AudioGate::set_block`]).
    pub fn blocked(&self) -> bool {
        self.block.is_some()
    }

    /// The program's timeline moved: the run ends as at a slip (a passing track goes back to
    /// the encoder at the next frame and passes again after the short resume time), and the
    /// next one anchors on the map set by [`AudioGate::set_map`].
    pub fn reanchor(&mut self, now: Ticks27, reason: Reason) {
        let Some(run) = self.run.take() else {
            return;
        };
        if run.passing {
            let at = run.anchor + run.frames * FRAME_TICKS;
            self.out
                .push_back(AudioOutput::Switch(AudioSwitch::ToEncoder {
                    at: Ticks27(at),
                }));
            let ev = self.ctl.leave(now, reason, Cause::Slip);
            self.out.push_back(AudioOutput::Event(ev));
        } else {
            self.ctl.restart_count();
        }
    }

    /// A new input session or new streams: `info` is the audio stream the track takes.
    pub fn start(&mut self, now: Ticks27, info: &StreamInfo) {
        if self.session.is_some() {
            self.leave_run(now, Rule::StreamChanged, Cause::StreamChanged);
        }
        if let Some(m) = self.loud.as_mut() {
            m.reset();
        }
        let want = match self.target.codec {
            AudioCodec::Ac3 => CodecId::Ac3,
            AudioCodec::Eac3 => CodecId::Eac3,
        };
        let eligible = info.codec == want;
        if eligible {
            if let Some(ev) = self.ctl.eligible(now) {
                self.out.push_back(AudioOutput::Event(ev));
            }
        } else if let Some(ev) = self.ctl.ineligible(
            now,
            vec![Reason::gate(
                Rule::AudioCodec,
                format!("{:?}", info.codec),
                format!("{want:?}"),
            )],
        ) {
            self.out.push_back(AudioOutput::Event(ev));
        }
        self.session = Some(Session {
            stream: info.index,
            time_base: info.time_base,
            buf: Vec::new(),
            head: None,
            lost: false,
            eligible,
            au: Vec::new(),
            au_head: (None, now),
            au_pre: None,
        });
    }

    /// The input ended.
    pub fn end(&mut self, now: Ticks27) {
        if self.session.take().is_some() {
            self.leave_run(now, Rule::InputEnded, Cause::InputEnded);
        }
        if let Some(m) = self.loud.as_mut() {
            m.reset();
        }
    }

    /// One packet of the audio stream.
    pub fn push(&mut self, now: Ticks27, packet: &Packet, arrival: Ticks27, after_loss: bool) {
        let Some(s) = self.session.as_mut() else {
            return;
        };
        if packet.stream != s.stream {
            return;
        }
        if !s.eligible {
            self.out.push_back(AudioOutput::Decode(vec![DecodeAu {
                packet: packet.clone(),
                arrival,
                held_back: false,
            }]));
            return;
        }
        if after_loss {
            s.buf.clear();
            s.head = None;
            s.lost = true;
            // the access unit being put together is cut short: dropped
            s.au.clear();
            s.au_pre = None;
        }
        let pts = packet
            .pts
            .map(|p| s.time_base.rescale(p, Rational::MPEG_27M));
        if s.buf.is_empty() || s.head.is_none() {
            s.head = Some((pts, arrival));
        }
        let room = MAX_BUFFER.saturating_sub(s.buf.len());
        if packet.data.len() > room {
            s.lost = true;
        }
        s.buf.extend_from_slice(
            packet
                .data
                .get(..room.min(packet.data.len()))
                .unwrap_or(&[]),
        );
        let mut units: Vec<CutFrame> = Vec::new();
        while let Some(s) = self.session.as_mut() {
            if s.buf.len() < inspect::HEAD_BYTES {
                break;
            }
            let (head_pts, head_arrival) = s.head.unwrap_or((None, arrival));
            match inspect::frame_length(&s.buf) {
                Ok(l) if l.bytes <= s.buf.len() => {
                    let starts = inspect::starts_access_unit(&s.buf).unwrap_or(true);
                    let f: Vec<u8> = s.buf.drain(..l.bytes).collect();
                    let lost = std::mem::take(&mut s.lost).then(|| {
                        Reason::gate(
                            Rule::AudioContinuity,
                            "input lost before this frame",
                            "no loss",
                        )
                    });
                    if starts {
                        if !s.au.is_empty() {
                            units.push(take_au(s));
                        }
                        s.au_head = (head_pts, head_arrival);
                        s.au_pre = lost;
                        // the next access unit is one frame later
                        s.head = Some((head_pts.map(|p| p.saturating_add(FRAME_TICKS)), arrival));
                    } else if s.au.is_empty() {
                        // a substream frame with no independent substream 0 before it
                        units.push((
                            Vec::new(),
                            None,
                            arrival,
                            Some(Reason::gate(
                                Rule::AudioFraming,
                                "a substream frame without independent substream 0 before it",
                                "an access unit that starts with independent substream 0 \
                                 (A/52 §E2.3.1.2)",
                            )),
                        ));
                        continue;
                    } else if s.au_pre.is_none() {
                        s.au_pre = lost;
                    }
                    s.au.extend_from_slice(&f);
                    // whole at once for AC-3 (one frame), else once the next access unit begins
                    if l.codec == Ac3Codec::Ac3
                        || (s.buf.len() >= inspect::HEAD_BYTES
                            && inspect::starts_access_unit(&s.buf).unwrap_or(true))
                    {
                        units.push(take_au(s));
                    }
                }
                Ok(_) => break,
                Err(e) => {
                    // resynchronize at the next syncword
                    let skip = s
                        .buf
                        .windows(2)
                        .skip(1)
                        .position(|w| w == [0x0B, 0x77])
                        .map_or(s.buf.len(), |i| i + 1);
                    s.buf.drain(..skip);
                    s.head = Some((None, arrival));
                    let framing = Reason::gate(
                        Rule::AudioFraming,
                        format!("{e}; {skip} bytes skipped"),
                        "a syncframe",
                    );
                    if s.au.is_empty() {
                        units.push((Vec::new(), None, arrival, Some(framing)));
                    } else {
                        // the access unit it broke: refused, and given to the decoder
                        s.au_pre = Some(framing);
                        units.push(take_au(s));
                    }
                }
            }
        }
        // A payload that ends with the access unit ends it (A/52 §G3.3).
        if let Some(s) = self.session.as_mut()
            && s.buf.is_empty()
            && !s.au.is_empty()
        {
            units.push(take_au(s));
        }
        for (f, p, a, pre) in units {
            self.frame(now, f, p, a, pre);
        }
    }

    fn leave_run(&mut self, now: Ticks27, rule: Rule, cause: Cause) {
        let passing = self.run.as_ref().is_some_and(|r| r.passing);
        let reason = Reason::gate(
            rule,
            crate::rules::session_end_text(rule),
            "the input continues",
        );
        if passing {
            if let Some(r) = self.run.as_ref() {
                let at = r.anchor + r.frames * FRAME_TICKS;
                self.out
                    .push_back(AudioOutput::Switch(AudioSwitch::ToEncoder {
                        at: Ticks27(at),
                    }));
            }
            let ev = self.ctl.leave(now, reason, cause);
            self.out.push_back(AudioOutput::Event(ev));
        } else if let Some(ev) = self.ctl.refused(now, vec![reason], cause) {
            self.out.push_back(AudioOutput::Event(ev));
        }
        self.run = None;
    }

    fn frame(
        &mut self,
        now: Ticks27,
        f: Vec<u8>,
        in_pts: Option<i64>,
        arrival: Ticks27,
        pre: Option<Reason>,
    ) {
        let index = self.next_frame;
        self.next_frame += 1;
        self.ctl.stats.units_seen += 1;
        let at = At {
            group: Some(index),
            au: None,
        };
        let mut reasons: Vec<Reason> = pre.into_iter().collect();
        let mut rate = 0u32;
        let mut dialnorm = None;
        if !f.is_empty() {
            match inspect::inspect_access_unit(&f) {
                Err(e) => reasons.push(match e {
                    InspectError::Crc1 | InspectError::Crc2 | InspectError::Crc => {
                        Reason::gate(Rule::AudioCrc, e.to_string(), "CRCs that check")
                    }
                    _ => Reason::gate(Rule::AudioFraming, e.to_string(), "a valid access unit"),
                }),
                Ok(au) => {
                    let info = *au.main();
                    let channels = au.program(0).map_or(info.channels(), |p| p.channels());
                    rate = au.bit_rate();
                    let codec = match info.codec {
                        Ac3Codec::Ac3 => AudioCodec::Ac3,
                        Ac3Codec::Eac3 => AudioCodec::Eac3,
                    };
                    if codec != self.target.codec {
                        reasons.push(Reason::gate(
                            Rule::AudioCodec,
                            format!("{codec:?} syncframes"),
                            format!("{:?}", self.target.codec),
                        ));
                    }
                    if let Err(v) = broadcast::check_access_unit(&au, self.target.service) {
                        reasons.push(self.broadcast_reason(v, &au, channels));
                    }
                    if rate > self.target.max_bps {
                        reasons.push(Reason::gate(
                            Rule::AudioBitRate,
                            format!("{rate} bit/s"),
                            format!("at most {} bit/s", self.target.max_bps),
                        ));
                    }
                    if let Some(r) = self.run.as_ref()
                        && r.bit_rate != rate
                    {
                        reasons.push(Reason::gate(
                            Rule::AudioRateChange,
                            format!("{rate} bit/s"),
                            format!("{} bit/s, as the run started", r.bit_rate),
                        ));
                    }
                    if !self.target.layout.allows(info.acmod, info.lfeon, channels) {
                        reasons.push(Reason::gate(
                            Rule::AudioLayout,
                            format!(
                                "acmod {} lfeon {}, {channels} channels",
                                info.acmod, info.lfeon
                            ),
                            format!("{:?}", self.target.layout),
                        ));
                    }
                    if let Some(r) = self.descriptor_reason(&info, channels) {
                        reasons.push(r);
                    }
                    dialnorm = Some(info.dialnorm);
                    if !self.target.dialnorm.allows(info.dialnorm) {
                        reasons.push(Reason::gate(
                            Rule::AudioDialnorm,
                            format!("dialnorm {}", info.dialnorm),
                            format!("dialnorm {}", self.target.dialnorm),
                        ));
                    }
                }
            }
        }
        // continuity against the input's timestamps: a step with every frame there and valid
        // is a new anchor (`step`), a gap a refusal
        let mut step = None;
        if let (Some(r), Some(p)) = (self.run.as_ref(), in_pts)
            && let Some((li, lj)) = r.last_in
        {
            let expect = li.saturating_add((r.frames - lj).saturating_mul(FRAME_TICKS));
            let dev = p.saturating_sub(expect);
            match continuity(dev) {
                Continuity::Continuous => {}
                Continuity::Step => step = Some(dev),
                Continuity::Gap(why) => reasons.push(Reason::gate(
                    Rule::AudioContinuity,
                    format!("timestamp {} from the frame count's ({why})", ms(dev)),
                    format!(
                        "within {}, or a step of at most {} that is not whole frames forward",
                        ms(FRAME_TICKS / 2),
                        ms(MAX_STEP)
                    ),
                )),
            }
        }
        // the measured loudness against dialnorm (a measured policy)
        let mut pending = None;
        let passing_now = self.run.as_ref().is_some_and(|r| r.passing);
        if let (Some(m), Some(d)) = (self.loud.as_mut(), dialnorm) {
            match m.judge(in_pts, d, passing_now) {
                Judgment::Ok => {}
                Judgment::Pending(o, r) => {
                    pending = Some(Reason::gate(Rule::AudioLoudness, o, r).at(at));
                }
                Judgment::Refuse(o, r) => reasons.push(Reason::gate(Rule::AudioLoudness, o, r)),
            }
        }
        if pending.is_none() {
            self.ctl
                .unnote(&Reason::gate(Rule::AudioLoudness, "", "").rule);
        }
        if !reasons.is_empty() {
            let reasons = reasons.into_iter().map(|r| r.at(at)).collect();
            self.refuse(now, reasons, &f, in_pts, arrival);
            return;
        }
        if let Some(dev) = step {
            // Nothing is missing: the input's own time line stepped (a looping file whose
            // sound is longer or shorter than its pictures, a splice). The run ends as at a
            // slip, before this frame, and this frame anchors the next on the map; a passing
            // track is back after the short resume time.
            let r = Reason::gate(
                Rule::AudioStep,
                format!(
                    "the input's time stamps stepped {} with no frame missing",
                    ms(dev)
                ),
                "a new anchor on the program's map",
            )
            .at(at);
            if let Some(run) = self.run.take()
                && run.passing
            {
                let at = run.anchor + run.frames * FRAME_TICKS;
                self.out
                    .push_back(AudioOutput::Switch(AudioSwitch::ToEncoder {
                        at: Ticks27(at),
                    }));
                let ev = self.ctl.leave(now, r, Cause::Slip);
                self.out.push_back(AudioOutput::Event(ev));
            }
        }
        let feed = self.cfg.decoder_feed == DecoderFeed::Always || self.ctl.mode() != Mode::Passing;
        if feed {
            self.decode(&f, in_pts, arrival);
        }
        // timeline
        if self.run.is_none() {
            let anchor = match (self.map, in_pts) {
                (Some(m), Some(p)) => self.anchor_on(m, p),
                _ => self.grid_up(arrival.0 + self.cfg.latency.0),
            };
            let slack0 = anchor - self.target.lead.0 - arrival.0;
            self.run = Some(Run {
                anchor,
                frames: 0,
                last_in: None,
                bit_rate: rate,
                slack0,
                deep: 0,
                passing: false,
            });
            self.ctl.restart_count();
        }
        let Some(run) = self.run.as_mut() else {
            return;
        };
        let pts = run.anchor + run.frames * FRAME_TICKS;
        let slack = pts - self.target.lead.0 - now.0.max(arrival.0);
        if slack < 0 {
            let r = Reason::gate(
                Rule::AudioLate,
                format!("verified {} after its deadline", ms(-slack)),
                "before PTS − lead",
            )
            .at(at);
            self.refuse(now, vec![r], &[], None, arrival);
            return;
        }
        // the depth a run keeps is that of its fastest frame of its first four seconds: an
        // input that starts with a burst late (a file opened, a decoder started) has its first
        // frames shallower than the rest, which is no drift
        if run.frames < SETTLE_FRAMES {
            run.slack0 = run.slack0.max(slack);
        }
        let drift = slack - run.slack0;
        if drift > self.cfg.max_drift.0 {
            run.deep += 1;
        } else {
            run.deep = 0;
        }
        let deep = run.deep >= self.cfg.deep_groups.max(1);
        self.ctl.depth = Some((Ticks27(slack), Ticks27(drift)));
        // where the frame is against its pictures on air: against its place on the map now,
        // less where the pictures of that place are shown (positive: the sound behind)
        let (lo, hi) = self.placement;
        let sync = match (self.map, in_pts) {
            (Some(m), Some(p)) => Some(pts.saturating_sub(m.map(p).0)),
            _ => None,
        };
        self.ctl.sync = sync.map(|e| Ticks27(e.saturating_sub(lo.saturating_add(hi) / 2)));
        self.ctl.placement = Some((Ticks27(lo), Ticks27(hi)));
        let slip = if slack < self.cfg.min_slack.0 {
            Some(self.slip_reason(format!("slack {}", ms(slack))))
        } else if deep {
            let what = format!("hold {} deeper than at the run's start", ms(drift));
            Some(self.slip_reason(what))
        } else {
            sync.and_then(|e| self.sync_reason(e))
        };
        let Some(run) = self.run.as_mut() else {
            return;
        };
        run.frames += 1;
        if let Some(p) = in_pts {
            run.last_in = Some((p, run.frames - 1));
        }
        let passing = run.passing;
        let enough = self.ctl.compliant(Ticks27(FRAME_TICKS));
        let off_window = slip
            .as_ref()
            .is_some_and(|r| r.rule.id == Rule::AudioSync.info().id);
        if !off_window {
            self.off_window = 0;
        }
        if passing {
            self.out.push_back(AudioOutput::Release(ReleasedFrame {
                data: f,
                pts: Ticks27(pts),
            }));
            self.ctl.released(1);
        } else if enough && self.block.is_some() {
            if let Some(ev) = self.ctl.held_off(now) {
                self.out.push_back(AudioOutput::Event(ev));
            }
        } else if enough && let Some(r) = pending {
            // compliant frame by frame, its loudness not yet measured long enough: it waits
            // (on air through the encoder meanwhile), said once
            if let Some(ev) = self.ctl.wait(now, r) {
                self.out.push_back(AudioOutput::Event(ev));
            }
        } else if enough && !off_window && pts - now.0 >= self.cfg.encoder_lead.0 {
            let ev = self.ctl.enter(now);
            self.out.push_back(AudioOutput::Event(ev));
            self.out
                .push_back(AudioOutput::Switch(AudioSwitch::ToPassthrough {
                    at: Ticks27(pts),
                }));
            self.out.push_back(AudioOutput::Release(ReleasedFrame {
                data: f,
                pts: Ticks27(pts),
            }));
            self.ctl.released(1);
            if let Some(r) = self.run.as_mut() {
                r.passing = true;
            }
        }
        if let Some(r) = slip {
            let sync_only = r.rule.id == Rule::AudioSync.info().id;
            if self.run.as_ref().is_some_and(|r| r.passing) {
                let at = pts + FRAME_TICKS;
                self.out
                    .push_back(AudioOutput::Switch(AudioSwitch::ToEncoder {
                        at: Ticks27(at),
                    }));
                let ev = self.ctl.leave(now, r, Cause::Slip);
                self.out.push_back(AudioOutput::Event(ev));
            } else if !sync_only {
                self.ctl.restart_count();
            } else {
                // the window cannot hold the sound from the anchor the grid gives (pictures
                // placed over more of the window than an audio frame leaves): said once when
                // it has lasted 2 s (not at a start, while the map and the pictures settle);
                // it anchors again at the next frame, its hysteresis counted from there
                self.off_window = self.off_window.saturating_add(1);
                if self.off_window >= OFF_WINDOW_FRAMES
                    && let Some(ev) = self.ctl.wait(now, r)
                {
                    self.out.push_back(AudioOutput::Event(ev));
                }
            }
            // (a shadow run off the map anchors again at the next frame: the stream itself is
            // compliant, its hysteresis goes on)
            self.run = None;
        }
        if let Some(ev) = self.ctl.settle(now) {
            self.out.push_back(AudioOutput::Event(ev));
        }
    }

    /// The reason a frame `e` from its place on the map (positive: behind) is out of the
    /// lip-sync window against its pictures on air, if it is: the pictures of that place are
    /// shown from [`AudioGate::set_placement`]'s `lo` to `hi` after it, so the sound is from
    /// `e − hi` to `e − lo` behind them, and all of that must be in the window.
    fn sync_reason(&self, e: i64) -> Option<Reason> {
        let (lead, lag) = (self.cfg.max_sound_lead.0, self.cfg.max_sound_lag.0);
        let (lo, hi) = self.placement;
        let (least, most) = (e.saturating_sub(hi), e.saturating_sub(lo));
        if least >= -lead && most <= lag {
            return None;
        }
        let pictures = if lo == hi {
            format!("its pictures shown {} after their place", ms(lo))
        } else {
            format!(
                "its pictures shown {} to {} after their place",
                ms(lo),
                ms(hi)
            )
        };
        let what = if least < -lead {
            format!(
                "the sound up to {} ahead of its pictures ({} from its place on the \
                 program's map, {pictures})",
                ms(-least),
                ms(e)
            )
        } else {
            format!(
                "the sound up to {} behind its pictures ({} from its place on the program's \
                 map, {pictures})",
                ms(most),
                ms(e)
            )
        };
        Some(Reason::gate(
            Rule::AudioSync,
            what,
            format!("at most {} ahead and {} behind", ms(lead), ms(lag)),
        ))
    }

    /// The anchor of a run whose first frame has input time `p` on `map`: the grid frame
    /// nearest to where the middle of the pictures' placement is in the middle of the
    /// lip-sync window.
    fn anchor_on(&self, map: InputMap, p: i64) -> i64 {
        let mid = (self.cfg.max_sound_lag.0 - self.cfg.max_sound_lead.0) / 2;
        let (lo, hi) = self.placement;
        let center = lo.saturating_add(hi) / 2;
        self.grid_near(map.map(p).0.saturating_add(mid).saturating_add(center))
    }

    /// The reason for a slip of the hold's depth.
    fn slip_reason(&self, what: String) -> Reason {
        Reason::gate(
            Rule::AudioSlip,
            what,
            format!(
                "slack at least {} and drift at most {}",
                ms(self.cfg.min_slack.0),
                ms(self.cfg.max_drift.0)
            ),
        )
    }

    fn refuse(
        &mut self,
        now: Ticks27,
        reasons: Vec<Reason>,
        f: &[u8],
        in_pts: Option<i64>,
        arrival: Ticks27,
    ) {
        if let Some(r) = self.run.as_ref()
            && r.passing
        {
            let at = r.anchor + r.frames * FRAME_TICKS;
            self.out
                .push_back(AudioOutput::Switch(AudioSwitch::ToEncoder {
                    at: Ticks27(at),
                }));
        }
        self.run = None;
        if let Some(ev) = self.ctl.refused(now, reasons, Cause::Refused) {
            self.out.push_back(AudioOutput::Event(ev));
        }
        if !f.is_empty() {
            self.decode(f, in_pts, arrival);
        }
    }

    fn decode(&mut self, f: &[u8], in_pts: Option<i64>, arrival: Ticks27) {
        let Some(s) = self.session.as_ref() else {
            return;
        };
        let pts = in_pts.map(|p| Rational::MPEG_27M.rescale(p, s.time_base));
        self.out.push_back(AudioOutput::Decode(vec![DecodeAu {
            packet: Packet {
                stream: s.stream,
                pts,
                dts: pts,
                duration: None,
                keyframe: true,
                data: f.to_vec(),
            },
            arrival,
            held_back: false,
        }]));
    }

    /// The reason for an access unit that breaks a broadcast rule of the program's service
    /// type. More than 5.1, or a dependent substream, on service_type 0x02 or 0x03 says the
    /// rule (A/53-6 §7.1, §7.1.5) and that a parameterized service (0x07, §7.2) allows it.
    fn broadcast_reason(
        &self,
        v: broadcast::Violation,
        au: &inspect::AccessUnitInfo,
        channels: usize,
    ) -> Reason {
        let service = self.target.service;
        let beyond = channels > broadcast::EAC3_MAX_CHANNELS_5_1 || au.dependent_substreams() > 0;
        if beyond && service != broadcast::ServiceType::Parameterized {
            return Reason::gate(
                Rule::AudioBroadcast,
                format!(
                    "{channels} channels in {} independent and {} dependent substreams: {v}",
                    au.independent_substreams(),
                    au.dependent_substreams()
                ),
                format!(
                    "one independent substream of at most 5.1 on service_type {:#04x} (A/53-6 \
                     §7.1, §7.1.5); a parameterized service (service_type 0x07, A/53-6 §7.2; \
                     `service_type = \"parameterized\"`) allows 7.1",
                    service.code()
                ),
            );
        }
        Reason::gate(Rule::AudioBroadcast, v.to_string(), "the rule it cites")
    }

    /// Why the track's PMT descriptor does not describe this access unit (its independent
    /// substream 0 `info`, and the program's `channels` with its dependent substreams), if it
    /// does not.
    fn descriptor_reason(&self, info: &inspect::FrameInfo, channels: usize) -> Option<Reason> {
        let d = self.target.described;
        let mut bad = Vec::new();
        match d.rate {
            DescribedRate::Exactly(r) if info.bit_rate != r => {
                bad.push(format!("{} bit/s where it says exactly {r}", info.bit_rate));
            }
            DescribedRate::AtMost(r) if info.bit_rate > r => {
                bad.push(format!("{} bit/s where it says at most {r}", info.bit_rate));
            }
            _ => {}
        }
        let bsmod = info.bsmod.unwrap_or(0);
        if bsmod != d.bsmod {
            bad.push(format!("bsmod {bsmod} where it says {}", d.bsmod));
        }
        match d.channels {
            DescribedChannels::Acmod(a) if info.acmod != a => {
                bad.push(format!("acmod {} where it says {a}", info.acmod));
            }
            DescribedChannels::AtMost(n) if channels > usize::from(n) => {
                bad.push(format!("{channels} channels where it says at most {n}"));
            }
            DescribedChannels::Eac3(_) | DescribedChannels::Eac3Any(_) => {
                let ok = |c: u8| match d.channels {
                    DescribedChannels::Eac3(n) => c == n,
                    DescribedChannels::Eac3Any(v) => v.contains(&c),
                    _ => false,
                };
                let n = match d.channels {
                    DescribedChannels::Eac3(n) => format!("{n}"),
                    DescribedChannels::Eac3Any(v) => format!("one of {v:?}"),
                    _ => String::new(),
                };
                match broadcast::eac3_program_descriptor_fields(
                    bsmod,
                    info.acmod,
                    info.dsurmod,
                    channels,
                ) {
                    Ok(f) if ok(f.number_of_channels) => {}
                    Ok(f) => bad.push(format!(
                        "number_of_channels {} (acmod {}) where it says {n}",
                        f.number_of_channels, info.acmod
                    )),
                    Err(e) => bad.push(e.to_string()),
                }
            }
            _ => {}
        }
        (!bad.is_empty()).then(|| {
            Reason::gate(
                Rule::AudioDescriptor,
                bad.join(", "),
                "a frame the track's descriptor describes",
            )
        })
    }

    fn grid_down(&self, t: i64) -> i64 {
        let o = i128::from(self.target.origin.0);
        let f = i128::from(FRAME_TICKS);
        let g = o + (i128::from(t) - o).div_euclid(f) * f;
        i64::try_from(g).unwrap_or(if g < 0 { i64::MIN } else { i64::MAX })
    }

    fn grid_up(&self, t: i64) -> i64 {
        let g = self.grid_down(t);
        if g < t {
            g.saturating_add(FRAME_TICKS)
        } else {
            g
        }
    }

    fn grid_near(&self, t: i64) -> i64 {
        self.grid_down(t.saturating_add(FRAME_TICKS / 2))
    }
}
