//! The sequence parameter set (H.264 §7.3.2.1.1, §7.4.2.1.1) with its VUI (Annex E.1.1,
//! E.2.1) and HRD parameters (E.1.2, E.2.2).

use crate::bits::BitReader;
use crate::error::ParseError;

/// HRD parameters (E.1.2): one or more delivery schedules for the CPB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HrdParameters {
    /// bit_rate_scale.
    pub bit_rate_scale: u8,
    /// cpb_size_scale.
    pub cpb_size_scale: u8,
    /// The delivery schedules, SchedSelIdx 0 to cpb_cnt_minus1.
    pub schedules: Vec<CpbSchedule>,
    /// initial_cpb_removal_delay_length_minus1 + 1.
    pub initial_cpb_removal_delay_length: u8,
    /// cpb_removal_delay_length_minus1 + 1.
    pub cpb_removal_delay_length: u8,
    /// dpb_output_delay_length_minus1 + 1.
    pub dpb_output_delay_length: u8,
    /// time_offset_length.
    pub time_offset_length: u8,
}

/// One delivery schedule of the HRD (E.2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpbSchedule {
    /// BitRate[SchedSelIdx] in bit/s (Equation E-81).
    pub bit_rate: u64,
    /// CpbSize[SchedSelIdx] in bits (Equation E-82).
    pub cpb_size: u64,
    /// cbr_flag: constant bit rate delivery.
    pub cbr: bool,
}

/// Video usability information (E.1.1). Absent elements are `None` (or their inferred value
/// where E.2.1 gives one and the type says so).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Vui {
    /// aspect_ratio_idc, if aspect_ratio_info_present_flag.
    pub aspect_ratio_idc: Option<u8>,
    /// (sar_width, sar_height) when aspect_ratio_idc is 255 (Extended_SAR).
    pub sar: Option<(u16, u16)>,
    /// overscan_appropriate_flag, if present.
    pub overscan_appropriate: Option<bool>,
    /// video_format, if video_signal_type_present_flag.
    pub video_format: Option<u8>,
    /// video_full_range_flag (false when absent).
    pub video_full_range: bool,
    /// (colour_primaries, transfer_characteristics, matrix_coefficients), if
    /// colour_description_present_flag.
    pub colour: Option<(u8, u8, u8)>,
    /// (chroma_sample_loc_type_top_field, _bottom_field), if chroma_loc_info_present_flag.
    pub chroma_loc: Option<(u8, u8)>,
    /// (num_units_in_tick, time_scale), if timing_info_present_flag.
    pub timing: Option<(u32, u32)>,
    /// fixed_frame_rate_flag (false when absent).
    pub fixed_frame_rate: bool,
    /// NAL HRD parameters (Type II conformance point).
    pub nal_hrd: Option<HrdParameters>,
    /// VCL HRD parameters (Type I conformance point).
    pub vcl_hrd: Option<HrdParameters>,
    /// low_delay_hrd_flag, if either HRD is present.
    pub low_delay_hrd: Option<bool>,
    /// pic_struct_present_flag.
    pub pic_struct_present: bool,
    /// The bitstream restriction elements, if bitstream_restriction_flag.
    pub restriction: Option<BitstreamRestriction>,
}

/// The bitstream restriction elements of the VUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitstreamRestriction {
    /// motion_vectors_over_pic_boundaries_flag.
    pub motion_vectors_over_pic_boundaries: bool,
    /// max_bytes_per_pic_denom.
    pub max_bytes_per_pic_denom: u32,
    /// max_bits_per_mb_denom.
    pub max_bits_per_mb_denom: u32,
    /// log2_max_mv_length_horizontal.
    pub log2_max_mv_length_horizontal: u32,
    /// log2_max_mv_length_vertical.
    pub log2_max_mv_length_vertical: u32,
    /// max_num_reorder_frames.
    pub max_num_reorder_frames: u32,
    /// max_dec_frame_buffering.
    pub max_dec_frame_buffering: u32,
}

