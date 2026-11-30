//! The streaming verifier: access units in, findings out, a verdict for each group of
//! pictures.
//!
//! Feed the access units of a group (an SRAP and everything up to the next one) with
//! [`Verifier::push`], then call [`Verifier::end_group`] before the next group; the verdict
//! is final then. The verifier keeps bounded state: the facts of the current group, the
//! CPB models, a window of picture order counts and a few values of the previous pictures.
//!
//! What it does not do: it does not entropy-decode slice data, so rules on macroblocks,
//! motion vectors and the bits of a macroblock are not checked (see the catalog).

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use crate::au::{AccessUnit, OrderViolation, PictureStructure, primary_pic_type_allows};
use crate::error::ParseError;
use crate::hrd::{Cpb, CpbEvent, HrdModelParams, TICKS_PER_SECOND};
use crate::levels::{
    FORMATS, cpb_br_factors, frame_rate_code, level_limits, max_frame_buffers, table_10, table_11,
};
use crate::nal::NalType;
use crate::order::{OrderKey, order_run};
use crate::pps::Pps;
use crate::rules::{Rule, Severity};
use crate::sei::{CcData, InitialDelay, T35, USER_ID_DTG1, USER_ID_GA94};
use crate::sps::Sps;

/// How the verifier is set up.
#[derive(Debug, Clone)]
pub struct Config {
    /// The output frame grid: ticks (27 MHz) per field. When set, the stream's VUI frame
    /// rate must match it (FMT-GRID).
    pub field_ticks: Option<i64>,
    /// HRD schedules to test instead of the stream's own.
    pub hrd_override: Option<Vec<HrdModelParams>>,
    /// The schedule to test when the stream has no HRD parameters. `None`: SCTE 128-1
    /// Table 10 for the level (VBR), which H.222.0 §2.14.3.1 bounds anyway.
    pub hrd_fallback: Option<HrdModelParams>,
    /// Rules reported as advisory instead of their own severity.
    pub allow: Vec<Rule>,
    /// Messages kept per rule and group (every violation is counted).
    pub max_messages_per_rule: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            field_ticks: None,
            hrd_override: None,
            hrd_fallback: None,
            allow: Vec::new(),
            max_messages_per_rule: 8,
        }
    }
}

/// When an access unit is decoded and presented, in 27 MHz ticks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuTiming {
    /// Decoding time (CPB removal time).
    pub dts: i64,
    /// Presentation time.
    pub pts: i64,
}

/// One violation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// The rule.
    pub rule: Rule,
    /// Its severity for this verifier (advisory if the configuration allows the rule).
    pub severity: Severity,
    /// The access unit (decoding order index of the assembler) it was found at.
    pub au: u64,
    /// What was seen and what is required.
    pub message: String,
}

impl Finding {
    /// The rule's identifier and clause.
    pub fn citation(&self) -> String {
        let i = self.rule.info();
        format!("{} ({})", i.id, i.clause)
    }
}

/// Scan type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scan {
    /// Progressive.
    Progressive,
    /// Interlaced: field pictures, MBAFF frames, or frames shown as two fields.
    Interlaced,
}

/// The facts of the stream an integrator needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamFacts {
    /// profile_idc.
    pub profile_idc: u8,
    /// constraint_set0_flag to constraint_set5_flag and reserved_zero_2bits, as one byte.
    pub constraint_flags: u8,
    /// level_idc.
    pub level_idc: u8,
    /// Width and height after cropping.
    pub size: (u32, u32),
    /// Coded width and height.
    pub coded_size: (u32, u32),
    /// Scan type, as seen in the pictures so far.
    pub scan: Scan,
    /// Field pictures seen.
    pub field_pictures: bool,
    /// MBAFF frames seen.
    pub mbaff: bool,
    /// Frame rate (numerator, denominator) from the VUI: time_scale ÷ (2 × num_units_in_tick).
    pub frame_rate: Option<(u64, u64)>,
    /// fixed_frame_rate_flag.
    pub fixed_frame_rate: bool,
    /// aspect_ratio_idc.
    pub aspect_ratio_idc: Option<u8>,
    /// BitRate of the first NAL HRD schedule (else VCL), bit/s.
    pub bit_rate: Option<u64>,
    /// CpbSize of the first NAL HRD schedule (else VCL), bits.
    pub cpb_size: Option<u64>,
    /// cbr_flag of that schedule.
    pub cbr: Option<bool>,
    /// max_num_reorder_frames in effect (inferred when absent).
    pub max_num_reorder_frames: u32,
    /// max_dec_frame_buffering in effect (inferred when absent).
    pub max_dec_frame_buffering: u32,
    /// pic_struct_present_flag.
    pub pic_struct_present: bool,
    /// CABAC (entropy_coding_mode_flag of the active PPS).
    pub cabac: bool,
    /// A/53 captions (cc_data) seen.
    pub captions: bool,
    /// AFD seen.
    pub afd: bool,
    /// Bar data seen.
    pub bar_data: bool,
}

/// How cleanly a group can be entered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entry {
    /// The group starts with an IDR picture.
    Idr,
    /// A non-IDR I picture with a recovery point SEI that says output is exact from it.
    RecoveryPoint,
    /// A non-IDR I picture without that assurance.
    OpenI,
    /// The group does not start with an I or IDR picture.
    NotRandomAccess,
}

/// The verdict on one group of pictures.
#[derive(Debug, Clone)]
pub struct GroupVerdict {
    /// Index of the first access unit.
    pub first_au: u64,
    /// Number of access units.
    pub au_count: usize,
    /// The findings kept (at most `max_messages_per_rule` per rule).
    pub findings: Vec<Finding>,
    /// Number of violations of each rule.
    pub counts: HashMap<Rule, u64>,
    /// How the group can be entered.
    pub entry: Entry,
    /// The reorder depth of the group, in frames.
    pub reorder_depth: u32,
    /// The stream facts at the end of the group.
    pub facts: Option<StreamFacts>,
}

impl GroupVerdict {
    /// True if nothing but advisory findings: the group may be passed through.
    pub fn passable(&self) -> bool {
        self.findings
            .iter()
            .all(|f| f.severity == Severity::Advisory)
    }

    /// The findings that block passthrough.
    pub fn blocking(&self) -> impl Iterator<Item = &Finding> {
        self.findings
            .iter()
            .filter(|f| f.severity != Severity::Advisory)
    }
}

/// (profile_idc, level_idc, height, aspect_ratio_idc, VUI timing): what should not change
/// within a program (SCTE 128-1 §7.2.1.7).
type FormatKey = (u8, u8, u32, Option<u8>, Option<(u32, u32)>);

/// What the group keeps of each access unit.
#[derive(Debug, Clone)]
struct GroupAu {
    index: u64,
    timing: AuTiming,
    key: Option<OrderKey>,
    structure: Option<PictureStructure>,
    top: Option<i64>,
    bottom: Option<i64>,
    pic_struct: Option<u8>,
    dpb_output_delay: Option<u32>,
    captions: bool,
    idr: bool,
}

/// The streaming verifier.
#[derive(Debug)]
pub struct Verifier {
    cfg: Config,
    findings: Vec<Finding>,
    counts: HashMap<Rule, u64>,
    group: Vec<GroupAu>,
    /// The first access unit of the group (for SRAP checks).
    group_entry: Entry,
    // Stream state.
    checked_sps: Option<Arc<Sps>>,
    checked_pps: Option<Arc<Pps>>,
    active_sps: Option<Arc<Sps>>,
    prev_ref_frame_num: Option<u32>,
    open_field: Option<(u64, u32, bool, bool)>,
    poc_window: VecDeque<(Option<i64>, Option<i64>, u64)>,
    last_size: Option<((u32, u32), i64)>,
    last_format: Option<FormatKey>,
    cpbs: Vec<Cpb>,
    cpb_sps: Option<Arc<Sps>>,
    cpb_type_one: bool,
    bp_sums: Option<Vec<u64>>,
    last_bp_dts: Option<i64>,
    prev_au: Option<(i64, u64)>,
    first_au_seen: bool,
    last_field_bottom: Option<bool>,
    last_output_poc: Option<i64>,
    captions_seen: bool,
    afd_seen: bool,
    bars_seen: bool,
    scan_interlaced: bool,
    field_seen: bool,
    mbaff_seen: bool,
}

impl Verifier {
    /// A verifier with this configuration.
    pub fn new(cfg: Config) -> Self {
        Self {
            cfg,
            findings: Vec::new(),
            counts: HashMap::new(),
            group: Vec::new(),
            group_entry: Entry::NotRandomAccess,
            checked_sps: None,
            checked_pps: None,
            active_sps: None,
            prev_ref_frame_num: None,
            open_field: None,
            poc_window: VecDeque::new(),
            last_size: None,
            last_format: None,
            cpbs: Vec::new(),
            cpb_sps: None,
            cpb_type_one: false,
            bp_sums: None,
            last_bp_dts: None,
            prev_au: None,
            first_au_seen: false,
            last_field_bottom: None,
            last_output_poc: None,
            captions_seen: false,
            afd_seen: false,
            bars_seen: false,
            scan_interlaced: false,
            field_seen: false,
            mbaff_seen: false,
        }
    }

