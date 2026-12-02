//! The real sandboxed worker on synthetic moving pictures: the stream meets the cable rules
//! (checked by reading the bitstream here), timestamps lie on the caller's grid, the buffer
//! model holds, SEI payloads arrive byte for byte, and rate changes take effect with tickets.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

mod common;

use common::*;
use tb_encoder_client::proto::params::{FrameRate, RateCap, Scan};
use tb_encoder_client::{AccessUnit, PicType, RateError, RateTicket, Sei};

/// Checks what every stream must have; returns the SPS of the first IDR picture.
fn check_stream(aus: &[AccessUnit], submitted: &[i64], n: u64) -> Sps {
    assert_eq!(aus.len(), submitted.len(), "every picture comes out once");
    // SPEC §6.6: the mux can follow any picture with a repeat of it (tb_h264::repeat): x264
    // never writes what a passthrough gate refuses as PT-H264-REPEAT (pic_order_cnt_type 1,
    // slice groups, memory_management_control_operation 5, no VUI timing)
    let mut asm = tb_h264::au::Assembler::new();
    for au in aus {
        for n in tb_h264::nal::split_annex_b(&au.data).0 {
            if let Some(a) = asm.push(tb_h264::nal::Nal::new(n.to_vec()).unwrap()) {
                if let (Some(s), Some(p)) = (&a.sps, &a.pps) {
                    tb_h264::repeat::syntax_allows(s, p).unwrap();
                }
                assert!(!a.picture.as_ref().is_some_and(|p| p.mmco5), "MMCO 5");
            }
        }
    }
    let mut sps0 = None;
    for (k, au) in aus.iter().enumerate() {
        let ns = nals(&au.data);
        // H.222.0 §2.14.1: an access unit delimiter first in every access unit
        assert_eq!(ns[0].0, 9, "AU {k}: no delimiter first");
        assert_eq!(ns.iter().filter(|x| x.0 == 9).count(), 1);
        let types: Vec<u8> = ns.iter().map(|x| x.0).collect();
        let has = |t| types.contains(&t);
        // SCTE 128-2 §6.4.1: SPS and PPS in every IDR access unit (and AUD, SPS, PPS, SEI,
        // picture in that order)
        if au.idr {
            assert!(has(7) && has(8) && has(5) && !has(1), "AU {k}: {types:?}");
            let p7 = types.iter().position(|t| *t == 7).unwrap();
            let p8 = types.iter().position(|t| *t == 8).unwrap();
            let first_sei = types.iter().position(|t| *t == 6).unwrap();
            assert!(p7 < p8 && p8 < first_sei, "AU {k}: order {types:?}");
            assert_eq!(au.pic_type, PicType::I);
            let sps = parse_sps(&ns[p7].1);
            match &sps0 {
                None => sps0 = Some(sps),
                // SCTE 128-1 §7.2.1.3 (a PPS id's content), and the SPS: the same every time
                Some(s) => assert_eq!(*s, sps, "AU {k}: the SPS changed"),
            }
        } else {
            assert!(!has(5) && !has(7) && !has(8) && has(1), "AU {k}: {types:?}");
        }
        // no filler (SPEC §8.2)
        assert!(!has(12));
        // SCTE 128-1 §7.2.1.4: a picture timing SEI in every access unit
        let sei: Vec<(u32, Vec<u8>)> = ns
            .iter()
            .filter(|x| x.0 == 6)
            .flat_map(|x| sei_messages(&x.1))
            .collect();
        assert!(
            sei.iter().any(|m| m.0 == 1),
            "AU {k}: no picture timing SEI"
        );
    }
    // timestamps: each submitted PTS once; DTS strictly increasing, never after PTS, and on
    // the grid (a submitted PTS, or before the first)
    let mut pts: Vec<i64> = aus.iter().map(|a| a.pts).collect();
    pts.sort_unstable();
    assert_eq!(pts, submitted);
    for w in aus.windows(2) {
        assert!(w[1].dts > w[0].dts, "DTS not increasing");
    }
    for (k, a) in aus.iter().enumerate() {
        assert!(a.dts <= a.pts, "AU {k}: DTS after PTS");
        assert!(
            submitted.contains(&a.dts) || a.dts < submitted[0],
            "AU {k}: DTS {} off the grid",
            a.dts
        );
    }
    // IDR pictures exactly every N frames in display order
    let mut by_pts: Vec<&AccessUnit> = aus.iter().collect();
    by_pts.sort_by_key(|a| a.pts);
    let idrs: Vec<usize> = by_pts
        .iter()
        .enumerate()
        .filter(|(_, a)| a.idr)
        .map(|(i, _)| i)
        .collect();
    let want: Vec<usize> = (0..by_pts.len()).step_by(n as usize).collect();
    assert_eq!(idrs, want, "IDR pictures not every {n}");
    sps0.expect("no IDR picture")
}

