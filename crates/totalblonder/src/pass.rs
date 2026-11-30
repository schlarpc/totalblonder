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
//!   each input feeds one program in one role (the configuration refuses an input used twice),
//!   so a program's gates see exactly its input. The standby input and the slate are always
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
//! - **One timeline.** The video gate anchors its runs; the mapper is pinned to the video
//!   gate's map ([`tb_timeline::Mapper::pin`]) and the audio gates anchor on it, so decoded and
//!   passed pictures and sound are on one map. A slip of either stream re-anchors the
//!   program: the video gate anchors afresh, and every stream that ran on the old map anchors
//!   again ([`tb_passthrough::Rule::Reanchor`]).
//! - **The switch execution, the statmux and the pacing** are the hub's (`video.rs`,
//!   `encode::pass`); the audio frame switch is the audio thread's.
//! - **Blocks**: the program's source on air is not its live input (`PT-SOURCE`), the hub
//!   could not carry out a switch in time (`PT-SWITCH-REFUSED`), the queue to the hub or a
//!   track is behind (`PT-BACKLOG`), an audio stream waits for the video's map
//!   (`PT-REANCHOR`).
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
    GateConfig, InputMap, Mode, ModeEvent, Reason, ReleasedAu, ReleasedFrame, Rule, Scan,
    SwitchPlan, VideoCodec, VideoGate, VideoOutput, VideoTarget,
};
use tb_timeline::Ticks27;

use crate::audio_routes::{InputAudio, TrackWant, assign};
use crate::config::{AudioPlan, CodecPlan, PassPlan, ProgramPlan};
use crate::control::{Registry, Value};
use crate::metrics::{Counter, Gauge};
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
        m2v_profile: tb_m2v_verify::Profile::A53,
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
    /// The hold's slack at the last verified unit, ms.
    pub slack_ms: Gauge,
    /// How much deeper the hold is than at its run's start, ms (0 when shallower).
    pub deeper_ms: Gauge,
    /// How much shallower, ms (0 when deeper).
    pub shallower_ms: Gauge,
    /// Units (groups, frames) released.
    pub released: Counter,
}

