//! What a video session is: the picture format, the rate, the coding choices, and the cable
//! rules each is checked against.
//!
//! The rules are those of SCTE 128-1 2020 (AVC constraints for cable) and SCTE 128-2 (its
//! transport part), as digested in `docs/notes/standards-digest.md` §4.6 and §5.2. A session
//! that breaks one is refused here, before a worker is asked to open it.

use crate::wire::WireError;

/// The rate cap of a session (SPEC §8.1 `RateCap`): the most bits per second the mux delivers
/// and the size of the buffer between encoder and decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RateCap {
    /// Largest delivery rate, bit/s (x264's `vbv_max_bitrate`).
    pub max_bps: u64,
    /// Buffer size, bits (x264's `vbv_buffer_size`): `max_bps × D`.
    pub vbv_bits: u64,
}

impl RateCap {
    /// The buffer delay of every program (SPEC §8.2): 0.5 s.
    pub const DELAY_MS: u64 = 500;

    /// A cap with the standard buffer delay `D` = 0.5 s: `vbv_bits = max_bps / 2`.
    pub fn with_standard_delay(max_bps: u64) -> Self {
        Self {
            max_bps,
            vbv_bits: max_bps * Self::DELAY_MS / 1000,
        }
    }

    /// The rate in x264's unit, kbit/s (1000 bit/s), rounded down: the encoder is held to at
    /// most the cap.
    pub fn x264_kbps(&self) -> u32 {
        u32::try_from(self.max_bps / 1000).unwrap_or(u32::MAX)
    }

    /// The buffer in x264's unit, kbit (1000 bits), rounded down.
    pub fn x264_kbit(&self) -> u32 {
        u32::try_from(self.vbv_bits / 1000).unwrap_or(u32::MAX)
    }
}

/// Lowest cap a session takes, bit/s.
pub const MIN_RATE_BPS: u64 = 64_000;

/// The output frame rates of SCTE 128-1 Tables 9A to 9C (`frame_rate` codes 1, 2, 4, 5, 7, 8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FrameRate {
    /// 24000/1001 (code 1).
    Fps23_976,
    /// 24 (code 2).
    Fps24,
    /// 30000/1001 (code 4).
    Fps29_97,
    /// 30 (code 5).
    Fps30,
    /// 60000/1001 (code 7).
    Fps59_94,
    /// 60 (code 8).
    Fps60,
}

impl FrameRate {
    /// Every rate, in code order.
    pub const ALL: [Self; 6] = [
        Self::Fps23_976,
        Self::Fps24,
        Self::Fps29_97,
        Self::Fps30,
        Self::Fps59_94,
        Self::Fps60,
    ];

    /// Frames per second as numerator and denominator.
    pub fn rational(self) -> (u32, u32) {
        match self {
            Self::Fps23_976 => (24_000, 1001),
            Self::Fps24 => (24, 1),
            Self::Fps29_97 => (30_000, 1001),
            Self::Fps30 => (30, 1),
            Self::Fps59_94 => (60_000, 1001),
            Self::Fps60 => (60, 1),
        }
    }

    /// The legend's code of SCTE 128-1 Tables 9A to 9C.
    pub fn code(self) -> u8 {
        match self {
            Self::Fps23_976 => 1,
            Self::Fps24 => 2,
            Self::Fps29_97 => 4,
            Self::Fps30 => 5,
            Self::Fps59_94 => 7,
            Self::Fps60 => 8,
        }
    }

    /// The rate of a code.
    pub fn from_code(code: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.code() == code)
    }

    /// The rate of a rational, if it is one of these.
    pub fn from_rational(num: u32, den: u32) -> Option<Self> {
        Self::ALL.into_iter().find(|r| {
            let (n, d) = r.rational();
            u64::from(n) * u64::from(den) == u64::from(num) * u64::from(d)
        })
    }

    /// The frame period in 90 kHz ticks, as a fraction (`90000 · den / num`).
    pub fn period_90k(self) -> (u64, u64) {
        let (n, d) = self.rational();
        (90_000 * u64::from(d), u64::from(n))
    }

    /// Frames in `ms` milliseconds, rounded up.
    pub fn frames_in_ms(self, ms: u64) -> u64 {
        let (n, d) = self.rational();
        (ms * u64::from(n)).div_ceil(1000 * u64::from(d))
    }
}

/// Progressive or interlaced, and which field comes first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scan {
    /// Progressive frames (`pic_struct` 0).
    Progressive,
    /// Interlaced frames coded as MBAFF frames, top field first (`pic_struct` 3).
    InterlacedTff,
    /// Interlaced frames coded as MBAFF frames, bottom field first (`pic_struct` 4).
    InterlacedBff,
}

impl Scan {
    /// Whether the frames are interlaced.
    pub fn interlaced(self) -> bool {
        self != Self::Progressive
    }
}

/// How a coded frame is displayed: its `pic_struct` in the picture timing SEI (H.264 Table
/// D-1, p.356). An ordinary picture is shown for one frame period; in film mode
/// ([`SessionParams::film`]) a picture may be shown longer, and the decoder repeats it (the
/// 3:2 pull-down of 24 Hz film on a 29.97 Hz channel is done by the receiver, SPEC §7.6).
/// Every picture is a frame (`field_pic_flag` 0): x264 codes no field pictures, and SCTE
/// 128-1 §7.2.1.3 allows no unpaired fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PicStruct {
    /// A progressive frame, one frame period (`pic_struct` 0).
    Frame,
    /// Top field, then bottom field (3).
    TopBottom,
    /// Bottom field, then top field (4).
    BottomTop,
    /// Top, bottom, top again: three fields (5).
    TopBottomTop,
    /// Bottom, top, bottom again: three fields (6).
    BottomTopBottom,
    /// A progressive frame shown for two frame periods (7, frame doubling).
    Double,
    /// A progressive frame shown for three frame periods (8, frame tripling).
    Triple,
}

