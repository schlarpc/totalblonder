//! Whole scenarios with H.264: the `tb-h264` fixture `sd_ibbp_hrd.264` (720×480 progressive
//! 29.97, High@3.0, IDR every 15 frames, AUD, NAL HRD, full VUI): three groups of half a
//! second, so the hysteresis is one second here.
//!
//! The fixture cannot simply be looped: the first IDR's picture timing has
//! cpb_removal_delay 0, which after another buffering period is wrong (H.264 §C.1.2), and the
//! gate refuses that group with `HRD-GRID`. The tests that loop it rely on that.
#![allow(clippy::unwrap_used, clippy::print_stdout, reason = "tests")]

mod common;

use common::*;
use tb_h264::au::Assembler;
use tb_h264::nal::{Nal, split_annex_b};
use tb_h264::order::{OrderKey, PictureClock};
use tb_media::{CodecId, Rational};
use tb_passthrough::{GateConfig, Mode, Scan, SwitchPlan, VideoCodec, VideoGate, VideoTarget};
use tb_timeline::Ticks27;

const P2997: i64 = 900_900;

fn fixture() -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sd_ibbp_hrd.264");
    std::fs::read(p).unwrap()
}

/// The fixture's access units as Annex B byte runs (each starts at its delimiter), with the
/// producer's PTS and DTS (90 kHz) from picture order.
fn access_units() -> Vec<(Vec<u8>, i64, i64)> {
    let data = fixture();
    // cut at every access unit delimiter's start code
    let mut starts = Vec::new();
    for i in 0..data.len().saturating_sub(4) {
        if data[i..i + 4] == [0, 0, 1, 9] {
            let s = if i > 0 && data[i - 1] == 0 { i - 1 } else { i };
            starts.push(s);
        }
    }
    starts.push(data.len());
    let chunks: Vec<Vec<u8>> = starts
        .windows(2)
        .map(|w| data[w[0]..w[1]].to_vec())
        .collect();
    // times from picture order, as a producer stamps them
    let mut asm = Assembler::new();
    let mut aus = Vec::new();
    for n in split_annex_b(&data).0 {
        if let Some(a) = asm.push(Nal::new(n.to_vec()).unwrap()) {
            aus.push(a);
        }
    }
    aus.extend(asm.finish());
    assert_eq!(aus.len(), chunks.len());
    let keys: Vec<OrderKey> = aus.iter().map(|a| OrderKey::of(a).unwrap()).collect();
    let mut clock = PictureClock::new(P2997 / 2, 4, 0);
    let stamps = clock.stamp_run(&keys).unwrap();
    chunks
        .into_iter()
        .zip(stamps)
        .map(|(c, s)| (c, s.pts / 300, s.dts / 300))
        .collect()
}

/// `loops` copies of the fixture, back to back, as the producer sends them (one access unit
/// per packet), arriving `delay` after their DTS on a clock `ppm` fast.
fn produce(loops: usize, ppm: f64) -> Vec<Sent> {
    let aus = access_units();
    let len = aus.len() as i64 * P2997 / 300;
    let mut out = Vec::new();
    for l in 0..loops as i64 {
        for (d, pts, dts) in &aus {
            let dts = dts + l * len;
            let ours = ((dts * 300) as f64 / (1.0 + ppm * 1e-6)) as i64;
            out.push(Sent {
                data: d.clone(),
                pts: pts + l * len,
                dts,
                arrival: ours + HZ / 10,
                loss: false,
            });
        }
    }
    out
}

fn target() -> VideoTarget {
    VideoTarget {
        h264_widths: Vec::new(),
        display_aspect: None,
        codec: VideoCodec::H264,
        width: 720,
        height: 480,
        scan: Scan::Progressive,
        frame_rate: (30_000, 1_001),
        max_bps: 6_000_000,
        h264_profile_idc: 100,
        h264_level_idc: 30,
        // (the server's: its last picture an IDR, one frame period's slack)
        encoder_rap_slack: Some(Ticks27(900_900)),
        ..target_720p()
    }
}

fn fast() -> GateConfig {
    GateConfig {
        hysteresis: Ticks27::from_secs(1),
        ..cfg()
    }
}

fn nals(b: &[u8]) -> Vec<Vec<u8>> {
    split_annex_b(b).0.into_iter().map(<[u8]>::to_vec).collect()
}

