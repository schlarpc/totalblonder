//! A detecting test for the checked rules: each test breaks one thing in a clean stream (the
//! SD fixture, or a synthetic one) and expects the rule to be reported.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "tests"
)]

mod common;

use std::collections::BTreeSet;

use common::{
    Pic, au_nals, join, paff_pics, paff_sps, rewrite_sps, synth_aus, synth_pps, synth_sps,
    write_pps,
};
use tb_h264::hrd::HrdModelParams;
use tb_h264::nal::Nal;
use tb_h264::order::{OrderKey, PictureClock};
use tb_h264::pps::Pps;
use tb_h264::sps::{CpbSchedule, HrdParameters, Sps};
use tb_h264::verify::{AuTiming, Config, Verifier};
use tb_h264::write::{Bars, sei_nal, t35_bar_data, t35_cc_data};

fn ids(stream: &[u8], cfg: Config) -> BTreeSet<&'static str> {
    let vs = common::verify(stream, cfg);
    common::print_findings(&vs);
    common::rule_counts(&vs).keys().copied().collect()
}

#[track_caller]
fn expect(stream: &[u8], id: &str) {
    expect_cfg(stream, Config::default(), id);
}

#[track_caller]
fn expect_cfg(stream: &[u8], cfg: Config, id: &str) {
    let found = ids(stream, cfg);
    assert!(found.contains(id), "{id} not in {found:?}");
}

fn sd() -> Vec<u8> {
    common::read("sd_ibbp_hrd.264")
}

fn sd_aus() -> Vec<Vec<Vec<u8>>> {
    au_nals(&sd())
}

fn slice_index(au: &[Vec<u8>]) -> usize {
    au.iter()
        .position(|n| matches!(n[0] & 0x1F, 1 | 5))
        .unwrap()
}

#[test]
fn clean_baseline_for_these_tests() {
    assert!(ids(&sd(), Config::default()).is_empty());
}

// ---- NAL units ---------------------------------------------------------------------------

#[test]
fn nal_types() {
    for (t, id) in [
        (17u8, "NAL-RESERVED"),
        (2, "NAL-PARTITIONS"),
        (14, "NAL-UNEXPECTED"),
        (24, "NAL-UNEXPECTED"),
    ] {
        let mut aus = sd_aus();
        // after the slice (types 2 to 4 and 14 before it would start new pictures)
        aus[3].push(vec![t, 0x80]);
        expect(&join(&aus), id);
    }
}

#[test]
fn forbidden_bit_and_emulation() {
    let mut aus = sd_aus();
    let i = slice_index(&aus[4]);
    aus[4][i][0] |= 0x80;
    expect(&join(&aus), "NAL-FORBIDDEN-BIT");
    let mut aus = sd_aus();
    let i = slice_index(&aus[4]);
    let n = aus[4][i].len();
    aus[4][i].splice(n - 2..n - 2, [0, 0, 3, 7]);
    expect(&join(&aus), "NAL-EMULATION");
}

#[test]
fn syntax_errors_by_kind() {
    // SPS cut short
    let mut aus = sd_aus();
    aus[15][1].truncate(6);
    expect(&join(&aus), "SPS-SYNTAX");
    // PPS with a byte after its trailing bits
    let mut aus = sd_aus();
    aus[15][2].push(0x55);
    expect(&join(&aus), "PPS-SYNTAX");
    // SEI whose payload overruns the NAL unit
    let mut aus = sd_aus();
    aus[5][1] = vec![0x06, 0x05, 0x40, 0x01, 0x80];
    expect(&join(&aus), "SEI-SYNTAX");
    // AUD with an extra byte
    let mut aus = sd_aus();
    aus[6][0] = vec![0x09, 0x50, 0x01];
    expect(&join(&aus), "AUD-SYNTAX");
    // slice header with first_mb_in_slice beyond the picture
    let sps = synth_sps(45, 30, true, 30);
    let mut p = Pic::new(0, 2, true, 3, 0, 0);
    p.first_mb = 5000;
    expect(
        &join(&synth_aus(&sps, &synth_pps(0), &[p])),
        "SLICE-HEADER-SYNTAX",
    );
}

#[test]
fn missing_pps() {
    let sps = synth_sps(45, 30, true, 30);
    let mut p = Pic::new(0, 2, true, 3, 0, 0);
    p.pps_id = 5;
    expect(&join(&synth_aus(&sps, &synth_pps(0), &[p])), "PS-MISSING");
}

// ---- Access units ------------------------------------------------------------------------