    fn emit(&mut self, rule: Rule, au: u64, message: impl FnOnce() -> String) {
        let n = self.counts.entry(rule).or_insert(0);
        *n += 1;
        if (*n as usize) <= self.cfg.max_messages_per_rule {
            let severity = if self.cfg.allow.contains(&rule) {
                Severity::Advisory
            } else {
                rule.info().severity
            };
            self.findings.push(Finding {
                rule,
                severity,
                au,
                message: message(),
            });
        }
    }

    /// The stream facts, once a picture with an SPS has been seen.
    pub fn facts(&self) -> Option<StreamFacts> {
        let sps = self.active_sps.as_ref()?;
        let vui = sps.vui.as_ref();
        let hrd = sps.nal_hrd().or(sps.vcl_hrd());
        let sched = hrd.and_then(|h| h.schedules.first());
        let (reorder, dec) = effective_buffering(sps);
        Some(StreamFacts {
            profile_idc: sps.profile_idc,
            constraint_flags: sps.constraint_flags,
            level_idc: sps.level_idc,
            size: sps.cropped_size(),
            coded_size: sps.coded_size(),
            scan: if self.scan_interlaced {
                Scan::Interlaced
            } else {
                Scan::Progressive
            },
            field_pictures: self.field_seen,
            mbaff: self.mbaff_seen,
            frame_rate: frame_rate(sps),
            fixed_frame_rate: vui.is_some_and(|v| v.fixed_frame_rate),
            aspect_ratio_idc: vui.and_then(|v| v.aspect_ratio_idc),
            bit_rate: sched.map(|s| s.bit_rate),
            cpb_size: sched.map(|s| s.cpb_size),
            cbr: sched.map(|s| s.cbr),
            max_num_reorder_frames: reorder,
            max_dec_frame_buffering: dec,
            pic_struct_present: sps.pic_struct_present(),
            cabac: self
                .checked_pps
                .as_ref()
                .is_some_and(|p| p.entropy_coding_mode),
            captions: self.captions_seen,
            afd: self.afd_seen,
            bar_data: self.bars_seen,
        })
    }

    /// Verifies the next access unit in decoding order. Returns the findings it caused (they
    /// are also part of the group's verdict).
    pub fn push(&mut self, au: &AccessUnit, timing: AuTiming) -> Vec<Finding> {
        let start = self.findings.len();
        let first_of_group = self.group.is_empty();
        let i = au.index;

        self.check_nals(au);
        self.check_structure(au);
        if let Some(sps) = au.sps.clone() {
            self.check_sps(&sps, au);
            self.active_sps = Some(sps);
        }
        if let Some(pps) = au.pps.clone() {
            self.check_pps(&pps, au);
        }
        self.check_param_changes(au, first_of_group);
        self.check_picture(au, timing);
        self.check_sei(au);
        self.check_level_timing(au, timing);
        self.check_hrd(au, timing);
        if first_of_group {
            self.check_srap(au, timing);
        }
        if let Some((prev_dts, _)) = self.prev_au
            && timing.dts <= prev_dts
        {
            self.emit(Rule::TimestampOrder, i, || {
                format!(
                    "decoding time {} is not after the previous one, {}",
                    timing.dts, prev_dts
                )
            });
        }
        if timing.pts < timing.dts {
            self.emit(Rule::TimestampOrder, i, || {
                format!(
                    "presentation time {} is before decoding time {}",
                    timing.pts, timing.dts
                )
            });
        }
        let size = au.annex_b_size();
        self.prev_au = Some((timing.dts, size));
        self.first_au_seen = true;

        let p = au.picture.as_ref();
        let captions = au.sei.captions().next().is_some();
        self.group.push(GroupAu {
            index: i,
            timing,
            key: OrderKey::of(au),
            structure: p.map(|p| p.structure),
            top: p.and_then(|p| p.poc.top),
            bottom: p.and_then(|p| p.poc.bottom),
            pic_struct: au.sei.pic_timing.and_then(|t| t.pic_struct),
            dpb_output_delay: au.sei.pic_timing.and_then(|t| t.delays).map(|d| d.1),
            captions,
            idr: au.is_idr(),
        });
        self.findings[start..].to_vec()
    }

    /// Closes the current group and returns its verdict. `next_dts` is the decoding time of
    /// the next group's first access unit (the next SRAP), if known; it bounds the SRAP
    /// interval.
    pub fn end_group(&mut self, next_dts: Option<i64>) -> GroupVerdict {
        self.check_group(next_dts);
        let group = std::mem::take(&mut self.group);
        let keys: Vec<OrderKey> = group.iter().filter_map(|g| g.key).collect();
        let reorder_depth = order_run(&keys).reorder_depth;
        let verdict = GroupVerdict {
            first_au: group.first().map_or(0, |g| g.index),
            au_count: group.len(),
            findings: std::mem::take(&mut self.findings),
            counts: std::mem::take(&mut self.counts),
            entry: self.group_entry,
            reorder_depth,
            facts: self.facts(),
        };
        self.group_entry = Entry::NotRandomAccess;
        verdict
    }

    // ---- NAL units and access unit structure -------------------------------------------

    fn check_nals(&mut self, au: &AccessUnit) {
        let i = au.index;
        for (k, nal) in au.nals.iter().enumerate() {
            let t = nal.nal_type();
            if t.is_reserved() {
                self.emit(Rule::NalReserved, i, || {
                    format!("NAL unit {k} has nal_unit_type {} (reserved)", t.0)
                });
            } else if matches!(t.0, 2..=4) {
                self.emit(Rule::NalPartitions, i, || {
                    format!(
                        "NAL unit {k} is a slice data partition (nal_unit_type {}); Main and High allow none",
                        t.0
                    )
                });
            } else if t.is_unspecified() || matches!(t.0, 13..=16 | 19..=21) {
                self.emit(Rule::NalUnexpected, i, || {
                    format!("NAL unit {k} has nal_unit_type {} ({})", t.0, t.name())
                });
            }
        }
        for p in &au.problems {
            let (rule, what) = match (&p.error, p.nal_type) {
                (ParseError::ForbiddenZeroBit, _) => (Rule::NalForbiddenBit, "NAL unit"),
                (ParseError::Emulation { .. }, _) => (Rule::NalEmulation, "NAL unit"),
                (ParseError::MissingParameterSet { .. }, _) => {
                    (Rule::ParameterSetMissing, "reference")
                }
                (_, NalType::SPS) => (Rule::SpsSyntax, "SPS"),
                (_, NalType::PPS) => (Rule::PpsSyntax, "PPS"),
                (_, NalType::SEI) => (Rule::SeiSyntax, "SEI"),
                (_, NalType::AUD) => (Rule::AudSyntax, "access unit delimiter"),
                _ => (Rule::SliceHeaderSyntax, "slice header"),
            };
            let (k, e) = (p.nal_index, p.error.clone());
            self.emit(rule, i, || format!("{what} in NAL unit {k}: {e}"));
        }
    }

    fn check_structure(&mut self, au: &AccessUnit) {
        let i = au.index;
        for v in &au.order_violations {
            let (rule, msg) = match v {
                OrderViolation::AudNotFirst => (
                    Rule::AuDelimiterFirst,
                    "an access unit delimiter is not the first NAL unit".to_string(),
                ),
                OrderViolation::MultipleAud => (
                    Rule::AuDelimiterFirst,
                    "more than one access unit delimiter".to_string(),
                ),
                OrderViolation::SeiAfterPicture => (
                    Rule::AuSeiOrder,
                    "an SEI NAL unit follows the slices".to_string(),
                ),
                OrderViolation::BufferingPeriodNotFirst => (
                    Rule::AuBufferingPeriodFirst,
                    "a buffering period is not the first message of the first SEI NAL unit"
                        .to_string(),
                ),
                OrderViolation::EndOfSequenceBeforePicture => (
                    Rule::AuEndOfSequence,
                    "a slice follows the end of sequence NAL unit".to_string(),
                ),
                OrderViolation::EndOfStreamNotLast => (
                    Rule::AuEndOfSequence,
                    "a NAL unit follows the end of stream NAL unit".to_string(),
                ),
                OrderViolation::BeforeFirstSlice(t) => (
                    Rule::AuBeforeFirstSlice,
                    format!(
                        "a NAL unit of type {} ({}) precedes the first slice",
                        t.0,
                        t.name()
                    ),
                ),
                OrderViolation::RedundantBeforePrimary => (
                    Rule::ProfilePpsTools,
                    "a redundant coded picture precedes the primary coded picture".to_string(),
                ),
            };
            self.emit(rule, i, || msg);
        }
        if !au.starts_with_aud() {
            let first = au.nals.first().map(|n| n.nal_type().name()).unwrap_or("");
            self.emit(Rule::AuDelimiter, i, || {
                format!("no access unit delimiter: the access unit starts with {first}; required: AUD first in every access unit")
            });
        }
        let has_vcl = au.nals.iter().any(|n| n.nal_type().is_vcl());
        if !has_vcl {
            self.emit(Rule::AuNoPicture, i, || {
                let types: Vec<&str> = au.nals.iter().map(|n| n.nal_type().name()).collect();
                format!(
                    "the access unit has no slice (NAL units: {}); required: one primary coded picture",
                    types.join(", ")
                )
            });
        }
        if let (Some(ppt), Some(p)) = (au.aud, &au.picture)
            && !primary_pic_type_allows(ppt, &p.slice_types)
        {
            let letters = p.slice_types.letters();
            self.emit(Rule::AuDelimiterType, i, || {
                format!(
                    "primary_pic_type {ppt} but the picture has {letters} slices; required: primary_pic_type {} or larger",
                    p.slice_types.primary_pic_type()
                )
            });
        }
    }

