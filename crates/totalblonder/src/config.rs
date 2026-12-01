//! The configuration file (SPEC §13.2): TOML, unknown keys refused, validated as a whole into a
//! [`Plant`] before anything starts. Every rule that can be checked without running is checked
//! here, so the runtime only meets valid configurations.

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;

use serde::Deserialize;
use tb_mux::{QAM256_PAYLOAD, TsRate, ts_rate_for};
use tb_output::frame::PerDatagram;
use tb_psip::build::GuideConfig;
use tb_psip::descriptor::{
    Ac3Descriptor, CaptionKind, CaptionService, Eac3Descriptor, ServiceNumber,
};
use tb_psip::gps::{DstRule, LeapSeconds};
use tb_psip::lineup::{
    Audio, AudioCodec, Carrier, Channel, ChannelNumber, EsPid, EtmLocation, Program, ProgramNumber,
    ServiceType, SourceId, Video, VideoCodec,
};
use tb_psip::text::{Lang, Mss, ShortName};

/// A configuration that cannot run; the text says why.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The file does not parse.
    #[error("parse: {0}")]
    Parse(#[from] toml::de::Error),
    /// A rule is broken.
    #[error("{0}")]
    Rule(String),
    /// A table cannot be built from the lineup.
    #[error("lineup: {0}")]
    Lineup(#[from] tb_psip::Error),
}

fn rule(s: impl Into<String>) -> ConfigError {
    ConfigError::Rule(s.into())
}

// ------------------------------------------------------------------ the file's schema

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    output: OutputFile,
    #[serde(default)]
    psip: PsipFile,
    #[serde(default)]
    video: VideoFile,
    #[serde(default)]
    control: ControlFile,
    #[serde(default)]
    state: StateFileKeys,
    #[serde(default)]
    statmux: StatmuxFile,
    #[serde(default)]
    overload: OverloadFile,
    #[serde(default)]
    passthrough: PassthroughFile,
    device: Option<DeviceFile>,
    #[serde(default)]
    telemetry: TelemetryFile,
    #[serde(default, rename = "carrier")]
    carriers: Vec<CarrierFile>,
    #[serde(default, rename = "service")]
    services: Vec<ServiceFile>,
    #[serde(default)]
    input: InputsFile,
    #[serde(default, rename = "rating_system")]
    rating_systems: Vec<RatingSystemFile>,
    /// Experimental settings for an investigation on the plant (GUIDE §13); not for
    /// production.
    experiment: Option<ExperimentFile>,
}

/// `[experiment]`: settings that change how video switches are made and make them happen on
/// a schedule, for investigations on the real plant (GUIDE §13). Absent by default; never for
/// production.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct ExperimentFile {
    /// The services it applies to (empty: every one).
    services: Vec<String>,
    /// Every this many seconds a program's encoder is switched to a new session of its format.
    switch_every_s: Option<f64>,
    /// Every this many seconds video passthrough is blocked …
    pass_block_every_s: Option<f64>,
    /// … for this many seconds.
    pass_block_for_s: Option<f64>,
    /// `splice` (the default) or `full`.
    switch_gap: Option<String>,
    /// The least lead of the new stream's first access unit, ms.
    switch_min_lead_ms: Option<u64>,
    /// The outgoing stream ends with its end code (the default) or without.
    switch_end_code: Option<bool>,
    /// The mux keeps the old stream's delivery rate across a switch.
    switch_keep_mux_rate: Option<bool>,
    /// The mux keeps the old stream's buffer delay D and Rx across a switch.
    switch_keep_buffer_delay: Option<bool>,
    /// `none` (the default) or `repeats`: an MPEG-2 switch keeps the picture cadence.
    switch_fill: Option<String>,
    /// `restart` (the default) or `continue`: a new MPEG-2 session's GOP time codes.
    switch_gop_timecode: Option<String>,
    /// Every this many seconds the program's encoder delivers no pictures ...
    video_pause_every_s: Option<f64>,
    /// ... for this many milliseconds.
    video_pause_ms: Option<u64>,
}