fn caps_const(c: RateCap) -> impl Fn(usize) -> RateCap {
    move |_| c
}

/// The pic_struct of an access unit's picture timing SEI (no HRD delays: the first 4 bits).
fn pic_struct(au: &AccessUnit) -> u32 {
    let m = nals(&au.data)
        .into_iter()
        .filter(|x| x.0 == 6)
        .flat_map(|x| sei_messages(&x.1))
        .find(|m| m.0 == 1)
        .unwrap();
    u32::from(m.1[0] >> 4)
}

#[test]
fn hd_1080i_meets_the_cable_rules() {
    let (w, h, rate) = (1920, 1080, FrameRate::Fps29_97);
    let cap = RateCap::with_standard_delay(12_000_000);
    let p = params(w, h, rate, Scan::InterlacedTff, cap.max_bps);
    assert_eq!(p.idr_interval, 15);
    let mut e = open(config(), p);
    let lat = e.latency().unwrap();
    assert!(lat.frames <= 18, "{lat:?}");
    let src = Source::new(w, h);
    let r = run(
        &mut e,
        &src,
        48,
        grid(rate, 0),
        |_| Vec::new(),
        |_, _, _| {},
    );
    let sps = check_stream(&r.aus, &r.submitted, 15);
    // SCTE 128-1 Table 6 and Table 9B: High, Level 4.0, 4:2:0, 120 × 68 MBs as 34 map units,
    // no gaps, num_ref_frames ≤ 4
    assert_eq!((sps.profile_idc, sps.level_idc), (100, 40));
    assert_eq!(sps.constraint_flags & 0xf0, 0);
    assert_eq!(sps.chroma_format_idc, 1);
    assert!(!sps.gaps_allowed);
    assert_eq!((sps.width_mbs, sps.height_map_units), (120, 34));
    assert!(!sps.frame_mbs_only && sps.mbaff);
    // 1088 coded lines, frame_crop_bottom_offset = 2 · (1 + frame_mbs_only_flag) (p.14)
    assert_eq!(sps.crop, (0, 0, 0, 2));
    assert!(sps.num_ref_frames <= 4);
    // VUI (Table 7, Table 11): square samples, BT.709, 1001/60000, fixed rate, pic_struct,
    // max_dec_frame_buffering = MaxFrameBuffers; no HRD
    assert!(sps.vui);
    assert_eq!(sps.aspect_ratio_idc, Some(1));
    assert_eq!(sps.color, Some((1, 1, 1)));
    assert_eq!((sps.video_format, sps.full_range), (Some(0), Some(false)));
    assert_eq!(sps.timing, Some((1001, 60_000, true)));
    assert!(sps.pic_struct_present && !sps.nal_hrd && !sps.vcl_hrd);
    assert_eq!(sps.max_dec_frame_buffering, Some(4));
    // pic_struct 3: top field, bottom field
    assert!(r.aus.iter().all(|a| pic_struct(a) == 3));
    // reordering: B pictures, so DTS = PTS two periods earlier (constant offset)
    assert_eq!(lat.reorder, 2);
    for (k, a) in r.aus.iter().enumerate().skip(2) {
        assert_eq!(a.dts, r.submitted[k - 2], "AU {k}");
    }
    assert_eq!(r.aus[0].dts, r.submitted[0] - 2 * 3003);
    assert!(r.aus.iter().any(|a| a.pic_type == PicType::B));
    let low = leaky_bucket(&r.aus, 30_000.0 / 1001.0, caps_const(cap));
    eprintln!(
        "1080i: lowest buffer fullness {low:.0} bits of {}",
        cap.vbv_bits
    );
}