    // ---- Parameter sets ------------------------------------------------------------------

    fn check_sps(&mut self, sps: &Arc<Sps>, au: &AccessUnit) {
        if self
            .checked_sps
            .as_ref()
            .is_some_and(|s| Arc::ptr_eq(s, sps) || **s == **sps)
        {
            return;
        }
        // A new SPS content became active.
        self.checked_sps = Some(sps.clone());
        self.cpb_sps = None;
        let i = au.index;
        let s = sps.as_ref();
        let pid = s.profile_idc;
        if pid != 100 && pid != 77 {
            self.emit(Rule::Profile, i, || {
                format!("profile_idc {pid}; required: 100 (High) or 77 (Main)")
            });
        }
        let cs = |n| u8::from(s.constraint_set(n));
        let want1 = u8::from(pid == 77);
        if cs(0) != 0 || cs(2) != 0 || cs(3) != 0 || (matches!(pid, 77 | 100) && cs(1) != want1) {
            self.emit(Rule::ProfileConstraintFlags, i, || {
                format!(
                    "constraint_set0..3_flag = {}{}{}{} with profile_idc {pid}; required: 0{}00",
                    cs(0),
                    cs(1),
                    cs(2),
                    cs(3),
                    want1
                )
            });
        }
        if s.reserved_zero_2bits() != 0 {
            self.emit(Rule::ProfileReservedBits, i, || {
                format!(
                    "reserved_zero_2bits = {}; required: 0",
                    s.reserved_zero_2bits()
                )
            });
        }
        if pid == 100
            && (s.chroma_format_idc > 1
                || s.bit_depth_luma_minus8 != 0
                || s.bit_depth_chroma_minus8 != 0
                || s.qpprime_y_zero_transform_bypass)
        {
            self.emit(Rule::ProfileSpsTools, i, || {
                format!(
                    "High profile SPS with chroma_format_idc {}, bit_depth_luma_minus8 {}, bit_depth_chroma_minus8 {}, qpprime_y_zero_transform_bypass_flag {}; required: at most 1, 0, 0, 0",
                    s.chroma_format_idc,
                    s.bit_depth_luma_minus8,
                    s.bit_depth_chroma_minus8,
                    u8::from(s.qpprime_y_zero_transform_bypass)
                )
            });
        }
        if s.chroma_format_idc != 1 {
            self.emit(Rule::Chroma420, i, || {
                format!(
                    "chroma_format_idc {}; required: 1 (4:2:0)",
                    s.chroma_format_idc
                )
            });
        }
        if !matches!(s.level_idc, 30 | 40 | 42) {
            self.emit(Rule::Level, i, || {
                format!("level_idc {}; required: 30, 40 or 42", s.level_idc)
            });
        }
        if !s.crop_valid() {
            self.emit(Rule::SpsCrop, i, || {
                format!(
                    "cropping {:?} (left, right, top, bottom) does not fit the {}×{} frame",
                    s.crop.unwrap_or_default(),
                    s.coded_size().0,
                    s.coded_size().1
                )
            });
        }
        let limits = level_limits(pid, s.level_idc, s.constraint_set(3));
        let frame_mbs = s.frame_size_in_mbs();
        let max_dpb_frames = limits.map(|l| (l.max_dpb_mbs / frame_mbs.max(1)).min(16));
        if let Some(l) = limits {
            let side = isqrt(l.max_fs * 8);
            let w = u64::from(s.pic_width_in_mbs);
            let h = u64::from(s.frame_height_in_mbs());
            if frame_mbs > l.max_fs || w > side || h > side {
                self.emit(Rule::LevelFrameSize, i, || {
                    format!(
                        "{w}×{h} macroblocks ({frame_mbs}) at level_idc {}; required: at most {} macroblocks and {side} per side",
                        s.level_idc, l.max_fs
                    )
                });
            }
            if l.direct_8x8_required && !s.direct_8x8_inference {
                self.emit(Rule::LevelDirect8x8, i, || {
                    format!(
                        "direct_8x8_inference_flag 0 at level_idc {}; required: 1",
                        s.level_idc
                    )
                });
            }
            if l.frame_mbs_only_required && !s.frame_mbs_only {
                self.emit(Rule::LevelFrameMbsOnly, i, || {
                    format!(
                        "frame_mbs_only_flag 0 at level_idc {}; required: 1",
                        s.level_idc
                    )
                });
            }
            self.check_level_hrd(s, l, pid, i);
        }
        if let Some(mdf) = max_dpb_frames
            && u64::from(s.max_num_ref_frames) > mdf
        {
            self.emit(Rule::SpsRefFrames, i, || {
                format!(
                    "max_num_ref_frames {}; required: at most MaxDpbFrames {mdf}",
                    s.max_num_ref_frames
                )
            });
        }
        if s.gaps_in_frame_num_allowed {
            self.emit(Rule::SpsGaps, i, || {
                "gaps_in_frame_num_value_allowed_flag 1; required: 0".to_string()
            });
        }
        let Some(vui) = s.vui.as_ref() else {
            self.emit(Rule::SpsVui, i, || {
                "vui_parameters_present_flag 0; required: 1".to_string()
            });
            return;
        };
        if let Some(r) = vui.restriction {
            if r.max_dec_frame_buffering < s.max_num_ref_frames
                || r.max_num_reorder_frames > r.max_dec_frame_buffering
            {
                self.emit(Rule::VuiBuffering, i, || {
                    format!(
                        "max_num_ref_frames {}, max_dec_frame_buffering {}, max_num_reorder_frames {}; required: ref ≤ dec_frame_buffering ≥ reorder",
                        s.max_num_ref_frames, r.max_dec_frame_buffering, r.max_num_reorder_frames
                    )
                });
            }
            if let Some(mdf) = max_dpb_frames
                && u64::from(r.max_dec_frame_buffering) > mdf
            {
                self.emit(Rule::LevelDpb, i, || {
                    format!(
                        "max_dec_frame_buffering {}; required: at most MaxDpbFrames {mdf}",
                        r.max_dec_frame_buffering
                    )
                });
            }
        }
        match vui.timing {
            Some((n, t)) if n == 0 || t == 0 => {
                self.emit(Rule::VuiTimingZero, i, || {
                    format!("num_units_in_tick {n}, time_scale {t}; required: both above 0")
                });
            }
            None => {
                self.emit(Rule::VuiTiming, i, || {
                    "timing_info_present_flag 0; required: 1 with Table 11 values".to_string()
                });
            }
            Some((n, t)) => {
                let code = frame_rate(s).and_then(|(a, b)| frame_rate_code(a, b));
                match code.and_then(table_11) {
                    Some((ts, nu)) if ts == t && nu == n => {}
                    Some((ts, nu)) => self.emit(Rule::VuiTiming, i, || {
                        format!(
                            "time_scale {t}, num_units_in_tick {n}; required for this frame rate: {ts}, {nu} (Table 11)"
                        )
                    }),
                    None => self.emit(Rule::VuiTiming, i, || {
                        format!(
                            "time_scale {t}, num_units_in_tick {n} give {} frames/s, not a Table 11 rate (23.976, 24, 29.97, 30, 59.94, 60)",
                            fmt_rate(frame_rate(s))
                        )
                    }),
                }
                if let (Some(field), Some(rate)) = (self.cfg.field_ticks, frame_rate(s)) {
                    // field period = den / (2 num) seconds.
                    let want = i128::from(TICKS_PER_SECOND) * i128::from(rate.1);
                    let got = i128::from(field) * 2 * i128::from(rate.0);
                    if want != got {
                        self.emit(Rule::FormatGrid, i, || {
                            format!(
                                "the VUI gives {} frames/s; the output grid has {field} ticks per field",
                                fmt_rate(Some(rate))
                            )
                        });
                    }
                }
            }
        }
        if !vui.fixed_frame_rate {
            self.emit(Rule::VuiFixedFrameRate, i, || {
                "fixed_frame_rate_flag 0 (low delay mode); required: 1".to_string()
            });
        }
        if vui.low_delay_hrd == Some(true) && vui.timing.is_none() {
            self.emit(Rule::VuiLowDelayTiming, i, || {
                "low_delay_hrd_flag 1 without timing information".to_string()
            });
        }
        if let (Some(a), Some(b)) = (&vui.nal_hrd, &vui.vcl_hrd)
            && (a.initial_cpb_removal_delay_length != b.initial_cpb_removal_delay_length
                || a.cpb_removal_delay_length != b.cpb_removal_delay_length
                || a.dpb_output_delay_length != b.dpb_output_delay_length
                || a.time_offset_length != b.time_offset_length)
        {
            self.emit(Rule::VuiHrdLengths, i, || {
                "the NAL and VCL HRD parameters have different delay field lengths".to_string()
            });
        }
        if vui.aspect_ratio_idc.is_none() {
            self.emit(Rule::VuiAspect, i, || {
                "aspect_ratio_info_present_flag 0; required: 1".to_string()
            });
        }
        match vui.colour {
            None => self.emit(Rule::VuiColor, i, || {
                "colour_description_present_flag 0; required: 1".to_string()
            }),
            Some(c) => {
                let (_, h) = s.cropped_size();
                let want = if h >= 720 { (1, 1, 1) } else { (6, 6, 6) };
                if c != want {
                    self.emit(Rule::VuiColorPreferred, i, || {
                        format!(
                            "colour_primaries, transfer_characteristics, matrix_coefficients = {c:?}; preferred for {h} lines: {want:?}"
                        )
                    });
                }
            }
        }
        if vui.chroma_loc.is_none() {
            self.emit(Rule::VuiChromaLoc, i, || {
                "chroma_loc_info_present_flag 0: chroma_sample_loc_type inferred as 0 (H.264 §E.2.1)"
                    .to_string()
            });
        }
        // SCTE Table 9 format rows that depend only on the SPS.
        let (w, h) = s.cropped_size();
        if h == 1080 {
            let want = 2 * (1 + u32::from(s.frame_mbs_only));
            let (_, _, t, b) = s.crop.unwrap_or_default();
            if s.coded_size().1 != 1088 || t != 0 || b != want {
                self.emit(Rule::FormatCrop1080, i, || {
                    format!(
                        "1080 lines coded as {} with frame_crop_top_offset {t}, frame_crop_bottom_offset {b}; required: 1088, 0, {want}",
                        s.coded_size().1
                    )
                });
            }
        }
        if let Some(mfb) = max_frame_buffers(s.level_idc, w, h) {
            let low_delay = !vui.fixed_frame_rate;
            let max_ref = if low_delay {
                mfb.saturating_sub(1)
            } else {
                mfb
            };
            if s.max_num_ref_frames > max_ref {
                self.emit(Rule::FormatRefFrames, i, || {
                    format!(
                        "max_num_ref_frames {} for {w}×{h} at level_idc {}; required: at most {max_ref}",
                        s.max_num_ref_frames, s.level_idc
                    )
                });
            }
            if let Some(r) = vui.restriction
                && r.max_dec_frame_buffering != mfb
            {
                self.emit(Rule::FormatDecFrameBuffering, i, || {
                    format!(
                        "max_dec_frame_buffering {} for {w}×{h} at level_idc {}; required: {mfb} (MaxFrameBuffers)",
                        r.max_dec_frame_buffering, s.level_idc
                    )
                });
            }
        }
        if let Some(hrd) = s.nal_hrd()
            && let Some((br, cpb)) = table_10(s.level_idc)
        {
            for (k, sc) in hrd.schedules.iter().enumerate() {
                if sc.bit_rate > br || sc.cpb_size > cpb {
                    self.emit(Rule::HrdScteRate, i, || {
                        format!(
                            "NAL HRD schedule {k}: BitRate {} bit/s, CpbSize {} bits; required at level_idc {}: at most {br} and {cpb}",
                            sc.bit_rate, sc.cpb_size, s.level_idc
                        )
                    });
                }
            }
        }
        if s.nal_hrd().is_none() && self.cfg.hrd_override.is_none() {
            self.emit(Rule::HrdParameters, i, || {
                "no NAL HRD parameters; the CPB is checked with the configured schedule".to_string()
            });
        }
        // Changes within the program.
        let key = (
            s.profile_idc,
            s.level_idc,
            h,
            vui.aspect_ratio_idc,
            vui.timing,
        );
        if let Some(prev) = self.last_format
            && prev != key
        {
            self.emit(Rule::FormatChange, i, || {
                format!(
                    "profile, level, height, aspect_ratio_idc or timing changed from {prev:?} to {key:?}"
                )
            });
        }
        self.last_format = Some(key);
    }

