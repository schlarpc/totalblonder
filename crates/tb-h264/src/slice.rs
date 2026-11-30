//! The slice header (H.264 §7.3.3, §7.4.3), parsed in full up to slice_data(). Slice data
//! (the macroblocks) is not parsed.

use crate::bits::BitReader;
use crate::error::ParseError;
use crate::nal::NalHeader;
use crate::pps::Pps;
use crate::sps::{PocType, Sps};

/// slice_type % 5 (Table 7-6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SliceKind {
    /// P slice.
    P,
    /// B slice.
    B,
    /// I slice.
    I,
    /// SP slice.
    Sp,
    /// SI slice.
    Si,
}

impl SliceKind {
    /// From slice_type (0 to 9).
    pub fn from_slice_type(t: u32) -> Self {
        match t % 5 {
            0 => SliceKind::P,
            1 => SliceKind::B,
            2 => SliceKind::I,
            3 => SliceKind::Sp,
            _ => SliceKind::Si,
        }
    }

    /// A one-letter name.
    pub fn letter(self) -> &'static str {
        match self {
            SliceKind::P => "P",
            SliceKind::B => "B",
            SliceKind::I => "I",
            SliceKind::Sp => "SP",
            SliceKind::Si => "SI",
        }
    }
}

/// One memory_management_control_operation with its arguments (§7.3.3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mmco {
    /// memory_management_control_operation, 1 to 6.
    pub op: u32,
    /// difference_of_pic_nums_minus1, long_term_pic_num, long_term_frame_idx or
    /// max_long_term_frame_idx_plus1, as the operation has them (0 otherwise).
    pub args: [u32; 2],
}

/// dec_ref_pic_marking() (§7.3.3.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecRefPicMarking {
    /// In an IDR picture.
    Idr {
        /// no_output_of_prior_pics_flag.
        no_output_of_prior_pics: bool,
        /// long_term_reference_flag.
        long_term_reference: bool,
    },
    /// Sliding window (adaptive_ref_pic_marking_mode_flag 0).
    SlidingWindow,
    /// Adaptive marking with its operations (the final 0 not included).
    Adaptive(Vec<Mmco>),
}

impl DecRefPicMarking {
    /// True if a memory_management_control_operation 5 is present.
    pub fn has_mmco5(&self) -> bool {
        matches!(self, DecRefPicMarking::Adaptive(ops) if ops.iter().any(|o| o.op == 5))
    }
}

/// A parsed slice header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SliceHeader {
    /// first_mb_in_slice.
    pub first_mb_in_slice: u32,
    /// slice_type, 0 to 9 (5 to 9: all slices of the picture have this type).
    pub slice_type: u32,
    /// pic_parameter_set_id.
    pub pps_id: u8,
    /// colour_plane_id, if separate_colour_plane_flag.
    pub colour_plane_id: Option<u8>,
    /// frame_num.
    pub frame_num: u32,
    /// field_pic_flag.
    pub field_pic: bool,
    /// bottom_field_flag.
    pub bottom_field: bool,
    /// idr_pic_id, in IDR pictures.
    pub idr_pic_id: Option<u32>,
    /// pic_order_cnt_lsb (POC type 0).
    pub pic_order_cnt_lsb: u32,
    /// delta_pic_order_cnt_bottom (POC type 0; 0 when absent).
    pub delta_pic_order_cnt_bottom: i32,
    /// delta_pic_order_cnt[0] and [1] (POC type 1; 0 when absent).
    pub delta_pic_order_cnt: [i32; 2],
    /// redundant_pic_cnt (0 when absent).
    pub redundant_pic_cnt: u32,
    /// direct_spatial_mv_pred_flag (B slices).
    pub direct_spatial_mv_pred: bool,
    /// num_ref_idx_l0_active_minus1 in effect (0 for I and SI slices).
    pub num_ref_idx_l0_active_minus1: u32,
    /// num_ref_idx_l1_active_minus1 in effect (0 unless B).
    pub num_ref_idx_l1_active_minus1: u32,
    /// True if a reference picture list modification is present.
    pub ref_pic_list_modification: bool,
    /// dec_ref_pic_marking(), when nal_ref_idc is not 0.
    pub dec_ref_pic_marking: Option<DecRefPicMarking>,
    /// cabac_init_idc (0 when absent).
    pub cabac_init_idc: u32,
    /// slice_qp_delta.
    pub slice_qp_delta: i32,
    /// disable_deblocking_filter_idc (0 when absent).
    pub disable_deblocking_filter_idc: u32,
    /// Length of the slice header in bits (to the first bit of slice_data()).
    pub header_bits: usize,
}

