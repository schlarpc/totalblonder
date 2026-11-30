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
    /// access units come later than this.
    pub max_latency_ms: u64,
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

    /// The most frames the encoder may hold back: [`SessionParams::max_latency_ms`] of
    /// frames (at most [`MAX_LATENCY_MS`]), rounded up.
    pub fn max_latency_frames(&self) -> u16 {
        let ms = self.max_latency_ms.min(MAX_LATENCY_MS);
        u16::try_from(self.rate.frames_in_ms(ms)).unwrap_or(u16::MAX)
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
