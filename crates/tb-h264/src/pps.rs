//! The picture parameter set (H.264 §7.3.2.2, §7.4.2.2).

use crate::bits::BitReader;
use crate::error::ParseError;
use crate::sps::{Sps, skip_scaling_list};

/// A picture parameter set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pps {
    /// pic_parameter_set_id, 0 to 255.
    pub id: u8,
    /// seq_parameter_set_id, 0 to 31.
    pub sps_id: u8,
    /// entropy_coding_mode_flag (CABAC).
    pub entropy_coding_mode: bool,
    /// bottom_field_pic_order_in_frame_present_flag.
    pub bottom_field_pic_order_in_frame_present: bool,
    /// num_slice_groups_minus1 + 1.
    pub num_slice_groups: u32,
    /// slice_group_map_type, if there is more than one slice group.
    pub slice_group_map_type: Option<u32>,
    /// slice_group_change_rate_minus1 + 1 (map types 3 to 5).
    pub slice_group_change_rate: Option<u32>,
    /// num_ref_idx_l0_default_active_minus1.
    pub num_ref_idx_l0_default_active_minus1: u32,
    /// num_ref_idx_l1_default_active_minus1.
    pub num_ref_idx_l1_default_active_minus1: u32,
    /// weighted_pred_flag.
    pub weighted_pred: bool,
    /// weighted_bipred_idc.
    pub weighted_bipred_idc: u8,
    /// pic_init_qp_minus26.
    pub pic_init_qp_minus26: i32,
    /// pic_init_qs_minus26.
    pub pic_init_qs_minus26: i32,
    /// chroma_qp_index_offset.
    pub chroma_qp_index_offset: i32,
    /// deblocking_filter_control_present_flag.
    pub deblocking_filter_control_present: bool,
    /// constrained_intra_pred_flag.
    pub constrained_intra_pred: bool,
    /// redundant_pic_cnt_present_flag.
    pub redundant_pic_cnt_present: bool,
    /// The elements after more_rbsp_data(), if present: (transform_8x8_mode_flag,
    /// pic_scaling_matrix_present_flag, second_chroma_qp_index_offset).
    pub high: Option<(bool, bool, i32)>,
}

impl Pps {
    /// The seq_parameter_set_id of a PPS RBSP, without parsing the rest (the rest depends on
    /// the SPS).
    pub fn peek_ids(rbsp: &[u8]) -> Result<(u8, u8), ParseError> {
        let mut r = BitReader::new(rbsp);
        let id = r.ue_max(255, "pic_parameter_set_id")? as u8;
        let sps_id = r.ue_max(31, "seq_parameter_set_id")? as u8;
        Ok((id, sps_id))
    }

    /// transform_8x8_mode_flag (false when absent).
    pub fn transform_8x8_mode(&self) -> bool {
        self.high.is_some_and(|h| h.0)
    }

    /// pic_scaling_matrix_present_flag (false when absent).
    pub fn pic_scaling_matrix_present(&self) -> bool {
        self.high.is_some_and(|h| h.1)
    }

