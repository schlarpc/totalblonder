//! Verified passthrough in the server (SPEC §9.4): a program that opts in sends its live
//! input's own access units on air while, and only while, they pass every check of
//! `tb_passthrough`'s gates; otherwise its encoder does, as for every other program.
//!
//! ```text
//!  ingest ─► decoder thread ─┬─ every packet, at once ──► gates (VideoGate, AudioGate per track)
//!            (live.rs)       │                              │ Release, Switch, claims
//!                            │                              ├──► video hub: PassVideo queue,
//!                            │                              │    a third source of coded
//!                            │                              │    pictures (encode::pass)
//!                            │                              └──► audio thread: PassAudio queue
//!                            │                                   per track (audio.rs)
//!                            └─ every packet, held ─► decoder worker ─► mapper (pinned to the
//!                                  the hold                            gates' map) ─► encoder path
//! ```
//!
//! Who owns what:
//!
//! - **The gates** live in the decoder thread of the program's live input ([`PassPath`]):
//!   an input that a program passes through feeds that program alone in one role (the
//!   configuration refuses to share it), so a program's gates see exactly its input. The standby input and the slate are always
//!   encoded.
//! - **The hold.** An opted-in program is `latency` (4 s by default) behind its input at all
//!   times, passing or not, so a switch never moves its timeline. The gates hold access units
//!   for verification; the decoder path holds the compressed packets instead of decoded
//!   pictures ([`decoder_hold`]: `latency − Δ − J` more than an ordinary input's), so decoded
//!   pictures wait no longer than an ordinary program's.
//! - **The decoder is fed always** (`DecoderFeed::Always`): it decodes the passed input too.
//!   So the fallback chain sees a healthy live input while it passes (it never falls to the
//!   slate because the decoder was idle), the mapper's session runs on, and a fall back to the
//!   encoder has its pictures in time. The cost is the decode of a passing program, as when it
//!   transcodes; its encode is saved.
//! - **One timeline.** [`tb_passthrough::ProgramMap`] owns the program's map: the video
//!   gate's run map while it has a run (the mapper is pinned to it,
//!   [`tb_timeline::Mapper::pin`], so decoded and passed pictures are on one map), else the
//!   mapper's own (the transcoded pictures'). The audio gates anchor on it whatever the video
//!   does, and keep their anchor while their sound is within the lip-sync window of it
//!   (`PT-A-SYNC`). A slip of the pictures or of the sound's hold re-anchors the program: the
//!   video gate anchors afresh, and every stream follows ([`tb_passthrough::Rule::Reanchor`]).
//! - **The switch execution, the statmux and the pacing** are the hub's (`video.rs`,
//!   `encode::pass`); the audio frame switch is the audio thread's.
//! - **Blocks**: the program's source on air is not its live input (`PT-SOURCE`), the hub
//!   could not carry out a switch in time (`PT-SWITCH-REFUSED`), the queue to the hub or a
//!   track is behind (`PT-BACKLOG`), an audio stream waits for the program's map
//!   (`PT-REANCHOR`: until the input's first pictures are decoded).
//!
//! Every change of a stream's mode or of its set of reasons is one wide event,
//! `passthrough.mode`, with every field of every reason; the state API and the metrics show
//! the same at any time ([`PassStats`], [`StreamState`]).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tb_media::{MediaKind, Packet, StreamInfo};
use tb_passthrough::{
    AudioGate, AudioOutput, AudioSwitch, AudioTarget, Cause, ClaimInterval, DecoderFeed,
    GateConfig, InputMap, Mode, ModeEvent, ProgramMap, Reason, ReleasedAu, ReleasedFrame, Rule,
    Scan, SwitchPlan, VideoCodec, VideoGate, VideoOutput, VideoTarget,
};
use tb_timeline::Ticks27;

use crate::audio_routes::{InputAudio, TrackWant, assign};
use crate::config::{AudioPlan, CodecPlan, PassPlan, ProgramPlan};
use crate::control::{Registry, Value};
use crate::metrics::{Counter, Gauge, Reading};
use crate::time::HZ;

/// The jitter buffer of a live input's mapper, `J` (`tb_timeline::MapperConfig::jitter`).
const JITTER: u64 = HZ;

/// How much earlier than the passed access units' times the decoded pictures of the same
/// input are placed (the map the mapper is pinned to): 1 ms. The frame clock shows the newest
/// picture whose time is at or before a tick; input time stamps rounded to a millisecond
/// (RTMP) or to 90 kHz at 59.94 Hz put a picture up to that much after its tick, which would
/// show it a tick late. The sound decoded from the input moves with the map: 1 ms.
pub const PIN_BIAS: i64 = 27_000;

/// How far ahead of `Δ` the gates must decide a switch: the hub has to receive the plan
/// before it gives the encoder the last picture the plan lets it code (one decoder-thread
/// loop and one hub tick, with room to spare).
pub const SWITCH_MARGIN: u64 = HZ / 4;

/// Released access units and switch plans waiting for a full queue, at most (then the
/// stream is blocked: `PT-BACKLOG`).
const BACKLOG_MAX: usize = 4096;

/// What the video hub gets from an opted-in program's decoder thread, in order.
#[derive(Debug, Clone)]
pub enum PassVideo {
    /// A switch, exactly as the gate planned it.
    Switch(SwitchPlan),
    /// Access units of the passed stream, in decoding order.
    Release(Vec<ReleasedAu>),
    /// Every claim of the passed stream not yet over (after a release).
    Claims(Vec<ClaimInterval>),
}

/// What an opted-in track gets from its program's decoder thread, in order.
#[derive(Debug, Clone)]
pub enum PassAudio {
    /// A switch at a frame boundary.
    Switch(AudioSwitch),
    /// A passed syncframe on the program's audio grid.
    Frame(ReleasedFrame),
}

/// The gates' settings in the server: the configuration's, the encoder lead of this server's
/// `Δ` with [`SWITCH_MARGIN`], and what the decoder is fed (module documentation).
pub fn gate_config(plan: &PassPlan, delay: u64) -> GateConfig {
    GateConfig {
        encoder_lead: Ticks27((delay + SWITCH_MARGIN) as i64),
        decoder_feed: if plan.decode_while_passing {
            DecoderFeed::Always
        } else {
            DecoderFeed::WhenTranscoding
        },
        ..plan.gate.clone()
    }
}

/// How long an opted-in program's live input packets wait before the decoder: an ordinary
/// input's [`crate::live::HOLD`] plus what the passthrough latency adds to the encoder path's
/// own `Δ + J` (the configuration makes sure it is not negative).
pub fn decoder_hold(plan: &PassPlan, delay: u64) -> Duration {
    let extra = (plan.gate.latency.0.max(0) as u64).saturating_sub(delay + JITTER);
    crate::live::HOLD + Duration::from_nanos(extra * 1000 / 27)
}

