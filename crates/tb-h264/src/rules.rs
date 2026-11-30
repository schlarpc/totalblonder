//! The rule catalog: every constraint on an AVC elementary stream for cable that the verifier
//! knows, with its clause, scope, severity and whether it is checked.
//! `docs/notes/h264-conformance-rules.md` holds the table that [`markdown`] prints; a test
//! keeps the two the same.

use std::fmt::Write as _;

/// How a violation weighs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    /// A requirement of H.264 itself: a decoder may fail on the stream.
    Error,
    /// A requirement of the cable standards (SCTE 128-1, SCTE 128-2, A/72 Part 1,
    /// H.222.0 §2.14, CTA-708) that H.264 alone does not make.
    Cable,
    /// Legal, but the server's passthrough cannot carry it as is (GOP-by-GOP release, frame
    /// grid).
    Operational,
    /// A recommendation ("should"), or a legal construct worth knowing about.
    Advisory,
}

impl Severity {
    /// A short name.
    pub fn name(self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Cable => "cable",
            Severity::Operational => "operational",
            Severity::Advisory => "advisory",
        }
    }
}

/// What a rule is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scope {
    /// NAL units and their syntax.
    Nal,
    /// The structure of an access unit and its picture.
    AccessUnit,
    /// Sequence and picture parameter sets, VUI.
    ParameterSets,
    /// Profile and level (H.264 Annex A).
    ProfileLevel,
    /// The compression formats of SCTE 128-1.
    Format,
    /// SEI and picture timing.
    Sei,
    /// Captions, AFD and bar data.
    Captions,
    /// Random access points and groups of pictures (SCTE 128-2).
    RandomAccess,
    /// Picture order and output.
    Order,
    /// The hypothetical reference decoder (H.264 Annex C).
    Hrd,
}

impl Scope {
    /// A short name for tables.
    pub fn name(self) -> &'static str {
        match self {
            Scope::Nal => "NAL unit",
            Scope::AccessUnit => "access unit",
            Scope::ParameterSets => "parameter sets",
            Scope::ProfileLevel => "profile/level",
            Scope::Format => "format",
            Scope::Sei => "SEI and timing",
            Scope::Captions => "captions, AFD, bars",
            Scope::RandomAccess => "random access",
            Scope::Order => "picture order",
            Scope::Hrd => "HRD",
        }
    }

    /// Every scope, in table order.
    pub const ALL: [Scope; 10] = [
        Scope::Nal,
        Scope::AccessUnit,
        Scope::ParameterSets,
        Scope::ProfileLevel,
        Scope::Format,
        Scope::Sei,
        Scope::Captions,
        Scope::RandomAccess,
        Scope::Order,
        Scope::Hrd,
    ];
}