/// The causes of a mode change, in the order of [`StreamMetrics::switches`].
pub const CAUSES: [Cause; 9] = [
    Cause::Ineligible,
    Cause::Eligible,
    Cause::Refused,
    Cause::Cleared,
    Cause::Compliant,
    Cause::Slip,
    Cause::InputEnded,
    Cause::StreamChanged,
    Cause::Blocked,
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
            Value::Gauge(m.slack_ms.clone()),
        );
        reg.add(
            "passthrough_hold_deeper_ms",
            l(),
            Value::Gauge(m.deeper_ms.clone()),
        );
        reg.add(
            "passthrough_hold_shallower_ms",
            l(),
            Value::Gauge(m.shallower_ms.clone()),
        );
        reg.add(
            "passthrough_released_total",
            l(),
            Value::Counter(m.released.clone()),
        );
        m
    }

    /// Counts an event: the cause, and every reason that refused (its count since the last
    /// event of the stream).
    fn event(&self, ev: &ModeEvent, last: &mut Vec<(String, u64)>) {
        if let Some(c) = CAUSES
            .iter()
            .position(|c| *c == ev.cause)
            .and_then(|i| self.switches.get(i))
        {
            c.inc();
        }
        for r in &ev.reasons {
            let before = last
                .iter()
                .find(|(id, _)| *id == r.rule.id)
                .map_or(0, |x| x.1);
            let n = if r.count >= before {
                r.count - before
            } else {
                r.count
            };
            let c = self
                .refusals
                .iter()
                .find(|(id, _)| *id == r.rule.id)
                .or_else(|| self.refusals.last())
                .map(|x| &x.1);
            if let Some(c) = c {
                c.add(n);
            }
        }
        *last = ev
            .reasons
            .iter()
            .map(|r| (r.rule.id.clone(), r.count))
            .collect();
    }

    /// The gate's state now: mode, depth, counters; `dt` milliseconds of the mode.
    fn status(&self, st: &tb_passthrough::Status, dt: u64, released: u64) {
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
    /// How many groups (frames) it was seen in.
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
    /// The program's map: the video gate's run map, or the mapper's when video does not pass.
    map: Option<InputMap>,
    /// The input announced a video stream.
    has_video: bool,
    /// The newest input time seen (27 MHz), for a map taken from the mapper.
    latest_in: Option<i64>,
    /// When the state was last made (process time).
    last_state: u64,
    /// A stream slipped: the program anchors anew, and the sound waits for the new map.
    stale: bool,
    /// Half a frame period of the program: maps closer than this are one map.
    half_period: i64,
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

/// The offset of a map: output time less input time.
fn offset(m: &InputMap) -> i64 {
    m.output.0 - m.input
}

impl PassPath {
    /// The gates of a program (`Err` when a target cannot be worked with).
    pub fn new(s: PassSetup) -> Result<PassPath, tb_passthrough::ConfigError> {
        let half_period = s
            .video
            .as_ref()
            .and_then(|(t, _)| t.period())
            .map_or(HZ as i64 / 120, |p| p / 2);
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
            map: None,
            has_video: false,
            latest_in: None,
            last_state: 0,
            stale: false,
            half_period,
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
        self.map = None;
        self.stale = false;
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
        let Some(v) = self.video.as_ref() else {
            return Some(None);
        };
        if v.gate.mode() == Mode::Ineligible {
            return Some(None);
        }
        Some(
            self.map
                .map(|m| (Ticks27(m.input), Ticks27(m.output.0 - PIN_BIAS))),
        )
    }

    /// The mapper's session ended while it was held to the program's map (its depth, a
    /// jump, a stall): the program anchors anew.
    pub fn mapper_ended(&mut self, now: u64) {
        let now = Ticks27(now as i64);
        if self.map.is_some() {
            self.reanchor_all(
                now,
                "the decoded input's session ended on the program's map",
            );
        }
    }

    /// Every stream anchors anew: the video gate at its next closed group (on its arrival),
    /// the audio gates on the map that gives.
    fn reanchor_all(&mut self, now: Ticks27, why: &str) {
        self.stale = true;
        let r = || Reason::gate(Rule::Reanchor, why.to_owned(), "one map for the program");
        if let Some(v) = self.video.as_mut() {
            v.gate.set_map(None);
            v.gate.reanchor(now, r());
        }
        for a in self.audio.iter_mut().flatten() {
            a.gate.set_map(None);
            a.gate.reanchor(now, r());
        }
    }

    /// Time passes: the gates' deadlines, the blocks of the server, the program's map, and
    /// what the gates asked for goes where it belongs. `mapper` is the input's (read for the
    /// map of a program whose video does not pass).
    pub fn tick(&mut self, now: u64, mapper: &tb_timeline::Mapper) {
        let t = Ticks27(now as i64);
        // blocks: the source on air, the hub's refusal, the backlogs
        let live = self.source.get() == 1;
        let refused = self.link.refused_until.load(Ordering::Relaxed) > now;
        if let Some(v) = self.video.as_mut() {
            v.gate.tick(t);
            let block = if !live {
                Some(Reason::gate(
                    Rule::SourceNotLive,
                    match self.source.get() {
                        2 => "the standby input is on air",
                        3 => "the slate is on air",
                        _ => "the live input is not on air yet",
                    },
                    "the live input on air",
                ))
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
            } else {
                None
            };
            v.gate.set_block(t, block);
        }
        self.sync_map(t, mapper);
        let waiting = self.map.is_none() || self.stale;
        let video_ok = self
            .video
            .as_ref()
            .is_some_and(|v| v.gate.mode() != Mode::Ineligible);
        for a in self.audio.iter_mut().flatten() {
            let block = if !live {
                Some(Reason::gate(
                    Rule::SourceNotLive,
                    "the live input is not on air",
                    "the live input on air",
                ))
            } else if a.backlog.len() > BACKLOG_MAX / 2 {
                Some(Reason::gate(
                    Rule::Backlog,
                    format!("{} frames waiting for the audio thread", a.backlog.len()),
                    format!("at most {}", BACKLOG_MAX / 2),
                ))
            } else if waiting && (video_ok || self.has_video) {
                Some(Reason::gate(
                    Rule::Reanchor,
                    "the program's map is not known yet",
                    "sound anchored on the pictures' map",
                ))
            } else {
                None
            };
            a.gate.set_block(t, block);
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

    /// The program's map: the video gate's run map when video is eligible (the first, or a
    /// new one after a slip); else the mapper's. Streams anchored on another map anchor again.
    fn sync_map(&mut self, now: Ticks27, mapper: &tb_timeline::Mapper) {
        let video_map = self
            .video
            .as_ref()
            .filter(|v| v.gate.mode() != Mode::Ineligible)
            .map(|v| v.gate.map());
        let video_driven = video_map.is_some();
        // maps closer than this are one map: half a frame for the video's (a new run on the
        // same line rounds to the grid), 8 ms for the mapper's (half an audio frame's worth
        // of a lock's move or of a following map's drift)
        let period = if video_driven {
            self.half_period
        } else {
            8 * 27_000
        };
        let new = match video_map {
            // eligible video: its run's map, once it has one; between runs the last one
            Some(Some(m)) => Some(m),
            Some(None) => None,
            // no video gate, or an ineligible stream: the mapper's line, if it has a session
            None => self.latest_in.and_then(|i| {
                mapper.map(Ticks27(i)).map(|o| InputMap {
                    input: i,
                    output: o,
                })
            }),
        };
        let Some(new) = new else { return };
        if video_driven {
            self.stale = false;
        }
        let moved = match &self.map {
            None => true,
            Some(m) => (offset(m) - offset(&new)).abs() > period,
        };
        if !moved {
            return;
        }
        self.map = Some(new);
        if let Some(v) = self.video.as_mut()
            && video_map.is_some()
        {
            v.gate.set_map(Some(new));
        }
        for a in self.audio.iter_mut().flatten() {
            a.gate.set_map(Some(new));
            // a run anchored on another map, or on its arrival before there was one
            let on = a.gate.anchored_on();
            if a.gate.running() && on.is_none_or(|m| (offset(&m) - offset(&new)).abs() > period) {
                let why = match on {
                    Some(m) => format!(
                        "the program's map moved by {:.1} ms",
                        (offset(&new) - offset(&m)) as f64 / 27_000.0
                    ),
                    None => "anchored on its arrival before the program's map was known".into(),
                };
                a.gate.reanchor(
                    now,
                    Reason::gate(Rule::Reanchor, why, "sound anchored on the pictures' map"),
                );
            }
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
                            self.stale = true;
                        }
                        log_event(&self.ctx, &self.service, self.vcodec, &ev);
                        if let Some(m) = self.stats.video.as_ref() {
                            m.event(&ev, &mut v.last);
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
                            m.event(&ev, &mut a.last);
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
    fn publish(&self, now: u64, dt: u64) {
        let mut v = Vec::new();
        let state = |stream: String, codec: &str, st: tb_passthrough::Status| StreamState {
            service: self.service.clone(),
            stream,
            codec: codec.to_owned(),
            mode: st.mode.name(),
            for_s: now.saturating_sub(st.since.0.max(0) as u64) as f64 / HZ as f64,
            compliant_for_ms: st.compliant_for.0 / 27_000,
            needed_ms: st.needed.0 / 27_000,
            slack_ms: st.slack.map(|s| s.0 / 27_000),
            drift_ms: st.drift.map(|s| s.0 / 27_000),
            reasons: reasons(&st.reasons),
            counts: [
                st.stats.units_seen,
                st.stats.units_compliant,
                st.stats.units_refused,
                st.stats.units_released,
                st.stats.slips,
            ],
        };
        if let Some(g) = self.video.as_ref() {
            let st = g.gate.status();
            if let Some(m) = self.stats.video.as_ref() {
                m.status(&st, dt, st.stats.units_released);
            }
            v.push(state("video".to_owned(), self.vcodec, st));
        }
        for (k, a) in self.audio.iter().enumerate() {
            let Some(a) = a else { continue };
            let st = a.gate.status();
            if let Some(Some(m)) = self.stats.audio.get(k) {
                m.status(&st, dt, st.stats.units_released);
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