#[test]
fn access_unit_delimiter() {
    let mut aus = sd_aus();
    aus[3].remove(0);
    expect(&join(&aus), "AU-AUD");
    let mut aus = sd_aus();
    let aud = aus[3].remove(0);
    aus[3].insert(1, aud);
    expect(&join(&aus), "AU-AUD-FIRST");
    let mut aus = sd_aus();
    // primary_pic_type 0 (I only) on a B picture
    aus[2][0] = vec![0x09, 0x10];
    expect(&join(&aus), "AU-AUD-TYPE");
}

#[test]
fn buffering_period_first() {
    let mut aus = sd_aus();
    // AU 0: AUD SPS PPS SEI(bp) SEI(user data) SEI(pt) slice: move the picture timing first
    let pt = aus[0].remove(5);
    aus[0].insert(3, pt);
    expect(&join(&aus), "AU-BP-FIRST");
}

#[test]
fn end_of_sequence_and_filler_order() {
    let mut aus = sd_aus();
    let i = slice_index(&aus[4]);
    aus[4].insert(i, vec![0x0A]);
    expect(&join(&aus), "AU-EOS-ORDER");
    let mut aus = sd_aus();
    let i = slice_index(&aus[4]);
    aus[4].insert(i, vec![0x0C, 0xFF, 0x80]);
    expect(&join(&aus), "AU-BEFORE-SLICE");
}

#[test]
fn sei_after_slices_begins_the_next_access_unit() {
    // An SEI after the slices belongs to the next access unit (§7.4.1.2.3): its delimiter is
    // then not first.
    let mut aus = sd_aus();
    let sei = aus[4][1].clone();
    aus[4].push(sei.clone());
    expect(&join(&aus), "AU-AUD-FIRST");
    // At the end of the stream it is an access unit without a picture.
    let mut aus = sd_aus();
    aus.last_mut().unwrap().push(sei);
    expect(&join(&aus), "AU-NO-PICTURE");
}

#[test]
fn slice_order() {
    let mut aus = sd_aus();
    let i = slice_index(&aus[4]);
    let s = aus[4][i].clone();
    aus[4].push(s);
    expect(&join(&aus), "SLICE-ORDER");
}

#[test]
fn idr_slices() {
    let sps = synth_sps(45, 30, true, 30);
    let p = Pic::new(0, 0, true, 3, 0, 0); // IDR with a P slice
    expect(
        &join(&synth_aus(&sps, &synth_pps(0), &[p])),
        "SLICE-IDR-TYPE",
    );
    let p = Pic::new(0, 2, true, 3, 3, 0); // IDR with frame_num 3
    expect(
        &join(&synth_aus(&sps, &synth_pps(0), &[p])),
        "SLICE-IDR-FRAME-NUM",
    );
    let p = Pic::new(0, 2, true, 3, 0, 4); // IDR with POC 4
    expect(&join(&synth_aus(&sps, &synth_pps(0), &[p])), "POC-IDR-ZERO");
}

#[test]
fn frame_num_gap() {
    let mut aus = sd_aus();
    aus.remove(3); // a reference P picture
    expect(&join(&aus), "FRAME-NUM-GAP");
}

#[test]
fn unpaired_field() {
    let mut pics = paff_pics(0, true);
    pics.remove(3); // the bottom field of the P pair
    expect(
        &join(&synth_aus(&paff_sps(), &synth_pps(0), &pics)),
        "FIELD-UNPAIRED",
    );
}

#[test]
fn poc_duplicate_and_range() {
    let sps = synth_sps(45, 30, true, 30);
    let mut pics = vec![
        Pic::new(0, 2, true, 3, 0, 0),
        Pic::new(0, 0, false, 2, 1, 4),
    ];
    pics.push(Pic::new(0, 0, false, 2, 2, 4));
    expect(
        &join(&synth_aus(&sps, &synth_pps(0), &pics)),
        "POC-DUPLICATE",
    );
    let mut pics = vec![
        Pic::new(0, 2, true, 3, 0, 0),
        Pic::new(0, 0, false, 2, 1, 4),
    ];
    pics[1].delta_bottom = i32::MAX;
    expect(&join(&synth_aus(&sps, &synth_pps(0), &pics)), "POC-RANGE");
}

// ---- Parameter sets ----------------------------------------------------------------------