    /// Parses pic_parameter_set_rbsp() with the SPS it refers to (its chroma_format_idc
    /// decides how many scaling lists there are).
    pub fn parse(rbsp: &[u8], sps: &Sps) -> Result<Self, ParseError> {
        let mut r = BitReader::new(rbsp);
        let id = r.ue_max(255, "pic_parameter_set_id")? as u8;
        let sps_id = r.ue_max(31, "seq_parameter_set_id")? as u8;
        let entropy_coding_mode = r.bit("entropy_coding_mode_flag")?;
        let bottom_field_pic_order_in_frame_present =
            r.bit("bottom_field_pic_order_in_frame_present_flag")?;
        let num_slice_groups = r.ue_max(7, "num_slice_groups_minus1")? + 1;
        let mut slice_group_map_type = None;
        let mut slice_group_change_rate = None;
        if num_slice_groups > 1 {
            let t = r.ue_max(6, "slice_group_map_type")?;
            slice_group_map_type = Some(t);
            match t {
                0 => {
                    for _ in 0..num_slice_groups {
                        r.ue("run_length_minus1")?;
                    }
                }
                2 => {
                    for _ in 0..num_slice_groups - 1 {
                        r.ue("top_left")?;
                        r.ue("bottom_right")?;
                    }
                }
                3..=5 => {
                    r.bit("slice_group_change_direction_flag")?;
                    let size = u32::try_from(sps.frame_size_in_mbs()).unwrap_or(u32::MAX);
                    slice_group_change_rate = Some(
                        r.ue_max(size.saturating_sub(1), "slice_group_change_rate_minus1")? + 1,
                    );
                }
                6 => {
                    // PicSizeInMapUnits is at most 1055 × 1055 (sps.rs bounds).
                    let n = r.ue_max(1_113_024, "pic_size_in_map_units_minus1")? + 1;
                    let bits = 32 - (num_slice_groups - 1).leading_zeros();
                    if r.bits_left() < n as usize * bits as usize {
                        return Err(ParseError::Truncated {
                            element: "slice_group_id",
                        });
                    }
                    r.skip(n as usize * bits as usize, "slice_group_id")?;
                }
                _ => {}
            }
        }
        let num_ref_idx_l0_default_active_minus1 =
            r.ue_max(31, "num_ref_idx_l0_default_active_minus1")?;
        let num_ref_idx_l1_default_active_minus1 =
            r.ue_max(31, "num_ref_idx_l1_default_active_minus1")?;
        let weighted_pred = r.bit("weighted_pred_flag")?;
        let weighted_bipred_idc = r.u(2, "weighted_bipred_idc")? as u8;
        if weighted_bipred_idc == 3 {
            return Err(ParseError::OutOfRange {
                element: "weighted_bipred_idc",
                value: 3,
                min: 0,
                max: 2,
            });
        }
        let qp_min = -26 - 6 * i32::from(sps.bit_depth_luma_minus8);
        let pic_init_qp_minus26 = r.se_range(qp_min, 25, "pic_init_qp_minus26")?;
        let pic_init_qs_minus26 = r.se_range(-26, 25, "pic_init_qs_minus26")?;
        let chroma_qp_index_offset = r.se_range(-12, 12, "chroma_qp_index_offset")?;
        let deblocking_filter_control_present = r.bit("deblocking_filter_control_present_flag")?;
        let constrained_intra_pred = r.bit("constrained_intra_pred_flag")?;
        let redundant_pic_cnt_present = r.bit("redundant_pic_cnt_present_flag")?;
        let mut high = None;
        if r.more_rbsp_data() {
            let t8 = r.bit("transform_8x8_mode_flag")?;
            let scaling = r.bit("pic_scaling_matrix_present_flag")?;
            if scaling {
                let per = if sps.chroma_format_idc != 3 { 2 } else { 6 };
                let lists = 6 + per * u32::from(t8);
                for i in 0..lists {
                    if r.bit("pic_scaling_list_present_flag")? {
                        skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                    }
                }
            }
            let second = r.se_range(-12, 12, "second_chroma_qp_index_offset")?;
            high = Some((t8, scaling, second));
        }
        r.trailing_bits("pic_parameter_set_rbsp")?;
        Ok(Pps {
            id,
            sps_id,
            entropy_coding_mode,
            bottom_field_pic_order_in_frame_present,
            num_slice_groups,
            slice_group_map_type,
            slice_group_change_rate,
            num_ref_idx_l0_default_active_minus1,
            num_ref_idx_l1_default_active_minus1,
            weighted_pred,
            weighted_bipred_idc,
            pic_init_qp_minus26,
            pic_init_qs_minus26,
            chroma_qp_index_offset,
            deblocking_filter_control_present,
            constrained_intra_pred,
            redundant_pic_cnt_present,
            high,
        })
    }
}