/// Picture order count parameters of the SPS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PocType {
    /// pic_order_cnt_type 0 with log2_max_pic_order_cnt_lsb.
    Type0 {
        /// log2_max_pic_order_cnt_lsb_minus4 + 4.
        log2_max_poc_lsb: u8,
    },
    /// pic_order_cnt_type 1.
    Type1 {
        /// delta_pic_order_always_zero_flag.
        delta_pic_order_always_zero: bool,
        /// offset_for_non_ref_pic.
        offset_for_non_ref_pic: i32,
        /// offset_for_top_to_bottom_field.
        offset_for_top_to_bottom_field: i32,
        /// offset_for_ref_frame[] (num_ref_frames_in_pic_order_cnt_cycle entries).
        offset_for_ref_frame: Vec<i32>,
    },
    /// pic_order_cnt_type 2: output order is decoding order.
    Type2,
}

/// A sequence parameter set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sps {
    /// profile_idc.
    pub profile_idc: u8,
    /// The byte of constraint_set0_flag (bit 7) to constraint_set5_flag (bit 2) and
    /// reserved_zero_2bits (bits 1 and 0).
    pub constraint_flags: u8,
    /// level_idc.
    pub level_idc: u8,
    /// seq_parameter_set_id, 0 to 31.
    pub id: u8,
    /// chroma_format_idc (1 when absent).
    pub chroma_format_idc: u8,
    /// separate_colour_plane_flag.
    pub separate_colour_plane: bool,
    /// bit_depth_luma_minus8.
    pub bit_depth_luma_minus8: u8,
    /// bit_depth_chroma_minus8.
    pub bit_depth_chroma_minus8: u8,
    /// qpprime_y_zero_transform_bypass_flag.
    pub qpprime_y_zero_transform_bypass: bool,
    /// seq_scaling_matrix_present_flag.
    pub seq_scaling_matrix_present: bool,
    /// True if the High-profile elements (chroma_format_idc and following) were present in
    /// the syntax.
    pub high_profile_syntax: bool,
    /// log2_max_frame_num_minus4 + 4.
    pub log2_max_frame_num: u8,
    /// Picture order count type and parameters.
    pub poc: PocType,
    /// max_num_ref_frames.
    pub max_num_ref_frames: u32,
    /// gaps_in_frame_num_value_allowed_flag.
    pub gaps_in_frame_num_allowed: bool,
    /// pic_width_in_mbs_minus1 + 1.
    pub pic_width_in_mbs: u32,
    /// pic_height_in_map_units_minus1 + 1.
    pub pic_height_in_map_units: u32,
    /// frame_mbs_only_flag.
    pub frame_mbs_only: bool,
    /// mb_adaptive_frame_field_flag.
    pub mb_adaptive_frame_field: bool,
    /// direct_8x8_inference_flag.
    pub direct_8x8_inference: bool,
    /// (left, right, top, bottom) frame cropping offsets, if frame_cropping_flag.
    pub crop: Option<(u32, u32, u32, u32)>,
    /// The VUI, if vui_parameters_present_flag.
    pub vui: Option<Vui>,
}

impl Sps {
    /// constraint_set`n`_flag, n = 0 to 5.
    pub fn constraint_set(&self, n: u8) -> bool {
        n < 6 && self.constraint_flags & (0x80 >> n) != 0
    }

    /// reserved_zero_2bits.
    pub fn reserved_zero_2bits(&self) -> u8 {
        self.constraint_flags & 3
    }

    /// FrameHeightInMbs = (2 − frame_mbs_only_flag) × PicHeightInMapUnits (7-18).
    pub fn frame_height_in_mbs(&self) -> u32 {
        (2 - u32::from(self.frame_mbs_only)) * self.pic_height_in_map_units
    }

    /// Number of macroblocks of a frame: PicWidthInMbs × FrameHeightInMbs.
    pub fn frame_size_in_mbs(&self) -> u64 {
        u64::from(self.pic_width_in_mbs) * u64::from(self.frame_height_in_mbs())
    }

