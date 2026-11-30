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
    let first = aus.iter().find(|a| a.sps.is_some()).expect("a picture");
    let ft = field_ticks(first);
    let reorder = first
        .sps
        .as_ref()
        .and_then(|s| s.vui.as_ref())
        .and_then(|v| v.restriction)
        .map_or(2, |r| r.max_num_reorder_frames);
    let mut clock = PictureClock::new(ft, 2 * reorder, 0);
    let mut v = Verifier::new(cfg);
    let mut out = Vec::new();
    for g in groups(aus) {
        let keys: Vec<OrderKey> = g.iter().filter_map(OrderKey::of).collect();
        let stamps = clock.stamp_run(&keys).expect("stamps");
        for (au, s) in g.iter().zip(stamps) {
            v.push(
                au,
                AuTiming {
                    dts: s.dts,
                    pts: s.pts,
                },
            );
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
        let k = if v > 0 {
            2 * v as u32 - 1
        } else {
            (-2 * v) as u32
        };
        self.ue(k)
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
