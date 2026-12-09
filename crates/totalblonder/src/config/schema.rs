//! The configuration file's schema: what `serde` reads, before any rule. Every table refuses
//! unknown keys. A key that has a default is an `Option` here, and the loader applies the
//! default (and says so in the explained plan), so the loader alone knows the defaults. Values
//! that errors point at are `Spanned`: an error names the key's line and column.
//!
//! The operator's keys come first; `[tuning]` holds what is internal tuning, a restated
//! standard or measured on one machine. `[defaults]`, `[[carrier]]` and `[[carrier.program]]`
//! share the keys a program inherits ([`Inherit`]).

use std::collections::BTreeMap;

use serde::Deserialize;
use toml::Spanned;

/// A key's value and where the file gives it.
pub(super) type S<T> = Spanned<T>;
/// An optional key.
pub(super) type O<T> = Option<Spanned<T>>;

/// The whole file.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct File {
    pub output: OutputKeys,
    pub guide: GuideKeys,
    pub gpu: GpuKeys,
    pub control: ControlKeys,
    pub state: StateKeys,
    pub statmux: StatmuxKeys,
    pub overload: OverloadKeys,
    pub modulator: ModulatorKeys,
    pub modulator_plan: ModulatorPlanKeys,
    pub telemetry: TelemetryKeys,
    /// The inputs' credentials, by input id: an RTMP input's stream key, an SRT input's
    /// passphrase (SPEC §13.5.1: a host key, never part of the lineup).
    pub input_secrets: BTreeMap<String, S<String>>,
    pub lineup: LineupKeys,
    pub listen: ListenKeys,
    pub defaults: Inherit,
    pub carrier: Vec<S<CarrierKeys>>,
    pub input: InputKeys,
    pub rating_system: Vec<S<super::RatingSystemFile>>,
    pub tuning: TuningKeys,
    pub tuner: TunerKeys,
    // (no `experiment`: experiments are in a file of their own, `--experiment FILE`, GUIDE
    // §13, so a production file cannot carry one)
}

/// `[output]`.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct OutputKeys {
    /// Δ, ms (SPEC §5.2).
    pub delay_ms: O<u64>,
    /// tb-ts-verify on every carrier's output.
    pub self_check: O<bool>,
    pub interface: Vec<S<InterfaceKeys>>,
}

/// `[[output.interface]]`: a local address carriers leave from.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct InterfaceKeys {
    pub address: S<String>,
    /// The modulator's GigE port this interface reaches: 1 (slots 1-8) or 2 (slots 9-16).
    pub modulator_port: O<u8>,
    pub multicast_ttl: O<u32>,
}

/// `[guide]`.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct GuideKeys {
    pub schedule_file: O<String>,
    pub length_h: O<u32>,
    pub daylight_saving: O<String>,
}

/// `[lineup]`: where the lineup is kept (SPEC §13.5.1).
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct LineupKeys {
    pub file: O<String>,
    pub seed: O<String>,
    pub file_dirs: O<Vec<String>>,
}

/// `[listen]`: where the inputs listen. One RTMP listener and one SRT listener serve every
/// input of their kind (told apart by stream key and stream id); each UDP input has a port of
/// `udp_ports` to itself.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct ListenKeys {
    pub rtmp: O<String>,
    pub srt: O<String>,
    pub udp_ports: O<Vec<u16>>,
}

/// `[gpu]`.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct GpuKeys {
    pub index: O<u32>,
}

/// `[control]`.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct ControlKeys {
    pub enabled: O<bool>,
    pub bind: O<String>,
    pub token_file: O<String>,
    pub ui_dir: O<String>,
}

/// `[tuner]`: viewing, the virtual tuner (SPEC §13.6).
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct TunerKeys {
    pub max_viewers: O<u16>,
    pub ring_packets: O<u32>,
    pub player_dir: O<String>,
}

/// `[state]`.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct StateKeys {
    pub file: O<String>,
}

/// `[statmux]`.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct StatmuxKeys {
    pub enabled: O<bool>,
}

/// `[overload]`.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct OverloadKeys {
    pub enabled: O<bool>,
    pub recover_s: O<f64>,
    pub ladder_1440: O<bool>,
}

/// `[modulator]`: how the box is reached and kept (a host key, SPEC §13.5.1).
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct ModulatorKeys {
    pub enabled: O<bool>,
    pub url: O<String>,
    pub credentials_file: O<String>,
    pub program_table: ProgramTableKeys,
}

/// `[modulator_plan]`: what the box should hold and how the supervisor makes it so (a lineup
/// key, SPEC §13.5.1).
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct ModulatorPlanKeys {
    pub level_dbmv: O<u8>,
    pub rf_module: Vec<S<RfModuleKeys>>,
}