#[test]
fn parameter_set_changes() {
    // an SPS with other content in a non-IDR access unit
    let mut aus = sd_aus();
    let sps = aus[0][1].clone();
    let rbsp = Nal::new(sps).unwrap().rbsp().unwrap();
    let mut s = Sps::parse(&rbsp).unwrap();
    if let Some(v) = s.vui.as_mut() {
        v.overscan_appropriate = Some(true);
    }
    aus[5].insert(1, common::write_sps(&s));
    expect(&join(&aus), "SPS-CHANGE");
    // a PPS with other content between SRAPs
    let mut aus = sd_aus();
    let rbsp = Nal::new(aus[0][2].clone()).unwrap().rbsp().unwrap();
    let mut p = Pps::parse(&rbsp, &s).unwrap();
    p.chroma_qp_index_offset += 1;
    aus[5].insert(1, write_pps(&p));
    expect(&join(&aus), "PPS-CHANGE");
}

#[test]
fn sps_rules() {
    type Edit = Box<dyn Fn(&mut Sps)>;
    let cases: Vec<(&str, Edit)> = vec![
        ("SPS-CROP", Box::new(|s| s.crop = Some((0, 0, 0, 300)))),
        ("SPS-REF-FRAMES", Box::new(|s| s.max_num_ref_frames = 7)),
        (
            "VUI-BUFFERING",
            Box::new(|s| {
                let r = s.vui.as_mut().unwrap().restriction.as_mut().unwrap();
                r.max_num_reorder_frames = 6;
                r.max_dec_frame_buffering = 5;
            }),
        ),
        (
            "VUI-TIMING-ZERO",
            Box::new(|s| s.vui.as_mut().unwrap().timing = Some((0, 60000))),
        ),
        ("SPS-VUI", Box::new(|s| s.vui = None)),
        ("SPS-GAPS", Box::new(|s| s.gaps_in_frame_num_allowed = true)),
        (
            "VUI-ASPECT",
            Box::new(|s| s.vui.as_mut().unwrap().aspect_ratio_idc = None),
        ),
        (
            "VUI-COLOR",
            Box::new(|s| s.vui.as_mut().unwrap().colour = None),
        ),
        (
            "VUI-COLOR-PREFERRED",
            Box::new(|s| s.vui.as_mut().unwrap().colour = Some((1, 1, 1))),
        ),
        (
            "VUI-CHROMA-LOC",
            Box::new(|s| s.vui.as_mut().unwrap().chroma_loc = None),
        ),
        (
            "VUI-TIMING",
            Box::new(|s| s.vui.as_mut().unwrap().timing = Some((2002, 120000))),
        ),
        (
            "VUI-FIXED-FRAME-RATE",
            Box::new(|s| s.vui.as_mut().unwrap().fixed_frame_rate = false),
        ),
        (
            "PROFILE-CONSTRAINT-FLAGS",
            Box::new(|s| s.constraint_flags = 0x10),
        ),
        (
            "PROFILE-RESERVED-BITS",
            Box::new(|s| s.constraint_flags = 0x01),
        ),
        (
            "PROFILE-SPS-TOOLS",
            Box::new(|s| s.bit_depth_luma_minus8 = 2),
        ),
        ("LEVEL", Box::new(|s| s.level_idc = 31)),
        (
            "LEVEL-DIRECT-8X8",
            Box::new(|s| s.direct_8x8_inference = false),
        ),
        (
            "LEVEL-DPB",
            Box::new(|s| {
                s.vui
                    .as_mut()
                    .unwrap()
                    .restriction
                    .as_mut()
                    .unwrap()
                    .max_dec_frame_buffering = 16
            }),
        ),
        (
            "FMT-DEC-FRAME-BUFFERING",
            Box::new(|s| {
                s.vui
                    .as_mut()
                    .unwrap()
                    .restriction
                    .as_mut()
                    .unwrap()
                    .max_dec_frame_buffering = 5
            }),
        ),
        (
            "REORDER-DEPTH",
            Box::new(|s| {
                s.vui
                    .as_mut()
                    .unwrap()
                    .restriction
                    .as_mut()
                    .unwrap()
                    .max_num_reorder_frames = 0
            }),
        ),
        (
            "FMT-TABLE-9",
            Box::new(|s| s.vui.as_mut().unwrap().aspect_ratio_idc = Some(1)),
        ),
        (
            "VUI-HRD-LENGTHS",
            Box::new(|s| {
                let v = s.vui.as_mut().unwrap();
                let mut h = v.nal_hrd.clone().unwrap();
                h.time_offset_length = 0;
                v.vcl_hrd = Some(h);
                v.nal_hrd.as_mut().unwrap().time_offset_length = 24;
            }),
        ),
        (
            "LEVEL-HRD",
            Box::new(|s| {
                let h = s.vui.as_mut().unwrap().nal_hrd.as_mut().unwrap();
                h.schedules[0].bit_rate = 16_000_000;
            }),
        ),
        (
            "HRD-SCTE-RATE",
            Box::new(|s| {
                let h = s.vui.as_mut().unwrap().nal_hrd.as_mut().unwrap();
                h.schedules[0].cpb_size = 15_008_000;
            }),
        ),
    ];
    for (id, f) in cases {
        let stream = rewrite_sps(&sd(), f);
        println!("--- {id}");
        expect(&stream, id);
    }
}

