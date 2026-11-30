//! Level limits of H.264 Annex A (Tables A-1, A-2, A-4) and the compression formats of
//! SCTE 128-1 (Tables 9A, 9B, 9C, 10, 11).

/// One row of Table A-1 with the profile-specific limits of Table A-4.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LevelLimits {
    /// The level number times ten (1b is reported as 9).
    pub level: u8,
    /// MaxMBPS, macroblocks per second.
    pub max_mbps: u64,
    /// MaxFS, macroblocks.
    pub max_fs: u64,
    /// MaxDpbMbs, macroblocks.
    pub max_dpb_mbs: u64,
    /// MaxBR, in units of cpbBrVclFactor (or 1000) bit/s.
    pub max_br: u64,
    /// MaxCPB, in units of cpbBrVclFactor (or 1000) bits.
    pub max_cpb: u64,
    /// MinCR.
    pub min_cr: u64,
    /// SliceRate of Table A-4 (Main and High profiles), if limited.
    pub slice_rate: Option<u64>,
    /// direct_8x8_inference_flag must be 1 (Table A-4).
    pub direct_8x8_required: bool,
    /// frame_mbs_only_flag must be 1 (Table A-4).
    pub frame_mbs_only_required: bool,
}

#[allow(
    clippy::too_many_arguments,
    reason = "one argument per column of the table"
)]
const fn row(
    level: u8,
    max_mbps: u64,
    max_fs: u64,
    max_dpb_mbs: u64,
    max_br: u64,
    max_cpb: u64,
    min_cr: u64,
    slice_rate: Option<u64>,
    direct_8x8_required: bool,
    frame_mbs_only_required: bool,
) -> LevelLimits {
    LevelLimits {
        level,
        max_mbps,
        max_fs,
        max_dpb_mbs,
        max_br,
        max_cpb,
        min_cr,
        slice_rate,
        direct_8x8_required,
        frame_mbs_only_required,
    }
}

/// Table A-1 with Table A-4 (H.264 (06/2026) pp. 298, 303).
pub const LEVELS: [LevelLimits; 20] = [
    row(10, 1_485, 99, 396, 64, 175, 2, None, false, true),
    row(9, 1_485, 99, 396, 128, 350, 2, None, false, true),
    row(11, 3_000, 396, 900, 192, 500, 2, None, false, true),
    row(12, 6_000, 396, 2_376, 384, 1_000, 2, None, false, true),
    row(13, 11_880, 396, 2_376, 768, 2_000, 2, None, false, true),
    row(20, 11_880, 396, 2_376, 2_000, 2_000, 2, None, false, true),
    row(21, 19_800, 792, 4_752, 4_000, 4_000, 2, None, false, false),
    row(
        22, 20_250, 1_620, 8_100, 4_000, 4_000, 2, None, false, false,
    ),
    row(
        30,
        40_500,
        1_620,
        8_100,
        10_000,
        10_000,
        2,
        Some(22),
        true,
        false,
    ),
    row(
        31,
        108_000,
        3_600,
        18_000,
        14_000,
        14_000,
        4,
        Some(60),
        true,
        false,
    ),
    row(
        32,
        216_000,
        5_120,
        20_480,
        20_000,
        20_000,
        4,
        Some(60),
        true,
        false,
    ),
    row(
        40,
        245_760,
        8_192,
        32_768,
        20_000,
        25_000,
        4,
        Some(60),
        true,
        false,
    ),
    row(
        41,
        245_760,
        8_192,
        32_768,
        50_000,
        62_500,
        2,
        Some(24),
        true,
        false,
    ),
    row(
        42,
        522_240,
        8_704,
        34_816,
        50_000,
        62_500,
        2,
        Some(24),
        true,
        true,
    ),
    row(
        50,
        589_824,
        22_080,
        110_400,
        135_000,
        135_000,
        2,
        Some(24),
        true,
        true,
    ),
    row(
        51,
        983_040,
        36_864,
        184_320,
        240_000,
        240_000,
        2,
        Some(24),
        true,
        true,
    ),
    row(
        52,
        2_073_600,
        36_864,
        184_320,
        240_000,
        240_000,
        2,
        Some(24),
        true,
        true,
    ),
    row(
        60,
        4_177_920,
        139_264,
        696_320,
        240_000,
        240_000,
        2,
        Some(24),
        true,
        true,
    ),
    row(
        61,
        8_355_840,
        139_264,
        696_320,
        480_000,
        480_000,
        2,
        Some(24),
        true,
        true,
    ),
    row(
        62,
        16_711_680,
        139_264,
        696_320,
        800_000,
        800_000,
        2,
        Some(24),
        true,
        true,
    ),
];

/// The limits of the level a stream indicates (A.3.1, A.3.2: level 1b is level_idc 11 with
/// constraint_set3_flag for Baseline, Main and Extended, level_idc 9 for the High profiles).
pub fn level_limits(profile_idc: u8, level_idc: u8, constraint_set3: bool) -> Option<LevelLimits> {
    let main_like = matches!(profile_idc, 66 | 77 | 88);
    let key = if (main_like && level_idc == 11 && constraint_set3) || level_idc == 9 {
        9
    } else {
        level_idc
    };
    LEVELS.iter().copied().find(|l| l.level == key)
}

/// (cpbBrVclFactor, cpbBrNalFactor): Table A-2 for the High profiles, 1000 and 1200 for
/// Baseline, Main and Extended (A.3.1 i, j).
pub fn cpb_br_factors(profile_idc: u8) -> (u64, u64) {
    match profile_idc {
        100 => (1_250, 1_500),
        110 => (3_000, 3_600),
        122 | 244 | 44 => (4_000, 4_800),
        _ => (1_000, 1_200),
    }
}

