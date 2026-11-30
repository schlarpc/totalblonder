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
    persistence: PersistenceFile,
    #[serde(default)]
    statmux: StatmuxFile,
    #[serde(default)]
    overload: OverloadFile,
    device: Option<DeviceFile>,
    #[serde(default)]
    telemetry: TelemetryFile,
    #[serde(default, rename = "carrier")]
    carriers: Vec<CarrierFile>,
    #[serde(default, rename = "service")]
    services: Vec<ServiceFile>,
    #[serde(default, rename = "input")]
    inputs: Vec<InputFile>,
    #[serde(default, rename = "rating_system")]
    rating_systems: Vec<RatingSystemFile>,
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

/// The highest carrier rate accepted, bit/s: 0.3 % under the payload rate, a little more room
/// than the modulator was seen to need with five programs ([`DEFAULT_TS_RATE`]).
pub const MAX_TS_RATE: u64 = QAM256_PAYLOAD - QAM256_PAYLOAD * 3 / 1000;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct OutputFile {
    ts_rate: u64,
    null_floor: f64,
    packets_per_datagram: u8,
    framing: String,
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
            framing: "udp".into(),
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

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct PersistenceFile {
    /// Where table versions are kept across restarts.
    versions: Option<PathBuf>,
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
    max_kbps: u64,
    /// Statmux floor (default a quarter of the ceiling, at least 1 Mbit/s).
    min_kbps: Option<u64>,
    /// Statmux weight (default 1).
    weight: Option<f64>,
    #[serde(default)]
    priority: i32,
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct StatmuxFile {
    enabled: bool,
    alpha: f64,
    max_step: f64,
    hysteresis: f64,
}

impl Default for StatmuxFile {
    fn default() -> Self {
        StatmuxFile {
            enabled: false,
            alpha: 0.85,
            max_step: 0.15,
            hysteresis: 0.03,
        }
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
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InputFile {
    id: String,
    kind: String,
    bind: Option<std::net::SocketAddr>,
    /// TS over UDP: the only address datagrams are taken from; none: any sender.
    source: Option<std::net::IpAddr>,
    app: Option<String>,
    key: Option<String>,
    path: Option<PathBuf>,
    /// SRT: the passphrase (10 to 79 characters) a caller must use; none: unencrypted.
    passphrase: Option<String>,
    /// SRT: the receive latency, ms (default 200).
    latency_ms: Option<u64>,
    /// HLS: the playlist URL.
    url: Option<String>,
    /// HLS: the highest variant `BANDWIDTH` to take, kbit/s (default: the highest there is).
    max_kbps: Option<u64>,
}

// ------------------------------------------------------------------ the validated model

/// An output video format (SPEC §8.2, the formats the encoder accepts).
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
}

impl Format {
    /// `1080i`, `1080p`, `720p` or `480i`, as the file names it.
    pub fn name(self) -> &'static str {
        match self {
            Format::F1080i => "1080i",
            Format::F1080p => "1080p",
            Format::F720p => "720p",
            Format::F480i => "480i",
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
        }
    }
    /// Frame rate as a fraction.
    pub fn fps(self) -> (u32, u32) {
        match self {
            Format::F720p => (60_000, 1001),
            _ => (30_000, 1001),
        }
    }
    /// Display aspect ratio of the coded frame, width : height: what the encoder signals in
    /// aspect_ratio_information (its default for the size: 4:3 at 480 lines, 16:9 above;
    /// `tb_m2v_syntax::profile`).
    pub fn display_aspect(self) -> (u32, u32) {
        match self {
            Format::F480i => (4, 3),
            _ => (16, 9),
        }
    }
    /// Interlaced.
    pub fn interlaced(self) -> bool {
        matches!(self, Format::F1080i | Format::F480i)
    }
    /// Pictures per GOP: 0.5 s (SPEC §8.2).
    pub fn gop(self) -> u32 {
        match self {
            Format::F720p => 30,
            _ => 15,
        }
    }
    /// The transport buffer's drain rate Rx: 1.2 × Rmax of the level (H.222.0 §2.4.2.3;
    /// Rmax 80 Mbit/s at High level, 15 Mbit/s at Main level).
    pub fn rx_bps(self) -> u64 {
        match self {
            Format::F480i => 18_000_000,
            _ => 96_000_000,
        }
    }
    /// The largest vbv_buffer_size, bits: 112 × 16,384 at Main level (H.262 Table 8-14) and
    /// 488 × 16,384 at High level (A/53 Part 4 Table 6.2 limit, SPEC §8.2).
    pub fn max_vbv(self) -> u64 {
        match self {
            Format::F480i => 112 * 16_384,
            _ => 488 * 16_384,
        }
    }
    /// The highest ceiling: the level's rate at Main level (15 Mbit/s), and at High level the
    /// buffer limit at D = 0.5 s (vbv_buffer_size ≤ 488 × 16,384 bits; SPEC §8.2).
    pub fn max_bps(self) -> u64 {
        match self {
            Format::F480i => 15_000_000,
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
    /// Channels: 1 (1/0), 2 (2/0) or 6 (3/2 + LFE).
    pub channels: u8,
    /// Bit rate, kbit/s: an A/52 rate ≤ 448 for AC-3, 32..=[`EAC3_MAX_KBPS`] for E-AC-3.
    pub kbps: u32,
    /// `input_track`: an explicit 1-based position among the live input's audio streams.
    pub input_track: Option<u8>,
    /// `layout = "auto"`: the coding mode follows the source (mono, stereo or 5.1; the
    /// descriptor says "at most 6 channels"); `channels` is then 6.
    pub auto: bool,
    /// An auto track's rate in each mode, kbit/s: mono, stereo, 5.1 (`kbps`, the ceiling;
    /// the others at most 96 and 192). With the statmux the difference to the ceiling goes to
    /// video while it is not used.
    pub mode_kbps: [u32; 3],
}

impl AudioPlan {
    /// The rate of the mode for `channels` (1, 2 or 6), kbit/s.
    pub fn kbps_for(&self, channels: usize) -> u32 {
        match channels {
            1 => self.mode_kbps[0],
            2 => self.mode_kbps[1],
            _ => self.mode_kbps[2],
        }
    }

    /// The codec's name in logs, metrics and the API: `ac3` or `eac3`, as in the file.
    pub fn codec_name(&self) -> &'static str {
        codec_name(self.codec)
    }

    /// The modes the track may send: its layout's, or for `auto` mono, stereo and 5.1.
    pub fn modes(&self) -> &'static [usize] {
        match (self.auto, self.channels) {
            (true, _) => &[1, 2, 6],
            (false, 1) => &[1],
            (false, 2) => &[2],
            (false, _) => &[6],
        }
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
    /// AC-3 codes each mode in its own acmod: 1/0, 2/0, 3/2 + LFE. An E-AC-3 `auto` track codes
    /// every mode in 3/2 + LFE, because the E-AC-3 descriptor has no "at most" form of
    /// `number_of_channels` (A/52 Table G.3) and must match the stream's acmod (A/53-3
    /// §5.8.1.3): its narrower modes code the 5.1 bed at the narrower rate, with the bandwidth
    /// a 2/0 stream of that rate would have (SPEC §8.3).
    pub fn encoder_config(&self, channels: usize) -> Result<tb_ac3::AnyConfig, CodingError> {
        use tb_ac3::{AudioCodingMode, Bandwidth, Codec};
        let kbps = self.kbps_for(channels);
        let coded = match (self.codec, self.auto) {
            (Codec::Eac3, true) => 6,
            _ => channels,
        };
        let (mode, lfe) = match coded {
            1 => (AudioCodingMode::Mono, false),
            2 => (AudioCodingMode::STEREO, false),
            _ => (AudioCodingMode::THREE_TWO, true),
        };
        Ok(match self.codec {
            Codec::Ac3 => {
                let rate = tb_ac3::BitRate::from_kbps(kbps).ok_or(CodingError::Ac3Rate(kbps))?;
                tb_ac3::ConfigBuilder::new(mode, lfe, rate).build()?.into()
            }
            Codec::Eac3 => {
                let rate = tb_ac3::Eac3BitRate::from_kbps(kbps)?;
                let mut b = tb_ac3::Eac3ConfigBuilder::new(mode, lfe, rate);
                if coded > channels {
                    let stereo = tb_ac3::Eac3Config::new(AudioCodingMode::STEREO, false, rate)?;
                    b.bandwidth = Bandwidth::Fixed(stereo.bandwidth_code());
                }
                b.build()?.into()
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
    /// The encoder's ceiling, bit/s.
    pub max_bps: u64,
    /// The statmux floor, bit/s.
    pub min_bps: u64,
    /// The statmux weight.
    pub weight: f64,
    /// The encoder's buffer, bits (`max_bps` × 0.5 s, within the level's limit).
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
    /// The same program in format `f` (a rung of its ladder): its ceiling within the format's
    /// limit, its floor within its ceiling, its buffer derived as at configuration.
    pub fn at(&self, f: Format) -> ProgramPlan {
        let max_bps = self.max_bps.min(f.max_bps());
        let min_bps = self.min_bps.min(max_bps);
        let vbv_bits = ((max_bps / 2).min(f.max_vbv()) / 16_384) * 16_384;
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
}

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
    /// RTP framing (else UDP) for destinations that do not say.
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
        passphrase: Option<String>,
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
    /// The table version file.
    pub versions: Option<PathBuf>,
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
}

/// Telemetry settings (`[telemetry]`, docs/SERVER.md "Telemetry").
#[derive(Debug, Clone, PartialEq)]
pub struct TelemetryPlan {
    /// The exporters.
    pub export: tb_telemetry::Config,
    /// How often the carrier, service, input and process summaries are reported; `None`: never.
    pub summaries: Option<std::time::Duration>,
}

fn telemetry_plan(t: &TelemetryFile) -> Result<TelemetryPlan, ConfigError> {
    let url = |what: &str, u: &Option<String>| -> Result<Option<String>, ConfigError> {
        match u {
            Some(u) if !(u.starts_with("http://") || u.starts_with("https://")) => Err(rule(
                format!("telemetry.{what}: {u:?} is not an http:// or https:// URL"),
            )),
            Some(u) => Ok(Some(u.clone())),
            None => Ok(None),
        }
    };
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
        headers: t.headers.clone().into_iter().collect(),
    };
    // Summaries by default only when there is somewhere for them to go.
    let every = t
        .summary_interval_s
        .unwrap_or(if export.logs.is_some() { 10 } else { 0 });
    Ok(TelemetryPlan {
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

fn device_plan(d: &DeviceFile, carriers: &[CarrierPlan]) -> Result<DevicePlan, ConfigError> {
    use tb_eqam::plan::{DesiredState, ModulePlan, RfPlan, SlotConfig, StreamTable};
    use tb_eqam::supervisor::{ReconcileMode, SupervisorConfig};
    use tb_eqam::types::{FirstChannel, OutputLevel, Proto, Slot, StreamName, StreamUrl};
    let bad = |what: &str, e: &dyn std::fmt::Display| rule(format!("[device] {what}: {e}"));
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
    let rf = RfPlan::new(
        OutputLevel::new(d.level_dbmv).map_err(|e| bad("level_dbmv", &e))?,
        modules,
    )
    .map_err(|e| bad("rf plan", &e))?;
    let mut streams = StreamTable::empty();
    let mut programs = std::collections::BTreeMap::new();
    for c in carriers {
        let (proto, a) = match &c.destination {
            Destination::Udp(a) => (Proto::Udp, a),
            Destination::Rtp(a) => (Proto::Rtp, a),
            Destination::File(_) => continue,
        };
        let url = StreamUrl::new(proto, *a.ip(), a.port()).map_err(|e| bad("stream URL", &e))?;
        let name: StreamName = format!("TB{}", c.id)
            .parse()
            .map_err(|e| bad("stream name", &e))?;
        let slot = Slot::new(c.id).map_err(|e| bad("slot", &e))?;
        streams = streams
            .with(slot, SlotConfig::Assigned { url, name })
            .map_err(|e| bad("streams", &e))?;
        programs.insert(slot, stream_info_programs(&c.lineup));
    }
    Ok(DevicePlan {
        base_url: d.base_url.clone(),
        credentials_file: d.credentials_file.clone(),
        supervisor: SupervisorConfig {
            mode,
            status_interval: std::time::Duration::from_secs(d.status_interval_s.max(10)),
            defect_d_limit: d
                .defect_d_limit_h
                .map(|h| std::time::Duration::from_secs(h * 3600)),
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

/// Parses and validates a configuration.
pub fn load(text: &str) -> Result<Plant, ConfigError> {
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
    let default_rtp = match o.framing.as_str() {
        "udp" => false,
        "rtp" => true,
        x => return Err(rule(format!("framing {x:?}: udp or rtp"))),
    };
    if o.pcr_interval_ms == 0 || o.pcr_interval_ms > 100 {
        return Err(rule("pcr_interval_ms must be 1..=100"));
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
    for i in &f.inputs {
        if !input_ids.insert(i.id.clone()) {
            return Err(rule(format!("input {:?} defined twice", i.id)));
        }
        let need_bind = || {
            i.bind
                .ok_or_else(|| rule(format!("input {:?} needs bind", i.id)))
        };
        if i.source.is_some() && i.kind != "ts_udp" {
            return Err(rule(format!(
                "input {:?}: source is for ts_udp inputs (the address datagrams are taken from)",
                i.id
            )));
        }
        inputs.push(match i.kind.as_str() {
            "rtmp" => InputPlan::Rtmp {
                id: i.id.clone(),
                bind: need_bind()?,
                app: i.app.clone().unwrap_or_else(|| "live".into()),
                key: i
                    .key
                    .clone()
                    .map(tb_rtmp::StreamKey::from)
                    .ok_or_else(|| rule(format!("rtmp input {:?} needs key", i.id)))?,
            },
            "ts_udp" => InputPlan::TsUdp {
                id: i.id.clone(),
                bind: need_bind()?,
                source: i.source,
            },
            "file" => InputPlan::File {
                id: i.id.clone(),
                path: i
                    .path
                    .clone()
                    .ok_or_else(|| rule(format!("file input {:?} needs path", i.id)))?,
            },
            "srt" => {
                if let Some(p) = &i.passphrase
                    && !(10..=79).contains(&p.chars().count())
                {
                    return Err(rule(format!(
                        "srt input {:?}: passphrase must be 10 to 79 characters",
                        i.id
                    )));
                }
                let ms = i.latency_ms.unwrap_or(200);
                if !(20..=5000).contains(&ms) {
                    return Err(rule(format!(
                        "srt input {:?}: latency_ms must be 20..=5000",
                        i.id
                    )));
                }
                InputPlan::Srt {
                    id: i.id.clone(),
                    bind: need_bind()?,
                    passphrase: i.passphrase.clone(),
                    latency: std::time::Duration::from_millis(ms),
                }
            }
            "hls" => {
                let raw = i
                    .url
                    .as_deref()
                    .ok_or_else(|| rule(format!("hls input {:?} needs url", i.id)))?;
                let url = url::Url::parse(raw)
                    .ok()
                    .filter(|u| matches!(u.scheme(), "http" | "https"))
                    .ok_or_else(|| {
                        rule(format!("hls input {:?}: url {raw:?} is not http(s)", i.id))
                    })?;
                InputPlan::Hls {
                    id: i.id.clone(),
                    url,
                    max_bandwidth: i.max_kbps.map(|k| k * 1000),
                }
            }
            x => {
                return Err(rule(format!(
                    "input kind {x:?}: rtmp, ts_udp, srt, hls or file"
                )));
            }
        });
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
        let mut destination = parse_dest(&c.destination)?;
        if default_rtp && let Destination::Udp(a) = destination {
            destination = Destination::Rtp(a);
        }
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
            let max_bps = p.video.max_kbps * 1000;
            if max_bps < 1_000_000 || max_bps > format.max_bps() {
                return Err(rule(format!(
                    "program {}: max_kbps must be 1000..={} for {:?}",
                    p.number,
                    format.max_bps() / 1000,
                    format
                )));
            }
            // vbv_buffer_size is coded in units of 16,384 bits (H.262 §6.3.3).
            let vbv_bits = ((max_bps / 2).min(format.max_vbv()) / 16_384) * 16_384;
            if p.audio.len() > 3 {
                return Err(rule(format!(
                    "program {}: at most 3 audio tracks",
                    p.number
                )));
            }
            let mut audio = Vec::new();
            let mut ps_audio = Vec::new();
            for (k, a) in p.audio.iter().enumerate() {
                let lang = Lang::new(&a.language)?;
                let codec = match a.codec.as_str() {
                    "ac3" => tb_ac3::Codec::Ac3,
                    "eac3" => tb_ac3::Codec::Eac3,
                    x => return Err(rule(format!("audio codec {x:?}: ac3 or eac3"))),
                };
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
                        if !(32..=EAC3_MAX_KBPS).contains(&a.kbps) {
                            return Err(rule(format!(
                                "audio kbps {} for eac3 must be 32..={EAC3_MAX_KBPS}",
                                a.kbps
                            )));
                        }
                        0
                    }
                };
                let (channels, acmod) = match a.layout.as_str() {
                    "mono" => (1u8, 1u8),
                    "stereo" => (2, 2),
                    "5.1" | "auto" => (6, 7),
                    x => {
                        return Err(rule(format!(
                            "audio layout {x:?}: mono, stereo, 5.1 or auto"
                        )));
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
                    mode_kbps: if auto {
                        [a.kbps.min(96), a.kbps.min(192), a.kbps]
                    } else {
                        [a.kbps; 3]
                    },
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
                let codec_desc = match widest {
                    Some(tb_ac3::AnyConfig::Eac3(cfg)) => {
                        // From the stream the encoder makes (A/53-3 §5.8.1.3; A/52 §G3.5).
                        let mode = cfg.coding_mode();
                        let f = tb_ac3::broadcast::eac3_descriptor_fields(
                            cfg.bitstream_mode().code() as u8,
                            mode.acmod() as u8,
                            mode.dolby_surround().map(|d| d.code() as u8),
                        )
                        .map_err(|e| rule(format!("program {}: audio {}: {e}", p.number, k + 1)))?;
                        AudioCodec::Eac3(Eac3Descriptor {
                            audio_service_type: f.audio_service_type,
                            number_of_channels: f.number_of_channels,
                            main: Some((k as u8, priority)),
                            asvc: None,
                            lang,
                        })
                    }
                    _ => AudioCodec::Ac3(Ac3Descriptor {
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
                };
                audio.push(plan);
                ps_audio.push(Audio {
                    pid: EsPid::new(base + 4 + k as u16)?,
                    codec: codec_desc,
                    audio_type: 0,
                    component_name: a.name.as_deref().map(Mss::eng),
                });
                budget += audio_ts_bps(a.kbps);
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
                },
                audio: ps_audio,
                rating: None,
                channel: Channel {
                    number: number_ch,
                    short_name: ShortName::new(&s.name)?,
                    long_name: s.long_name.as_deref().map(Mss::eng),
                    source_id,
                    service_type: ServiceType::DigitalTv,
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
            let weight = p.video.weight.unwrap_or(1.0);
            if weight.is_nan() || weight <= 0.0 {
                return Err(rule(format!(
                    "program {}: weight must be positive",
                    p.number
                )));
            }
            let plan = ProgramPlan {
                index,
                service: p.service.clone(),
                psip,
                format,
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
        interfaces.push(InterfacePlan {
            name: i.name.clone(),
            address: i.address,
            ttl: i.multicast_ttl,
        });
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

    Ok(Plant {
        output: OutputPlan {
            rate,
            per,
            pcr_interval_ms: o.pcr_interval_ms,
            lead_ms: o.mux_lead_ms,
            delay_ms: o.delay_ms,
            interfaces,
            null_floor: o.null_floor,
            self_check: o.self_check,
            pacing,
        },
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
        versions: f.persistence.versions.clone(),
        schedule: f.psip.schedule.clone(),
        statmux: f.statmux.enabled.then_some(StatmuxPlan {
            alpha: f.statmux.alpha,
            max_step: f.statmux.max_step,
            hysteresis: f.statmux.hysteresis,
        }),
        device: f
            .device
            .as_ref()
            .map(|d| device_plan(d, &carriers))
            .transpose()?,
        carriers,
        inputs,
        ratings,
        overload,
        telemetry: telemetry_plan(&f.telemetry)?,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const EXAMPLE: &str = include_str!("../totalblonder.example.toml");

    #[test]
    fn example_loads() {
        let p = load(EXAMPLE).unwrap();
        assert_eq!(p.carriers.len(), 2);
        assert_eq!(p.carriers[0].programs.len(), 2);
        assert_eq!(p.carriers[0].lineup.tsid(), 0x0101);
        assert_eq!(p.ratings.len(), 1);
        assert_eq!(p.ratings[0].lookup("Eirin", "R15+"), Some((0, 3)));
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
        // An auto track codes every mode in 3/2 + LFE, so its descriptor holds for all.
        let auto = &pp.audio[2];
        assert_eq!(auto.mode_kbps, [96, 192, 448]);
        for m in [1, 2, 6] {
            let cfg = auto.encoder_config(m).unwrap();
            assert_eq!((cfg.codec(), cfg.channels()), (tb_ac3::Codec::Eac3, 6));
            assert_eq!(cfg.bit_rate_bps(), auto.kbps_for(m) * 1000);
        }
        // The narrower modes have the bandwidth of 2/0 at their rate.
        let stereo96 = tb_ac3::Eac3Config::new(
            tb_ac3::AudioCodingMode::STEREO,
            false,
            tb_ac3::Eac3BitRate::from_kbps(96).unwrap(),
        )
        .unwrap();
        assert_eq!(
            auto.encoder_config(1).unwrap().bandwidth_code(),
            stereo96.bandwidth_code()
        );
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
        // The range, and the rates AC-3 does not have.
        let rate = |codec: &str, layout: &str, kbps: u32| {
            load(&one(&format!(
                "{{ codec = \"{codec}\", layout = \"{layout}\", kbps = {kbps} }}"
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
}