#[test]
fn profile_and_chroma() {
    let mut sps = synth_sps(45, 30, true, 30);
    sps.profile_idc = 110;
    expect(
        &join(&synth_aus(
            &sps,
            &synth_pps(0),
            &[Pic::new(0, 2, true, 3, 0, 0)],
        )),
        "PROFILE",
    );
    let mut sps = synth_sps(45, 30, true, 30);
    sps.chroma_format_idc = 2;
    expect(
        &join(&synth_aus(
            &sps,
            &synth_pps(0),
            &[Pic::new(0, 2, true, 3, 0, 0)],
        )),
        "CHROMA-420",
    );
    // SI slices
    let sps = synth_sps(45, 30, true, 30);
    expect(
        &join(&synth_aus(
            &sps,
            &synth_pps(0),
            &[Pic::new(0, 4, true, 3, 0, 0)],
        )),
        "PROFILE-SLICE-TYPES",
    );
    // slice groups, and the High PPS elements in a Main stream
    let mut pps = synth_pps(0);
    pps.redundant_pic_cnt_present = true;
    let p = Pic::new(0, 2, true, 3, 0, 0);
    let mut aus = synth_aus(&sps, &synth_pps(0), &[p]);
    aus[0][2] = write_pps(&pps);
    expect(&join(&aus), "PROFILE-PPS-TOOLS");
    let mut aus = au_nals(&common::read("hd1080i_mbaff.264"));
    let s = Sps::parse(&Nal::new(aus[0][1].clone()).unwrap().rbsp().unwrap()).unwrap();
    let mut p = Pps::parse(&Nal::new(aus[0][2].clone()).unwrap().rbsp().unwrap(), &s).unwrap();
    p.high = Some((true, false, 0));
    for au in aus.iter_mut() {
        for n in au.iter_mut() {
            if n[0] & 0x1F == 8 {
                *n = write_pps(&p);
            }
        }
    }
    expect(&join(&aus), "PROFILE-PPS-TOOLS");
}

#[test]
fn level_limits_on_size_and_structure() {
    let hd = common::read("hd1080i_mbaff.264");
    expect(&rewrite_sps(&hd, |s| s.level_idc = 30), "LEVEL-FRAME-SIZE");
    expect(
        &rewrite_sps(&hd, |s| s.level_idc = 42),
        "LEVEL-FRAME-MBS-ONLY",
    );
    expect(
        &rewrite_sps(&hd, |s| s.crop = Some((0, 0, 2, 0))),
        "FMT-1080-CROP",
    );
    expect(
        &rewrite_sps(&hd, |s| s.max_num_ref_frames = 5),
        "FMT-REF-FRAMES",
    );
}

#[test]
fn level_limits_on_timing() {
    // Decoding times 0.1 ms apart: too fast for MaxMBPS, and the pictures too big.
    let aus = common::assemble(&sd());
    let mut v = Verifier::new(Config::default());
    for (k, au) in aus[..15].iter().enumerate() {
        let t = k as i64 * 2_700;
        v.push(
            au,
            AuTiming {
                dts: t,
                pts: t + 900_900,
            },
        );
    }
    let g = v.end_group(None);
    let got: BTreeSet<&str> = g.counts.keys().map(|r| r.info().id).collect();
    assert!(got.contains("LEVEL-MBPS"), "{got:?}");
    assert!(got.contains("LEVEL-AU-SIZE"), "{got:?}");
    // Many slices per picture at level 3: SliceRate 22 allows 61 per 1/29.97 s.
    let sps = synth_sps(45, 30, true, 30);
    let mut p = Pic::new(0, 2, true, 3, 0, 0);
    p.slices = 100;
    let mut q = Pic::new(0, 0, false, 2, 1, 2);
    q.slices = 100;
    expect(
        &join(&synth_aus(&sps, &synth_pps(0), &[p, q])),
        "LEVEL-SLICES",
    );
}