#[test]
fn hd_720p60_on_an_alternating_grid() {
    let (w, h, rate) = (1280, 720, FrameRate::Fps59_94);
    let cap = RateCap::with_standard_delay(8_000_000);
    let mut e = open(config(), params(w, h, rate, Scan::Progressive, cap.max_bps));
    let src = Source::new(w, h);
    // 59.94 Hz on 90 kHz: periods of 1501 and 1502 ticks, from an origin with a phase
    let g = grid(rate, 1_234_567);
    assert_ne!(g(1) - g(0), g(2) - g(1));
    let r = run(&mut e, &src, 70, &g, |_| Vec::new(), |_, _, _| {});
    let sps = check_stream(&r.aus, &r.submitted, 30);
    assert_eq!((sps.profile_idc, sps.level_idc), (100, 40));
    assert!(sps.frame_mbs_only);
    assert_eq!((sps.width_mbs, sps.height_map_units), (80, 45));
    assert_eq!(sps.crop, (0, 0, 0, 0));
    assert_eq!(sps.timing, Some((1001, 120_000, true)));
    assert_eq!(sps.max_dec_frame_buffering, Some(9));
    assert_eq!(sps.aspect_ratio_idc, Some(1));
    assert!(r.aus.iter().all(|a| pic_struct(a) == 0));
    // the first DTS: the grid's point two before the first PTS (3003 ticks: two periods)
    assert_eq!(r.aus[0].dts, g(0) - 3003);
    leaky_bucket(&r.aus, 60_000.0 / 1001.0, caps_const(cap));
}

#[test]
fn sd_480i_meets_the_cable_rules() {
    let (w, h, rate) = (704, 480, FrameRate::Fps29_97);
    let cap = RateCap::with_standard_delay(3_000_000);
    let mut p = params(w, h, rate, Scan::InterlacedBff, cap.max_bps);
    p.idr_interval = 10;
    let mut e = open(config(), p);
    let src = Source::new(w, h);
    let r = run(
        &mut e,
        &src,
        45,
        grid(rate, 0),
        |_| Vec::new(),
        |_, _, _| {},
    );
    let sps = check_stream(&r.aus, &r.submitted, 10);
    // Table 9A: Level 3.0, 44 × 30 MBs (15 map units), MaxFrameBuffers 6, 10:11 (4:3)
    assert_eq!((sps.profile_idc, sps.level_idc), (100, 30));
    assert_eq!((sps.width_mbs, sps.height_map_units), (44, 15));
    assert!(!sps.frame_mbs_only);
    assert_eq!(sps.crop, (0, 0, 0, 0));
    assert_eq!(sps.aspect_ratio_idc, Some(3));
    // SMPTE ST 170 for 480 lines (§7.2.1.2), as the MPEG-2 path
    assert_eq!(sps.color, Some((6, 6, 6)));
    assert_eq!(sps.max_dec_frame_buffering, Some(6));
    assert!(sps.num_ref_frames <= 6);
    // bottom field first: pic_struct 4
    assert!(r.aus.iter().all(|a| pic_struct(a) == 4));
    leaky_bucket(&r.aus, 30_000.0 / 1001.0, caps_const(cap));
}

#[test]
fn hd_1080p30_progressive() {
    let (w, h, rate) = (1920, 1080, FrameRate::Fps29_97);
    let cap = RateCap::with_standard_delay(10_000_000);
    let mut e = open(config(), params(w, h, rate, Scan::Progressive, cap.max_bps));
    let src = Source::new(w, h);
    let r = run(
        &mut e,
        &src,
        32,
        grid(rate, 0),
        |_| Vec::new(),
        |_, _, _| {},
    );
    let sps = check_stream(&r.aus, &r.submitted, 15);
    assert!(sps.frame_mbs_only);
    assert_eq!((sps.width_mbs, sps.height_map_units), (120, 68));
    // 1088 coded lines, frame_crop_bottom_offset = 2 · (1 + 1)
    assert_eq!(sps.crop, (0, 0, 0, 4));
    assert_eq!(sps.timing, Some((1001, 60_000, true)));
    assert!(r.aus.iter().all(|a| pic_struct(a) == 0));
    leaky_bucket(&r.aus, 30_000.0 / 1001.0, caps_const(cap));
}

/// Caption-like SEI: T.35 with A/53 `cc_data` (SCTE 128-1 Table 12, 14), made to contain
/// byte runs that need emulation prevention, and an unregistered one.
fn sei_for(i: u64) -> Vec<Sei> {
    let mut cc = vec![0xb5, 0x00, 0x31, b'G', b'A', b'9', b'4', 0x03, 0xc2, 0xff];
    for j in 0..2u8 {
        cc.extend_from_slice(&[0xfc, (i as u8).wrapping_add(j), 0x00]);
    }
    // 00 00 00, 00 00 01, 00 00 03: the encoder must escape them, the reader unescape
    cc.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x03, 0xff]);
    let mut v = vec![Sei {
        payload_type: 4,
        payload: cc,
    }];
    if i.is_multiple_of(3) {
        v.push(Sei {
            payload_type: 5,
            payload: (0..40u8).map(|b| b.wrapping_mul(i as u8 + 1)).collect(),
        });
    }
    v
}