impl SliceHeader {
    /// The slice kind.
    pub fn kind(&self) -> SliceKind {
        SliceKind::from_slice_type(self.slice_type)
    }

    /// True if this slice belongs to an MBAFF frame (MbaffFrameFlag, 7-25).
    pub fn mbaff(&self, sps: &Sps) -> bool {
        sps.mb_adaptive_frame_field && !self.field_pic
    }

    /// The pic_parameter_set_id of a slice RBSP without parsing the rest: (first_mb_in_slice,
    /// slice_type, pic_parameter_set_id).
    pub fn peek(rbsp: &[u8]) -> Result<(u32, u32, u8), ParseError> {
        let mut r = BitReader::new(rbsp);
        let first = r.ue("first_mb_in_slice")?;
        let t = r.ue_max(9, "slice_type")?;
        let pps = r.ue_max(255, "pic_parameter_set_id")? as u8;
        Ok((first, t, pps))
    }

    /// Parses slice_header() from the RBSP of a coded slice NAL unit (types 1 and 5).
    pub fn parse(
        rbsp: &[u8],
        nal: NalHeader,
        sps: &Sps,
        pps: &Pps,
    ) -> Result<SliceHeader, ParseError> {
        let idr = nal.nal_unit_type.0 == 5;
        let mut r = BitReader::new(rbsp);
        let first_mb_in_slice = r.ue("first_mb_in_slice")?;
        let slice_type = r.ue_max(9, "slice_type")?;
        let kind = SliceKind::from_slice_type(slice_type);
        let pps_id = r.ue_max(255, "pic_parameter_set_id")? as u8;
        let colour_plane_id = if sps.separate_colour_plane {
            Some(r.u(2, "colour_plane_id")? as u8)
        } else {
            None
        };
        let frame_num = r.u(u32::from(sps.log2_max_frame_num), "frame_num")?;
        let mut field_pic = false;
        let mut bottom_field = false;
        if !sps.frame_mbs_only {
            field_pic = r.bit("field_pic_flag")?;
            if field_pic {
                bottom_field = r.bit("bottom_field_flag")?;
            }
        }
        let pic_height_in_mbs = sps.frame_height_in_mbs() / (1 + u32::from(field_pic));
        let pic_size_in_mbs = u64::from(sps.pic_width_in_mbs) * u64::from(pic_height_in_mbs);
        let mbaff = sps.mb_adaptive_frame_field && !field_pic;
        let max_first = pic_size_in_mbs / (1 + u64::from(mbaff));
        if u64::from(first_mb_in_slice) >= max_first {
            return Err(ParseError::OutOfRange {
                element: "first_mb_in_slice",
                value: i64::from(first_mb_in_slice),
                min: 0,
                max: i64::try_from(max_first).unwrap_or(i64::MAX) - 1,
            });
        }
        let idr_pic_id = if idr {
            Some(r.ue_max(65535, "idr_pic_id")?)
        } else {
            None
        };
        let mut pic_order_cnt_lsb = 0;
        let mut delta_pic_order_cnt_bottom = 0;
        let mut delta_pic_order_cnt = [0; 2];
        match &sps.poc {
            PocType::Type0 { log2_max_poc_lsb } => {
                pic_order_cnt_lsb = r.u(u32::from(*log2_max_poc_lsb), "pic_order_cnt_lsb")?;
                if pps.bottom_field_pic_order_in_frame_present && !field_pic {
                    delta_pic_order_cnt_bottom =
                        r.se_range(-(i32::MAX), i32::MAX, "delta_pic_order_cnt_bottom")?;
                }
            }
            PocType::Type1 {
                delta_pic_order_always_zero,
                ..
            } if !delta_pic_order_always_zero => {
                delta_pic_order_cnt[0] =
                    r.se_range(-(i32::MAX), i32::MAX, "delta_pic_order_cnt")?;
                if pps.bottom_field_pic_order_in_frame_present && !field_pic {
                    delta_pic_order_cnt[1] =
                        r.se_range(-(i32::MAX), i32::MAX, "delta_pic_order_cnt")?;
                }
            }
            _ => {}
        }
        let redundant_pic_cnt = if pps.redundant_pic_cnt_present {
            r.ue_max(127, "redundant_pic_cnt")?
        } else {
            0
        };
        let direct_spatial_mv_pred = if kind == SliceKind::B {
            r.bit("direct_spatial_mv_pred_flag")?
        } else {
            false
        };
        let max_ref = if field_pic { 31 } else { 15 };
        let mut l0 = pps.num_ref_idx_l0_default_active_minus1;
        let mut l1 = pps.num_ref_idx_l1_default_active_minus1;
        if matches!(kind, SliceKind::P | SliceKind::Sp | SliceKind::B)
            && r.bit("num_ref_idx_active_override_flag")?
        {
            l0 = r.ue_max(max_ref, "num_ref_idx_l0_active_minus1")?;
            if kind == SliceKind::B {
                l1 = r.ue_max(max_ref, "num_ref_idx_l1_active_minus1")?;
            }
        }
        if !matches!(kind, SliceKind::P | SliceKind::Sp | SliceKind::B) {
            l0 = 0;
        }
        if kind != SliceKind::B {
            l1 = 0;
        }
        for (v, name) in [
            (l0, "num_ref_idx_l0_active_minus1"),
            (l1, "num_ref_idx_l1_active_minus1"),
        ] {
            if v > max_ref {
                return Err(ParseError::OutOfRange {
                    element: name,
                    value: i64::from(v),
                    min: 0,
                    max: i64::from(max_ref),
                });
            }
        }
        // ref_pic_list_modification() (§7.3.3.1)
        let mut modification = false;
        if !matches!(kind, SliceKind::I | SliceKind::Si) {
            modification |= skip_list_modification(&mut r, l0, field_pic, sps)?;
        }
        if kind == SliceKind::B {
            modification |= skip_list_modification(&mut r, l1, field_pic, sps)?;
        }
        if (pps.weighted_pred && matches!(kind, SliceKind::P | SliceKind::Sp))
            || (pps.weighted_bipred_idc == 1 && kind == SliceKind::B)
        {
            skip_pred_weight_table(&mut r, sps, kind, l0, l1)?;
        }
        let dec_ref_pic_marking = if nal.nal_ref_idc != 0 {
            Some(parse_marking(&mut r, idr)?)
        } else {
            None
        };
        let cabac_init_idc =
            if pps.entropy_coding_mode && !matches!(kind, SliceKind::I | SliceKind::Si) {
                r.ue_max(2, "cabac_init_idc")?
            } else {
                0
            };
        let qp_bd_offset = 6 * i32::from(sps.bit_depth_luma_minus8);
        let slice_qp_delta = r.se("slice_qp_delta")?;
        let qp = 26i64 + i64::from(pps.pic_init_qp_minus26) + i64::from(slice_qp_delta);
        if qp < -i64::from(qp_bd_offset) || qp > 51 {
            return Err(ParseError::OutOfRange {
                element: "SliceQPY (26 + pic_init_qp_minus26 + slice_qp_delta)",
                value: qp,
                min: -i64::from(qp_bd_offset),
                max: 51,
            });
        }
        if matches!(kind, SliceKind::Sp | SliceKind::Si) {
            if kind == SliceKind::Sp {
                r.bit("sp_for_switch_flag")?;
            }
            r.se_range(-51, 51, "slice_qs_delta")?;
        }
        let mut disable_deblocking_filter_idc = 0;
        if pps.deblocking_filter_control_present {
            disable_deblocking_filter_idc = r.ue_max(2, "disable_deblocking_filter_idc")?;
            if disable_deblocking_filter_idc != 1 {
                r.se_range(-6, 6, "slice_alpha_c0_offset_div2")?;
                r.se_range(-6, 6, "slice_beta_offset_div2")?;
            }
        }
        if pps.num_slice_groups > 1
            && let (Some(3..=5), Some(rate)) =
                (pps.slice_group_map_type, pps.slice_group_change_rate)
        {
            let size = u64::from(sps.pic_width_in_mbs) * u64::from(sps.pic_height_in_map_units);
            let v = size / u64::from(rate.max(1)) + 1;
            let bits = 64 - (v - 1).leading_zeros();
            r.u(bits.min(32), "slice_group_change_cycle")?;
        }
        Ok(SliceHeader {
            first_mb_in_slice,
            slice_type,
            pps_id,
            colour_plane_id,
            frame_num,
            field_pic,
            bottom_field,
            idr_pic_id,
            pic_order_cnt_lsb,
            delta_pic_order_cnt_bottom,
            delta_pic_order_cnt,
            redundant_pic_cnt,
            direct_spatial_mv_pred,
            num_ref_idx_l0_active_minus1: l0,
            num_ref_idx_l1_active_minus1: l1,
            ref_pic_list_modification: modification,
            dec_ref_pic_marking,
            cabac_init_idc,
            slice_qp_delta,
            disable_deblocking_filter_idc,
            header_bits: r.position(),
        })
    }
}