#[test]
fn format_changes() {
    let mut stream = sd();
    stream.extend(common::read("hd1080i_mbaff.264"));
    stream.extend(sd());
    let found = ids(&stream, Config::default());
    assert!(found.contains("FMT-SIZE-CHANGE"), "{found:?}");
    assert!(found.contains("FMT-CHANGE"), "{found:?}");
    expect_cfg(
        &sd(),
        Config {
            field_ticks: Some(540_000),
            ..Config::default()
        },
        "FMT-GRID",
    );
}

// ---- SEI and timing ----------------------------------------------------------------------

#[test]
fn picture_timing_and_buffering_period_presence() {
    let mut aus = sd_aus();
    aus[4].remove(1); // the picture timing SEI
    expect(&join(&aus), "SEI-PIC-TIMING");
    let mut aus = sd_aus();
    aus[15].remove(3); // the buffering period SEI of the second IDR
    expect(&join(&aus), "SEI-BUFFERING-PERIOD");
}

#[test]
fn pic_struct_values() {
    let sps = synth_sps(45, 30, true, 30);
    let mut p = Pic::new(0, 2, true, 3, 0, 0);
    p.pic_struct = Some(9);
    expect(
        &join(&synth_aus(&sps, &synth_pps(0), &[p])),
        "SEI-PIC-STRUCT",
    );
    let mut p = Pic::new(0, 2, true, 3, 0, 0);
    p.pic_struct = Some(1); // a field pic_struct on a frame
    expect(
        &join(&synth_aus(&sps, &synth_pps(0), &[p])),
        "SEI-PIC-STRUCT",
    );
}

fn hrd_sps(bit_rate: u64, cpb: u64, cbr: bool) -> Sps {
    let mut s = synth_sps(45, 30, true, 30);
    let v = s.vui.as_mut().unwrap();
    v.aspect_ratio_idc = Some(3);
    v.colour = Some((6, 6, 6));
    v.restriction.as_mut().unwrap().max_dec_frame_buffering = 6;
    v.nal_hrd = Some(HrdParameters {
        bit_rate_scale: 0,
        cpb_size_scale: 0,
        schedules: vec![CpbSchedule {
            bit_rate,
            cpb_size: cpb,
            cbr,
        }],
        initial_cpb_removal_delay_length: 24,
        cpb_removal_delay_length: 24,
        dpb_output_delay_length: 24,
        time_offset_length: 0,
    });
    v.low_delay_hrd = Some(false);
    v.pic_struct_present = false;
    s
}

/// I P P P ... at 29.97 with picture timing delays as given.
fn hrd_pics(n: u32, init: u32, delays: impl Fn(u32) -> (u32, u32)) -> Vec<Pic> {
    (0..n)
        .map(|k| {
            let mut p = if k == 0 {
                Pic::new(0, 2, true, 3, 0, 0)
            } else {
                Pic::new(0, 0, false, 2, k, 2 * k)
            };
            if k == 0 {
                p.bp = Some((init, 0));
            }
            p.delays = Some(delays(k));
            p
        })
        .collect()
}

#[test]
fn hrd_timing_rules() {
    let sps = hrd_sps(4_000_000, 4_000_000, false);
    let pps = synth_pps(0);
    // clean: removal every 2 ticks of 1/59.94 s, output immediately
    let clean = join(&synth_aus(&sps, &pps, &hrd_pics(6, 45_000, |k| (2 * k, 0))));
    assert!(ids(&clean, Config::default()).is_empty());
    // removal delays that disagree with the frame grid
    let off = join(&synth_aus(&sps, &pps, &hrd_pics(6, 45_000, |k| (3 * k, 0))));
    expect(&off, "HRD-GRID");
    // output times that are not one frame apart with fixed_frame_rate_flag 1
    let out = join(&synth_aus(
        &sps,
        &pps,
        &hrd_pics(6, 45_000, |k| (2 * k, k % 2)),
    ));
    expect(&out, "SEI-OUTPUT-TIMING");
    // initial delay beyond 90000 × CpbSize ÷ BitRate, and beyond 3 s
    let big = hrd_sps(1_000_000, 4_000_000, false);
    let late = join(&synth_aus(
        &big,
        &pps,
        &hrd_pics(3, 380_000, |k| (2 * k, 0)),
    ));
    expect(&late, "HRD-DELAY-RANGE");
    expect(&late, "SRAP-INITIAL-DELAY");
    let slow = join(&synth_aus(
        &big,
        &pps,
        &hrd_pics(3, 100_000, |k| (2 * k, 0)),
    ));
    expect(&slow, "SRAP-INITIAL-DELAY-FAST");
    // a buffering period naming another SPS
    let mut aus = synth_aus(&sps, &pps, &hrd_pics(2, 45_000, |k| (2 * k, 0)));
    let mut other = sps.clone();
    other.id = 1;
    aus[0].insert(1, common::write_sps(&other));
    // patch the buffering period's sps id: rebuild the SEI with id 1
    let mut b = common::Bits::default();
    b.ue(1).u(24, 45_000).u(24, 0);
    let bp = common::finish_payload(b);
    let mut b = common::Bits::default();
    b.u(24, 0).u(24, 0);
    let pt = common::finish_payload(b);
    let sei_at = aus[0].iter().position(|n| n[0] & 0x1F == 6).unwrap();
    aus[0][sei_at] = sei_nal(&[(0, &bp), (1, &pt)]);
    expect(&join(&aus), "SEI-BP-SPS");
}