    fn check_level_hrd(&mut self, s: &Sps, l: crate::levels::LevelLimits, pid: u8, i: u64) {
        let (vcl_f, nal_f) = cpb_br_factors(pid);
        for (hrd, factor, name) in [(s.vcl_hrd(), vcl_f, "VCL"), (s.nal_hrd(), nal_f, "NAL")] {
            let Some(h) = hrd else { continue };
            let max_br = factor * l.max_br;
            let max_cpb = factor * l.max_cpb;
            if !h
                .schedules
                .iter()
                .any(|sc| sc.bit_rate <= max_br && sc.cpb_size <= max_cpb)
            {
                let first = h.schedules.first().copied();
                self.emit(Rule::LevelHrd, i, || {
                    format!(
                        "{name} HRD: no schedule within BitRate ≤ {max_br} and CpbSize ≤ {max_cpb} at level_idc {} (first: {:?})",
                        s.level_idc,
                        first.map(|f| (f.bit_rate, f.cpb_size))
                    )
                });
            }
        }
    }

    fn check_pps(&mut self, pps: &Arc<Pps>, au: &AccessUnit) {
        if self
            .checked_pps
            .as_ref()
            .is_some_and(|p| Arc::ptr_eq(p, pps) || **p == **pps)
        {
            return;
        }
        self.checked_pps = Some(pps.clone());
        let i = au.index;
        let pid = au.sps.as_ref().map_or(0, |s| s.profile_idc);
        if pps.num_slice_groups != 1 || pps.redundant_pic_cnt_present {
            self.emit(Rule::ProfilePpsTools, i, || {
                format!(
                    "PPS {}: num_slice_groups_minus1 {}, redundant_pic_cnt_present_flag {}; required: 0, 0",
                    pps.id,
                    pps.num_slice_groups - 1,
                    u8::from(pps.redundant_pic_cnt_present)
                )
            });
        }
        if pid == 77 && pps.high.is_some() {
            self.emit(Rule::ProfilePpsTools, i, || {
                format!(
                    "PPS {} of a Main profile stream has transform_8x8_mode_flag and the elements after it",
                    pps.id
                )
            });
        }
    }

    fn check_param_changes(&mut self, au: &AccessUnit, first_of_group: bool) {
        let i = au.index;
        let idr = au.is_idr();
        let active_id = self.active_sps.as_ref().map(|s| s.id);
        for u in &au.sps_sent {
            if u.changed && !idr && Some(u.id) == active_id {
                let id = u.id;
                self.emit(Rule::SpsChange, i, || {
                    format!("SPS {id} changes content in an access unit that is not IDR")
                });
            }
        }
        for u in &au.pps_sent {
            if u.changed && !first_of_group {
                let id = u.id;
                self.emit(Rule::PpsChange, i, || {
                    format!("PPS {id} changes content between SRAPs")
                });
            }
        }
    }

    // ---- The picture ---------------------------------------------------------------------