impl PicStruct {
    /// Every value, in `pic_struct` order.
    pub const ALL: [Self; 7] = [
        Self::Frame,
        Self::TopBottom,
        Self::BottomTop,
        Self::TopBottomTop,
        Self::BottomTopBottom,
        Self::Double,
        Self::Triple,
    ];

    /// `pic_struct` (H.264 Table D-1).
    pub fn code(self) -> u8 {
        match self {
            Self::Frame => 0,
            Self::TopBottom => 3,
            Self::BottomTop => 4,
            Self::TopBottomTop => 5,
            Self::BottomTopBottom => 6,
            Self::Double => 7,
            Self::Triple => 8,
        }
    }

    /// The value of a `pic_struct` that a frame can have (not 1 and 2, which are fields).
    pub fn from_code(c: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.code() == c)
    }

    /// The ordinary picture of a scan: one frame period, in the scan's field order.
    pub fn ordinary(scan: Scan) -> Self {
        match scan {
            Scan::Progressive => Self::Frame,
            Scan::InterlacedTff => Self::TopBottom,
            Scan::InterlacedBff => Self::BottomTop,
        }
    }

    /// A picture of `units` display units (fields when `interlaced`, else frame periods)
    /// whose first field is the top field (`top_first`, interlaced only). `None` for a
    /// duration no frame can signal: two or three fields; one, two or three frame periods.
    pub fn of_units(interlaced: bool, units: u8, top_first: bool) -> Option<Self> {
        Some(match (interlaced, units, top_first) {
            (true, 2, true) => Self::TopBottom,
            (true, 2, false) => Self::BottomTop,
            (true, 3, true) => Self::TopBottomTop,
            (true, 3, false) => Self::BottomTopBottom,
            (false, 1, _) => Self::Frame,
            (false, 2, _) => Self::Double,
            (false, 3, _) => Self::Triple,
            _ => return None,
        })
    }

    /// Whether it shows fields of an interlaced frame (3 to 6).
    pub fn interlaced(self) -> bool {
        matches!(
            self,
            Self::TopBottom | Self::BottomTop | Self::TopBottomTop | Self::BottomTopBottom
        )
    }

    /// Display units: fields for an interlaced picture (2 or 3), frame periods for a
    /// progressive one (1, 2 or 3).
    pub fn units(self) -> u8 {
        match self {
            Self::Frame => 1,
            Self::TopBottom | Self::BottomTop | Self::Double => 2,
            Self::TopBottomTop | Self::BottomTopBottom | Self::Triple => 3,
        }
    }

    /// Its display time in half frame periods: `DeltaTfiDivisor` of H.264 Table E-6 (p.444),
    /// the clock ticks it is shown for when `time_scale` counts two ticks per frame period
    /// (SCTE 128-1 Table 11).
    pub fn half_periods(self) -> u8 {
        match self {
            Self::Frame | Self::TopBottom | Self::BottomTop => 2,
            Self::TopBottomTop | Self::BottomTopBottom => 3,
            Self::Double => 4,
            Self::Triple => 6,
        }
    }

    /// Interlaced: whether the first field shown is the bottom field.
    pub fn bottom_first(self) -> bool {
        matches!(self, Self::BottomTop | Self::BottomTopBottom)
    }

    /// Interlaced: whether the last field shown is the bottom field (`lastFieldBottom` after
    /// it, H.264 §D.2.3).
    pub fn ends_bottom(self) -> bool {
        matches!(self, Self::TopBottom | Self::BottomTopBottom)
    }
}

/// The display aspect ratio of a format that has two (720 and 704 × 480).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DisplayAspect {
    /// 4:3.
    FourByThree,
    /// 16:9.
    SixteenByNine,
}

/// `colour_primaries`, `transfer_characteristics`, `matrix_coefficients` of the VUI (H.264
/// Tables E-3 to E-5). The values this checks are the same numbers as H.262 Tables 6-7 to
/// 6-9, and the default is the one the MPEG-2 path uses (`tb_m2v_syntax::profile::Color`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Color {
    /// `colour_primaries`.
    pub primaries: u8,
    /// `transfer_characteristics`.
    pub transfer: u8,
    /// `matrix_coefficients`.
    pub matrix: u8,
}

impl Color {
    /// ITU-R BT.709 (1, 1, 1).
    pub const BT709: Self = Self {
        primaries: 1,
        transfer: 1,
        matrix: 1,
    };
    /// SMPTE ST 170 (6, 6, 6).
    pub const SMPTE170M: Self = Self {
        primaries: 6,
        transfer: 6,
        matrix: 6,
    };

    /// The preferred description of SCTE 128-1 §7.2.1.2 (p.12): BT.709 for the 1080 and 720
    /// line formats, SMPTE ST 170 for 480. The same rule as the MPEG-2 path: BT.709 above 576
    /// lines.
    pub fn for_height(height: u32) -> Self {
        if height > 576 {
            Self::BT709
        } else {
            Self::SMPTE170M
        }
    }