/// The video gate's target of a program (`None`: video not opted in): its configured format
/// and codec at the top of its ladder (what the PMT says), its ceiling, its timeline.
pub fn video_target(p: &ProgramPlan, plan: &PassPlan, p0: u64, pcr_ms: u64) -> Option<VideoTarget> {
    let pass = p.passthrough?;
    let top = p.at(p.ladder.first().copied().unwrap_or(p.format));
    let (w, h) = top.format.size();
    let (n, d) = top.format.fps();
    let period = HZ * u64::from(d) / u64::from(n);
    let (codec, level) = match (top.codec, top.psip.video.codec) {
        (CodecPlan::Mpeg2, _) => (VideoCodec::Mpeg2, 0),
        (_, tb_psip::lineup::VideoCodec::H264 { level_idc, .. }) => (VideoCodec::H264, level_idc),
        (_, _) => (VideoCodec::H264, 0),
    };
    // the largest buffer delay of the program's encoder, over its ladder (for the gap)
    let enc_d = p
        .ladder
        .iter()
        .map(|&f| p.at(f).buffer_delay())
        .max()
        .unwrap_or_else(|| p.buffer_delay());
    Some(VideoTarget {
        // (a program that follows its input's raster may code, and so pass, any H.264 raster
        // of its class: SPEC §9.4.3)
        h264_widths: match top.codec {
            CodecPlan::H264 { .. } if p.follows_raster() => {
                let mut v: Vec<u32> = Vec::new();
                for f in top.format.rasters() {
                    let (fw, fh) = f.size();
                    if fh == h && f.legal_for(top.codec) && !v.contains(&fw) {
                        v.push(fw);
                    }
                }
                v
            }
            _ => Vec::new(),
        },
        // (a program whose 480-line frames have a fixed display aspect passes only a stream
        // of that aspect: SPEC §9.4.3)
        display_aspect: match p.aspect {
            crate::config::AspectPlan::Fixed(a)
                if top.format.class() == crate::config::Format::F480i =>
            {
                Some(match a {
                    crate::config::DisplayAspect::FourByThree => {
                        tb_passthrough::DisplayAspect::FourByThree
                    }
                    crate::config::DisplayAspect::SixteenByNine => {
                        tb_passthrough::DisplayAspect::SixteenByNine
                    }
                })
            }
            _ => None,
        },
        codec,
        width: w,
        height: h,
        scan: if top.format.interlaced() {
            Scan::Interlaced
        } else {
            Scan::Progressive
        },
        frame_rate: (n, d),
        max_bps: top.max_bps,
        max_buffer_delay: Ticks27(plan.max_buffer_delay as i64),
        h264_profile_idc: crate::config::H264_PROFILE_IDC,
        h264_level_idc: level,
        // cable's MPEG-2 rules (SCTE 43 §7), which allow the rasters a 480i program may pass
        // (720×480 among them); every carrier is 256-QAM (SPEC §2)
        m2v_profile: tb_m2v_verify::Profile::Scte43Qam256,
        // SCTE 128-2 §6.4.2.3: "less than two pictures" beyond the second
        max_group: Ticks27((plan.max_group + 2 * period - 1) as i64),
        sidecar_captions: p.subtitles.is_some(),
        origin: Ticks27(p0 as i64),
        encoder_buffer_delay: Ticks27(enc_d as i64),
        // H.264: the hub lets the encoder code up to R frame periods past `not_before` and
        // makes its last picture an IDR picture (`video::key_before_pass`), decoded at most R
        // of its longest pictures before it is presented (SPEC §12.1). That picture starts
        // within a frame period of the last frame the encoder may code; in film mode within
        // four (the last two frame periods are forced, as one may bring no picture, and a
        // picture is decided up to two frame periods after its first field). The largest
        // over the ladder.
        encoder_rap_slack: matches!(top.codec, CodecPlan::H264 { .. }).then(|| {
            let r = u64::from(p.codec.reorder());
            let slack = p
                .ladder
                .iter()
                .map(|&f| {
                    let q = p.at(f);
                    let (long, short) = (q.longest_picture(), q.period());
                    if long > short {
                        4 * short + r * (long - short)
                    } else {
                        short
                    }
                })
                .max()
                .unwrap_or(0);
            Ticks27(slack as i64)
        }),
        rx_bps: top.format.rx_bps(),
        pcr_ms,
        m2v_vbv_delay: pass.vbv_delay,
    })
}

/// A track's audio gate target (`None`: not opted in).
pub fn audio_target(a: &AudioPlan, p0: u64) -> Option<AudioTarget> {
    let pass = a.passthrough?;
    Some(AudioTarget {
        codec: match a.codec {
            tb_ac3::Codec::Ac3 => tb_passthrough::AudioCodec::Ac3,
            tb_ac3::Codec::Eac3 => tb_passthrough::AudioCodec::Eac3,
        },
        max_bps: a.kbps * 1000,
        layout: match (a.auto, a.channels) {
            (true, _) => tb_passthrough::Layout::Auto,
            (false, 1) => tb_passthrough::Layout::Mono,
            (false, 2) => tb_passthrough::Layout::Stereo,
            (false, 8) => tb_passthrough::Layout::Surround71,
            (false, _) => tb_passthrough::Layout::Surround51,
        },
        dialnorm: pass.dialnorm,
        service: a.service,
        origin: Ticks27(p0 as i64),
        // SPEC §6.3: the mux starts a frame at most 40 ms before its PTS
        lead: Ticks27::from_ms(40),
        described: pass.described,
    })
}

// ------------------------------------------------------------------ metrics and state

/// One stream's metrics (labels `service`, `codec`, `stream`).
#[derive(Debug, Clone, Default)]
pub struct StreamMetrics {
    /// 0 ineligible, 1 transcoding, 2 passing.
    pub mode: Gauge,
    /// Milliseconds in each mode: ineligible, transcoding, passing.
    pub mode_ms: [Counter; 3],
    /// Changes of mode, by cause ([`Cause`] in the order of [`CAUSES`]).
    pub switches: Vec<Counter>,
    /// Refused groups (audio: frames) by rule id: `(id, counter)`; `other` last.
    pub refusals: Vec<(String, Counter)>,
    /// Slips (and re-anchors).
    pub slips: Counter,
    /// The hold's slack at the last verified unit, ms (nothing until one was verified).
    pub slack_ms: Reading,
    /// How much deeper the hold is than at its run's start, ms (0 when shallower; nothing
    /// until measured).
    pub deeper_ms: Reading,
    /// How much shallower, ms (0 when deeper; nothing until measured).
    pub shallower_ms: Reading,
    /// Audio: how far the sound is behind its place on the program's map, ms (0 when ahead;
    /// nothing until measured).
    pub sound_late_ms: Reading,
    /// … ahead of it, ms (0 when behind; nothing until measured).
    pub sound_early_ms: Reading,
    /// Audio: the stream's dialnorm (nothing until one was seen).
    pub dialnorm: Reading,
    /// Audio, a measured dialnorm policy: the measured loudness as a dialnorm, tenths of a
    /// dB (241: −24.1 LKFS; nothing while there is no measure).
    pub measured_tenths: Reading,
    /// … gated audio in the measure's window, seconds (nothing until measured).
    pub measured_s: Reading,
    /// Units (groups, frames) released.
    pub released: Counter,
}

/// The causes of a mode change, in the order of [`StreamMetrics::switches`].
pub const CAUSES: [Cause; 10] = [
    Cause::Ineligible,
    Cause::Eligible,
    Cause::Refused,
    Cause::Cleared,
    Cause::Compliant,
    Cause::Slip,
    Cause::InputEnded,
    Cause::StreamChanged,
    Cause::Blocked,
    Cause::Waiting,
];

/// A program's passthrough metrics: its video stream's, each opted-in track's, and the hub's
/// own counters of the passed stream.
#[derive(Debug, Clone, Default)]
pub struct PassStats {
    /// The video gate's (if video is opted in).
    pub video: Option<StreamMetrics>,
    /// Each track's (`None`: not opted in).
    pub audio: Vec<Option<StreamMetrics>>,
    /// The passed stream's claim now, elementary bit/s (0: none).
    pub claim_bps: Gauge,
    /// The rate the statmux has granted the program now, elementary bit/s (without the
    /// statmux: the program's static ceiling).
    pub granted_bps: Gauge,
    /// Access units handed to the mux.
    pub aus: Counter,
    /// Access units that waited at the hub for the grant (the claim notice should make this
    /// zero).
    pub grant_waits: Counter,
    /// Of those, the ones handed after their delivery should have begun (DTS − D).
    pub grant_late: Counter,
    /// Switches into passthrough the hub could not carry out in time.
    pub switch_refused: Counter,
    /// Passed audio frames the audio thread did not have at their time (the encoder's went).
    pub audio_missing: Counter,
}