/// A rating system of our own (SPEC §7.7): sent as an RRT, used by schedule events.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RatingSystemFile {
    region: u8,
    name: String,
    #[serde(rename = "dimension")]
    dimensions: Vec<RatingDimensionFile>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RatingDimensionFile {
    name: String,
    #[serde(default = "yes")]
    graduated: bool,
    values: Vec<RatingValueFile>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RatingValueFile {
    abbrev: String,
    #[serde(default)]
    text: String,
}

fn yes() -> bool {
    true
}

/// The carrier rate when the configuration gives none, bit/s: 0.54 % under the modulator's
/// payload rate.
///
/// The EQAM-420B sends packets of its own in each carrier and does not make room for them:
/// a carrier that leaves it less room than those need fills its buffer a little every second
/// (seen on nixark on 2026-11-29 at 38.8 Mbit/s: every stream reached the cable 1.0 ms later
/// per second with two programs on the carrier and 1.7 ms with five), until audio and video
/// come after their time stamps. The box then counts a "Timestamp Error" and drops about half
/// a second of the carrier. With five programs it needed 0.2 % of the payload rate; this
/// default leaves more than twice that.
pub const DEFAULT_TS_RATE: u64 = 38_600_000;

/// The modulator's 64-QAM Annex B payload rate, bit/s (ITU-T J.83 Annex B; SCTE 07).
pub const QAM64_PAYLOAD: u64 = 26_970_350;

/// The highest carrier rate accepted, bit/s: 0.3 % under the payload rate, a little more room
/// than the modulator was seen to need with five programs ([`DEFAULT_TS_RATE`]).
pub const MAX_TS_RATE: u64 = QAM256_PAYLOAD - QAM256_PAYLOAD * 3 / 1000;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct OutputFile {
    ts_rate: u64,
    null_floor: f64,
    packets_per_datagram: u8,
    pcr_interval_ms: u64,
    mux_lead_ms: u64,
    delay_ms: u64,
    self_check: bool,
    pacing: String,
    #[serde(rename = "interface")]
    interfaces: Vec<InterfaceFile>,
}

impl Default for OutputFile {
    fn default() -> Self {
        OutputFile {
            ts_rate: DEFAULT_TS_RATE,
            null_floor: 0.02,
            packets_per_datagram: 7,
            pcr_interval_ms: 30,
            mux_lead_ms: 20,
            delay_ms: 1100,
            self_check: true,
            pacing: "auto".into(),
            interfaces: Vec::new(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InterfaceFile {
    name: String,
    /// Local address: the multicast interface, or the unicast source address.
    address: Option<Ipv4Addr>,
    carriers: Vec<u8>,
    #[serde(default = "one")]
    multicast_ttl: u32,
}

fn one() -> u32 {
    1
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct PsipFile {
    gps_utc_offset: u8,
    dst_rule: String,
    eit_windows: u8,
    ett_unique_extension: bool,
    service_location: bool,
    placeholders: bool,
    /// The guide's schedule file (JSON, see `schedule.rs`).
    schedule: Option<PathBuf>,
}

impl Default for PsipFile {
    fn default() -> Self {
        let g = GuideConfig::default();
        PsipFile {
            gps_utc_offset: 18,
            dst_rule: "us".into(),
            eit_windows: g.windows,
            ett_unique_extension: g.ett_unique_extension,
            service_location: g.service_location,
            placeholders: g.placeholders,
            schedule: None,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct VideoFile {
    device: String,
    gpu: u32,
    transform_blocks: String,
    decode: String,
    decoder_share: f64,
    decode_pictures: String,
    decode_pool_mb: u64,
    inputs_per_worker: u8,
    spare_cpu_cores: f64,
    placement: String,
    input_clock: String,
}

impl Default for VideoFile {
    fn default() -> Self {
        VideoFile {
            device: "cuda".into(),
            gpu: 0,
            transform_blocks: "auto".into(),
            decode: "device".into(),
            decoder_share: tb_timeline::admission::SHARE_ALONE,
            decode_pictures: "device".into(),
            decode_pool_mb: 256,
            inputs_per_worker: 1,
            spare_cpu_cores: 0.0,
            placement: "measured".into(),
            // TODO: "lock" is the better map by every measurement so far (lip sync at 0 ms
            // where "follow" drifts to 17 ms; the 50-program hour gate; RTMP, SRT, UDP and HLS
            // producers 50 and 300 parts per million off, over a network with jitter and
            // loss). It stays off until the owner turns it on, and until the lock's reference
            // is the packets' arrival (TODO in `live`). Then "follow" and the skew estimator
            // behind it can go.
            input_clock: "follow".into(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct ControlFile {
    bind: Option<std::net::SocketAddr>,
}

impl Default for ControlFile {
    fn default() -> Self {
        ControlFile {
            bind: Some(std::net::SocketAddr::from(([127, 0, 0, 1], 8090))),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct TelemetryFile {
    logs: Option<String>,
    metrics: Option<String>,
    log_level: String,
    metrics_interval_s: u64,
    summary_interval_s: Option<u64>,
    timeout_s: u64,
    service_name: String,
    instance: Option<String>,
    resource: std::collections::BTreeMap<String, String>,
    headers: std::collections::BTreeMap<String, String>,
}

impl Default for TelemetryFile {
    fn default() -> Self {
        TelemetryFile {
            logs: None,
            metrics: None,
            log_level: "info".into(),
            metrics_interval_s: 10,
            summary_interval_s: None,
            timeout_s: 5,
            service_name: "totalblonder".into(),
            instance: None,
            resource: Default::default(),
            headers: Default::default(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeviceFile {
    base_url: String,
    /// Two lines: user name, password.
    credentials_file: PathBuf,
    #[serde(default = "report")]
    reconcile: String,
    #[serde(default = "thirty")]
    status_interval_s: u64,
    level_dbmv: u8,
    rf_module: Vec<RfModuleFile>,
    defect_d_limit_h: Option<u64>,
    /// The mark this server's stream names carry (`TB`: slots named `TB1` … `TB16`).
    #[serde(default)]
    owner: Option<String>,
    /// Slots apply empties: cleared on purpose (a slot the file does not name is left alone).
    #[serde(default)]
    clear_slots: Vec<u8>,
    /// Apply writes the RF plan too.
    #[serde(default)]
    write_rf_plan: bool,
}

fn report() -> String {
    "report".into()
}
fn thirty() -> u64 {
    30
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RfModuleFile {
    module: u8,
    first_channel: u8,
    #[serde(default = "q256b")]
    qam: String,
    #[serde(default = "std_plan")]
    plan: String,
    #[serde(default = "all_on")]
    carriers_on: [bool; 4],
}

fn q256b() -> String {
    "256B".into()
}
fn std_plan() -> String {
    "STD".into()
}
fn all_on() -> [bool; 4] {
    [true; 4]
}

/// `[state]`: what is kept across restarts (`tables::StateFile`).
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct StateFileKeys {
    /// The state file (default: `state.json` in the service's state directory, [`Host`]).
    file: Option<PathBuf>,
}

/// What the loader takes from the host besides the file: given to [`load_with`], so loading
/// is a function of its arguments (no global state), and the same file gives the same plan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Host {
    /// The service's state directory (`$STATE_DIRECTORY`, which systemd sets for a unit with
    /// `StateDirectory=`): the state file's default place.
    pub state_directory: Option<PathBuf>,
}

impl Host {
    /// This process's host: `$STATE_DIRECTORY` (its first entry, when systemd lists several).
    pub fn from_env() -> Self {
        Host {
            state_directory: std::env::var_os("STATE_DIRECTORY")
                .and_then(|v| std::env::split_paths(&v).next())
                .filter(|p| !p.as_os_str().is_empty()),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CarrierFile {
    id: u8,
    tsid: Option<u16>,
    /// `udp://a.b.c.d:port`, `rtp://a.b.c.d:port` or `file:/path.ts`.
    destination: String,
    #[serde(default, rename = "program")]
    programs: Vec<ProgramFile>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProgramFile {
    number: u16,
    service: String,
    video: VideoProgFile,
    #[serde(default)]
    audio: Vec<AudioFile>,
    #[serde(default)]
    captions: bool,
    /// A SubRip or WebVTT file sent as CEA-608 CC1 and CEA-708 service 1 (times from the
    /// program's start).
    subtitles: Option<PathBuf>,
    /// Film mode: `auto` codes film sources as film frames with display flags (3:2 by
    /// repeat_first_field), `off` codes every frame period.
    #[serde(default)]
    film: Option<String>,
    /// An input shown while the live input is away (SPEC §9.5 level 2).
    standby: Option<String>,
    live: Option<String>,
    /// The formats this program may step down to under sustained overload, after its own
    /// (SPEC §12.1): default 480i for a program above 480i, `[]` for none.
    ladder: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VideoProgFile {
    format: String,
    /// `mpeg2` (the default; also `mpeg2video`) or `h264`.
    codec: Option<String>,
    /// H.264: x264's speed preset (default `veryfast`).
    preset: Option<String>,
    /// H.264: the encoder's frame threads (default 2).
    threads: Option<u8>,
    max_kbps: u64,
    /// Statmux floor (default a quarter of the ceiling, at least 1 Mbit/s).
    min_kbps: Option<u64>,
    /// Statmux weight (default 1).
    weight: Option<f64>,
    #[serde(default)]
    priority: i32,
    /// The live input's own video goes on air when it is compliant (`tb_passthrough`).
    #[serde(default)]
    passthrough: bool,
    /// MPEG-2 passthrough: `accept` (default) checks a coded vbv_delay and passes it, `strict`
    /// refuses it (`tb_passthrough::VbvDelay`).
    vbv_delay: Option<String>,
    /// `source` (the default): the encoder codes the live input's raster when it is one the
    /// format's class allows on cable (SPEC §9.4.3); `fixed`: always the class's A/53 raster.
    raster: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct OverloadFile {
    enabled: bool,
    window_s: f64,
    threshold: f64,
    recover_s: f64,
}

impl Default for OverloadFile {
    fn default() -> Self {
        OverloadFile {
            enabled: true,
            window_s: 10.0,
            threshold: 0.02,
            recover_s: 300.0,
        }
    }
}

/// `[passthrough]`: how the gates of every opted-in program behave (`tb_passthrough`'s
/// defaults).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct PassthroughFile {
    /// The hold: from an input access unit's arrival to its decoding time on air, ms.
    latency_ms: u64,
    /// How long a stream must be compliant before it passes, ms.
    hysteresis_ms: u64,
    /// The same after a slip, ms.
    resume_after_slip_ms: u64,
    /// How long before an access unit may enter the mux its rate is claimed, ms.
    claim_notice_ms: u64,
    /// A slip when a group completes less than this before its release deadline, ms.
    min_slack_ms: u64,
    /// A slip when the hold is this much deeper than at its run's start, ms.
    max_drift_ms: u64,
    /// … for this many groups running.
    deep_groups: u32,
    /// The longest group of pictures that may pass, ms (plus less than two pictures, the
    /// slack SCTE 128-2 §6.4.2.3 allows H.264's one second).
    max_group_ms: u64,
    /// The most buffer delay D a passed stream may have, ms (H.222.0 §2.4.2.6: 1 s).
    max_buffer_delay_ms: u64,
    /// The most bytes of one group held, MiB.
    max_group_mib: usize,
    /// The most access units of one group held.
    max_group_aus: usize,
    /// Decode an opted-in program's video while it passes too (true), or leave its decoder
    /// idle then (false: SPEC §9.4).
    decode_while_passing: bool,
    /// How far passed sound may be ahead of its pictures on air, ms (ATSC IS-191: 15).
    max_sound_lead_ms: u64,
    /// How far it may be behind them, ms (ATSC IS-191: 45).
    max_sound_lag_ms: u64,
}

impl Default for PassthroughFile {
    fn default() -> Self {
        let g = tb_passthrough::GateConfig::default();
        let ms = |t: tb_timeline::Ticks27| (t.0 / 27_000) as u64;
        PassthroughFile {
            latency_ms: ms(g.latency),
            hysteresis_ms: ms(g.hysteresis),
            resume_after_slip_ms: ms(g.resume_after_slip),
            claim_notice_ms: ms(g.claim_notice),
            min_slack_ms: ms(g.min_slack),
            max_drift_ms: ms(g.max_drift),
            deep_groups: g.deep_groups,
            max_group_ms: 1000,
            max_buffer_delay_ms: 1000,
            max_group_mib: g.max_group_bytes >> 20,
            max_group_aus: g.max_group_aus,
            decode_while_passing: false,
            max_sound_lead_ms: ms(g.max_sound_lead),
            max_sound_lag_ms: ms(g.max_sound_lag),
        }
    }
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct StatmuxFile {
    enabled: bool,
    /// (default 0.85)
    alpha: Option<f64>,
    /// (default 0.15)
    max_step: Option<f64>,
    /// (default 0.03)
    hysteresis: Option<f64>,
}

impl StatmuxFile {
    fn alpha(&self) -> f64 {
        self.alpha.unwrap_or(0.85)
    }
    fn max_step(&self) -> f64 {
        self.max_step.unwrap_or(0.15)
    }
    fn hysteresis(&self) -> f64 {
        self.hysteresis.unwrap_or(0.03)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AudioFile {
    #[serde(default = "eng")]
    language: String,
    /// `ac3` (the default) or `eac3`.
    #[serde(default = "ac3")]
    codec: String,
    #[serde(default = "stereo")]
    layout: String,
    #[serde(default = "k192")]
    kbps: u32,
    name: Option<String>,
    /// Which of the live input's audio streams (1-based) feeds this track; by default the
    /// one in the track's language (`audio_routes`).
    input_track: Option<u8>,
    /// The input's own syncframes go on air when they are compliant (`tb_passthrough`).
    #[serde(default)]
    passthrough: bool,
    /// Passthrough: how the input's dialnorm is verified: `"measured"` (the default: its
    /// decoded sound is measured, `tb_passthrough::loudness`), or one value or `[low, high]`
    /// trusted for the input.
    dialnorm: Option<DialnormFile>,
}

/// `dialnorm = "measured"`, `dialnorm = 24` or `dialnorm = [20, 31]`.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum DialnormFile {
    One(u8),
    Range([u8; 2]),
    Named(String),
}

fn eng() -> String {
    "eng".into()
}
fn stereo() -> String {
    "stereo".into()
}
fn ac3() -> String {
    "ac3".into()
}
fn k192() -> u32 {
    192
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServiceFile {
    id: String,
    name: String,
    long_name: Option<String>,
    channel: String,
    source_id: u16,
    /// `digital_tv` (0x02, the default) or `parameterized` (0x07, A/71: 7.1 audio allowed).
    service_type: Option<String>,
}

/// `[[input.KIND]]`: the live and standby sources, one array per kind, so each kind takes its
/// own keys and no other (a key of another kind is an unknown key, refused).
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct InputsFile {
    /// RTMP publishers.
    rtmp: Vec<RtmpInputFile>,
    /// MPEG-TS over UDP or RTP.
    udp: Vec<UdpInputFile>,
    /// MPEG-TS over SRT.
    srt: Vec<SrtInputFile>,
    /// HLS and Low-Latency HLS pulls.
    hls: Vec<HlsInputFile>,
    /// MPEG-TS files, looped.
    file: Vec<FileInputFile>,
}

/// `[[input.rtmp]]`: an RTMP listener taking one publisher on `app`/`key`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RtmpInputFile {
    id: String,
    bind: std::net::SocketAddr,
    #[serde(default = "live_app")]
    app: String,
    /// The stream key (secret: printed as its length only).
    key: String,
}

fn live_app() -> String {
    "live".into()
}

/// `[[input.udp]]`: MPEG-TS over UDP or RTP.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UdpInputFile {
    id: String,
    bind: std::net::SocketAddr,
    /// The only address datagrams are taken from; none: any sender.
    sender: Option<std::net::IpAddr>,
}

/// `[[input.srt]]`: MPEG-TS over SRT, one caller at a time.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SrtInputFile {
    id: String,
    bind: std::net::SocketAddr,
    /// The passphrase (10 to 79 characters) a caller must use; none: unencrypted.
    passphrase: Option<String>,
    /// SRT's receive buffer (its "latency"): how long it waits for a lost packet, ms.
    #[serde(default = "srt_buffer_ms")]
    buffer_ms: u64,
}

fn srt_buffer_ms() -> u64 {
    200
}

/// `[[input.hls]]`: an HLS or Low-Latency HLS pull.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HlsInputFile {
    id: String,
    /// The multivariant or media playlist.
    url: String,
    /// The highest variant `BANDWIDTH` to take, kbit/s (default: the highest there is).
    max_variant_kbps: Option<u64>,
}

/// `[[input.file]]`: an MPEG-TS file, looped, paced by its own time stamps.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileInputFile {
    id: String,
    path: PathBuf,
}

// ------------------------------------------------------------------ the validated model

/// An output video format (SPEC §8.2, the formats the encoder accepts): a class of the
/// configuration (`F1080i`, `F1080p`, `F720p`, `F480i`, each at its A/53 raster), or the same
/// class at another raster SCTE 43 Table 3 allows for it (SPEC §9.4.1), which a program codes
/// when its live input has that raster (`raster = "source"`, SPEC §9.4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Format {
    /// 1920×1080 interlaced, 29.97 frames/s.
    F1080i,
    /// 1920×1080 progressive, 29.97 frames/s.
    F1080p,
    /// 1280×720 progressive, 59.94 frames/s.
    F720p,
    /// 704×480 interlaced, 29.97 frames/s.
    F480i,
    /// 1080i at 1440×1080 (16:9, MPEG-2 High-1440 level).
    F1080i1440,
    /// 1080p at 1440×1080.
    F1080p1440,
    /// 480i at 720×480.
    F480i720,
    /// 480i at 640×480.
    F480i640,
    /// 480i at 544×480.
    F480i544,
    /// 480i at 528×480.
    F480i528,
    /// 480i at 352×480.
    F480i352,
}

impl Format {
    /// `1080i`, `1080p`, `720p` or `480i`, as the file names it; another raster of a class
    /// adds its width (`480i720`, `1080i1440`).
    pub fn name(self) -> &'static str {
        match self {
            Format::F1080i => "1080i",
            Format::F1080p => "1080p",
            Format::F720p => "720p",
            Format::F480i => "480i",
            Format::F1080i1440 => "1080i1440",
            Format::F1080p1440 => "1080p1440",
            Format::F480i720 => "480i720",
            Format::F480i640 => "480i640",
            Format::F480i544 => "480i544",
            Format::F480i528 => "480i528",
            Format::F480i352 => "480i352",
        }
    }

    /// The class of the configuration this format is a raster of (itself for a class).
    pub fn class(self) -> Format {
        match self {
            Format::F1080i | Format::F1080i1440 => Format::F1080i,
            Format::F1080p | Format::F1080p1440 => Format::F1080p,
            Format::F720p => Format::F720p,
            Format::F480i
            | Format::F480i720
            | Format::F480i640
            | Format::F480i544
            | Format::F480i528
            | Format::F480i352 => Format::F480i,
        }
    }

    /// Every raster of this format's class, the class's own (its A/53 raster) first: the rows
    /// of SCTE 43 Table 3 at the class's lines, scan and frame rate (SPEC §9.4.1).
    pub fn rasters(self) -> &'static [Format] {
        match self.class() {
            Format::F1080i => &[Format::F1080i, Format::F1080i1440],
            Format::F1080p => &[Format::F1080p, Format::F1080p1440],
            Format::F480i => &[
                Format::F480i,
                Format::F480i720,
                Format::F480i640,
                Format::F480i544,
                Format::F480i528,
                Format::F480i352,
            ],
            _ => &[Format::F720p],
        }
    }

    /// The raster of this format's class that is `w` × `h` and that `codec` may code on cable,
    /// if there is one: for MPEG-2 a format of SCTE 43 Table 3 at the class's scan and frame
    /// rate with the class's display aspect (`tb_m2v_syntax::profile::check` under
    /// `scte43-256qam`); for H.264 a row of SCTE 128-1 Tables 9A-9C ([`Format::h264`]).
    pub fn raster_of(self, codec: CodecPlan, w: u32, h: u32) -> Option<Format> {
        self.rasters()
            .iter()
            .copied()
            .find(|f| f.size() == (w, h) && f.legal_for(codec))
    }

    /// Whether `codec` may code this raster on cable ([`Format::raster_of`]).
    pub fn legal_for(self, codec: CodecPlan) -> bool {
        match codec {
            CodecPlan::H264 { .. } => self.h264().is_some(),
            CodecPlan::Mpeg2 => {
                let (w, h) = self.size();
                let (fps_n, fps_d) = self.fps();
                let (an, ad) = self.display_aspect();
                let c = tb_m2v_syntax::profile::SeqConfig {
                    width: w,
                    height: h,
                    fps_n,
                    fps_d,
                    interlaced: self.interlaced(),
                    aspect: if an * 9 == ad * 16 { 3 } else { 2 },
                    max_bitrate: 4_000_000,
                    vbv_bits: 16_384 * 64,
                    color: None,
                };
                tb_m2v_syntax::profile::check(&c, tb_m2v_syntax::profile::Profile::Scte43Qam256)
                    .is_ok()
            }
        }
    }

    fn parse(s: &str) -> Result<Format, ConfigError> {
        Ok(match s {
            "1080i29.97" | "1080i" => Format::F1080i,
            "1080p29.97" | "1080p" => Format::F1080p,
            "720p59.94" | "720p" => Format::F720p,
            "480i29.97" | "480i" => Format::F480i,
            _ => {
                return Err(rule(format!(
                    "unknown video format {s:?} (1080i, 1080p, 720p, 480i)"
                )));
            }
        })
    }
    /// Width, height.
    pub fn size(self) -> (u32, u32) {
        match self {
            Format::F1080i | Format::F1080p => (1920, 1080),
            Format::F720p => (1280, 720),
            Format::F480i => (704, 480),
            Format::F1080i1440 | Format::F1080p1440 => (1440, 1080),
            Format::F480i720 => (720, 480),
            Format::F480i640 => (640, 480),
            Format::F480i544 => (544, 480),
            Format::F480i528 => (528, 480),
            Format::F480i352 => (352, 480),
        }
    }
    /// Frame rate as a fraction.
    pub fn fps(self) -> (u32, u32) {
        match self.class() {
            Format::F720p => (60_000, 1001),
            _ => (30_000, 1001),
        }
    }
    /// Display aspect ratio of the coded frame, width : height: what the encoder signals in
    /// aspect_ratio_information (its default for the size: 4:3 at 480 lines, 16:9 above;
    /// `tb_m2v_syntax::profile`).
    pub fn display_aspect(self) -> (u32, u32) {
        match self.class() {
            Format::F480i => (4, 3),
            _ => (16, 9),
        }
    }
    /// Interlaced.
    pub fn interlaced(self) -> bool {
        matches!(self.class(), Format::F1080i | Format::F480i)
    }

    /// Whether a picture of this format may be shown longer than a frame period: the
    /// sequence may set repeat_first_field (H.262 §8.2.1, Table 8-7), an interlaced one from
    /// 25 Hz on, a progressive one at 59.94 or 60 Hz. Film mode makes its pictures two or three
    /// fields (one to three frame periods) long only where this holds; elsewhere (1080p29.97)
    /// every picture is one frame period. One rule for both codecs (`video::film_cfg`,
    /// [`Format::longest_halves`]).
    pub fn repeats_allowed(self) -> bool {
        let (n, d) = self.fps();
        tb_m2v_syntax::profile::frame_rate_code(n, d).is_some_and(|frc| {
            tb_m2v_syntax::profile::repeat_first_field_allowed(frc, !self.interlaced())
        })
    }

    /// The longest picture a program of this format codes, in half frame periods: one frame
    /// period (2), or in film mode where the sequence may show a picture longer
    /// ([`Format::repeats_allowed`]): three fields of an interlaced format (3), three frame
    /// periods of 720p (6). Film mode at 1080p29.97 makes one-period pictures.
    pub fn longest_halves(self, film: bool) -> u64 {
        let long = film && self.repeats_allowed();
        match (long, self.interlaced()) {
            (false, _) => 2,
            (true, true) => 3,
            (true, false) => 6,
        }
    }

    /// The row of SCTE 128-1 Tables 9A-9C of this format in H.264 (its level and frame
    /// buffers), if it has one. Interlaced formats are top field first.
    pub fn h264(self) -> Option<tb_encoder_client::proto::params::Format> {
        let (w, h) = self.size();
        let (n, d) = self.fps();
        tb_encoder_client::proto::params::Format::lookup(
            w,
            h,
            tb_encoder_client::proto::params::FrameRate::from_rational(n, d)?,
            self.scan(),
        )
    }

    /// The scan as the H.264 encoder takes it.
    pub fn scan(self) -> tb_encoder_client::proto::params::Scan {
        if self.interlaced() {
            tb_encoder_client::proto::params::Scan::InterlacedTff
        } else {
            tb_encoder_client::proto::params::Scan::Progressive
        }
    }
    /// Bits of the largest IDR picture x264 makes of a picture of this size at its highest
    /// quantizer (QP 51, preset `veryfast`, a picture of uniform luma noise), measured
    /// 2026-11-30: 704×480 33,941 bytes, 1280×720 90,643, 1920×1080 204,181. The first
    /// picture of an H.264 stream that starts after another (a switch, SPEC §12.1) is given
    /// at least this much room when its rate and the random access interval allow: then its
    /// rate control can fit any ordinary picture into its start.
    pub fn h264_first_picture_bits(self) -> u64 {
        let (_, h) = self.size();
        8 * match h {
            480 => 33_941,
            720 => 90_643,
            _ => 204_181,
        }
    }

    /// Pictures per GOP: 0.5 s (SPEC §8.2).
    pub fn gop(self) -> u32 {
        match self.class() {
            Format::F720p => 30,
            _ => 15,
        }
    }
    /// The MPEG-2 level of the format's raster (the lowest that holds it, SCTE 43 §7.1.3.1):
    /// Main at 480 lines, High-1440 at 1440×1080, High above.
    fn level(self) -> tb_m2v_syntax::profile::Level {
        let (w, h) = self.size();
        let (n, d) = self.fps();
        tb_m2v_syntax::profile::frame_rate_code(n, d)
            .and_then(|c| tb_m2v_syntax::profile::Level::lowest(w, h, self.interlaced(), c))
            .unwrap_or(tb_m2v_syntax::profile::Level::High)
    }
    /// The transport buffer's drain rate Rx: 1.2 × Rmax of the level (H.222.0 §2.4.2.3;
    /// Rmax 80 Mbit/s at High level, 60 Mbit/s at High-1440, 15 Mbit/s at Main level).
    pub fn rx_bps(self) -> u64 {
        self.level().max_bit_rate() * 6 / 5
    }
    /// The largest vbv_buffer_size, bits: 112 × 16,384 at Main level and 448 × 16,384 at
    /// High-1440 (H.262 Table 8-14), 488 × 16,384 at High level (A/53 Part 4 Table 6.2 limit,
    /// SPEC §8.2).
    pub fn max_vbv(self) -> u64 {
        self.level().max_vbv_bits().min(488 * 16_384)
    }
    /// The highest ceiling: the level's rate at Main level (15 Mbit/s), and at High-1440 and
    /// High level the buffer limit at D = 0.5 s (SPEC §8.2).
    pub fn max_bps(self) -> u64 {
        use tb_m2v_syntax::profile::Level;
        match self.level() {
            Level::Main => 15_000_000,
            Level::High1440 => 448 * 16_384 * 2,
            _ => 15_990_784,
        }
    }
}

/// The size of thread block the transform kernel runs in (`video.transform_blocks`): the
/// fastest size is the card's, and only two cards were measured (`tb_engine::calibrate`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransformBlocks {
    /// Timed on the card at start, with the line-up, before anything goes on air.
    Auto,
    /// What the one measured card of the device's kind ran fastest with; no timing.
    Usual,
    /// This many 8x8 blocks (8, 16, 32 or 64); no timing.
    Fixed(u32),
}

/// How the video encoder runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoDevice {
    /// An NVIDIA card (CUDA), by ordinal.
    Cuda(u32),
    /// An AMD card (HIP), by ordinal.
    Hip(u32),
    /// The kernels compiled for the host: slow, for tests and offline runs.
    Ref,
}

/// Pictures decoded on the card stay on the card (`[video] decode_pictures = "device"`, the
/// default with `decode = "device"`): the hub converts them there. `"host"` brings every
/// picture through host memory, converted in the worker, as software decoding does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CardPlan {
    /// Bytes of the device memory each input's decoder writes its pictures into
    /// (`decode_pool_mb`; NVIDIA: allocated by the server at start, one region per input of
    /// a program). The server holds about a second of an input's pictures (the timeline's
    /// buffer); pictures the region has no room for come through host memory.
    pub region_bytes: u64,
}

/// Where live inputs' video is decoded (`[video] decode`, `decoder_share`). An input is never
/// refused: what the card's decoder has no room for is decoded in software.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DecodePlan {
    /// Every input in software, in the sandboxed worker (`decode = "host"`, and always with
    /// the reference device).
    Host,
    /// On the card's video decoder (`decode = "device"`, the default).
    Device {
        /// The decoder: NVDEC with CUDA, VA-API with HIP (AMD).
        hw: tb_decoder_client::proto::wire::HwDecode,
        /// Fraction of the decoder's measured capacity to put inputs on (0 to 1]; the rest are
        /// decoded in software.
        share: f64,
    },
}

/// Where a carrier goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    /// UDP to an address (multicast or unicast).
    Udp(SocketAddrV4),
    /// RTP to an address.
    Rtp(SocketAddrV4),
    /// A file of TS packets.
    File(PathBuf),
}

/// One audio track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioPlan {
    /// Language.
    pub lang: Lang,
    /// The codec: AC-3 (the default) or E-AC-3 (SPEC §8.3).
    pub codec: tb_ac3::Codec,
    /// Channels: 1 (1/0), 2 (2/0), 6 (3/2 + LFE) or 8 (7.1: E-AC-3 3/2 + LFE with a
    /// dependent substream, on a parameterized service only). An `auto` track's widest.
    pub channels: u8,
    /// Bit rate, kbit/s: an A/52 rate ≤ 448 for AC-3, 32..=[`EAC3_MAX_KBPS`] for E-AC-3.
    pub kbps: u32,
    /// `input_track`: an explicit 1-based position among the live input's audio streams.
    pub input_track: Option<u8>,
    /// `layout = "auto"`: the coding mode follows the source (mono, stereo or 5.1, and 7.1
    /// for E-AC-3 on a parameterized service; an AC-3 descriptor says "at most 6 channels",
    /// an E-AC-3 one follows the mode); `channels` is then 6, or 8 where 7.1 is allowed.
    pub auto: bool,
    /// An auto track's rate in each mode, kbit/s: mono, stereo, 5.1, 7.1 (`kbps`, the
    /// ceiling, for the widest; the others at most 96, 192 and, below a 7.1 ceiling,
    /// [`EAC3_MAX_KBPS`]). With the statmux the difference to the ceiling goes to video while
    /// it is not used (not for a track that may pass: it holds its ceiling).
    pub mode_kbps: [u32; 4],
    /// The service_type of the program's virtual channel: it decides what E-AC-3 substreams
    /// the track may send (A/53-6 §7.1, §7.2), for its own encoder and a passed input alike.
    pub service: tb_ac3::broadcast::ServiceType,
    /// Passthrough of the live input's syncframes (`passthrough = true`), if opted in.
    pub passthrough: Option<AudioPassPlan>,
}

/// A track's passthrough: what its gate checks beyond the codec, the rate and the layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioPassPlan {
    /// The dialnorm values trusted for the input (A/85 §5; the gate cannot measure loudness).
    pub dialnorm: tb_passthrough::DialnormPolicy,
    /// What the track's PMT descriptor says, made from the same fields as the descriptor.
    pub described: tb_passthrough::Described,
}

/// A program's video passthrough (`passthrough = true` in its `video` table).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoPassPlan {
    /// MPEG-2: whether a coded vbv_delay passes (`vbv_delay = "accept"`).
    pub vbv_delay: tb_passthrough::VbvDelay,
}

/// `[passthrough]`: how every opted-in program's gates behave.
#[derive(Debug, Clone, PartialEq)]
pub struct PassPlan {
    /// The gates' settings (the server sets `encoder_lead` and `decoder_feed` itself).
    pub gate: tb_passthrough::GateConfig,
    /// The longest group that may pass, 27 MHz ticks (without the two pictures' slack).
    pub max_group: u64,
    /// The most buffer delay D of a passed stream, 27 MHz ticks.
    pub max_buffer_delay: u64,
    /// The video decoder decodes a passing input too (`decode_while_passing`); else it is
    /// idle while the video passes (`tb_passthrough::DecoderFeed`).
    pub decode_while_passing: bool,
}

impl AudioPlan {
    /// The rate of the mode for `channels` (1, 2 or 6), kbit/s.
    pub fn kbps_for(&self, channels: usize) -> u32 {
        match channels {
            1 => self.mode_kbps[0],
            2 => self.mode_kbps[1],
            3..=6 => self.mode_kbps[2],
            _ => self.mode_kbps[3],
        }
    }

    /// The codec's name in logs, metrics and the API: `ac3` or `eac3`, as in the file.
    pub fn codec_name(&self) -> &'static str {
        codec_name(self.codec)
    }

    /// The modes the track may send: its layout's, or for `auto` mono, stereo and 5.1, and
    /// 7.1 where it is allowed (`channels` 8).
    pub fn modes(&self) -> &'static [usize] {
        match (self.auto, self.channels) {
            (true, 8) => &[1, 2, 6, 8],
            (true, _) => &[1, 2, 6],
            (false, 1) => &[1],
            (false, 2) => &[2],
            (false, 8) => &[8],
            (false, _) => &[6],
        }
    }

    /// The descriptor fields of the E-AC-3 stream of the mode for `channels` (A/53-3
    /// §5.8.1.3; A/52 §G3.5, Table G.3: `101` for 7.1), made from its encoder configuration.
    /// `None` for AC-3 and a mode that cannot be coded.
    pub fn eac3_fields(&self, channels: usize) -> Option<tb_ac3::broadcast::Eac3DescriptorFields> {
        let cfg = self.encoder_config(channels).ok()?;
        let (core, all) = match &cfg {
            tb_ac3::AnyConfig::Eac3(c) => (*c, c.coding_mode().nfchans() + usize::from(c.lfe())),
            tb_ac3::AnyConfig::Eac3SevenOne(c) => (*c.core(), c.channels()),
            tb_ac3::AnyConfig::Ac3(_) => return None,
        };
        let mode = core.coding_mode();
        tb_ac3::broadcast::eac3_program_descriptor_fields(
            core.bitstream_mode().code() as u8,
            mode.acmod() as u8,
            mode.dolby_surround().map(|d| d.code() as u8),
            all,
        )
        .ok()
    }

    /// Transport bit/s of the mode for `channels` (SPEC §6.2).
    pub fn ts_bps_for(&self, channels: usize) -> u64 {
        audio_ts_bps(self.kbps_for(channels))
    }

    /// The encoder configuration of the mode for `channels` (1, 2 or 6), at its rate
    /// ([`Self::kbps_for`]), with the encoder's defaults: 48 kHz, dialnorm −24, complete main
    /// service (A/53-5 §5, A/53-6 §5). The track's encoders, its silent frames and its PMT
    /// descriptor are all made from it, so they cannot disagree.
    ///
    /// Both codecs code each mode in its own acmod: 1/0, 2/0, 3/2 + LFE; 7.1 (8) is E-AC-3
    /// independent substream 0 in 3/2 + LFE with the 5.1 downmix and dependent substream 0
    /// with the four surrounds (`tb_ac3::Eac3SevenOneConfig`; A/53-6 §7.2.8.4). An E-AC-3 `auto`
    /// track's PMT descriptor follows the mode with the frame (`crate::on_air`, SPEC §7.8),
    /// because its `number_of_channels` has no "at most" form (A/52 Table G.3) and must match
    /// the stream (A/53-3 §5.8.1.3).
    pub fn encoder_config(&self, channels: usize) -> Result<tb_ac3::AnyConfig, CodingError> {
        use tb_ac3::{AudioCodingMode, Codec};
        let kbps = self.kbps_for(channels);
        let (mode, lfe) = match channels {
            1 => (AudioCodingMode::Mono, false),
            2 => (AudioCodingMode::STEREO, false),
            _ => (AudioCodingMode::THREE_TWO, true),
        };
        if channels == 8 {
            return Ok(tb_ac3::Eac3SevenOneConfig::new(kbps)?.into());
        }
        Ok(match self.codec {
            Codec::Ac3 => {
                let rate = tb_ac3::BitRate::from_kbps(kbps).ok_or(CodingError::Ac3Rate(kbps))?;
                tb_ac3::ConfigBuilder::new(mode, lfe, rate).build()?.into()
            }
            Codec::Eac3 => {
                let rate = tb_ac3::Eac3BitRate::from_kbps(kbps)?;
                tb_ac3::Eac3ConfigBuilder::new(mode, lfe, rate)
                    .build()?
                    .into()
            }
        })
    }
}

/// The name of an audio codec in the file, logs, metrics and the API.
pub fn codec_name(codec: tb_ac3::Codec) -> &'static str {
    match codec {
        tb_ac3::Codec::Ac3 => "ac3",
        tb_ac3::Codec::Eac3 => "eac3",
    }
}

/// An audio mode that cannot be coded.
#[derive(Debug, thiserror::Error)]
pub enum CodingError {
    /// Not an AC-3 rate (A/52 Table 5.18).
    #[error("no A/52 rate of {0} kbit/s")]
    Ac3Rate(u32),
    /// The encoder refuses the configuration (for one, too low a rate for the channels).
    #[error("{0}")]
    Config(#[from] tb_ac3::ConfigError),
}

/// The highest E-AC-3 rate a track may have, kbit/s. A/53 Part 6 allows up to 3,024 kbit/s for
/// all substreams together (§5.1), and one independent substream of six blocks can say up to
/// 1,024 (frmsiz, A/52 §E2.3.1.3). The ceiling is 640, the highest AC-3 rate (A/52 Table
/// 5.18), so an E-AC-3 syncframe is never longer than the longest AC-3 syncframe at 48 kHz
/// (2,560 bytes): the modulator parses audio PES and AC-3 frame sync (SPEC §8.3), and how it
/// treats longer frames is unmeasured. The encoder uses none of the Annex E coding tools, so
/// above 640 kbit/s a 5.1 track gains nothing a viewer would hear for the video rate it costs.
pub const EAC3_MAX_KBPS: u32 = 640;

/// The highest rate of a 7.1 E-AC-3 track, kbit/s: 1,152. Its access unit is two syncframes,
/// independent substream 0 with 5/9 of the rate and dependent substream 0 with the rest
/// (`tb_ac3::eac3::split_seven_one_rate`); at 1,152 the first is 640 kbit/s, so neither frame
/// is longer than the longest AC-3 frame the modulator was seen to carry, as
/// [`EAC3_MAX_KBPS`] holds a 5.1 track. All substreams together stay far below A/53-6 §5.1's
/// 3,024.
pub const EAC3_SEVEN_ONE_MAX_KBPS: u32 = 1152;

/// The lowest rate of a 7.1 E-AC-3 track, kbit/s: two substreams of at least 32 kbit/s each
/// (64 words a frame, A/52 §E2.3.1.3).
pub const EAC3_SEVEN_ONE_MIN_KBPS: u32 = 64;

/// What the modulator's Stream Info page is expected to print for an E-AC-3 stream
/// (stream_type 0x87). **Unknown, not seen live.** The page's labels are a fixed list in
/// `streaminfo.cgi` ([`tb_eqam::pages::streaminfo::STREAM_TYPE_LABELS`]) with no E-AC-3 entry
/// and "Unknown" last; "Unknown" is inferred from that list [I]. If the box prints something
/// else, or leaves the stream out, the supervisor raises `ProgramsMismatch` showing what it
/// printed, and this constant is to be corrected from it.
pub const EAC3_STREAM_INFO_LABEL: &str = "Unknown";

/// One program as the runtime needs it.
#[derive(Debug, Clone, PartialEq)]
pub struct ProgramPlan {
    /// Index of the program within its carrier.
    pub index: usize,
    /// The service id from the file.
    pub service: String,
    /// Its PSIP description (PIDs, numbers, names).
    pub psip: Program,
    /// Output format.
    pub format: Format,
    /// The video codec and its encoder's settings.
    pub codec: CodecPlan,
    /// The encoder's ceiling, bit/s.
    pub max_bps: u64,
    /// The statmux floor, bit/s.
    pub min_bps: u64,
    /// The statmux weight.
    pub weight: f64,
    /// The encoder's buffer, bits (`max_bps` × 0.5 s, within the level's limit; MPEG-2's in
    /// whole units of 16,384 bits).
    pub vbv_bits: u64,
    /// Deadline-miss priority.
    pub priority: i32,
    /// Audio tracks.
    pub audio: Vec<AudioPlan>,
    /// The live input feeding it, if any.
    pub live: Option<String>,
    /// Timed text to caption, if any.
    pub subtitles: Option<PathBuf>,
    /// The live input's own captions are carried into the program (`captions = true`
    /// without a subtitle file, whose captions would take their place).
    pub source_captions: bool,
    /// Film mode (`film = "auto"`).
    pub film: bool,
    /// The standby input, if any.
    pub standby: Option<String>,
    /// Its formats, best first: `ladder[0]` is `format` as configured, the others what it
    /// may step down to under sustained overload (SPEC §12.1).
    pub ladder: Vec<Format>,
    /// Passthrough of the live input's video (`passthrough = true`), if opted in.
    pub passthrough: Option<VideoPassPlan>,
    /// The encoder follows the live input's raster where it is legal for the format's class
    /// (`raster = "source"`, the default; SPEC §9.4.3). `format` is then the raster on air.
    pub raster_source: bool,
    /// Which of `ladder` it is on now, shared by every copy of the plan (the video hub sets
    /// it, the program's decoder threads follow it).
    pub rung: Rung,
}

/// The index of a program's current format in its ladder, shared between threads.
#[derive(Debug, Clone, Default)]
pub struct Rung(std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl Rung {
    /// The rung now.
    pub fn get(&self) -> usize {
        self.0.load(std::sync::atomic::Ordering::Acquire)
    }
    /// Moves to rung `r`.
    pub fn set(&self, r: usize) {
        self.0.store(r, std::sync::atomic::Ordering::Release);
    }
}

impl PartialEq for Rung {
    /// Shared state, not configuration: plans compare equal whatever rung they are on.
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// How the video hub reacts to sustained overload (SPEC §12.1, `[overload]`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverloadPlan {
    /// Step-down on.
    pub enabled: bool,
    /// The window over which pictures given up are counted, process ticks.
    pub window: u64,
    /// The share of pictures given up in the window that steps a program down.
    pub threshold: f64,
    /// Time without a picture given up before a program steps back up, process ticks.
    pub recover: u64,
}

impl ProgramPlan {
    /// The encoder follows the live input's raster (`raster = "source"` and a live input,
    /// SPEC §9.4.3).
    pub fn follows_raster(&self) -> bool {
        self.raster_source && self.live.is_some()
    }

    /// The program at `self`'s rung with the raster for a live input of `w` × `h`
    /// ([`Format::raster_of`]): that raster when the class allows it to the codec, else the
    /// class's own. `self` is a plan of the ladder (its class's raster). Without
    /// [`ProgramPlan::follows_raster`] or a size, `self`.
    pub fn with_raster(&self, size: Option<(u32, u32)>) -> ProgramPlan {
        match size {
            Some((w, h)) if self.follows_raster() => {
                match self.format.raster_of(self.codec, w, h) {
                    Some(f) if f != self.format => self.at(f),
                    _ => self.clone(),
                }
            }
            _ => self.clone(),
        }
    }

    /// The rasters other than its ladder's for which the hub's arenas keep room for this
    /// program's MPEG-2 sessions: 720×480 for a 480i rung of a program that follows its
    /// input's raster (the largest of the class and the one DVD-sourced inputs have). Other
    /// rasters open in what the arenas have to spare; where there is none the switch is
    /// refused and the program keeps the class's raster, scaled (SPEC §9.4.3).
    pub fn reserved_rasters(&self) -> Vec<Format> {
        if !self.follows_raster() || self.codec != CodecPlan::Mpeg2 {
            return Vec::new();
        }
        self.ladder
            .iter()
            .filter(|f| **f == Format::F480i)
            .map(|_| Format::F480i720)
            .collect()
    }

    /// The same program in format `f` (a rung of its ladder): its ceiling within the format's
    /// limit, its floor within its ceiling, its buffer derived as at configuration.
    pub fn at(&self, f: Format) -> ProgramPlan {
        let max_bps = self.max_bps.min(self.codec.max_bps(f));
        let min_bps = self.min_bps.min(max_bps);
        let vbv_bits = self.codec.vbv_bits(f, max_bps);
        ProgramPlan {
            format: f,
            max_bps,
            min_bps,
            vbv_bits,
            ..self.clone()
        }
    }

    /// The video delivery rate of the mux at the ceiling, bit/s.
    pub fn video_ts_bps(&self, pcr_ms: u64) -> u64 {
        self.ts_bps_for(self.max_bps, pcr_ms)
    }

    /// The transport rate that delivers `es_bps` of this program's video.
    pub fn ts_bps_for(&self, es_bps: u64, pcr_ms: u64) -> u64 {
        let (n, d) = self.format.fps();
        ts_rate_for(es_bps, u64::from(n), u64::from(d), pcr_ms)
    }

    /// The encoder's buffer delay D, 27 MHz ticks: `vbv / max` (SPEC §8.2, 0.5 s).
    pub fn buffer_delay(&self) -> u64 {
        self.vbv_bits * crate::time::HZ / self.max_bps
    }

    /// The program's frame period, 27 MHz ticks.
    pub fn period(&self) -> u64 {
        let (n, d) = self.format.fps();
        crate::time::HZ * u64::from(d) / u64::from(n)
    }

    /// Its longest picture, 27 MHz ticks: a frame period, or in film mode three fields or
    /// three frame periods where the format allows ([`Format::longest_halves`]).
    pub fn longest_picture(&self) -> u64 {
        self.period() * self.format.longest_halves(self.film) / 2
    }

    /// The mux's parameters of this program's video stream delivered at `rate_bps`
    /// (transport): the decoder model of its codec and format (H.222.0 §2.4.2.3 for MPEG-2,
    /// §2.14.3.1 for H.264, `tb_mux::VideoTstd`) and its buffer delay.
    pub fn mux_video(&self, rate_bps: u64) -> tb_mux::VideoConfig {
        let pid = self.psip.video.pid.pid();
        match self.codec.tstd(self.format) {
            Some(t) => tb_mux::VideoConfig::new(pid, &t, rate_bps, self.buffer_delay()),
            // MPEG-2 as before tb_mux::VideoTstd: the level's Rx, MBn not modeled
            None => tb_mux::VideoConfig {
                pid,
                rx_bps: self.format.rx_bps(),
                rate_bps,
                buffer_delay: self.buffer_delay(),
                es_priority_on_key: false,
                codec: tb_mux::VideoCodec::Mpeg2,
                mb: None,
            },
        }
    }

    /// The mux's parameters of this program's stream from a format switch on
    /// ([`ProgramPlan::mux_video`]), delivered at `rate_bps`.
    pub fn mux_reconfig(&self, rate_bps: u64) -> tb_mux::VideoReconfig {
        let v = self.mux_video(rate_bps);
        tb_mux::VideoReconfig {
            rx_bps: v.rx_bps,
            buffer_delay: v.buffer_delay,
            rate_bps: Some(rate_bps),
            codec: v.codec,
            mb: v.mb,
            not_before: None,
        }
    }
}

/// x264's speed presets the configuration accepts (`video.preset`).
pub use tb_encoder_client::proto::params::Preset as X264Preset;

/// A program's video codec and its encoder's settings (`video.codec`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecPlan {
    /// MPEG-2 on the hub's own encoder (`codec = "mpeg2"`, the default).
    Mpeg2,
    /// H.264 from libx264 in a sandboxed worker (`codec = "h264"`).
    H264 {
        /// x264's speed preset (`video.preset`).
        preset: X264Preset,
        /// Its frame threads (`video.threads`).
        threads: u8,
        /// The most the encoder may hold pictures back, ms: what Δ leaves of the time from
        /// a picture's submission to the start of its delivery ([`h264_latency_ms`]).
        latency_ms: u64,
    },
}

/// The B pictures between references in x264's presets above `ultrafast`.
const X264_BFRAMES: u64 = 3;

/// What Δ leaves an H.264 encoder of a program at `fps` for its own delay, ms of whole
/// pictures of the longest kind (`longest`, half frame periods: [`Format::longest_halves`])
/// (SPEC §5.2): a picture is submitted Δ before it is presented, and its access unit must be
/// in the mux by DTS − D. Its decoding time is up to two pictures before its presentation
/// (x264's reordering: two frame periods, or two pictures of three fields or frames in film
/// mode), so the encoder has Δ − D less those, less the mux margin (0.1 s), a period for the
/// worker's work on the last picture and one for the hub, which sends a converted picture
/// after its tick and takes access units once a tick. In film mode the hub decides a picture
/// up to two frame periods after its first field (`tb_timeline::film`), which it also takes.
/// (Measured on bagel, 480i: x264 holding 13 frames, 433 ms, gave access units up to 555 ms
/// after their pictures, so the bound must leave more than the frames x264 holds.) At most
/// the longest bound a session takes (`MAX_LATENCY_MS`, 600 ms): a longer Δ leaves the rest
/// unused.
pub fn h264_latency_ms(delay_ms: u64, (fps_n, fps_d): (u32, u32), longest: u64) -> u64 {
    let (n, d) = (u64::from(fps_n), u64::from(fps_d));
    let period_ms = 1000 * d / n;
    // the two reordered pictures (`longest` periods), the worker and the hub, the film
    // assembler
    let periods = longest + 2 + if longest > 2 { 2 } else { 0 };
    let ms = delay_ms
        .saturating_sub(500 + 100 + periods * period_ms)
        .min(tb_encoder_client::proto::params::MAX_LATENCY_MS);
    let pictures = h264_pictures_in(ms, (fps_n, fps_d), longest);
    pictures * 1000 * d * longest / (2 * n)
}

/// Whole pictures of `longest` half frame periods at `fps` in `ms`.
fn h264_pictures_in(ms: u64, (fps_n, fps_d): (u32, u32), longest: u64) -> u64 {
    let (n, d) = (u64::from(fps_n), u64::from(fps_d));
    ms * n * 2 / (1000 * d * longest)
}

impl CodecPlan {
    /// The codec.
    pub fn codec(self) -> crate::encode::Codec {
        match self {
            CodecPlan::Mpeg2 => crate::encode::Codec::Mpeg2,
            CodecPlan::H264 { .. } => crate::encode::Codec::H264,
        }
    }

    /// H.264: x264's reordering depth R, the pictures by which a decoding time lies before
    /// its presentation time (`tb_encoder_client::Latency::reorder`, which a worker reports
    /// when it opens): 2 for the presets with B pictures (three, in x264's default pyramid),
    /// 0 for `ultrafast` (none). The server needs it before the worker opens, to plan a
    /// switch (SPEC §12.1); the encoder checks it against the worker's. MPEG-2: 0.
    pub fn reorder(self) -> u32 {
        match self {
            CodecPlan::H264 {
                preset: X264Preset::Ultrafast,
                ..
            } => 0,
            CodecPlan::H264 { .. } => 2,
            CodecPlan::Mpeg2 => 0,
        }
    }

    /// The highest ceiling of a program in format `f`. MPEG-2: [`Format::max_bps`]. H.264:
    /// the level's Max Video Bit Rate (SCTE 128-1 Table 10), and what the T-STD's MBn drains
    /// (Rbx × 184/188, H.222.0 §2.14.3.1) less 250 kbit/s for the PES headers and PCRs; the
    /// exact transport rate is checked against it when the configuration is read.
    pub fn max_bps(self, f: Format) -> u64 {
        match (self, f.h264(), self.tstd(f)) {
            (CodecPlan::H264 { .. }, Some(row), Some(t)) => row
                .level
                .max_bps()
                .min((t.mb.rbx_bps * 184 / 188).saturating_sub(250_000)),
            _ => f.max_bps(),
        }
    }

    /// The buffer of a program in format `f` at ceiling `max_bps`: `max_bps` × D (0.5 s),
    /// MPEG-2's within the level's vbv_buffer_size and in its units of 16,384 bits (H.262
    /// §6.3.3).
    pub fn vbv_bits(self, f: Format, max_bps: u64) -> u64 {
        match self {
            CodecPlan::Mpeg2 => ((max_bps / 2).min(f.max_vbv()) / 16_384) * 16_384,
            CodecPlan::H264 { .. } => max_bps / 2,
        }
    }

    /// The T-STD of the stream in format `f`, for H.264 (High profile at the format's level,
    /// no HRD signaled: the leak method); `None` for MPEG-2.
    pub fn tstd(self, f: Format) -> Option<tb_mux::VideoTstd> {
        match self {
            CodecPlan::Mpeg2 => None,
            CodecPlan::H264 { .. } => {
                tb_mux::VideoTstd::h264(H264_PROFILE_IDC, f.h264()?.level.idc(), None)
            }
        }
    }
}

/// `profile_idc` of the H.264 the server makes: High (SCTE 128-1 Table 6; x264 checks it).
pub const H264_PROFILE_IDC: u8 = 100;

/// The `constraint_set` flags of x264's High profile SPS: none (SCTE 128-1 Table 6:
/// constraint_set0 to 3 are 0 for High).
pub const H264_CONSTRAINT_FLAGS: u8 = 0;

/// One carrier.
#[derive(Debug, Clone, PartialEq)]
pub struct CarrierPlan {
    /// 1..=16: the modulator's input slot.
    pub id: u8,
    /// Where its stream goes.
    pub destination: Destination,
    /// The lineup the tables are built from.
    pub lineup: Carrier,
    /// The programs, in lineup order.
    pub programs: Vec<ProgramPlan>,
    /// Interface (index into [`OutputPlan::interfaces`]), if any.
    pub interface: Option<usize>,
    /// Transport rate left for video after audio, tables and the null floor (the statmux
    /// pool, before conversion to elementary rates).
    pub video_pool_ts: u64,
}

/// Statistical multiplexing settings (SPEC §8.4).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StatmuxPlan {
    /// Exponent α.
    pub alpha: f64,
    /// Largest change per tick.
    pub max_step: f64,
    /// Smallest change made.
    pub hysteresis: f64,
}

/// One output interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfacePlan {
    /// Its name.
    pub name: String,
    /// Local address.
    pub address: Option<Ipv4Addr>,
    /// Multicast TTL.
    pub ttl: u32,
}

/// Output settings.
#[derive(Debug, Clone, PartialEq)]
pub struct OutputPlan {
    /// Carrier rate.
    pub rate: TsRate,
    /// Packets per datagram.
    pub per: PerDatagram,
    /// The longest time between two PCRs of a program, ms.
    pub pcr_interval_ms: u64,
    /// Mux lead, ms.
    pub lead_ms: u64,
    /// The constant delay Δ from a frame's capture deadline to its presentation (SPEC §5.2).
    pub delay_ms: u64,
    /// Interfaces.
    pub interfaces: Vec<InterfacePlan>,
    /// Null floor kept free, fraction.
    pub null_floor: f64,
    /// Run the independent checker on every carrier's output (SPEC §11.2).
    pub self_check: bool,
    /// Who sends each datagram at its time.
    pub pacing: Pacing,
}

/// Who sends each datagram at its time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pacing {
    /// The kernel where it can (`SO_TXTIME` on an interface whose queueing discipline is
    /// `fq`), the pacer thread elsewhere.
    Auto,
    /// The kernel: the server does not start where it cannot.
    Kernel,
    /// The pacer thread.
    Thread,
}

/// A value that must not be printed: a passphrase, an HTTP header that may carry a token. Its
/// `Debug` and `Display` show only its length, so a plan can be printed (`--check`, logs, the
/// API) without it; [`Secret::expose`] is the one way to the text.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// The secret text, for the one place that uses it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "<redacted: {} characters>", self.0.chars().count())
    }
}

impl std::fmt::Display for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}

/// An SRT passphrase: 10 to 79 characters (SRT's limits; its socket builder panics on any
/// other length), redacted when printed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SrtPassphrase(Secret);

impl SrtPassphrase {
    /// `text` if it is 10 to 79 characters long.
    pub fn new(text: String) -> Option<Self> {
        (10..=79)
            .contains(&text.chars().count())
            .then_some(SrtPassphrase(Secret(text)))
    }

    /// The passphrase, for the SRT socket.
    pub fn expose(&self) -> &str {
        self.0.expose()
    }
}

/// A live input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputPlan {
    /// An RTMP listener accepting one publisher on `app`/`key`.
    Rtmp {
        /// The input's id.
        id: String,
        /// Where to listen.
        bind: std::net::SocketAddr,
        /// Application name.
        app: String,
        /// Stream key (a type that formats as its length only, so the plan can be printed).
        key: tb_rtmp::StreamKey,
    },
    /// MPEG-TS over UDP or RTP.
    TsUdp {
        /// The input's id.
        id: String,
        /// Where to listen.
        bind: std::net::SocketAddr,
        /// The only address datagrams are taken from (`None`: any sender).
        source: Option<std::net::IpAddr>,
    },
    /// MPEG-TS over SRT, as a listener serving one caller at a time.
    Srt {
        /// The input's id.
        id: String,
        /// Where to listen.
        bind: std::net::SocketAddr,
        /// The passphrase callers must use (AES-128), if any.
        passphrase: Option<SrtPassphrase>,
        /// The receive latency.
        latency: std::time::Duration,
    },
    /// An HLS or Low-Latency HLS pull.
    Hls {
        /// The input's id.
        id: String,
        /// The multivariant or media playlist.
        url: url::Url,
        /// The highest variant bandwidth to take, bit/s.
        max_bandwidth: Option<u64>,
    },
    /// A file, looped (for tests and standby).
    File {
        /// The input's id.
        id: String,
        /// The file.
        path: PathBuf,
    },
}

impl InputPlan {
    /// `rtmp`, `ts_udp` or `file`, as the file names the kinds.
    pub fn kind(&self) -> &'static str {
        match self {
            InputPlan::Rtmp { .. } => "rtmp",
            InputPlan::TsUdp { .. } => "ts_udp",
            InputPlan::Srt { .. } => "srt",
            InputPlan::Hls { .. } => "hls",
            InputPlan::File { .. } => "file",
        }
    }

    /// The input's id.
    pub fn id(&self) -> &str {
        match self {
            InputPlan::Rtmp { id, .. }
            | InputPlan::TsUdp { id, .. }
            | InputPlan::Srt { id, .. }
            | InputPlan::Hls { id, .. }
            | InputPlan::File { id, .. } => id,
        }
    }
}

/// The whole validated configuration.
#[derive(Debug, Clone)]
pub struct Plant {
    /// Output.
    pub output: OutputPlan,
    /// GPS − UTC.
    pub leap: LeapSeconds,
    /// Daylight saving.
    pub dst: DstRule,
    /// Guide.
    pub guide: GuideConfig,
    /// Video device.
    pub video: VideoDevice,
    /// The transform kernel's thread blocks.
    pub transform_blocks: TransformBlocks,
    /// Where live inputs' video is decoded.
    pub decode: DecodePlan,
    /// Pictures decoded on the card stay there (`None`: all come through host memory).
    pub card: Option<CardPlan>,
    /// Inputs a decoder worker serves (`[video] inputs_per_worker`; 1: a worker for each).
    pub inputs_per_worker: u8,
    /// Cores the machine keeps idle: inputs move to software decoding only while more are
    /// idle (`[video] spare_cpu_cores`; not given: a quarter of the machine's, two at least).
    pub spare_cpu_cores: f64,
    /// An input's first place is the card's decoder (`[video] placement = "measured"`, the
    /// default), not the capacity table's (`"table"`); the governor corrects either.
    pub placement_measured: bool,
    /// A live input's session is locked to the output's ticks (`[video] input_clock =
    /// "lock"`) instead of following the producer's clock by an estimate (`"follow"`, the
    /// default): `tb_timeline::MapperConfig::lock`.
    pub input_clock_locked: bool,
    /// Control API address.
    pub control: Option<std::net::SocketAddr>,
    /// The state file: table versions and the source ids given out (`[state] file`, by
    /// default in the state directory); `None`: nothing is kept across restarts.
    pub state: Option<PathBuf>,
    /// The modulator's supervisor, if configured.
    pub device: Option<DevicePlan>,
    /// The guide's schedule file.
    pub schedule: Option<PathBuf>,
    /// Statistical multiplexing, if enabled.
    pub statmux: Option<StatmuxPlan>,
    /// Carriers.
    pub carriers: Vec<CarrierPlan>,
    /// Inputs.
    pub inputs: Vec<InputPlan>,
    /// Rating systems of our own, one RRT each, regions distinct.
    pub ratings: Vec<tb_psip::rating::RatingSystem>,
    /// Step-down under sustained overload.
    pub overload: OverloadPlan,
    /// Telemetry.
    pub telemetry: TelemetryPlan,
    /// The passthrough gates' settings (`[passthrough]`).
    pub passthrough: PassPlan,
    /// `[experiment]`, if the file has it (GUIDE §13; not for production).
    pub experiment: Option<ExperimentPlan>,
    /// What loads but has no effect, or works otherwise than the file may suggest, each with
    /// the key named: printed by `--check`, logged at start.
    pub warnings: Vec<String>,
}

/// How the new stream of a video switch starts (`[experiment] switch_gap`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SwitchGap {
    /// As in production (SPEC §9.4 "The splice"): the new stream counts on delivery from the
    /// old stream's last DTS, so its first access unit may enter the mux only a picture's
    /// worth before its DTS.
    #[default]
    Splice,
    /// The new stream's first access unit enters the mux its whole buffer delay D before its
    /// DTS, after the old stream's last DTS: no picture is presented for about D.
    Full,
}

/// `[experiment]` (GUIDE §13): how video switches are made, and switches on a schedule, for an
/// investigation on the plant. Not for production; `None` in [`Plant::experiment`] unless the
/// table is in the file.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ExperimentPlan {
    /// The services it applies to (empty: every one).
    pub services: Vec<String>,
    /// Every this many process ticks the program's encoder is switched to a new session of
    /// the format it is on, through the step-down machinery (SPEC §12.1).
    pub switch_every: Option<u64>,
    /// Video passthrough is blocked for `.1` ticks every `.0` ticks (`PT-EXPERIMENT`).
    pub pass_block: Option<(u64, u64)>,
    /// How a switch's new stream starts.
    pub gap: SwitchGap,
    /// The least lead (DTS less the first slot it may enter the mux in) of a switch's new
    /// stream's first access unit, ticks (at most its D: the mux never starts one earlier).
    pub min_lead: u64,
    /// The outgoing stream of a switch ends with its end code (sequence_end_code, end of
    /// sequence).
    pub end_code: bool,
    /// The mux keeps the old stream's delivery rate across a switch.
    pub keep_mux_rate: bool,
    /// The mux keeps the old stream's buffer delay and Rx across a switch.
    pub keep_buffer_delay: bool,
    /// An MPEG-2 switch keeps the picture cadence (`switch_fill = "repeats"`): the outgoing
    /// stream goes on with repeats of its last picture until the incoming stream's first
    /// picture, one frame period after the last repeat.
    pub fill_repeats: bool,
    /// A new MPEG-2 session's GOP time codes count the program's frame periods from its start
    /// (`switch_gop_timecode = "continue"`) instead of from 0.
    pub continue_timecode: bool,
    /// The encoder's pictures are dropped for `.1` ticks every `.0` ticks, then it goes on
    /// with a key frame (`video_pause_every_s`, `video_pause_ms`).
    pub pause: Option<(u64, u64)>,
}