    fn check_picture(&mut self, au: &AccessUnit, timing: AuTiming) {
        let i = au.index;
        let Some(p) = au.picture.as_ref() else {
            return;
        };
        let Some(sps) = au.sps.clone() else { return };
        let t = p.slice_types;
        if t.si || t.sp {
            self.emit(Rule::ProfileSliceTypes, i, || {
                format!(
                    "the picture has {} slices; required: I, P, B only",
                    t.letters()
                )
            });
        }
        if p.idr && !t.intra_only() {
            self.emit(Rule::SliceIdrType, i, || {
                format!(
                    "IDR picture with {} slices; required: I or SI only",
                    t.letters()
                )
            });
        }
        if p.idr && p.frame_num != 0 {
            let f = p.frame_num;
            self.emit(Rule::SliceIdrFrameNum, i, || {
                format!("IDR picture with frame_num {f}; required: 0")
            });
        }
        if p.first_mbs.first().is_some_and(|&m| m != 0)
            || p.first_mbs.windows(2).any(|w| w[1] <= w[0])
        {
            let mbs: Vec<u32> = p.first_mbs.iter().take(8).copied().collect();
            self.emit(Rule::SliceOrder, i, || {
                format!("slices start at macroblocks {mbs:?}; required: 0 first, then increasing")
            });
        }
        // frame_num gaps (§7.4.3)
        if p.idr {
            self.prev_ref_frame_num = Some(0);
        } else if let Some(prev) = self.prev_ref_frame_num
            && !sps.gaps_in_frame_num_allowed
        {
            let next = (prev + 1) % sps.max_frame_num();
            if p.frame_num != prev && p.frame_num != next {
                let f = p.frame_num;
                self.emit(Rule::FrameNumGap, i, || {
                    format!(
                        "frame_num {f} after PrevRefFrameNum {prev}; required: {prev} or {next}"
                    )
                });
            }
        }
        if p.nal_ref_idc != 0 {
            self.prev_ref_frame_num = Some(if p.mmco5 { 0 } else { p.frame_num });
        }
        // Field pairing.
        if let Some((au0, fnum, _, _)) = self.open_field
            && !p.second_field
        {
            self.emit(Rule::FieldUnpaired, au0, || {
                format!(
                    "the field of access unit {au0} (frame_num {fnum}) has no second field; the next access unit is {}",
                    match p.structure {
                        PictureStructure::Frame | PictureStructure::MbaffFrame => "a frame",
                        _ => "another first field",
                    }
                )
            });
            self.open_field = None;
        }
        if p.second_field {
            self.open_field = None;
        } else if p.structure.is_field() {
            self.open_field = Some((
                i,
                p.frame_num,
                p.structure == PictureStructure::BottomField,
                p.nal_ref_idc != 0,
            ));
        }
        match p.structure {
            PictureStructure::TopField | PictureStructure::BottomField => {
                self.field_seen = true;
                self.scan_interlaced = true;
            }
            PictureStructure::MbaffFrame => {
                self.mbaff_seen = true;
                self.scan_interlaced = true;
            }
            PictureStructure::Frame => {}
        }
        if let (Some(top), Some(bot)) = (p.poc.top, p.poc.bottom)
            && top != bot
        {
            self.scan_interlaced = true;
        }
        if matches!(au.sei.pic_timing.and_then(|t| t.pic_struct), Some(1..=6)) {
            self.scan_interlaced = true;
        }
        // Picture order counts.
        if p.idr && p.poc.pic_order_cnt() != 0 {
            let poc = p.poc;
            self.emit(Rule::PocIdrZero, i, || {
                format!(
                    "IDR picture with TopFieldOrderCnt {:?}, BottomFieldOrderCnt {:?}; required: the smaller is 0",
                    poc.top, poc.bottom
                )
            });
        }
        if !p.poc.in_range() {
            let poc = p.poc;
            self.emit(Rule::PocRange, i, || {
                format!(
                    "order counts {:?}, {:?} exceed 32 bits",
                    poc.top, poc.bottom
                )
            });
        }
        if p.starts_poc_epoch() {
            self.poc_window.clear();
        }
        let pair_of_prev = p.second_field;
        for (k, (t0, b0, au0)) in self.poc_window.iter().enumerate() {
            let last = k + 1 == self.poc_window.len();
            let same_frame = last && pair_of_prev;
            let clash = (p.poc.top.is_some() && p.poc.top == *t0)
                || (p.poc.bottom.is_some() && p.poc.bottom == *b0)
                || (!same_frame
                    && ((p.poc.top.is_some() && p.poc.top == *b0)
                        || (p.poc.bottom.is_some() && p.poc.bottom == *t0)));
            if clash {
                let (au0, poc) = (*au0, p.poc);
                self.emit(Rule::PocDuplicate, i, || {
                    format!(
                        "order counts {:?}/{:?} repeat a count of access unit {au0} in the same coded video sequence",
                        poc.top, poc.bottom
                    )
                });
                break;
            }
        }
        self.poc_window.push_back((p.poc.top, p.poc.bottom, i));
        if self.poc_window.len() > 64 {
            self.poc_window.pop_front();
        }
        // Size changes at least one second apart.
        let size = (sps.pic_width_in_mbs, sps.pic_height_in_map_units);
        if let Some((prev, at)) = self.last_size {
            if prev != size {
                if timing.dts.saturating_sub(at) < TICKS_PER_SECOND {
                    let dt = timing.dts.saturating_sub(at);
                    self.emit(Rule::FormatSizeChange, i, || {
                        format!(
                            "size changes {:?} → {:?} {:.3} s after the previous change; required: at least 1 s",
                            prev,
                            size,
                            dt as f64 / TICKS_PER_SECOND as f64
                        )
                    });
                }
                self.last_size = Some((size, timing.dts));
            }
        } else {
            self.last_size = Some((size, i64::MIN / 2));
        }
    }

    // ---- SEI -----------------------------------------------------------------------------

    fn check_sei(&mut self, au: &AccessUnit) {
        let i = au.index;
        let Some(sps) = au.sps.clone() else { return };
        let Some(p) = au.picture.as_ref() else { return };
        let s = &au.sei;
        let need_pt = sps.cpb_dpb_delays_present() || sps.pic_struct_present();
        if need_pt && s.pic_timing_count != 1 {
            let n = s.pic_timing_count;
            self.emit(Rule::PicTimingPresence, i, || {
                format!("{n} picture timing SEI messages; required: exactly 1 (CpbDpbDelaysPresentFlag or pic_struct_present_flag is 1)")
            });
        }
        if !need_pt && s.pic_timing_count > 0 {
            self.emit(Rule::PicTimingPresence, i, || {
                "a picture timing SEI message although neither HRD nor pic_struct_present_flag is present".to_string()
            });
        }
        if let Some(ps) = s.pic_timing.and_then(|t| t.pic_struct) {
            let field = p.structure.is_field();
            let bottom = p.structure == PictureStructure::BottomField;
            let (top, bot) = (p.poc.top, p.poc.bottom);
            let fixed = sps.vui.as_ref().is_some_and(|v| v.fixed_frame_rate);
            let ok = match ps {
                0 => !field && top == bot,
                1 => field && !bottom,
                2 => field && bottom,
                3 | 5 => !field && top <= bot,
                4 | 6 => !field && bot <= top,
                7 | 8 => !field && fixed && top == bot,
                _ => false,
            };
            if !ok {
                let st = p.structure;
                self.emit(Rule::PicStruct, i, || {
                    format!(
                        "pic_struct {ps} for a {st:?} with TopFieldOrderCnt {top:?}, BottomFieldOrderCnt {bot:?}, fixed_frame_rate_flag {}",
                        u8::from(fixed)
                    )
                });
            }
        }
        let hrd = sps.cpb_dpb_delays_present();
        if hrd && s.buffering_period_count == 0 && (p.idr || s.recovery_point.is_some()) {
            self.emit(Rule::BufferingPeriodPresence, i, || {
                format!(
                    "{} access unit without a buffering period SEI message; required with HRD parameters",
                    if p.idr { "an IDR" } else { "a recovery point" }
                )
            });
        }
        if !hrd && s.buffering_period_count > 0 {
            self.emit(Rule::BufferingPeriodPresence, i, || {
                "a buffering period SEI message in a stream without HRD parameters".to_string()
            });
        }
        if let Some(bp) = &s.buffering_period {
            if bp.sps_id != sps.id {
                let (a, b) = (bp.sps_id, sps.id);
                self.emit(Rule::BufferingPeriodSps, i, || {
                    format!("buffering period names SPS {a}; the active SPS is {b}")
                });
            }
            // D.2.2: 0 < initial_cpb_removal_delay ≤ 90000 × CpbSize ÷ BitRate.
            for (hrd, delays) in [(sps.nal_hrd(), &bp.nal), (sps.vcl_hrd(), &bp.vcl)] {
                let Some(h) = hrd else { continue };
                for (sc, d) in h.schedules.iter().zip(delays.iter()) {
                    let max = u128::from(sc.cpb_size) * 90_000 / u128::from(sc.bit_rate.max(1));
                    if d.delay == 0 || u128::from(d.delay) > max {
                        let v = d.delay;
                        self.emit(Rule::HrdDelayRange, i, || {
                            format!(
                                "initial_cpb_removal_delay {v}; required: 1 to {max} (90000 × CpbSize ÷ BitRate)"
                            )
                        });
                    }
                }
            }
            let sums: Vec<u64> = bp
                .nal
                .iter()
                .chain(bp.vcl.iter())
                .map(|d| u64::from(d.delay) + u64::from(d.offset))
                .collect();
            if p.idr || self.bp_sums.is_none() {
                self.bp_sums = Some(sums);
            } else if self.bp_sums.as_ref() != Some(&sums) {
                let prev = self.bp_sums.clone().unwrap_or_default();
                self.emit(Rule::HrdDelayRange, i, || {
                    format!(
                        "initial_cpb_removal_delay + offset is {sums:?}, before {prev:?}; required: constant in a coded video sequence"
                    )
                });
            }
        }
        if s.pan_scan {
            self.emit(Rule::PanScan, i, || {
                "a pan-scan rectangle SEI message is present".to_string()
            });
        }
        let mut bars = false;
        for t in &s.t35 {
            match t {
                T35::Captions { cc, marker } => {
                    self.captions_seen = true;
                    if *marker != Some(0xFF) {
                        let m = *marker;
                        self.emit(Rule::T35Marker, i, || {
                            format!("ATSC1_data marker_bits {m:?} after cc_data; required: 0xFF")
                        });
                    }
                    self.check_cc(cc, au);
                }
                T35::Bars { bars: b, marker } => {
                    self.bars_seen = true;
                    bars = true;
                    if *marker != Some(0xFF) {
                        let m = *marker;
                        self.emit(Rule::T35Marker, i, || {
                            format!("ATSC1_data marker_bits {m:?} after bar_data; required: 0xFF")
                        });
                    }
                    let pairs_ok = b.top.is_some() == b.bottom.is_some()
                        && b.left.is_some() == b.right.is_some()
                        && !(b.top.is_some() && b.left.is_some());
                    if !pairs_ok || !b.markers_ok || b.reserved != 0xF {
                        let b = *b;
                        self.emit(Rule::BarSyntax, i, || {
                            format!(
                                "bar_data top {:?} bottom {:?} left {:?} right {:?}, markers {}, reserved {:#x}; required: one pair, markers '11', reserved '1111'",
                                b.top,
                                b.bottom,
                                b.left,
                                b.right,
                                if b.markers_ok { "ok" } else { "wrong" },
                                b.reserved
                            )
                        });
                    }
                }
                T35::Afd(a) => {
                    self.afd_seen = true;
                    let reserved_ok = a.active_format.is_none_or(|(_, r)| r == 0xF);
                    if a.zero_bit || a.alignment != 1 || !reserved_ok {
                        let a = *a;
                        self.emit(Rule::AfdSyntax, i, || {
                            format!(
                                "afd_data zero_bit {}, alignment {:#08b}, reserved {:?}; required: 0, 000001, 1111",
                                u8::from(a.zero_bit),
                                a.alignment,
                                a.active_format.map(|f| f.1)
                            )
                        });
                    }
                    if let Some((af, _)) = a.active_format {
                        if matches!(af, 1 | 5..=7 | 12) {
                            self.emit(Rule::AfdReserved, i, || {
                                format!("active_format {af:04b} is reserved")
                            });
                        }
                        if matches!(af, 2 | 3) {
                            self.emit(Rule::AfdNotRecommended, i, || {
                                format!("active_format {af:04b} is not recommended")
                            });
                        }
                    }
                }
                T35::OtherAtsc {
                    user_data_type_code,
                } => {
                    let c = *user_data_type_code;
                    if !matches!(c, 7..=9) {
                        self.emit(Rule::T35Identifier, i, || {
                            format!("ATSC1_data with user_data_type_code {c:#04x} (reserved)")
                        });
                    }
                }
                T35::OtherAtscIdentifier { user_identifier } => {
                    let u = *user_identifier;
                    if u != USER_ID_GA94 && u != USER_ID_DTG1 {
                        self.emit(Rule::T35Identifier, i, || {
                            format!("ATSC registered user data with user_identifier {u:#010x} (reserved)")
                        });
                    }
                }
                T35::Other { .. } => {}
            }
        }
        if bars && s.pan_scan {
            self.emit(Rule::BarPanScan, i, || {
                "bar_data and a pan-scan rectangle in the same access unit".to_string()
            });
        }
    }

