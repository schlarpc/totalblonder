//! The configuration file (SPEC §13.2): TOML, unknown keys refused, validated as a whole into a
//! [`Plant`] before anything starts. Every rule that can be checked without running is checked
//! here, so the runtime only meets valid configurations.
//!
//! - [`schema`]: what the file may say;
//! - [`load_with`]: the file into the plan, a function of the text and of [`Host`];
//! - [`explain`]: the plan as `--check --explain` and `GET /api/config` print it.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;

use serde::Deserialize;
use tb_mux::{QAM256_PAYLOAD, TsRate, ts_rate_for};
use tb_output::frame::PerDatagram;
use tb_psip::build::GuideConfig;
use tb_psip::gps::{DstRule, LeapSeconds};
use tb_psip::lineup::{AudioCodec, Carrier, Program, VideoCodec};
use tb_psip::text::Lang;

mod error;
pub mod explain;
mod load;
mod schema;
pub mod source;

pub use error::ConfigError;
pub use load::{default_rate, follow_audio, load_with, max_rate};

/// Every key of the file's schema with its JSON type (`schema_keys::typed_keys`), for the
/// OpenAPI document's test (SPEC §13.5.6).
#[cfg(test)]
pub(crate) fn typed_keys() -> std::collections::BTreeMap<String, &'static str> {
    crate::schema_keys::typed_keys::<schema::File>()
}

/// Every key path of the file's schema in the order its types declare them
/// (`schema_keys::ordered_keys`): where the control API puts a key it adds (SPEC §13.5.5).
pub fn schema_order() -> &'static [String] {
    static ORDER: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    ORDER.get_or_init(crate::schema_keys::ordered_keys::<schema::File>)
}

/// An error of no particular place; the loader places it (an experiment's rules use it).
fn rule(s: impl Into<String>) -> ConfigError {
    ConfigError::bare(s)
}

/// Parses and validates a configuration on a host the loader knows nothing of
/// ([`Host::default`]: no state directory, no GPU seen, one core).
pub fn load(text: &str) -> Result<Plant, ConfigError> {
    load_with(text, &Host::default())
}

/// What the loader takes from the host besides the file: given to [`load_with`], so loading
/// is a function of its arguments (no global state), and the same file on the same host gives
/// the same plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    /// The service's state directory (`$STATE_DIRECTORY`, which systemd sets for a unit with
    /// `StateDirectory=`): the state file's default place.
    pub state_directory: Option<PathBuf>,
    /// The user's configuration directory (`$XDG_CONFIG_HOME`, else `$HOME/.config`): where
    /// the control API's token file is by default (`[control] token_file`).
    pub config_home: Option<PathBuf>,
    /// The GPU the host has, when one is seen (`[tuning.gpu] kind = "auto"`).
    pub gpu: Option<GpuKind>,
    /// The host's cores (the default of `[tuning.decode] spare_cpu_cores`).
    pub cpus: usize,
    /// The keys the server made for RTMP and SRT inputs the host file gives none
    /// (`crate::secrets::fill`), by input id: an input's key when `[input_secrets]` has none.
    pub made_secrets: std::collections::BTreeMap<String, String>,
}

impl Default for Host {
    fn default() -> Self {
        Host {
            state_directory: None,
            config_home: None,
            gpu: None,
            cpus: 8,
            made_secrets: std::collections::BTreeMap::new(),
        }
    }
}

/// A kind of GPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuKind {
    /// NVIDIA (CUDA, NVDEC).
    Cuda,
    /// AMD (HIP, VA-API).
    Hip,
}

impl Host {
    /// This process's host: `$STATE_DIRECTORY` (its first entry, when systemd lists several),
    /// the user's configuration directory (`$XDG_CONFIG_HOME` when it is an absolute path,
    /// else `$HOME/.config`), the GPU by its device node (`/dev/nvidiactl`, else `/dev/kfd`),
    /// the cores.
    pub fn from_env() -> Self {
        let gpu = if std::path::Path::new("/dev/nvidiactl").exists() {
            Some(GpuKind::Cuda)
        } else if std::path::Path::new("/dev/kfd").exists() {
            Some(GpuKind::Hip)
        } else {
            None
        };
        Host {
            state_directory: std::env::var_os("STATE_DIRECTORY")
                .and_then(|v| std::env::split_paths(&v).next())
                .filter(|p| !p.as_os_str().is_empty()),
            config_home: std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .or_else(|| {
                    std::env::var_os("HOME")
                        .map(PathBuf::from)
                        .filter(|p| p.is_absolute())
                        .map(|h| h.join(".config"))
                }),
            gpu,
            cpus: std::thread::available_parallelism().map_or(8, |n| n.get()),
            made_secrets: std::collections::BTreeMap::new(),
        }
    }
}

/// A value the plan took without the file saying it: a default, or derived from other values;
/// `--check --explain` lists them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    /// The key (`carrier.1.rate_bps`).
    pub key: String,
    /// The value taken.
    pub value: String,
    /// `default`, or how it was derived.
    pub why: String,
}

/// One line of a carrier's budget: what, and its bit/s (negative: spent).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetLine {
    /// What.
    pub what: String,
    /// Bit/s.
    pub bps: i64,
}

impl BudgetLine {
    fn new(what: impl Into<String>, bps: i64) -> Self {
        BudgetLine {
            what: what.into(),
            bps,
        }
    }
}

/// A carrier's budget, one line each, as `--check --explain` and a budget error show it.
pub fn render_budget(lines: &[BudgetLine]) -> String {
    lines
        .iter()
        .map(|l| format!("  {:>12} bit/s  {}", l.bps, l.what))
        .collect::<Vec<_>>()
        .join("\n")
}

/// An experiment file (`--experiment FILE`): settings that change how video switches are
/// made and make them happen on a schedule, for investigations on the real plant (GUIDE §13).
/// Its keys are at the top of its own file; never for production.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct ExperimentFile {
    /// The services it applies to (at least one).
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
    /// `repeats` (the default, as in production) or `none`: an MPEG-2 switch keeps the
    /// picture cadence.
    switch_fill: Option<String>,
    /// MPEG-2: the new session's first access unit enters this many ms before the old
    /// stream's last DTS, with no fill.
    switch_overlap_ms: Option<u64>,
    /// `repeats` (the default, as in production) or `none`: a pause's hole is filled.
    video_pause_fill: Option<String>,
    /// The key frame after a pause is asked for this many ms after the pause's end (default:
    /// one frame period).
    video_pause_key_ms: Option<u64>,
    /// `restart` (the default) or `continue`: a new MPEG-2 session's GOP time codes.
    switch_gop_timecode: Option<String>,
    /// Every this many seconds the program's encoder delivers no pictures ...
    video_pause_every_s: Option<f64>,
    /// ... for this many milliseconds.
    video_pause_ms: Option<u64>,
    /// At a start, which stream begins first: `video_first` (the default) or `audio_first`.
    start_order: Option<String>,
    /// ... and how long after its first packet the other begins, ms.
    start_lead_ms: Option<u64>,
}

