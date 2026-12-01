//! A switch out of a passed MPEG-2 stream that runs its buffer full, replayed through the mux
//! and read back by the independent checker (`tb-ts-verify`'s T-STD of H.222.0 §2.4.2.3).
//!
//! The passed stream is a 6 Mbit/s CBR 720×480 stream at Main level whose vbv_buffer_size is
//! the level's largest (1,835,008 bits) and which codes vbv_delay: its D is 306 ms, so an
//! access unit sent from `DTS − D` keeps EBn about full, and MBn is only BSmux + BSoh (10,000
//! bytes). Before the switch its delivery rate rises (the program's grant for the encoder that
//! takes over), so the mux could send it faster than its own rate. Then it ends, the encoder's
//! stream comes later than the mux may wait (repeats with a vbv_delay of their own), and the
//! encoder's stream starts with its own buffers.
//!
//! Before 2026-12-01 the mux modeled MBn as a bucket draining at Rbx always (and not at all for
//! MPEG-2), while the standard drains MBn only while EBn is not full: the checker found
//! `TSTD-MB-OVERFLOW`, by up to 78 bytes, in the two seconds before each switch out of a
//! passed stream like this one on bagel (48 to 104 findings in a 150 s run).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    missing_docs,
    reason = "tests"
)]

mod common;
use common::{FRAME, MS, UNIX0, program};

use tb_m2v_syntax::PicType;
use tb_m2v_syntax::headers::{PicInfo, SeqInfo, write_headers, write_skip_slices};
use tb_m2v_syntax::profile::{Profile, SeqConfig, check as seq_check};
use tb_mux::*;
use tb_psip::build::{GuideConfig, build};
use tb_psip::gps::{GpsSeconds, LeapSeconds};
use tb_psip::lineup::Carrier;
use tb_psip::version::Versions;
use tb_ts::{Pid, STC_HZ, Stc};
use tb_ts_verify::{Options, Rule};

const VPID: u16 = 0x31;

/// A 720×480 interlaced 29.97 Hz sequence at Main level with this buffer and rate.
fn seq(vbv_bits: u64, bit_rate: u64) -> SeqInfo {
    let c = SeqConfig {
        width: 720,
        height: 480,
        fps_n: 30_000,
        fps_d: 1001,
        interlaced: true,
        aspect: 2,
        max_bitrate: bit_rate,
        vbv_bits,
        color: None,
    };
    SeqInfo {
        width: 720,
        height: 480,
        interlaced: true,
        par: seq_check(&c, Profile::Scte43Qam256).unwrap(),
    }
}

/// Writes `v` into the vbv_delay of the access unit's picture header (H.262 §6.2.3: 16 bits
/// after the start code, temporal_reference and picture_coding_type).
fn set_vbv_delay(data: &mut [u8], v: u16) {
    let i = data.windows(4).position(|w| w == [0, 0, 1, 0]).unwrap() + 4;
    // bits 13..29 of the header
    let mut word = u32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]);
    word = (word & !(0xFFFF << 3)) | (u32::from(v) << 3);
    data[i..i + 4].copy_from_slice(&word.to_be_bytes());
}

/// A stream of closed GOPs of 15 (I B B P ...), DTS from `t0`, sizes I `i`, P `p`, B `b`
/// bytes; with `rate`, vbv_delay coded for a CBR delivery at that rate that starts the first
/// picture `d` before its DTS (H.262 Annex C.3.1), else 0xFFFF. The last access unit ends
/// the sequence when `end`.
#[allow(clippy::too_many_arguments, reason = "a stream's shape")]
fn stream(
    s: &SeqInfo,
    t0: u64,
    n: usize,
    (i, p, b): (usize, usize, usize),
    rate: Option<u64>,
    d: u64,
    end: bool,
) -> Vec<VideoAu> {
    const ORDER: [u64; 15] = [0, 3, 1, 2, 6, 4, 5, 9, 7, 8, 12, 10, 11, 14, 13];
    let mut arrived = 0u128; // bits of the pictures before, for the CBR schedule
    (0..n)
        .map(|j| {
            let gop = j as u64 / 15;
            let k = j % 15;
            let disp = gop * 15 + ORDER[k];
            let ty = if k == 0 {
                PicType::I
            } else if ORDER[k] > ORDER[..k].iter().copied().max().unwrap_or(0) {
                PicType::P
            } else {
                PicType::B
            };
            let pi = PicInfo {
                pic_type: ty,
                disp,
                time: disp,
                tref_base: gop * 15,
                f_code: 3,
                tff: true,
                rff: false,
                frame_pred_frame_dct: true,
                intra_vlc_format: false,
                alt_scan: false,
                progressive_frame: false,
            };
            let mut data = Vec::new();
            write_headers(&mut data, s, &pi, k == 0, k == 0, &[]);
            write_skip_slices(&mut data, 45, 30, PicType::P, true);
            let size = match ty {
                PicType::I => i,
                PicType::P => p,
                _ => b,
            };
            data.resize(data.len().max(size), 0);
            let dts = t0 + j as u64 * FRAME;
            if let Some(r) = rate {
                // the picture's first bit arrives after every bit before it at `rate`
                let at = (t0 - d) as u128 + arrived * u128::from(STC_HZ) / u128::from(r);
                let tau = (dts as u128).saturating_sub(at) / 300;
                set_vbv_delay(&mut data, tau.min(0xFFFE) as u16);
                arrived += data.len() as u128 * 8;
            }
            if end && j + 1 == n {
                data.extend_from_slice(&[0, 0, 1, 0xB7]);
            }
            VideoAu {
                data,
                pts: Stc(dts + if ty == PicType::B { 0 } else { 3 * FRAME }),
                dts: Stc(dts),
                keyframe: k == 0,
                reconfig: None,
            }
        })
        .collect()
}