    fn check_cc(&mut self, cc: &CcData, au: &AccessUnit) {
        let i = au.index;
        if !cc.reserved_bit
            || cc.zero_bit
            || cc.reserved_byte != 0xFF
            || cc.constructs.iter().any(|c| !c.markers_ok)
        {
            let bad = cc.constructs.iter().filter(|c| !c.markers_ok).count();
            let (r, z, b) = (cc.reserved_bit, cc.zero_bit, cc.reserved_byte);
            self.emit(Rule::CcSyntax, i, || {
                format!(
                    "cc_data reserved bit {}, zero_bit {}, reserved byte {b:#04x}, {bad} constructs with wrong marker bits; required: 1, 0, 0xFF, none",
                    u8::from(r),
                    u8::from(z)
                )
            });
        }
        let mut seen_dtvcc = false;
        for c in &cc.constructs {
            if c.cc_type >= 2 {
                seen_dtvcc = true;
            } else if seen_dtvcc {
                self.emit(Rule::Cc608First, i, || {
                    "a CEA-608 pair follows a DTVCC pair in cc_data()".to_string()
                });
                break;
            }
        }
        // 9600 bit/s at 16 bits a construct: 600 constructs per second.
        if let Some(sps) = &au.sps
            && let Some((n, t)) = sps.timing()
            && n > 0
            && t > 0
        {
            let fields = u64::from(au.duration_fields());
            // duration = fields × n / t seconds; limit = ceil(600 × duration).
            let limit = (600 * fields * u64::from(n)).div_ceil(u64::from(t));
            let count = cc.constructs.len() as u64;
            if count > limit {
                self.emit(Rule::CcCount, i, || {
                    format!(
                        "cc_count {count} for a picture shown {fields} fields; at most {limit} fit 9600 bit/s"
                    )
                });
            }
        }
    }

    // ---- Level limits on timing ----------------------------------------------------------

    fn check_level_timing(&mut self, au: &AccessUnit, timing: AuTiming) {
        let i = au.index;
        let (Some(sps), Some(p)) = (au.sps.clone(), au.picture.as_ref()) else {
            return;
        };
        let Some(l) = level_limits(sps.profile_idc, sps.level_idc, sps.constraint_set(3)) else {
            return;
        };
        let field = p.structure.is_field();
        let pic_mbs = sps.frame_size_in_mbs() / if field { 2 } else { 1 };
        // fR = 1/172 for a frame, 1/344 for a field (levels below 6).
        let fr_den: i128 = if l.level >= 60 {
            300
        } else if field {
            344
        } else {
            172
        };
        let bytes = i128::from(au.annex_b_size());
        let mbps = i128::from(l.max_mbps);
        let t = i128::from(TICKS_PER_SECOND);
        // MinCR applies to Baseline, Main, Extended (A.3.1 c, d) and High (A.3.3 i, j).
        let min_cr_applies = matches!(sps.profile_idc, 66 | 77 | 88 | 100);
        match self.prev_au {
            Some((prev_dts, _)) => {
                let dt = i128::from(timing.dts - prev_dts);
                // A.3.x a): dt ≥ Max(PicSizeInMbs ÷ MaxMBPS, fR) of the previous picture (the
                // current one is used: the sizes of a stream do not change between them).
                let need_mbs = i128::from(pic_mbs) * t; // compare dt × MaxMBPS ≥ mbs × T
                if dt * mbps < need_mbs || dt * fr_den < t {
                    let secs = dt as f64 / t as f64;
                    self.emit(Rule::LevelMbps, i, || {
                        format!(
                            "{secs:.6} s after the previous access unit; required: at least Max({pic_mbs} ÷ {} s, 1/{fr_den} s)",
                            l.max_mbps
                        )
                    });
                }
                if min_cr_applies {
                    // bytes ≤ 384 × MaxMBPS × dt ÷ MinCR
                    if bytes * i128::from(l.min_cr) * t > 384 * mbps * dt {
                        let max = 384 * mbps * dt / (i128::from(l.min_cr) * t);
                        self.emit(Rule::LevelAuSize, i, || {
                            format!(
                                "{bytes} bytes; required: at most {max} (384 × MaxMBPS × Δt ÷ MinCR {})",
                                l.min_cr
                            )
                        });
                    }
                }
                if let Some(rate) = l.slice_rate {
                    let slices = i128::from(p.slice_count);
                    if slices * i128::from(rate) * t > mbps * dt {
                        let max = mbps * dt / (i128::from(rate) * t);
                        self.emit(Rule::LevelSlices, i, || {
                            format!(
                                "{slices} slices; required: at most {max} (MaxMBPS × Δt ÷ SliceRate {rate})"
                            )
                        });
                    }
                }
            }
            None => {
                let base = i128::from(pic_mbs).max(mbps / fr_den);
                if min_cr_applies && bytes * i128::from(l.min_cr) > 384 * base {
                    let max = 384 * base / i128::from(l.min_cr);
                    self.emit(Rule::LevelAuSize, i, || {
                        format!("{bytes} bytes in the first access unit; required: at most {max}")
                    });
                }
                if let Some(rate) = l.slice_rate
                    && i128::from(p.slice_count) * i128::from(rate) > base
                {
                    let n = p.slice_count;
                    self.emit(Rule::LevelSlices, i, || {
                        format!(
                            "{n} slices in the first picture; required: at most {}",
                            base / i128::from(rate)
                        )
                    });
                }
            }
        }
    }

    // ---- HRD -----------------------------------------------------------------------------