impl PassStats {
    /// Metrics for program `p`, registered under `service`, `codec` and `stream`.
    pub fn register(p: &ProgramPlan, reg: &mut Registry) -> PassStats {
        let svc = p.service.clone();
        let vcodec = p.codec.codec().name();
        let mut out = PassStats::default();
        let video_rules: Vec<String> = match p.codec {
            CodecPlan::Mpeg2 => tb_m2v_verify::rules::ALL_RULES
                .iter()
                .filter(|r| r.info().severity != tb_m2v_verify::Severity::S4)
                .map(|r| r.info().id.to_owned())
                .collect(),
            CodecPlan::H264 { .. } => tb_h264::rules::ALL_RULES
                .iter()
                .filter(|r| r.info().severity != tb_h264::rules::Severity::Advisory)
                .map(|r| r.info().id.to_owned())
                .collect(),
        };
        if p.passthrough.is_some() {
            let gate: Vec<String> = Rule::ALL
                .iter()
                .filter(|r| !r.info().id.starts_with("PT-A-"))
                .map(|r| r.info().id.to_owned())
                .collect();
            let ids: Vec<String> = gate.into_iter().chain(video_rules).collect();
            out.video = Some(StreamMetrics::register(reg, &svc, vcodec, "video", &ids));
        }
        for (k, a) in p.audio.iter().enumerate() {
            out.audio.push(a.passthrough.map(|_| {
                let ids: Vec<String> = Rule::ALL
                    .iter()
                    .filter(|r| {
                        let id = r.info().id;
                        id.starts_with("PT-A-")
                            || matches!(
                                id,
                                "PT-INPUT-ENDED"
                                    | "PT-STREAM-CHANGED"
                                    | "PT-SOURCE"
                                    | "PT-REANCHOR"
                                    | "PT-BACKLOG"
                            )
                    })
                    .map(|r| r.info().id.to_owned())
                    .collect();
                StreamMetrics::register(
                    reg,
                    &svc,
                    a.codec_name(),
                    &format!("audio.{}", k + 1),
                    &ids,
                )
            }));
        }
        if p.passthrough.is_some() {
            let l = || {
                vec![
                    ("service", svc.clone()),
                    ("codec", vcodec.to_owned()),
                    ("stream", "video".to_owned()),
                ]
            };
            for (name, v) in [
                ("passthrough_claim_bps", Value::Gauge(out.claim_bps.clone())),
                (
                    "passthrough_granted_bps",
                    Value::Gauge(out.granted_bps.clone()),
                ),
                ("passthrough_aus_total", Value::Counter(out.aus.clone())),
                (
                    "passthrough_grant_waits_total",
                    Value::Counter(out.grant_waits.clone()),
                ),
                (
                    "passthrough_grant_late_total",
                    Value::Counter(out.grant_late.clone()),
                ),
                (
                    "passthrough_switch_refused_total",
                    Value::Counter(out.switch_refused.clone()),
                ),
            ] {
                reg.add(name, l(), v);
            }
        }
        if p.audio.iter().any(|a| a.passthrough.is_some()) {
            reg.add(
                "passthrough_audio_missing_total",
                vec![("service", svc.clone())],
                Value::Counter(out.audio_missing.clone()),
            );
        }
        out
    }
}

impl StreamMetrics {
    fn register(
        reg: &mut Registry,
        service: &str,
        codec: &str,
        stream: &str,
        rules: &[String],
    ) -> StreamMetrics {
        let l = || {
            vec![
                ("service", service.to_owned()),
                ("codec", codec.to_owned()),
                ("stream", stream.to_owned()),
            ]
        };
        let m = StreamMetrics {
            switches: CAUSES.iter().map(|_| Counter::default()).collect(),
            refusals: rules
                .iter()
                .cloned()
                .chain(["other".to_owned()])
                .map(|id| (id, Counter::default()))
                .collect(),
            ..StreamMetrics::default()
        };
        reg.add("passthrough_mode", l(), Value::Gauge(m.mode.clone()));
        for (name, c) in ["ineligible", "transcoding", "passing"]
            .iter()
            .zip(&m.mode_ms)
        {
            let mut ls = l();
            ls.push(("mode", (*name).to_owned()));
            reg.add(
                "passthrough_mode_milliseconds_total",
                ls,
                Value::Counter(c.clone()),
            );
        }
        for (cause, c) in CAUSES.iter().zip(&m.switches) {
            let mut ls = l();
            ls.push(("cause", cause.name().to_owned()));
            reg.add("passthrough_events_total", ls, Value::Counter(c.clone()));
        }
        for (id, c) in &m.refusals {
            let mut ls = l();
            ls.push(("rule", id.clone()));
            reg.add("passthrough_refusals_total", ls, Value::Counter(c.clone()));
        }
        reg.add(
            "passthrough_slips_total",
            l(),
            Value::Counter(m.slips.clone()),
        );
        reg.add(
            "passthrough_hold_slack_ms",
            l(),
            Value::Reading(m.slack_ms.clone()),
        );
        reg.add(
            "passthrough_hold_deeper_ms",
            l(),
            Value::Reading(m.deeper_ms.clone()),
        );
        reg.add(
            "passthrough_hold_shallower_ms",
            l(),
            Value::Reading(m.shallower_ms.clone()),
        );
        if stream.starts_with("audio") {
            reg.add(
                "passthrough_sound_late_ms",
                l(),
                Value::Reading(m.sound_late_ms.clone()),
            );
            reg.add(
                "passthrough_sound_early_ms",
                l(),
                Value::Reading(m.sound_early_ms.clone()),
            );
            reg.add(
                "passthrough_dialnorm",
                l(),
                Value::Reading(m.dialnorm.clone()),
            );
            reg.add(
                "passthrough_loudness_measured_tenths",
                l(),
                Value::Reading(m.measured_tenths.clone()),
            );
            reg.add(
                "passthrough_loudness_gated_seconds",
                l(),
                Value::Reading(m.measured_s.clone()),
            );
        }
        reg.add(
            "passthrough_released_total",
            l(),
            Value::Counter(m.released.clone()),
        );
        m
    }

    /// Counts an event by its cause.
    fn event(&self, ev: &ModeEvent) {
        if let Some(c) = CAUSES
            .iter()
            .position(|c| *c == ev.cause)
            .and_then(|i| self.switches.get(i))
        {
            c.inc();
        }
    }

    /// The gate's state now: mode, depth, counters; `dt` milliseconds of the mode. The
    /// refusals by rule are the gate's own tally (every refused unit, whether an event said it
    /// or not); `last` is the tally as last counted.
    fn status(
        &self,
        st: &tb_passthrough::Status,
        dt: u64,
        released: u64,
        last: &mut Vec<(String, u64)>,
    ) {
        for (id, n) in &st.refusals {
            let before = last.iter().find(|(i, _)| i == id).map_or(0, |x| x.1);
            let c = self
                .refusals
                .iter()
                .find(|(i, _)| i == id)
                .or_else(|| self.refusals.last())
                .map(|x| &x.1);
            if let Some(c) = c {
                c.add(n.saturating_sub(before));
            }
        }
        last.clone_from(&st.refusals);
        self.mode.set(u64::from(st.mode.gauge()));
        if let Some(c) = self.mode_ms.get(usize::from(st.mode.gauge())) {
            c.add(dt);
        }
        let ms = |t: Ticks27| (t.0 / 27_000).unsigned_abs();
        if let Some(s) = st.slack {
            self.slack_ms.set(ms(s));
        }
        if let Some(d) = st.drift {
            self.deeper_ms.set(if d.0 > 0 { ms(d) } else { 0 });
            self.shallower_ms.set(if d.0 < 0 { ms(d) } else { 0 });
        }
        if let Some(e) = st.sync {
            self.sound_late_ms.set(if e.0 > 0 { ms(e) } else { 0 });
            self.sound_early_ms.set(if e.0 < 0 { ms(e) } else { 0 });
        }
        if let Some(l) = st.loudness {
            self.dialnorm.set(u64::from(l.dialnorm));
            self.measured_tenths
                .set_opt(l.lkfs.map(|v| (-v * 10.0).round().max(0.0) as u64));
            self.measured_s.set(l.gated_s as u64);
        }
        let had = self.slips.get();
        if st.stats.slips > had {
            self.slips.add(st.stats.slips - had);
        }
        let r = self.released.get();
        if released > r {
            self.released.add(released - r);
        }
    }
}