    /// Each field is a defined value that says something (not 0, 2 "unspecified" or 3
    /// reserved): primaries 1, 4 to 7; transfer 1, 4 to 8; matrix 1, 4 to 7.
    pub fn defined(self) -> bool {
        matches!(self.primaries, 1 | 4..=7)
            && matches!(self.transfer, 1 | 4..=8)
            && matches!(self.matrix, 1 | 4..=7)
    }
}

/// x264's speed presets that the worker offers (the slower ones do not keep up with live
/// video on a few cores).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Preset {
    /// `ultrafast`.
    Ultrafast,
    /// `superfast`.
    Superfast,
    /// `veryfast`.
    Veryfast,
    /// `faster`.
    Faster,
    /// `fast`.
    Fast,
    /// `medium`.
    Medium,
}

impl Preset {
    /// Every preset, fastest first.
    pub const ALL: [Self; 6] = [
        Self::Ultrafast,
        Self::Superfast,
        Self::Veryfast,
        Self::Faster,
        Self::Fast,
        Self::Medium,
    ];

    /// x264's name for it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Ultrafast => "ultrafast",
            Self::Superfast => "superfast",
            Self::Veryfast => "veryfast",
            Self::Faster => "faster",
            Self::Fast => "fast",
            Self::Medium => "medium",
        }
    }
}

/// Which encoder a worker runs for a session.
///
/// Only [`Backend::X264`] exists now. A hardware encoder (NVENC, VA-API) is a later member:
/// see the crate documentation of `tb-encworker` for what it would add.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Backend {
    /// libx264 on the CPU.
    X264,
}

/// The H.264 level of a format (SCTE 128-1 §7.2: 3.0, 4.0 or 4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Level {
    /// `level_idc` 30.
    L3_0,
    /// `level_idc` 40.
    L4_0,
    /// `level_idc` 42.
    L4_2,
}

impl Level {
    /// `level_idc`.
    pub fn idc(self) -> u8 {
        match self {
            Self::L3_0 => 30,
            Self::L4_0 => 40,
            Self::L4_2 => 42,
        }
    }

    /// Most bits per second (SCTE 128-1 Table 10, p.15: 15 Mbit/s at 3.0, 30 at 4.0 and at
    /// 4.2, which SCTE caps at the 4.0 rate; H.264 Table A-1 MaxBR × cpbBrNalFactor 1500).
    pub fn max_bps(self) -> u64 {
        match self {
            Self::L3_0 => 15_000_000,
            Self::L4_0 | Self::L4_2 => 30_000_000,
        }
    }

    /// Largest buffer, bits (SCTE 128-1 Table 10 MaxCPB: 15 Mbit at 3.0, 37.5 at 4.0 and 4.2).
    pub fn max_cpb_bits(self) -> u64 {
        match self {
            Self::L3_0 => 15_000_000,
            Self::L4_0 | Self::L4_2 => 37_500_000,
        }
    }
}

/// One row of SCTE 128-1 Tables 9A to 9C (p.13-14).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    /// Width in samples.
    pub width: u32,
    /// Height in lines (1080, coded as 1088).
    pub height: u32,
    /// The level the table puts it in.
    pub level: Level,
    /// `MaxFrameBuffers`: `num_ref_frames` at most and `max_dec_frame_buffering` exactly.
    pub max_frame_buffers: u8,
    /// Progressive frame-rate codes allowed.
    progressive: &'static [u8],
    /// Interlaced frame-rate codes allowed.
    interlaced: &'static [u8],
    /// `aspect_ratio_idc` for 4:3 display, if allowed.
    aspect_4_3: Option<u8>,
    /// `aspect_ratio_idc` for 16:9 display, if allowed.
    aspect_16_9: Option<u8>,
}

#[allow(
    clippy::too_many_arguments,
    reason = "one argument per column of the table"
)]
const fn row(
    width: u32,
    height: u32,
    level: Level,
    max_frame_buffers: u8,
    progressive: &'static [u8],
    interlaced: &'static [u8],
    aspect_4_3: Option<u8>,
    aspect_16_9: Option<u8>,
) -> Format {
    Format {
        width,
        height,
        level,
        max_frame_buffers,
        progressive,
        interlaced,
        aspect_4_3,
        aspect_16_9,
    }
}

/// SCTE 128-1 Tables 9A (Level 3.0), 9B (4.0) and 9C (4.2). `aspect_ratio_idc`: 1 = 1:1,
/// 3 = 10:11, 5 = 40:33, 7 = 20:11, 14 = 4:3. (Table 9B's row "704, 3, 16:9" is read as the
/// 4:3 row it is everywhere else: idc 3 is 10:11, which is 4:3 at 704 × 480.)
pub const FORMATS: [Format; 14] = [
    row(
        720,
        480,
        Level::L3_0,
        6,
        &[1, 2, 4, 5],
        &[4, 5],
        Some(3),
        Some(5),
    ),
    row(
        704,
        480,
        Level::L3_0,
        6,
        &[1, 2, 4, 5],
        &[4, 5],
        Some(3),
        Some(5),
    ),
    row(
        640,
        480,
        Level::L3_0,
        6,
        &[1, 2, 4, 5],
        &[4, 5],
        Some(1),
        None,
    ),
    row(544, 480, Level::L3_0, 6, &[1, 4], &[4], Some(5), None),
    row(528, 480, Level::L3_0, 6, &[1, 4], &[4], Some(5), None),
    row(352, 480, Level::L3_0, 6, &[1, 4], &[4], Some(7), None),
    row(
        1920,
        1080,
        Level::L4_0,
        4,
        &[1, 2, 4, 5],
        &[4, 5],
        None,
        Some(1),
    ),
    row(
        1440,
        1080,
        Level::L4_0,
        4,
        &[1, 2, 4, 5],
        &[4, 5],
        None,
        Some(14),
    ),
    row(
        1280,
        720,
        Level::L4_0,
        9,
        &[1, 2, 4, 5, 7, 8],
        &[],
        None,
        Some(1),
    ),
    row(720, 480, Level::L4_0, 9, &[7, 8], &[], Some(3), Some(5)),
    row(704, 480, Level::L4_0, 9, &[7, 8], &[], Some(3), Some(5)),
    row(640, 480, Level::L4_0, 9, &[7, 8], &[], Some(1), None),
    row(1920, 1080, Level::L4_2, 4, &[7, 8], &[], None, Some(1)),
    row(1440, 1080, Level::L4_2, 4, &[7, 8], &[], None, Some(14)),
];

