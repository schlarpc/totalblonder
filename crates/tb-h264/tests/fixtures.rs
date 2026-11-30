//! Real streams from libx264 (tests/fixtures, made by generate.sh): the facts the parser
//! finds and the rules the verifier reports. The values were checked against
//! `ffmpeg -bsf:v trace_headers` and `ffprobe -show_frames` (tests/external.rs repeats that
//! check where ffmpeg is installed).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "tests"
)]

mod common;

use std::collections::BTreeSet;

use tb_h264::au::PictureStructure;
use tb_h264::nal::{AvcConfig, Nal, NalType, split_annex_b, split_length_prefixed};
use tb_h264::order::{OrderKey, order_run};
use tb_h264::sps::Sps;
use tb_h264::verify::{Config, Entry, Scan};

fn rules(name: &str) -> BTreeSet<&'static str> {
    let vs = common::verify(&common::read(name), Config::default());
    common::print_findings(&vs);
    common::rule_counts(&vs).keys().copied().collect()
}

fn set(ids: &[&'static str]) -> BTreeSet<&'static str> {
    ids.iter().copied().collect()
}

#[test]
fn sd_ibbp_hrd_is_clean() {
    let data = common::read("sd_ibbp_hrd.264");
    let vs = common::verify(&data, Config::default());
    common::print_findings(&vs);
    assert_eq!(vs.len(), 3);
    for v in &vs {
        assert!(v.passable());
        assert!(v.findings.is_empty());
        assert_eq!(v.entry, Entry::Idr);
        assert_eq!(v.au_count, 15);
        // x264 declares max_num_reorder_frames 2; its B-pyramid needs 1.
        assert_eq!(v.reorder_depth, 1);
    }
    let f = vs[2].facts.clone().unwrap();
    assert_eq!(
        (f.profile_idc, f.constraint_flags, f.level_idc),
        (100, 0, 30)
    );
    assert_eq!(f.size, (720, 480));
    assert_eq!(f.scan, Scan::Progressive);
    assert_eq!(f.frame_rate, Some((30000, 1001)));
    assert!(f.fixed_frame_rate);
    assert_eq!(f.aspect_ratio_idc, Some(3));
    assert_eq!(f.bit_rate, Some(4_000_000));
    assert_eq!(f.cpb_size, Some(4_000_000));
    assert_eq!(f.cbr, Some(false));
    assert_eq!(f.max_num_reorder_frames, 2);
    assert_eq!(f.max_dec_frame_buffering, 6);
    assert!(f.cabac);
    assert!(!f.captions);
}

#[test]
fn sd_ibbp_hrd_access_units() {
    let aus = common::assemble(&common::read("sd_ibbp_hrd.264"));
    assert_eq!(aus.len(), 45);
    // Decoding order of the first group (from trace_headers): I P B P B B P B P B P B P B B,
    // with the pyramid's reference B pictures.
    let letters: String = aus[..15]
        .iter()
        .map(|a| a.picture.as_ref().unwrap().slice_types.letters())
        .collect();
    assert_eq!(letters, "IPBPBBPBPBPBPBB");
    let pocs: Vec<i64> = aus[..15]
        .iter()
        .map(|a| a.picture.as_ref().unwrap().poc.pic_order_cnt())
        .collect();
    assert_eq!(
        pocs,
        [0, 4, 2, 10, 6, 8, 14, 12, 18, 16, 22, 20, 28, 24, 26]
    );
    let order = order_run(
        &aus[..15]
            .iter()
            .map(|a| OrderKey::of(a).unwrap())
            .collect::<Vec<_>>(),
    );
    let out_letters: String = order
        .output_order
        .iter()
        .map(|&i| aus[i].picture.as_ref().unwrap().slice_types.letters())
        .collect();
    // ffprobe -show_frames (display order): I B P B B P B P B P B P B B P
    assert_eq!(out_letters, "IBPBBPBPBPBPBBP");
    for (k, au) in aus.iter().enumerate() {
        assert!(au.starts_with_aud());
        // x264 writes the smallest primary_pic_type: 0 for I, 1 for P, 2 for B pictures.
        let p = au.picture.as_ref().unwrap();
        assert_eq!(au.aud, Some(p.slice_types.primary_pic_type()));
        assert_eq!(p.structure, PictureStructure::Frame);
        assert_eq!(p.idr, k % 15 == 0);
        assert_eq!(au.sei.pic_timing_count, 1);
        assert_eq!(au.sei.buffering_period.is_some(), k % 15 == 0);
        if k % 15 == 0 {
            assert_eq!(au.sps_sent.iter().map(|u| u.id).collect::<Vec<_>>(), [0]);
            assert_eq!(au.pps_sent.iter().map(|u| u.id).collect::<Vec<_>>(), [0]);
        }
    }
    // The first access unit: AUD, SPS, PPS, three SEI NAL units (buffering period, x264's
    // user data, picture timing), the IDR slice.
    let types: Vec<u8> = aus[0].nals.iter().map(|n| n.nal_type().0).collect();
    assert_eq!(types, [9, 7, 8, 6, 6, 6, 5]);
    // Sizes add up to the file (every NAL unit with a 4- or 3-byte start code, as x264
    // writes them).
    let total: u64 = aus.iter().map(|a| a.annex_b_size()).sum();
    assert_eq!(total, common::read("sd_ibbp_hrd.264").len() as u64);
}

#[test]
fn hd1080i_mbaff_is_clean() {
    let data = common::read("hd1080i_mbaff.264");
    let aus = common::assemble(&data);
    assert_eq!(aus.len(), 8);
    for au in &aus {
        let p = au.picture.as_ref().unwrap();
        assert_eq!(p.structure, PictureStructure::MbaffFrame);
        // top field first: TopFieldOrderCnt one below BottomFieldOrderCnt
        assert_eq!(p.poc.bottom.unwrap() - p.poc.top.unwrap(), 1);
        assert_eq!(au.sei.pic_timing.unwrap().pic_struct, Some(3));
        assert_eq!(au.duration_fields(), 2);
    }
    let sps = aus[0].sps.clone().unwrap();
    assert!(!sps.frame_mbs_only && sps.mb_adaptive_frame_field);
    assert_eq!(sps.coded_size(), (1920, 1088));
    assert_eq!(sps.cropped_size(), (1920, 1080));
    assert_eq!(sps.crop, Some((0, 0, 0, 2)));
    let vs = common::verify(&data, Config::default());
    common::print_findings(&vs);
    assert!(vs.iter().all(|v| v.findings.is_empty()));
    let f = vs[1].facts.clone().unwrap();
    assert_eq!(f.scan, Scan::Interlaced);
    assert!(f.mbaff && !f.field_pictures);
    assert_eq!((f.profile_idc, f.level_idc), (77, 40));
    assert!(f.pic_struct_present);
    assert_eq!(f.bit_rate, Some(20_000_000));
}

#[test]
fn hd1080i_poc_mismatch_is_found() {
    // pic_struct 3 says top field first, delta_pic_order_cnt_bottom −1 says bottom first.
    assert_eq!(
        rules("hd1080i_mbaff_poc_mismatch.264"),
        set(&["SEI-PIC-STRUCT"])
    );
}

#[test]
fn sd_23976p() {
    let data = common::read("sd_23976p.264");
    let vs = common::verify(&data, Config::default());
    let f = vs[0].facts.clone().unwrap();
    assert_eq!(f.frame_rate, Some((24000, 1001)));
    // x264 through the library: fixed_frame_rate_flag 0, no colour description, no chroma
    // location, max_dec_frame_buffering = 4 references instead of MaxFrameBuffers 6.
    assert_eq!(
        rules("sd_23976p.264"),
        set(&[
            "FMT-DEC-FRAME-BUFFERING",
            "HRD-PARAMS",
            "VUI-CHROMA-LOC",
            "VUI-COLOR",
            "VUI-FIXED-FRAME-RATE",
        ])
    );
}

#[test]
fn sd_opengop() {
    let data = common::read("sd_opengop.264");
    let aus = common::assemble(&data);
    assert_eq!(aus.len(), 30);
    // non-IDR I pictures at 12 and 24 with a recovery point SEI (payloadType 6)
    for k in [12, 24] {
        let au = &aus[k];
        assert!(!au.is_idr() && au.is_intra() && au.is_random_access_candidate());
        let rp = au.sei.recovery_point.unwrap();
        assert_eq!(rp.recovery_frame_cnt, 0);
        assert!(rp.exact_match);
    }
    // frame_num wraps at MaxFrameNum 16
    assert_eq!(aus[26].picture.as_ref().unwrap().frame_num, 0);
    let vs = common::verify(&data, Config::default());
    assert_eq!(vs.len(), 3);
    assert_eq!(vs[0].entry, Entry::Idr);
    assert_eq!(vs[1].entry, Entry::RecoveryPoint);
    assert_eq!(vs[2].entry, Entry::RecoveryPoint);
    let ids = common::rule_counts(&vs);
    assert!(!ids.contains_key("FRAME-NUM-GAP"));
    assert!(!ids.contains_key("GROUP-OUTPUT-ORDER"));
}

#[test]
fn hd720p_baseline() {
    let aus = common::assemble(&common::read("hd720p_baseline.264"));
    assert!(aus.iter().all(|a| a.aud.is_none()));
    let sps = aus[0].sps.clone().unwrap();
    assert_eq!(sps.timing(), Some((1001, 120000)));
    assert_eq!(
        rules("hd720p_baseline.264"),
        set(&[
            "AU-AUD",
            "FMT-DEC-FRAME-BUFFERING",
            "HRD-PARAMS",
            "PROFILE",
            "PROFILE-CONSTRAINT-FLAGS",
            "VUI-CHROMA-LOC",
            "VUI-COLOR",
            "VUI-FIXED-FRAME-RATE",
        ])
    );
}

#[test]
fn cif_baseline() {
    assert_eq!(
        rules("cif_baseline.264"),
        set(&[
            "AU-AUD",
            "FMT-TABLE-9",
            "HRD-PARAMS",
            "LEVEL",
            "PROFILE",
            "PROFILE-CONSTRAINT-FLAGS",
            "VUI-CHROMA-LOC",
            "VUI-COLOR",
            "VUI-FIXED-FRAME-RATE",
            "VUI-TIMING",
        ])
    );
}

#[test]
fn sps_writer_round_trips_x264() {
    for name in [
        "sd_ibbp_hrd.264",
        "hd1080i_mbaff.264",
        "sd_opengop.264",
        "cif_baseline.264",
        "hd720p_baseline.264",
    ] {
        let data = common::read(name);
        let (nals, _) = split_annex_b(&data);
        let sps = nals.iter().find(|n| n[0] & 0x1F == 7).unwrap();
        let parsed = Sps::parse(&Nal::new(sps.to_vec()).unwrap().rbsp().unwrap()).unwrap();
        assert_eq!(common::write_sps(&parsed), sps.to_vec(), "{name}");
    }
}

/// Finds a box by its type in an MP4 file (a flat search: enough for ffmpeg's output).
fn find_box<'a>(data: &'a [u8], kind: &[u8; 4]) -> &'a [u8] {
    let at = data.windows(4).position(|w| w == kind).expect("box");
    let size = u32::from_be_bytes(data[at - 4..at].try_into().unwrap()) as usize;
    &data[at + 4..at - 4 + size]
}