/// One stream's state, for `/api/state`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct StreamState {
    /// The program's service.
    pub service: String,
    /// `video`, `audio.1`, …
    pub stream: String,
    /// The configured codec.
    pub codec: String,
    /// `ineligible`, `transcoding` or `passing`.
    pub mode: &'static str,
    /// Seconds in that mode.
    pub for_s: f64,
    /// How long the input has been compliant without a break, ms, and how long it must be.
    pub compliant_for_ms: i64,
    /// … the hysteresis it needs, ms.
    pub needed_ms: i64,
    /// The hold's slack and drift at the last verified unit, ms.
    pub slack_ms: Option<i64>,
    /// … drift (positive: deeper).
    pub drift_ms: Option<i64>,
    /// Audio: the sound against its pictures on air, ms (positive: behind them): against its
    /// place on the program's map, less the middle of where the pictures are shown
    /// (`pictures_ms`). The lip-sync error of passed sound.
    pub sync_ms: Option<f64>,
    /// Audio: where the program's pictures are shown against their places on its map, the
    /// least and the greatest offset, ms (passed pictures: 0; the encoder's: where the frame
    /// clock showed them in the last second or two).
    pub pictures_ms: Option<[f64; 2]>,
    /// Audio: the dialnorm of the stream now.
    pub dialnorm: Option<u8>,
    /// Audio, a measured dialnorm policy: the measured loudness over the measure's window,
    /// LKFS (BS.1770-4, gated; `tb_passthrough::loudness`).
    pub loudness_lkfs: Option<f64>,
    /// … gated audio in the window, seconds.
    pub loudness_gated_s: Option<f64>,
    /// … what the measure says: `pending`, `agrees` or `disagrees`.
    pub loudness: Option<&'static str>,
    /// Every current reason, with every field.
    pub reasons: Vec<ReasonState>,
    /// Units seen, compliant, refused, released; slips.
    pub counts: [u64; 5],
}

/// One reason, every field.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ReasonState {
    /// Rule id (`PT-…` or the verifier's).
    pub rule: String,
    /// Who checks it: gate, m2v, h264, ac3.
    pub source: &'static str,
    /// The clause.
    pub clause: String,
    /// What was seen.
    pub observed: String,
    /// What is required.
    pub required: String,
    /// The group (audio: frame) it was first seen in.
    pub group: Option<u64>,
    /// The access unit.
    pub au: Option<u64>,
    /// The group (frame) it was last seen in.
    pub last_group: Option<u64>,
    /// How many groups (frames) it was seen in while it has been a reason.
    pub count: u64,
}

fn reasons(v: &[Reason]) -> Vec<ReasonState> {
    v.iter()
        .map(|r| ReasonState {
            rule: r.rule.id.clone(),
            source: r.rule.source.name(),
            clause: r.rule.clause.clone(),
            observed: r.observed.clone(),
            required: r.required.clone(),
            group: r.at.group,
            au: r.at.au,
            last_group: r.last.group,
            count: r.count,
        })
        .collect()
}

/// What the decoder thread, the hub and the state API share of one program.
#[derive(Debug, Default)]
pub struct PassLink {
    /// The hub could not carry out a switch into passthrough in time: none is planned again
    /// before this process time.
    pub refused_until: AtomicU64,
    /// Every opted-in stream's state, for `/api/state`.
    pub state: Mutex<Vec<StreamState>>,
}

/// Every opted-in program's state, for `/api/state`.
#[derive(Debug, Default, Clone)]
pub struct PassBoard(pub Arc<Mutex<Vec<Arc<PassLink>>>>);

impl PassBoard {
    /// Adds a program's link.
    pub fn add(&self, link: Arc<PassLink>) {
        if let Ok(mut v) = self.0.lock() {
            v.push(link);
        }
    }

    /// Takes a program's link off.
    pub fn remove(&self, link: &Arc<PassLink>) {
        if let Ok(mut v) = self.0.lock() {
            v.retain(|l| !Arc::ptr_eq(l, link));
        }
    }

    /// The links on the board.
    pub fn len(&self) -> usize {
        self.0.lock().map_or(0, |v| v.len())
    }

    /// No link is on the board.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The states as JSON.
    pub fn json(&self) -> serde_json::Value {
        let links: Vec<Arc<PassLink>> = self.0.lock().map(|v| v.clone()).unwrap_or_default();
        let mut all = Vec::new();
        for l in links {
            if let Ok(s) = l.state.lock() {
                all.extend(s.iter().cloned());
            }
        }
        serde_json::to_value(all).unwrap_or(serde_json::Value::Null)
    }
}

/// A program's link on the state board and the values of its series ([`PassBook`]).
type BookEntry = (Arc<PassLink>, Vec<Value>);

/// What an opted-in program's passthrough leaves outside its threads: its link on the state
/// board and its metric series, by program (SPEC §13.4). A reload that makes a program's
/// passthrough anew puts the new ones in place of the old ([`PassBook::put`]); a program
/// taken off takes them away ([`PassBook::forget`]). So however often a program opts in and
/// out, it has one link and one set of series at most.
#[derive(Clone, Default)]
pub struct PassBook {
    /// The state board (`/api/state`).
    pub board: PassBoard,
    series: Option<crate::control::SeriesGroup>,
    on: Arc<Mutex<std::collections::HashMap<crate::ids::ProgramId, BookEntry>>>,
}

impl PassBook {
    /// A book whose links go on `board` and whose series go into `series` (`None`: none are
    /// kept).
    pub fn new(board: PassBoard, series: Option<crate::control::SeriesGroup>) -> Self {
        PassBook {
            board,
            series,
            on: Arc::default(),
        }
    }

    /// Program `id`'s link and series from now on (`None`: it no longer passes anything):
    /// those it had are taken off first.
    pub fn put(
        &self,
        id: crate::ids::ProgramId,
        now: Option<(Arc<PassLink>, Vec<crate::control::Series>)>,
    ) {
        let mut on = self.on.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((link, values)) = on.remove(&id) {
            self.board.remove(&link);
            if let Some(g) = &self.series {
                g.retire_values(&values);
            }
        }
        if let Some((link, series)) = now {
            self.board.add(link.clone());
            let values = series.iter().map(|s| s.value.clone()).collect();
            if let Some(g) = &self.series {
                g.add(series);
            }
            on.insert(id, (link, values));
        }
    }

    /// Program `id` is taken off: its link and series go.
    pub fn forget(&self, id: crate::ids::ProgramId) {
        self.put(id, None);
    }

    /// The programs it holds a link and series for.
    pub fn programs(&self) -> usize {
        self.on.lock().map_or(0, |v| v.len())
    }
}

// ------------------------------------------------------------------ the decoder thread's side