    /// ChromaArrayType (§7.4.2.1.1).
    pub fn chroma_array_type(&self) -> u8 {
        if self.separate_colour_plane {
            0
        } else {
            self.chroma_format_idc
        }
    }

    /// MaxFrameNum = 2^log2_max_frame_num (7-10).
    pub fn max_frame_num(&self) -> u32 {
        1u32 << self.log2_max_frame_num
    }

    /// (CropUnitX, CropUnitY) (7-19 to 7-22).
    pub fn crop_units(&self) -> (u32, u32) {
        let fm = 2 - u32::from(self.frame_mbs_only);
        match self.chroma_array_type() {
            0 => (1, fm),
            1 => (2, 2 * fm),
            2 => (2, fm),
            _ => (1, fm),
        }
    }

    /// Coded frame size in luma samples (width, height), before cropping.
    pub fn coded_size(&self) -> (u32, u32) {
        (
            self.pic_width_in_mbs.saturating_mul(16),
            self.frame_height_in_mbs().saturating_mul(16),
        )
    }

    /// Frame size in luma samples after the cropping rectangle (width, height). The
    /// rectangle is assumed valid; [`Sps::crop_valid`] says whether it is.
    pub fn cropped_size(&self) -> (u32, u32) {
        let (w, h) = self.coded_size();
        let (ux, uy) = self.crop_units();
        match self.crop {
            Some((l, r, t, b)) => (
                w.saturating_sub(ux.saturating_mul(l.saturating_add(r))),
                h.saturating_sub(uy.saturating_mul(t.saturating_add(b))),
            ),
            None => (w, h),
        }
    }

    /// True if the cropping rectangle lies inside the frame (§7.4.2.1.1).
    pub fn crop_valid(&self) -> bool {
        let Some((l, r, t, b)) = self.crop else {
            return true;
        };
        let (ux, uy) = self.crop_units();
        let (w, h) = self.coded_size();
        let x = u64::from(ux) * (u64::from(l) + u64::from(r));
        let y = u64::from(uy) * (u64::from(t) + u64::from(b));
        x < u64::from(w) && y < u64::from(h)
    }

    /// (num_units_in_tick, time_scale), if the VUI has timing information.
    pub fn timing(&self) -> Option<(u32, u32)> {
        self.vui.as_ref().and_then(|v| v.timing)
    }

    /// The NAL HRD parameters, if present.
    pub fn nal_hrd(&self) -> Option<&HrdParameters> {
        self.vui.as_ref().and_then(|v| v.nal_hrd.as_ref())
    }

    /// The VCL HRD parameters, if present.
    pub fn vcl_hrd(&self) -> Option<&HrdParameters> {
        self.vui.as_ref().and_then(|v| v.vcl_hrd.as_ref())
    }

    /// CpbDpbDelaysPresentFlag (E.2.1): an HRD is present, so picture timing SEI messages
    /// carry cpb_removal_delay and dpb_output_delay.
    pub fn cpb_dpb_delays_present(&self) -> bool {
        self.nal_hrd().is_some() || self.vcl_hrd().is_some()
    }

    /// pic_struct_present_flag.
    pub fn pic_struct_present(&self) -> bool {
        self.vui.as_ref().is_some_and(|v| v.pic_struct_present)
    }

    /// The HRD whose delay lengths the picture timing SEI uses: NAL first, then VCL
    /// (D.1.3 uses the lengths of "the" hrd_parameters; E.2.2 requires both to agree).
    pub fn timing_hrd(&self) -> Option<&HrdParameters> {
        self.nal_hrd().or(self.vcl_hrd())
    }

    /// True for the profiles whose SPS carries chroma_format_idc and the following elements
    /// (the condition of §7.3.2.1.1).
    pub fn has_high_profile_syntax(profile_idc: u8) -> bool {
        matches!(
            profile_idc,
            100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
        )
    }