#[test]
fn mp4_length_prefixed_matches_annex_b() {
    let mp4 = common::read("sd_ibbp_hrd.mp4");
    let cfg = AvcConfig::parse(find_box(&mp4, b"avcC")).unwrap();
    assert_eq!(cfg.length_size, 4);
    assert_eq!((cfg.profile_indication, cfg.level_indication), (100, 30));
    let mdat = find_box(&mp4, b"mdat");
    let nals = split_length_prefixed(mdat, cfg.length_size).unwrap();
    let mut asm = tb_h264::au::Assembler::new();
    for ps in cfg.sps.iter().chain(cfg.pps.iter()) {
        asm.add_out_of_band(&Nal::new(ps.clone()).unwrap()).unwrap();
    }
    let mut aus = Vec::new();
    for n in nals {
        aus.extend(asm.push(Nal::new(n.to_vec()).unwrap()));
    }
    aus.extend(asm.finish());
    let annex_b = common::assemble(&common::read("sd_ibbp_hrd.264"));
    assert_eq!(aus.len(), 15);
    for (a, b) in aus.iter().zip(annex_b.iter()) {
        let (pa, pb) = (a.picture.as_ref().unwrap(), b.picture.as_ref().unwrap());
        assert_eq!(pa.poc, pb.poc);
        assert_eq!(pa.frame_num, pb.frame_num);
        assert_eq!(pa.slice_types, pb.slice_types);
        // the coded slices are byte for byte the same
        let slice = |au: &tb_h264::au::AccessUnit| {
            au.nals
                .iter()
                .filter(|n| n.nal_type().is_vcl())
                .map(|n| n.bytes.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(slice(a), slice(b));
        assert!(a.nals.iter().any(|n| n.nal_type() == NalType::AUD));
    }
}

#[test]
fn repackage_restores_delimiter_and_parameter_sets() {
    use tb_h264::write::{Repackage, repackage};
    let data = common::read("hd720p_baseline.264");
    let aus = common::assemble(&data);
    let sps = aus[0].nals[0].bytes.clone();
    let pps = aus[0].nals[1].bytes.clone();
    // Strip the parameter sets from the IDR access unit, then repackage the stream.
    let mut stripped = Vec::new();
    for au in &aus {
        let nals: Vec<&[u8]> = au
            .nals
            .iter()
            .filter(|n| !matches!(n.nal_type(), NalType::SPS | NalType::PPS))
            .map(|n| n.bytes.as_slice())
            .collect();
        tb_h264::write::annex_b_access_unit(nals, &mut stripped);
    }
    let mut asm = tb_h264::au::Assembler::new();
    for ps in [&sps, &pps] {
        asm.add_out_of_band(&Nal::new(ps.clone()).unwrap()).unwrap();
    }
    let (nals, _) = split_annex_b(&stripped);
    let mut stripped_aus = Vec::new();
    for n in nals {
        stripped_aus.extend(asm.push(Nal::new(n.to_vec()).unwrap()));
    }
    stripped_aus.extend(asm.finish());
    let mut out = Vec::new();
    let sets = [sps.as_slice(), pps.as_slice()];
    for au in &stripped_aus {
        repackage(
            au,
            &Repackage {
                insert_aud: true,
                parameter_sets: &sets,
            },
            &mut out,
        );
    }
    let back = common::assemble(&out);
    assert_eq!(back.len(), aus.len());
    for (a, b) in back.iter().zip(aus.iter()) {
        assert!(a.starts_with_aud());
        let slices = |au: &tb_h264::au::AccessUnit| {
            au.nals
                .iter()
                .filter(|n| n.nal_type().is_vcl())
                .map(|n| n.bytes.clone())
                .collect::<Vec<_>>()
        };
        // coded slices untouched
        assert_eq!(slices(a), slices(b));
    }
    // AUD, SPS, PPS, then the original SEI and slice, in that order
    let types: Vec<u8> = back[0].nals.iter().map(|n| n.nal_type().0).collect();
    assert_eq!(types, [9, 7, 8, 6, 5]);
    assert_eq!(back[0].aud, Some(0));
    assert_eq!(back[1].aud, Some(1));
    // and the AU-AUD findings are gone
    let ids = common::rule_counts(&common::verify(&out, Config::default()));
    assert!(!ids.contains_key("AU-AUD"));
    assert!(!ids.contains_key("SRAP-PARAMS"));
}