/// `[modulator.program_table]`: `mux_sync`'s program table, which the firmware lets overrun
/// its memory, and the patch that makes it clear the whole table (SPEC §10.4).
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct ProgramTableKeys {
    pub patch: O<bool>,
    pub check_interval_min: O<u64>,
    pub alarm_after_h: O<u64>,
}

/// `[[modulator_plan.rf_module]]`: modules 1 to 4, in order.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RfModuleKeys {
    pub first_rf_channel: S<u8>,
    pub modulation: O<String>,
    pub channel_plan: O<String>,
    pub carriers_on: O<[bool; 4]>,
}

/// `[telemetry]`.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct TelemetryKeys {
    pub enabled: O<bool>,
    pub logs_url: O<String>,
    pub metrics_url: O<String>,
    pub log_level: O<String>,
    pub service_name: O<String>,
    pub instance_name: O<String>,
    pub resource: BTreeMap<String, String>,
    pub headers: BTreeMap<String, String>,
}

/// The keys a program inherits: `[defaults]`, a `[[carrier]]` and a `[[carrier.program]]` each
/// may give them, the nearest wins. A table (`video`, `captions`) inherits key by key; a list
/// (`audio`) whole.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct Inherit {
    pub video: Option<VideoKeys>,
    pub audio: Option<Vec<S<AudioKeys>>>,
    pub standby_input: O<String>,
    pub captions: Option<CaptionsKeys>,
    pub passthrough: O<bool>,
    pub importance: O<i32>,
}

/// `[[carrier]]`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CarrierKeys {
    pub id: S<u8>,
    pub destination: S<String>,
    pub tsid: O<u16>,
    #[serde(default)]
    pub program: Vec<S<ProgramKeys>>,
    // inherited by the carrier's programs (Inherit's keys)
    pub video: Option<VideoKeys>,
    pub audio: Option<Vec<S<AudioKeys>>>,
    pub standby_input: O<String>,
    pub captions: Option<CaptionsKeys>,
    pub passthrough: O<bool>,
    pub importance: O<i32>,
}

/// `[[carrier.program]]`: one channel, its identity, its inputs and what it inherits.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProgramKeys {
    pub number: S<u16>,
    pub id: S<String>,
    pub short_name: S<String>,
    pub long_name: O<String>,
    pub virtual_channel: S<String>,
    pub source_id: S<u16>,
    pub service_type: O<String>,
    pub live_input: O<String>,
    // inherited (Inherit's keys)
    pub video: Option<VideoKeys>,
    pub audio: Option<Vec<S<AudioKeys>>>,
    pub standby_input: O<String>,
    pub captions: Option<CaptionsKeys>,
    pub passthrough: O<bool>,
    pub importance: O<i32>,
}

/// A program's `video` table (inherited key by key).
#[derive(Debug, Deserialize, Default, Clone)]
#[serde(deny_unknown_fields, default)]
pub(super) struct VideoKeys {
    pub format: O<String>,
    pub codec: O<String>,
    pub max_kbps: O<u64>,
    pub min_kbps: O<u64>,
    pub weight: O<f64>,
    pub preset: O<String>,
    pub threads: O<u8>,
    pub raster: O<String>,
    pub aspect: O<String>,
    pub film: O<bool>,
    pub ladder: O<Vec<String>>,
    pub passthrough: O<bool>,
    pub vbv_delay: O<String>,
}

/// One audio track.
#[derive(Debug, Deserialize, Default, Clone)]
#[serde(deny_unknown_fields, default)]
pub(super) struct AudioKeys {
    pub language: O<String>,
    pub codec: O<String>,
    pub layout: O<String>,
    pub rate_kbps: O<u32>,
    pub label: O<String>,
    pub input_track: O<u8>,
    pub passthrough: O<bool>,
    pub trusted_dialnorm: O<[u8; 2]>,
}

/// A program's `captions` table (inherited key by key; `services` as a whole list).
#[derive(Debug, Deserialize, Default, Clone)]
#[serde(deny_unknown_fields, default)]
pub(super) struct CaptionsKeys {
    pub from: O<String>,
    pub services: O<Vec<S<CaptionServiceKeys>>>,
}

/// One caption service of a program (`captions.services`).
#[derive(Debug, Deserialize, Default, Clone)]
#[serde(deny_unknown_fields, default)]
pub(super) struct CaptionServiceKeys {
    pub language: O<String>,
    pub input_track: O<u8>,
}