    fn check_hrd(&mut self, au: &AccessUnit, timing: AuTiming) {
        let i = au.index;
        let Some(sps) = au.sps.clone() else { return };
        // (Re)build the models when the SPS content changes.
        let rebuild = self
            .cpb_sps
            .as_ref()
            .is_none_or(|s| !(Arc::ptr_eq(s, &sps) || **s == *sps));
        if rebuild {
            self.cpb_sps = Some(sps.clone());
            self.last_bp_dts = None;
            self.cpb_type_one = false;
            let schedules: Vec<HrdModelParams> = if let Some(o) = &self.cfg.hrd_override {
                o.clone()
            } else if let Some(h) = sps.nal_hrd() {
                h.schedules
                    .iter()
                    .map(|s| HrdModelParams {
                        bit_rate: s.bit_rate,
                        cpb_size: s.cpb_size,
                        cbr: s.cbr,
                    })
                    .collect()
            } else if let Some(h) = sps.vcl_hrd() {
                self.cpb_type_one = true;
                h.schedules
                    .iter()
                    .map(|s| HrdModelParams {
                        bit_rate: s.bit_rate,
                        cpb_size: s.cpb_size,
                        cbr: s.cbr,
                    })
                    .collect()
            } else if let Some(f) = self.cfg.hrd_fallback {
                vec![f]
            } else if let Some((br, cpb)) = table_10(sps.level_idc) {
                vec![HrdModelParams {
                    bit_rate: br,
                    cpb_size: cpb,
                    cbr: false,
                }]
            } else {
                Vec::new()
            };
            self.cpbs = schedules.into_iter().map(Cpb::new).collect();
        }
        let from_stream = self.cfg.hrd_override.is_none();
        let bp = au.sei.buffering_period.as_ref();
        let delays: Vec<Option<InitialDelay>> = (0..self.cpbs.len())
            .map(|k| {
                if !from_stream {
                    return None;
                }
                bp.and_then(|b| {
                    if self.cpb_type_one {
                        b.vcl.get(k).copied()
                    } else {
                        b.nal.get(k).copied()
                    }
                })
            })
            .collect();
        let bits = 8 * if self.cpb_type_one {
            au.vcl_size()
        } else {
            au.annex_b_size()
        };
        let low_delay = sps
            .vui
            .as_ref()
            .and_then(|v| v.low_delay_hrd)
            .unwrap_or(false);
        let mut all = Vec::new();
        for (k, cpb) in self.cpbs.iter_mut().enumerate() {
            let mut events = Vec::new();
            cpb.push(i, timing.dts, bits, delays[k], low_delay, &mut events);
            all.push((k, cpb.params(), events));
        }
        for (k, p, events) in all {
            for e in events {
                match e {
                    CpbEvent::Overflow {
                        removal_of,
                        bits: b,
                    } => {
                        self.emit(Rule::HrdOverflow, i, || {
                            format!(
                                "schedule {k} ({} bit/s, CPB {} bits): {b} bits in the CPB before access unit {removal_of} is removed",
                                p.bit_rate, p.cpb_size
                            )
                        });
                    }
                    CpbEvent::Underflow { late_ticks } => {
                        self.emit(Rule::HrdUnderflow, i, || {
                            format!(
                                "schedule {k} ({} bit/s, CPB {} bits): the access unit ({bits} bits) arrives {:.3} ms after its removal time",
                                p.bit_rate,
                                p.cpb_size,
                                late_ticks as f64 / 27_000.0
                            )
                        });
                    }
                    CpbEvent::InitialDelay { delay, floor, ceil } => {
                        self.emit(Rule::HrdInitialDelay, i, || {
                            format!(
                                "schedule {k}: initial_cpb_removal_delay {delay}; required: {} Ceil(tg,90) = {ceil}",
                                if p.cbr {
                                    format!("between Floor(tg,90) = {floor} and")
                                } else {
                                    "at most".to_string()
                                }
                            )
                        });
                    }
                    CpbEvent::WindowFull => {}
                }
            }
        }
        // HRD-GRID: removal times of the picture timing SEI against the caller's grid.
        if let (Some((n, ts)), Some(h), Some((cpb_delay, _))) = (
            sps.timing(),
            sps.timing_hrd(),
            au.sei.pic_timing.and_then(|t| t.delays),
        ) && n > 0
            && ts > 0
        {
            let tc_num = i128::from(TICKS_PER_SECOND) * i128::from(n);
            let ts = i128::from(ts);
            if let Some(bp_dts) = self.last_bp_dts {
                // diff ticks = cpb_removal_delay × tc (mod 2^len)
                let diff = i128::from(timing.dts - bp_dts);
                let exact = (diff * ts) % tc_num == 0;
                let modulus = 1i128 << h.cpb_removal_delay_length;
                let got = if exact {
                    Some((diff * ts / tc_num).rem_euclid(modulus))
                } else {
                    None
                };
                if got != Some(i128::from(cpb_delay)) {
                    self.emit(Rule::HrdGrid, i, || {
                        format!(
                            "picture timing gives cpb_removal_delay {cpb_delay} clock ticks after the last buffering period; the decoding time is {} clock ticks after it",
                            match got {
                                Some(g) => g.to_string(),
                                None => format!("{:.3}", (diff * ts) as f64 / tc_num as f64),
                            }
                        )
                    });
                }
            }
        }
        if au.sei.buffering_period.is_some() {
            self.last_bp_dts = Some(timing.dts);
        }
    }

    // ---- The SRAP at the start of a group --------------------------------------------------

    fn check_srap(&mut self, au: &AccessUnit, timing: AuTiming) {
        let i = au.index;
        let Some(p) = au.picture.as_ref() else {
            self.emit(Rule::SrapStart, i, || {
                "the group starts with an access unit whose picture could not be read".to_string()
            });
            return;
        };
        if !au.is_random_access_candidate() {
            let t = p.slice_types.letters();
            self.emit(Rule::SrapStart, i, || {
                format!(
                    "the group starts with a picture of {t} slices{}; required: an I or IDR picture",
                    if p.second_field { " (a second field)" } else { "" }
                )
            });
        }
        self.group_entry = if !au.is_random_access_candidate() {
            Entry::NotRandomAccess
        } else if p.idr {
            Entry::Idr
        } else if au
            .sei
            .recovery_point
            .is_some_and(|r| r.recovery_frame_cnt == 0 && r.exact_match)
        {
            Entry::RecoveryPoint
        } else {
            Entry::OpenI
        };
        if self.group_entry == Entry::OpenI {
            self.emit(Rule::GroupOpen, i, || {
                format!(
                    "the group starts with a non-IDR I picture{}; output from it is not known to be exact",
                    match au.sei.recovery_point {
                        Some(r) => format!(
                            " with recovery_frame_cnt {}, exact_match_flag {}",
                            r.recovery_frame_cnt,
                            u8::from(r.exact_match)
                        ),
                        None => " without a recovery point SEI".to_string(),
                    }
                )
            });
        }
        let active = au.sps.as_ref().map(|s| s.id);
        let sps_ids: Vec<u8> = au.sps_sent.iter().map(|u| u.id).collect();
        let pps_id = au.pps.as_ref().map(|p| p.id);
        let has_pps = au.pps_sent.iter().any(|u| Some(u.id) == pps_id);
        if sps_ids.len() != 1 || active != sps_ids.first().copied() || !has_pps {
            self.emit(Rule::SrapParameterSets, i, || {
                format!(
                    "the SRAP carries SPS {sps_ids:?} and PPS {:?}; required: exactly the active SPS {active:?} and the PPS {pps_id:?}",
                    au.pps_sent.iter().map(|u| u.id).collect::<Vec<_>>()
                )
            });
        }
        let first_sps = au.nals.iter().position(|n| n.nal_type() == NalType::SPS);
        let first_sei = au.nals.iter().position(|n| n.nal_type() == NalType::SEI);
        if let (Some(s), Some(e)) = (first_sps, first_sei)
            && e < s
        {
            self.emit(Rule::SrapOrder, i, || {
                format!("an SEI NAL unit (NAL {e}) precedes the SPS (NAL {s})")
            });
        }
        if let Some(bp) = &au.sei.buffering_period
            && let Some(d) = bp.nal.first().or(bp.vcl.first())
        {
            let secs = f64::from(d.delay) / 90_000.0;
            if d.delay > 3 * 90_000 {
                self.emit(Rule::SrapInitialDelay, i, || {
                    format!(
                        "initial_cpb_removal_delay {} ({secs:.3} s); required: at most 3 s",
                        d.delay
                    )
                });
            } else if d.delay > 90_000 {
                self.emit(Rule::SrapInitialDelayFast, i, || {
                    format!(
                        "initial_cpb_removal_delay {} ({secs:.3} s); should be at most 1 s",
                        d.delay
                    )
                });
            }
        }
        if timing.pts - timing.dts > TICKS_PER_SECOND / 2 {
            let d = (timing.pts - timing.dts) as f64 / TICKS_PER_SECOND as f64;
            self.emit(Rule::SrapPts, i, || {
                format!("the SRAP picture is presented {d:.3} s after it is decoded; should be at most 0.5 s")
            });
        }
    }

    // ---- Group-level checks ----------------------------------------------------------------