#[test]
fn hrd_buffer_rules() {
    // the SD stream (about 155 kbit/s) through a 50 kbit/s pipe: its pictures arrive late
    expect_cfg(
        &sd(),
        Config {
            hrd_override: Some(vec![HrdModelParams {
                bit_rate: 50_000,
                cpb_size: 50_000,
                cbr: false,
            }]),
            ..Config::default()
        },
        "HRD-UNDERFLOW",
    );
    // constant 15 Mbit/s into a 200 kbit buffer: it overflows
    expect_cfg(
        &sd(),
        Config {
            hrd_override: Some(vec![HrdModelParams {
                bit_rate: 15_000_000,
                cpb_size: 200_000,
                cbr: true,
            }]),
            ..Config::default()
        },
        "HRD-OVERFLOW",
    );
    // a later buffering period with an initial delay above Ceil(tg,90)
    let sps = hrd_sps(4_000_000, 4_000_000, false);
    let mut pics = hrd_pics(4, 45_000, |k| (2 * k, 0));
    pics[2].bp = Some((89_000, 0));
    pics[2].delays = Some((4, 0));
    pics[3].delays = Some((2, 0));
    expect(
        &join(&synth_aus(&sps, &synth_pps(0), &pics)),
        "HRD-INITIAL-DELAY",
    );
    // no NAL HRD
    expect(&common::read("sd_23976p.264"), "HRD-PARAMS");
}

#[test]
fn low_delay_timing() {
    let mut sps = hrd_sps(4_000_000, 4_000_000, false);
    let v = sps.vui.as_mut().unwrap();
    v.timing = None;
    v.low_delay_hrd = Some(true);
    let stream = join(&synth_aus(
        &sps,
        &synth_pps(0),
        &hrd_pics(2, 45_000, |k| (2 * k, 0)),
    ));
    expect(&stream, "VUI-LOW-DELAY-TIMING");
}

// ---- Captions, AFD, bars -----------------------------------------------------------------

fn with_t35(payload: impl Fn(usize) -> Option<Vec<u8>>) -> Vec<u8> {
    let mut aus = sd_aus();
    for (k, au) in aus.iter_mut().enumerate() {
        if let Some(p) = payload(k) {
            let i = slice_index(au);
            au.insert(i, sei_nal(&[(4, &p)]));
        }
    }
    join(&aus)
}

fn cc20() -> Vec<[u8; 3]> {
    let mut v = vec![[0x04, 0x94, 0x2C], [0x01, 0x80, 0x80]];
    while v.len() < 20 {
        v.push([0x02, 0, 0]);
    }
    v
}

#[test]
fn caption_rules() {
    // marker byte 0x00 instead of 0xFF
    expect(
        &with_t35(|_| {
            let mut p = t35_cc_data(&cc20(), true).unwrap();
            *p.last_mut().unwrap() = 0;
            Some(p)
        }),
        "T35-MARKER",
    );
    // reserved byte after cc_count not 0xFF
    expect(
        &with_t35(|_| {
            let mut p = t35_cc_data(&cc20(), true).unwrap();
            p[9] = 0x00;
            Some(p)
        }),
        "CC-SYNTAX",
    );
    // a 608 pair after DTVCC
    expect(
        &with_t35(|_| {
            let mut v = cc20();
            v.swap(1, 5);
            Some(t35_cc_data(&v, true).unwrap())
        }),
        "CC-608-FIRST",
    );
    // 31 constructs per frame at 29.97
    expect(
        &with_t35(|_| Some(t35_cc_data(&[[0x02, 0, 0]; 31], true).unwrap())),
        "CC-COUNT",
    );
    // captions missing from one picture
    expect(
        &with_t35(|k| (k != 7).then(|| t35_cc_data(&cc20(), true).unwrap())),
        "CC-PRESENCE",
    );
    // reserved user_data_type_code
    expect(
        &with_t35(|_| Some(vec![0xB5, 0, 0x31, b'G', b'A', b'9', b'4', 0x02, 0xFF])),
        "T35-IDENTIFIER",
    );
}