/// `[[input.KIND]]`: one array per kind, each with only its own keys.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct InputKeys {
    /// Where live inputs' video is decoded: `gpu` or `cpu`.
    pub decode: O<String>,
    /// How a live input's time is matched to the output's: `follow` or `lock`.
    pub clock: O<String>,
    /// SRT's receive latency for every SRT input, ms.
    pub srt_buffer_ms: O<u64>,
    pub rtmp: Vec<S<RtmpKeys>>,
    pub udp: Vec<S<UdpKeys>>,
    pub srt: Vec<S<SrtKeys>>,
    pub hls: Vec<S<HlsKeys>>,
    pub file: Vec<S<FileKeys>>,
}

/// `[[input.rtmp]]`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RtmpKeys {
    pub id: S<String>,
    pub app: O<String>,
}

/// `[[input.udp]]`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UdpKeys {
    pub id: S<String>,
    pub bind: S<String>,
    pub sender: O<String>,
}

/// `[[input.srt]]`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SrtKeys {
    pub id: S<String>,
}

/// `[[input.hls]]`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HlsKeys {
    pub id: S<String>,
    pub url: S<String>,
    pub max_variant_kbps: O<u64>,
    /// Film mode: a speed factor on a VOD playlist's clock (`"film"` or `"N/D"`).
    pub speed: O<String>,
}

/// `[[input.file]]`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FileKeys {
    pub id: S<String>,
    pub path: S<String>,
    /// Its subtitle files: text subtitle tracks of the input, before those in the file.
    pub subtitles: Option<Vec<S<SubtitleFileKeys>>>,
    /// Film mode: a speed factor on the file's clock (`"film"` or `"N/D"`).
    pub speed: O<String>,
}

/// One subtitle file of a file input (`[[input.file]] subtitles`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SubtitleFileKeys {
    pub path: S<String>,
    pub language: O<String>,
}

/// `[tuning]`: internal tuning, restated standards, values measured on one machine. Every key
/// has a default; the operator's keys are elsewhere.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct TuningKeys {
    pub output: TuneOutput,
    pub gpu: TuneGpu,
    pub decode: TuneDecode,
    pub statmux: TuneStatmux,
    pub overload: TuneOverload,
    pub passthrough: TunePassthrough,
    pub guide: TuneGuide,
    pub telemetry: TuneTelemetry,
    pub modulator: TuneModulator,
}

/// `[tuning.output]`.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct TuneOutput {
    pub carrier_rate_bps: O<u64>,
    pub null_floor_share: O<f64>,
    pub pcr_interval_ms: O<u64>,
}

/// `[tuning.gpu]`.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct TuneGpu {
    pub kind: O<String>,
    pub transform_blocks: O<String>,
    pub motion_sums: O<String>,
    pub extent_mib: O<u64>,
}

/// `[tuning.decode]`.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct TuneDecode {
    pub decode_pool_mib: O<u64>,
    pub inputs_per_worker: O<u8>,
    pub ready_workers: O<u8>,
    pub spare_cpu_cores: O<f64>,
}

/// `[tuning.statmux]`.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct TuneStatmux {
    pub alpha: O<f64>,
    pub max_step_share: O<f64>,
    pub min_change_share: O<f64>,
}

/// `[tuning.overload]`.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct TuneOverload {
    pub window_s: O<f64>,
    pub threshold_share: O<f64>,
    pub headroom_share: O<f64>,
}

/// `[tuning.passthrough]`: the gates of every program that passes.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct TunePassthrough {
    pub hold_ms: O<u64>,
    pub settle_ms: O<u64>,
    pub resume_after_slip_ms: O<u64>,
    pub claim_notice_ms: O<u64>,
    pub min_slack_ms: O<u64>,
    pub max_drift_ms: O<u64>,
    pub deep_groups: O<u32>,
    pub max_group_ms: O<u64>,
    pub max_buffer_delay_ms: O<u64>,
    pub max_group_mib: O<usize>,
    pub max_group_aus: O<usize>,
    pub max_sound_lead_ms: O<u64>,
    pub max_sound_lag_ms: O<u64>,
    pub decode_while_passing: O<bool>,
}

/// `[tuning.guide]`: PSIP details receivers differ on, and the leap seconds.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct TuneGuide {
    pub ett_unique_extension: O<bool>,
    pub service_location: O<bool>,
    pub placeholders: O<bool>,
}

/// `[tuning.telemetry]`.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct TuneTelemetry {
    pub metrics_interval_s: O<u64>,
    pub summary_interval_s: O<u64>,
    pub timeout_s: O<u64>,
}

/// `[tuning.modulator]`.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct TuneModulator {
    pub status_interval_s: O<u64>,
}