/// One list's part of ref_pic_list_modification(). Returns whether a modification is present.
fn skip_list_modification(
    r: &mut BitReader<'_>,
    active_minus1: u32,
    field: bool,
    sps: &Sps,
) -> Result<bool, ParseError> {
    if !r.bit("ref_pic_list_modification_flag")? {
        return Ok(false);
    }
    // §7.4.3.1: at most num_ref_idx_lX_active_minus1 + 1 operations before the final 3.
    let limit = active_minus1 + 2;
    let max_pic_num = sps.max_frame_num() * (1 + u32::from(field));
    for _ in 0..limit {
        let idc = r.ue_max(5, "modification_of_pic_nums_idc")?;
        match idc {
            0 | 1 => {
                r.ue_max(max_pic_num.saturating_sub(1), "abs_diff_pic_num_minus1")?;
            }
            2 => {
                r.ue("long_term_pic_num")?;
            }
            3 => return Ok(true),
            _ => {
                // 4 and 5 are Annex G/H only.
                return Err(ParseError::OutOfRange {
                    element: "modification_of_pic_nums_idc",
                    value: i64::from(idc),
                    min: 0,
                    max: 3,
                });
            }
        }
    }
    Err(ParseError::TooMany {
        element: "modification_of_pic_nums_idc",
        limit,
    })
}