impl ExperimentPlan {
    /// Whether it applies to `service`.
    pub fn applies(&self, service: &str) -> bool {
        self.services.is_empty() || self.services.iter().any(|s| s == service)
    }

    /// The least lead the new stream's first access unit must have, for a stream of buffer
    /// delay `d`: `d` in [`SwitchGap::Full`], else [`ExperimentPlan::min_lead`], at most `d`.
    pub fn lead(&self, d: u64) -> u64 {
        match self.gap {
            SwitchGap::Full => d,
            SwitchGap::Splice => self.min_lead.min(d),
        }
    }

    /// The settings of the file's table, checked: services that are configured, positive
    /// periods, a block shorter than its period.
    fn from_file(f: &ExperimentFile, services: &[&str]) -> Result<Self, ConfigError> {
        for s in &f.services {
            if !services.contains(&s.as_str()) {
                return Err(rule(format!("experiment: no service {s:?}")));
            }
        }
        let ticks = |name: &str, v: Option<f64>| -> Result<Option<u64>, ConfigError> {
            match v {
                None => Ok(None),
                Some(x) if (1.0..=86_400.0).contains(&x) => {
                    Ok(Some((x * crate::time::HZ as f64) as u64))
                }
                Some(_) => Err(rule(format!("experiment: {name} must be 1 to 86400"))),
            }
        };
        let switch_every = ticks("switch_every_s", f.switch_every_s)?;
        let pass_block = match (
            ticks("pass_block_every_s", f.pass_block_every_s)?,
            ticks("pass_block_for_s", f.pass_block_for_s)?,
        ) {
            (None, None) => None,
            (Some(e), Some(b)) if b < e => Some((e, b)),
            _ => {
                return Err(rule(
                    "experiment: pass_block_every_s and pass_block_for_s go together, the block \
                     shorter than its period",
                ));
            }
        };
        let gap = match f.switch_gap.as_deref() {
            None | Some("splice") => SwitchGap::Splice,
            Some("full") => SwitchGap::Full,
            Some(x) => {
                return Err(rule(format!(
                    "experiment: switch_gap {x:?}: splice or full"
                )));
            }
        };
        let min_lead_ms = f.switch_min_lead_ms.unwrap_or(0);
        if min_lead_ms > 1000 {
            return Err(rule("experiment: switch_min_lead_ms at most 1000"));
        }
        Ok(ExperimentPlan {
            services: f.services.clone(),
            switch_every,
            pass_block,
            gap,
            min_lead: min_lead_ms * crate::time::HZ / 1000,
            end_code: f.switch_end_code.unwrap_or(true),
            keep_mux_rate: f.switch_keep_mux_rate.unwrap_or(false),
            keep_buffer_delay: f.switch_keep_buffer_delay.unwrap_or(false),
            fill_repeats: match f.switch_fill.as_deref() {
                None | Some("none") => false,
                Some("repeats") => true,
                Some(x) => {
                    return Err(rule(format!(
                        "experiment: switch_fill {x:?}: none or repeats"
                    )));
                }
            },
            continue_timecode: match f.switch_gop_timecode.as_deref() {
                None | Some("restart") => false,
                Some("continue") => true,
                Some(x) => {
                    return Err(rule(format!(
                        "experiment: switch_gop_timecode {x:?}: restart or continue"
                    )));
                }
            },
            pause: match (
                ticks("video_pause_every_s", f.video_pause_every_s)?,
                f.video_pause_ms,
            ) {
                (None, None) => None,
                (Some(e), Some(ms)) if (1..=5000).contains(&ms) && ms * 27_000 < e => {
                    Some((e, ms * 27_000))
                }
                _ => {
                    return Err(rule(
                        "experiment: video_pause_every_s and video_pause_ms go together, the \
                         pause 1 to 5000 ms and shorter than its period",
                    ));
                }
            },
        })
    }
}