    /// Parses seq_parameter_set_rbsp() from an RBSP (the NAL header byte removed).
    pub fn parse(rbsp: &[u8]) -> Result<Self, ParseError> {
        let mut r = BitReader::new(rbsp);
        let profile_idc = r.u8("profile_idc")?;
        let constraint_flags = r.u8("constraint_set_flags")?;
        let level_idc = r.u8("level_idc")?;
        let id = r.ue_max(31, "seq_parameter_set_id")?;
        let mut sps = Sps {
            profile_idc,
            constraint_flags,
            level_idc,
            id: id as u8,
            chroma_format_idc: 1,
            separate_colour_plane: false,
            bit_depth_luma_minus8: 0,
            bit_depth_chroma_minus8: 0,
            qpprime_y_zero_transform_bypass: false,
            seq_scaling_matrix_present: false,
            high_profile_syntax: false,
            log2_max_frame_num: 4,
            poc: PocType::Type2,
            max_num_ref_frames: 0,
            gaps_in_frame_num_allowed: false,
            pic_width_in_mbs: 1,
            pic_height_in_map_units: 1,
            frame_mbs_only: true,
            mb_adaptive_frame_field: false,
            direct_8x8_inference: false,
            crop: None,
            vui: None,
        };
        if Self::has_high_profile_syntax(profile_idc) {
            sps.high_profile_syntax = true;
            sps.chroma_format_idc = r.ue_max(3, "chroma_format_idc")? as u8;
            if sps.chroma_format_idc == 3 {
                sps.separate_colour_plane = r.bit("separate_colour_plane_flag")?;
            }
            sps.bit_depth_luma_minus8 = r.ue_max(6, "bit_depth_luma_minus8")? as u8;
            sps.bit_depth_chroma_minus8 = r.ue_max(6, "bit_depth_chroma_minus8")? as u8;
            sps.qpprime_y_zero_transform_bypass = r.bit("qpprime_y_zero_transform_bypass_flag")?;
            sps.seq_scaling_matrix_present = r.bit("seq_scaling_matrix_present_flag")?;
            if sps.seq_scaling_matrix_present {
                let lists = if sps.chroma_format_idc != 3 { 8 } else { 12 };
                for i in 0..lists {
                    if r.bit("seq_scaling_list_present_flag")? {
                        skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                    }
                }
            }
        }
        sps.log2_max_frame_num = r.ue_max(12, "log2_max_frame_num_minus4")? as u8 + 4;
        let poc_type = r.ue_max(2, "pic_order_cnt_type")?;
        sps.poc = match poc_type {
            0 => PocType::Type0 {
                log2_max_poc_lsb: r.ue_max(12, "log2_max_pic_order_cnt_lsb_minus4")? as u8 + 4,
            },
            1 => {
                let delta_pic_order_always_zero = r.bit("delta_pic_order_always_zero_flag")?;
                let offset_for_non_ref_pic =
                    r.se_range(-(i32::MAX), i32::MAX, "offset_for_non_ref_pic")?;
                let offset_for_top_to_bottom_field =
                    r.se_range(-(i32::MAX), i32::MAX, "offset_for_top_to_bottom_field")?;
                let n = r.ue_max(255, "num_ref_frames_in_pic_order_cnt_cycle")?;
                let mut offset_for_ref_frame = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    offset_for_ref_frame.push(r.se_range(
                        -(i32::MAX),
                        i32::MAX,
                        "offset_for_ref_frame",
                    )?);
                }
                PocType::Type1 {
                    delta_pic_order_always_zero,
                    offset_for_non_ref_pic,
                    offset_for_top_to_bottom_field,
                    offset_for_ref_frame,
                }
            }
            _ => PocType::Type2,
        };
        // MaxDpbFrames is at most 16 for every level (A.3.1 h, A.3.2 f).
        sps.max_num_ref_frames = r.ue_max(16, "max_num_ref_frames")?;
        sps.gaps_in_frame_num_allowed = r.bit("gaps_in_frame_num_value_allowed_flag")?;
        // The largest frame of Table A-1 is 139 264 macroblocks, at most sqrt(8 × 139 264) =
        // 1055 in either direction (A.3.1 f, g); larger values cannot conform to any level
        // and would make the derived sizes overflow, so they are refused here.
        sps.pic_width_in_mbs = r.ue_max(1054, "pic_width_in_mbs_minus1")? + 1;
        sps.pic_height_in_map_units = r.ue_max(1054, "pic_height_in_map_units_minus1")? + 1;
        sps.frame_mbs_only = r.bit("frame_mbs_only_flag")?;
        if !sps.frame_mbs_only {
            sps.mb_adaptive_frame_field = r.bit("mb_adaptive_frame_field_flag")?;
        }
        sps.direct_8x8_inference = r.bit("direct_8x8_inference_flag")?;
        if r.bit("frame_cropping_flag")? {
            let l = r.ue("frame_crop_left_offset")?;
            let rt = r.ue("frame_crop_right_offset")?;
            let t = r.ue("frame_crop_top_offset")?;
            let b = r.ue("frame_crop_bottom_offset")?;
            sps.crop = Some((l, rt, t, b));
        }
        if r.bit("vui_parameters_present_flag")? {
            sps.vui = Some(parse_vui(&mut r)?);
        }
        r.trailing_bits("seq_parameter_set_rbsp")?;
        Ok(sps)
    }
}