/// Where an opted-in program's gate outputs go, and how it is labeled.
#[derive(Clone)]
pub struct PassSetup {
    /// The program's context (service, carrier, program, channel) for its wide events.
    pub ctx: tracing::Span,
    /// The program's service.
    pub service: String,
    /// The video gate's target and the queue to the hub (video not opted in: `None`).
    pub video: Option<(VideoTarget, SyncSender<PassVideo>)>,
    /// Each track's gate target and queue to the audio thread (`None`: not opted in).
    pub audio: Vec<Option<(AudioTarget, SyncSender<PassAudio>)>>,
    /// The gates' settings.
    pub cfg: GateConfig,
    /// Shared with the hub and the state API.
    pub link: Arc<PassLink>,
    /// The metrics.
    pub stats: PassStats,
    /// The program's video codec, for the state.
    pub vcodec: &'static str,
    /// Each track's codec, for the state.
    pub acodecs: Vec<&'static str>,
    /// What each track asks of the input (`crate::audio_routes`).
    pub tracks: Vec<TrackWant>,
    /// The program's source on air (`crate::source::SourceStats::source`: 1 live).
    pub source: Gauge,
    /// Where the program's frame clock shows the live input's pictures
    /// (`crate::source::SourceStats::placement`).
    pub placement: crate::source::Placement,
    /// the experiment's `pass_block_every_s`, `pass_block_for_s` (GUIDE §13): video passthrough
    /// is held off for `.1` ticks of every `.0`, from process time 0.
    pub block: Option<(u64, u64)>,
}

struct VideoSide {
    gate: VideoGate,
    tx: SyncSender<PassVideo>,
    backlog: VecDeque<PassVideo>,
    claims: Vec<ClaimInterval>,
    last: Vec<(String, u64)>,
}

struct AudioSide {
    gate: AudioGate,
    tx: SyncSender<PassAudio>,
    backlog: VecDeque<PassAudio>,
    last: Vec<(String, u64)>,
}

/// An opted-in program's gates, in its live input's decoder thread (module documentation).
pub struct PassPath {
    ctx: tracing::Span,
    service: String,
    video: Option<VideoSide>,
    audio: Vec<Option<AudioSide>>,
    link: Arc<PassLink>,
    stats: PassStats,
    vcodec: &'static str,
    acodecs: Vec<&'static str>,
    tracks: Vec<TrackWant>,
    source: Gauge,
    placement: crate::source::Placement,
    block: Option<(u64, u64)>,
    /// The program's map (its one owner).
    map: ProgramMap,
    /// The input announced a video stream.
    has_video: bool,
    /// The newest input time seen (27 MHz), for a map taken from the mapper.
    latest_in: Option<i64>,
    /// When the state was last made (process time).
    last_state: u64,
    /// Input sessions announced (and ended) so far: a map is of the session it was made in.
    epoch: u64,
    /// The video decoder gets what the video gate gives it (`DecoderFeed::WhenTranscoding`),
    /// not every packet.
    gated: bool,
    /// What the video gate gave the decoder and the decoder thread has not taken.
    decodes: Vec<tb_passthrough::DecodeAu>,
    /// Up to when (process time) the passed streams so far are shown: the decoded pictures
    /// of times before it are not on air (the encoder starts after it).
    passed_until: u64,
}

impl PassPath {
    /// The gates of a program (`Err` when a target cannot be worked with).
    pub fn new(s: PassSetup) -> Result<PassPath, tb_passthrough::ConfigError> {
        let video = match s.video {
            Some((t, tx)) => Some(VideoSide {
                gate: VideoGate::new("video", t, s.cfg.clone())?,
                tx,
                backlog: VecDeque::new(),
                claims: Vec::new(),
                last: Vec::new(),
            }),
            None => None,
        };
        let mut audio = Vec::new();
        for (k, a) in s.audio.into_iter().enumerate() {
            audio.push(match a {
                Some((t, tx)) => Some(AudioSide {
                    gate: AudioGate::new(&format!("audio.{}", k + 1), t, s.cfg.clone())?,
                    tx,
                    backlog: VecDeque::new(),
                    last: Vec::new(),
                }),
                None => None,
            });
        }
        Ok(PassPath {
            ctx: s.ctx,
            service: s.service,
            video,
            audio,
            link: s.link,
            stats: s.stats,
            vcodec: s.vcodec,
            acodecs: s.acodecs,
            tracks: s.tracks,
            source: s.source,
            placement: s.placement,
            block: s.block,
            map: ProgramMap::new(),
            has_video: false,
            latest_in: None,
            last_state: 0,
            epoch: 0,
            gated: s.cfg.decoder_feed == DecoderFeed::WhenTranscoding,
            decodes: Vec::new(),
            passed_until: 0,
        })
    }

    /// Whether a decoded picture presented at `at` (process time) falls in the time a passed
    /// stream is shown: no encoder codes it, so it is not late however late it comes (a
    /// group decoded again when passthrough ended, `DecoderFeed::WhenTranscoding`).
    pub fn passed_over(&self, at: u64) -> bool {
        at < self.passed_until
    }

    /// Whether the input's video reaches its decoder only through the video gate
    /// ([`PassPath::take_decodes`]): idle while it passes (`DecoderFeed::WhenTranscoding`).
    pub fn decoder_gated(&self) -> bool {
        self.gated && self.video.is_some()
    }

    /// Whether nothing passes and nothing waits to go: every gate is out of passthrough and
    /// every queue to the hub and the audio thread is empty (a detached input may end).
    pub fn idle(&self) -> bool {
        self.video
            .as_ref()
            .is_none_or(|v| v.gate.mode() != Mode::Passing && v.backlog.is_empty())
            && self
                .audio
                .iter()
                .flatten()
                .all(|a| a.gate.mode() != Mode::Passing && a.backlog.is_empty())
    }

    /// Whether the input's video passes now.
    pub fn video_passing(&self) -> bool {
        self.video
            .as_ref()
            .is_some_and(|v| v.gate.mode() == Mode::Passing)
    }

    /// The video packets the gate gives the decoder, with their arrival times (process
    /// time), in arrival order within each batch: everything while the program transcodes;
    /// at the end of a passthrough, its last released group and the group refused.
    pub fn take_decodes(&mut self) -> Vec<tb_passthrough::DecodeAu> {
        std::mem::take(&mut self.decodes)
    }

    /// The input announced its streams (a new session, or new streams within one).
    pub fn streams(&mut self, now: u64, list: &[StreamInfo]) {
        let now = Ticks27(now as i64);
        self.epoch += 1;
        self.forget_map(now);
        let video = list.iter().find(|i| i.codec.kind() == MediaKind::Video);
        self.has_video = video.is_some();
        if let Some(v) = self.video.as_mut() {
            match video {
                Some(info) => v.gate.start(now, info),
                None => v.gate.end(now),
            }
        }
        let inputs: Vec<InputAudio> = list
            .iter()
            .filter(|i| i.codec.kind() == MediaKind::Audio)
            .map(|i| InputAudio {
                index: i.index,
                language: i.language,
            })
            .collect();
        let routes = assign(&inputs, &self.tracks);
        for (k, a) in self.audio.iter_mut().enumerate() {
            let Some(a) = a else { continue };
            let info = routes
                .get(k)
                .copied()
                .flatten()
                .and_then(|s| list.iter().find(|i| i.index == s));
            match info {
                Some(info) => a.gate.start(now, info),
                None => a.gate.end(now),
            }
        }
    }

    /// One packet of the input at its arrival, with whether input was lost just before it.
    pub fn packet(&mut self, now: u64, p: &Packet, time_base: tb_media::Rational, loss: bool) {
        let t = Ticks27(now as i64);
        if let Some(pts) = p.pts.or(p.dts) {
            let t27 = time_base.rescale(pts, tb_media::Rational::MPEG_27M);
            self.latest_in = Some(self.latest_in.map_or(t27, |l| l.max(t27)));
        }
        if let Some(v) = self.video.as_mut() {
            v.gate.push(t, p, t, loss);
        }
        for a in self.audio.iter_mut().flatten() {
            a.gate.push(t, p, t, loss);
        }
    }