#[test]
fn sei_payloads_arrive_byte_for_byte() {
    let (w, h, rate) = (704, 480, FrameRate::Fps29_97);
    let mut e = open(config(), params(w, h, rate, Scan::InterlacedTff, 4_000_000));
    let src = Source::new(w, h);
    let g = grid(rate, 0);
    let r = run(&mut e, &src, 40, &g, sei_for, |_, _, _| {});
    for au in &r.aus {
        let i = r.submitted.iter().position(|p| *p == au.pts).unwrap() as u64;
        let got: Vec<(u32, Vec<u8>)> = nals(&au.data)
            .into_iter()
            .filter(|x| x.0 == 6)
            .flat_map(|x| sei_messages(&x.1))
            .filter(|m| m.0 == 4 || (m.0 == 5 && !m.1.starts_with(&X264_UUID)))
            .collect();
        let want: Vec<(u32, Vec<u8>)> = sei_for(i)
            .into_iter()
            .map(|s| (u32::from(s.payload_type), s.payload))
            .collect();
        assert_eq!(got, want, "picture {i}");
    }
}

/// x264's own `user_data_unregistered` (its version and settings, on the first IDR picture).
const X264_UUID: [u8; 16] = [
    0xdc, 0x45, 0xe9, 0xbd, 0xe6, 0xd9, 0x48, 0xb7, 0x96, 0x2c, 0xd8, 0x20, 0xd9, 0x23, 0xee, 0xef,
];

/// Bits per second of the access units whose PTS lies in `[from, to)`.
fn rate_between(aus: &[AccessUnit], from: i64, to: i64) -> f64 {
    let bits: usize = aus
        .iter()
        .filter(|a| a.pts >= from && a.pts < to)
        .map(|a| a.data.len() * 8)
        .sum();
    bits as f64 * 90_000.0 / (to - from) as f64
}

#[test]
fn rate_decrease_and_increase_take_effect_with_tickets() {
    let (w, h, rate) = (1280, 720, FrameRate::Fps59_94);
    let high = RateCap::with_standard_delay(8_000_000);
    let low = RateCap::with_standard_delay(2_000_000);
    let mid = RateCap::with_standard_delay(6_000_000);
    let mut p = params(w, h, rate, Scan::Progressive, high.max_bps);
    // a low CRF: the cap, not the quality target, decides the size
    p.crf = 8;
    let mut e = open(config(), p);
    let src = Source::new(w, h);
    let g = grid(rate, 0);
    let r = run(
        &mut e,
        &src,
        360,
        &g,
        |_| Vec::new(),
        |i, e, r| {
            if i == 120 || i == 240 {
                let cap = if i == 120 { low } else { mid };
                let t = e.set_rate(cap).unwrap();
                r.tickets.push((t, cap, i as usize));
            }
        },
    );
    check_stream(&r.aus, &r.submitted, 30);
    assert_eq!(
        r.tickets.iter().map(|t| t.0).collect::<Vec<_>>(),
        [RateTicket(1), RateTicket(2)]
    );
    // the conservative ticket of each access unit is that of its picture's submission
    for au in &r.aus {
        let i = r.submitted.iter().position(|p| *p == au.pts).unwrap();
        let want = match i {
            0..120 => 0,
            120..240 => 1,
            _ => 2,
        };
        assert_eq!(au.ticket, RateTicket(want), "picture {i}");
        assert!(au.ticket_eager >= au.ticket);
    }
    // when a decrease is known to have taken effect: the first access unit with ticket 1
    let first1 = r
        .aus
        .iter()
        .position(|a| a.ticket == RateTicket(1))
        .unwrap();
    let lat = e.latency().unwrap();
    eprintln!("ticket 1 out at coded place {first1}; latency {lat:?}");
    // the output rate follows: high before, low after the change and one buffer delay,
    // up again after the increase
    let d = 45_000;
    let before = rate_between(&r.aus, g(30), g(120));
    let during = rate_between(&r.aus, g(120) + d, g(240));
    let after = rate_between(&r.aus, g(240) + d, g(360));
    eprintln!("rates: {before:.0} {during:.0} {after:.0} bit/s");
    // over a window the stream can exceed the cap by what the buffer held at its start
    let slack = |c: RateCap, from: i64, to: i64| c.vbv_bits as f64 * 90_000.0 / (to - from) as f64;
    assert!(before > 5_000_000.0, "the cap was not reached: {before}");
    let bound = low.max_bps as f64 + slack(low, g(120) + d, g(240));
    assert!(during <= bound, "{during} > {bound}");
    let bound = mid.max_bps as f64 + slack(mid, g(240) + d, g(360));
    assert!(after > 4_000_000.0 && after <= bound, "{after} > {bound}");
    // the buffer model with the change at the right place: a decrease from the access unit
    // with its conservative ticket, an increase from the first with the eager one (SPEC §8.5)
    let cap_of = |i: usize| {
        let a = &r.aus[i];
        if a.ticket_eager >= RateTicket(2) {
            mid
        } else if a.ticket >= RateTicket(1) {
            low
        } else {
            high
        }
    };
    let lowest = leaky_bucket(&r.aus, 60_000.0 / 1001.0, cap_of);
    eprintln!("lowest buffer fullness {lowest:.0} bits");
}