/// The frame rates of SCTE 128-1 (legend of Tables 9A to 9C), as (code, numerator,
/// denominator) frames per second.
pub const FRAME_RATES: [(u8, u32, u32); 6] = [
    (1, 24_000, 1_001),
    (2, 24, 1),
    (4, 30_000, 1_001),
    (5, 30, 1),
    (7, 60_000, 1_001),
    (8, 60, 1),
];

/// The SCTE frame rate code of a frame rate given as a fraction, if it is one of the six.
pub fn frame_rate_code(num: u64, den: u64) -> Option<u8> {
    FRAME_RATES
        .iter()
        .find(|(_, n, d)| u64::from(*n) * den == num * u64::from(*d))
        .map(|(c, _, _)| *c)
}

/// (time_scale, num_units_in_tick) of SCTE 128-1 Table 11 for a frame rate code; the same
/// pair serves progressive and interlaced coding.
pub fn table_11(code: u8) -> Option<(u32, u32)> {
    match code {
        1 => Some((48_000, 1_001)),
        2 => Some((48, 1)),
        4 => Some((60_000, 1_001)),
        5 => Some((60, 1)),
        7 => Some((120_000, 1_001)),
        8 => Some((120, 1)),
        _ => None,
    }
}

/// One row of SCTE 128-1 Tables 9A to 9C.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    /// level_idc of the table.
    pub level_idc: u8,
    /// Vertical size (display lines).
    pub height: u32,
    /// Horizontal size.
    pub width: u32,
    /// MaxFrameBuffers.
    pub max_frame_buffers: u32,
    /// aspect_ratio_idc.
    pub aspect_ratio_idc: u8,
    /// The allowed frame rate codes.
    pub rates: &'static [u8],
    /// Interlaced (else progressive).
    pub interlaced: bool,
}

const fn f(
    level_idc: u8,
    height: u32,
    width: u32,
    max_frame_buffers: u32,
    aspect_ratio_idc: u8,
    rates: &'static [u8],
    interlaced: bool,
) -> Format {
    Format {
        level_idc,
        height,
        width,
        max_frame_buffers,
        aspect_ratio_idc,
        rates,
        interlaced,
    }
}

/// SCTE 128-1 Tables 9A (level 3.0), 9B (4.0) and 9C (4.2), pp. 13–14, row by row as printed.
pub const FORMATS: &[Format] = &[
    f(30, 480, 720, 6, 5, &[1, 2, 4, 5], false),
    f(30, 480, 720, 6, 3, &[1, 2, 4, 5], false),
    f(30, 480, 720, 6, 5, &[4, 5], true),
    f(30, 480, 720, 6, 3, &[4, 5], true),
    f(30, 480, 704, 6, 5, &[1, 2, 4, 5], false),
    f(30, 480, 704, 6, 3, &[1, 2, 4, 5], false),
    f(30, 480, 704, 6, 5, &[4, 5], true),
    f(30, 480, 704, 6, 3, &[4, 5], true),
    f(30, 480, 640, 6, 1, &[1, 2, 4, 5], false),
    f(30, 480, 640, 6, 1, &[4, 5], true),
    f(30, 480, 544, 6, 5, &[1, 4], false),
    f(30, 480, 544, 6, 5, &[4], true),
    f(30, 480, 528, 6, 5, &[1, 4], false),
    f(30, 480, 528, 6, 5, &[4], true),
    f(30, 480, 352, 6, 7, &[1, 4], false),
    f(30, 480, 352, 6, 7, &[4], true),
    f(40, 1080, 1920, 4, 1, &[1, 2, 4, 5], false),
    f(40, 1080, 1920, 4, 1, &[4, 5], true),
    f(40, 1080, 1440, 4, 14, &[1, 2, 4, 5], false),
    f(40, 1080, 1440, 4, 14, &[4, 5], true),
    f(40, 720, 1280, 9, 1, &[1, 2, 4, 5, 7, 8], false),
    f(40, 480, 720, 9, 5, &[7, 8], false),
    f(40, 480, 720, 9, 3, &[7, 8], false),
    f(40, 480, 704, 9, 5, &[7, 8], false),
    f(40, 480, 704, 9, 3, &[7, 8], false),
    f(40, 480, 640, 9, 1, &[7, 8], false),
    f(42, 1080, 1920, 4, 1, &[7, 8], false),
    f(42, 1080, 1440, 4, 14, &[7, 8], false),
];

/// MaxFrameBuffers for a picture size at a level: the value of the first table row with
/// that level and size (it does not depend on the other columns).
pub fn max_frame_buffers(level_idc: u8, width: u32, height: u32) -> Option<u32> {
    FORMATS
        .iter()
        .find(|r| r.level_idc == level_idc && r.width == width && r.height == height)
        .map(|r| r.max_frame_buffers)
}

/// SCTE 128-1 Table 10: (Max Video Bit Rate in bit/s, MaxCPB in bits) for levels 3.0, 4.0
/// and 4.2. The units are not printed; they are the NAL HRD units of the High profile
/// (docs/notes/standards-digest.md §5.2).
pub fn table_10(level_idc: u8) -> Option<(u64, u64)> {
    match level_idc {
        30 => Some((15_000_000, 15_000_000)),
        40 | 42 => Some((30_000_000, 37_500_000)),
        _ => None,
    }
}