    /// The decoded sound of an input audio stream that feeds the tracks `tracks` (their
    /// indexes), the first sample at input time `pts` (27 MHz), at `rate` Hz: measured by
    /// each opted-in track's gate whose dialnorm policy is measured
    /// (`tb_passthrough::AudioGate::measure`). Only 48 kHz is measured (no other rate passes).
    pub fn decoded_audio(&mut self, tracks: &[usize], pts: i64, planes: &[Vec<f32>], rate: u32) {
        if rate != 48_000 {
            return;
        }
        let refs: Vec<&[f32]> = planes.iter().map(Vec::as_slice).collect();
        for &k in tracks {
            if let Some(Some(a)) = self.audio.get_mut(k) {
                a.gate.measure(pts, &refs);
            }
        }
    }

    /// The input's session ended.
    pub fn end(&mut self, now: u64) {
        let now = Ticks27(now as i64);
        self.epoch += 1;
        if let Some(v) = self.video.as_mut() {
            v.gate.end(now);
        }
        for a in self.audio.iter_mut().flatten() {
            a.gate.end(now);
        }
        self.forget_map(now);
    }

    /// The program's map is gone (a new session): every stream anchors anew.
    fn forget_map(&mut self, _now: Ticks27) {
        self.map.forget();
        if let Some(v) = self.video.as_mut() {
            v.gate.set_map(None);
        }
        for a in self.audio.iter_mut().flatten() {
            a.gate.set_map(None);
        }
    }

    /// The map the input's mapper is to be held to now (with [`PIN_BIAS`]; `Some(None)`: let
    /// go), when the decoder side has reached the input session the map was made in
    /// (`decoded`: the sessions it has seen announced and ended); `None`: leave it as it is.
    pub fn pin(&self, decoded: u64) -> Option<Option<(Ticks27, Ticks27)>> {
        if decoded != self.epoch {
            return None;
        }
        Some(
            self.map
                .pin()
                .map(|m| (Ticks27(m.input), Ticks27(m.output.0 - PIN_BIAS))),
        )
    }

    /// The mapper's session ended while it was held to the program's map (its depth, a
    /// jump, a stall): the program anchors anew.
    pub fn mapper_ended(&mut self, now: u64) {
        let now = Ticks27(now as i64);
        if self.map.pin().is_some() {
            self.reanchor_all(
                now,
                "the decoded input's session ended on the program's map",
            );
        }
    }

    /// Every stream anchors anew: the video gate at its next closed group (on its arrival),
    /// the audio gates on the map that gives.
    fn reanchor_all(&mut self, now: Ticks27, why: &str) {
        self.map.pictures_moved();
        let r = || Reason::gate(Rule::Reanchor, why.to_owned(), "one map for the program");
        if let Some(v) = self.video.as_mut() {
            v.gate.set_map(None);
            v.gate.reanchor(now, r());
        }
        for a in self.audio.iter_mut().flatten() {
            a.gate.reanchor(now, r());
        }
    }

    /// Time passes: the gates' deadlines, the blocks of the server, the program's map, and
    /// what the gates asked for goes where it belongs. `mapper` is the input's (the program's
    /// map while the video gate has no run), `decoded` the input sessions the decoder side has
    /// seen announced and ended (the mapper's map is of the input's session only when they
    /// agree).
    pub fn tick(&mut self, now: u64, mapper: &tb_timeline::Mapper, decoded: u64) {
        let t = Ticks27(now as i64);
        // blocks: the source on air, the hub's refusal, the backlogs
        // (a block is said only when it ends passthrough or keeps a compliant stream off: a
        // stream waiting at startup for its input to go on air is not news)
        let source = match self.source.get() {
            1 => None,
            2 => Some("the standby input is on air"),
            3 => Some("the slate is on air"),
            _ => Some("the live input is not on air yet"),
        }
        .map(|s| Reason::gate(Rule::SourceNotLive, s, "the live input on air"));
        let refused = self.link.refused_until.load(Ordering::Relaxed) > now;
        if let Some(v) = self.video.as_mut() {
            v.gate.tick(t);
            let block = if source.is_some() {
                source.clone()
            } else if refused {
                Some(Reason::gate(
                    Rule::SwitchRefused,
                    "the hub had given the encoder a later picture than the plan's last",
                    "a plan the hub receives before its encoder's last picture",
                ))
            } else if v.backlog.len() > BACKLOG_MAX / 2 {
                Some(Reason::gate(
                    Rule::Backlog,
                    format!("{} messages waiting for the hub", v.backlog.len()),
                    format!("at most {}", BACKLOG_MAX / 2),
                ))
            } else if let Some((every, len)) = self.block
                && now % every.max(1) < len
            {
                Some(Reason::gate(
                    Rule::Experiment,
                    format!(
                        "experiment: blocks passthrough {} s of every {} s",
                        len / HZ,
                        every / HZ
                    ),
                    "no experiment",
                ))
            } else {
                None
            };
            v.gate.set_block(t, block);
        }
        self.sync_map(mapper, decoded);
        let (lo, hi) = self.pictures(now);
        let waiting = self.map.now().is_none();
        for a in self.audio.iter_mut().flatten() {
            let block = if source.is_some() {
                source.clone()
            } else if a.backlog.len() > BACKLOG_MAX / 2 {
                Some(Reason::gate(
                    Rule::Backlog,
                    format!("{} frames waiting for the audio thread", a.backlog.len()),
                    format!("at most {}", BACKLOG_MAX / 2),
                ))
            } else if waiting && self.has_video {
                Some(Reason::gate(
                    Rule::Reanchor,
                    "the program's map is not known yet",
                    "sound anchored on the program's map",
                ))
            } else {
                None
            };
            a.gate.set_block(t, block);
            a.gate.set_placement(Ticks27(lo), Ticks27(hi));
        }
        self.drain(t);
        if now >= self.last_state + HZ / 4 {
            let dt = if self.last_state == 0 {
                0
            } else {
                (now - self.last_state) / 27_000
            };
            self.last_state = now;
            self.publish(now, dt);
        }
    }

    /// Where the program's pictures are shown against their places on the program's map now,
    /// the least and the greatest offset (27 MHz ticks): passed pictures exactly there (the
    /// video passes); the encoder's where the frame clock put them in the last second or two
    /// (`crate::source::Placement`), less [`PIN_BIAS`] (the decoded pictures are mapped that
    /// much earlier than the program's map); unknown (no picture of the live input shown for
    /// two seconds), as if exactly there.
    fn pictures(&self, now: u64) -> (i64, i64) {
        if self.video_passing() {
            return (0, 0);
        }
        match self.placement.get() {
            Some((lo, hi, at)) if now.saturating_sub(at) < 2 * HZ => {
                (lo.saturating_sub(PIN_BIAS), hi.saturating_sub(PIN_BIAS))
            }
            _ => (0, 0),
        }
    }

    /// The program's map now ([`ProgramMap`]), given to every gate: the video gate anchors
    /// its next run on the pictures' map (none: on its arrival); the audio gates anchor on the
    /// map now and keep their runs while their sound is within the lip-sync window of it.
    fn sync_map(&mut self, mapper: &tb_timeline::Mapper, decoded: u64) {
        let decoded_map = self
            .latest_in
            .filter(|_| decoded == self.epoch)
            .and_then(|i| {
                mapper.map(Ticks27(i)).map(|o| InputMap {
                    input: i,
                    // (a pinned mapper is PIN_BIAS early: the program's map is the pin's)
                    output: Ticks27(o.0.saturating_add(PIN_BIAS)),
                })
            });
        let now = self
            .map
            .update(self.video.as_ref().map(|v| &v.gate), decoded_map);
        if let Some(v) = self.video.as_mut() {
            v.gate.set_map(self.map.pin());
        }
        for a in self.audio.iter_mut().flatten() {
            a.gate.set_map(now);
        }
    }