impl Format {
    /// The row for a size, rate and scan: the lowest level that has it (SCTE 128-1 §7.2 and
    /// the brief's "Level 4.0, 4.2 for 1080p60, or lower where the format allows").
    pub fn lookup(width: u32, height: u32, rate: FrameRate, scan: Scan) -> Option<Self> {
        FORMATS.into_iter().find(|f| {
            f.width == width
                && f.height == height
                && if scan.interlaced() {
                    f.interlaced.contains(&rate.code())
                } else {
                    f.progressive.contains(&rate.code())
                }
        })
    }

    /// `aspect_ratio_idc` for a display aspect (`None`: the format's default, 4:3 where it
    /// has a choice, as the MPEG-2 path does for 720 and 704 × 480).
    pub fn aspect_ratio_idc(&self, aspect: Option<DisplayAspect>) -> Option<u8> {
        match aspect {
            None => self.aspect_4_3.or(self.aspect_16_9),
            Some(DisplayAspect::FourByThree) => self.aspect_4_3,
            Some(DisplayAspect::SixteenByNine) => self.aspect_16_9,
        }
    }
}

/// The sample aspect ratio of an `aspect_ratio_idc` (H.264 Table E-1).
pub fn sar_of_idc(idc: u8) -> Option<(u16, u16)> {
    Some(match idc {
        1 => (1, 1),
        3 => (10, 11),
        5 => (40, 33),
        7 => (20, 11),
        14 => (4, 3),
        _ => return None,
    })
}

/// Longest encoder latency a session may report, in milliseconds of frames: the server
/// presents a picture about 1.1 s after it submits it, and the encoder's share is bounded
/// well inside that. A session may ask for less ([`SessionParams::max_latency_ms`]).
pub const MAX_LATENCY_MS: u64 = 600;

/// The shortest latency bound a session may ask for: x264 needs its B pictures and a frame
/// of lookahead.
pub const MIN_LATENCY_MS: u64 = 100;

/// The most threads one session's encoder may use.
pub const MAX_THREADS: u8 = 16;

/// One program's video encoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionParams {
    /// Which encoder.
    pub backend: Backend,
    /// Width in samples.
    pub width: u32,
    /// Height in lines (1080 for the 1088 coded lines).
    pub height: u32,
    /// Output frame rate.
    pub rate: FrameRate,
    /// Progressive or interlaced, and field order.
    pub scan: Scan,
    /// Display aspect, for the formats that have two (`None`: 4:3 there).
    pub aspect: Option<DisplayAspect>,
    /// The color description (`None`: by the height, [`Color::for_height`]).
    pub color: Option<Color>,
    /// x264's speed preset.
    pub preset: Preset,
    /// Encoder threads (frame threads), 1 to [`MAX_THREADS`].
    pub threads: u8,
    /// Frames from one IDR picture to the next (N). Default: half a second.
    pub idr_interval: u16,
    /// Where the IDR pictures fall on the grid: at index `i` (from the program's first
    /// picture) with `(i + idr_phase) % N == 0`, and at the first. Programs of one carrier
    /// with different phases do not code their IDR pictures together (SPEC §8.4). Below N;
    /// default 0.
    pub idr_phase: u16,
    /// The cap the session starts with.
    pub cap: RateCap,
    /// The largest cap the session will ever be given ([`SessionParams::check_cap`] refuses
    /// more). It sizes the output ring.
    pub ceiling: RateCap,
    /// x264's constant rate factor under the cap (capped VBR: easy pictures take fewer bits
    /// than the cap allows). 1 to 51.
    pub crf: u8,
    /// Signal the NAL HRD (`nal_hrd_parameters`, buffering-period SEI) at the starting cap.
    /// x264 cannot change the buffer of a stream that signals one, so a session with this on
    /// has a fixed rate: `set_rate` is refused.
    pub hrd: bool,
    /// The most the encoder may hold pictures back, in milliseconds of frames
    /// ([`MIN_LATENCY_MS`] to [`MAX_LATENCY_MS`]): the caller's budget for the encoder's
    /// delay. The worker cuts its lookahead to fit, and the parent kills a worker whose
    /// access units come later than this. In film mode the pictures counted are the longest
    /// a picture can be ([`SessionParams::longest`]).
    pub max_latency_ms: u64,
    /// Film mode (SPEC §7.6): a picture may be shown for longer than a frame period, as its
    /// [`PicStruct`] says: three fields of an interlaced session (5 and 6, the 3:2 pull-down),
    /// two or three frame periods of a progressive one (7 and 8, which need
    /// `fixed_frame_rate_flag` 1, H.264 Table D-1). Off: every picture is
    /// [`PicStruct::ordinary`].
    pub film: bool,
}

