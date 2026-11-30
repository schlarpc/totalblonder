//! Streams built bit by bit: field pictures (PAFF), 3:2 pull-down with pic_struct, and A/53
//! captions, AFD and bar data added to a real stream with the writers. libx264 makes none of
//! these through ffmpeg. tests/external.rs checks the synthetic headers with
//! `ffmpeg -bsf:v trace_headers`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "tests"
)]

mod common;

use common::{Pic, join, paff_pics, paff_sps, synth_aus, synth_pps, synth_sps};
use tb_h264::au::PictureStructure;
use tb_h264::order::{OrderKey, PictureClock};
use tb_h264::sei::T35;
use tb_h264::verify::{Config, Entry, Scan};
use tb_h264::write::{Bars, t35_afd, t35_bar_data, t35_cc_data};

/// Two groups of field pictures (PAFF), the second entered at a non-IDR I field.
fn paff_stream() -> Vec<u8> {
    let mut pics = paff_pics(0, true);
    // a second group starting with a non-IDR I field and a recovery point
    let mut g2 = paff_pics(2, false);
    for p in &mut g2 {
        p.poc_lsb += 8;
    }
    g2[0].recovery_point = true;
    pics.extend(g2);
    join(&synth_aus(&paff_sps(), &synth_pps(0), &pics))
}

#[test]
fn paff_fields_pair_and_order() {
    let aus = common::assemble(&paff_stream());
    assert_eq!(aus.len(), 16);
    let structures: Vec<PictureStructure> = aus
        .iter()
        .map(|a| a.picture.as_ref().unwrap().structure)
        .collect();
    for (k, s) in structures.iter().enumerate() {
        let want = if k % 2 == 0 {
            PictureStructure::TopField
        } else {
            PictureStructure::BottomField
        };
        assert_eq!(*s, want);
    }
    let seconds: Vec<bool> = aus
        .iter()
        .map(|a| a.picture.as_ref().unwrap().second_field)
        .collect();
    assert_eq!(seconds, (0..16).map(|k| k % 2 == 1).collect::<Vec<_>>());
    let pocs: Vec<i64> = aus
        .iter()
        .map(|a| a.picture.as_ref().unwrap().poc.pic_order_cnt())
        .collect();
    assert_eq!(pocs, [0, 1, 6, 7, 2, 3, 4, 5, 8, 9, 14, 15, 10, 11, 12, 13]);
    assert!(aus.iter().all(|a| a.duration_fields() == 1));
    assert!(aus[8].is_random_access_candidate());
    assert!(!aus[9].is_random_access_candidate());
    // The second field of the I picture is a P field; the SRAP is still the I field.
    let vs = common::verify(&paff_stream(), Config::default());
    common::print_findings(&vs);
    assert_eq!(vs.len(), 2);
    assert_eq!(vs[0].entry, Entry::Idr);
    assert_eq!(vs[1].entry, Entry::RecoveryPoint);
    // No HRD in the synthetic stream: only the advisory.
    assert_eq!(
        common::rule_counts(&vs).keys().copied().collect::<Vec<_>>(),
        ["HRD-PARAMS"]
    );
    assert!(vs.iter().all(|v| v.passable()));
    let f = vs[1].facts.clone().unwrap();
    assert_eq!(f.scan, Scan::Interlaced);
    assert!(f.field_pictures && !f.mbaff);
    assert_eq!(f.size, (1920, 1080));
    assert_eq!(vs[0].reorder_depth, 1);
}

#[test]
fn paff_stamps_fields_on_the_grid() {
    let aus = common::assemble(&paff_stream());
    let keys: Vec<OrderKey> = aus[..8].iter().filter_map(OrderKey::of).collect();
    let mut clock = PictureClock::new(450_450, 2, 0);
    let s = clock.stamp_run(&keys).unwrap();
    // decoding times step by one field
    for (k, st) in s.iter().enumerate() {
        assert_eq!(st.dts, k as i64 * 450_450);
    }
    // output order: I0 P1 | B2 B3 | B4 B5 | P6 P7, presented from one frame after the start
    let pts: Vec<i64> = s.iter().map(|st| st.pts / 450_450).collect();
    assert_eq!(pts, [2, 3, 8, 9, 4, 5, 6, 7]);
}