    /// What the gates asked for: releases and switches to the hub and the tracks, events to
    /// the log; a slip of one stream re-anchors the program.
    fn drain(&mut self, now: Ticks27) {
        let mut reanchor: Option<String> = None;
        if let Some(v) = self.video.as_mut() {
            let mut released = false;
            while let Some(o) = v.gate.poll() {
                match o {
                    VideoOutput::Release(aus) => {
                        released = true;
                        v.backlog.push_back(PassVideo::Release(aus));
                    }
                    VideoOutput::Switch(plan) => {
                        if let SwitchPlan::ToEncoder {
                            passthrough_end, ..
                        } = plan
                        {
                            self.passed_until =
                                self.passed_until.max(passthrough_end.0.max(0) as u64);
                        }
                        v.backlog.push_back(PassVideo::Switch(plan));
                    }
                    // (with DecoderFeed::Always the decoder has every packet already)
                    VideoOutput::Decode(d) => {
                        if self.gated {
                            self.decodes.extend(d);
                        }
                    }
                    VideoOutput::Event(ev) => {
                        // The input is no longer where the map has it: its clock left the
                        // slip bounds, or it stalled (a group late or incomplete). The next
                        // run anchors afresh on its arrival, not on the old map, which would
                        // have it late again; every stream follows the new map.
                        let moved = ev.reasons.iter().any(|r| {
                            matches!(
                                r.rule.id.as_str(),
                                "PT-SLIP-SHALLOW" | "PT-SLIP-DEEP" | "PT-LATE" | "PT-INCOMPLETE"
                            )
                        });
                        if moved {
                            v.gate.set_map(None);
                            self.map.pictures_moved();
                        }
                        log_event(&self.ctx, &self.service, self.vcodec, &ev);
                        if let Some(m) = self.stats.video.as_ref() {
                            m.event(&ev);
                        }
                    }
                }
            }
            if released {
                let c = v.gate.claims();
                if c != v.claims {
                    v.claims = c.clone();
                    v.backlog.push_back(PassVideo::Claims(c));
                }
            }
            self.stats.claim_bps.set(
                v.gate
                    .claims()
                    .iter()
                    .filter(|c| c.until.0 > now.0)
                    .map(|c| c.rate.es_bps)
                    .max()
                    .unwrap_or(0),
            );
            while let Some(m) = v.backlog.pop_front() {
                match v.tx.try_send(m) {
                    Ok(()) => {}
                    Err(TrySendError::Full(m)) => {
                        v.backlog.push_front(m);
                        break;
                    }
                    Err(TrySendError::Disconnected(_)) => {
                        v.backlog.clear();
                        break;
                    }
                }
            }
            if v.backlog.len() > BACKLOG_MAX {
                // the hub has stopped taking: what waits is not on air anyway
                v.backlog.clear();
            }
        }
        for (k, slot) in self.audio.iter_mut().enumerate() {
            let Some(a) = slot else { continue };
            while let Some(o) = a.gate.poll() {
                match o {
                    AudioOutput::Release(f) => a.backlog.push_back(PassAudio::Frame(f)),
                    AudioOutput::Switch(s) => a.backlog.push_back(PassAudio::Switch(s)),
                    AudioOutput::Decode(_) => {}
                    AudioOutput::Event(ev) => {
                        // the sound left the map (its clock, or it stalled): the program
                        // anchors anew, the pictures with it (one producer, one clock)
                        if let Some(r) = ev
                            .reasons
                            .iter()
                            .find(|r| matches!(r.rule.id.as_str(), "PT-A-SLIP" | "PT-A-LATE"))
                        {
                            reanchor = Some(format!("audio.{}: {}", k + 1, r.rule.id));
                        }
                        let codec = self.acodecs.get(k).copied().unwrap_or("ac3");
                        log_event(&self.ctx, &self.service, codec, &ev);
                        if let Some(Some(m)) = self.stats.audio.get(k) {
                            m.event(&ev);
                        }
                    }
                }
            }
            while let Some(m) = a.backlog.pop_front() {
                match a.tx.try_send(m) {
                    Ok(()) => {}
                    Err(TrySendError::Full(m)) => {
                        a.backlog.push_front(m);
                        break;
                    }
                    Err(TrySendError::Disconnected(_)) => {
                        a.backlog.clear();
                        break;
                    }
                }
            }
            if a.backlog.len() > BACKLOG_MAX {
                a.backlog.clear();
            }
        }
        if let Some(why) = reanchor {
            // the sound's clock left its bounds: the pictures' is the same producer's
            self.reanchor_all(now, &why);
        }
    }

    /// The state API's and the metrics' picture of every opted-in stream.
    fn publish(&mut self, now: u64, dt: u64) {
        let mut v = Vec::new();
        let service = self.service.clone();
        let state = |stream: String, codec: &str, st: tb_passthrough::Status| StreamState {
            service: service.clone(),
            stream,
            codec: codec.to_owned(),
            mode: st.mode.name(),
            for_s: now.saturating_sub(st.since.0.max(0) as u64) as f64 / HZ as f64,
            compliant_for_ms: st.compliant_for.0 / 27_000,
            needed_ms: st.needed.0 / 27_000,
            slack_ms: st.slack.map(|s| s.0 / 27_000),
            drift_ms: st.drift.map(|s| s.0 / 27_000),
            sync_ms: st.sync.map(|s| (s.0 as f64 / 2_700.0).round() / 10.0),
            pictures_ms: st
                .placement
                .map(|(lo, hi)| [lo, hi].map(|t| (t.0 as f64 / 2_700.0).round() / 10.0)),
            dialnorm: st.loudness.map(|l| l.dialnorm),
            loudness_lkfs: st
                .loudness
                .and_then(|l| l.lkfs)
                .map(|v| (v * 10.0).round() / 10.0),
            loudness_gated_s: st.loudness.map(|l| l.gated_s),
            loudness: st.loudness.map(|l| match l.verdict {
                tb_passthrough::Verdict::Pending => "pending",
                tb_passthrough::Verdict::Agrees => "agrees",
                tb_passthrough::Verdict::Disagrees => "disagrees",
            }),
            reasons: reasons(&st.reasons),
            counts: [
                st.stats.units_seen,
                st.stats.units_compliant,
                st.stats.units_refused,
                st.stats.units_released,
                st.stats.slips,
            ],
        };
        if let Some(g) = self.video.as_mut() {
            let st = g.gate.status();
            if let Some(m) = self.stats.video.as_ref() {
                m.status(&st, dt, st.stats.units_released, &mut g.last);
            }
            v.push(state("video".to_owned(), self.vcodec, st));
        }
        for (k, a) in self.audio.iter_mut().enumerate() {
            let Some(a) = a else { continue };
            let st = a.gate.status();
            if let Some(Some(m)) = self.stats.audio.get(k) {
                m.status(&st, dt, st.stats.units_released, &mut a.last);
            }
            let codec = self.acodecs.get(k).copied().unwrap_or("ac3");
            v.push(state(format!("audio.{}", k + 1), codec, st));
        }
        if let Ok(mut s) = self.link.state.lock() {
            *s = v;
        }
    }
}