#[test]
fn afd_and_bar_rules() {
    let afd = |b: u8, c: u8| Some(vec![0xB5, 0, 0x31, b'D', b'T', b'G', b'1', b, c]);
    expect(&with_t35(|_| afd(0x41, 0x08)), "AFD-SYNTAX"); // reserved 0000
    expect(&with_t35(|_| afd(0x41, 0xF5)), "AFD-RESERVED");
    expect(&with_t35(|_| afd(0x41, 0xF2)), "AFD-NOT-RECOMMENDED");
    // both bar pairs
    expect(
        &with_t35(|_| {
            let mut p = t35_bar_data(Bars::TopBottom(10, 470)).unwrap();
            p[8] |= 0x30;
            p.pop();
            p.extend_from_slice(&[0xC0, 0x10, 0xC2, 0x80, 0xFF]);
            Some(p)
        }),
        "BAR-SYNTAX",
    );
    // bars with a pan-scan rectangle
    let mut aus = sd_aus();
    let i = slice_index(&aus[3]);
    let bars = t35_bar_data(Bars::TopBottom(10, 470)).unwrap();
    aus[3].insert(i, sei_nal(&[(4, &bars), (2, &[0x80])]));
    let found = ids(&join(&aus), Config::default());
    assert!(
        found.contains("BAR-PAN-SCAN") && found.contains("PAN-SCAN"),
        "{found:?}"
    );
}

// ---- Random access and groups ------------------------------------------------------------

#[test]
fn srap_rules() {
    // SPS missing from the second IDR
    let mut aus = sd_aus();
    aus[15].remove(1);
    expect(&join(&aus), "SRAP-PARAMS");
    // SEI before the SPS
    let mut aus = sd_aus();
    let sei = aus[0].remove(3);
    aus[0].insert(1, sei);
    expect(&join(&aus), "SRAP-ORDER");
    // one group of 1.5 s
    let aus = common::assemble(&sd());
    let keys: Vec<OrderKey> = aus.iter().filter_map(OrderKey::of).collect();
    let mut clock = PictureClock::new(450_450, 4, 0);
    let stamps = clock.stamp_run(&keys).unwrap();
    let mut v = Verifier::new(Config::default());
    for (au, s) in aus.iter().zip(stamps) {
        v.push(
            au,
            AuTiming {
                dts: s.dts,
                pts: s.pts,
            },
        );
    }
    let g = v.end_group(Some(clock.next_dts()));
    assert!(g.counts.keys().any(|r| r.info().id == "SRAP-INTERVAL"));
    // a group that starts with a P picture
    let mut v = Verifier::new(Config::default());
    v.push(
        &aus[0],
        AuTiming {
            dts: 0,
            pts: 900_900,
        },
    );
    v.end_group(None);
    let g = {
        v.push(
            &aus[1],
            AuTiming {
                dts: 900_900,
                pts: 3_603_600,
            },
        );
        v.end_group(None)
    };
    assert!(g.counts.keys().any(|r| r.info().id == "SRAP-START"));
    // presented 0.6 s after decoding
    let mut v = Verifier::new(Config::default());
    v.push(
        &aus[0],
        AuTiming {
            dts: 0,
            pts: 16_200_000,
        },
    );
    let g = v.end_group(None);
    assert!(g.counts.keys().any(|r| r.info().id == "SRAP-PTS"));
}

#[test]
fn open_groups_and_leading_pictures() {
    let sps = synth_sps(45, 30, true, 30);
    let mut sps = sps;
    let v = sps.vui.as_mut().unwrap();
    v.aspect_ratio_idc = Some(3);
    v.colour = Some((6, 6, 6));
    v.pic_struct_present = false;
    v.restriction.as_mut().unwrap().max_dec_frame_buffering = 6;
    v.restriction.as_mut().unwrap().max_num_reorder_frames = 2;
    // group 1: I0 P6 B2 B4 (POC 0..6); group 2: I(12) B8 B10 P18 B14 B16 — an open GOP
    // whose leading B pictures come after group 1's last output (6): fine.
    let pics = vec![
        Pic::new(0, 2, true, 3, 0, 0),
        Pic::new(0, 0, false, 2, 1, 6),
        Pic::new(0, 1, false, 0, 2, 2),
        Pic::new(0, 1, false, 0, 2, 4),
        Pic::new(0, 2, false, 2, 2, 12),
        Pic::new(0, 1, false, 0, 3, 8),
        Pic::new(0, 1, false, 0, 3, 10),
        Pic::new(0, 0, false, 2, 3, 18),
        Pic::new(0, 1, false, 0, 4, 14),
        Pic::new(0, 1, false, 0, 4, 16),
    ];
    let open = join(&synth_aus(&sps, &synth_pps(0), &pics));
    let found = ids(&open, Config::default());
    assert!(found.contains("GROUP-OPEN"), "{found:?}");
    assert!(!found.contains("GROUP-OUTPUT-ORDER"), "{found:?}");
}