/// Why a session's parameters are refused. Each names the rule.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParamError {
    /// Not a row of SCTE 128-1 Tables 9A to 9C.
    #[error(
        "{width}x{height} at frame-rate code {code} {scan:?} is not a format of SCTE 128-1 \
         Tables 9A-9C (p.13-14)"
    )]
    Format {
        /// Width.
        width: u32,
        /// Height.
        height: u32,
        /// Frame-rate code.
        code: u8,
        /// Scan.
        scan: Scan,
    },
    /// The format has no such display aspect.
    #[error("{width}x{height} has no {aspect:?} display aspect in SCTE 128-1 Tables 9A-9C")]
    Aspect {
        /// Width.
        width: u32,
        /// Height.
        height: u32,
        /// Asked for.
        aspect: DisplayAspect,
    },
    /// A color description that says nothing explicit.
    #[error(
        "color description {0:?}: each field must be a defined value (H.264 Tables E-3 to E-5)"
    )]
    Color(Color),
    /// Threads outside 1 to [`MAX_THREADS`].
    #[error("{0} threads: 1 to {MAX_THREADS}")]
    Threads(u8),
    /// A latency bound outside [`MIN_LATENCY_MS`] to [`MAX_LATENCY_MS`].
    #[error("latency bound of {0} ms: {MIN_LATENCY_MS} to {MAX_LATENCY_MS} ms")]
    Latency(u64),
    /// IDR interval 0, or SRAPs more than a second apart (SCTE 128-2 §6.4.2.3, p.12).
    #[error("IDR interval of {0} frames: 1 to one second of frames (SCTE 128-2 §6.4.2.3)")]
    IdrInterval(u16),
    /// An IDR phase not below the IDR interval.
    #[error("IDR phase {0}: below the IDR interval")]
    IdrPhase(u16),
    /// CRF outside 1 to 51.
    #[error("crf {0}: 1 to 51")]
    Crf(u8),
    /// Film mode with the HRD signaled. x264's picture timing counts the removal of each
    /// coded picture from the CPB by the durations of the pictures before it in coding order
    /// (`calculate_durations`, `encoder/slicetype.c`), while the decoding time of the
    /// transport is the presentation time of the picture R places before in display order
    /// ([`crate::session`]). With pictures of unequal durations the two differ by up to R
    /// fields, so the stream's `cpb_removal_delay` and `dpb_output_delay` would contradict
    /// its PES time stamps (H.264 §C.1.2, §E.2.1). Without the HRD the transport alone
    /// carries the timing (SCTE 128-1 §7.2.1.4).
    #[error(
        "film mode with the HRD signaled: x264's picture timing would contradict the PES time \
         stamps for pictures of unequal duration (H.264 §C.1.2)"
    )]
    FilmHrd,
    /// A cap outside what the level or the buffer model allows.
    #[error("cap {max_bps} bit/s, {vbv_bits} bits: {why}")]
    Cap {
        /// Rate.
        max_bps: u64,
        /// Buffer.
        vbv_bits: u64,
        /// The rule.
        why: &'static str,
    },
}

impl SessionParams {
    /// A session with the defaults: x264, the format's aspect and color, `veryfast`, two
    /// threads, an IDR every half second, `crf` 20, no HRD, the ceiling equal to the cap, a
    /// latency of at most [`MAX_LATENCY_MS`].
    pub fn new(width: u32, height: u32, rate: FrameRate, scan: Scan, cap: RateCap) -> Self {
        Self {
            backend: Backend::X264,
            width,
            height,
            rate,
            scan,
            aspect: None,
            color: None,
            preset: Preset::Veryfast,
            threads: 2,
            idr_interval: u16::try_from(rate.frames_in_ms(500)).unwrap_or(30),
            idr_phase: 0,
            cap,
            ceiling: cap,
            crf: 20,
            hrd: false,
            max_latency_ms: MAX_LATENCY_MS,
            film: false,
        }
    }

    /// Whether a picture may have this display structure in this session: one of the
    /// session's scan (fields of an interlaced one, frames of a progressive one), and the
    /// ordinary one unless in film mode. (Its field order against the picture before is the
    /// program's to check, `session::Program::submit`.)
    pub fn allows(&self, ps: PicStruct) -> bool {
        if !self.film {
            return ps == PicStruct::ordinary(self.scan);
        }
        ps.interlaced() == self.scan.interlaced()
    }

    /// The longest picture the session can have, in half frame periods: 2 (one frame
    /// period), 3 in film mode when interlaced (three fields), 6 in film mode when
    /// progressive (frame tripling).
    pub fn longest(&self) -> u64 {
        match (self.film, self.scan.interlaced()) {
            (false, _) => 2,
            (true, true) => 3,
            (true, false) => 6,
        }
    }

    /// The format row, or why there is none.
    pub fn format(&self) -> Result<Format, ParamError> {
        Format::lookup(self.width, self.height, self.rate, self.scan).ok_or(ParamError::Format {
            width: self.width,
            height: self.height,
            code: self.rate.code(),
            scan: self.scan,
        })
    }

    /// The color description written.
    pub fn color(&self) -> Color {
        self.color.unwrap_or(Color::for_height(self.height))
    }