/// Telemetry settings (`[telemetry]`, docs/SERVER.md "Telemetry").
#[derive(Debug, Clone, PartialEq)]
pub struct TelemetryPlan {
    /// The exporters, without their headers.
    export: tb_telemetry::Config,
    /// More HTTP headers on every export request (redacted when printed).
    pub headers: Vec<(String, Secret)>,
    /// How often the carrier, service, input and process summaries are reported; `None`: never.
    pub summaries: Option<std::time::Duration>,
}

impl TelemetryPlan {
    /// The exporters' configuration, headers and all (the one place they are exposed).
    pub fn exporter(&self) -> tb_telemetry::Config {
        tb_telemetry::Config {
            headers: self
                .headers
                .iter()
                .map(|(k, v)| (k.clone(), v.expose().to_owned()))
                .collect(),
            ..self.export.clone()
        }
    }
}

fn telemetry_plan(t: &TelemetryFile) -> Result<TelemetryPlan, ConfigError> {
    let url = |what: &str, u: &Option<String>| -> Result<Option<String>, ConfigError> {
        match u {
            Some(u)
                if !url::Url::parse(u).is_ok_and(|p| matches!(p.scheme(), "http" | "https")) =>
            {
                Err(rule(format!(
                    "telemetry.{what}: {u:?} is not an http:// or https:// URL"
                )))
            }
            Some(u) => Ok(Some(u.clone())),
            None => Ok(None),
        }
    };
    // What the HTTP client refuses when the exporters are built: a header name must be an
    // RFC 9110 token, a value visible ASCII, spaces and tabs.
    for (k, v) in &t.headers {
        let token = |c: char| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c);
        if k.is_empty() || !k.chars().all(token) {
            return Err(rule(format!(
                "telemetry.headers: {k:?} is not an HTTP header name"
            )));
        }
        if !v
            .chars()
            .all(|c| c == ' ' || c == '\t' || c.is_ascii_graphic())
        {
            return Err(rule(format!(
                "telemetry.headers.{k}: the value has characters a header cannot carry"
            )));
        }
    }
    let log_level = match t.log_level.as_str() {
        "trace" => tracing::Level::TRACE,
        "debug" => tracing::Level::DEBUG,
        "info" => tracing::Level::INFO,
        "warn" => tracing::Level::WARN,
        "error" => tracing::Level::ERROR,
        x => {
            return Err(rule(format!(
                "telemetry.log_level: {x:?} is not trace, debug, info, warn or error"
            )));
        }
    };
    if t.metrics_interval_s == 0 || t.timeout_s == 0 {
        return Err(rule(
            "telemetry: metrics_interval_s and timeout_s must be at least 1",
        ));
    }
    let export = tb_telemetry::Config {
        logs: url("logs", &t.logs)?,
        metrics: url("metrics", &t.metrics)?,
        log_level,
        metrics_interval: std::time::Duration::from_secs(t.metrics_interval_s),
        timeout: std::time::Duration::from_secs(t.timeout_s),
        service_name: t.service_name.clone(),
        instance: t.instance.clone(),
        resource: t.resource.clone().into_iter().collect(),
        headers: Vec::new(),
    };
    // Summaries by default only when there is somewhere for them to go.
    let every = t
        .summary_interval_s
        .unwrap_or(if export.logs.is_some() { 10 } else { 0 });
    Ok(TelemetryPlan {
        headers: t
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), Secret(v.clone())))
            .collect(),
        summaries: (every > 0).then(|| std::time::Duration::from_secs(every)),
        export,
    })
}

/// The modulator's supervisor settings (SPEC §10, §13.2 `[device]`).
#[derive(Debug, Clone)]
pub struct DevicePlan {
    /// `http://10.42.0.184`.
    pub base_url: String,
    /// Where the credentials are read from at start (never from this file).
    pub credentials_file: PathBuf,
    /// Supervisor settings.
    pub supervisor: tb_eqam::supervisor::SupervisorConfig,
    /// What the box should hold: the RF plan and one stream per carrier.
    pub desired: tb_eqam::plan::DesiredState,
}

impl PartialEq for DevicePlan {
    fn eq(&self, o: &Self) -> bool {
        self.base_url == o.base_url && self.credentials_file == o.credentials_file
    }
}

fn device_plan(
    d: &DeviceFile,
    carriers: &[CarrierPlan],
    rate: u64,
) -> Result<DevicePlan, ConfigError> {
    use tb_eqam::plan::{DesiredState, ModulePlan, RfPlan, SlotConfig, StreamTable};
    use tb_eqam::supervisor::{ReconcileMode, SupervisorConfig};
    use tb_eqam::types::{FirstChannel, OutputLevel, Owner, Proto, Slot, StreamUrl};
    let bad = |what: &str, e: &dyn std::fmt::Display| rule(format!("[device] {what}: {e}"));
    // The supervisor speaks plain HTTP/1.0 to `http://host[:port]` (`device::Http`).
    match url::Url::parse(&d.base_url) {
        Ok(u)
            if u.scheme() == "http"
                && u.host().is_some()
                && u.path() == "/"
                && u.query().is_none() => {}
        _ => {
            return Err(rule(format!(
                "[device] base_url {:?}: http://host or http://host:port, nothing after it",
                d.base_url
            )));
        }
    }
    let mode = match d.reconcile.as_str() {
        "report" => ReconcileMode::Report,
        "apply" => ReconcileMode::Apply,
        x => return Err(rule(format!("[device] reconcile {x:?}: report or apply"))),
    };
    if d.rf_module.len() != 4 {
        return Err(rule("[device] needs exactly four rf_module entries"));
    }
    let mut mods = Vec::new();
    for want in 1..=4u8 {
        let m = d
            .rf_module
            .iter()
            .find(|m| m.module == want)
            .ok_or_else(|| rule(format!("[device] rf_module {want} missing")))?;
        mods.push(ModulePlan {
            first_channel: FirstChannel::new(m.first_channel)
                .map_err(|e| bad("first_channel", &e))?,
            qam: m.qam.parse().map_err(|e| bad("qam", &e))?,
            map: m.plan.parse().map_err(|e| bad("plan", &e))?,
            carriers_on: m.carriers_on,
        });
    }
    let modules: [ModulePlan; 4] = [mods[0], mods[1], mods[2], mods[3]];
    if !(10..=3600).contains(&d.status_interval_s) {
        return Err(rule(format!(
            "[device] status_interval_s {} must be 10..=3600 (the box's pages are slow to read)",
            d.status_interval_s
        )));
    }
    // Each carrier sent to the network goes out on its slot's module: it must be on, and the
    // carrier rate must fit that module's modulation, not only 256-QAM Annex B's.
    for c in carriers {
        if matches!(c.destination, Destination::File(_)) {
            continue;
        }
        let m = usize::from((c.id - 1) / 4);
        let (n, letter) = (m + 1, ["A", "B", "C", "D"][usize::from((c.id - 1) % 4)]);
        if !modules[m].carriers_on[usize::from((c.id - 1) % 4)] {
            return Err(rule(format!(
                "[device] rf_module {n}: carriers_on turns carrier {letter} off, and carrier {} \
                 (slot {}) is configured: turn it on, or remove the carrier",
                c.id, c.id
            )));
        }
        let payload = match modules[m].qam {
            tb_eqam::types::QamMode::Qam256B => QAM256_PAYLOAD,
            tb_eqam::types::QamMode::Qam64B => QAM64_PAYLOAD,
            q => {
                return Err(rule(format!(
                    "[device] rf_module {n}: {q:?} carries carrier {}, and the payload rate of \
                     Annex A on this box is not known (its symbol rate is set on the box): \
                     use 256B or 64B",
                    c.id
                )));
            }
        };
        let max = payload - payload * 3 / 1000;
        if rate > max {
            return Err(rule(format!(
                "[device] rf_module {n} is {:?} ({payload} bit/s): carrier {} at ts_rate {rate} \
                 is too fast; at most {max} (0.3 % under the payload for the box's own \
                 packets)",
                modules[m].qam, c.id
            )));
        }
    }
    let rf = RfPlan::new(
        OutputLevel::new(d.level_dbmv).map_err(|e| bad("level_dbmv", &e))?,
        modules,
    )
    .map_err(|e| bad("rf plan", &e))?;
    let owner: Owner = match &d.owner {
        Some(o) => o.parse().map_err(|e| bad("owner", &e))?,
        None => Owner::default(),
    };
    // Only the slots the file names are managed: a carrier sent to the network, and a slot
    // cleared on purpose. Every other slot (a carrier written to a file among them) is left
    // as the box holds it.
    let mut streams = StreamTable::new(owner);
    let mut programs = std::collections::BTreeMap::new();
    for c in carriers {
        let (proto, a) = match &c.destination {
            Destination::Udp(a) => (Proto::Udp, a),
            Destination::Rtp(a) => (Proto::Rtp, a),
            Destination::File(_) => continue,
        };
        let url = StreamUrl::new(proto, *a.ip(), a.port()).map_err(|e| bad("stream URL", &e))?;
        let slot = Slot::new(c.id).map_err(|e| bad("slot", &e))?;
        streams = streams
            .with(slot, SlotConfig::Assigned { url })
            .map_err(|e| bad("streams", &e))?;
        programs.insert(slot, stream_info_programs(&c.lineup));
    }
    for &n in &d.clear_slots {
        let slot = Slot::new(n).map_err(|e| bad("clear_slots", &e))?;
        if streams.get(slot).is_some() {
            return Err(rule(format!(
                "[device] clear_slots: slot {n} is carrier {n}'s, which is sent to the network"
            )));
        }
        streams = streams
            .with(slot, SlotConfig::Empty)
            .map_err(|e| bad("clear_slots", &e))?;
    }
    Ok(DevicePlan {
        base_url: d.base_url.clone(),
        credentials_file: d.credentials_file.clone(),
        supervisor: SupervisorConfig {
            mode,
            status_interval: std::time::Duration::from_secs(d.status_interval_s),
            defect_d_limit: d
                .defect_d_limit_h
                .map(|h| std::time::Duration::from_secs(h * 3600)),
            write_rf_plan: d.write_rf_plan,
            ..SupervisorConfig::default()
        },
        desired: DesiredState {
            rf,
            streams,
            programs,
        },
    })
}

/// A carrier's programs as the modulator's Stream Info page should list them.
///
/// A program's service_type does not change what is expected here. The page lists what the
/// box reads from the PAT and the PMTs: PMT PID, program number and a label per stream_type.
/// The service_type and the component_list_descriptor of a parameterized service (0x07) are
/// in the CVCT, which the box passes through in MPTS mode (`docs/EQAM-420B.md`). A 7.1
/// E-AC-3 track is stream_type 0x87 like any E-AC-3 track, so it is expected as
/// [`EAC3_STREAM_INFO_LABEL`]. **Unknown, not seen live:** what the box does with an E-AC-3
/// access unit of two syncframes, the second a dependent substream (its FPGA parses AC-3 frame
/// sync in audio PES, SPEC §8.3), and whether Stream Info then lists the stream as expected.
/// A difference shows as `ProgramsMismatch` with what the box printed.
fn stream_info_programs(lineup: &Carrier) -> Vec<tb_eqam::pages::streaminfo::DetectedProgram> {
    use tb_eqam::pages::streaminfo::{DetectedEs, DetectedProgram};
    lineup
        .programs()
        .iter()
        .map(|p| {
            let video = match p.video.codec {
                VideoCodec::Mpeg2 => "MPEG-2 Video",
                VideoCodec::H264 { .. } => "AVC/H.264 Video",
            };
            let mut streams = vec![DetectedEs {
                pid: p.video.pid.pid().get(),
                kind: video.into(),
            }];
            streams.extend(p.audio.iter().map(|a| {
                DetectedEs {
                    pid: a.pid.pid().get(),
                    kind: match a.codec {
                        AudioCodec::Ac3(_) => "AC3 Audio",
                        AudioCodec::Eac3(_) => EAC3_STREAM_INFO_LABEL,
                    }
                    .into(),
                }
            }));
            DetectedProgram {
                pmt_pid: p.pmt_pid.pid().get(),
                program_number: p.number.get(),
                streams,
            }
        })
        .collect()
}

/// A/52 Table 5.18 rates, kbit/s, by `frmsizecod / 2`.
pub const AC3_RATES: [u32; 19] = [
    32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640,
];

/// Bit/s the transport stream spends on an AC-3 or E-AC-3 track of `kbps` at 48 kHz: the
/// frame (`kbps` × 4 bytes in both syntaxes: A/52 Table 5.18, and two 16-bit words per kbit/s
/// for E-AC-3 of six blocks, §E2.3.1.3), a 14-byte PES header, whole packets, 31.25 frames a
/// second (SPEC §6.2; `tb_mux::audio_ts_rate_for`).
pub fn audio_ts_bps(kbps: u32) -> u64 {
    tb_mux::audio_ts_rate_for(u64::from(kbps) * 4)
}

fn parse_dest(s: &str) -> Result<Destination, ConfigError> {
    let addr = |a: &str| -> Result<SocketAddrV4, ConfigError> {
        a.parse().map_err(|_| rule(format!("bad address {a:?}")))
    };
    if let Some(a) = s
        .strip_prefix("udp://")
        .or_else(|| s.strip_prefix("UDP://"))
    {
        Ok(Destination::Udp(addr(a)?))
    } else if let Some(a) = s
        .strip_prefix("rtp://")
        .or_else(|| s.strip_prefix("RTP://"))
    {
        Ok(Destination::Rtp(addr(a)?))
    } else if let Some(p) = s.strip_prefix("file:") {
        Ok(Destination::File(PathBuf::from(p)))
    } else {
        Err(rule(format!("destination {s:?}: udp://, rtp:// or file:")))
    }
}

/// A program's codec and its encoder's settings from its `video` table. `delay_ms` is Δ.
fn codec_plan(
    number: u16,
    v: &VideoProgFile,
    format: Format,
    delay_ms: u64,
    film: bool,
) -> Result<CodecPlan, ConfigError> {
    match v.codec.as_deref() {
        None | Some("mpeg2" | "mpeg2video") => {
            if v.preset.is_some() || v.threads.is_some() {
                return Err(rule(format!(
                    "program {number}: video preset and threads are for codec = \"h264\""
                )));
            }
            Ok(CodecPlan::Mpeg2)
        }
        Some("h264") => {
            let preset = match v.preset.as_deref() {
                None => X264Preset::Veryfast,
                Some(name) => X264Preset::ALL
                    .into_iter()
                    .find(|p| p.name() == name)
                    .ok_or_else(|| {
                        let names: Vec<&str> = X264Preset::ALL.iter().map(|p| p.name()).collect();
                        rule(format!(
                            "program {number}: video preset {name:?}: {}",
                            names.join(", ")
                        ))
                    })?,
            };
            let threads = v.threads.unwrap_or(2);
            let longest = format.longest_halves(film);
            let latency_ms = h264_latency_ms(delay_ms, format.fps(), longest);
            let max = tb_encoder_client::proto::params::MAX_THREADS;
            if threads == 0 || threads > max {
                return Err(rule(format!(
                    "program {number}: video threads must be 1..={max}"
                )));
            }
            // x264's delay: its lookahead (at least its B pictures), a picture more for each
            // frame thread, and with frame threads its B pictures and one more again
            // (tb-encworker); it must fit what Δ leaves, in pictures of the longest kind.
            let frames = h264_pictures_in(latency_ms, format.fps(), longest);
            let t = u64::from(threads);
            let need = X264_BFRAMES + (t - 1) + if t > 1 { X264_BFRAMES + 1 } else { 0 };
            if latency_ms < tb_encoder_client::proto::params::MIN_LATENCY_MS || frames < need {
                let (n, d) = (u64::from(format.fps().0), u64::from(format.fps().1));
                let wanted = (need * 1000 * d * longest)
                    .div_ceil(2 * n)
                    .max(tb_encoder_client::proto::params::MIN_LATENCY_MS);
                let pictures = if longest > 2 {
                    " (film mode: pictures of up to three fields or frames, and the hub's two \
                     frame periods of deciding them)"
                } else {
                    ""
                };
                return Err(rule(format!(
                    "program {number}: an H.264 encoder with {threads} threads needs about \
                     {wanted} ms of delay at {}{pictures}, and output delay_ms = {delay_ms} \
                     leaves it {latency_ms} ms (Δ − 0.5 s − 0.1 s − two pictures and two frame \
                     periods): raise delay_ms or lower threads",
                    format.name()
                )));
            }
            if format.h264().is_none() {
                return Err(rule(format!(
                    "program {number}: {} is not an H.264 format of SCTE 128-1 Tables 9A-9C",
                    format.name()
                )));
            }
            Ok(CodecPlan::H264 {
                preset,
                threads,
                latency_ms,
            })
        }
        Some(x) => Err(rule(format!(
            "program {number}: video codec {x:?}: mpeg2 or h264"
        ))),
    }
}

/// The rules of an H.264 program that need its whole plan, at every rung of its ladder: the
/// encoder's session (SCTE 128-1's formats and Table 10's limits, `SessionParams::check`) and
/// the transport rate within what the T-STD's MBn drains (H.222.0 §2.14.3.1). Sets the
/// program's PSIP video to High profile at the highest level of its ladder (a stream may use
/// a lower one, H.222.0 §2.6.65).
fn h264_checks(p: &mut ProgramPlan, pcr_ms: u64) -> Result<(), ConfigError> {
    let CodecPlan::H264 { .. } = p.codec else {
        return Ok(());
    };
    let n = p.psip.number.get();
    let mut level = 0;
    for &f in &p.ladder {
        let rung = p.at(f);
        let params = rung
            .h264_params(0)
            .ok_or_else(|| rule(format!("program {n}: {} has no H.264 format", f.name())))?;
        let signaled = params
            .check()
            .map_err(|e| rule(format!("program {n}: H.264 at {}: {e}", f.name())))?;
        let tstd = p
            .codec
            .tstd(f)
            .ok_or_else(|| rule(format!("program {n}: no T-STD for {}", f.name())))?;
        let ts = rung.video_ts_bps(pcr_ms);
        if ts > tstd.max_ts_bps() {
            return Err(rule(format!(
                "program {n}: H.264 {} at max_kbps {} needs {ts} bit/s of transport, more \
                 than MBn drains at level {} ({} bit/s, H.222.0 §2.14.3.1)",
                f.name(),
                rung.max_bps / 1000,
                signaled.format.level.idc(),
                tstd.max_ts_bps()
            )));
        }
        level = level.max(signaled.format.level.idc());
    }
    p.psip.video.codec = VideoCodec::H264 {
        profile_idc: H264_PROFILE_IDC,
        constraint_flags: H264_CONSTRAINT_FLAGS,
        level_idc: level,
    };
    Ok(())
}

impl ProgramPlan {
    /// The H.264 encoder's session of this plan (`None` for another codec): its format, the
    /// ceiling as cap and buffer at D = 0.5 s, x264's preset and threads, an IDR picture every
    /// half second (the MPEG-2 GOP) at `phase`, no HRD (so the statmux can change its rate),
    /// the latency Δ leaves, and film mode where its pictures can be longer than a frame
    /// period ([`Format::longest_halves`]).
    pub fn h264_params(
        &self,
        phase: u32,
    ) -> Option<tb_encoder_client::proto::params::SessionParams> {
        use tb_encoder_client::proto::params::{FrameRate, RateCap, SessionParams};
        let CodecPlan::H264 {
            preset,
            threads,
            latency_ms,
        } = self.codec
        else {
            return None;
        };
        let (w, h) = self.format.size();
        let (n, d) = self.format.fps();
        let mut s = SessionParams::new(
            w,
            h,
            FrameRate::from_rational(n, d)?,
            self.format.scan(),
            RateCap::with_standard_delay(self.max_bps),
        );
        s.preset = preset;
        s.threads = threads;
        s.max_latency_ms = latency_ms;
        s.idr_interval = u16::try_from(self.format.gop()).ok()?;
        s.idr_phase = u16::try_from(phase).ok()? % s.idr_interval.max(1);
        s.hrd = false;
        s.film = self.format.longest_halves(self.film) > 2;
        Some(s)
    }
}

/// Parses and validates a configuration, on a host without a state directory
/// ([`load_with`]).
pub fn load(text: &str) -> Result<Plant, ConfigError> {
    load_with(text, &Host::default())
}