#[test]
fn group_output_order_from_the_verifier() {
    // Feed the verifier directly (the clock would refuse this run).
    let sps = {
        let mut s = synth_sps(45, 30, true, 30);
        let v = s.vui.as_mut().unwrap();
        v.aspect_ratio_idc = Some(3);
        v.colour = Some((6, 6, 6));
        v.pic_struct_present = false;
        v.restriction.as_mut().unwrap().max_dec_frame_buffering = 6;
        v.restriction.as_mut().unwrap().max_num_reorder_frames = 2;
        s
    };
    let pics = vec![
        Pic::new(0, 2, true, 3, 0, 0),
        Pic::new(0, 0, false, 2, 1, 8),
        Pic::new(0, 1, false, 0, 2, 4),
        Pic::new(0, 2, false, 2, 2, 12),
        Pic::new(0, 1, false, 0, 3, 6), // output before 8 of the previous group
    ];
    let aus = common::assemble(&join(&synth_aus(&sps, &synth_pps(0), &pics)));
    let mut v = Verifier::new(Config::default());
    let f = 900_900;
    for (k, au) in aus[..3].iter().enumerate() {
        v.push(
            au,
            AuTiming {
                dts: k as i64 * f,
                pts: (k as i64 + 2) * f,
            },
        );
    }
    v.end_group(Some(3 * f));
    for (k, au) in aus[3..].iter().enumerate() {
        let k = k as i64 + 3;
        v.push(
            au,
            AuTiming {
                dts: k * f,
                pts: (k + 2) * f,
            },
        );
    }
    let g = v.end_group(None);
    let ids: Vec<&str> = g.counts.keys().map(|r| r.info().id).collect();
    assert!(ids.contains(&"GROUP-OUTPUT-ORDER"), "{ids:?}");
    // leading picture presented ≥ 0.5 s after a non-IDR SRAP is decoded
    let mut v = Verifier::new(Config::default());
    v.push(&aus[3], AuTiming { dts: 0, pts: 2 * f });
    v.push(
        &aus[4],
        AuTiming {
            dts: f,
            pts: 15_000_000,
        },
    );
    let g = v.end_group(None);
    let ids: Vec<&str> = g.counts.keys().map(|r| r.info().id).collect();
    assert!(ids.contains(&"SRAP-RECONSTRUCT"), "{ids:?}");
}

#[test]
fn timestamps_and_allow_list() {
    let aus = common::assemble(&sd());
    let mut v = Verifier::new(Config {
        allow: vec![tb_h264::rules::Rule::TimestampOrder],
        ..Config::default()
    });
    v.push(&aus[0], AuTiming { dts: 100, pts: 50 });
    let g = v.end_group(None);
    assert!(g.counts.keys().any(|r| r.info().id == "PTS-DTS"));
    // allowed: reported as advisory, so the group stays passable
    assert!(g.passable());
}

/// SCTE 128-1 Table 7 lists the chroma sample location types as "used" without a value, and
/// H.264 §E.2.1 infers both as 0 when they are absent: an absent chroma location is reported
/// but leaves the group passable. A present one with any value in range blocks nothing.
#[test]
fn absent_chroma_location_is_advisory() {
    let stream = rewrite_sps(&sd(), |s| s.vui.as_mut().unwrap().chroma_loc = None);
    let vs = common::verify(&stream, Config::default());
    assert!(
        common::rule_counts(&vs).contains_key("VUI-CHROMA-LOC"),
        "the absent field is still reported"
    );
    assert!(vs.iter().all(|g| g.passable()), "advisory only");
    for loc in [(0, 0), (1, 1), (2, 2), (5, 5)] {
        let stream = rewrite_sps(&sd(), |s| s.vui.as_mut().unwrap().chroma_loc = Some(loc));
        assert!(ids(&stream, Config::default()).is_empty(), "{loc:?}");
    }
}