/// The question of finding 1 of `tb-m2v-rate`'s blind contracts, asked of H.264 (H.222.0
/// 2.4.2.6: no access unit later than its decoding time). The server opens an H.264 encoder
/// at its program's ceiling and gives it the statmux's grant before its first picture (the
/// plant's start and a join: `X264::open` without a `Start`, then `set_rate`); the mux is told
/// the grant. x264's buffer was filled for the ceiling at open (`vbv_buffer_init` of the
/// opening buffer), and the worker's rate change sets the rate and the buffer's size, not
/// what is in it. x264 holds the first picture to the new buffer all the same: here 414 kbit
/// against the grant's 500 kbit, where the same picture without the change is 2.57 Mbit.
/// The MPEG-2 model's gap is not in this path; this test is what says so.
#[test]
fn a_rate_set_before_the_first_picture_bounds_it() {
    let (w, h, rate) = (1280, 720, FrameRate::Fps59_94);
    let high = RateCap::with_standard_delay(12_000_000);
    let low = RateCap::with_standard_delay(1_000_000);
    let mut p = params(w, h, rate, Scan::Progressive, high.max_bps);
    // a low CRF: the cap, not the quality target, decides the size
    p.crf = 8;
    let mut e = open(config(), p);
    let src = Source::new(w, h);
    let g = grid(rate, 0);
    let r = run(
        &mut e,
        &src,
        30,
        &g,
        |_| Vec::new(),
        |i, e, _| {
            if i == 0 {
                e.set_rate(low).unwrap();
            }
        },
    );
    let first = r.aus.iter().min_by_key(|a| a.dts).unwrap();
    let bits = first.data.len() as u64 * 8;
    eprintln!(
        "first picture {bits} bits; the grant's buffer {} bits",
        low.vbv_bits
    );
    // (the cap decides: the picture is not small of its own)
    assert!(bits > low.vbv_bits / 2);
    assert!(
        bits <= low.vbv_bits,
        "the first picture has {bits} bits; a mux at the rate it was told delivers {} before \
         its decoding time",
        low.vbv_bits
    );
}

#[test]
fn a_session_with_hrd_signals_it_and_has_a_fixed_rate() {
    let (w, h, rate) = (704, 480, FrameRate::Fps29_97);
    let mut p = params(w, h, rate, Scan::InterlacedTff, 4_000_000);
    p.hrd = true;
    let mut e = open(config(), p);
    assert_eq!(
        e.set_rate(RateCap::with_standard_delay(2_000_000)),
        Err(RateError::Fixed)
    );
    let src = Source::new(w, h);
    let r = run(
        &mut e,
        &src,
        20,
        grid(rate, 0),
        |_| Vec::new(),
        |_, _, _| {},
    );
    let first = nals(&r.aus[0].data);
    let sps = parse_sps(&first.iter().find(|x| x.0 == 7).unwrap().1);
    assert!(sps.nal_hrd && !sps.vcl_hrd);
    // a buffering period SEI (type 0) at the IDR picture
    let sei: Vec<u32> = first
        .iter()
        .filter(|x| x.0 == 6)
        .flat_map(|x| sei_messages(&x.1))
        .map(|m| m.0)
        .collect();
    assert!(sei.contains(&0) && sei.contains(&1), "{sei:?}");
}