fn run(sent: &[Sent]) -> (VideoGate, Log) {
    let mut g = VideoGate::new("video", target(), fast()).unwrap();
    g.start(
        Ticks27(0),
        &info(CodecId::H264, Rational::MPEG_90K, Vec::new()),
    );
    let mut log = Log::default();
    run_video(&mut g, sent, &mut log);
    let end = sent.last().unwrap().arrival + HZ / 100;
    g.end(Ticks27(end));
    log.drain(end, &mut g);
    (g, log)
}

#[test]
fn a_compliant_h264_stream_passes_with_its_nal_units() {
    let sent = produce(1, 0.0);
    let (g, log) = run(&sent);
    println!("{:?}", log.rules());
    let ins = log
        .switches
        .iter()
        .filter(|s| matches!(s.1, SwitchPlan::ToPassthrough { .. }))
        .count();
    assert_eq!(ins, 1, "{:?}", log.rules());
    // the NAL units released are the input's (the input already has delimiters and
    // parameter sets at each IDR), plus the end of sequence at the very end
    let first = nals(&log.released[0].data);
    let start = sent.iter().position(|s| nals(&s.data) == first).unwrap();
    let mut want: Vec<Vec<u8>> = sent[start..start + log.released.len()]
        .iter()
        .flat_map(|s| nals(&s.data))
        .collect();
    want.push(vec![0x0A]);
    let got: Vec<Vec<u8>> = log.released.iter().flat_map(|a| nals(&a.data)).collect();
    assert_eq!(got, want);
    assert!(log.released.iter().all(|a| a.pts.0 >= a.dts.0));
    check_claims(&log, 6_000_000);
    check_splices(&log);
    assert_eq!(g.status().stats.slips, 0);
}

/// An encoder whose last IDR picture could lie too far before the passed stream's first
/// random access point keeps the program: the gate says why and does not switch.
#[test]
fn no_switch_that_would_space_random_access_points_too_far() {
    let sent = produce(1, 0.0);
    let mut g = VideoGate::new(
        "video",
        VideoTarget {
            h264_widths: Vec::new(),
            display_aspect: None,
            encoder_rap_slack: Some(Ticks27::from_ms(1070)),
            ..target()
        },
        fast(),
    )
    .unwrap();
    g.start(
        Ticks27(0),
        &info(CodecId::H264, Rational::MPEG_90K, Vec::new()),
    );
    let mut log = Log::default();
    run_video(&mut g, &sent, &mut log);
    assert!(log.switches.is_empty());
    assert!(log.released.is_empty());
    assert!(
        log.rules().iter().any(|r| r == "PT-SWITCH-RAP"),
        "{:?}",
        log.rules()
    );
}

#[test]
fn length_prefixed_input_gets_delimiters_and_parameter_sets() {
    let sent = produce(1, 0.0);
    // as FLV would carry it: length-prefixed, no delimiters, parameter sets out of band
    let all = nals(&sent[0].data);
    let sps = all.iter().find(|n| n[0] & 0x1F == 7).unwrap().clone();
    let pps = all.iter().find(|n| n[0] & 0x1F == 8).unwrap().clone();
    let mut avcc = vec![1, sps[1], sps[2], sps[3], 0xFF, 0xE1];
    avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(&sps);
    avcc.push(1);
    avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(&pps);
    let flv: Vec<Sent> = sent
        .iter()
        .map(|s| {
            let mut d = Vec::new();
            for n in nals(&s.data) {
                if matches!(n[0] & 0x1F, 7..=9) {
                    continue;
                }
                d.extend_from_slice(&(n.len() as u32).to_be_bytes());
                d.extend_from_slice(&n);
            }
            Sent {
                data: d,
                ..s.clone()
            }
        })
        .collect();
    let mut g = VideoGate::new("video", target(), fast()).unwrap();
    g.start(Ticks27(0), &info(CodecId::H264, Rational::MPEG_90K, avcc));
    let mut log = Log::default();
    run_video(&mut g, &flv, &mut log);
    assert!(
        log.switches
            .iter()
            .any(|s| matches!(s.1, SwitchPlan::ToPassthrough { .. })),
        "{:?}",
        log.rules()
    );
    for (i, a) in log.released.iter().enumerate() {
        let n = nals(&a.data);
        assert_eq!(n[0][0] & 0x1F, 9, "delimiter first");
        if a.keyframe {
            assert_eq!(n[1][0] & 0x1F, 7, "SPS at the IDR of {i}");
            assert_eq!(n[2][0] & 0x1F, 8, "PPS at the IDR of {i}");
        }
    }
}