    /// Checks everything; returns what the bitstream will signal.
    pub fn check(&self) -> Result<Signaled, ParamError> {
        let format = self.format()?;
        let aspect_ratio_idc =
            format
                .aspect_ratio_idc(self.aspect)
                .ok_or_else(|| ParamError::Aspect {
                    width: self.width,
                    height: self.height,
                    aspect: self.aspect.unwrap_or(DisplayAspect::FourByThree),
                })?;
        let color = self.color();
        if !color.defined() {
            return Err(ParamError::Color(color));
        }
        if self.threads == 0 || self.threads > MAX_THREADS {
            return Err(ParamError::Threads(self.threads));
        }
        let (n, d) = self.rate.rational();
        let per_second = u64::from(n).div_ceil(u64::from(d));
        if self.idr_interval == 0 || u64::from(self.idr_interval) > per_second {
            return Err(ParamError::IdrInterval(self.idr_interval));
        }
        if self.idr_phase >= self.idr_interval {
            return Err(ParamError::IdrPhase(self.idr_phase));
        }
        if self.film && self.hrd {
            return Err(ParamError::FilmHrd);
        }
        if !(1..=51).contains(&self.crf) {
            return Err(ParamError::Crf(self.crf));
        }
        if !(MIN_LATENCY_MS..=MAX_LATENCY_MS).contains(&self.max_latency_ms) {
            return Err(ParamError::Latency(self.max_latency_ms));
        }
        self.check_rate(&self.ceiling, format.level)?;
        self.check_cap(&self.cap)?;
        Ok(Signaled {
            format,
            aspect_ratio_idc,
            color,
            max_latency_frames: self.max_latency_frames(),
        })
    }

    fn check_rate(&self, c: &RateCap, level: Level) -> Result<(), ParamError> {
        let err = |why| ParamError::Cap {
            max_bps: c.max_bps,
            vbv_bits: c.vbv_bits,
            why,
        };
        if c.max_bps < MIN_RATE_BPS {
            return Err(err("below the lowest rate the worker takes (64 kbit/s)"));
        }
        if c.max_bps > level.max_bps() {
            return Err(err(
                "above the level's Max Video Bit Rate (SCTE 128-1 Table 10)",
            ));
        }
        if c.vbv_bits > level.max_cpb_bits() {
            return Err(err("above the level's MaxCPB (SCTE 128-1 Table 10)"));
        }
        if c.vbv_bits > c.max_bps {
            return Err(err(
                "buffer delay above 1 s (SCTE 128-2 §6.4.2.2: initial CPB delay should be ≤ 1 s)",
            ));
        }
        // x264 raises a buffer smaller than one frame at the cap to that (a quiet change of
        // the model): refused here instead
        let (fn_, fd) = self.rate.rational();
        if c.vbv_bits * u64::from(fn_) < c.max_bps * u64::from(fd) {
            return Err(err("buffer smaller than one frame at the rate"));
        }
        Ok(())
    }

    /// Checks a cap for this session: the level's limits, the buffer model, and the ceiling.
    pub fn check_cap(&self, c: &RateCap) -> Result<(), ParamError> {
        let format = self.format()?;
        self.check_rate(c, format.level)?;
        if c.max_bps > self.ceiling.max_bps || c.vbv_bits > self.ceiling.vbv_bits {
            return Err(ParamError::Cap {
                max_bps: c.max_bps,
                vbv_bits: c.vbv_bits,
                why: "above the session's ceiling",
            });
        }
        Ok(())
    }

    /// The most pictures the encoder may hold back: [`SessionParams::max_latency_ms`] (at
    /// most [`MAX_LATENCY_MS`]) of the longest pictures the session can have
    /// ([`SessionParams::longest`]: frames, unless in film mode), rounded up.
    pub fn max_latency_frames(&self) -> u16 {
        let ms = self.max_latency_ms.min(MAX_LATENCY_MS);
        let (n, d) = self.rate.rational();
        let pictures = (2 * ms * u64::from(n)).div_ceil(1000 * u64::from(d) * self.longest());
        u16::try_from(pictures).unwrap_or(u16::MAX)
    }

    /// Bytes of one input picture: planar 8-bit 4:2:0, rows unpadded (Y, then U, then V).
    pub fn picture_bytes(&self) -> u64 {
        let (w, h) = (u64::from(self.width), u64::from(self.height));
        w * h + 2 * (w / 2) * (h / 2)
    }

    /// The largest access unit the session can produce, bytes: the ceiling's buffer and a
    /// quarter more, and at least 1 MiB (an IDR picture of a tiny buffer at the highest QP).
    /// The worker refuses (ends the session with an encoder error) on anything larger.
    pub fn max_au_bytes(&self) -> u64 {
        (self.ceiling.vbv_bits / 8 * 5 / 4 + (64 << 10)).max(1 << 20)
    }

    /// Bytes of the output ring: two of the largest access unit (a ring takes packets up to
    /// half its size).
    pub fn output_ring_bytes(&self) -> u64 {
        (2 * self.max_au_bytes()).next_multiple_of(4096)
    }
}

/// What a checked session signals in its bitstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Signaled {
    /// The format row (level, `MaxFrameBuffers`).
    pub format: Format,
    /// `aspect_ratio_idc`.
    pub aspect_ratio_idc: u8,
    /// The color description.
    pub color: Color,
    /// The most frames the encoder may hold back.
    pub max_latency_frames: u16,
}

/// Wire form of the enums (one byte each).
pub(crate) mod code {
    use super::*;

    pub fn rate(c: u8) -> Result<FrameRate, WireError> {
        FrameRate::from_code(c).ok_or(WireError::Value {
            field: "rate",
            value: c.into(),
        })
    }

    pub fn scan_to(s: Scan) -> u8 {
        match s {
            Scan::Progressive => 0,
            Scan::InterlacedTff => 1,
            Scan::InterlacedBff => 2,
        }
    }

