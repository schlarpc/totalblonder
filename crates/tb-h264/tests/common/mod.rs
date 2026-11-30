//! Helpers shared by the integration tests: assemble a stream, verify it group by group,
//! and write synthetic headers bit by bit.
#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "test helpers"
)]

use std::collections::BTreeMap;
use std::path::PathBuf;

use tb_h264::au::{AccessUnit, Assembler};
use tb_h264::nal::{Nal, split_annex_b};
use tb_h264::order::{OrderKey, PictureClock};
use tb_h264::verify::{AuTiming, Config, GroupVerdict, Verifier};

/// A fixture's path.
pub fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// Reads a fixture.
pub fn read(name: &str) -> Vec<u8> {
    std::fs::read(fixture(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

/// Splits an Annex B stream and assembles its access units.
pub fn assemble(stream: &[u8]) -> Vec<AccessUnit> {
    let mut asm = Assembler::new();
    let mut out = Vec::new();
    let (nals, _) = split_annex_b(stream);
    for n in nals {
        out.extend(asm.push(Nal::new(n.to_vec()).unwrap()));
    }
    out.extend(asm.finish());
    out
}

/// Splits access units into groups at random access candidates.
pub fn groups(aus: Vec<AccessUnit>) -> Vec<Vec<AccessUnit>> {
    let mut gs: Vec<Vec<AccessUnit>> = Vec::new();
    for au in aus {
        if au.is_random_access_candidate() || gs.is_empty() {
            gs.push(Vec::new());
        }
        gs.last_mut().unwrap().push(au);
    }
    gs
}

/// Ticks of 27 MHz per field from the SPS timing (exact for the ATSC rates).
pub fn field_ticks(au: &AccessUnit) -> i64 {
    let (n, t) = au
        .sps
        .as_ref()
        .and_then(|s| s.timing())
        .unwrap_or((1001, 60000));
    (27_000_000i64 * i64::from(n)) / i64::from(t)
}

/// Verifies a stream group by group with the picture clock; returns the verdicts.
pub fn verify(stream: &[u8], cfg: Config) -> Vec<GroupVerdict> {
    let aus = assemble(stream);
    let first = aus.iter().find(|a| a.sps.is_some());
    let ft = first.map_or(450_450, field_ticks);
    let reorder = first
        .and_then(|a| a.sps.as_ref())
        .and_then(|s| s.vui.as_ref())
        .and_then(|v| v.restriction)
        .map_or(2, |r| r.max_num_reorder_frames);
    // At least two frames of delay, so a stream that understates its reorder depth is still
    // stamped and the verifier can report it.
    let mut clock = PictureClock::new(ft, 2 * reorder.max(2), 0);
    let mut v = Verifier::new(cfg);
    let mut out = Vec::new();
    for g in groups(aus) {
        let keys: Vec<OrderKey> = g.iter().filter_map(OrderKey::of).collect();
        let mut stamps = clock.stamp_run(&keys).expect("stamps").into_iter();
        // An access unit without a readable picture has no key: it gets the last times plus
        // one tick, so the verifier still sees it.
        let mut last = AuTiming {
            dts: clock.next_dts(),
            pts: clock.next_dts(),
        };
        for au in &g {
            let t = match OrderKey::of(au).and_then(|_| stamps.next()) {
                Some(s) => AuTiming {
                    dts: s.dts,
                    pts: s.pts,
                },
                None => AuTiming {
                    dts: last.dts + 1,
                    pts: last.pts + 1,
                },
            };
            last = t;
            v.push(au, t);
        }
        out.push(v.end_group(Some(clock.next_dts())));
    }
    out
}

/// Rule ids with counts over all groups.
pub fn rule_counts(vs: &[GroupVerdict]) -> BTreeMap<&'static str, u64> {
    let mut m = BTreeMap::new();
    for v in vs {
        for (r, n) in &v.counts {
            *m.entry(r.info().id).or_insert(0) += n;
        }
    }
    m
}

/// Prints every finding.
pub fn print_findings(vs: &[GroupVerdict]) {
    for v in vs {
        for f in &v.findings {
            println!(
                "group@{} au {} [{} {}] {}",
                v.first_au,
                f.au,
                f.severity.name(),
                f.citation(),
                f.message
            );
        }
    }
}

/// A bit writer for synthetic headers.
#[derive(Default)]
pub struct Bits {
    pub out: Vec<u8>,
    n: u32,
    acc: u8,
}

impl Bits {
    pub fn u(&mut self, bits: u32, v: u64) -> &mut Self {
        for i in (0..bits).rev() {
            self.bit((v >> i) & 1 == 1);
        }
        self
    }
    pub fn bit(&mut self, b: bool) -> &mut Self {
        self.acc = (self.acc << 1) | u8::from(b);
        self.n += 1;
        if self.n == 8 {
            self.out.push(self.acc);
            self.n = 0;
            self.acc = 0;
        }
        self
    }
    pub fn ue(&mut self, v: u32) -> &mut Self {
        let x = u64::from(v) + 1;
        let len = 64 - x.leading_zeros();
        self.u(len - 1, 0);
        self.u(len, x)
    }
    pub fn se(&mut self, v: i32) -> &mut Self {
        let v = i64::from(v);
        let k = if v > 0 { 2 * v - 1 } else { -2 * v };
        self.ue(u32::try_from(k).unwrap())
    }
    /// rbsp_trailing_bits, then the NAL unit with header and emulation prevention.
    pub fn nal(&mut self, header: u8) -> Vec<u8> {
        self.bit(true);
        while self.n != 0 {
            self.bit(false);
        }
        let mut out = vec![header];
        tb_h264::write::escape_rbsp(&self.out, &mut out);
        out
    }
}

use tb_h264::pps::Pps;
use tb_h264::sps::{HrdParameters, PocType, Sps, Vui};

fn write_hrd(b: &mut Bits, h: &HrdParameters) {
    b.ue(h.schedules.len() as u32 - 1);
    b.u(4, u64::from(h.bit_rate_scale));
    b.u(4, u64::from(h.cpb_size_scale));
    for s in &h.schedules {
        b.ue(((s.bit_rate >> (6 + h.bit_rate_scale)) - 1) as u32);
        b.ue(((s.cpb_size >> (4 + h.cpb_size_scale)) - 1) as u32);
        b.bit(s.cbr);
    }
    b.u(5, u64::from(h.initial_cpb_removal_delay_length - 1));
    b.u(5, u64::from(h.cpb_removal_delay_length - 1));
    b.u(5, u64::from(h.dpb_output_delay_length - 1));
    b.u(5, u64::from(h.time_offset_length));
}

fn write_vui(b: &mut Bits, v: &Vui) {
    b.bit(v.aspect_ratio_idc.is_some());
    if let Some(a) = v.aspect_ratio_idc {
        b.u(8, u64::from(a));
        if a == 255 {
            let (w, h) = v.sar.unwrap();
            b.u(16, u64::from(w)).u(16, u64::from(h));
        }
    }
    b.bit(v.overscan_appropriate.is_some());
    if let Some(o) = v.overscan_appropriate {
        b.bit(o);
    }
    b.bit(v.video_format.is_some());
    if let Some(f) = v.video_format {
        b.u(3, u64::from(f))
            .bit(v.video_full_range)
            .bit(v.colour.is_some());
        if let Some((p, t, m)) = v.colour {
            b.u(8, u64::from(p)).u(8, u64::from(t)).u(8, u64::from(m));
        }
    }
    b.bit(v.chroma_loc.is_some());
    if let Some((t, bt)) = v.chroma_loc {
        b.ue(u32::from(t)).ue(u32::from(bt));
    }
    b.bit(v.timing.is_some());
    if let Some((n, t)) = v.timing {
        b.u(32, u64::from(n))
            .u(32, u64::from(t))
            .bit(v.fixed_frame_rate);
    }
    b.bit(v.nal_hrd.is_some());
    if let Some(h) = &v.nal_hrd {
        write_hrd(b, h);
    }
    b.bit(v.vcl_hrd.is_some());
    if let Some(h) = &v.vcl_hrd {
        write_hrd(b, h);
    }
    if v.nal_hrd.is_some() || v.vcl_hrd.is_some() {
        b.bit(v.low_delay_hrd.unwrap_or(false));
    }
    b.bit(v.pic_struct_present);
    b.bit(v.restriction.is_some());
    if let Some(r) = v.restriction {
        b.bit(r.motion_vectors_over_pic_boundaries)
            .ue(r.max_bytes_per_pic_denom)
            .ue(r.max_bits_per_mb_denom)
            .ue(r.log2_max_mv_length_horizontal)
            .ue(r.log2_max_mv_length_vertical)
            .ue(r.max_num_reorder_frames)
            .ue(r.max_dec_frame_buffering);
    }
}

/// Writes an SPS NAL unit (nal_ref_idc 3) from its parsed form. Scaling matrices are not
/// supported (the flag must be 0).
pub fn write_sps(s: &Sps) -> Vec<u8> {
    assert!(!s.seq_scaling_matrix_present);
    let mut b = Bits::default();
    b.u(8, u64::from(s.profile_idc))
        .u(8, u64::from(s.constraint_flags))
        .u(8, u64::from(s.level_idc))
        .ue(u32::from(s.id));
    if Sps::has_high_profile_syntax(s.profile_idc) {
        b.ue(u32::from(s.chroma_format_idc));
        if s.chroma_format_idc == 3 {
            b.bit(s.separate_colour_plane);
        }
        b.ue(u32::from(s.bit_depth_luma_minus8))
            .ue(u32::from(s.bit_depth_chroma_minus8))
            .bit(s.qpprime_y_zero_transform_bypass)
            .bit(false);
    }
    b.ue(u32::from(s.log2_max_frame_num) - 4);
    match &s.poc {
        PocType::Type0 { log2_max_poc_lsb } => {
            b.ue(0).ue(u32::from(*log2_max_poc_lsb) - 4);
        }
        PocType::Type1 {
            delta_pic_order_always_zero,
            offset_for_non_ref_pic,
            offset_for_top_to_bottom_field,
            offset_for_ref_frame,
        } => {
            b.ue(1)
                .bit(*delta_pic_order_always_zero)
                .se(*offset_for_non_ref_pic)
                .se(*offset_for_top_to_bottom_field)
                .ue(offset_for_ref_frame.len() as u32);
            for o in offset_for_ref_frame {
                b.se(*o);
            }
        }
        PocType::Type2 => {
            b.ue(2);
        }
    }
    b.ue(s.max_num_ref_frames)
        .bit(s.gaps_in_frame_num_allowed)
        .ue(s.pic_width_in_mbs - 1)
        .ue(s.pic_height_in_map_units - 1)
        .bit(s.frame_mbs_only);
    if !s.frame_mbs_only {
        b.bit(s.mb_adaptive_frame_field);
    }
    b.bit(s.direct_8x8_inference).bit(s.crop.is_some());
    if let Some((l, r, t, bo)) = s.crop {
        b.ue(l).ue(r).ue(t).ue(bo);
    }
    b.bit(s.vui.is_some());
    if let Some(v) = &s.vui {
        write_vui(&mut b, v);
    }
    b.nal(0x67)
}

/// Writes a PPS NAL unit from its parsed form (no slice groups, no scaling matrices).
pub fn write_pps(p: &Pps) -> Vec<u8> {
    let mut b = Bits::default();
    b.ue(u32::from(p.id))
        .ue(u32::from(p.sps_id))
        .bit(p.entropy_coding_mode)
        .bit(p.bottom_field_pic_order_in_frame_present)
        .ue(p.num_slice_groups - 1)
        .ue(p.num_ref_idx_l0_default_active_minus1)
        .ue(p.num_ref_idx_l1_default_active_minus1)
        .bit(p.weighted_pred)
        .u(2, u64::from(p.weighted_bipred_idc))
        .se(p.pic_init_qp_minus26)
        .se(p.pic_init_qs_minus26)
        .se(p.chroma_qp_index_offset)
        .bit(p.deblocking_filter_control_present)
        .bit(p.constrained_intra_pred)
        .bit(p.redundant_pic_cnt_present);
    if let Some((t8, scaling, second)) = p.high {
        assert!(!scaling);
        b.bit(t8).bit(false).se(second);
    }
    b.nal(0x68)
}

/// Replaces every SPS NAL unit of an Annex B stream by `f(parsed)`, re-framed as Annex B.
pub fn rewrite_sps(stream: &[u8], f: impl Fn(&mut Sps)) -> Vec<u8> {
    let (nals, _) = split_annex_b(stream);
    let mut out = Vec::new();
    for (i, n) in nals.iter().enumerate() {
        if n[0] & 0x1F == 7 {
            let rbsp = Nal::new(n.to_vec()).unwrap().rbsp().unwrap();
            let mut s = Sps::parse(&rbsp).unwrap();
            f(&mut s);
            tb_h264::write::put_annex_b(&write_sps(&s), true, &mut out);
        } else {
            let long = i == 0 || n[0] & 0x1F == 8 || n[0] & 0x1F == 9;
            tb_h264::write::put_annex_b(n, long, &mut out);
        }
    }
    out
}

/// The NAL units of each access unit of a stream, owned, for editing.
pub fn au_nals(stream: &[u8]) -> Vec<Vec<Vec<u8>>> {
    assemble(stream)
        .into_iter()
        .map(|au| au.nals.into_iter().map(|n| n.bytes).collect())
        .collect()
}

/// Joins access units of NAL units back into an Annex B stream.
pub fn join(aus: &[Vec<Vec<u8>>]) -> Vec<u8> {
    let mut out = Vec::new();
    for au in aus {
        tb_h264::write::annex_b_access_unit(au.iter().map(|n| n.as_slice()), &mut out);
    }
    out
}

/// One picture of a synthetic stream.
#[derive(Clone, Debug)]
pub struct Pic {
    /// 0 frame, 1 top field, 2 bottom field.
    pub field: u8,
    /// slice_type (0 P, 1 B, 2 I, 3 SP, 4 SI).
    pub slice_type: u32,
    pub idr: bool,
    pub nal_ref_idc: u8,
    pub frame_num: u32,
    pub poc_lsb: u32,
    pub delta_bottom: i32,
    pub pic_struct: Option<u8>,
    /// (cpb_removal_delay, dpb_output_delay) for the picture timing SEI.
    pub delays: Option<(u32, u32)>,
    /// (initial_cpb_removal_delay, offset) for a buffering period SEI.
    pub bp: Option<(u32, u32)>,
    pub recovery_point: bool,
    pub slices: u32,
    pub pps_id: u32,
    pub first_mb: u32,
    /// Extra SEI payloads (type, bytes) in a separate SEI NAL unit.
    pub extra_sei: Vec<(u32, Vec<u8>)>,
    /// Bytes of fake slice data.
    pub data_bytes: usize,
}

impl Pic {
    pub fn new(
        field: u8,
        slice_type: u32,
        idr: bool,
        ref_idc: u8,
        frame_num: u32,
        poc_lsb: u32,
    ) -> Pic {
        Pic {
            field,
            slice_type,
            idr,
            nal_ref_idc: ref_idc,
            frame_num,
            poc_lsb,
            delta_bottom: 0,
            pic_struct: None,
            delays: None,
            bp: None,
            recovery_point: false,
            slices: 1,
            pps_id: 0,
            first_mb: 0,
            extra_sei: Vec::new(),
            data_bytes: 16,
        }
    }
}

/// A synthetic SPS: High profile, the given size and level, POC type 0 with 8-bit lsb,
/// 8-bit frame_num, VUI with every element SCTE 128-1 wants.
pub fn synth_sps(width_mbs: u32, height_map_units: u32, frame_mbs_only: bool, level: u8) -> Sps {
    use tb_h264::sps::BitstreamRestriction;
    Sps {
        profile_idc: 100,
        constraint_flags: 0,
        level_idc: level,
        id: 0,
        chroma_format_idc: 1,
        separate_colour_plane: false,
        bit_depth_luma_minus8: 0,
        bit_depth_chroma_minus8: 0,
        qpprime_y_zero_transform_bypass: false,
        seq_scaling_matrix_present: false,
        high_profile_syntax: true,
        log2_max_frame_num: 8,
        poc: PocType::Type0 {
            log2_max_poc_lsb: 8,
        },
        max_num_ref_frames: 4,
        gaps_in_frame_num_allowed: false,
        pic_width_in_mbs: width_mbs,
        pic_height_in_map_units: height_map_units,
        frame_mbs_only,
        mb_adaptive_frame_field: false,
        direct_8x8_inference: true,
        crop: None,
        vui: Some(Vui {
            aspect_ratio_idc: Some(1),
            sar: None,
            overscan_appropriate: None,
            video_format: Some(5),
            video_full_range: false,
            colour: Some((1, 1, 1)),
            chroma_loc: Some((0, 0)),
            timing: Some((1001, 60000)),
            fixed_frame_rate: true,
            nal_hrd: None,
            vcl_hrd: None,
            low_delay_hrd: None,
            pic_struct_present: true,
            restriction: Some(BitstreamRestriction {
                motion_vectors_over_pic_boundaries: true,
                max_bytes_per_pic_denom: 0,
                max_bits_per_mb_denom: 0,
                log2_max_mv_length_horizontal: 11,
                log2_max_mv_length_vertical: 9,
                max_num_reorder_frames: 1,
                max_dec_frame_buffering: 4,
            }),
        }),
    }
}

/// The PPS of synthetic streams: CAVLC, no weighted prediction, no deblocking control.
pub fn synth_pps(id: u8) -> Pps {
    Pps {
        id,
        sps_id: 0,
        entropy_coding_mode: false,
        bottom_field_pic_order_in_frame_present: true,
        num_slice_groups: 1,
        slice_group_map_type: None,
        slice_group_change_rate: None,
        num_ref_idx_l0_default_active_minus1: 0,
        num_ref_idx_l1_default_active_minus1: 0,
        weighted_pred: false,
        weighted_bipred_idc: 0,
        pic_init_qp_minus26: 0,
        pic_init_qs_minus26: 0,
        chroma_qp_index_offset: 0,
        deblocking_filter_control_present: false,
        constrained_intra_pred: false,
        redundant_pic_cnt_present: false,
        high: None,
    }
}

/// A slice NAL unit of a synthetic picture (header as the SPS and PPS say, then fake data).
pub fn synth_slice(sps: &Sps, p: &Pic, first_mb: u32) -> Vec<u8> {
    let mut b = Bits::default();
    b.ue(first_mb).ue(p.slice_type).ue(p.pps_id);
    b.u(u32::from(sps.log2_max_frame_num), u64::from(p.frame_num));
    if !sps.frame_mbs_only {
        b.bit(p.field != 0);
        if p.field != 0 {
            b.bit(p.field == 2);
        }
    }
    if p.idr {
        b.ue(0);
    }
    if let PocType::Type0 { log2_max_poc_lsb } = sps.poc {
        b.u(u32::from(log2_max_poc_lsb), u64::from(p.poc_lsb));
        if p.field == 0 {
            b.se(p.delta_bottom);
        }
    }
    let kind = p.slice_type % 5;
    if kind == 1 {
        b.bit(true); // direct_spatial_mv_pred_flag
    }
    if kind == 0 || kind == 1 || kind == 3 {
        b.bit(false); // num_ref_idx_active_override_flag
    }
    if kind != 2 && kind != 4 {
        b.bit(false); // ref_pic_list_modification_flag_l0
    }
    if kind == 1 {
        b.bit(false); // _l1
    }
    if p.nal_ref_idc != 0 {
        if p.idr {
            b.bit(false).bit(false);
        } else {
            b.bit(false);
        }
    }
    b.se(0); // slice_qp_delta
    if kind == 3 || kind == 4 {
        if kind == 3 {
            b.bit(false);
        }
        b.se(0);
    }
    for _ in 0..p.data_bytes {
        b.u(8, 0xA5);
    }
    let t = if p.idr { 5 } else { 1 };
    b.nal((p.nal_ref_idc << 5) | t)
}

/// The SEI NAL units of a synthetic picture.
fn synth_sei(sps: &Sps, p: &Pic) -> Vec<Vec<u8>> {
    let mut msgs: Vec<(u32, Vec<u8>)> = Vec::new();
    if let Some((d, o)) = p.bp {
        let h = sps.nal_hrd().unwrap();
        let mut b = Bits::default();
        b.ue(u32::from(sps.id));
        let n = u32::from(h.initial_cpb_removal_delay_length);
        b.u(n, u64::from(d)).u(n, u64::from(o));
        msgs.push((0, finish_payload(b)));
    }
    if sps.cpb_dpb_delays_present() || sps.pic_struct_present() {
        let mut b = Bits::default();
        if let Some(h) = sps.timing_hrd() {
            let (c, d) = p.delays.unwrap_or((0, 0));
            b.u(u32::from(h.cpb_removal_delay_length), u64::from(c));
            b.u(u32::from(h.dpb_output_delay_length), u64::from(d));
        }
        if sps.pic_struct_present() {
            let ps = p.pic_struct.unwrap_or(p.field);
            b.u(4, u64::from(ps));
            for _ in 0..tb_h264::sei::num_clock_ts(ps) {
                b.bit(false);
            }
        }
        msgs.push((1, finish_payload(b)));
    }
    if p.recovery_point {
        let mut b = Bits::default();
        b.ue(0).bit(true).bit(false).u(2, 0);
        msgs.push((6, finish_payload(b)));
    }
    let mut out = Vec::new();
    if !msgs.is_empty() {
        let refs: Vec<(u32, &[u8])> = msgs.iter().map(|(t, v)| (*t, v.as_slice())).collect();
        out.push(tb_h264::write::sei_nal(&refs));
    }
    if !p.extra_sei.is_empty() {
        let refs: Vec<(u32, &[u8])> = p
            .extra_sei
            .iter()
            .map(|(t, v)| (*t, v.as_slice()))
            .collect();
        out.push(tb_h264::write::sei_nal(&refs));
    }
    out
}

/// A payload: the bits, then one bit and zero bits to the byte boundary when not aligned
/// (sei_payload's bit_equal_to_one and bit_equal_to_zero, D.1.1).
pub fn finish_payload(mut b: Bits) -> Vec<u8> {
    if b.n != 0 {
        b.bit(true);
        while b.n != 0 {
            b.bit(false);
        }
    }
    b.out
}

/// The NAL units of each access unit of a synthetic stream: AUD, SPS and PPS at IDR and I
/// pictures, SEI, slices.
pub fn synth_aus(sps: &Sps, pps: &Pps, pics: &[Pic]) -> Vec<Vec<Vec<u8>>> {
    let sps_nal = write_sps(sps);
    let pps_nal = write_pps(pps);
    pics.iter()
        .map(|p| {
            let mut au = Vec::new();
            let ppt = match p.slice_type % 5 {
                2 => 0,
                0 => 1,
                1 => 2,
                _ => 7,
            };
            au.push(tb_h264::write::aud_nal(ppt).unwrap().to_vec());
            if p.idr || (p.slice_type % 5 == 2 && p.field != 2) {
                au.push(sps_nal.clone());
                au.push(pps_nal.clone());
            }
            au.extend(synth_sei(sps, p));
            let field_mbs = sps.frame_size_in_mbs() as u32 / if p.field != 0 { 2 } else { 1 };
            for s in 0..p.slices {
                let first = p.first_mb + s * (field_mbs / p.slices.max(1));
                au.push(synth_slice(sps, p, first));
            }
            au
        })
        .collect()
}

/// A field-coded (PAFF) 1080i group: I/P field pair, P pair, two B pairs (non-reference).
pub fn paff_pics(start_frame_num: u32, idr: bool) -> Vec<Pic> {
    let f = start_frame_num;
    let mut first = Pic::new(1, 2, idr, 3, f, 0);
    first.pic_struct = Some(1);
    let mut v = vec![
        first,
        Pic::new(2, 0, false, 2, f, 1),
        Pic::new(1, 0, false, 2, f + 1, 6),
        Pic::new(2, 0, false, 2, f + 1, 7),
        Pic::new(1, 1, false, 0, f + 2, 2),
        Pic::new(2, 1, false, 0, f + 2, 3),
        Pic::new(1, 1, false, 0, f + 2, 4),
        Pic::new(2, 1, false, 0, f + 2, 5),
    ];
    for p in &mut v {
        p.pic_struct = Some(p.field);
    }
    v
}

/// The SPS of the synthetic 1080i field stream.
pub fn paff_sps() -> Sps {
    let mut s = synth_sps(120, 34, false, 40);
    s.crop = Some((0, 0, 0, 2));
    s
}