/// The experiment of `text` (an experiment file's keys, GUIDE §13) for the plant `plant`:
/// checked against its services. A file with no key is no experiment (`None`): an experiment
/// is ended by emptying its file and reloading.
pub fn load_experiment(text: &str, plant: &Plant) -> Result<Option<ExperimentPlan>, ConfigError> {
    let lines = error::Lines::of(text);
    let t: toml::Table = toml::from_str(text).map_err(|e| error::parse_error(&lines, &e))?;
    if t.is_empty() {
        return Ok(None);
    }
    let f: ExperimentFile = toml::from_str(text).map_err(|e| error::parse_error(&lines, &e))?;
    let services: Vec<&str> = plant
        .carriers
        .iter()
        .flat_map(|c| c.programs.iter().map(|p| p.service.as_str()))
        .collect();
    ExperimentPlan::from_file(&f, &services)
        .map(Some)
        .map_err(|e| error::Loc::root(lines).place(e))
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

/// The carrier rate with 256-QAM Annex B and nothing else given, bit/s: 0.54 % under the
/// modulator's payload rate, to 100 kbit/s ([`default_rate`]).
///
/// The EQAM-420B sends packets of its own in each carrier and does not make room for them:
/// a carrier that leaves it less room than those need fills its buffer a little every second
/// (seen on nixark on 2026-11-29 at 38.8 Mbit/s: every stream reached the cable 1.0 ms later
/// per second with two programs on the carrier and 1.7 ms with five), until audio and video
/// come after their time stamps. The box then counts a "Timestamp Error" and drops about half
/// a second of the carrier. With five programs it needed 0.2 % of the payload rate; this
/// default leaves more than twice that.
pub const DEFAULT_TS_RATE: u64 = 38_600_000;

/// `[tuning.gpu] extent_mib` when not given: four sessions of 1080 lines, nine of 720p or
/// twenty-five of 480 lines to an extent (SPEC §13.4).
pub const DEFAULT_EXTENT_MIB: u64 = 256;

/// Extents that hold nothing kept mapped: one, so that a switch finds room without waiting
/// for the driver; a step up a ladder leaves this many.
pub const DEFAULT_SPARE_EXTENTS: u32 = 1;

/// What a tick may copy on the card to move sessions together, so that an extent comes free
/// (two sessions of 1080 lines).
pub const DEFAULT_MOVE_MIB: u64 = 64;

/// The extents of the encoder's memory (`[tuning.gpu]`, SPEC §13.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtentPlan {
    /// Bytes of one extent (`extent_mib`).
    pub bytes: u64,
    /// Extents that hold nothing kept mapped ([`DEFAULT_SPARE_EXTENTS`]).
    pub spare: u32,
    /// Extents mapped before the first tick and never given back (none: for a card whose
    /// driver disturbs the encoder when memory is taken on air; tests).
    pub at_start: u32,
    /// Bytes a tick may copy to move sessions ([`DEFAULT_MOVE_MIB`]).
    pub move_bytes: u64,
}

/// The modulator's 64-QAM Annex B payload rate, bit/s (ITU-T J.83 Annex B; SCTE 07).
pub const QAM64_PAYLOAD: u64 = 26_970_350;

/// The highest 256-QAM Annex B carrier rate accepted, bit/s: 0.3 % under the payload rate, a
/// little more room than the modulator was seen to need with five programs ([`max_rate`]).
pub const MAX_TS_RATE: u64 = QAM256_PAYLOAD - QAM256_PAYLOAD * 3 / 1000;

// ------------------------------------------------------------------ the validated model

/// The display aspect of a coded frame: 4:3 or 16:9 (the two a 480-line frame may have).
pub use tb_encoder_client::proto::params::DisplayAspect;

/// What a live input's pictures say of the frame to code them in (SPEC §9.4.3): their size,
/// and the nearer of 4:3 and 16:9 to their shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceShape {
    /// Width and height, samples.
    pub size: (u32, u32),
    /// The display aspect a frame for them has.
    pub aspect: DisplayAspect,
}

impl SourceShape {
    /// Of a picture of `w` × `h` samples of sample aspect `sar` (none: square). The aspect
    /// is the frame the picture fills more of: 16:9 when the picture is wider than the
    /// geometric mean of 4:3 and 16:9 (1.54:1), else 4:3. A 720×480 picture with 8:9 or 10:11
    /// samples is 4:3; with 32:27 or 40:33 samples 16:9.
    pub fn of(w: u32, h: u32, sar: Option<(u32, u32)>) -> SourceShape {
        let (n, d) = match sar {
            Some((n, d)) if n > 0 && d > 0 => (u64::from(n), u64::from(d)),
            _ => (1, 1),
        };
        // (w·n / h·d)² > (4/3)·(16/9)
        let (a, b) = (u128::from(u64::from(w) * n), u128::from(u64::from(h) * d));
        let aspect = if 27 * a * a > 64 * b * b {
            DisplayAspect::SixteenByNine
        } else {
            DisplayAspect::FourByThree
        };
        SourceShape {
            size: (w, h),
            aspect,
        }
    }
}

/// The display aspect of a program's 480-line frames (`video.aspect`, SPEC §9.4.3). Frames
/// of more lines are 16:9 whatever it says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AspectPlan {
    /// The live input's (`"input"`, the default): 4:3 without one.
    Input,
    /// Always this one (`"4:3"`, `"16:9"`).
    Fixed(DisplayAspect),
}

impl AspectPlan {
    /// As the file names it.
    pub fn name(self) -> &'static str {
        match self {
            AspectPlan::Input => "input",
            AspectPlan::Fixed(DisplayAspect::FourByThree) => "4:3",
            AspectPlan::Fixed(DisplayAspect::SixteenByNine) => "16:9",
        }
    }
}