#[test]
fn pulldown_frames_last_two_and_three_fields() {
    // 23.976 film sent as 29.97 interlaced: pic_struct 5 (TBT), 4 (BT), 6 (BTB), 3 (TB).
    let mut sps = synth_sps(45, 30, true, 30);
    if let Some(v) = sps.vui.as_mut() {
        v.aspect_ratio_idc = Some(3);
        v.colour = Some((6, 6, 6));
        if let Some(r) = v.restriction.as_mut() {
            r.max_dec_frame_buffering = 6;
            r.max_num_reorder_frames = 0;
        }
    }
    let mut pics = Vec::new();
    for (k, ps) in [5u8, 4, 6, 3, 5, 4, 6, 3].iter().enumerate() {
        let k = k as u32;
        let mut p = if k == 0 {
            Pic::new(0, 2, true, 3, 0, 0)
        } else {
            Pic::new(0, 0, false, 2, k, 2 * k)
        };
        p.pic_struct = Some(*ps);
        pics.push(p);
    }
    let stream = join(&synth_aus(&sps, &synth_pps(0), &pics));
    let aus = common::assemble(&stream);
    let durations: Vec<u32> = aus.iter().map(|a| a.duration_fields()).collect();
    assert_eq!(durations, [3, 2, 3, 2, 3, 2, 3, 2]);
    let keys: Vec<OrderKey> = aus.iter().filter_map(OrderKey::of).collect();
    let mut clock = PictureClock::new(450_450, 0, 0);
    let s = clock.stamp_run(&keys).unwrap();
    let dts: Vec<i64> = s.iter().map(|st| st.dts / 450_450).collect();
    assert_eq!(dts, [0, 3, 5, 8, 10, 13, 15, 18]);
    assert_eq!(clock.next_dts(), 20 * 450_450);
    let vs = common::verify(&stream, Config::default());
    common::print_findings(&vs);
    let ids = common::rule_counts(&vs);
    assert_eq!(ids.keys().copied().collect::<Vec<_>>(), ["HRD-PARAMS"]);
    assert_eq!(vs[0].facts.clone().unwrap().scan, Scan::Interlaced);
}

#[test]
fn field_parity_breaks_are_found() {
    let mut sps = synth_sps(45, 30, true, 30);
    if let Some(v) = sps.vui.as_mut() {
        v.aspect_ratio_idc = Some(3);
        v.colour = Some((6, 6, 6));
        if let Some(r) = v.restriction.as_mut() {
            r.max_dec_frame_buffering = 6;
            r.max_num_reorder_frames = 0;
        }
    }
    // TB then BT: the second frame starts with the bottom field after a bottom field.
    let mut pics = vec![
        Pic::new(0, 2, true, 3, 0, 0),
        Pic::new(0, 0, false, 2, 1, 2),
    ];
    pics[0].pic_struct = Some(3);
    pics[1].pic_struct = Some(4);
    let stream = join(&synth_aus(&sps, &synth_pps(0), &pics));
    let vs = common::verify(&stream, Config::default());
    assert!(common::rule_counts(&vs).contains_key("FIELD-PARITY"));
}

/// The SD fixture with an SEI NAL unit of the given T.35 payloads before the slice of every
/// access unit.
fn with_user_data(payloads: impl Fn(usize) -> Vec<Vec<u8>>) -> Vec<u8> {
    let mut aus = common::au_nals(&common::read("sd_ibbp_hrd.264"));
    for (k, au) in aus.iter_mut().enumerate() {
        let p = payloads(k);
        if p.is_empty() {
            continue;
        }
        let msgs: Vec<(u32, &[u8])> = p.iter().map(|v| (4, v.as_slice())).collect();
        let sei = tb_h264::write::sei_nal(&msgs);
        let at = au
            .iter()
            .position(|n| n[0] & 0x1F == 5 || n[0] & 0x1F == 1)
            .unwrap();
        au.insert(at, sei);
    }
    join(&aus)
}

/// 20 constructs per picture at 29.97: two CEA-608 pairs and 18 DTVCC.
fn captions_29_97() -> Vec<[u8; 3]> {
    let mut v = vec![[0x04, 0x94, 0x2C], [0x01, 0x80, 0x80]];
    v.push([0x07, 0x02, 0x21]);
    while v.len() < 20 {
        v.push([0x02, 0x00, 0x00]);
    }
    v
}

#[test]
fn captions_afd_and_bars_written_and_found() {
    let stream = with_user_data(|_| {
        vec![
            t35_cc_data(&captions_29_97(), true).unwrap(),
            t35_afd(Some(0b1001)).unwrap(),
            t35_bar_data(Bars::LeftRight(89, 630)).unwrap(),
        ]
    });
    let aus = common::assemble(&stream);
    for au in &aus {
        let caps: Vec<_> = au.sei.captions().collect();
        assert_eq!(caps.len(), 1);
        assert_eq!(caps[0].constructs.len(), 20);
        assert!(caps[0].constructs.iter().all(|c| c.markers_ok));
        assert!(
            au.sei
                .t35
                .iter()
                .any(|t| matches!(t, T35::Afd(a) if a.active_format == Some((9, 15))))
        );
        assert!(
            au.sei
                .t35
                .iter()
                .any(|t| matches!(t, T35::Bars { bars, .. } if bars.left == Some(89)))
        );
    }
    let vs = common::verify(&stream, Config::default());
    common::print_findings(&vs);
    assert!(vs.iter().all(|v| v.findings.is_empty()));
    let f = vs[0].facts.clone().unwrap();
    assert!(f.captions && f.afd && f.bar_data);
}