/// scaling_list() (§7.3.2.1.1.1), values discarded: delta_scale is −128 to 127.
pub(crate) fn skip_scaling_list(r: &mut BitReader<'_>, size: usize) -> Result<(), ParseError> {
    let mut last: i32 = 8;
    let mut next: i32 = 8;
    for _ in 0..size {
        if next != 0 {
            let delta = r.se_range(-128, 127, "delta_scale")?;
            next = (last + delta + 256) % 256;
        }
        if next != 0 {
            last = next;
        }
    }
    Ok(())
}

fn parse_vui(r: &mut BitReader<'_>) -> Result<Vui, ParseError> {
    let mut v = Vui::default();
    if r.bit("aspect_ratio_info_present_flag")? {
        let idc = r.u8("aspect_ratio_idc")?;
        v.aspect_ratio_idc = Some(idc);
        if idc == 255 {
            let w = r.u(16, "sar_width")?;
            let h = r.u(16, "sar_height")?;
            v.sar = Some((w as u16, h as u16));
        }
    }
    if r.bit("overscan_info_present_flag")? {
        v.overscan_appropriate = Some(r.bit("overscan_appropriate_flag")?);
    }
    if r.bit("video_signal_type_present_flag")? {
        v.video_format = Some(r.u(3, "video_format")? as u8);
        v.video_full_range = r.bit("video_full_range_flag")?;
        if r.bit("colour_description_present_flag")? {
            let p = r.u8("colour_primaries")?;
            let t = r.u8("transfer_characteristics")?;
            let m = r.u8("matrix_coefficients")?;
            v.colour = Some((p, t, m));
        }
    }
    if r.bit("chroma_loc_info_present_flag")? {
        let top = r.ue_max(5, "chroma_sample_loc_type_top_field")? as u8;
        let bottom = r.ue_max(5, "chroma_sample_loc_type_bottom_field")? as u8;
        v.chroma_loc = Some((top, bottom));
    }
    if r.bit("timing_info_present_flag")? {
        let n = r.u(32, "num_units_in_tick")?;
        let s = r.u(32, "time_scale")?;
        v.timing = Some((n, s));
        v.fixed_frame_rate = r.bit("fixed_frame_rate_flag")?;
    }
    if r.bit("nal_hrd_parameters_present_flag")? {
        v.nal_hrd = Some(parse_hrd(r)?);
    }
    if r.bit("vcl_hrd_parameters_present_flag")? {
        v.vcl_hrd = Some(parse_hrd(r)?);
    }
    if v.nal_hrd.is_some() || v.vcl_hrd.is_some() {
        v.low_delay_hrd = Some(r.bit("low_delay_hrd_flag")?);
    }
    v.pic_struct_present = r.bit("pic_struct_present_flag")?;
    if r.bit("bitstream_restriction_flag")? {
        v.restriction = Some(BitstreamRestriction {
            motion_vectors_over_pic_boundaries: r.bit("motion_vectors_over_pic_boundaries_flag")?,
            max_bytes_per_pic_denom: r.ue_max(16, "max_bytes_per_pic_denom")?,
            max_bits_per_mb_denom: r.ue_max(16, "max_bits_per_mb_denom")?,
            log2_max_mv_length_horizontal: r.ue_max(15, "log2_max_mv_length_horizontal")?,
            log2_max_mv_length_vertical: r.ue_max(15, "log2_max_mv_length_vertical")?,
            max_num_reorder_frames: r.ue_max(16, "max_num_reorder_frames")?,
            max_dec_frame_buffering: r.ue_max(16, "max_dec_frame_buffering")?,
        });
    }
    Ok(v)
}