    fn check_group(&mut self, next_dts: Option<i64>) {
        let Some(first) = self.group.first().cloned() else {
            return;
        };
        let sps = self.active_sps.clone();
        // Unpaired field at the end of the group.
        if let Some((au0, fnum, _, _)) = self.open_field
            && self.group.last().is_some_and(|g| g.index == au0)
        {
            self.emit(Rule::FieldUnpaired, au0, || {
                format!("the field of access unit {au0} (frame_num {fnum}) ends the group without its second field")
            });
            self.open_field = None;
        }
        let keys: Vec<(usize, OrderKey)> = self
            .group
            .iter()
            .enumerate()
            .filter_map(|(k, g)| g.key.map(|key| (k, key)))
            .collect();
        let only: Vec<OrderKey> = keys.iter().map(|(_, k)| *k).collect();
        let order = order_run(&only);
        // REORDER-DEPTH
        if let Some(s) = &sps {
            let (max_reorder, _) = effective_buffering(s);
            if order.reorder_depth > max_reorder {
                let d = order.reorder_depth;
                self.emit(Rule::ReorderDepth, first.index, || {
                    format!("reorder depth {d} frames; required: at most max_num_reorder_frames {max_reorder}")
                });
            }
        }
        // GROUP-OUTPUT-ORDER
        if let Some(prev) = self.last_output_poc {
            for (k, key) in &keys {
                if key.new_epoch {
                    break;
                }
                if key.poc < prev {
                    let (idx, poc) = (self.group[*k].index, key.poc);
                    self.emit(Rule::GroupOutputOrder, idx, || {
                        format!("PicOrderCnt {poc} is output before the last picture of the previous group (PicOrderCnt {prev})")
                    });
                    break;
                }
            }
        }
        if let Some(&last) = order.output_order.last() {
            self.last_output_poc = Some(only[last].poc);
        }
        // DiffPicOrderCnt range within an epoch of the group.
        {
            let mut lo = i64::MAX;
            let mut hi = i64::MIN;
            for (_, key) in &keys {
                if key.new_epoch {
                    lo = i64::MAX;
                    hi = i64::MIN;
                }
                lo = lo.min(key.poc);
                hi = hi.max(key.poc);
                if hi.saturating_sub(lo) > i64::from(i16::MAX) {
                    let (l, h) = (lo, hi);
                    self.emit(Rule::PocRange, first.index, || {
                        format!(
                            "order counts {l} and {h} in one group differ by more than 2^15 − 1"
                        )
                    });
                    break;
                }
            }
        }
        // Output order walk: field parity and output timing.
        let fixed = sps
            .as_ref()
            .and_then(|s| s.vui.as_ref())
            .is_some_and(|v| v.fixed_frame_rate);
        let pic_struct_present = sps.as_ref().is_some_and(|s| s.pic_struct_present());
        if fixed {
            let mut last_bottom = self.last_field_bottom;
            for &o in &order.output_order {
                let g = &self.group[keys[o].0];
                let Some(st) = g.structure else { continue };
                let (want_not, next): (Option<bool>, Option<bool>) = if st.is_field() {
                    let b = st == PictureStructure::BottomField;
                    (Some(b), Some(b))
                } else {
                    match g.pic_struct {
                        Some(3) => (Some(false), Some(true)),
                        Some(5) => (Some(false), Some(false)),
                        Some(4) => (Some(true), Some(false)),
                        Some(6) => (Some(true), Some(true)),
                        _ => match (g.top, g.bottom) {
                            (Some(t), Some(b)) if t < b => (Some(false), Some(true)),
                            (Some(t), Some(b)) if t > b => (Some(true), Some(false)),
                            _ => (None, None),
                        },
                    }
                };
                if let (Some(bad), Some(lb)) = (want_not, last_bottom)
                    && bad == lb
                {
                    let idx = g.index;
                    self.emit(Rule::FieldParity, idx, || {
                        format!(
                            "the picture starts with a {} field after a {} field in output order",
                            if bad { "bottom" } else { "top" },
                            if lb { "bottom" } else { "top" }
                        )
                    });
                }
                if next.is_some() {
                    last_bottom = next;
                }
            }
            self.last_field_bottom = last_bottom;
        }
        if let (true, Some(s)) = (fixed, &sps)
            && let Some((n, ts)) = s.timing()
            && n > 0
            && ts > 0
        {
            // to,dpb = tr + tc × dpb_output_delay, with tr the caller's decoding time.
            let tc = (i128::from(TICKS_PER_SECOND) * i128::from(n), i128::from(ts));
            let mut prev: Option<(i128, u64, u32)> = None;
            for &o in &order.output_order {
                let g = self.group[keys[o].0].clone();
                let Some(d) = g.dpb_output_delay else {
                    prev = None;
                    continue;
                };
                let to = i128::from(g.timing.dts) * tc.1 + i128::from(d) * tc.0;
                let divisor = delta_tfi_divisor(pic_struct_present, g.structure, g.pic_struct);
                if let Some((pto, pidx, pdiv)) = prev
                    && to - pto != i128::from(pdiv) * tc.0
                    && !g.idr
                {
                    let got = (to - pto) as f64 / tc.0 as f64;
                    self.emit(Rule::OutputTiming, g.index, || {
                        format!(
                            "output {got:.3} clock ticks after access unit {pidx}; required: {pdiv} (tc × DeltaTfiDivisor)"
                        )
                    });
                }
                prev = Some((to, g.index, divisor));
            }
        }
        // SRAP-RECONSTRUCT (leading pictures of a non-IDR SRAP).
        if !first.idr && first.key.is_some() {
            let srap_poc = first.key.map_or(0, |k| k.poc);
            let limit = first.timing.dts + TICKS_PER_SECOND / 2;
            for g in self.group.iter().skip(1) {
                let Some(k) = g.key else { continue };
                if k.new_epoch {
                    break;
                }
                if k.poc < srap_poc && g.timing.pts >= limit {
                    let idx = g.index;
                    self.emit(Rule::SrapReconstruct, idx, || {
                        format!(
                            "a leading picture (PicOrderCnt {} before the SRAP's {srap_poc}) is presented 0.5 s or more after the SRAP is decoded",
                            k.poc
                        )
                    });
                    break;
                }
            }
        }
        // CC-PRESENCE
        if self.captions_seen
            && let Some(g) = self.group.iter().find(|g| !g.captions)
        {
            let idx = g.index;
            self.emit(Rule::CcPresence, idx, || {
                "a picture without cc_data() in a stream that carries captions".to_string()
            });
        }
        // SRAP-INTERVAL
        if let Some(next) = next_dts {
            let dt = next - first.timing.dts;
            let frame = sps
                .as_ref()
                .and_then(|s| frame_rate(s))
                .map(|(num, den)| i128::from(TICKS_PER_SECOND) * i128::from(den) / i128::from(num));
            let slack = frame.map_or(0, |f| 2 * f);
            if i128::from(dt) >= i128::from(TICKS_PER_SECOND) + slack.max(1) {
                let secs = dt as f64 / TICKS_PER_SECOND as f64;
                self.emit(Rule::SrapInterval, first.index, || {
                    format!("the next SRAP is decoded {secs:.3} s after this one; required: at most 1 s plus less than two pictures")
                });
            }
        }
        // FMT-TABLE-9 (needs the scan seen in the pictures).
        if let Some(s) = &sps {
            let (w, h) = s.cropped_size();
            let rate = frame_rate(s).and_then(|(a, b)| frame_rate_code(a, b));
            let ar = s.vui.as_ref().and_then(|v| v.aspect_ratio_idc);
            let interlaced = self.scan_interlaced;
            let ok = FORMATS.iter().any(|f| {
                f.level_idc == s.level_idc
                    && f.width == w
                    && f.height == h
                    && Some(f.aspect_ratio_idc) == ar
                    && rate.is_some_and(|r| f.rates.contains(&r))
                    && f.interlaced == interlaced
            });
            if !ok {
                let lvl = s.level_idc;
                self.emit(Rule::FormatTable, first.index, || {
                    format!(
                        "{w}×{h} {} at {} frames/s, aspect_ratio_idc {ar:?}, level_idc {lvl} is not a row of SCTE 128-1 Tables 9A–9C",
                        if interlaced { "interlaced" } else { "progressive" },
                        fmt_rate(frame_rate(s))
                    )
                });
            }
        }
    }
}

/// (max_num_reorder_frames, max_dec_frame_buffering) in effect (E.2.1 inference: MaxDpbFrames
/// when absent).
fn effective_buffering(sps: &Sps) -> (u32, u32) {
    if let Some(r) = sps.vui.as_ref().and_then(|v| v.restriction) {
        return (r.max_num_reorder_frames, r.max_dec_frame_buffering);
    }
    let intra_profile =
        matches!(sps.profile_idc, 44 | 86 | 100 | 110 | 122 | 244) && sps.constraint_set(3);
    if intra_profile {
        return (0, 0);
    }
    let mdf = level_limits(sps.profile_idc, sps.level_idc, sps.constraint_set(3)).map_or(16, |l| {
        (l.max_dpb_mbs / sps.frame_size_in_mbs().max(1)).min(16)
    });
    let mdf = u32::try_from(mdf).unwrap_or(16);
    (mdf, mdf)
}

/// Frame rate from the VUI: time_scale ÷ (2 × num_units_in_tick), reduced.
fn frame_rate(sps: &Sps) -> Option<(u64, u64)> {
    let (n, t) = sps.timing()?;
    if n == 0 || t == 0 {
        return None;
    }
    let (a, b) = (u64::from(t), 2 * u64::from(n));
    let g = gcd(a, b);
    Some((a / g, b / g))
}

fn fmt_rate(r: Option<(u64, u64)>) -> String {
    match r {
        Some((a, b)) => format!("{:.3}", a as f64 / b as f64),
        None => "unknown".to_string(),
    }
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a.max(1)
}

fn isqrt(v: u64) -> u64 {
    let mut x = (v as f64).sqrt() as u64;
    while x * x > v {
        x -= 1;
    }
    while (x + 1) * (x + 1) <= v {
        x += 1;
    }
    x
}

/// DeltaTfiDivisor of Table E-6.
fn delta_tfi_divisor(
    pic_struct_present: bool,
    structure: Option<PictureStructure>,
    pic_struct: Option<u8>,
) -> u32 {
    if pic_struct_present {
        match pic_struct {
            Some(1 | 2) => 1,
            Some(5 | 6) => 3,
            Some(7) => 4,
            Some(8) => 6,
            _ => 2,
        }
    } else if structure.is_some_and(|s| s.is_field()) {
        1
    } else {
        2
    }
}