/// An output video format (SPEC §8.2, the formats the encoder accepts): a class of the
/// configuration (`F1080i`, `F1080p`, `F720p`, `F480i`, each at its A/53 raster), or the same
/// class at another raster SCTE 43 Table 3 allows for it (SPEC §9.4.1), which a program codes
/// when its live input has that raster (`raster = "input"`, SPEC §9.4.3), or a 480-line
/// raster as a 16:9 frame (`aspect`, SPEC §9.4.3). A format is the whole shape of the coded
/// frame: its raster, scan, frame rate and display aspect. The encoder's sequence header, the
/// fit of a picture into the frame and the AFD are all made from it.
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
    /// 480i at 704×480 as a 16:9 frame.
    F480iWide,
    /// 480i at 720×480 as a 16:9 frame.
    F480i720Wide,
}

impl Format {
    /// `1080i`, `1080p`, `720p` or `480i`, as the file names it; another raster of a class
    /// adds its width (`480i720`, `1080i1440`), a 16:9 frame of 480 lines `-16x9`.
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
            Format::F480iWide => "480i-16x9",
            Format::F480i720Wide => "480i720-16x9",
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
            | Format::F480i352
            | Format::F480iWide
            | Format::F480i720Wide => Format::F480i,
        }
    }

    /// The display aspect of the coded frame: 16:9 above 480 lines; at 480 lines 4:3, or
    /// 16:9 for the two rasters that have a 16:9 form (720 and 704: the only 480-line rows
    /// of SCTE 43 Table 3 with aspect_ratio_information 3, and of SCTE 128-1 Table 9A with a
    /// 16:9 sample aspect).
    pub fn aspect(self) -> DisplayAspect {
        match self {
            Format::F480i
            | Format::F480i720
            | Format::F480i640
            | Format::F480i544
            | Format::F480i528
            | Format::F480i352 => DisplayAspect::FourByThree,
            Format::F480iWide
            | Format::F480i720Wide
            | Format::F1080i
            | Format::F1080p
            | Format::F720p
            | Format::F1080i1440
            | Format::F1080p1440 => DisplayAspect::SixteenByNine,
        }
    }

    /// The same raster as a frame of display aspect `aspect`, if the class has one.
    pub fn shaped(self, aspect: DisplayAspect) -> Option<Format> {
        self.rasters()
            .iter()
            .copied()
            .find(|f| f.size() == self.size() && f.aspect() == aspect)
    }

    /// The same raster in its class's own display aspect (4:3 at 480 lines): what the video
    /// hub counts sessions and sizes batches by, since a session's memory is its raster's
    /// whatever shape its header says.
    pub fn plain(self) -> Format {
        self.shaped(self.class().aspect()).unwrap_or(self)
    }

    /// aspect_ratio_information of this format's MPEG-2 sequence header (H.262 Table 6-3):
    /// 2 (4:3) or 3 (16:9).
    pub fn aspect_ratio_information(self) -> u8 {
        match self.aspect() {
            DisplayAspect::FourByThree => 2,
            DisplayAspect::SixteenByNine => 3,
        }
    }

    /// Every format the server codes: the rasters of each class ([`Format::rasters`]).
    pub fn all() -> impl Iterator<Item = Format> {
        [Format::F1080i, Format::F1080p, Format::F720p, Format::F480i]
            .into_iter()
            .flat_map(|c| c.rasters().iter().copied())
    }

    /// Every format of this format's class, the class's own (its A/53 raster) first: the rows
    /// of SCTE 43 Table 3 at the class's lines, scan and frame rate (SPEC §9.4.1), then the
    /// 480-line rasters that have a 16:9 form in that form (SPEC §9.4.3).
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
                Format::F480iWide,
                Format::F480i720Wide,
            ],
            _ => &[Format::F720p],
        }
    }

    /// The format of this format's class that is `w` × `h` with display aspect `aspect` and
    /// that `codec` may code on cable, if there is one: for MPEG-2 a row of SCTE 43 Table 3
    /// at the class's scan and frame rate with that aspect_ratio_information
    /// (`tb_m2v_syntax::profile::check` under `scte43-256qam`); for H.264 a row of SCTE 128-1
    /// Tables 9A-9C with a sample aspect for that display aspect ([`Format::h264`]).
    pub fn raster_of(
        self,
        codec: CodecPlan,
        w: u32,
        h: u32,
        aspect: DisplayAspect,
    ) -> Option<Format> {
        self.rasters()
            .iter()
            .copied()
            .find(|f| f.size() == (w, h) && f.aspect() == aspect && f.legal_for(codec))
    }

    /// The format of this format's class for a frame of `size` (none: the class's own raster)
    /// and display aspect `aspect` (SPEC §9.4.3). The aspect comes first: a size that has no
    /// legal row at it (640, 544, 528 or 352 × 480 at 16:9; any size outside the tables)
    /// gives the class's own raster at that aspect, into which the picture is scaled. A class
    /// with one display aspect (above 480 lines) keeps it.
    pub fn frame_for(
        self,
        codec: CodecPlan,
        size: Option<(u32, u32)>,
        aspect: DisplayAspect,
    ) -> Format {
        let class = self.class();
        let aspect = if class.shaped(aspect).is_some() {
            aspect
        } else {
            class.aspect()
        };
        let own = class.shaped(aspect).unwrap_or(class);
        size.and_then(|(w, h)| class.raster_of(codec, w, h, aspect))
            .unwrap_or(own)
    }

    /// Whether `codec` may code this format on cable ([`Format::raster_of`]).
    pub fn legal_for(self, codec: CodecPlan) -> bool {
        match codec {
            CodecPlan::H264 { .. } => self
                .h264()
                .is_some_and(|row| row.aspect_ratio_idc(Some(self.aspect())).is_some()),
            CodecPlan::Mpeg2 => {
                let (w, h) = self.size();
                let (fps_n, fps_d) = self.fps();
                let c = tb_m2v_syntax::profile::SeqConfig {
                    width: w,
                    height: h,
                    fps_n,
                    fps_d,
                    interlaced: self.interlaced(),
                    aspect: self.aspect_ratio_information(),
                    max_bitrate: 4_000_000,
                    vbv_bits: 16_384 * 64,
                    color: None,
                };
                tb_m2v_syntax::profile::check(&c, tb_m2v_syntax::profile::Profile::Scte43Qam256)
                    .is_ok()
            }
        }
    }

    /// The work of a session of the format on the device: macroblocks per second (SPEC
    /// §12.1). What the overload governor counts, and what the default ladders are made from.
    pub fn work(self) -> u64 {
        let (w, h) = self.size();
        let (n, d) = self.fps();
        u64::from(w.div_ceil(16) * h.div_ceil(16)) * u64::from(n) / u64::from(d)
    }

    /// The widest raster a session on a rung of this format may code when its program
    /// follows its input's raster (SPEC §9.4.3, §12.1): a rung is a ceiling. For a class's
    /// own format in either display aspect, the widest raster of the class (at 480i that
    /// is 720: 704 is its A/53 form, and 720×480 is the same lines with eight more columns
    /// each side); for a rung that names a narrower raster (1440×1080), that raster's width.
    pub fn ceiling(self) -> u32 {
        if self.plain() == self.class() {
            self.rasters()
                .iter()
                .map(|f| f.size().0)
                .max()
                .unwrap_or(self.size().0)
        } else {
            self.size().0
        }
    }

    /// Width, height.
    pub fn size(self) -> (u32, u32) {
        match self {
            Format::F1080i | Format::F1080p => (1920, 1080),
            Format::F720p => (1280, 720),
            Format::F480i | Format::F480iWide => (704, 480),
            Format::F1080i1440 | Format::F1080p1440 => (1440, 1080),
            Format::F480i720 | Format::F480i720Wide => (720, 480),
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
    /// [`Format::aspect`] as width : height.
    pub fn display_aspect(self) -> (u32, u32) {
        match self.aspect() {
            DisplayAspect::FourByThree => (4, 3),
            DisplayAspect::SixteenByNine => (16, 9),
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
    /// The MPEG-2 level as the mux's T-STD knows it.
    pub fn mux_level(self) -> tb_mux::Mpeg2Level {
        use tb_m2v_syntax::profile::Level;
        match self.level() {
            Level::Main => tb_mux::Mpeg2Level::Main,
            Level::High1440 => tb_mux::Mpeg2Level::High1440,
            Level::High => tb_mux::Mpeg2Level::High,
        }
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

/// The size of thread block the transform kernel runs in (`[tuning.gpu] transform_blocks`): the
/// fastest size is the card's, and only two cards were measured (`tb_engine::calibrate`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransformBlocks {
    /// As timed on the card before, kept in the state file per card, driver, kernels and
    /// formats (`crate::calibration`); a start that finds none runs with the usual size and
    /// times nothing (`totalblonder --calibrate` times them off the air).
    Auto,
    /// What the one measured card of the device's kind ran fastest with; no timing.
    Usual,
    /// This many 8x8 blocks (8, 16, 32 or 64); no timing.
    Fixed(u32),
}

/// The form of the motion kernels (`[tuning.gpu] motion_sums`, `tb_device::kernel::Sad`):
/// the faster one is the card's, and two NVIDIA cards that were measured disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MotionSums {
    /// As timed on the card before, kept with the transform kernel's size
    /// ([`TransformBlocks::Auto`]); a start that finds none runs with the usual form.
    Auto,
    /// What the one measured card of the device's kind ran fastest with; no timing.
    Usual,
    /// This form; no timing.
    Fixed(tb_device::kernel::Sad),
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
    /// Every input in software, in the sandboxed worker (`[input] decode = "cpu"`, and always
    /// with the reference device).
    Host,
    /// On the card's video decoder (`decode = "gpu"`, the default); what it has no room for,
    /// by what is measured, decodes in software (`crate::placement`).
    Device {
        /// The decoder: NVDEC with CUDA, VA-API with HIP (AMD).
        hw: tb_decoder_client::proto::wire::HwDecode,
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
    /// The program's identity while it runs (SPEC §13.4): 1, 2, … in the file's order at
    /// start; a reload keeps it for a program that stays where it is ([`crate::ids::carry`]).
    pub id: crate::ids::ProgramId,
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
    /// No level sets `audio`: the tracks follow the live input's audio streams (SPEC §8.3),
    /// one per stream, at most three, each in its stream's language and layout
    /// ([`load::follow_audio`]); the file gives one, the input's main audio, until the input
    /// has said what it carries.
    pub audio_follows: bool,
    /// The live input feeding it, if any.
    pub live: Option<String>,
    /// The subtitle files of its live input, when that is a file input (`[[input.file]]
    /// subtitles`): the input's first text subtitle tracks, before those inside the file.
    pub subtitle_files: Vec<SubtitleFile>,
    /// Its caption services (`captions.services`), in order, each with the track of the live
    /// input it takes: made by the server with `captions.from = "input_subtitles"`, and
    /// `"auto"` where the input's pictures carry no captions (`crate::captioner`).
    pub caption_services: Vec<SubtitlePick>,
    /// Their languages, by position: also those the input's own services are announced in
    /// (`caption_services`).
    pub caption_languages: Vec<tb_psip::text::Lang>,
    /// Where its captions come from (`captions.from`): the source decided, or one source.
    pub captions_from: CaptionsFrom,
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
    /// (`raster = "input"`, the default; SPEC §9.4.3). `format` is then the raster on air.
    pub raster_source: bool,
    /// The display aspect of its 480-line frames (`aspect`; SPEC §9.4.3): the live input's,
    /// or a fixed one, which `format` and the 480-line formats of `ladder` then have.
    pub aspect: AspectPlan,
    /// Which of `ladder` it is on now, shared by every copy of the plan (the video hub sets
    /// it, the program's decoder threads follow it).
    pub rung: Rung,
    /// Neighbors whose motion decisions its MPEG-2 encoder tries for a macroblock (the
    /// encoder's default for every program; `tb_m2v_encoder::SessionConfig::smooth`).
    pub motion_neighbors: u8,
}

impl ProgramPlan {
    /// Whether it opted into passthrough: its video, or any of its tracks (SPEC §9.4).
    pub fn opted_in(&self) -> bool {
        self.passthrough.is_some() || self.audio.iter().any(|a| a.passthrough.is_some())
    }

    /// Whether the server makes its captions whenever it has any (from a subtitle track of
    /// its input, a subtitle file of it among them), as opposed to none, the input's own, or
    /// `auto`, which makes them only where the input has none (`crate::captions`).
    pub fn captioned(&self) -> bool {
        self.captions_from == CaptionsFrom::InputSubtitles
    }

    /// Whether the server may make its captions (`input_subtitles`, or `auto` where its
    /// input's pictures carry none).
    pub fn makes_captions(&self) -> bool {
        matches!(
            self.captions_from,
            CaptionsFrom::InputSubtitles | CaptionsFrom::Auto
        ) && !self.caption_services.is_empty()
    }
}

/// Where a program's captions come from (`captions.from`, GUIDE "Captions";
/// `crate::captions` decides and switches them in the running stream).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CaptionsFrom {
    /// The CEA-608/708 of the live input's pictures while it carries them; else its text
    /// subtitle track in the caption language (else its first); else none.
    #[default]
    Auto,
    /// None.
    Off,
    /// The live input's own CEA-608/708, while it carries them.
    Input,
    /// A text subtitle track of the live input (one of its subtitle files among them).
    InputSubtitles,
}

impl CaptionsFrom {
    /// Its name in the configuration file.
    pub fn name(self) -> &'static str {
        match self {
            CaptionsFrom::Auto => "auto",
            CaptionsFrom::Off => "off",
            CaptionsFrom::Input => "input",
            CaptionsFrom::InputSubtitles => "input_subtitles",
        }
    }
}

/// The caption_service_descriptor entries of `services` (A/65 §6.9.2): one CEA-608 entry,
/// then the DTVCC services, each in the language of the program's service at its place
/// (`langs`: service 1 first): CEA-708 service *n* in the *n*-th, else the first; the CEA-608
/// entry in the first. `wide_aspect_ratio` is set, as the program's captions have always
/// been announced; `easy_reader` is not.
///
/// One CEA-608 entry whichever fields carry CEA-608: "There shall be at most one CEA-608
/// datastream signaled. The CEA-608 data itself signals the individual CEA-608 caption
/// channels" (CTA-708-E §4.5, whose metadata A/65 §6.9.2 encodes: "Each iteration ... defines
/// one CEA-708 digital closed caption service or one 608 data stream"). Its `line21_field` is
/// 0 where field 1 is in it ("not expected to be used by receivers"), and its language "has
/// no meaning" (A/65 §6.9.2). Until 2026-12-08 a program sending CEA-608 on both fields
/// announced an entry per field.
pub fn caption_services(
    services: tb_captions::switch::Services,
    langs: &[tb_psip::text::Lang],
) -> Vec<tb_psip::descriptor::CaptionService> {
    use tb_psip::descriptor::{CaptionKind, CaptionService, ServiceNumber};
    let first = langs.first().copied().unwrap_or(tb_psip::text::Lang::ENG);
    let mut v = Vec::new();
    if services.field[0] || services.field[1] {
        v.push(CaptionService {
            lang: first,
            kind: CaptionKind::Line21 {
                field2: !services.field[0],
            },
            easy_reader: false,
            wide: true,
        });
    }
    for n in services.dtvcc_services() {
        if let Some(sn) = ServiceNumber::new(n) {
            v.push(CaptionService {
                lang: langs.get(usize::from(n) - 1).copied().unwrap_or(first),
                kind: CaptionKind::Digital(sn),
                easy_reader: false,
                wide: true,
            });
        }
    }
    v
}

/// Which text subtitle track of its live input a program captions (GUIDE "Captions"): the
/// first in `language`, or the `input_track`-th; with neither there, the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubtitlePick {
    /// The track's language, which is also the caption service's.
    pub language: [u8; 3],
    /// The input's text subtitle track by number, from 1 (`captions.input_track`).
    pub input_track: Option<u8>,
}

impl SubtitlePick {
    /// The track of `tracks` (the input's text subtitle tracks, in order, with their
    /// languages) to caption: its position in `tracks`, and whether it was the fallback (no
    /// track of that number or language: the first).
    pub fn choose(&self, tracks: &[Option<[u8; 3]>]) -> Option<(usize, bool)> {
        if tracks.is_empty() {
            return None;
        }
        Some(self.find(tracks).map_or((0, true), |k| (k, false)))
    }

    /// The track of `tracks` it names: the `input_track`-th, else the first in its language.
    fn find(&self, tracks: &[Option<[u8; 3]>]) -> Option<usize> {
        match self.input_track {
            Some(n) => tracks
                .get(usize::from(n).wrapping_sub(1))
                .map(|_| usize::from(n) - 1),
            None => tracks.iter().position(|l| *l == Some(self.language)),
        }
    }
}

/// The track each of a program's caption `services` takes of `tracks`, the live input's text
/// subtitle tracks in order (its subtitle files first, then those inside it), each with its
/// language (GUIDE "Captions"): its position in `tracks`, and whether it was the fallback.
/// A service takes the track it names ([`SubtitlePick::find`]). A program's only service
/// takes the first track when there is none of its number or language; with several, such a
/// service has none (two services would show one track under two languages).
pub fn resolve(
    services: &[SubtitlePick],
    tracks: &[Option<[u8; 3]>],
) -> Vec<Option<(usize, bool)>> {
    match services {
        [one] => vec![one.choose(tracks)],
        _ => services
            .iter()
            .map(|s| s.find(tracks).map(|k| (k, false)))
            .collect(),
    }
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

/// The least share of a rung's work that the next rung of a default ladder sheds, as a
/// fraction (SPEC §12.1): a fifth. A step is a switch a viewer sees (about a second), so a
/// rung that sheds less is not worth one.
pub const LADDER_MIN_SHED: (u64, u64) = (1, 5);

/// The default ladder of a program of `format` coded by `codec` (SPEC §12.1): from its own
/// format down, each next rung the format of the most work that
///
/// - is one of the candidates: the A/53 formats 1080i, 1080p, 720p and 480i, and, with
///   `with_1440` (`[overload] ladder_1440`), the 1440×1080 raster of the program's own class;
/// - `codec` may code on cable, is narrower than the rung above (as every ladder), and has no
///   shorter frame period than the program's own format (the hub's tick and the program's
///   captions stay as they are);
/// - sheds at least [`LADDER_MIN_SHED`] of the work of the rung above ([`Format::work`]).
pub fn default_ladder(format: Format, codec: CodecPlan, with_1440: bool) -> Vec<Format> {
    let mut candidates = vec![Format::F1080i, Format::F1080p, Format::F720p, Format::F480i];
    if with_1440 {
        candidates.extend(
            format
                .class()
                .rasters()
                .iter()
                .copied()
                .filter(|f| f.size().0 == 1440),
        );
    }
    let (n, d) = format.fps();
    candidates.retain(|f| {
        let (fnum, fden) = f.fps();
        f.legal_for(codec) && u64::from(fnum) * u64::from(d) <= u64::from(n) * u64::from(fden)
    });
    // (the most work first; of two of equal work, the wider)
    candidates.sort_by_key(|f| std::cmp::Reverse((f.work(), f.size().0)));
    let mut ladder = vec![format];
    let (num, den) = LADDER_MIN_SHED;
    for f in candidates {
        let last = ladder[ladder.len() - 1];
        if f.size().0 < last.size().0 && f.work() * den <= last.work() * (den - num) {
            ladder.push(f);
        }
    }
    ladder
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
    /// The share of the work the device got done that a decision sheds beyond the work that
    /// did not fit (`[tuning.overload] headroom_share`).
    pub headroom: f64,
}

impl ProgramPlan {
    /// The encoder follows the live input's raster (`raster = "input"` and a live input,
    /// SPEC §9.4.3).
    pub fn follows_raster(&self) -> bool {
        self.raster_source && self.live.is_some()
    }

    /// The encoder follows the live input's display aspect in its 480-line frames
    /// (`aspect = "input"` and a live input, SPEC §9.4.3).
    pub fn follows_aspect(&self) -> bool {
        self.aspect == AspectPlan::Input && self.live.is_some()
    }

    /// The live input's pictures decide something of the frame on air: its raster, its
    /// display aspect, or both.
    pub fn follows_input(&self) -> bool {
        self.follows_raster() || self.follows_aspect()
    }

    /// The program at `self`'s rung in the frame for a live input of shape `src`
    /// ([`Format::frame_for`]): the input's display aspect where the program follows it
    /// (else the program's own), and at that aspect the input's raster where the program
    /// follows it, the class allows it to the codec and it is no wider than the rung's
    /// ceiling ([`Format::ceiling`]: the coded width is the smaller of the rung's and the
    /// input's), else the class's own. `self` is a
    /// plan of the ladder (its class's raster, in the fixed aspect if the program has one).
    /// Without a shape, or when the program follows nothing, `self`.
    pub fn with_source(&self, src: Option<SourceShape>) -> ProgramPlan {
        let Some(src) = src.filter(|_| self.follows_input()) else {
            return self.clone();
        };
        let aspect = if self.follows_aspect() {
            src.aspect
        } else {
            self.format.aspect()
        };
        let size = self.follows_raster().then_some(src.size);
        let f = self.format.frame_for(self.codec, size, aspect);
        // A rung is a ceiling (SPEC §12.1): a frame wider than the rung is not coded there;
        // the rung's own raster then, in that display aspect (the 1440×1080 rung codes a
        // 1920×1080 input at 1440).
        let f = if f.size().0 > self.format.ceiling() {
            self.format.shaped(aspect).unwrap_or(self.format)
        } else {
            f
        };
        if f == self.format {
            self.clone()
        } else {
            self.at(f)
        }
    }

    /// The rasters other than its ladder's in whose class of the hub's pool this program has
    /// a slot of its own (SPEC §13.4): 720×480 for a 480i rung of a program that would follow its
    /// input's raster (the largest of the class and the one DVD-sourced inputs have), with
    /// an input or without one (a reload may give it one, SPEC §13.4). Other rasters take a
    /// flexible region of the pool; where none is free the switch is refused and the
    /// program keeps the frame it has (SPEC §9.4.3). Named by the raster
    /// ([`Format::plain`]): a 16:9 session at 720×480 takes the same room.
    pub fn reserved_rasters(&self) -> Vec<Format> {
        if !self.raster_source || self.codec != CodecPlan::Mpeg2 {
            return Vec::new();
        }
        self.ladder
            .iter()
            .filter(|f| f.plain() == Format::F480i)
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
            // MPEG-2: the level's Rx, MBn and EBn of the stream's vbv_buffer_size and
            // bit_rate (H.222.0 §2.4.2.3), which the mux keeps
            None => tb_mux::VideoConfig {
                pid,
                rx_bps: self.format.rx_bps(),
                rate_bps,
                buffer_delay: self.buffer_delay(),
                es_priority_on_key: false,
                codec: tb_mux::VideoCodec::Mpeg2,
                mb: Some(
                    tb_mux::VideoTstd::mpeg2(self.format.mux_level(), self.vbv_bits, self.max_bps)
                        .mb,
                ),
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
            before_last: None,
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
    pub id: crate::ids::CarrierId,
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
    /// The carrier's rate: its RF module's payload less the margin, or as tuned.
    pub rate: TsRate,
    /// How its rate is spent, line by line.
    pub budget: Vec<BudgetLine>,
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
    /// Local address: the multicast interface, or the unicast source address.
    pub address: Ipv4Addr,
    /// Multicast TTL.
    pub ttl: u32,
    /// The modulator port this interface reaches (`modulator_port`; GIGE1 takes slots 1-8,
    /// GIGE2 slots 9-16), if it names one.
    pub modulator_port: Option<u8>,
}

/// Output settings.
#[derive(Debug, Clone, PartialEq)]
pub struct OutputPlan {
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
    /// A start's preamble, ms: each carrier's first packets are its tables and PCR alone for
    /// this long, then its audio starts (SPEC §5.6; a carrier a reload adds too).
    pub preamble_ms: u64,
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
    /// RTMP: one publisher at a time on `app`/`key`, on the server's one RTMP listener.
    Rtmp {
        /// The input's id.
        id: String,
        /// The RTMP listener it is served on (`[listen] rtmp`, every RTMP input's).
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
    /// MPEG-TS over SRT: one caller at a time with the input's id as its stream id, on the
    /// server's one SRT listener.
    Srt {
        /// The input's id.
        id: String,
        /// The SRT listener it is served on (`[listen] srt`, every SRT input's).
        bind: std::net::SocketAddr,
        /// The passphrase callers must use (AES-128), if any.
        passphrase: Option<SrtPassphrase>,
        /// The receive latency (`[input] srt_buffer_ms`, every SRT input's: the listener's).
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
        /// Film mode (`speed`): the playlist's clock at this speed, if it is a VOD playlist
        /// (`crate::speed`; a live playlist is refused when it is read).
        speed: Option<crate::speed::Speed>,
    },
    /// A file, looped (for tests and standby).
    File {
        /// The input's id.
        id: String,
        /// The file.
        path: PathBuf,
        /// Its subtitle files (`subtitles`): the input's first text subtitle tracks, before
        /// those inside the file (GUIDE §5 "Files"). Read by the captioner of a program that
        /// has the input live (`ProgramPlan::subtitle_files`), not by the input's reader.
        subtitles: Vec<SubtitleFile>,
        /// Film mode (`speed`): the file's clock at this speed (`crate::speed`).
        speed: Option<crate::speed::Speed>,
    },
}

/// A subtitle file of a file input (`[[input.file]] subtitles`, GUIDE §5 "Files"): a text
/// subtitle track of that input. Its times are the input's own: it lines up with the input
/// because it is a file of the same media.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleFile {
    /// SubRip, WebVTT or ASS/SSA text, or SCC or MCC caption bytes (told by the content).
    pub path: PathBuf,
    /// Its language (ISO 639-2), by which a program's caption service takes it.
    pub language: Option<[u8; 3]>,
    /// Its input's speed (film mode): its times are scaled as the input's are.
    pub speed: Option<crate::speed::Speed>,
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

    /// The plan as its reader needs it: a file input's subtitle files are read by the
    /// captioners of the programs that have it live, so a change of them leaves the reader
    /// running (`crate::inputs`).
    pub fn for_reader(&self) -> InputPlan {
        match self {
            InputPlan::File {
                id, path, speed, ..
            } => InputPlan::File {
                id: id.clone(),
                path: path.clone(),
                subtitles: Vec::new(),
                speed: *speed,
            },
            other => other.clone(),
        }
    }

    /// Film mode: the input's speed, if it has one.
    pub fn speed(&self) -> Option<crate::speed::Speed> {
        match self {
            InputPlan::Hls { speed, .. } | InputPlan::File { speed, .. } => *speed,
            _ => None,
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

/// Where the lineup is kept and what the host allows it (SPEC §13.5.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineupPlan {
    /// The lineup file (`[lineup] file`): `None`, the single-file mode.
    pub file: Option<PathBuf>,
    /// The seed it is made from when it does not exist (`[lineup] seed`).
    pub seed: Option<PathBuf>,
    /// The directories the lineup file's paths may name (`[lineup] file_dirs`).
    pub file_dirs: Vec<PathBuf>,
    /// The one RTMP listener every RTMP input is served on (`[listen] rtmp`).
    pub rtmp: std::net::SocketAddr,
    /// The one SRT listener every SRT input is served on (`[listen] srt`).
    pub srt: std::net::SocketAddr,
    /// The UDP ports a UDP input may listen on, one input each (`[listen] udp_ports`;
    /// `None`: any).
    pub udp_ports: Option<Vec<u16>>,
}

/// `[listen] rtmp`'s default: RTMP's port on every address.
pub const DEFAULT_RTMP_LISTEN: &str = "0.0.0.0:1935";
/// `[listen] srt`'s default.
pub const DEFAULT_SRT_LISTEN: &str = "0.0.0.0:9000";

impl Default for LineupPlan {
    fn default() -> Self {
        LineupPlan {
            file: None,
            seed: None,
            file_dirs: Vec::new(),
            rtmp: std::net::SocketAddr::from(([0, 0, 0, 0], 1935)),
            srt: std::net::SocketAddr::from(([0, 0, 0, 0], 9000)),
            udp_ports: None,
        }
    }
}

/// The whole validated configuration: immutable once loaded, and comparable, so two plans
/// can be diffed.
#[derive(Debug, Clone, PartialEq)]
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
    /// The form of the motion kernels.
    pub motion_sums: MotionSums,
    /// A start that finds no timing of the kernels kept for its card, driver, kernels and
    /// formats times them before the carriers begin (always, in a plan the loader makes).
    pub time_kernels_at_start: bool,
    /// The extents of the encoder's memory.
    pub extents: ExtentPlan,
    /// Where live inputs' video is decoded.
    pub decode: DecodePlan,
    /// Pictures decoded on the card stay there (`None`: all come through host memory).
    pub card: Option<CardPlan>,
    /// Inputs a decoder worker serves (`[video] inputs_per_worker`; 1: a worker for each).
    pub inputs_per_worker: u8,
    /// Decoder workers kept ready ahead of the inputs that will need them (`[tuning.decode]
    /// ready_workers`; 0: none). Not with `inputs_per_worker` above 1, where a decoder joins
    /// a worker that runs.
    pub ready_workers: u8,
    /// Cores the machine keeps idle: inputs move to software decoding only while more are
    /// idle (`[tuning.decode] spare_cpu_cores`; not given: a quarter of the machine's, two at
    /// least).
    pub spare_cpu_cores: f64,
    /// A live input's session is locked to the output's ticks (`[input] clock =
    /// "lock"`) instead of following the producer's clock by an estimate (`"follow"`, the
    /// default): `tb_timeline::MapperConfig::lock`.
    pub input_clock_locked: bool,
    /// Control API address.
    pub control: Option<std::net::SocketAddr>,
    /// The control API's token file (`[control] token_file`, else `totalblonder/api-token` in
    /// the user's configuration directory, SPEC §13.1; `crate::token`): read at start, or made
    /// there. `None`: none given and no directory to put one in, and the server does not
    /// start.
    pub token_file: Option<PathBuf>,
    /// The web UI's files, served under `/ui/` on the control API (`[control] ui_dir`, else
    /// the build's `TB_UI_DIR`; SPEC §13.8); `None`: `/ui/` answers 404.
    pub ui_dir: Option<PathBuf>,
    /// Viewing (`[tuner]`, SPEC §13.6), always on.
    pub tuner: TunerPlan,
    /// The state file: table versions and the source ids given out (`[state] file`, by
    /// default in the state directory); `None`: nothing is kept across restarts.
    pub state: Option<PathBuf>,
    /// The modulator's supervisor, if configured.
    pub device: Option<DevicePlan>,
    /// Why the modulator is on in the host file (`modulator.enabled`) and not supervised: the
    /// lineup has no `[modulator_plan]` yet (a new install; the Modulator page makes one).
    pub device_waiting: Option<String>,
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
    /// The experiment, if the server was started with one (`--experiment FILE`,
    /// [`load_experiment`]; GUIDE §13; not for production). Never from the configuration.
    pub experiment: Option<ExperimentPlan>,
    /// Where the lineup is kept and what the host allows it (`[lineup]`, `[listen]`, SPEC
    /// §13.5.1): no thread takes it, a reload copies it.
    pub lineup: LineupPlan,
    /// What loads but has no effect, or works otherwise than the file may suggest, each with
    /// the key named: printed by `--check`, logged at start.
    pub warnings: Vec<String>,
    /// Every value the file did not give: the defaults taken and the values derived.
    pub notes: Vec<Note>,
}

/// Viewing, the virtual tuner (`[tuner]`, SPEC §13.6): each program of the carriers served to
/// a browser as it goes out on the cable, with the player's files, as routes of the control
/// API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunerPlan {
    /// The most streams served at once; one more is refused with 503 (`max_viewers`).
    pub max_viewers: u16,
    /// Each stream's ring, in packets: what a viewer may fall behind by before its packets
    /// are dropped (`ring_packets`).
    pub ring_packets: u32,
    /// The player's files (`player_dir`, else the build's `TB_PLAYER_DIR`); `None`: the
    /// page answers 404.
    pub player_dir: Option<PathBuf>,
}

/// How the new stream of a video switch starts (the experiment's `switch_gap`).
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

/// an experiment (GUIDE §13): how video switches are made, and switches on a schedule, for an
/// investigation on the plant. Not for production; `None` in [`Plant::experiment`] unless the
/// table is in the file.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ExperimentPlan {
    /// The services it applies to (at least one: an empty list is refused, so the table cannot
    /// apply to every service unnoticed).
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
    /// A pause's hole is filled with repeats (`video_pause_fill = "repeats"`, the default,
    /// as in production).
    pub pause_fill: bool,
    /// The key frame after a pause is asked for this long after its end, ticks (`None`: one
    /// frame period).
    pub pause_key: Option<u64>,
    /// MPEG-2: a switch's new stream enters this long before the old stream's last DTS,
    /// with no fill (`switch_overlap_ms`), ticks.
    pub overlap: Option<u64>,
    /// The order of a start's streams (`start_order`, `start_lead_ms`, ticks): for the
    /// whole plant, read at its start (and for a carrier or program a reload adds), not by a
    /// reload of a running carrier.
    pub start_order: Option<tb_mux::StartOrder>,
}

impl ExperimentPlan {
    /// Whether it applies to `service`.
    pub fn applies(&self, service: &str) -> bool {
        self.services.iter().any(|s| s == service)
    }

    /// Whether the mux keeps the program's video PID from running dry (production: always).
    /// Off when a setting asks for the hole for comparison: `switch_fill = "none"`,
    /// `video_pause_fill = "none"` or `switch_overlap_ms` (which must show what the box does
    /// with the overlap alone).
    pub fn dry_guard(&self) -> bool {
        self.fill_repeats && self.pause_fill && self.overlap.is_none()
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
        if f.services.is_empty() {
            return Err(rule(
                "experiment: services must name the services it applies to",
            ));
        }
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
                None | Some("repeats") => true,
                Some("none") => false,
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
            pause_fill: match f.video_pause_fill.as_deref() {
                None | Some("repeats") => true,
                Some("none") => false,
                Some(x) => {
                    return Err(rule(format!(
                        "experiment: video_pause_fill {x:?}: repeats or none"
                    )));
                }
            },
            pause_key: match f.video_pause_key_ms {
                None => None,
                Some(ms) if ms <= 2000 => Some(ms * 27_000),
                Some(_) => return Err(rule("experiment: video_pause_key_ms at most 2000")),
            },
            overlap: match f.switch_overlap_ms {
                None => None,
                Some(ms) if ms <= 1000 => Some(ms * 27_000),
                Some(_) => return Err(rule("experiment: switch_overlap_ms at most 1000")),
            },
            start_order: {
                let lead = match f.start_lead_ms {
                    Some(ms) if ms > 3000 => {
                        return Err(rule("experiment: start_lead_ms at most 3000"));
                    }
                    ms => ms.unwrap_or(0) * 27_000,
                };
                match (f.start_order.as_deref(), f.start_lead_ms) {
                    (None, None) => None,
                    (None | Some("video_first"), _) => {
                        Some(tb_mux::StartOrder::VideoFirst { lead })
                    }
                    (Some("audio_first"), _) => Some(tb_mux::StartOrder::AudioFirst { lead }),
                    (Some(_), _) => {
                        return Err(rule(
                            "experiment: start_order is \"video_first\" or \"audio_first\"",
                        ));
                    }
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

/// The modulator's supervisor settings (SPEC §10, `[modulator]`).
#[derive(Debug, Clone, PartialEq)]
pub struct DevicePlan {
    /// `http://10.42.0.184`.
    pub base_url: String,
    /// Where the credentials are read from at start (never from this file).
    pub credentials_file: PathBuf,
    /// Supervisor settings.
    pub supervisor: tb_eqam::supervisor::SupervisorConfig,
    /// The program-table patch (SPEC §10.4, `[modulator.program_table]`): kept in the running
    /// `mux_sync` or not, and how often it is checked. It does not depend on the
    /// supervisor's mode.
    pub table_patch: tb_eqam::table_patch::PatchConfig,
    /// What the box should hold: the RF plan and one stream per carrier.
    pub desired: tb_eqam::plan::DesiredState,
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
pub(crate) fn stream_info_programs(
    lineup: &Carrier,
) -> Vec<tb_eqam::pages::streaminfo::DetectedProgram> {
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

/// Makes what the modulator's supervisor expects of carrier `cid`'s slot on Stream Info
/// follow the carrier's lineup as it is now (a program whose audio follows its input changes
/// its tracks without a reload: `Reloader::follow_audio`, `reload::carry_follow`). Until
/// 2026-12-08 the expectation stayed as the plan was loaded, and a following program that
/// took a second track raised "programs differ" on its slot for good (the nixark walkthrough).
pub(crate) fn follow_device_programs(plant: &mut Plant, cid: crate::ids::CarrierId) {
    let Some(c) = plant.carriers.iter().find(|c| c.id == cid) else {
        return;
    };
    let Ok(slot) = tb_eqam::types::Slot::new(cid.get()) else {
        return;
    };
    let now = stream_info_programs(&c.lineup);
    if let Some(d) = plant.device.as_mut()
        && let Some(p) = d.desired.programs.get_mut(&slot)
    {
        *p = now;
    }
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
        s.aspect = Some(self.format.aspect());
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

#[cfg(test)]
pub(crate) mod tests;