#[test]
fn a_corrupt_h264_group_stops_at_the_last_good_one() {
    let mut sent = produce(4, 0.0);
    // group 2: break the slice header of its second access unit
    let k = 31;
    let mut n = nals(&sent[k].data);
    let slice = n.iter().position(|x| x[0] & 0x1F == 1).unwrap();
    for b in n[slice].iter_mut().skip(1).take(6) {
        *b = 0xFF;
    }
    let mut d = Vec::new();
    tb_h264::write::annex_b_access_unit(n.iter().map(Vec::as_slice), &mut d);
    sent[k].data = d;
    let (_, log) = run(&sent);
    println!("{:?}", log.rules());
    let end = log.released.iter().position(|a| a.ends_stream).unwrap();
    // the passthrough ended at an access unit before the broken one, at a group's end
    let ends_dts = log.released[end].dts.0;
    assert!(log.released.iter().all(|a| a.data != sent[k].data));
    assert!(
        log.released[..=end]
            .windows(2)
            .all(|w| w[1].dts.0 > w[0].dts.0)
    );
    assert_eq!((end + 1) % 15, 0, "whole groups");
    let _ = ends_dts;
    assert!(
        log.rules().iter().any(|r| r == "SLICE-HEADER-SYNTAX"),
        "{:?}",
        log.rules()
    );
    assert!(log.rules().iter().any(|r| r == "HRD-GRID"));
    assert_eq!(
        log.switches
            .iter()
            .filter(|s| matches!(s.1, SwitchPlan::ToPassthrough { .. }))
            .count(),
        2
    );
    check_splices(&log);
}

/// Every plan's splice (SPEC §12.1): the passed stream is delivered from `not_before`, no
/// earlier than its first `DTS − D` and before its first DTS; the encoder stops by then; the
/// encoder's last IDR picture and the passed stream's first random access point are at most
/// SCTE 128-2's interval apart; out of passthrough, the last random access point is the last
/// group's first access unit.
fn check_splices(log: &Log) {
    let t = target();
    let limit = tb_passthrough::max_rap_interval(Ticks27(900_900)).0;
    for (_, s) in &log.switches {
        match *s {
            SwitchPlan::ToPassthrough {
                encoder_last_pts,
                not_before,
                first_dts,
                params,
                ..
            } => {
                assert_eq!(params.not_before, not_before);
                assert!(not_before.0 < first_dts.0);
                assert!(not_before.0 >= first_dts.0 - params.buffer_delay.0);
                assert!(encoder_last_pts.0 <= not_before.0);
                let slack = t.encoder_rap_slack.unwrap().0;
                assert!(first_dts.0 - not_before.0 + slack <= limit);
            }
            SwitchPlan::ToEncoder {
                passthrough_last_dts,
                passthrough_last_rap,
                ..
            } => {
                assert!(passthrough_last_rap.0 <= passthrough_last_dts.0);
                assert!(passthrough_last_dts.0 - passthrough_last_rap.0 < t.max_group.0);
                let rap = log
                    .released
                    .iter()
                    .filter(|a| a.keyframe && a.dts.0 <= passthrough_last_dts.0)
                    .map(|a| a.dts.0)
                    .max();
                assert_eq!(rap, Some(passthrough_last_rap.0));
            }
        }
    }
}

#[test]
fn wrong_profile_or_format_is_reported() {
    let sent = produce(2, 0.0);
    let mut t = target();
    t.width = 1280;
    t.height = 720;
    let mut g = VideoGate::new("video", t, fast()).unwrap();
    g.start(
        Ticks27(0),
        &info(CodecId::H264, Rational::MPEG_90K, Vec::new()),
    );
    let mut log = Log::default();
    run_video(&mut g, &sent, &mut log);
    assert_eq!(g.mode(), Mode::Ineligible);
    // said once, not once per group
    let n = log
        .events
        .iter()
        .filter(|e| e.to == Mode::Ineligible)
        .count();
    assert_eq!(n, 1);
    assert!(log.released.is_empty());

    let mut t = target();
    t.h264_profile_idc = 77;
    let mut g = VideoGate::new("video", t, fast()).unwrap();
    g.start(
        Ticks27(0),
        &info(CodecId::H264, Rational::MPEG_90K, Vec::new()),
    );
    let mut log = Log::default();
    run_video(&mut g, &sent, &mut log);
    assert!(log.rules().iter().any(|r| r == "PT-H264-PROFILE"));

    // an MPEG-2 program with an H.264 input: the codec, once
    let mut g = VideoGate::new("video", target_720p(), cfg()).unwrap();
    g.start(
        Ticks27(0),
        &info(CodecId::H264, Rational::MPEG_90K, Vec::new()),
    );
    let mut log = Log::default();
    run_video(&mut g, &sent, &mut log);
    assert_eq!(log.events.len(), 1);
    assert_eq!(log.rules(), vec!["PT-CODEC".to_string()]);
    assert_eq!(log.decoded, sent.len());
}