/// One `passthrough.mode` wide event: the change, the program's context, every field of
/// every reason. Leaving passthrough and refusals are WARN, the rest INFO.
pub fn log_event(ctx: &tracing::Span, service: &str, codec: &str, ev: &ModeEvent) {
    let w = tb_telemetry::Wide::child_of(ctx, "passthrough.mode")
        .with("service", service)
        .with("stream", ev.stream.clone())
        .with("codec", codec)
        .with("from", ev.from.name())
        .with("to", ev.to.name())
        .with("cause", ev.cause.name())
        .with("compliant_for_ms", ev.compliant_for.0 / 27_000)
        .with("needed_ms", ev.needed.0 / 27_000)
        .with("reasons", ev.reasons.len())
        .with("units_seen", ev.stats.units_seen)
        .with("units_refused", ev.stats.units_refused)
        .with("units_released", ev.stats.units_released)
        .with("slips", ev.stats.slips)
        .with("message", ev.to_string());
    for (i, r) in ev.reasons.iter().enumerate() {
        let k = |f: &str| format!("reason.{i}.{f}");
        w.set(k("rule"), r.rule.id.clone());
        w.set(k("source"), r.rule.source.name());
        w.set(k("clause"), r.rule.clause.clone());
        w.set(k("observed"), r.observed.clone());
        w.set(k("required"), r.required.clone());
        if let Some(g) = r.at.group {
            w.set(k("group"), g);
        }
        if let Some(a) = r.at.au {
            w.set(k("au"), a);
        }
        if let Some(g) = r.last.group.filter(|g| Some(*g) != r.at.group) {
            w.set(k("last_group"), g);
        }
        w.set(k("count"), r.count);
    }
    let down = ev.from == Mode::Passing && ev.to != Mode::Passing;
    // (a block while not passing is the server holding off: the program's own state)
    let refusal = matches!(ev.cause, Cause::Refused | Cause::Ineligible | Cause::Slip);
    w.level(if down || (refusal && !ev.reasons.is_empty()) {
        tracing::Level::WARN
    } else {
        tracing::Level::INFO
    });
    w.emit();
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

    use std::sync::mpsc::{Receiver, sync_channel};

    use tb_media::{CodecId, Rational, StreamIndex};
    use tb_timeline::{Mapper, MapperConfig};

    use super::*;

    const MS: u64 = 27_000;

    fn video_target() -> VideoTarget {
        VideoTarget {
            h264_widths: Vec::new(),
            display_aspect: None,
            codec: VideoCodec::Mpeg2,
            width: 1280,
            height: 720,
            scan: Scan::Progressive,
            frame_rate: (60_000, 1_001),
            max_bps: 10_000_000,
            max_buffer_delay: Ticks27::from_secs(1),
            h264_profile_idc: 100,
            h264_level_idc: 40,
            m2v_profile: tb_m2v_verify::Profile::A53,
            max_group: Ticks27::from_secs(1),
            sidecar_captions: false,
            origin: Ticks27(0),
            encoder_buffer_delay: Ticks27::from_ms(500),
            encoder_rap_slack: None,
            rx_bps: 96_000_000,
            pcr_ms: 30,
            m2v_vbv_delay: tb_passthrough::VbvDelay::Accept,
        }
    }

    fn audio_target() -> AudioTarget {
        AudioTarget {
            codec: tb_passthrough::AudioCodec::Ac3,
            max_bps: 192_000,
            layout: tb_passthrough::Layout::Stereo,
            dialnorm: tb_passthrough::DialnormPolicy::Exactly(24),
            service: tb_ac3::broadcast::ServiceType::DigitalTelevision,
            origin: Ticks27(0),
            lead: Ticks27::from_ms(40),
            described: tb_passthrough::Described {
                rate: tb_passthrough::DescribedRate::AtMost(448_000),
                bsmod: 0,
                channels: tb_passthrough::DescribedChannels::AtMost(6),
            },
        }
    }

    fn ac3_frames(n: usize) -> Vec<Vec<u8>> {
        use tb_ac3::{AudioCodingMode, BitRate, Config, Encoder};
        let cfg = Config::new(AudioCodingMode::STEREO, false, BitRate::Kbps192).unwrap();
        let mut enc = Encoder::new(cfg);
        (0..n)
            .map(|k| {
                let s: Vec<f32> = (0..1536)
                    .map(|i| ((k * 1536 + i) as f32 * 0.05).sin() * 0.1)
                    .collect();
                enc.encode_frame(&[&s, &s]).unwrap().to_vec()
            })
            .collect()
    }

    fn stream(index: u16, codec: CodecId) -> StreamInfo {
        StreamInfo {
            index: StreamIndex(index),
            codec,
            time_base: Rational::MPEG_90K,
            extradata: Vec::new(),
            video: Default::default(),
            audio: Default::default(),
            language: None,
        }
    }

    fn path(source: u64) -> (PassPath, Receiver<PassAudio>) {
        let (vtx, _vrx) = sync_channel(1 << 16);
        let (atx, arx) = sync_channel(1 << 16);
        let gauge = Gauge::default();
        gauge.set(source);
        let p = PassPath::new(PassSetup {
            ctx: tracing::Span::none(),
            service: "t".into(),
            video: Some((video_target(), vtx)),
            audio: vec![Some((audio_target(), atx))],
            cfg: GateConfig::default(),
            link: Arc::new(PassLink::default()),
            stats: PassStats::default(),
            vcodec: "mpeg2",
            acodecs: vec!["ac3"],
            tracks: vec![TrackWant {
                language: *b"eng",
                input_track: None,
                wide: false,
            }],
            source: gauge,
            placement: crate::source::Placement::default(),
            block: None,
        })
        .unwrap();
        (p, arx)
    }

    /// The video gate never has a run (its stream is eligible but brings no group it can
    /// verify, as when every group is refused); the sound is compliant. The program's map is
    /// then the mapper's, and the sound passes after the hysteresis on it.
    #[test]
    fn sound_passes_while_the_video_gate_never_has_a_run() {
        let (mut p, arx) = path(1);
        let list = [stream(1, CodecId::Mpeg2Video), stream(2, CodecId::Ac3)];
        let start = 10 * HZ;
        p.streams(start, &list);
        let mut mapper = Mapper::new(MapperConfig::default());
        let frames = ac3_frames(8);
        // 40 s: a video packet every 16 ms of bytes with no start code, an AC-3 frame every
        // 32 ms; the decoder side has the pictures 2.5 s after they arrive
        let mut passing_at = None;
        for ms in 0..40_000u64 {
            let now = start + ms * MS;
            let pts = (ms * 90) as i64;
            if ms % 16 == 0 {
                let v = Packet {
                    stream: StreamIndex(1),
                    pts: Some(pts),
                    dts: Some(pts),
                    duration: None,
                    keyframe: false,
                    data: vec![0xAA; 100],
                };
                p.packet(now, &v, Rational::MPEG_90K, false);
                if ms >= 2_500 {
                    let i = ((ms - 2_500) * 90 * 300) as i64;
                    mapper.frame(Ticks27(i), Ticks27(now as i64), true);
                }
            }
            if ms % 32 == 0 {
                let a = Packet {
                    stream: StreamIndex(2),
                    pts: Some(pts),
                    dts: Some(pts),
                    duration: None,
                    keyframe: true,
                    data: frames[(ms / 32) as usize % frames.len()].clone(),
                };
                p.packet(now, &a, Rational::MPEG_90K, false);
            }
            p.tick(now, &mapper, 1);
            while let Ok(m) = arx.try_recv() {
                if let PassAudio::Switch(AudioSwitch::ToPassthrough { .. }) = m {
                    passing_at.get_or_insert(ms);
                }
            }
        }
        let at = passing_at.expect("the sound passes");
        // the map is known once the decoder side has its first picture (2.5 s); the
        // hysteresis is 10 s
        assert!((10_000..14_000).contains(&at), "{at}");
        let a = p.audio[0].as_ref().unwrap();
        assert_eq!(a.gate.mode(), Mode::Passing);
        let e = a.gate.status().sync.unwrap().0;
        assert!((-15 * 27_000..=45 * 27_000).contains(&e), "{e}");
    }

    /// the experiment's `pass_block_every_s`, `pass_block_for_s`: the video gate is held off in
    /// the first part of every period and free in the rest; the sound is not held.
    #[test]
    fn an_experiment_blocks_video_passthrough_on_its_schedule() {
        let (mut p, _arx) = path(1);
        p.block = Some((30 * HZ, 10 * HZ));
        let mapper = Mapper::new(MapperConfig::default());
        for (s, blocked) in [(61, true), (69, true), (70, false), (89, false), (90, true)] {
            p.tick(s * HZ, &mapper, 1);
            let v = p.video.as_ref().unwrap();
            assert_eq!(v.gate.blocked(), blocked, "{s} s");
            assert!(!p.audio[0].as_ref().unwrap().gate.blocked(), "{s} s");
        }
    }
}