    pub fn scan(c: u8) -> Result<Scan, WireError> {
        Ok(match c {
            0 => Scan::Progressive,
            1 => Scan::InterlacedTff,
            2 => Scan::InterlacedBff,
            v => {
                return Err(WireError::Value {
                    field: "scan",
                    value: v.into(),
                });
            }
        })
    }

    pub fn aspect_to(a: Option<DisplayAspect>) -> u8 {
        match a {
            None => 0,
            Some(DisplayAspect::FourByThree) => 1,
            Some(DisplayAspect::SixteenByNine) => 2,
        }
    }

    pub fn aspect(c: u8) -> Result<Option<DisplayAspect>, WireError> {
        Ok(match c {
            0 => None,
            1 => Some(DisplayAspect::FourByThree),
            2 => Some(DisplayAspect::SixteenByNine),
            v => {
                return Err(WireError::Value {
                    field: "aspect",
                    value: v.into(),
                });
            }
        })
    }

    pub fn preset_to(p: Preset) -> u8 {
        match p {
            Preset::Ultrafast => 0,
            Preset::Superfast => 1,
            Preset::Veryfast => 2,
            Preset::Faster => 3,
            Preset::Fast => 4,
            Preset::Medium => 5,
        }
    }

    pub fn preset(c: u8) -> Result<Preset, WireError> {
        Preset::ALL
            .get(usize::from(c))
            .copied()
            .ok_or(WireError::Value {
                field: "preset",
                value: c.into(),
            })
    }

    pub fn backend_to(b: Backend) -> u8 {
        match b {
            Backend::X264 => 0,
        }
    }