/// Parses and validates a configuration into the plan the server runs: a function of the text
/// and of what [`Host`] says, nothing else.
pub fn load_with(text: &str, host: &Host) -> Result<Plant, ConfigError> {
    let f: File = toml::from_str(text)?;
    let o = &f.output;
    let rate = TsRate::new(o.ts_rate).ok_or_else(|| rule("ts_rate out of range"))?;
    if rate.bps() > MAX_TS_RATE {
        return Err(rule(format!(
            "ts_rate must be at most {MAX_TS_RATE}: 0.3 % under the 256-QAM payload rate \
             {QAM256_PAYLOAD}, the room the modulator needs for its own packets"
        )));
    }
    let per = PerDatagram::new(o.packets_per_datagram)
        .ok_or_else(|| rule("packets_per_datagram 1..=7"))?;
    if o.pcr_interval_ms == 0 || o.pcr_interval_ms > 100 {
        return Err(rule("pcr_interval_ms must be 1..=100"));
    }
    // The pacer keeps this much of each carrier queued ahead of its time; more than a few
    // hundred milliseconds only delays every stream and grows the queues.
    if !(1..=500).contains(&o.mux_lead_ms) {
        return Err(rule(format!(
            "mux_lead_ms {} must be 1..=500 (default 20)",
            o.mux_lead_ms
        )));
    }
    // GPS − UTC: 18 s since 2017-01-01 (A/65 §6.1); the STT is wrong by any error here.
    if f.psip.gps_utc_offset > 60 {
        return Err(rule(format!(
            "gps_utc_offset {} must be 0..=60 (it is the leap seconds since 1980: 18 since 2017)",
            f.psip.gps_utc_offset
        )));
    }
    for (name, v) in [
        ("alpha", f.statmux.alpha()),
        ("max_step", f.statmux.max_step()),
        ("hysteresis", f.statmux.hysteresis()),
    ] {
        // tb_statmux::Controller::new: alpha in [0, 1], max_step and hysteresis in [0, 1)
        let ok = if name == "alpha" {
            (0.0..=1.0).contains(&v)
        } else {
            (0.0..1.0).contains(&v)
        };
        if !ok {
            return Err(rule(format!(
                "statmux {name} {v} must be in {}",
                if name == "alpha" { "[0, 1]" } else { "[0, 1)" }
            )));
        }
    }
    let pacing = match o.pacing.as_str() {
        "auto" => Pacing::Auto,
        "kernel" => Pacing::Kernel,
        "thread" => Pacing::Thread,
        x => return Err(rule(format!("pacing {x:?}: auto, kernel or thread"))),
    };
    if !(0.0..0.5).contains(&o.null_floor) {
        return Err(rule("null_floor must be in [0, 0.5)"));
    }
    if o.delay_ms < 600 || o.delay_ms > 5000 {
        return Err(rule(
            "delay_ms must be 600..=5000 (encode budget + D + margin)",
        ));
    }
    let dst = match f.psip.dst_rule.as_str() {
        "us" => DstRule::Us,
        "none" => DstRule::None,
        x => return Err(rule(format!("dst_rule {x:?}: us or none"))),
    };
    let guide = GuideConfig {
        windows: f.psip.eit_windows,
        ett_unique_extension: f.psip.ett_unique_extension,
        placeholders: f.psip.placeholders,
        service_location: f.psip.service_location,
    };
    if guide.windows == 0 || guide.windows > 128 {
        return Err(rule("eit_windows must be 1..=128"));
    }
    let video = match f.video.device.as_str() {
        "cuda" => VideoDevice::Cuda(f.video.gpu),
        "hip" => VideoDevice::Hip(f.video.gpu),
        "ref" => VideoDevice::Ref,
        x => return Err(rule(format!("video device {x:?}: cuda, hip or ref"))),
    };
    let decode = match (f.video.decode.as_str(), video) {
        ("host", _) | ("device", VideoDevice::Ref) => DecodePlan::Host,
        ("device", VideoDevice::Cuda(_) | VideoDevice::Hip(_)) => {
            let share = f.video.decoder_share;
            if !(share > 0.0 && share <= 1.0) {
                return Err(rule("video decoder_share must be in (0, 1]"));
            }
            DecodePlan::Device {
                hw: match video {
                    VideoDevice::Hip(_) => tb_decoder_client::proto::wire::HwDecode::Vaapi,
                    _ => tb_decoder_client::proto::wire::HwDecode::Cuda,
                },
                share,
            }
        }
        (x, _) => return Err(rule(format!("video decode {x:?}: device or host"))),
    };
    let card = match (f.video.decode_pictures.as_str(), decode) {
        ("host", _) | ("device", DecodePlan::Host) => None,
        ("device", DecodePlan::Device { .. }) => {
            if !(16..=4096).contains(&f.video.decode_pool_mb) {
                return Err(rule("video decode_pool_mb must be 16 to 4096"));
            }
            Some(CardPlan {
                region_bytes: f.video.decode_pool_mb << 20,
            })
        }
        (x, _) => {
            return Err(rule(format!("video decode_pictures {x:?}: device or host")));
        }
    };
    let transform_blocks = match f.video.transform_blocks.as_str() {
        "auto" => TransformBlocks::Auto,
        "usual" => TransformBlocks::Usual,
        x => match x.parse() {
            Ok(n) if tb_device::kernel::XF_BLOCKS.contains(&n) => TransformBlocks::Fixed(n),
            _ => {
                return Err(rule(format!(
                    "video transform_blocks {x:?}: \"auto\", \"usual\", or one of \"8\", \"16\", \"32\", \"64\""
                )));
            }
        },
    };

    let mut services = HashMap::new();
    for s in &f.services {
        if services.insert(s.id.clone(), s).is_some() {
            return Err(rule(format!("service {:?} defined twice", s.id)));
        }
    }
    let mut inputs = Vec::new();
    let mut input_ids = HashSet::new();
    {
        let i = &f.input;
        let ids = i
            .rtmp
            .iter()
            .map(|x| &x.id)
            .chain(i.udp.iter().map(|x| &x.id))
            .chain(i.srt.iter().map(|x| &x.id))
            .chain(i.hls.iter().map(|x| &x.id))
            .chain(i.file.iter().map(|x| &x.id));
        for id in ids {
            if !input_ids.insert(id.clone()) {
                return Err(rule(format!("input {id:?} defined twice")));
            }
        }
        for x in &i.rtmp {
            inputs.push(InputPlan::Rtmp {
                id: x.id.clone(),
                bind: x.bind,
                app: x.app.clone(),
                key: tb_rtmp::StreamKey::from(x.key.clone()),
            });
        }
        for x in &i.udp {
            inputs.push(InputPlan::TsUdp {
                id: x.id.clone(),
                bind: x.bind,
                source: x.sender,
            });
        }
        for x in &i.srt {
            let passphrase = match &x.passphrase {
                None => None,
                Some(p) => Some(SrtPassphrase::new(p.clone()).ok_or_else(|| {
                    rule(format!(
                        "input.srt {:?}: passphrase must be 10 to 79 characters",
                        x.id
                    ))
                })?),
            };
            if !(20..=5000).contains(&x.buffer_ms) {
                return Err(rule(format!(
                    "input.srt {:?}: buffer_ms {} must be 20..=5000 (default 200)",
                    x.id, x.buffer_ms
                )));
            }
            inputs.push(InputPlan::Srt {
                id: x.id.clone(),
                bind: x.bind,
                passphrase,
                latency: std::time::Duration::from_millis(x.buffer_ms),
            });
        }
        for x in &i.hls {
            let url = url::Url::parse(&x.url)
                .ok()
                .filter(|u| matches!(u.scheme(), "http" | "https"))
                .ok_or_else(|| {
                    rule(format!(
                        "input.hls {:?}: url {:?} is not http(s)",
                        x.id, x.url
                    ))
                })?;
            inputs.push(InputPlan::Hls {
                id: x.id.clone(),
                url,
                max_bandwidth: x.max_variant_kbps.map(|k| k * 1000),
            });
        }
        for x in &i.file {
            inputs.push(InputPlan::File {
                id: x.id.clone(),
                path: x.path.clone(),
            });
        }
    }

    let pass = pass_plan(&f.passthrough)?;
    let any_pass = f
        .carriers
        .iter()
        .flat_map(|c| &c.programs)
        .any(|p| p.video.passthrough || p.audio.iter().any(|a| a.passthrough));
    if any_pass {
        let need = o.delay_ms + 1000;
        if f.passthrough.latency_ms < need {
            return Err(rule(format!(
                "passthrough latency_ms {} must be at least {need}: output delay_ms plus the \
                 jitter buffer's 1000, the time the encoder path of an opted-in program takes \
                 on its own (the hold delays its packets the rest of the way)",
                f.passthrough.latency_ms
            )));
        }
    }
    let mut warnings = Vec::new();
    if !f.statmux.enabled {
        for (k, v) in [
            ("alpha", f.statmux.alpha),
            ("max_step", f.statmux.max_step),
            ("hysteresis", f.statmux.hysteresis),
        ] {
            if v.is_some() {
                warnings.push(format!(
                    "statmux.{k} is set and the statmux is off (statmux.enabled = false): it has \
                     no effect"
                ));
            }
        }
    }
    let mut carriers = Vec::new();
    let mut ids = HashSet::new();
    let mut tsids = HashSet::new();
    let mut dests = HashSet::new();
    let mut channels = HashSet::new();
    let mut source_ids = HashSet::new();
    let mut used_services = HashSet::new();
    let mut used_inputs = HashSet::new();
    for c in &f.carriers {
        if !(1..=16).contains(&c.id) || !ids.insert(c.id) {
            return Err(rule(format!(
                "carrier id {} must be 1..=16 and unique",
                c.id
            )));
        }
        let tsid = c.tsid.unwrap_or(0x0100 + u16::from(c.id));
        if !tsids.insert(tsid) {
            return Err(rule(format!("TSID {tsid:#x} used twice")));
        }
        let destination = parse_dest(&c.destination)?;
        if !dests.insert(format!("{destination:?}")) {
            return Err(rule(format!("destination {} used twice", c.destination)));
        }
        if c.programs.len() > 6 {
            return Err(rule(format!(
                "carrier {}: at most 6 programs in MPTS mode",
                c.id
            )));
        }
        let mut programs = Vec::new();
        let mut budget = 0u64;
        let mut video_budget = 0u64;
        for (index, p) in c.programs.iter().enumerate() {
            let s = services.get(&p.service).ok_or_else(|| {
                rule(format!(
                    "program {}: unknown service {:?}",
                    p.number, p.service
                ))
            })?;
            if !used_services.insert(p.service.clone()) {
                return Err(rule(format!("service {:?} placed twice", p.service)));
            }
            let number = ProgramNumber::new(p.number).ok_or_else(|| rule("program number 0"))?;
            if !(1..=6).contains(&p.number) {
                return Err(rule(
                    "program numbers are 1..=6 (PIDs follow from them, SPEC §7.1)",
                ));
            }
            let base = 0x30 + 0x10 * (p.number - 1);
            let format = Format::parse(&p.video.format)?;
            let film = p.film.as_deref() == Some("auto");
            let codec = codec_plan(p.number, &p.video, format, o.delay_ms, film)?;
            let max_bps = p.video.max_kbps * 1000;
            if max_bps < 1_000_000 || max_bps > codec.max_bps(format) {
                return Err(rule(format!(
                    "program {}: max_kbps must be 1000..={} for {:?} in {}",
                    p.number,
                    codec.max_bps(format) / 1000,
                    format,
                    codec.codec().name()
                )));
            }
            let vbv_bits = codec.vbv_bits(format, max_bps);
            if p.audio.len() > 3 {
                return Err(rule(format!(
                    "program {}: at most 3 audio tracks",
                    p.number
                )));
            }
            // A/53-3 §5.1.3; A/71 §4 for 0x07.
            let service_type = match s.service_type.as_deref() {
                None | Some("digital_tv") => ServiceType::DigitalTv,
                Some("parameterized") => ServiceType::Parameterized,
                Some(x) => {
                    return Err(rule(format!(
                        "service {:?}: service_type {x:?}: digital_tv (0x02, the default) or \
                         parameterized (0x07, A/71)",
                        s.id
                    )));
                }
            };
            let parameterized = service_type == ServiceType::Parameterized;
            let service = if parameterized {
                tb_ac3::broadcast::ServiceType::Parameterized
            } else {
                tb_ac3::broadcast::ServiceType::DigitalTelevision
            };
            let mut audio = Vec::new();
            let mut ps_audio = Vec::new();
            for (k, a) in p.audio.iter().enumerate() {
                if !crate::iso639::is_code(&a.language) {
                    return Err(rule(format!(
                        "program {} ({:?}): audio {}: language {:?} is not an ISO 639-2 code \
                         (three lower-case letters such as eng, spa, fra, deu; A/65 §6.10)",
                        p.number,
                        p.service,
                        k + 1,
                        a.language
                    )));
                }
                let lang = Lang::new(&a.language)?;
                let codec = match a.codec.as_str() {
                    "ac3" => tb_ac3::Codec::Ac3,
                    "eac3" => tb_ac3::Codec::Eac3,
                    x => return Err(rule(format!("audio codec {x:?}: ac3 or eac3"))),
                };
                let (channels, acmod) = match a.layout.as_str() {
                    "mono" => (1u8, 1u8),
                    "stereo" => (2, 2),
                    "5.1" => (6, 7),
                    // 7.1 is E-AC-3 only, on a parameterized service (A/53-6 §7.1, §7.2)
                    "auto" if codec == tb_ac3::Codec::Eac3 && parameterized => (8, 7),
                    "auto" => (6, 7),
                    "7.1" => (8, 7),
                    x => {
                        return Err(rule(format!(
                            "audio layout {x:?}: mono, stereo, 5.1, 7.1 or auto"
                        )));
                    }
                };
                if a.layout == "7.1" && codec != tb_ac3::Codec::Eac3 {
                    return Err(rule(format!(
                        "program {}: audio {}: layout = \"7.1\" needs codec = \"eac3\": AC-3 \
                         codes at most 5.1 (A/52 §5.4.2.3), and 7.1 is E-AC-3 independent \
                         substream 0 with a dependent substream (A/53-6 §7.2.8.4)",
                        p.number,
                        k + 1
                    )));
                }
                if a.layout == "7.1" && !parameterized {
                    return Err(rule(format!(
                        "program {}: audio {}: layout = \"7.1\" needs service_type = \
                         \"parameterized\" on service {:?}: service_type 0x02 allows one \
                         E-AC-3 substream of at most 5.1 (A/53-6 §7.1, §7.1.5); 7.1 is for \
                         service_type 0x07 (A/53-6 §7.2; A/71). Receivers that do not know \
                         0x07 do not show such a channel",
                        p.number,
                        k + 1,
                        s.id
                    )));
                }
                // The AC-3 descriptor's bit_rate_code (A/52 Table A4.3); E-AC-3's has none.
                let idx = match codec {
                    tb_ac3::Codec::Ac3 => AC3_RATES
                        .iter()
                        .position(|&r| r == a.kbps)
                        .filter(|&i| i <= 15)
                        .ok_or_else(|| {
                            rule(format!("audio kbps {} is not an A/52 rate ≤ 448", a.kbps))
                        })?,
                    tb_ac3::Codec::Eac3 => {
                        let (min, max) = if channels == 8 {
                            (EAC3_SEVEN_ONE_MIN_KBPS, EAC3_SEVEN_ONE_MAX_KBPS)
                        } else {
                            (32, EAC3_MAX_KBPS)
                        };
                        if !(min..=max).contains(&a.kbps) {
                            return Err(rule(format!(
                                "audio kbps {} for eac3 {} must be {min}..={max}",
                                a.kbps, a.layout
                            )));
                        }
                        0
                    }
                };
                let auto = a.layout == "auto";
                if a.input_track == Some(0) {
                    return Err(rule("audio input_track counts from 1"));
                }
                let plan = AudioPlan {
                    lang,
                    codec,
                    channels,
                    kbps: a.kbps,
                    input_track: a.input_track,
                    auto,
                    mode_kbps: match (auto, channels) {
                        (true, 8) => [
                            a.kbps.min(96),
                            a.kbps.min(192),
                            a.kbps.min(EAC3_MAX_KBPS),
                            a.kbps,
                        ],
                        (true, _) => [a.kbps.min(96), a.kbps.min(192), a.kbps, a.kbps],
                        _ => [a.kbps; 4],
                    },
                    service,
                    passthrough: None,
                };
                // Every mode the track may send must be one the encoder can code.
                let mut widest = None;
                for &m in plan.modes() {
                    let cfg = plan.encoder_config(m).map_err(|e| {
                        rule(format!(
                            "program {}: audio {} ({} {} at {} kbit/s): {e}",
                            p.number,
                            k + 1,
                            a.codec,
                            a.layout,
                            plan.kbps_for(m)
                        ))
                    })?;
                    widest = Some(cfg);
                }
                let priority = if k == 0 { 1 } else { 2 };
                let (codec_desc, described) = match widest {
                    Some(tb_ac3::AnyConfig::Eac3(_) | tb_ac3::AnyConfig::Eac3SevenOne(_)) => {
                        // From the stream the encoder makes (A/53-3 §5.8.1.3; A/52 §G3.5,
                        // Table G.3: '101' for 7.1).
                        let f = plan.eac3_fields(usize::from(channels)).ok_or_else(|| {
                            rule(format!(
                                "program {}: audio {}: no E-AC-3 descriptor for its stream",
                                p.number,
                                k + 1
                            ))
                        })?;
                        (
                            AudioCodec::Eac3(Eac3Descriptor {
                                audio_service_type: f.audio_service_type,
                                number_of_channels: f.number_of_channels,
                                main: Some((k as u8, priority)),
                                asvc: None,
                                lang,
                            }),
                            // what a passed frame must be for this descriptor to stay true:
                            // the descriptor has no rate, the track's is the ceiling
                            tb_passthrough::Described {
                                rate: tb_passthrough::DescribedRate::AtMost(a.kbps * 1000),
                                bsmod: f.audio_service_type,
                                // an auto track's descriptor switches with its mode at the
                                // frame (on_air): any of its three modes' values
                                channels: if auto {
                                    let code = |c: usize| {
                                        plan.eac3_fields(c).map(|f| f.number_of_channels)
                                    };
                                    let n = f.number_of_channels;
                                    let five = code(6).unwrap_or(n);
                                    tb_passthrough::DescribedChannels::Eac3Any([
                                        code(1).unwrap_or(n),
                                        code(2).unwrap_or(n),
                                        five,
                                        if channels == 8 {
                                            code(8).unwrap_or(n)
                                        } else {
                                            five
                                        },
                                    ])
                                } else {
                                    tb_passthrough::DescribedChannels::Eac3(f.number_of_channels)
                                },
                            },
                        )
                    }
                    _ => (
                        AudioCodec::Ac3(Ac3Descriptor {
                            bit_rate_index: idx as u8,
                            surround_mode: 0,
                            bsmod: 0,
                            acmod,
                            max_channels: auto.then_some(6),
                            rate_upper_limit: auto,
                            mainid: k as u8,
                            priority,
                            asvcflags: 0,
                            lang,
                        }),
                        tb_passthrough::Described {
                            rate: if auto {
                                tb_passthrough::DescribedRate::AtMost(a.kbps * 1000)
                            } else {
                                tb_passthrough::DescribedRate::Exactly(a.kbps * 1000)
                            },
                            bsmod: 0,
                            channels: if auto {
                                tb_passthrough::DescribedChannels::AtMost(6)
                            } else {
                                tb_passthrough::DescribedChannels::Acmod(acmod)
                            },
                        },
                    ),
                };
                let passthrough = match (a.passthrough, &a.dialnorm) {
                    (false, None) => None,
                    (false, Some(_)) => {
                        return Err(rule(format!(
                            "program {}: audio {}: dialnorm is for passthrough = true",
                            p.number,
                            k + 1
                        )));
                    }
                    (true, d) => {
                        if p.live.is_none() {
                            return Err(rule(format!(
                                "program {}: audio {}: passthrough needs a live input (a \
                                 standby input and the slate are always encoded)",
                                p.number,
                                k + 1
                            )));
                        }
                        let dialnorm = match d {
                            None => tb_passthrough::DialnormPolicy::default(),
                            Some(DialnormFile::Named(n)) if n == "measured" => {
                                tb_passthrough::DialnormPolicy::default()
                            }
                            Some(DialnormFile::One(v)) if (1..=31).contains(v) => {
                                tb_passthrough::DialnormPolicy::Exactly(*v)
                            }
                            Some(DialnormFile::Range([lo, hi]))
                                if (1..=31).contains(lo) && (*lo..=31).contains(hi) =>
                            {
                                tb_passthrough::DialnormPolicy::Range(*lo, *hi)
                            }
                            Some(_) => {
                                return Err(rule(format!(
                                    "program {}: audio {}: dialnorm is \"measured\" (the \
                                     default), 1..=31, or [low, high] within it (A/52 §5.4.2.8)",
                                    p.number,
                                    k + 1
                                )));
                            }
                        };
                        Some(AudioPassPlan {
                            dialnorm,
                            described,
                        })
                    }
                };
                audio.push(AudioPlan {
                    passthrough,
                    ..plan
                });
                ps_audio.push(Audio {
                    pid: EsPid::new(base + 4 + k as u16)?,
                    codec: codec_desc,
                    audio_type: 0,
                    component_name: a.name.as_deref().map(Mss::eng),
                    max_channels: tb_psip::descriptor::MaxChannels::new(channels)
                        .ok_or_else(|| rule("audio channels"))?,
                });
                budget += audio_ts_bps(a.kbps);
            }
            // Every track here is a complete main service (bsmod 0); 0x02 needs an AC-3 one.
            if !parameterized && !p.audio.is_empty() && !p.audio.iter().any(|a| a.codec == "ac3") {
                return Err(rule(format!(
                    "program {}: every audio track is E-AC-3; service {:?} is an ordinary \
                     channel (service_type 0x02), which needs an AC-3 main track (A/53-3 \
                     §5.1.3.1). Add a track with codec = \"ac3\", or set service_type = \
                     \"parameterized\" on the service (0x07 allows E-AC-3-only audio, A/53-6 \
                     §7.2)",
                    p.number, s.id
                )));
            }
            let number_ch = ChannelNumber::parse(&s.channel).ok_or_else(|| {
                rule(format!(
                    "service {:?}: channel {:?} is not major.minor",
                    s.id, s.channel
                ))
            })?;
            if !channels.insert(number_ch) {
                return Err(rule(format!("channel {number_ch} used twice")));
            }
            let source_id = SourceId::new(s.source_id)
                .ok_or_else(|| rule(format!("service {:?}: source_id must be 1..=4095", s.id)))?;
            if !source_ids.insert(source_id) {
                return Err(rule(format!("source_id {} used twice", s.source_id)));
            }
            if p.captions && p.subtitles.is_some() {
                return Err(rule(format!(
                    "program {} ({:?}): captions = true and subtitles: the subtitle file's \
                     captions take the input's place (one caption service is sent). Keep one",
                    p.number, p.service
                )));
            }
            let captions = if p.captions || p.subtitles.is_some() {
                vec![
                    CaptionService {
                        lang: Lang::ENG,
                        kind: CaptionKind::Line21 { field2: false },
                        easy_reader: false,
                        wide: true,
                    },
                    CaptionService {
                        lang: Lang::ENG,
                        kind: CaptionKind::Digital(
                            ServiceNumber::new(1).ok_or_else(|| rule("service 1"))?,
                        ),
                        easy_reader: false,
                        wide: true,
                    },
                ]
            } else {
                Vec::new()
            };
            for l in p.live.iter().chain(&p.standby) {
                if !input_ids.contains(l) {
                    return Err(rule(format!("program {}: unknown input {l:?}", p.number)));
                }
                // One use per input: each has one socket (or file reader) and one decoder.
                if !used_inputs.insert(l.clone()) {
                    return Err(rule(format!("input {l:?} is used twice")));
                }
            }
            let psip = Program {
                number,
                pmt_pid: EsPid::new(base)?,
                video: Video {
                    pid: EsPid::new(base + 1)?,
                    codec: VideoCodec::Mpeg2,
                    captions,
                    leak_valid: false,
                },
                audio: ps_audio,
                rating: None,
                channel: Channel {
                    number: number_ch,
                    short_name: ShortName::new(&s.name)?,
                    long_name: s.long_name.as_deref().map(Mss::eng),
                    source_id,
                    service_type,
                    hidden: false,
                    hide_guide: false,
                    etm: EtmLocation::None,
                },
            };
            let min_bps = p
                .video
                .min_kbps
                .map_or((max_bps / 4).max(1_000_000), |k| k * 1000);
            if min_bps == 0 || min_bps > max_bps {
                return Err(rule(format!(
                    "program {}: min_kbps must be 1..=max_kbps",
                    p.number
                )));
            }
            let mut ladder = vec![format];
            match &p.ladder {
                None if format != Format::F480i => ladder.push(Format::F480i),
                None => {}
                Some(list) => {
                    for s in list {
                        let f = Format::parse(s)?;
                        if let CodecPlan::H264 { .. } = codec
                            && f.h264().is_none()
                        {
                            return Err(rule(format!(
                                "program {}: ladder: {s} is not an H.264 format of SCTE 128-1",
                                p.number
                            )));
                        }
                        let (w, _) = f.size();
                        let (lw, _) = ladder[ladder.len() - 1].size();
                        if w >= lw || ladder.contains(&f) {
                            return Err(rule(format!(
                                "program {}: ladder {list:?}: each format smaller than the one before",
                                p.number
                            )));
                        }
                        ladder.push(f);
                    }
                }
            }
            if !f.statmux.enabled {
                for (k, set) in [
                    ("min_kbps", p.video.min_kbps.is_some()),
                    ("weight", p.video.weight.is_some()),
                ] {
                    if set {
                        warnings.push(format!(
                            "carrier {} program {} ({:?}): video.{k} is the statmux's, and the \
                             statmux is off: the program always gets its max_kbps",
                            c.id, p.number, p.service
                        ));
                    }
                }
            }
            let weight = p.video.weight.unwrap_or(1.0);
            if weight.is_nan() || weight <= 0.0 {
                return Err(rule(format!(
                    "program {}: weight must be positive",
                    p.number
                )));
            }
            let passthrough = match (p.video.passthrough, p.video.vbv_delay.as_deref()) {
                (false, None) => None,
                (false, Some(_)) => {
                    return Err(rule(format!(
                        "program {}: vbv_delay is for passthrough = true",
                        p.number
                    )));
                }
                (true, v) => {
                    if p.live.is_none() {
                        return Err(rule(format!(
                            "program {}: video passthrough needs a live input (a standby input \
                             and the slate are always encoded)",
                            p.number
                        )));
                    }
                    let vbv_delay = match (v, codec) {
                        (None, _) | (Some("accept"), CodecPlan::Mpeg2) => {
                            tb_passthrough::VbvDelay::Accept
                        }
                        (Some("strict"), CodecPlan::Mpeg2) => tb_passthrough::VbvDelay::Strict,
                        (Some("accept" | "strict"), _) => {
                            return Err(rule(format!(
                                "program {}: vbv_delay is MPEG-2's (H.264 has no such field)",
                                p.number
                            )));
                        }
                        (Some(x), _) => {
                            return Err(rule(format!(
                                "program {}: vbv_delay {x:?}: strict or accept",
                                p.number
                            )));
                        }
                    };
                    Some(VideoPassPlan { vbv_delay })
                }
            };
            let mut psip = psip;
            // An MPEG-2 stream that may pass with a coded vbv_delay is moved from MBn to EBn
            // by the leak method only when an STD_descriptor says so (H.222.0 §2.4.2.3,
            // §2.6.32; tb_passthrough::VbvDelay).
            psip.video.leak_valid = codec == CodecPlan::Mpeg2
                && passthrough.is_some_and(|v| v.vbv_delay == tb_passthrough::VbvDelay::Accept);
            let mut plan = ProgramPlan {
                index,
                service: p.service.clone(),
                psip,
                format,
                codec,
                max_bps,
                min_bps,
                weight,
                vbv_bits,
                priority: p.video.priority,
                audio,
                live: p.live.clone(),
                subtitles: p.subtitles.clone(),
                source_captions: p.captions && p.subtitles.is_none(),
                standby: p.standby.clone(),
                ladder,
                passthrough,
                raster_source: match p.video.raster.as_deref() {
                    None | Some("source") => true,
                    Some("fixed") => false,
                    Some(x) => {
                        return Err(rule(format!(
                            "program {}: raster {x:?}: source or fixed",
                            p.number
                        )));
                    }
                },
                rung: Rung::default(),
                film: match p.film.as_deref() {
                    None | Some("off") => false,
                    Some("auto") => true,
                    Some(x) => {
                        return Err(rule(format!(
                            "program {}: film {x:?}: auto or off",
                            p.number
                        )));
                    }
                },
            };
            h264_checks(&mut plan, o.pcr_interval_ms)?;
            video_budget += if f.statmux.enabled {
                plan.ts_bps_for(plan.min_bps, o.pcr_interval_ms)
            } else {
                plan.video_ts_bps(o.pcr_interval_ms)
            };
            programs.push(plan);
        }
        // Tables: PAT, PMTs, PSIP base and the guide, generously (SPEC §6.5 table). The mux's
        // carousel never sends more, whatever the guide holds.
        budget += tb_mux::TABLE_BUDGET_BPS;
        let usable = (rate.bps() as f64 * (1.0 - o.null_floor)) as u64;
        let video_pool_ts = usable.saturating_sub(budget);
        budget += video_budget;
        if budget > usable {
            return Err(rule(format!(
                "carrier {}: programs need {} bit/s, {} available after the null floor",
                c.id, budget, usable
            )));
        }
        // With the statmux, a passing program's need is inelastic: the floors of the others and
        // the ceilings of every program that may pass must fit the smallest pool (every auto
        // audio track at its ceiling), so every need can always be funded (SPEC §8.4).
        if f.statmux.enabled && programs.iter().any(|p| p.passthrough.is_some()) {
            let overhead = video_overhead_ts(&programs, o.pcr_interval_ms);
            let pool = pool_es(video_pool_ts, overhead);
            let params: Vec<tb_statmux::ProgramParams> = programs
                .iter()
                .map(|p| tb_statmux::ProgramParams {
                    min_bps: p.min_bps,
                    max_bps: p.max_bps,
                    weight: p.weight,
                })
                .collect();
            let ceilings: Vec<Option<u64>> = programs
                .iter()
                .map(|p| p.passthrough.map(|_| p.max_bps))
                .collect();
            tb_statmux::check_worst_case(pool, &params, &ceilings).map_err(|e| {
                rule(format!(
                    "carrier {}: with video passthrough the statmux must be able to fund every \
                     passing program at its max_kbps beside the others' min_kbps: {e}",
                    c.id
                ))
            })?;
        }
        let lineup = Carrier::new(tsid, programs.iter().map(|p| p.psip.clone()).collect())?;
        carriers.push(CarrierPlan {
            id: c.id,
            destination,
            lineup,
            programs,
            interface: None,
            video_pool_ts,
        });
    }

    let mut interfaces = Vec::new();
    for (k, i) in o.interfaces.iter().enumerate() {
        for &cid in &i.carriers {
            let c = carriers
                .iter_mut()
                .find(|c| c.id == cid)
                .ok_or_else(|| rule(format!("interface {}: no carrier {cid}", i.name)))?;
            if c.interface.replace(k).is_some() {
                return Err(rule(format!("carrier {cid} on two interfaces")));
            }
        }
        // IP_MULTICAST_TTL takes 0..=255; 0 keeps the datagrams on the host
        if !(1..=255).contains(&i.multicast_ttl) {
            return Err(rule(format!(
                "interface {}: multicast_ttl {} must be 1..=255",
                i.name, i.multicast_ttl
            )));
        }
        interfaces.push(InterfacePlan {
            name: i.name.clone(),
            address: i.address,
            ttl: i.multicast_ttl,
        });
    }

    // With interfaces declared, a carrier sent to the network must leave on one of them: one
    // in no list would go out of whatever the routing table picks.
    if !o.interfaces.is_empty() {
        for c in &carriers {
            if c.interface.is_none() && !matches!(c.destination, Destination::File(_)) {
                return Err(rule(format!(
                    "carrier {} is in no [[output.interface]] carriers list: add it to the \
                     interface it leaves on",
                    c.id
                )));
            }
        }
    }
    let ov = &f.overload;
    if !(ov.window_s >= 1.0
        && ov.recover_s >= ov.window_s
        && ov.threshold > 0.0
        && ov.threshold < 1.0)
    {
        return Err(rule(
            "overload: window_s at least 1, recover_s at least window_s, threshold in (0, 1)",
        ));
    }
    let overload = OverloadPlan {
        enabled: ov.enabled,
        window: (ov.window_s * crate::time::HZ as f64) as u64,
        threshold: ov.threshold,
        recover: (ov.recover_s * crate::time::HZ as f64) as u64,
    };
    let mut ratings: Vec<tb_psip::rating::RatingSystem> = Vec::new();
    for r in &f.rating_systems {
        let dims = r
            .dimensions
            .iter()
            .map(|d| tb_psip::rating::RatingDimension {
                name: d.name.clone(),
                graduated: d.graduated,
                values: d
                    .values
                    .iter()
                    .map(|v| tb_psip::rating::RatingValue {
                        abbrev: v.abbrev.clone(),
                        text: v.text.clone(),
                    })
                    .collect(),
            })
            .collect();
        let sys = tb_psip::rating::RatingSystem::new(r.region, &r.name, dims)?;
        // the RRT must fit its one section
        tb_psip::tables::rrt(&sys, tb_ts::section::Version::new(0))
            .map_err(|e| rule(format!("rating system {} ({}): {e}", r.region, r.name)))?;
        if ratings
            .iter()
            .any(|o| o.region() == sys.region() || o.name() == sys.name())
        {
            return Err(rule(format!(
                "rating system {} ({}): region and name must be unique",
                r.region, r.name
            )));
        }
        ratings.push(sys);
    }
    // Every PMT still fits its section under any rating these systems allow.
    for c in &carriers {
        c.lineup
            .check_ratings(&ratings)
            .map_err(|e| rule(format!("carrier {}: {e}", c.id)))?;
    }

    // The muxes refuse a configuration the checks above let through (a PID, an overbooked
    // carrier): build each carrier's mux configuration here so `--check` refuses it too.
    let output = OutputPlan {
        rate,
        per,
        pcr_interval_ms: o.pcr_interval_ms,
        lead_ms: o.mux_lead_ms,
        delay_ms: o.delay_ms,
        interfaces,
        null_floor: o.null_floor,
        self_check: o.self_check,
        pacing,
    };
    for c in &carriers {
        let cfg = crate::carrier::mux_config(
            c,
            &output,
            0,
            LeapSeconds(f.psip.gps_utc_offset),
            dst,
            f.statmux.enabled,
        );
        tb_mux::Mux::new(cfg).map_err(|e| rule(format!("carrier {}: mux: {e}", c.id)))?;
    }
    let experiment = match &f.experiment {
        Some(e) => {
            let services: Vec<&str> = carriers
                .iter()
                .flat_map(|c| c.programs.iter().map(|p| p.service.as_str()))
                .collect();
            Some(ExperimentPlan::from_file(e, &services)?)
        }
        None => None,
    };
    Ok(Plant {
        experiment,
        output,
        leap: LeapSeconds(f.psip.gps_utc_offset),
        dst,
        guide,
        video,
        transform_blocks,
        decode,
        card,
        inputs_per_worker: {
            if !(1..=32).contains(&f.video.inputs_per_worker) {
                return Err(rule("video inputs_per_worker must be 1 to 32"));
            }
            f.video.inputs_per_worker
        },
        placement_measured: match f.video.placement.as_str() {
            "measured" => true,
            "table" => false,
            x => return Err(rule(format!("video placement {x:?}: measured or table"))),
        },
        input_clock_locked: match f.video.input_clock.as_str() {
            "follow" => false,
            "lock" => true,
            x => return Err(rule(format!("video input_clock {x:?}: follow or lock"))),
        },
        spare_cpu_cores: {
            let c = f.video.spare_cpu_cores;
            if c == 0.0 {
                std::thread::available_parallelism()
                    .map_or(2.0, |n| (n.get() as f64 / 4.0).max(2.0))
            } else if (0.1..=1024.0).contains(&c) {
                c
            } else {
                return Err(rule("video spare_cpu_cores must be 0.1 to 1024"));
            }
        },
        control: f.control.bind,
        state: f.state.file.clone().or_else(|| {
            host.state_directory
                .as_ref()
                .map(|d| d.join(crate::tables::STATE_FILE_NAME))
        }),
        schedule: f.psip.schedule.clone(),
        statmux: f.statmux.enabled.then_some(StatmuxPlan {
            alpha: f.statmux.alpha(),
            max_step: f.statmux.max_step(),
            hysteresis: f.statmux.hysteresis(),
        }),
        warnings,
        device: f
            .device
            .as_ref()
            .map(|d| device_plan(d, &carriers, rate.bps()))
            .transpose()?,
        carriers,
        inputs,
        ratings,
        overload,
        telemetry: telemetry_plan(&f.telemetry)?,
        passthrough: pass,
    })
}