/// Reads the fixture's SPS (High profile, chroma 4:2:0, no scaling matrices) up to
/// vui_parameters_present_flag and writes it again with no VUI (H.264 §7.3.2.1.1): the same
/// slices parse, and the stream has no timing information.
fn sps_without_vui(nal: &[u8]) -> Vec<u8> {
    let n = Nal::new(nal.to_vec()).unwrap();
    let rbsp = n.rbsp().unwrap();
    let bit = |i: usize| (rbsp[i / 8] >> (7 - i % 8)) & 1;
    let mut at = 24; // profile_idc, the constraint flags, level_idc
    let ue = |at: &mut usize| {
        let mut zeros = 0;
        while bit(*at) == 0 {
            zeros += 1;
            *at += 1;
        }
        *at += 1;
        let mut v = 0u32;
        for _ in 0..zeros {
            v = (v << 1) | u32::from(bit(*at));
            *at += 1;
        }
        (1 << zeros) - 1 + v
    };
    assert_eq!(rbsp[0], 100, "a High profile SPS");
    ue(&mut at); // seq_parameter_set_id
    assert_eq!(ue(&mut at), 1, "chroma_format_idc 1");
    ue(&mut at); // bit_depth_luma_minus8
    ue(&mut at); // bit_depth_chroma_minus8
    at += 1; // qpprime_y_zero_transform_bypass_flag
    assert_eq!(bit(at), 0, "no seq_scaling_matrix");
    at += 1;
    ue(&mut at); // log2_max_frame_num_minus4
    let poc = ue(&mut at);
    if poc == 0 {
        ue(&mut at); // log2_max_pic_order_cnt_lsb_minus4
    }
    assert!(poc != 1);
    ue(&mut at); // max_num_ref_frames
    at += 1; // gaps_in_frame_num_value_allowed_flag
    ue(&mut at); // pic_width_in_mbs_minus1
    ue(&mut at); // pic_height_in_map_units_minus1
    let frame_mbs_only = bit(at);
    at += 1;
    if frame_mbs_only == 0 {
        at += 1; // mb_adaptive_frame_field_flag
    }
    at += 1; // direct_8x8_inference_flag
    let cropping = bit(at);
    at += 1;
    if cropping == 1 {
        for _ in 0..4 {
            ue(&mut at);
        }
    }
    assert_eq!(bit(at), 1, "the fixture has a VUI");
    // the bits up to here, vui_parameters_present_flag 0, rbsp_stop_one_bit, alignment
    let mut bits: Vec<u8> = (0..at).map(bit).collect();
    bits.extend([0, 1]);
    while !bits.len().is_multiple_of(8) {
        bits.push(0);
    }
    let out: Vec<u8> = bits
        .chunks(8)
        .map(|c| c.iter().fold(0u8, |b, x| (b << 1) | x))
        .collect();
    let mut nal = vec![nal[0]];
    tb_h264::write::escape_rbsp(&out, &mut nal);
    nal
}

/// A stream the mux could not keep from running dry with repeats of its last picture (here
/// an SPS without VUI timing, so no frame period) is never put on air untouched (SPEC §6.6):
/// it is refused before the repeat rule (PT-H264-REPEAT, tested on its own in the crate) by
/// the format check, which needs the frame rate the stream signals.
#[test]
fn a_stream_with_no_repeat_is_refused() {
    let sent: Vec<Sent> = produce(2, 0.0)
        .into_iter()
        .map(|mut s| {
            let mut out = Vec::new();
            for n in nals(&s.data) {
                let n = if n.first().is_some_and(|b| b & 0x1F == 7) {
                    sps_without_vui(&n)
                } else {
                    n
                };
                tb_h264::write::put_annex_b(&n, true, &mut out);
            }
            s.data = out;
            s
        })
        .collect();
    let (_, log) = run(&sent);
    assert!(log.released.is_empty());
    assert!(
        log.rules().iter().any(|r| r == "PT-FORMAT-RATE"),
        "{:?}",
        log.rules()
    );
    let (_, log) = run(&produce(2, 0.0));
    assert!(!log.rules().iter().any(|r| r == "PT-H264-REPEAT"));
}