/// The checker's findings of `rules` on the replay: the passed stream for 5 s (its rate
/// grant raised by `boost` from 3 s on), then the encoder's stream after `gap` more than its
/// own D; and the mux's counters.
fn replay(boost: u64, gap: u64) -> (Vec<(Rule, u64)>, ProgramStats) {
    let vbv = 112 * 16_384; // VBVmax at Main level
    let rate = 6_000_000;
    let passed = seq(vbv, rate);
    let d = vbv * STC_HZ / rate;
    let mut p = program(1);
    p.video.leak_valid = true;
    let carrier = Carrier::new(0x0101, vec![p]).unwrap();
    let leap = LeapSeconds(18);
    let tables = build(
        &carrier,
        &[],
        &GuideConfig::default(),
        GpsSeconds::from_unix(UNIX0, leap).unwrap(),
        leap,
        &mut Versions::new(),
    )
    .unwrap();
    let tstd = VideoTstd::mpeg2(Mpeg2Level::Main, vbv, rate);
    let ts_rate = ts_rate_for(rate, 30_000, 1001, 30);
    let mut m = Mux::new(MuxConfig {
        rate: TsRate::DEFAULT,
        stc0: Stc(1_000_000_000),
        programs: vec![ProgramConfig {
            key: tb_mux::ProgramKey(0),
            number: 1,
            video: VideoConfig::new(Pid::new(VPID).unwrap(), &tstd, ts_rate, d),
            audio: vec![AudioConfig::ac3(Pid::new(0x34).unwrap())],
            pcr_interval: 30 * MS,
        }],
        periods: Periods::default(),
        stt: None,
        queue_limit: 512,
        token_depth: 2,
    })
    .unwrap();
    m.set_tables(&tables);
    let t0 = m.clock().stc(0).0 + d + 100 * MS;
    // 25,025 bytes a frame on average: 6 Mbit/s
    let old = stream(
        &passed,
        t0,
        150,
        (60_000, 26_000, 21_300),
        Some(rate),
        d,
        true,
    );
    let last_dts = old.last().unwrap().dts.0;
    // the encoder's stream: 4 Mbit/s, half the buffer, its first DTS its D and three frame
    // periods after the passed stream's last, and `gap` later
    let (vbv_e, rate_e) = (56 * 16_384, 4_000_000);
    let d_e = vbv_e * STC_HZ / rate_e;
    let enc = seq(vbv_e, rate_e);
    let mut new = stream(
        &enc,
        last_dts + d_e + 3 * FRAME + gap,
        60,
        (40_000, 16_000, 12_000),
        None,
        d_e,
        false,
    );
    let mut r = VideoReconfig::new(
        &VideoTstd::mpeg2(Mpeg2Level::Main, vbv_e, rate_e),
        ts_rate_for(rate_e, 30_000, 1001, 30),
        d_e,
    );
    r.not_before = Some(Stc(last_dts));
    new[0].reconfig = Some(r);
    let aus: Vec<VideoAu> = old.into_iter().chain(new).collect();
    let mut next = 0;
    let seconds = 8;
    let slots = TsRate::DEFAULT.bps() * seconds / 1504;
    let mut bytes = Vec::with_capacity(slots as usize * 188);
    let mut boosted = false;
    for _ in 0..slots {
        let now = m.clock().stc(m.slot()).0;
        // each access unit is there well before it may go (`DTS − D`)
        while next < aus.len() && aus[next].dts.0 <= now + STC_HZ {
            m.push_video(tb_mux::ProgramKey(0), aus[next].clone())
                .unwrap();
            next += 1;
        }
        if !boosted && now >= t0 + 3 * STC_HZ {
            boosted = true;
            m.set_video_rate(tb_mux::ProgramKey(0), ts_rate + boost);
        }
        let (_, pkt) = m.next_slot();
        bytes.extend_from_slice(&pkt.0);
    }
    let report = tb_ts_verify::check(
        &bytes,
        &Options {
            rate: Some(TsRate::DEFAULT.bps() as f64),
            ..Options::default()
        },
    );
    let found = [
        Rule::TstdMbOverflow,
        Rule::TstdEbUnderflow,
        Rule::EqamVideoDry,
    ]
    .into_iter()
    .map(|r| (r, report.count(r)))
    .collect();
    (found, m.program_stats(tb_mux::ProgramKey(0)).unwrap())
}

/// The replay with the grant raised by 3 Mbit/s for the last two seconds of the passed
/// stream: MBn never overflows in the checker's model (the mux holds the packets back:
/// `mb_waits`), no access unit is late, the PID never runs dry; and the gap to the encoder's
/// stream is filled with repeats.
#[test]
fn a_passed_stream_at_its_buffer_s_limit_switches_out_within_the_t_std() {
    for (boost, gap) in [
        (0, 0),
        (3_000_000, 0),
        (3_000_000, 10 * FRAME),
        (9_000_000, 0),
    ] {
        let (found, s) = replay(boost, gap);
        let what = format!("boost {boost}, gap {gap}");
        for (rule, n) in &found {
            assert_eq!(*n, 0, "{what}: {} {n} times; {s:?}", rule.info().id);
        }
        assert_eq!(s.video_dropped + s.resync_dropped, 0, "{what}: {s:?}");
        assert_eq!(s.video_sent_late, 0, "{what}: {s:?}");
        if boost > 0 {
            assert!(s.mb_waits > 0, "{what}: the mux held packets for MBn");
        }
        if gap > 0 {
            assert!(s.repeats.total() > 0, "{what}: {:?}", s.repeats);
        }
    }
}