/// The video pool's fixed transport overhead of a carrier's programs: what each program's
/// video costs at an elementary rate of 0 (PES headers, PCRs), and one bit/s more.
pub fn video_overhead_ts(programs: &[ProgramPlan], pcr_ms: u64) -> u64 {
    programs.iter().map(|p| p.ts_bps_for(0, pcr_ms) + 1).sum()
}

/// The elementary pool the statmux divides, of a transport pool `pool_ts` with the programs'
/// fixed overhead `overhead_ts` (184 bytes of payload in 188). The one place this arithmetic
/// is done: the configuration's worst-case check and the hub's controllers use it.
pub fn pool_es(pool_ts: u64, overhead_ts: u64) -> u64 {
    pool_ts.saturating_sub(overhead_ts) * 184 / 188
}

/// `[passthrough]` into the gates' settings.
fn pass_plan(f: &PassthroughFile) -> Result<PassPlan, ConfigError> {
    use tb_timeline::Ticks27;
    let ms = |v: u64| Ticks27((v * 27_000) as i64);
    if f.latency_ms == 0
        || f.claim_notice_ms == 0
        || f.max_drift_ms == 0
        || f.max_group_ms == 0
        || f.max_buffer_delay_ms == 0
        || f.max_group_mib == 0
        || f.max_group_aus == 0
        || f.max_group_mib > 256
        || f.latency_ms > 30_000
        || f.hysteresis_ms > 3_600_000
        || f.resume_after_slip_ms > 3_600_000
        || f.min_slack_ms > 30_000
        || f.max_drift_ms > 30_000
    {
        return Err(rule(
            "passthrough: latency_ms (at most 30000), claim_notice_ms, max_drift_ms, \
             max_group_ms, max_buffer_delay_ms, max_group_aus and max_group_mib (at most 256) \
             must be positive, and the times within an hour",
        ));
    }
    if f.max_sound_lead_ms > 1_000
        || f.max_sound_lag_ms > 1_000
        || f.max_sound_lead_ms + f.max_sound_lag_ms < 32
    {
        return Err(rule(
            "passthrough max_sound_lead_ms and max_sound_lag_ms are at most 1000 each and \
             together at least 32 (an audio frame: a passed frame cannot be moved by less)",
        ));
    }
    if f.max_buffer_delay_ms > 10_000 {
        return Err(rule(
            "passthrough max_buffer_delay_ms is at most 10000 (H.222.0 §2.14.3.1)",
        ));
    }
    let gate = tb_passthrough::GateConfig {
        latency: ms(f.latency_ms),
        hysteresis: ms(f.hysteresis_ms),
        resume_after_slip: ms(f.resume_after_slip_ms),
        claim_notice: ms(f.claim_notice_ms),
        min_slack: ms(f.min_slack_ms),
        max_drift: ms(f.max_drift_ms),
        deep_groups: f.deep_groups,
        max_group_bytes: f.max_group_mib << 20,
        max_group_aus: f.max_group_aus,
        max_sound_lead: ms(f.max_sound_lead_ms),
        max_sound_lag: ms(f.max_sound_lag_ms),
        ..tb_passthrough::GateConfig::default()
    };
    // A group is released only once it is complete and verified, the claim notice before its
    // first access unit may enter the mux (DTS − D): the hold must leave room for that.
    let need = f.max_group_ms + f.max_buffer_delay_ms + f.claim_notice_ms + f.min_slack_ms + 100;
    if f.latency_ms < need {
        return Err(rule(format!(
            "passthrough latency_ms {} leaves no room: a group of max_group_ms must be complete \
             and verified claim_notice_ms before DTS − D (max_buffer_delay_ms), with min_slack_ms \
             to spare: at least {need}",
            f.latency_ms
        )));
    }
    Ok(PassPlan {
        gate,
        max_group: f.max_group_ms * 27_000,
        max_buffer_delay: f.max_buffer_delay_ms * 27_000,
        decode_while_passing: f.decode_while_passing,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const EXAMPLE: &str = include_str!("../totalblonder.example.toml");

    /// The key paths the example names, from its TOML and from its commented-out lines (each
    /// a TOML fragment under the table it sits in): `carrier[].program[].audio[].kbps`.
    pub(crate) fn example_keys(text: &str) -> std::collections::BTreeSet<String> {
        fn walk(prefix: &str, t: &toml::Table, out: &mut std::collections::BTreeSet<String>) {
            for (k, v) in t {
                let p = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                out.insert(p.clone());
                match v {
                    toml::Value::Table(t) => walk(&p, t, out),
                    toml::Value::Array(a) => {
                        for e in a {
                            if let toml::Value::Table(t) = e {
                                out.insert(format!("{p}[]"));
                                walk(&format!("{p}[]"), t, out);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut out = std::collections::BTreeSet::new();
        walk("", &toml::from_str(text).unwrap(), &mut out);
        // commented lines: track the table they are in (headers commented or not)
        let mut arrays: std::collections::BTreeSet<String> = Default::default();
        let mut table = String::new();
        let path_of = |name: &str, arrays: &std::collections::BTreeSet<String>| {
            let mut p = String::new();
            let mut so_far = String::new();
            for part in name.split('.') {
                if !so_far.is_empty() {
                    so_far.push('.');
                    p.push('.');
                }
                so_far.push_str(part);
                p.push_str(part);
                if arrays.contains(&so_far) {
                    p.push_str("[]");
                }
            }
            p
        };
        for line in text.lines() {
            let l = line.trim_start().trim_start_matches('#').trim();
            let header = l.split('#').next().unwrap_or("").trim();
            if let Some(name) = header.strip_prefix("[[").and_then(|h| h.strip_suffix("]]")) {
                arrays.insert(name.to_owned());
                table = path_of(name, &arrays);
                out.insert(table.trim_end_matches("[]").to_owned());
                continue;
            }
            if let Some(name) = header.strip_prefix('[').and_then(|h| h.strip_suffix(']'))
                && !name.contains(' ')
                && !name.contains('"')
            {
                table = path_of(name, &arrays);
                out.insert(table.clone());
                continue;
            }
            if line.trim_start().starts_with('#')
                && let Ok(t) = toml::from_str::<toml::Table>(l)
            {
                walk(&table, &t, &mut out);
            }
        }
        out
    }

    /// Every key the schema accepts is in the example file (set, or in a commented line), and
    /// every key the example sets in a settings table has its true default: taking the line
    /// out changes nothing, or the key is required (taking it out is an error), or the line
    /// says "(not a default)".
    #[test]
    fn the_example_lists_every_key_with_its_default() {
        let schema = crate::schema_keys::keys::<File>();
        let example = example_keys(EXAMPLE);
        let missing: Vec<&String> = schema.difference(&example).collect();
        assert!(
            missing.is_empty(),
            "keys the example does not list: {missing:#?}"
        );
        let plan = |t: &str| {
            load(t).map(|mut p| {
                p.warnings.clear();
                format!("{p:?}")
            })
        };
        let whole = plan(EXAMPLE).unwrap();
        let mut in_data = false;
        let mut wrong = Vec::new();
        for (n, line) in EXAMPLE.lines().enumerate() {
            let t = line.trim_start();
            if t.starts_with("[[") {
                in_data = true;
            } else if t.starts_with('[') {
                in_data = false;
            }
            let setting = !in_data
                && !t.starts_with('#')
                && !t.starts_with('[')
                && t.contains(" = ")
                && !line.starts_with(' ');
            if !setting || line.contains("(not a default)") {
                continue;
            }
            let without: String = EXAMPLE
                .lines()
                .enumerate()
                .filter(|(k, _)| *k != n)
                .map(|(_, l)| format!("{l}\n"))
                .collect();
            if let Ok(p) = plan(&without)
                && p != whole
            {
                wrong.push(format!("line {}: {line}", n + 1));
            }
        }
        assert!(wrong.is_empty(), "not the default: {wrong:#?}");
    }

    #[test]
    fn example_loads() {
        let p = load(EXAMPLE).unwrap();
        assert_eq!(p.carriers.len(), 2);
        assert_eq!(p.carriers[0].programs.len(), 2);
        assert_eq!(p.carriers[0].lineup.tsid(), 0x0101);
        assert_eq!(p.ratings.len(), 1);
        assert_eq!(p.ratings[0].lookup("Eirin", "R15+"), Some((0, 3)));
    }

    /// `reconcile = "apply"` manages only the slots the file names: a carrier sent to the
    /// network, and a slot in `clear_slots`. The example's carrier 2 goes to a file: its slot,
    /// and every slot no carrier uses, is left alone (it used to be cleared). The RF plan is
    /// written only with `write_rf_plan`.
    #[test]
    fn the_modulator_manages_only_the_slots_the_file_names() {
        use tb_eqam::plan::SlotConfig;
        use tb_eqam::types::Slot;
        let s = |n| Slot::new(n).unwrap();
        let d = load(EXAMPLE).unwrap().device.unwrap();
        assert!(matches!(
            d.desired.streams.get(s(1)),
            Some(SlotConfig::Assigned { .. })
        ));
        assert_eq!(d.desired.streams.get(s(2)), None);
        assert_eq!(d.desired.streams.get(s(3)), None);
        assert_eq!(d.desired.streams.name_text(s(1)).as_deref(), Some("TB1"));
        assert!(!d.supervisor.write_rf_plan);
        let with = |keys: &[(&str, &str)]| {
            let mut t = EXAMPLE.to_owned();
            for (from, to) in keys {
                assert!(t.contains(from), "{from}");
                t = t.replacen(from, to, 1);
            }
            load(&t)
        };
        let d = with(&[
            ("clear_slots = []", "clear_slots = [3]"),
            ("owner = \"TB\"", "owner = \"LAB\""),
            ("write_rf_plan = false", "write_rf_plan = true"),
        ])
        .unwrap()
        .device
        .unwrap();
        assert_eq!(d.desired.streams.get(s(3)), Some(&SlotConfig::Empty));
        assert_eq!(d.desired.streams.name_text(s(1)).as_deref(), Some("LAB1"));
        assert!(d.supervisor.write_rf_plan);
        assert!(with(&[("clear_slots = []", "clear_slots = [1]")]).is_err());
        assert!(with(&[("owner = \"TB\"", "owner = \"TB-1\"")]).is_err());
    }

    /// Table versions and source ids are kept by default where systemd gives the service a
    /// state directory (the NixOS module does); `[state] file` puts them elsewhere. Without
    /// either nothing is kept (the server warns and exports `state_persisted 0`).
    #[test]
    fn the_state_file_defaults_to_the_state_directory() {
        let host = Host {
            state_directory: Some(PathBuf::from("/var/lib/totalblonder")),
        };
        assert_eq!(
            load_with("", &host).unwrap().state,
            Some(PathBuf::from("/var/lib/totalblonder/state.json"))
        );
        assert_eq!(
            load_with("[state]\nfile = \"/srv/s.json\"\n", &host)
                .unwrap()
                .state,
            Some(PathBuf::from("/srv/s.json"))
        );
        assert_eq!(load("").unwrap().state, None);
    }

    /// Each kind of input takes its own keys and no other: a passphrase on a file input, or a
    /// bind on an HLS one, is an unknown key (it used to load and be ignored).
    #[test]
    fn an_input_takes_only_the_keys_of_its_kind() {
        let ok = load(
            "[[input.srt]]\nid = \"a\"\nbind = \"0.0.0.0:9000\"\npassphrase = \"0123456789\"\n\
             [[input.file]]\nid = \"b\"\npath = \"/x.ts\"\n\
             [[input.udp]]\nid = \"c\"\nbind = \"0.0.0.0:5000\"\nsender = \"10.0.0.1\"\n\
             [[input.hls]]\nid = \"d\"\nurl = \"https://h/x.m3u8\"\nmax_variant_kbps = 8000\n\
             [[input.rtmp]]\nid = \"e\"\nbind = \"0.0.0.0:1935\"\nkey = \"k\"\n",
        )
        .unwrap();
        assert_eq!(ok.inputs.len(), 5);
        for (bad, key) in [
            (
                "[[input.file]]\nid = \"b\"\npath = \"/x.ts\"\npassphrase = \"0123456789\"\n",
                "passphrase",
            ),
            (
                "[[input.hls]]\nid = \"d\"\nurl = \"https://h/x\"\nbind = \"0.0.0.0:1\"\n",
                "bind",
            ),
            (
                "[[input.udp]]\nid = \"c\"\nbind = \"0.0.0.0:5000\"\nbuffer_ms = 200\n",
                "buffer_ms",
            ),
            (
                "[[input.rtmp]]\nid = \"e\"\nbind = \"0.0.0.0:1935\"\n",
                "key",
            ),
            ("[[input.tcp]]\nid = \"f\"\n", "tcp"),
            (
                "[[input.file]]\nid = \"b\"\npath = \"/x\"\n[[input.udp]]\nid = \"b\"\nbind = \"0.0.0.0:1\"\n",
                "twice",
            ),
        ] {
            let e = load(bad).unwrap_err().to_string();
            assert!(e.contains(key), "{bad}: {e}");
        }
    }

    /// What the loader used to change or drop without a word is now an error, or a warning
    /// with the key named.
    #[test]
    fn silent_changes_are_errors_or_warnings() {
        let one = |head: &str, prog: &str| {
            format!(
                "{head}\n[[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n\
                 [[carrier.program]]\nnumber = 1\nservice = \"s\"\n{prog}\n\
                 [[service]]\nid = \"s\"\nname = \"S\"\nchannel = \"20.1\"\nsource_id = 1\n"
            )
        };
        let v = "video = { format = \"480i\", max_kbps = 4000 }";
        let device = |extra: &str, module1: &str| {
            format!(
                "[device]\nbase_url = \"http://10.0.0.1\"\ncredentials_file = \"/x\"\n\
                 level_dbmv = 40\n{extra}\n\
                 [[device.rf_module]]\nmodule = 1\nfirst_channel = 2\n{module1}\n\
                 [[device.rf_module]]\nmodule = 2\nfirst_channel = 10\n\
                 [[device.rf_module]]\nmodule = 3\nfirst_channel = 6\n\
                 [[device.rf_module]]\nmodule = 4\nfirst_channel = 140\n"
            )
        };
        let err = |t: String| load(&t).map(|_| ()).unwrap_err().to_string();
        // status_interval_s was raised to 10 without a word
        let e = err(one(&device("status_interval_s = 5", ""), v));
        assert!(e.contains("status_interval_s"), "{e}");
        // captions = true was dropped when subtitles was set
        let e = err(one(
            "",
            &format!("{v}\ncaptions = true\nsubtitles = \"/x.srt\""),
        ));
        assert!(e.contains("captions = true and subtitles"), "{e}");
        // framing = "rtp" rewrote udp:// destinations: the key is gone, the scheme says it
        assert!(err(one("[output]\nframing = \"rtp\"", v)).contains("framing"));
        // a 64-QAM module: the carrier rate is checked against its payload, not 256B's
        let e = err(one(&device("", "qam = \"64B\""), v));
        assert!(e.contains("26970350") && e.contains("at most"), "{e}");
        load(&one(
            &format!(
                "[output]\nts_rate = 26800000\n{}",
                device("", "qam = \"64B\"")
            ),
            v,
        ))
        .unwrap();
        assert!(err(one(&device("", "qam = \"256A\""), v)).contains("Annex A"));
        // a configured carrier turned off
        let e = err(one(
            &device("", "carriers_on = [false, true, true, true]"),
            v,
        ));
        assert!(e.contains("carriers_on") && e.contains("carrier 1"), "{e}");
        // a carrier in no interface list
        let e = err(one(
            "[[output.interface]]\nname = \"a\"\naddress = \"127.0.0.1\"\ncarriers = []",
            v,
        ));
        assert!(e.contains("carrier 1 is in no"), "{e}");
        // a language that is not ISO 639-2
        let e = err(one(
            "",
            &format!("{v}\naudio = [ {{ language = \"xyz\" }} ]"),
        ));
        assert!(e.contains("ISO 639-2") && e.contains("\"xyz\""), "{e}");
        load(&one(
            "",
            &format!("{v}\naudio = [ {{ language = \"qaa\" }} ]"),
        ))
        .unwrap();
        // the statmux's keys with the statmux off: warnings naming them
        let p = load(&one(
            "[statmux]\nalpha = 0.5",
            "video = { format = \"480i\", max_kbps = 4000, min_kbps = 2000, weight = 2.0 }",
        ))
        .unwrap();
        let w = p.warnings.join("\n");
        assert!(
            w.contains("statmux.alpha")
                && w.contains("video.min_kbps")
                && w.contains("video.weight"),
            "{w}"
        );
        assert!(
            load(&one("[statmux]\nenabled = true\nalpha = 0.5", v))
                .unwrap()
                .warnings
                .is_empty()
        );
    }

    /// Secrets do not reach a printed plan: an SRT passphrase and telemetry headers print as
    /// their length, an RTMP key too; the exporter still gets the header.
    #[test]
    fn secrets_are_redacted_wherever_a_plan_is_printed() {
        let p = load(
            "[telemetry.headers]\nAuthorization = \"Bearer hunter2-token\"\n\
             [[input.srt]]\nid = \"a\"\nbind = \"0.0.0.0:9000\"\npassphrase = \"correct horse battery\"\n\
             [[input.rtmp]]\nid = \"b\"\nbind = \"0.0.0.0:1935\"\nkey = \"sekritkey\"\n",
        )
        .unwrap();
        let printed = format!("{p:?}");
        for secret in ["hunter2", "correct horse", "sekritkey"] {
            assert!(!printed.contains(secret), "{secret} in {printed}");
        }
        assert!(printed.contains("<redacted: 20 characters>"), "{printed}");
        assert_eq!(
            p.telemetry.exporter().headers,
            vec![(
                "Authorization".to_owned(),
                "Bearer hunter2-token".to_owned()
            )]
        );
    }

    /// A carrier of one or two programs with a live input each, for the passthrough keys.
    fn pass_cfg(head: &str, video: &str, audio: &str, second: &str) -> String {
        format!(
            "{head}\n[[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n\
             [[carrier.program]]\nnumber = 1\nservice = \"s\"\nlive = \"in\"\n\
             video = {{ format = \"480i\", max_kbps = 4000{video} }}\naudio = [ {audio} ]\n\
             {second}\
             [[service]]\nid = \"s\"\nname = \"S\"\nchannel = \"20.1\"\nsource_id = 1\n\
             [[service]]\nid = \"t\"\nname = \"T\"\nchannel = \"20.2\"\nsource_id = 2\n\
             [[input.udp]]\nid = \"in\"\nbind = \"127.0.0.1:5000\"\n\
             [[input.udp]]\nid = \"in2\"\nbind = \"127.0.0.1:5002\"\n"
        )
    }

    /// SPEC §9.4.3: the rasters of each class, which a codec may code, the level's limits of
    /// each, and the `raster` key.
    #[test]
    fn rasters_follow_the_source_where_legal() {
        let h264 = load(&pass_cfg("", ", codec = \"h264\"", "{ kbps = 192 }", ""))
            .unwrap()
            .carriers[0]
            .programs[0]
            .codec;
        for codec in [CodecPlan::Mpeg2, h264] {
            for (w, want) in [
                (720, Some(Format::F480i720)),
                (704, Some(Format::F480i)),
                (640, Some(Format::F480i640)),
                (544, Some(Format::F480i544)),
                (528, Some(Format::F480i528)),
                (352, Some(Format::F480i352)),
                (712, None),
            ] {
                assert_eq!(Format::F480i.raster_of(codec, w, 480), want, "{w}");
                assert_eq!(Format::F480i720.raster_of(codec, w, 480), want, "{w}");
            }
            assert_eq!(
                Format::F1080i.raster_of(codec, 1440, 1080),
                Some(Format::F1080i1440)
            );
            assert_eq!(
                Format::F1080p.raster_of(codec, 1440, 1080),
                Some(Format::F1080p1440)
            );
            assert_eq!(Format::F1080i.raster_of(codec, 1280, 1080), None);
            assert_eq!(Format::F720p.raster_of(codec, 960, 720), None);
            assert_eq!(Format::F480i.raster_of(codec, 720, 576), None);
        }
        // the class's own limits, but High-1440 at 1440×1080 (H.262 Tables 8-13, 8-14)
        for f in Format::F480i.rasters() {
            assert_eq!(
                (f.class(), f.rx_bps(), f.max_vbv(), f.max_bps(), f.fps()),
                (
                    Format::F480i,
                    18_000_000,
                    112 * 16_384,
                    15_000_000,
                    (30_000, 1001)
                )
            );
            assert!(f.interlaced() && f.display_aspect() == (4, 3));
        }
        let f = Format::F1080i1440;
        assert_eq!((f.rx_bps(), f.max_vbv()), (72_000_000, 448 * 16_384));
        assert_eq!(
            (Format::F1080i.rx_bps(), Format::F1080i.max_vbv()),
            (96_000_000, 488 * 16_384)
        );
        assert_eq!(Format::F720p.rx_bps(), 96_000_000);
        // the key: source by default, fixed on request
        let p = load(&pass_cfg("", "", "{ kbps = 192 }", "")).unwrap();
        let pp = &p.carriers[0].programs[0];
        assert!(pp.raster_source && pp.follows_raster());
        assert_eq!(pp.with_raster(Some((720, 480))).format, Format::F480i720);
        assert_eq!(pp.with_raster(Some((1920, 1080))).format, Format::F480i);
        assert_eq!(pp.reserved_rasters(), vec![Format::F480i720]);
        let p = load(&pass_cfg("", ", raster = \"fixed\"", "{ kbps = 192 }", "")).unwrap();
        let pp = &p.carriers[0].programs[0];
        assert!(!pp.follows_raster());
        assert_eq!(pp.with_raster(Some((720, 480))).format, Format::F480i);
        assert!(pp.reserved_rasters().is_empty());
        assert!(load(&pass_cfg("", ", raster = \"wide\"", "{ kbps = 192 }", "")).is_err());
    }

    /// `[experiment]` (GUIDE §13): absent by default; its keys read and checked.
    #[test]
    fn experiment_keys() {
        let cfg = |exp: &str| pass_cfg(exp, ", passthrough = true", "{ kbps = 192 }", "");
        assert_eq!(load(&cfg("")).unwrap().experiment, None);
        let e = load(&cfg(
            "[experiment]\nservices = [\"s\"]\nswitch_every_s = 20\npass_block_every_s = 30\n\
             pass_block_for_s = 10\nswitch_gap = \"full\"\nswitch_min_lead_ms = 150\n\
             switch_end_code = false\nswitch_keep_mux_rate = true\n\
             switch_keep_buffer_delay = true\n",
        ))
        .unwrap()
        .experiment
        .unwrap();
        assert_eq!(e.switch_every, Some(20 * crate::time::HZ));
        assert_eq!(
            e.pass_block,
            Some((30 * crate::time::HZ, 10 * crate::time::HZ))
        );
        assert_eq!(e.gap, SwitchGap::Full);
        assert_eq!(e.min_lead, 150 * 27_000);
        assert!(!e.end_code && e.keep_mux_rate && e.keep_buffer_delay);
        assert!(!e.fill_repeats && !e.continue_timecode && e.pause.is_none());
        let f = load(&cfg(
            "[experiment]\nswitch_fill = \"repeats\"\nswitch_gop_timecode = \"continue\"\n\
             video_pause_every_s = 30\nvideo_pause_ms = 200\n",
        ))
        .unwrap()
        .experiment
        .unwrap();
        assert!(f.fill_repeats && f.continue_timecode);
        assert_eq!(f.pause, Some((30 * crate::time::HZ, 200 * 27_000)));
        assert!(e.applies("s") && !e.applies("t"));
        // full: the whole D; splice: the least lead, at most D
        assert_eq!(e.lead(500), 500);
        let d = load(&cfg("[experiment]\nswitch_min_lead_ms = 150\n"))
            .unwrap()
            .experiment
            .unwrap();
        assert_eq!(
            (d.gap, d.end_code, d.keep_mux_rate),
            (SwitchGap::Splice, true, false)
        );
        assert!(d.applies("anything"));
        assert_eq!(d.lead(27_000 * 100), 27_000 * 100);
        assert_eq!(d.lead(27_000 * 400), 27_000 * 150);
        for bad in [
            "services = [\"nope\"]",
            "pass_block_every_s = 10",
            "pass_block_every_s = 10\npass_block_for_s = 10",
            "switch_every_s = 0.5",
            "switch_gap = \"wide\"",
            "switch_min_lead_ms = 2000",
            "switch_fill = \"black\"",
            "switch_gop_timecode = \"zero\"",
            "video_pause_every_s = 10",
            "video_pause_every_s = 2\nvideo_pause_ms = 3000",
            "no_such_key = 1",
        ] {
            assert!(
                load(&cfg(&format!("[experiment]\n{bad}\n"))).is_err(),
                "{bad}"
            );
        }
    }

    /// The passthrough keys: a program's video and a track opt in, the gates' settings have
    /// the crate's defaults, the descriptor a passed track is held to is the PMT's, and what
    /// cannot work is refused with a message that says why.
    #[test]
    fn passthrough_keys() {
        let p = load(&pass_cfg(
            "",
            ", passthrough = true",
            "{ kbps = 192, passthrough = true }, \
             { language = \"spa\", layout = \"auto\", kbps = 384, passthrough = true, \
               dialnorm = [20, 31] }, \
             { language = \"fra\", codec = \"eac3\", kbps = 192, passthrough = true, \
               dialnorm = 24 }",
            "",
        ))
        .unwrap();
        let pp = &p.carriers[0].programs[0];
        assert_eq!(
            pp.passthrough,
            Some(VideoPassPlan {
                vbv_delay: tb_passthrough::VbvDelay::Accept
            })
        );
        // the default accepts a coded vbv_delay it has checked: an STD descriptor says the
        // leak method applies
        assert!(pp.psip.video.leak_valid);
        let gate = tb_passthrough::GateConfig::default();
        assert_eq!(p.passthrough.gate, gate);
        use tb_passthrough::{Described, DescribedChannels as C, DescribedRate as R};
        let a = |k: usize| pp.audio[k].passthrough.unwrap();
        // dialnorm measured by default (A/53-5 §5.5), a value or range when given
        assert_eq!(a(0).dialnorm, tb_passthrough::DialnormPolicy::default());
        assert!(matches!(
            a(0).dialnorm,
            tb_passthrough::DialnormPolicy::Measured(_)
        ));
        assert_eq!(a(2).dialnorm, tb_passthrough::DialnormPolicy::Exactly(24));
        assert_eq!(
            a(0).described,
            Described {
                rate: R::Exactly(192_000),
                bsmod: 0,
                channels: C::Acmod(2)
            }
        );
        assert_eq!(a(1).dialnorm, tb_passthrough::DialnormPolicy::Range(20, 31));
        assert_eq!(
            a(1).described,
            Described {
                rate: R::AtMost(384_000),
                bsmod: 0,
                channels: C::AtMost(6)
            }
        );
        // E-AC-3 stereo: number_of_channels '010' as in its descriptor
        let d = pp.psip.audio[2].codec.eac3().unwrap();
        assert_eq!(a(2).described.channels, C::Eac3(d.number_of_channels));
        assert_eq!(a(2).described.rate, R::AtMost(192_000));
        // vbv_delay accept: an STD descriptor with leak_valid_flag in the PMT
        let p = load(&pass_cfg(
            "",
            ", passthrough = true, vbv_delay = \"strict\"",
            "{ kbps = 192 }",
            "",
        ))
        .unwrap();
        assert!(!p.carriers[0].programs[0].psip.video.leak_valid);
        // refused, each with its reason
        let err = |head: &str, video: &str, audio: &str, second: &str| {
            load(&pass_cfg(head, video, audio, second))
                .map(|_| ())
                .unwrap_err()
                .to_string()
        };
        assert!(
            err("", ", vbv_delay = \"accept\"", "{ kbps = 192 }", "").contains("for passthrough")
        );
        assert!(err("", "", "{ kbps = 192, dialnorm = 24 }", "").contains("for passthrough"));
        assert!(
            err(
                "",
                "",
                "{ kbps = 192, passthrough = true, dialnorm = 0 }",
                ""
            )
            .contains("1..=31")
        );
        assert!(
            err(
                "",
                "",
                "{ kbps = 192, passthrough = true, dialnorm = \"loud\" }",
                ""
            )
            .contains("\"measured\"")
        );
        assert!(
            err(
                "",
                ", passthrough = true, codec = \"h264\", vbv_delay = \"accept\"",
                "{ kbps = 192 }",
                ""
            )
            .contains("MPEG-2's")
        );
        let no_live = "[[carrier.program]]\nnumber = 2\nservice = \"t\"\nstandby = \"in2\"\n\
                       video = { format = \"480i\", max_kbps = 4000, passthrough = true }\n";
        assert!(err("", "", "{ kbps = 192 }", no_live).contains("needs a live input"));
        assert!(
            err(
                "[output]\ndelay_ms = 3500\n",
                ", passthrough = true",
                "{ kbps = 192 }",
                ""
            )
            .contains("at least 4500")
        );
        assert!(
            err(
                "[passthrough]\nlatency_ms = 2500\n",
                ", passthrough = true",
                "{ kbps = 192 }",
                ""
            )
            .contains("leaves no room")
        );
        // the lip-sync window: IS-191's by default, set in [passthrough]
        let p = load(&pass_cfg(
            "[passthrough]\nmax_sound_lead_ms = 10\nmax_sound_lag_ms = 30\n",
            ", passthrough = true",
            "{ kbps = 192 }",
            "",
        ))
        .unwrap();
        assert_eq!(
            (
                p.passthrough.gate.max_sound_lead,
                p.passthrough.gate.max_sound_lag
            ),
            (
                tb_timeline::Ticks27::from_ms(10),
                tb_timeline::Ticks27::from_ms(30)
            )
        );
        assert!(
            err(
                "[passthrough]\nmax_sound_lead_ms = 10\nmax_sound_lag_ms = 20\n",
                ", passthrough = true",
                "{ kbps = 192 }",
                ""
            )
            .contains("at least 32")
        );
        // the statmux's worst case: both programs passing at 15 Mbit/s fill more than the
        // pool of a 20 Mbit/s carrier
        let two = "[[carrier.program]]\nnumber = 2\nservice = \"t\"\nlive = \"in2\"\n\
                   video = { format = \"1080i\", max_kbps = 15000, min_kbps = 1000, \
                   passthrough = true }\n";
        let head = "[output]\nts_rate = 20000000\n[statmux]\nenabled = true\n";
        let e = err(
            head,
            ", passthrough = true, min_kbps = 1000",
            "{ kbps = 192 }",
            two,
        );
        assert!(e.contains("worst case"), "{e}");
        // without passthrough the same carrier loads
        let two_off = two
            .replace(", \npassthrough = true", "")
            .replace("passthrough = true", "");
        load(&pass_cfg(
            head,
            ", min_kbps = 1000",
            "{ kbps = 192 }",
            &two_off,
        ))
        .unwrap();
        // the sidecar subtitles with video passthrough load: a reason in the log, not an error
        let subs = "[[carrier.program]]\nnumber = 2\nservice = \"t\"\nlive = \"in2\"\n\
                    subtitles = \"/nonexistent.srt\"\n\
                    video = { format = \"480i\", max_kbps = 4000, passthrough = true }\n";
        load(&pass_cfg("", "", "{ kbps = 192 }", subs)).unwrap();
    }

    /// `codec = "eac3"`: the plan, the PMT descriptor from the encoder's configuration, the
    /// codec's range, the budget and what Stream Info is expected to list.
    #[test]
    fn eac3_audio() {
        let one = |audio: &str| {
            format!(
                "[[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n[[carrier.program]]\nnumber = 1\nservice = \"s\"\nvideo = {{ format = \"480i\", max_kbps = 4000 }}\naudio = [ {audio} ]\n[[service]]\nid = \"s\"\nname = \"S\"\nchannel = \"20.1\"\nsource_id = 1\n"
            )
        };
        let p = load(&one("{ codec = \"eac3\", layout = \"5.1\", kbps = 500 }, \
             { language = \"spa\", kbps = 192 }, \
             { language = \"fra\", codec = \"eac3\", layout = \"auto\", kbps = 448 }"))
        .unwrap();
        let c = &p.carriers[0];
        let pp = &c.programs[0];
        assert_eq!(pp.audio[0].codec, tb_ac3::Codec::Eac3);
        assert_eq!(pp.audio[1].codec, tb_ac3::Codec::Ac3);
        let d = pp.psip.audio[0].codec.eac3().unwrap();
        assert_eq!(
            (d.audio_service_type, d.number_of_channels, d.main),
            (0, 4, Some((0, 1)))
        );
        assert_eq!(pp.psip.audio[0].codec.stream_type(), 0x87);
        assert_eq!(pp.psip.audio[1].codec.ac3().map(|d| d.mainid), Some(1));
        // An auto track codes each mode in its own channels; the lineup's descriptor (the
        // EIT's) is that of the widest, and the PMT's follows the mode (`crate::on_air`).
        let auto = &pp.audio[2];
        assert_eq!(auto.mode_kbps, [96, 192, 448, 448]);
        for m in [1, 2, 6] {
            let cfg = auto.encoder_config(m).unwrap();
            assert_eq!((cfg.codec(), cfg.channels()), (tb_ac3::Codec::Eac3, m));
            assert_eq!(cfg.bit_rate_bps(), auto.kbps_for(m) * 1000);
        }
        let d = pp.psip.audio[2].codec.eac3().unwrap();
        assert_eq!((d.number_of_channels, d.main), (4, Some((2, 2))));
        // The budget: 500 kbit/s is 2,000-byte frames, 11 packets: 517 kbit/s.
        assert_eq!(audio_ts_bps(500), 517_000);
        let s = stream_info_programs(&c.lineup);
        let kinds: Vec<&str> = s[0].streams.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(
            kinds,
            [
                "MPEG-2 Video",
                EAC3_STREAM_INFO_LABEL,
                "AC3 Audio",
                "Unknown"
            ]
        );
        // The range, and the rates AC-3 does not have (beside an AC-3 main track, which
        // service_type 0x02 needs).
        let rate = |codec: &str, layout: &str, kbps: u32| {
            load(&one(&format!(
                "{{ codec = \"{codec}\", layout = \"{layout}\", kbps = {kbps} }}, \
                 {{ language = \"spa\" }}"
            )))
            .map(|_| ())
            .map_err(|e| e.to_string())
        };
        assert!(rate("eac3", "stereo", 100).is_ok());
        assert!(rate("ac3", "stereo", 100).is_err());
        assert!(rate("eac3", "5.1", EAC3_MAX_KBPS).is_ok());
        assert!(rate("eac3", "5.1", EAC3_MAX_KBPS + 1).is_err());
        assert!(rate("eac3", "mono", 31).is_err());
        assert!(rate("eac3", "mono", 32).is_ok());
        // Every mode is built at load, by the encoder's own feasibility check.
        assert!(rate("eac3", "5.1", 32).is_ok());
        assert!(rate("eac3", "auto", 32).is_ok());
        assert!(
            rate("dts", "stereo", 192)
                .unwrap_err()
                .contains("ac3 or eac3")
        );
        // E-AC-3 alone on an ordinary channel: the message names both fixes (A/53-3
        // §5.1.3.1).
        let e = load(&one("{ codec = \"eac3\", layout = \"5.1\", kbps = 384 }"))
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("codec = \"ac3\"")
                && e.contains("service_type = \"parameterized\"")
                && e.contains("A/53-3 §5.1.3.1"),
            "{e}"
        );
    }

    /// `layout = "7.1"` on a service of `service_type = "parameterized"`: the 7.1 encoder
    /// configuration, the descriptor's `101`, max_channels 8, the CVCT's service_type 0x07
    /// with its component list, the passthrough layout; an `auto` E-AC-3 track there goes up
    /// to 7.1, an AC-3 one stays at 5.1. Refused with the setting named: 7.1 on a digital_tv
    /// service, 7.1 in AC-3, rates outside 32..=1152, an unknown service_type.
    #[test]
    fn seven_one_audio() {
        let one = |audio: &str, service_type: &str| {
            format!(
                "[[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n[[carrier.program]]\nnumber = 1\nservice = \"s\"\nlive = \"in\"\nvideo = {{ format = \"480i\", max_kbps = 4000 }}\naudio = [ {audio} ]\n[[service]]\nid = \"s\"\nname = \"S\"\nchannel = \"20.1\"\nsource_id = 1\n{service_type}\n[[input.rtmp]]\nid = \"in\"\nbind = \"0.0.0.0:1935\"\napp = \"live\"\nkey = \"k\"\n"
            )
        };
        let par = "service_type = \"parameterized\"";
        let p = load(&one(
            "{ codec = \"eac3\", layout = \"7.1\", kbps = 768, passthrough = true }, \
             { language = \"spa\", codec = \"eac3\", layout = \"auto\", kbps = 768 }, \
             { language = \"fra\", layout = \"auto\", kbps = 384 }",
            par,
        ))
        .unwrap();
        let c = &p.carriers[0];
        let pp = &c.programs[0];
        let fixed = &pp.audio[0];
        assert_eq!((fixed.channels, fixed.modes()), (8, &[8][..]));
        assert_eq!(fixed.service, tb_ac3::broadcast::ServiceType::Parameterized);
        let cfg = fixed.encoder_config(8).unwrap();
        assert!(matches!(cfg, tb_ac3::AnyConfig::Eac3SevenOne(_)));
        assert_eq!((cfg.channels(), cfg.bit_rate_bps()), (8, 768_000));
        let lp = &c.lineup.programs()[0];
        assert_eq!(lp.channel.service_type, ServiceType::Parameterized);
        let d = lp.audio[0].codec.eac3().unwrap();
        assert_eq!((d.audio_service_type, d.number_of_channels), (0, 5));
        assert_eq!(lp.audio[0].max_channels.get(), 8);
        let pass = fixed.passthrough.unwrap();
        assert_eq!(
            pass.described.channels,
            tb_passthrough::DescribedChannels::Eac3(5)
        );
        let target = crate::pass::audio_target(fixed, 0).unwrap();
        assert_eq!(target.layout, tb_passthrough::Layout::Surround71);
        // auto E-AC-3: mono, stereo, 5.1, 7.1; the lineup (EIT) says the widest, 7.1.
        let auto = &pp.audio[1];
        assert_eq!(auto.modes(), &[1, 2, 6, 8]);
        assert_eq!(auto.mode_kbps, [96, 192, EAC3_MAX_KBPS, 768]);
        assert_eq!(lp.audio[1].codec.eac3().unwrap().number_of_channels, 5);
        let codes: Vec<u8> = [1, 2, 6, 8]
            .iter()
            .map(|&m| auto.eac3_fields(m).unwrap().number_of_channels)
            .collect();
        assert_eq!(codes, [0, 2, 4, 5]);
        // auto AC-3 stays at most 5.1.
        assert_eq!(
            (pp.audio[2].channels, pp.audio[2].modes()),
            (6, &[1, 2, 6][..])
        );
        assert_eq!(lp.audio[2].max_channels.get(), 6);
        // The CVCT: service_type 7 and the component list (MPEG-2, E-AC-3 up to 8, AC-3).
        let lists = tb_psip::tables::component_lists(lp);
        assert_eq!(lists.len(), 1);
        let types: Vec<u8> = lists[0]
            .components()
            .iter()
            .map(|c| c.stream_type)
            .collect();
        assert_eq!(types, [0x02, 0x87, 0x81]);
        // Stream Info is expected as for any program: the 7.1 track is an E-AC-3 stream.
        let s = stream_info_programs(&c.lineup);
        let kinds: Vec<&str> = s[0].streams.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(
            kinds,
            [
                "MPEG-2 Video",
                EAC3_STREAM_INFO_LABEL,
                EAC3_STREAM_INFO_LABEL,
                "AC3 Audio"
            ]
        );
        // The same without passthrough on a digital_tv service: refused, naming the setting.
        let err = |audio: &str, st: &str| load(&one(audio, st)).unwrap_err().to_string();
        let e = err("{ codec = \"eac3\", layout = \"7.1\", kbps = 768 }", "");
        assert!(
            e.contains("service_type = \"parameterized\"") && e.contains("§7.1.5"),
            "{e}"
        );
        let e = err("{ layout = \"7.1\", kbps = 448 }", par);
        assert!(e.contains("codec = \"eac3\""), "{e}");
        let e = err("{ codec = \"eac3\", layout = \"7.1\", kbps = 1153 }", par);
        assert!(e.contains("64..=1152"), "{e}");
        assert!(
            load(&one(
                "{ codec = \"eac3\", layout = \"7.1\", kbps = 1152 }",
                par
            ))
            .is_ok()
        );
        assert!(
            load(&one(
                "{ codec = \"eac3\", layout = \"7.1\", kbps = 64 }",
                par
            ))
            .is_ok()
        );
        assert!(
            load(&one(
                "{ codec = \"eac3\", layout = \"7.1\", kbps = 63 }",
                par
            ))
            .is_err()
        );
        let e = err("{ kbps = 192 }", "service_type = \"atsc3\"");
        assert!(e.contains("parameterized"), "{e}");
        // On digital_tv an auto E-AC-3 track stays at 5.1, as before; beside it the AC-3
        // main track 0x02 needs (A/53-3 §5.1.3.1).
        let p = load(&one(
            "{ codec = \"eac3\", layout = \"auto\", kbps = 448 }, { language = \"spa\" }",
            "service_type = \"digital_tv\"",
        ))
        .unwrap();
        assert_eq!(p.carriers[0].programs[0].audio[0].modes(), &[1, 2, 6]);
        assert!(tb_psip::tables::component_lists(&p.carriers[0].lineup.programs()[0]).is_empty());
    }

    #[test]
    fn mono_audio() {
        let text = "[[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n[[carrier.program]]\nnumber = 1\nservice = \"s\"\nvideo = { format = \"480i\", max_kbps = 4000 }\naudio = [ { layout = \"mono\", kbps = 96 } ]\n[[service]]\nid = \"s\"\nname = \"S\"\nchannel = \"20.1\"\nsource_id = 1\n";
        let p = load(text).unwrap();
        let pp = &p.carriers[0].programs[0];
        assert_eq!(pp.audio[0].channels, 1);
        assert_eq!(pp.psip.audio[0].codec.ac3().map(|d| d.acmod), Some(1));
        assert!(load(&text.replace("mono", "quad")).is_err());
    }

    #[test]
    fn ladders() {
        let one = |format: &str, ladder: &str| {
            format!(
                "[[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n[[carrier.program]]\nnumber = 1\nservice = \"s\"\nvideo = {{ format = \"{format}\", max_kbps = 15000 }}\n{ladder}\n[[service]]\nid = \"s\"\nname = \"S\"\nchannel = \"20.1\"\nsource_id = 1\n"
            )
        };
        let p = load(&one("1080i", "")).unwrap();
        let pp = &p.carriers[0].programs[0];
        assert_eq!(pp.ladder, vec![Format::F1080i, Format::F480i]);
        let sd = pp.at(Format::F480i);
        assert_eq!((sd.max_bps, sd.vbv_bits), (15_000_000, 112 * 16_384));
        assert_eq!(sd.min_bps, pp.min_bps);
        assert_eq!(
            load(&one("480i", "")).unwrap().carriers[0].programs[0].ladder,
            vec![Format::F480i]
        );
        assert_eq!(
            load(&one("1080i", "ladder = []")).unwrap().carriers[0].programs[0].ladder,
            vec![Format::F1080i]
        );
        assert_eq!(
            load(&one("1080i", "ladder = [\"720p\", \"480i\"]"))
                .unwrap()
                .carriers[0]
                .programs[0]
                .ladder,
            vec![Format::F1080i, Format::F720p, Format::F480i]
        );
        let e = load(&one("720p", "ladder = [\"1080i\"]"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("smaller"), "{e}");
        let e = load(&one("720p", "[overload]\nwindow_s = 0\n"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("overload"), "{e}");
        // the rung is shared by every copy of a plan
        let c = pp.clone();
        pp.rung.set(1);
        assert_eq!(c.rung.get(), 1);
    }

    #[test]
    fn rating_system_refusals() {
        let sys = |region: u8, name: &str| {
            format!(
                "[[rating_system]]\nregion = {region}\nname = \"{name}\"\n[[rating_system.dimension]]\nname = \"D\"\nvalues = [ {{ abbrev = \"A\" }} ]\n"
            )
        };
        assert!(load(&sys(16, "X")).is_ok());
        for (t, want) in [
            (sys(1, "X"), "CTA-766"),
            (sys(2, "X"), "CTA-766"),
            (sys(16, "X") + &sys(16, "Y"), "unique"),
            (sys(16, "X") + &sys(17, "X"), "unique"),
            (sys(16, &"n".repeat(33)), "1 to 32"),
        ] {
            let e = load(&t).unwrap_err().to_string();
            assert!(e.contains(want), "{t}: {e}");
        }
        // too many bytes for one section: 14 dimensions of 14 values with 150-character texts
        let mut big = String::from("[[rating_system]]\nregion = 16\nname = \"Big\"\n");
        for d in 0..14 {
            big += &format!("[[rating_system.dimension]]\nname = \"D{d}\"\nvalues = [");
            for v in 0..14 {
                big += &format!("{{ abbrev = \"V{v}\", text = \"{}\" }},", "t".repeat(150));
            }
            big += "]\n";
        }
        assert!(
            load(&big)
                .unwrap_err()
                .to_string()
                .contains("rating system 16")
        );
    }

    /// A lineup whose PMT could outgrow its 1,024-byte section is refused when the
    /// configuration is read: three audio tracks with the longest names beside the longest
    /// rating of three systems of our own. So is one whose longest rating cannot be written at
    /// all: four systems. Each fits when the names are ordinary or one system goes.
    #[test]
    fn a_pmt_that_could_outgrow_its_section_is_refused() {
        let plant = |audio: &str, systems: &str| {
            format!(
                "[[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n[[carrier.program]]\nnumber = 1\nservice = \"s\"\nvideo = {{ format = \"480i\", max_kbps = 4000 }}\naudio = [ {audio} ]\n[[service]]\nid = \"s\"\nname = \"S\"\nchannel = \"20.1\"\nsource_id = 1\n{systems}"
            )
        };
        let tracks = |names: [&str; 3]| {
            names
                .map(|n| format!("{{ kbps = 96, layout = \"mono\", name = \"{n}\" }}"))
                .join(", ")
        };
        let sys = |region: u8| {
            format!(
                "[[rating_system]]\nregion = {region}\nname = \"R{region}\"\n[[rating_system.dimension]]\nname = \"D\"\nvalues = [ {{ abbrev = \"A\" }} ]\n"
            )
        };
        let one = "{ kbps = 96, layout = \"mono\" }";
        load(&plant(&tracks(["Main", "Commentary", "Descriptive"]), "")).unwrap();
        let long = ["n".repeat(247), "o".repeat(247), "p".repeat(247)];
        let long = tracks([&long[0], &long[1], &long[2]]);
        load(&plant(&long, "")).unwrap();
        let three = sys(16) + &sys(17) + &sys(18);
        let e = load(&plant(&long, &three)).unwrap_err();
        assert!(e.to_string().contains("its PMT with a rating"), "{e}");
        load(&plant(one, &three)).unwrap();
        let e = load(&plant(one, &(sys(16) + &sys(17) + &sys(18) + &sys(19)))).unwrap_err();
        // (the longest advisory of four systems is more than one descriptor holds)
        let e = e.to_string();
        assert!(e.contains("carrier 1") && e.contains("its PMT"), "{e}");
    }

    #[test]
    fn refusals() {
        let bad = [
            ("[output]\nts_rate = 39000000\n", "payload"),
            ("[output]\nbogus = 1\n", "unknown field"),
            (
                "[[carrier]]\nid = 17\ndestination = \"udp://239.1.1.1:5000\"\n",
                "1..=16",
            ),
            // what the runtime refused (or misused) and only it checked
            ("[output]\nmux_lead_ms = 0\n", "mux_lead_ms"),
            ("[psip]\ngps_utc_offset = 61\n", "gps_utc_offset"),
            ("[statmux]\nalpha = 1.5\n", "alpha"),
            ("[statmux]\nmax_step = 1.0\n", "max_step"),
            ("[statmux]\nhysteresis = -0.1\n", "hysteresis"),
            (
                "[[output.interface]]\nname = \"a\"\ncarriers = []\nmulticast_ttl = 300\n",
                "multicast_ttl",
            ),
            (
                "[[output.interface]]\nname = \"a\"\ncarriers = []\nmulticast_ttl = 0\n",
                "multicast_ttl",
            ),
            ("[telemetry.headers]\n\"Bad Name\" = \"x\"\n", "header name"),
            ("[telemetry.headers]\nX = \"a\\nb\"\n", "headers.X"),
            ("[telemetry]\nlogs = \"http://\"\n", "telemetry.logs"),
            (
                "[device]\nbase_url = \"https://10.0.0.1\"\ncredentials_file = \"/x\"\n\
                 level_dbmv = 40\nrf_module = []\n",
                "base_url",
            ),
            (
                "[device]\nbase_url = \"http://10.0.0.1/cgi-bin\"\ncredentials_file = \"/x\"\n\
                 level_dbmv = 40\nrf_module = []\n",
                "base_url",
            ),
        ];
        for (t, want) in bad {
            let e = load(t).unwrap_err().to_string();
            assert!(e.contains(want), "{t}: {e}");
        }
        // Over budget: six 15 Mbit/s programs.
        let mut t = String::from("[[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n");
        for n in 1..=6 {
            t += &format!(
                "[[carrier.program]]\nnumber = {n}\nservice = \"s{n}\"\nvideo = {{ format = \"720p\", max_kbps = 15000 }}\n"
            );
        }
        for n in 1..=6 {
            t += &format!(
                "[[service]]\nid = \"s{n}\"\nname = \"S{n}\"\nchannel = \"20.{n}\"\nsource_id = {n}\n"
            );
        }
        assert!(load(&t).unwrap_err().to_string().contains("available"));
    }

    #[test]
    fn audio_overhead() {
        // 192 kbit/s: 768-byte frames, 5 packets, 235 kbit/s (SPEC §6.2).
        assert_eq!(audio_ts_bps(192), 235_000);
        assert_eq!(audio_ts_bps(384), 423_000);
        // The frame is kbps × 4 bytes in both syntaxes.
        for kbps in [32, 96, 192, 384, 448] {
            let r = tb_ac3::BitRate::from_kbps(kbps).unwrap();
            assert_eq!(r.frame_bytes(), kbps as usize * 4);
        }
        for kbps in [32, 97, 640] {
            let r = tb_ac3::Eac3BitRate::from_kbps(kbps).unwrap();
            assert_eq!(r.frame_bytes(), kbps as usize * 4);
        }
        // 640 kbit/s E-AC-3: 2,560 bytes, 14 packets, 658 kbit/s.
        assert_eq!(audio_ts_bps(640), 658_000);
    }

    fn h264_plant(video: &str, extra: &str) -> String {
        format!(
            "{extra}[[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n[[carrier.program]]\nnumber = 1\nservice = \"s\"\nvideo = {{ {video} }}\n[[carrier.program]]\nnumber = 2\nservice = \"t\"\nvideo = {{ format = \"480i\", max_kbps = 4000 }}\n[[service]]\nid = \"s\"\nname = \"S\"\nchannel = \"20.1\"\nsource_id = 1\n[[service]]\nid = \"t\"\nname = \"T\"\nchannel = \"20.2\"\nsource_id = 2\n"
        )
    }

    /// An H.264 program beside an MPEG-2 one: its codec, encoder settings, level in the PMT,
    /// the T-STD of its format, D = 0.5 s, and its ladder of H.264 formats.
    #[test]
    fn h264_programs() {
        let p = load(&h264_plant(
            "format = \"1080i\", codec = \"h264\", max_kbps = 12000",
            "",
        ))
        .unwrap();
        let (h, m) = (&p.carriers[0].programs[0], &p.carriers[0].programs[1]);
        assert_eq!(m.codec, CodecPlan::Mpeg2);
        assert_eq!(m.psip.video.codec, VideoCodec::Mpeg2);
        let CodecPlan::H264 {
            preset,
            threads,
            latency_ms,
        } = h.codec
        else {
            panic!("{:?}", h.codec)
        };
        assert_eq!((preset, threads), (X264Preset::Veryfast, 2));
        // Δ 1100 − D 500 − margin 100 − four periods of 33 ms: 368 ms, 11 whole frames
        assert_eq!(latency_ms, 367);
        assert_eq!(
            h.psip.video.codec,
            VideoCodec::H264 {
                profile_idc: 100,
                constraint_flags: 0,
                level_idc: 40
            }
        );
        assert_eq!(h.vbv_bits, 6_000_000);
        assert_eq!(h.buffer_delay(), crate::time::HZ / 2);
        let v = h.mux_video(10_000_000);
        assert_eq!(v.codec, tb_mux::VideoCodec::H264);
        assert!(v.es_priority_on_key && v.mb.is_some());
        assert_eq!(v.rx_bps, 36_000_000);
        // MPEG-2 as before: no MBn, Rx of High level
        let w = m.mux_video(5_000_000);
        assert_eq!(
            (w.rx_bps, w.mb, w.es_priority_on_key),
            (18_000_000, None, false)
        );
        // the ladder steps to 480i in H.264: level 3.0 there, the PMT keeps 4.0
        assert_eq!(h.ladder, vec![Format::F1080i, Format::F480i]);
        let sd = h.at(Format::F480i);
        assert_eq!(sd.codec, h.codec);
        assert_eq!(sd.vbv_bits, sd.max_bps / 2);
        let params = sd.h264_params(3).unwrap();
        assert_eq!((params.width, params.height), (704, 480));
        assert_eq!((params.idr_interval, params.idr_phase), (15, 3));
        assert!(!params.hrd);
        assert_eq!(params.check().unwrap().format.level.idc(), 30);
        // settings
        let p = load(&h264_plant(
            "format = \"720p\", codec = \"h264\", max_kbps = 8000, preset = \"fast\", threads = 4",
            "",
        ))
        .unwrap();
        let CodecPlan::H264 {
            preset, threads, ..
        } = p.carriers[0].programs[0].codec
        else {
            panic!()
        };
        assert_eq!((preset, threads), (X264Preset::Fast, 4));
    }

    /// What cannot be an H.264 program is refused when the file is read, with the rule.
    #[test]
    fn h264_refusals() {
        for (video, extra, want) in [
            (
                "format = \"1080i\", codec = \"vp9\", max_kbps = 8000",
                "",
                "mpeg2 or h264",
            ),
            (
                "format = \"1080i\", max_kbps = 8000, preset = \"fast\"",
                "",
                "are for codec",
            ),
            (
                "format = \"1080i\", codec = \"h264\", max_kbps = 8000, preset = \"placebo\"",
                "",
                "preset",
            ),
            (
                "format = \"1080i\", codec = \"h264\", max_kbps = 8000, threads = 0",
                "",
                "threads",
            ),
            // level 3.0: MBn drains 12 Mbit/s (H.222.0 §2.14.3.1)
            (
                "format = \"480i\", codec = \"h264\", max_kbps = 12000",
                "",
                "max_kbps",
            ),
            // level 4.0: 24 Mbit/s
            (
                "format = \"1080i\", codec = \"h264\", max_kbps = 24000",
                "",
                "max_kbps",
            ),
            // Δ too short for the encoder's delay
            (
                "format = \"1080i\", codec = \"h264\", max_kbps = 8000",
                "[output]\ndelay_ms = 700\n",
                "delay_ms",
            ),
            // more frame threads than Δ leaves room for
            (
                "format = \"1080i\", codec = \"h264\", max_kbps = 8000, threads = 8",
                "",
                "threads",
            ),
        ] {
            let t = h264_plant(video, extra);
            let e = load(&t).unwrap_err().to_string();
            assert!(e.contains(want), "{video}: {e}");
        }
        // film mode: pictures of three fields take more of Δ, two frame threads need more
        let film = |video: &str, extra: &str| {
            h264_plant(video, extra)
                .replace("service = \"s\"\n", "service = \"s\"\nfilm = \"auto\"\n")
        };
        let e = load(&film(
            "format = \"1080i\", codec = \"h264\", max_kbps = 8000",
            "",
        ))
        .unwrap_err()
        .to_string();
        assert!(e.contains("film mode") && e.contains("delay_ms"), "{e}");
        for (video, extra) in [
            (
                "format = \"1080i\", codec = \"h264\", max_kbps = 8000, threads = 1",
                "",
            ),
            (
                "format = \"1080i\", codec = \"h264\", max_kbps = 8000",
                "[output]\ndelay_ms = 1300\n",
            ),
            (
                "format = \"720p\", codec = \"h264\", max_kbps = 8000",
                "[output]\ndelay_ms = 1300\n",
            ),
            ("format = \"1080p\", codec = \"h264\", max_kbps = 8000", ""),
        ] {
            let p = load(&film(video, extra)).unwrap();
            let plan = &p.carriers[0].programs[0];
            assert!(plan.film, "{video}");
            let s = plan.h264_params(0).unwrap();
            // 1080p29.97: film mode makes one-period pictures, an ordinary session
            assert_eq!(s.film, plan.format != Format::F1080p, "{video}");
            s.check().unwrap();
        }
        // a long Δ leaves the encoder at most the longest bound a session takes (it was
        // refused: 633 ms at 720p with delay_ms = 1300)
        let p = load(&h264_plant(
            "format = \"720p\", codec = \"h264\", max_kbps = 8000",
            "[output]\ndelay_ms = 1300\n",
        ))
        .unwrap();
        let CodecPlan::H264 { latency_ms, .. } = p.carriers[0].programs[0].codec else {
            panic!()
        };
        assert!(latency_ms <= tb_encoder_client::proto::params::MAX_LATENCY_MS);
        // the limits themselves load
        load(&h264_plant(
            "format = \"480i\", codec = \"h264\", max_kbps = 11400",
            "",
        ))
        .unwrap();
        load(&h264_plant(
            "format = \"1080i\", codec = \"h264\", max_kbps = 23000",
            "",
        ))
        .unwrap();
    }

    /// The carrier's budget counts an H.264 program's transport rate as an MPEG-2 one's.
    #[test]
    fn h264_in_the_carrier_budget() {
        let mut t = String::from("[[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n");
        for n in 1..=3 {
            t += &format!(
                "[[carrier.program]]\nnumber = {n}\nservice = \"s{n}\"\nvideo = {{ format = \"1080i\", codec = \"h264\", max_kbps = 13000 }}\n"
            );
        }
        for n in 1..=3 {
            t += &format!(
                "[[service]]\nid = \"s{n}\"\nname = \"S{n}\"\nchannel = \"20.{n}\"\nsource_id = {n}\n"
            );
        }
        assert!(load(&t).unwrap_err().to_string().contains("available"));
        let ok = t.replace("13000", "11000");
        load(&ok).unwrap();
    }
}