    pub fn backend(c: u8) -> Result<Backend, WireError> {
        match c {
            0 => Ok(Backend::X264),
            v => Err(WireError::Value {
                field: "backend",
                value: v.into(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(w: u32, h: u32, rate: FrameRate, scan: Scan) -> SessionParams {
        SessionParams::new(w, h, rate, scan, RateCap::with_standard_delay(8_000_000))
    }

    #[test]
    fn the_formats_in_use_have_their_levels() {
        let s = p(1920, 1080, FrameRate::Fps29_97, Scan::InterlacedTff)
            .check()
            .unwrap();
        assert_eq!(
            (s.format.level, s.format.max_frame_buffers),
            (Level::L4_0, 4)
        );
        assert_eq!((s.aspect_ratio_idc, s.color), (1, Color::BT709));
        let s = p(1920, 1080, FrameRate::Fps29_97, Scan::Progressive)
            .check()
            .unwrap();
        assert_eq!(s.format.level, Level::L4_0);
        let s = p(1280, 720, FrameRate::Fps59_94, Scan::Progressive)
            .check()
            .unwrap();
        assert_eq!(
            (s.format.level, s.format.max_frame_buffers),
            (Level::L4_0, 9)
        );
        let s = p(704, 480, FrameRate::Fps29_97, Scan::InterlacedTff)
            .check()
            .unwrap();
        assert_eq!(
            (s.format.level, s.format.max_frame_buffers),
            (Level::L3_0, 6)
        );
        // 4:3 by default, as the MPEG-2 path; SMPTE 170M
        assert_eq!((s.aspect_ratio_idc, s.color), (3, Color::SMPTE170M));
        let mut w = p(704, 480, FrameRate::Fps29_97, Scan::InterlacedTff);
        w.aspect = Some(DisplayAspect::SixteenByNine);
        assert_eq!(w.check().unwrap().aspect_ratio_idc, 5);
        // 1080p60 is Level 4.2; 480p60 is 4.0
        let s = p(1920, 1080, FrameRate::Fps59_94, Scan::Progressive)
            .check()
            .unwrap();
        assert_eq!(s.format.level, Level::L4_2);
        let s = p(704, 480, FrameRate::Fps59_94, Scan::Progressive)
            .check()
            .unwrap();
        assert_eq!(s.format.level, Level::L4_0);
    }

    #[test]
    fn formats_outside_the_tables_are_refused() {
        // interlaced 720, 1080i60, 1080p at 59.94 interlaced, an odd size
        for (w, h, r, s) in [
            (1280, 720, FrameRate::Fps59_94, Scan::InterlacedTff),
            (1920, 1080, FrameRate::Fps59_94, Scan::InterlacedTff),
            (1920, 1088, FrameRate::Fps29_97, Scan::Progressive),
            (720, 576, FrameRate::Fps30, Scan::Progressive),
            (544, 480, FrameRate::Fps30, Scan::Progressive),
            (0, 0, FrameRate::Fps59_94, Scan::Progressive),
        ] {
            assert!(
                matches!(p(w, h, r, s).check(), Err(ParamError::Format { .. })),
                "{w}x{h}"
            );
        }
        let mut hd = p(1920, 1080, FrameRate::Fps29_97, Scan::Progressive);
        hd.aspect = Some(DisplayAspect::FourByThree);
        assert!(matches!(hd.check(), Err(ParamError::Aspect { .. })));
    }

    #[test]
    fn caps_follow_the_level_and_the_buffer_model() {
        let mut s = p(704, 480, FrameRate::Fps29_97, Scan::InterlacedTff);
        s.ceiling = RateCap::with_standard_delay(16_000_000);
        s.cap = s.ceiling;
        // Level 3.0: 15 Mbit/s
        assert!(matches!(s.check(), Err(ParamError::Cap { .. })));
        s.ceiling = RateCap::with_standard_delay(15_000_000);
        s.cap = RateCap::with_standard_delay(4_000_000);
        s.check().unwrap();
        // above the ceiling, a buffer longer than 1 s, shorter than a frame
        assert!(
            s.check_cap(&RateCap::with_standard_delay(15_000_001))
                .is_err()
        );
        let long = RateCap {
            max_bps: 4_000_000,
            vbv_bits: 4_000_001,
        };
        assert!(s.check_cap(&long).is_err());
        let short = RateCap {
            max_bps: 3_000_000,
            vbv_bits: 100_000,
        };
        assert!(s.check_cap(&short).is_err());
        assert!(s.check_cap(&RateCap::with_standard_delay(60_000)).is_err());
        // HD: 30 Mbit/s
        let mut hd = p(1920, 1080, FrameRate::Fps29_97, Scan::InterlacedTff);
        hd.ceiling = RateCap::with_standard_delay(30_000_000);
        hd.check().unwrap();
        hd.ceiling = RateCap::with_standard_delay(30_000_001);
        assert!(hd.check().is_err());
    }

    #[test]
    fn other_parameters_are_checked() {
        let base = p(1280, 720, FrameRate::Fps59_94, Scan::Progressive);
        assert_eq!(base.idr_interval, 30);
        assert_eq!(
            p(704, 480, FrameRate::Fps29_97, Scan::Progressive).idr_interval,
            15
        );
        let mut s = base.clone();
        s.idr_interval = 61;
        assert!(s.check().is_err());
        s.idr_interval = 60;
        s.check().unwrap();
        s.idr_interval = 0;
        assert!(s.check().is_err());
        let mut s = base.clone();
        s.threads = 0;
        assert!(s.check().is_err());
        let mut s = base.clone();
        s.crf = 52;
        assert!(s.check().is_err());
        let mut s = base.clone();
        s.color = Some(Color {
            primaries: 2,
            transfer: 1,
            matrix: 1,
        });
        assert!(s.check().is_err());
        assert_eq!(base.max_latency_frames(), 36);
        let mut s = base.clone();
        s.max_latency_ms = 350;
        assert_eq!(s.max_latency_frames(), 21);
        s.check().unwrap();
        s.max_latency_ms = MIN_LATENCY_MS - 1;
        assert!(s.check().is_err());
        s.max_latency_ms = MAX_LATENCY_MS + 1;
        assert!(s.check().is_err());
        let mut s = base.clone();
        s.film = true;
        s.check().unwrap();
        s.hrd = true;
        assert_eq!(s.check(), Err(ParamError::FilmHrd));
    }

    /// The display structures: H.264 Table D-1 values, durations (Table E-6), field order,
    /// and which a session allows.
    #[test]
    fn display_structures() {
        let codes: Vec<u8> = PicStruct::ALL.iter().map(|p| p.code()).collect();
        assert_eq!(codes, [0, 3, 4, 5, 6, 7, 8]);
        for c in 0..=15u8 {
            assert_eq!(
                PicStruct::from_code(c).map(|p| p.code()),
                codes.contains(&c).then_some(c)
            );
        }
        let halves: Vec<u8> = PicStruct::ALL.iter().map(|p| p.half_periods()).collect();
        assert_eq!(halves, [2, 2, 2, 3, 3, 4, 6]);
        for p in PicStruct::ALL {
            let unit = if p.interlaced() { 1 } else { 2 };
            assert_eq!(p.half_periods(), p.units() * unit);
            assert_eq!(
                PicStruct::of_units(p.interlaced(), p.units(), !p.bottom_first()),
                Some(p)
            );
        }
        assert_eq!(PicStruct::of_units(true, 1, true), None);
        assert_eq!(PicStruct::of_units(false, 4, false), None);
        // the last field: TB ends bottom, TBT top, BT top, BTB bottom
        let ends: Vec<bool> = [
            PicStruct::TopBottom,
            PicStruct::TopBottomTop,
            PicStruct::BottomTop,
            PicStruct::BottomTopBottom,
        ]
        .iter()
        .map(|p| p.ends_bottom())
        .collect();
        assert_eq!(ends, [true, false, false, true]);
        let mut s = p(704, 480, FrameRate::Fps29_97, Scan::InterlacedTff);
        assert!(s.allows(PicStruct::TopBottom));
        assert!(!s.allows(PicStruct::BottomTop) && !s.allows(PicStruct::TopBottomTop));
        s.film = true;
        assert!(
            PicStruct::ALL
                .iter()
                .all(|p| s.allows(*p) == p.interlaced())
        );
        let mut s = p(1280, 720, FrameRate::Fps59_94, Scan::Progressive);
        assert!(s.allows(PicStruct::Frame) && !s.allows(PicStruct::Double));
        s.film = true;
        assert!(
            PicStruct::ALL
                .iter()
                .all(|p| s.allows(*p) != p.interlaced())
        );
    }

    #[test]
    fn rates_and_units() {
        assert_eq!(FrameRate::Fps59_94.period_90k(), (90_090_000, 60_000));
        assert_eq!(
            FrameRate::from_rational(60_000, 1001),
            Some(FrameRate::Fps59_94)
        );
        assert_eq!(
            FrameRate::from_rational(120_000, 2002),
            Some(FrameRate::Fps59_94)
        );
        assert_eq!(FrameRate::from_rational(25, 1), None);
        let c = RateCap::with_standard_delay(8_000_999);
        assert_eq!((c.x264_kbps(), c.x264_kbit()), (8000, 4000));
        assert_eq!(sar_of_idc(3), Some((10, 11)));
    }
}