fn parse_hrd(r: &mut BitReader<'_>) -> Result<HrdParameters, ParseError> {
    let cpb_cnt = r.ue_max(31, "cpb_cnt_minus1")? + 1;
    let bit_rate_scale = r.u(4, "bit_rate_scale")? as u8;
    let cpb_size_scale = r.u(4, "cpb_size_scale")? as u8;
    let mut schedules = Vec::with_capacity(cpb_cnt as usize);
    for _ in 0..cpb_cnt {
        let br = u64::from(r.ue("bit_rate_value_minus1")?) + 1;
        let cs = u64::from(r.ue("cpb_size_value_minus1")?) + 1;
        let cbr = r.bit("cbr_flag")?;
        schedules.push(CpbSchedule {
            bit_rate: br << (6 + bit_rate_scale),
            cpb_size: cs << (4 + cpb_size_scale),
            cbr,
        });
    }
    // E.2.2: bit_rate_value_minus1 and cpb_size_value_minus1 increase with SchedSelIdx.
    for w in schedules.windows(2) {
        if let [a, b] = w
            && (b.bit_rate <= a.bit_rate || b.cpb_size < a.cpb_size)
        {
            return Err(ParseError::OutOfRange {
                element: "bit_rate_value_minus1 / cpb_size_value_minus1 (not increasing)",
                value: i64::try_from(b.bit_rate).unwrap_or(i64::MAX),
                min: i64::try_from(a.bit_rate).unwrap_or(i64::MAX),
                max: i64::MAX,
            });
        }
    }
    let initial_cpb_removal_delay_length =
        r.u(5, "initial_cpb_removal_delay_length_minus1")? as u8 + 1;
    let cpb_removal_delay_length = r.u(5, "cpb_removal_delay_length_minus1")? as u8 + 1;
    let dpb_output_delay_length = r.u(5, "dpb_output_delay_length_minus1")? as u8 + 1;
    let time_offset_length = r.u(5, "time_offset_length")? as u8;
    Ok(HrdParameters {
        bit_rate_scale,
        cpb_size_scale,
        schedules,
        initial_cpb_removal_delay_length,
        cpb_removal_delay_length,
        dpb_output_delay_length,
        time_offset_length,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]
    use super::*;

    #[test]
    fn hostile_values_are_errors() {
        // profile 66, level 30, sps id ue with 32 zeros
        let bad = [66, 0, 30, 0, 0, 0, 0, 0x80];
        assert!(matches!(
            Sps::parse(&bad),
            Err(ParseError::ExpGolombTooLong { .. })
        ));
        // sps id 32
        let mut v = vec![66, 0, 30];
        // ue(32) = 00000 100001 -> 0000 0100 001 + stop bit
        v.extend_from_slice(&[0b0000_0100, 0b0011_0000]);
        assert!(matches!(
            Sps::parse(&v),
            Err(ParseError::OutOfRange {
                element: "seq_parameter_set_id",
                ..
            })
        ));
        for n in 0..3 {
            assert!(Sps::parse(&[66, 0, 30][..n]).is_err());
        }
    }
}