fn skip_pred_weight_table(
    r: &mut BitReader<'_>,
    sps: &Sps,
    kind: SliceKind,
    l0: u32,
    l1: u32,
) -> Result<(), ParseError> {
    r.ue_max(7, "luma_log2_weight_denom")?;
    let chroma = sps.chroma_array_type() != 0;
    if chroma {
        r.ue_max(7, "chroma_log2_weight_denom")?;
    }
    let luma_off = 1i32 << (7 + sps.bit_depth_luma_minus8);
    let chroma_off = 1i32 << (7 + sps.bit_depth_chroma_minus8);
    let lists = if kind == SliceKind::B { 2 } else { 1 };
    for list in 0..lists {
        let n = if list == 0 { l0 } else { l1 };
        for _ in 0..=n {
            if r.bit("luma_weight_flag")? {
                r.se_range(-128, 127, "luma_weight")?;
                r.se_range(-luma_off, luma_off - 1, "luma_offset")?;
            }
            if chroma && r.bit("chroma_weight_flag")? {
                for _ in 0..2 {
                    r.se_range(-128, 127, "chroma_weight")?;
                    r.se_range(-chroma_off, chroma_off - 1, "chroma_offset")?;
                }
            }
        }
    }
    Ok(())
}

/// The largest number of memory management operations accepted in one slice header. Each
/// operation but 4 and 5 acts on one of at most 32 reference fields; 66 covers every
/// meaningful sequence.
const MAX_MMCO: u32 = 66;

fn parse_marking(r: &mut BitReader<'_>, idr: bool) -> Result<DecRefPicMarking, ParseError> {
    if idr {
        let no_output_of_prior_pics = r.bit("no_output_of_prior_pics_flag")?;
        let long_term_reference = r.bit("long_term_reference_flag")?;
        return Ok(DecRefPicMarking::Idr {
            no_output_of_prior_pics,
            long_term_reference,
        });
    }
    if !r.bit("adaptive_ref_pic_marking_mode_flag")? {
        return Ok(DecRefPicMarking::SlidingWindow);
    }
    let mut ops = Vec::new();
    for _ in 0..MAX_MMCO {
        let op = r.ue_max(6, "memory_management_control_operation")?;
        if op == 0 {
            return Ok(DecRefPicMarking::Adaptive(ops));
        }
        let mut args = [0u32; 2];
        if op == 1 || op == 3 {
            args[0] = r.ue("difference_of_pic_nums_minus1")?;
        }
        if op == 2 {
            args[0] = r.ue("long_term_pic_num")?;
        }
        if op == 3 || op == 6 {
            args[1] = r.ue_max(31, "long_term_frame_idx")?;
        }
        if op == 4 {
            args[0] = r.ue_max(16, "max_long_term_frame_idx_plus1")?;
        }
        ops.push(Mmco { op, args });
    }
    Err(ParseError::TooMany {
        element: "memory_management_control_operation",
        limit: MAX_MMCO,
    })
}