/// Whether the verifier checks a rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    /// Checked.
    Yes,
    /// Checked in part; the text says what is not.
    Partly(&'static str),
    /// A violation always shows as another rule, or cannot be expressed; the text says which.
    Implied(&'static str),
    /// Not checked; the text says why.
    No(&'static str),
}

/// One entry of the catalog.
#[derive(Debug, Clone, Copy)]
pub struct RuleInfo {
    /// Stable identifier.
    pub id: &'static str,
    /// Scope.
    pub scope: Scope,
    /// Severity.
    pub severity: Severity,
    /// Whether it is checked.
    pub check: Check,
    /// Standard and clause.
    pub clause: &'static str,
    /// One-line statement of the rule.
    pub statement: &'static str,
}

const NO_MB: &str = "needs the macroblock layer, which is not entropy-decoded";

macro_rules! rules {
    ($( $ident:ident, $id:literal, $scope:ident, $sev:ident, $check:expr, $clause:literal, $stmt:literal; )*) => {
        /// A rule of the catalog.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[allow(missing_docs, reason = "the catalog documents each rule")]
        pub enum Rule { $( $ident, )* }

        /// Every rule, in catalog order.
        pub const ALL_RULES: &[Rule] = &[ $( Rule::$ident, )* ];

        impl Rule {
            /// The catalog entry.
            pub fn info(self) -> RuleInfo {
                match self {
                    $( Rule::$ident => RuleInfo {
                        id: $id,
                        scope: Scope::$scope,
                        severity: Severity::$sev,
                        check: $check,
                        clause: $clause,
                        statement: $stmt,
                    }, )*
                }
            }
        }
    };
}

rules! {
    NalForbiddenBit, "NAL-FORBIDDEN-BIT", Nal, Error, Check::Yes, "H.264 §7.4.1",
        "forbidden_zero_bit shall be 0.";
    NalEmulation, "NAL-EMULATION", Nal, Error, Check::Yes, "H.264 §7.4.1",
        "Inside a NAL unit the byte sequences 0x000000, 0x000001 and 0x000002 shall not occur, and 0x000003 shall be followed only by 0x00 to 0x03.";
    NalReserved, "NAL-RESERVED", Nal, Error, Check::Yes, "H.264 §7.4.1, Table 7-1",
        "nal_unit_type 17, 18, 22 and 23 are reserved and shall not be used.";
    NalPartitions, "NAL-PARTITIONS", Nal, Error, Check::Yes, "H.264 §A.2.2, §A.2.4",
        "Main and High profile streams shall not contain nal_unit_type 2 to 4 (slice data partitions).";
    NalUnexpected, "NAL-UNEXPECTED", Nal, Advisory, Check::Yes, "H.264 §7.4.1, Table 7-1; §A.2",
        "nal_unit_type 0, 13 to 16, 19 to 21 and 24 to 31 are unspecified or belong to other annexes; Main and High decoders ignore them, so they travel unseen.";
    SpsSyntax, "SPS-SYNTAX", Nal, Error, Check::Yes, "H.264 §7.3.2.1, §7.4.2.1",
        "A sequence parameter set parses: every value in its range, rbsp_trailing_bits() correct.";
    PpsSyntax, "PPS-SYNTAX", Nal, Error, Check::Yes, "H.264 §7.3.2.2, §7.4.2.2",
        "A picture parameter set parses: every value in its range, rbsp_trailing_bits() correct.";
    SliceHeaderSyntax, "SLICE-HEADER-SYNTAX", Nal, Error, Check::Yes, "H.264 §7.3.3, §7.4.3",
        "A slice header parses: every value in its range (first_mb_in_slice inside the picture, num_ref_idx within 15 or 31, slice QP within range, and so on).";
    SeiSyntax, "SEI-SYNTAX", Nal, Error, Check::Yes, "H.264 §7.3.2.3, Annex D.1",
        "SEI messages parse: each payload lies inside the NAL unit and has the syntax of its payloadType; rbsp_trailing_bits() correct.";
    AudSyntax, "AUD-SYNTAX", Nal, Error, Check::Yes, "H.264 §7.3.2.4",
        "An access unit delimiter is primary_pic_type followed by rbsp_trailing_bits().";
    ParameterSetMissing, "PS-MISSING", Nal, Error, Check::Yes, "H.264 §7.4.1.2.1; H.222.0 §2.14.1",
        "Every SPS and PPS that a slice or SEI message refers to is in the stream before it.";

    AuDelimiter, "AU-AUD", AccessUnit, Cable, Check::Yes, "H.222.0 §2.14.1; SCTE 128-2 §6.4.1 Figure 1",
        "Each AVC access unit shall contain an access unit delimiter NAL unit.";
    AuDelimiterFirst, "AU-AUD-FIRST", AccessUnit, Error, Check::Yes, "H.264 §7.4.1.2.3",
        "An access unit delimiter, when present, shall be the first NAL unit of the access unit; there shall be at most one.";
    AuDelimiterType, "AU-AUD-TYPE", AccessUnit, Error, Check::Yes, "H.264 §7.4.2.4, Table 7-5",
        "The slice types of the primary coded picture shall be in the set that primary_pic_type of the access unit delimiter allows.";
    AuSeiOrder, "AU-SEI-ORDER", AccessUnit, Error, Check::Implied("an SEI NAL unit after the slices begins the next access unit (§7.4.1.2.3): with delimiters it shows as AU-AUD-FIRST, at the end of the stream as AU-NO-PICTURE"), "H.264 §7.4.1.2.3",
        "SEI NAL units shall precede the primary coded picture.";
    AuBufferingPeriodFirst, "AU-BP-FIRST", AccessUnit, Error, Check::Yes, "H.264 §7.4.1.2.3",
        "A buffering period SEI message shall be the first SEI message payload of the first SEI NAL unit of the access unit.";
    AuEndOfSequence, "AU-EOS-ORDER", AccessUnit, Error, Check::Yes, "H.264 §7.4.1.2.3",
        "An end of sequence NAL unit shall follow the primary coded picture; an end of stream NAL unit shall be the last NAL unit.";
    AuBeforeFirstSlice, "AU-BEFORE-SLICE", AccessUnit, Error, Check::Yes, "H.264 §7.4.1.2.3",
        "NAL units of type 0, 12 (filler data) and 20 to 31 shall not precede the first slice of the primary coded picture.";
    AuNoPicture, "AU-NO-PICTURE", AccessUnit, Error, Check::Yes, "H.264 §7.4.1.2.3",
        "Every access unit contains one primary coded picture.";
    SliceOrder, "SLICE-ORDER", AccessUnit, Error, Check::Partly("only the start of each slice is known; a slice that ends early (a hole in the picture) needs the macroblock layer"), "H.264 §A.2.2, §A.2.4, §7.4.1.2.5",
        "Arbitrary slice order is not allowed: the first slice of a picture starts at macroblock 0 and every further slice starts after the previous one.";
    SliceIdrType, "SLICE-IDR-TYPE", AccessUnit, Error, Check::Yes, "H.264 §7.4.3 (slice_type)",
        "The slices of an IDR picture are I or SI slices.";
    SliceIdrFrameNum, "SLICE-IDR-FRAME-NUM", AccessUnit, Error, Check::Yes, "H.264 §7.4.3 (frame_num)",
        "frame_num of an IDR picture shall be 0.";
    FrameNumGap, "FRAME-NUM-GAP", AccessUnit, Error, Check::Yes, "H.264 §7.4.3 (frame_num)",
        "With gaps_in_frame_num_value_allowed_flag 0, frame_num is PrevRefFrameNum or (PrevRefFrameNum + 1) % MaxFrameNum.";
    FieldUnpaired, "FIELD-UNPAIRED", AccessUnit, Cable, Check::Yes, "SCTE 128-1 §7.2.1.3; H.264 §3.29, §3.30",
        "The stream shall not contain non-paired fields: every coded field is followed by the field of opposite parity with the same frame_num, both reference or both non-reference.";
    PocIdrZero, "POC-IDR-ZERO", AccessUnit, Error, Check::Yes, "H.264 §8.2.1",
        "For an IDR frame Min(TopFieldOrderCnt, BottomFieldOrderCnt) shall be 0, for an IDR field its order count shall be 0.";
    PocRange, "POC-RANGE", AccessUnit, Error, Check::Partly("DiffPicOrderCnt is checked between the pictures of a group, not between every reference pair"), "H.264 §8.2.1",
        "TopFieldOrderCnt, BottomFieldOrderCnt and the derived values shall lie in −2^31 to 2^31 − 1, and DiffPicOrderCnt() in −2^15 to 2^15 − 1.";
    PocDuplicate, "POC-DUPLICATE", AccessUnit, Error, Check::Partly("compared with the last 64 pictures of the coded video sequence"), "H.264 §8.2.1 (listO)",
        "Within a coded video sequence no two frames or fields share a TopFieldOrderCnt, nor a BottomFieldOrderCnt, and a bottom count equals a top count only within one frame.";

    SpsChange, "SPS-CHANGE", ParameterSets, Error, Check::Yes, "H.264 §7.4.1.2.1",
        "An SPS with the id of the active SPS shall have the same content, except at the start of a new coded video sequence (an IDR access unit).";
    PpsChange, "PPS-CHANGE", ParameterSets, Cable, Check::Yes, "SCTE 128-1 §7.2.1.3",
        "Between two SRAPs the content of a picture parameter set with a given pic_parameter_set_id shall not change.";
    SpsCrop, "SPS-CROP", ParameterSets, Error, Check::Yes, "H.264 §7.4.2.1.1",
        "The frame cropping rectangle shall lie inside the coded frame.";
    SpsRefFrames, "SPS-REF-FRAMES", ParameterSets, Error, Check::Yes, "H.264 §7.4.2.1.1",
        "max_num_ref_frames shall be at most MaxDpbFrames.";
    VuiBuffering, "VUI-BUFFERING", ParameterSets, Error, Check::Yes, "H.264 §E.2.1",
        "max_dec_frame_buffering shall be at least max_num_ref_frames; max_num_reorder_frames shall be at most max_dec_frame_buffering.";
    VuiTimingZero, "VUI-TIMING-ZERO", ParameterSets, Error, Check::Yes, "H.264 §E.2.1",
        "num_units_in_tick and time_scale shall be greater than 0.";
    VuiLowDelayTiming, "VUI-LOW-DELAY-TIMING", ParameterSets, Cable, Check::Yes, "H.222.0 §2.14.1",
        "A sequence with low_delay_hrd_flag 1 shall have timing_info_present_flag 1.";
    VuiHrdLengths, "VUI-HRD-LENGTHS", ParameterSets, Error, Check::Yes, "H.264 §E.2.2",
        "When NAL and VCL HRD parameters are both present, their initial_cpb_removal_delay_length_minus1, cpb_removal_delay_length_minus1, dpb_output_delay_length_minus1 and time_offset_length shall be equal.";
    SpsVui, "SPS-VUI", ParameterSets, Cable, Check::Yes, "SCTE 128-1 Table 6",
        "vui_parameters_present_flag shall be 1.";
    SpsGaps, "SPS-GAPS", ParameterSets, Cable, Check::Yes, "SCTE 128-1 Table 6",
        "gaps_in_frame_num_value_allowed_flag shall be 0.";
    VuiAspect, "VUI-ASPECT", ParameterSets, Cable, Check::Yes, "SCTE 128-1 Table 7",
        "aspect_ratio_idc is constrained by Tables 9A to 9C, so aspect_ratio_info_present_flag shall be 1.";
    VuiColor, "VUI-COLOR", ParameterSets, Cable, Check::Yes, "SCTE 128-1 Table 7 and its Note",
        "colour_primaries, transfer_characteristics and matrix_coefficients are used, so colour_description_present_flag shall be 1 (the Note: a used element needs its present flag).";
    VuiColorPreferred, "VUI-COLOR-PREFERRED", ParameterSets, Advisory, Check::Yes, "SCTE 128-1 §7.2.1.2",
        "The preferred color description is BT.709 (1, 1, 1) for 1080 and 720 lines and SMPTE ST 170 (6, 6, 6) for 480 lines.";
    VuiChromaLoc, "VUI-CHROMA-LOC", ParameterSets, Advisory, Check::Yes, "SCTE 128-1 Table 7 and its Note; H.264 §E.2.1",
        "chroma_sample_loc_type_top_field and _bottom_field are listed as used, with no value constraint. Absent, they are inferred to be 0 (H.264 §E.2.1), the MPEG-2 siting; a present value outside 0 to 5 is SPS-SYNTAX.";
    VuiTiming, "VUI-TIMING", ParameterSets, Cable, Check::Yes, "SCTE 128-1 Table 7, Table 11",
        "timing_info_present_flag shall be 1, with time_scale and num_units_in_tick as Table 11 gives them for the frame rate.";
    VuiFixedFrameRate, "VUI-FIXED-FRAME-RATE", ParameterSets, Operational, Check::Yes, "SCTE 128-1 Table 7, §7.2.1.6",
        "fixed_frame_rate_flag shall be 1; 0 signals low delay mode (or still pictures), which a passthrough on a fixed frame grid cannot carry.";

    Profile, "PROFILE", ProfileLevel, Cable, Check::Yes, "SCTE 128-1 §7.2, Table 6; A/72 Part 1 §7",
        "profile_idc shall be 100 (High) or 77 (Main).";
    ProfileConstraintFlags, "PROFILE-CONSTRAINT-FLAGS", ProfileLevel, Cable, Check::Yes, "SCTE 128-1 Table 6",
        "constraint_set0_flag, constraint_set2_flag and constraint_set3_flag shall be 0; constraint_set1_flag shall be 0 for profile_idc 100 and 1 for 77.";
    ProfileReservedBits, "PROFILE-RESERVED-BITS", ProfileLevel, Error, Check::Yes, "H.264 §7.4.2.1.1",
        "reserved_zero_2bits shall be 0.";
    ProfileSpsTools, "PROFILE-SPS-TOOLS", ProfileLevel, Error, Check::Yes, "H.264 §A.2.4",
        "High profile: chroma_format_idc 0 or 1, bit_depth_luma_minus8 and bit_depth_chroma_minus8 0, qpprime_y_zero_transform_bypass_flag 0.";
    ProfilePpsTools, "PROFILE-PPS-TOOLS", ProfileLevel, Error, Check::Yes, "H.264 §A.2.2, §A.2.4",
        "num_slice_groups_minus1 shall be 0 and redundant_pic_cnt_present_flag 0; in the Main profile transform_8x8_mode_flag, pic_scaling_matrix_present_flag and second_chroma_qp_index_offset shall not be present.";
    ProfileSliceTypes, "PROFILE-SLICE-TYPES", ProfileLevel, Error, Check::Yes, "H.264 §A.2.2, §A.2.4",
        "Only I, P and B slices may be present.";
    Chroma420, "CHROMA-420", ProfileLevel, Cable, Check::Yes, "SCTE 128-1 Table 6",
        "chroma_format_idc shall be 1 (4:2:0).";
    Level, "LEVEL", ProfileLevel, Cable, Check::Yes, "SCTE 128-1 §7.2",
        "level_idc shall be 30, 40 or 42.";
    LevelFrameSize, "LEVEL-FRAME-SIZE", ProfileLevel, Error, Check::Yes, "H.264 §A.3.1 e–g, §A.3.2 c–e",
        "PicWidthInMbs × FrameHeightInMbs shall be at most MaxFS, and each at most Sqrt(8 × MaxFS).";
    LevelDpb, "LEVEL-DPB", ProfileLevel, Error, Check::Yes, "H.264 §A.3.1 h, §A.3.2 f",
        "max_dec_frame_buffering shall be at most MaxDpbFrames = Min(MaxDpbMbs / (PicWidthInMbs × FrameHeightInMbs), 16).";
    LevelMbps, "LEVEL-MBPS", ProfileLevel, Error, Check::Yes, "H.264 §A.3.1 a, §A.3.2 a",
        "The removal times of consecutive access units shall be at least Max(PicSizeInMbs ÷ MaxMBPS, fR) apart.";
    LevelAuSize, "LEVEL-AU-SIZE", ProfileLevel, Error, Check::Yes, "H.264 §A.3.1 c–d, §A.3.3 i–j",
        "An access unit shall have at most 384 × MaxMBPS × (tr(n) − tr(n − 1)) ÷ MinCR bytes (for the first, 384 × Max(PicSizeInMbs, fR × MaxMBPS) ÷ MinCR).";
    LevelSlices, "LEVEL-SLICES", ProfileLevel, Error, Check::Yes, "H.264 §A.3.3 a–b",
        "A picture shall have at most MaxMBPS × (tr(n) − tr(n − 1)) ÷ SliceRate slices (for the first, Max(PicSizeInMbs, fR × MaxMBPS) ÷ SliceRate).";
    LevelDirect8x8, "LEVEL-DIRECT-8X8", ProfileLevel, Error, Check::Yes, "H.264 §A.3.3 c, Table A-4",
        "direct_8x8_inference_flag shall be 1 at level 3 and above.";
    LevelFrameMbsOnly, "LEVEL-FRAME-MBS-ONLY", ProfileLevel, Error, Check::Yes, "H.264 §A.3.3 d, Table A-4",
        "frame_mbs_only_flag shall be 1 at levels 1 to 2 and 4.2 and above.";
    LevelHrd, "LEVEL-HRD", ProfileLevel, Error, Check::Yes, "H.264 §A.3.1 i–j, §A.3.3 g–h",
        "For at least one SchedSelIdx, BitRate ≤ factor × MaxBR and CpbSize ≤ factor × MaxCPB (factor 1000/1200 for Main VCL/NAL, 1250/1500 for High).";
    LevelMotionVectors, "LEVEL-MV", ProfileLevel, Error, Check::No(NO_MB), "H.264 §A.3.1 k–m, §A.3.2 g–i, §A.3.3 e",
        "Motion vector ranges, motion vectors per two macroblocks and bi-prediction sizes stay within the level limits.";
    LevelMbBits, "LEVEL-MB-BITS", ProfileLevel, Error, Check::No(NO_MB), "H.264 §A.3.1 n, §A.3.2 j",
        "No macroblock has more than 3200 (Main) or 128 + RawMbBits (High) bits.";

    FormatTable, "FMT-TABLE-9", Format, Cable, Check::Yes, "SCTE 128-1 §7.2.1.5, Tables 9A–9C",
        "The combination of level_idc, picture size, aspect_ratio_idc, frame rate and scan shall be a row of Tables 9A to 9C.";
    FormatCrop1080, "FMT-1080-CROP", Format, Cable, Check::Yes, "SCTE 128-1 §7.2.1.5",
        "1080-line formats are coded as 1088 lines with frame_crop_top_offset 0 and frame_crop_bottom_offset 2 × (1 + frame_mbs_only_flag).";
    FormatRefFrames, "FMT-REF-FRAMES", Format, Cable, Check::Yes, "SCTE 128-1 Table 6, §7.2.1.5",
        "max_num_ref_frames shall be at most MaxFrameBuffers of the format.";
    FormatDecFrameBuffering, "FMT-DEC-FRAME-BUFFERING", Format, Cable, Check::Yes, "SCTE 128-1 Table 7, §7.2.1.5",
        "max_dec_frame_buffering, when present, shall equal MaxFrameBuffers of the format.";
    FormatDpb, "FMT-DPB", Format, Cable, Check::Implied("bounded by FMT-REF-FRAMES and REORDER-DEPTH, with max_num_reorder_frames inferred as MaxFrameBuffers"), "SCTE 128-1 §7.2.1.5",
        "The stream shall not need more than MaxFrameBuffers frame buffers to output its pictures on time.";
    FormatSizeChange, "FMT-SIZE-CHANGE", Format, Cable, Check::Yes, "SCTE 128-1 §7.2.1.1",
        "Changes of pic_width_in_mbs_minus1 and pic_height_in_map_units_minus1 shall be at least one second apart.";
    FormatChange, "FMT-CHANGE", Format, Advisory, Check::Yes, "SCTE 128-1 §7.2.1.7",
        "Level, vertical size, profile, aspect ratio, frame rate and scan should not change within a program.";
    FormatGrid, "FMT-GRID", Format, Operational, Check::Yes, "operating model",
        "The frame rate the VUI gives equals the output frame grid the caller configured.";

    PicTimingPresence, "SEI-PIC-TIMING", Sei, Error, Check::Yes, "H.264 §D.2.3; SCTE 128-1 §7.2.1.4",
        "With CpbDpbDelaysPresentFlag or pic_struct_present_flag 1, every access unit shall have one picture timing SEI message; otherwise none.";
    PicStruct, "SEI-PIC-STRUCT", Sei, Error, Check::Yes, "H.264 §D.2.3, Table D-1",
        "pic_struct shall agree with field_pic_flag, bottom_field_flag and the field order counts; 7 and 8 need fixed_frame_rate_flag 1; 9 to 15 are reserved.";
    BufferingPeriodPresence, "SEI-BUFFERING-PERIOD", Sei, Error, Check::Yes, "H.264 §D.2.2",
        "With NAL or VCL HRD parameters, every IDR access unit and every access unit with a recovery point SEI shall have a buffering period SEI message; without them, none.";
    BufferingPeriodSps, "SEI-BP-SPS", Sei, Error, Check::Yes, "H.264 §D.2.2",
        "seq_parameter_set_id of a buffering period shall be that of the SPS active for the picture.";
    OutputTiming, "SEI-OUTPUT-TIMING", Sei, Error, Check::Partly("within a group of pictures"), "H.264 §E.2.1 (E-78), §C.2.2",
        "With fixed_frame_rate_flag 1 and picture timing delays, consecutive output times differ by tc × DeltaTfiDivisor (Table E-6).";
    FieldParity, "FIELD-PARITY", Sei, Error, Check::Yes, "H.264 §D.2.3",
        "With fixed_frame_rate_flag 1, the fields output alternate between top and bottom (the lastFieldBottom process).";
    PanScan, "PAN-SCAN", Sei, Advisory, Check::Yes, "SCTE 128-1 §7.2.1.4",
        "The pan-scan rectangle SEI message is optional but not recommended.";

    T35Marker, "T35-MARKER", Captions, Cable, Check::Yes, "SCTE 128-1 §8.2, Table 14",
        "ATSC1_data() ends with marker_bits '1111 1111'.";
    T35Identifier, "T35-IDENTIFIER", Captions, Advisory, Check::Yes, "SCTE 128-1 §8.1.2, Tables 13, 15",
        "Under country 0xB5 and provider 0x0031, user_identifier is GA94 or DTG1 and user_data_type_code is not reserved; receivers discard anything else.";
    CcSyntax, "CC-SYNTAX", Captions, Cable, Check::Yes, "SCTE 128-1 §8.2.2; CTA-708-E §4.3, Table 2",
        "cc_data(): the reserved bits are '1', zero_bit is '0', the byte after cc_count is 0xFF, and every construct starts with '1' and '1111'.";
    Cc608First, "CC-608-FIRST", Captions, Cable, Check::Yes, "CTA-708-E §4.3.1",
        "CEA-608 pairs (cc_type 0 and 1) come before every DTVCC pair (cc_type 2 and 3) in cc_data().";
    CcCount, "CC-COUNT", Captions, Advisory, Check::Yes, "CTA-708-E §4.3.6",
        "cc_count per picture fits the fixed 9600 bit/s: at most ceil(600 × display duration in seconds) constructs.";
    CcPresence, "CC-PRESENCE", Captions, Advisory, Check::Yes, "CTA-708-E §4.3.6",
        "Once captions are present, cc_data() comes with every picture.";
    AfdSyntax, "AFD-SYNTAX", Captions, Cable, Check::Yes, "SCTE 128-1 §8.2.5, Table 18",
        "afd_data(): zero_bit '0', alignment bits '00 0001', reserved '1111' before active_format.";
    AfdReserved, "AFD-RESERVED", Captions, Cable, Check::Yes, "SCTE 128-1 §8.2.6, Table 19",
        "active_format 0001, 0101 to 0111 and 1100 are reserved.";
    AfdNotRecommended, "AFD-NOT-RECOMMENDED", Captions, Advisory, Check::Yes, "SCTE 128-1 §8.2.6",
        "active_format 0010 and 0011 are not recommended.";
    BarSyntax, "BAR-SYNTAX", Captions, Cable, Check::Yes, "SCTE 128-1 §8.2.3, Table 16",
        "bar_data(): bars in pairs (top with bottom, or left with right, never both pairs), marker_bits '11', reserved '1111'.";
    BarPanScan, "BAR-PAN-SCAN", Captions, Cable, Check::Yes, "SCTE 128-1 §8.2.3",
        "When bar_data() is present, the pan-scan rectangle SEI message shall not be present.";

    SrapStart, "SRAP-START", RandomAccess, Cable, Check::Yes, "SCTE 128-2 §6.4.1; A/72 Part 1 §7.1.3",
        "Each group of pictures begins with an SRAP access unit, whose picture is an I or IDR picture.";
    SrapParameterSets, "SRAP-PARAMS", RandomAccess, Cable, Check::Yes, "SCTE 128-2 §6.4.1; SCTE 128-1 §7.2.1.1",
        "An SRAP access unit includes exactly one SPS, the active one (with VUI), and the PPS its picture uses.";
    SrapOrder, "SRAP-ORDER", RandomAccess, Cable, Check::Yes, "SCTE 128-2 §6.4.1",
        "In an SRAP access unit the SPS shall precede every SEI NAL unit.";
    SrapInterval, "SRAP-INTERVAL", RandomAccess, Cable, Check::Yes, "SCTE 128-2 §6.4.2.3",
        "The decoding times of successive SRAP pictures shall be at most one second apart, with less than two pictures of slack.";
    SrapInitialDelay, "SRAP-INITIAL-DELAY", RandomAccess, Cable, Check::Yes, "SCTE 128-2 §6.4.2.2",
        "The initial video buffering delay (initial_cpb_removal_delay of the SRAP's buffering period) shall be at most 3 s.";
    SrapInitialDelayFast, "SRAP-INITIAL-DELAY-FAST", RandomAccess, Advisory, Check::Yes, "SCTE 128-2 §6.4.2.2",
        "For fast channel change the initial video buffering delay should be at most 1 s.";
    SrapPts, "SRAP-PTS", RandomAccess, Advisory, Check::Yes, "SCTE 128-2 §6.4.2.2",
        "For fast channel change PTS of the SRAP picture should be at most its DTS + 0.5 s.";
    SrapReconstruct, "SRAP-RECONSTRUCT", RandomAccess, Cable, Check::Partly("an IDR SRAP satisfies it; for an I SRAP only leading pictures are checked, references of later pictures to pictures before the SRAP need the macroblock layer"), "SCTE 128-2 §6.4.2.2",
        "Every picture with PTS ≥ DTS of the SRAP + 0.5 s is fully reconstructable when decoding starts at the SRAP.";
    GroupOpen, "GROUP-OPEN", RandomAccess, Advisory, Check::Yes, "operating model; H.264 §D.2.8",
        "A group that starts with a non-IDR I picture and no recovery point SEI (recovery_frame_cnt 0, exact_match_flag 1) may refer to pictures before it: switching into passthrough there is not known to be clean (GroupVerdict::entry says so; inside a passthrough run it does not matter).";

    ReorderDepth, "REORDER-DEPTH", Order, Error, Check::Yes, "H.264 §E.2.1",
        "No frame shall be preceded in decoding order and followed in output order by more than max_num_reorder_frames frames (inferred as MaxDpbFrames when absent).";
    GroupOutputOrder, "GROUP-OUTPUT-ORDER", Order, Operational, Check::Yes, "operating model",
        "No picture of a group is output before a picture of the previous group, so groups can be released one at a time.";
    TimestampOrder, "PTS-DTS", Order, Operational, Check::Yes, "H.222.0 §2.14.3.1; operating model",
        "The caller's presentation time of each access unit is not before its decoding time, and decoding times increase.";

    HrdOverflow, "HRD-OVERFLOW", Hrd, Error, Check::Yes, "H.264 §C.3 item 2",
        "The CPB shall never overflow.";
    HrdUnderflow, "HRD-UNDERFLOW", Hrd, Error, Check::Yes, "H.264 §C.3 item 3",
        "With low_delay_hrd_flag 0 the CPB shall never underflow: every access unit has fully arrived at its removal time.";
    HrdInitialDelay, "HRD-INITIAL-DELAY", Hrd, Error, Check::Yes, "H.264 §C.3 item 1 (C-15, C-16)",
        "At each later buffering period, initial_cpb_removal_delay ≤ Ceil(tg,90) (VBR), or between Floor and Ceil of tg,90 (CBR).";
    HrdDelayRange, "HRD-DELAY-RANGE", Hrd, Error, Check::Yes, "H.264 §D.2.2",
        "initial_cpb_removal_delay shall be in 1 to 90000 × (CpbSize ÷ BitRate); the sum with initial_cpb_removal_delay_offset shall be constant within a coded video sequence.";
    HrdGrid, "HRD-GRID", Hrd, Operational, Check::Yes, "H.264 §C.1.2; operating model",
        "The removal times the picture timing SEI gives (tc × cpb_removal_delay after the last buffering period) equal the caller's decoding times.";
    HrdScteRate, "HRD-SCTE-RATE", Hrd, Cable, Check::Yes, "SCTE 128-1 §7.2.1.5, Table 10",
        "BitRate and CpbSize of the NAL HRD shall not exceed 15 Mbit/s and 15 Mbit at level 3.0, 30 Mbit/s and 37.5 Mbit at levels 4.0 and 4.2.";
    HrdParameters, "HRD-PARAMS", Hrd, Advisory, Check::Yes, "H.264 §E.2.1 NOTE 14; H.222.0 §2.14.3.1",
        "Without NAL HRD parameters the stream's CPB conformance cannot be verified from the stream; the verifier uses the parameters configured for it.";
}

/// The catalog as a Markdown table, grouped by scope, with counts.
pub fn markdown() -> String {
    let mut s = String::new();
    let _ = writeln!(s, "## Counts\n");
    let _ = writeln!(
        s,
        "| Scope | error | cable | operational | advisory | Total | Checked |"
    );
    let _ = writeln!(s, "|---|---|---|---|---|---|---|");
    let sev = [
        Severity::Error,
        Severity::Cable,
        Severity::Operational,
        Severity::Advisory,
    ];
    let mut totals = [0usize; 6];
    for scope in Scope::ALL {
        let rules: Vec<RuleInfo> = ALL_RULES
            .iter()
            .map(|r| r.info())
            .filter(|i| i.scope == scope)
            .collect();
        let counts: Vec<usize> = sev
            .iter()
            .map(|v| rules.iter().filter(|i| i.severity == *v).count())
            .collect();
        let checked = rules
            .iter()
            .filter(|i| !matches!(i.check, Check::No(_)))
            .count();
        let _ = writeln!(
            s,
            "| {} | {} | {} | {} | {} | {} | {} |",
            scope.name(),
            counts[0],
            counts[1],
            counts[2],
            counts[3],
            rules.len(),
            checked
        );
        for (k, c) in counts.iter().enumerate() {
            totals[k] += c;
        }
        totals[4] += rules.len();
        totals[5] += checked;
    }
    let _ = writeln!(
        s,
        "| **all** | {} | {} | {} | {} | {} | {} |",
        totals[0], totals[1], totals[2], totals[3], totals[4], totals[5]
    );
    let mut n = 0;
    for scope in Scope::ALL {
        let _ = writeln!(s, "\n## Scope: {}\n", scope.name());
        let _ = writeln!(s, "| # | ID | Severity | Clause | Rule | Checked |");
        let _ = writeln!(s, "|---|---|---|---|---|---|");
        for r in ALL_RULES {
            let i = r.info();
            if i.scope != scope {
                continue;
            }
            n += 1;
            let check = match i.check {
                Check::Yes => "yes".to_string(),
                Check::Partly(t) => format!("partly: {t}"),
                Check::Implied(t) => format!("implied: {t}"),
                Check::No(t) => format!("no: {t}"),
            };
            let _ = writeln!(
                s,
                "| {n} | `{}` | {} | {} | {} | {} |",
                i.id,
                i.severity.name(),
                i.clause,
                i.statement,
                check
            );
        }
    }
    s
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn ids_unique() {
        let mut seen = HashSet::new();
        for r in ALL_RULES {
            assert!(seen.insert(r.info().id), "duplicate {}", r.info().id);
        }
    }

    /// The table in docs/notes/h264-conformance-rules.md is what `markdown()` prints. The
    /// file is outside the crate, so the test passes where it cannot be read (the Nix
    /// sandbox sees only the crate).
    #[test]
    fn rules_doc_matches_catalog() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/notes/h264-conformance-rules.md"
        );
        let Ok(doc) = std::fs::read_to_string(path) else {
            return;
        };
        let marker = "<!-- generated: tb_h264::rules::markdown() -->\n";
        let at = doc.find(marker).expect("marker line");
        let committed = &doc[at + marker.len()..];
        assert!(
            committed == markdown(),
            "docs/notes/h264-conformance-rules.md is out of date: regenerate the table \
             (cargo test -p tb-h264 --lib print_rules -- --ignored --nocapture)"
        );
    }

    #[test]
    #[ignore = "prints the rule table for the doc"]
    #[allow(clippy::print_stdout, reason = "the output is the point")]
    fn print_rules() {
        print!("{}", markdown());
    }
}
