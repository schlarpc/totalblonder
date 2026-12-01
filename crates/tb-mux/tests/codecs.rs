//! The mux with H.264 video and E-AC-3 audio: where the random access flags go, a stream with
//! deep reordering, the multiplexing buffer, the audio buffers and the switch between codecs.
#![allow(clippy::unwrap_used, clippy::expect_used, missing_docs)]

mod common;

use common::*;
use tb_mux::*;
use tb_ts::{Packet, Pid, STC_HZ, Stc};

const VPID: u16 = 0x31;
const APID: u16 = 0x34;

fn h264_mux(es_bps: u64, mb: bool) -> Mux {
    let tstd = VideoTstd::h264(100, 40, None).unwrap();
    let mut video = VideoConfig::new(
        Pid::new(VPID).unwrap(),
        &tstd,
        ts_rate_for(es_bps, 30_000, 1001, 30),
        D,
    );
    if !mb {
        video.mb = None;
    }
    let mut m = Mux::new(MuxConfig {
        rate: TsRate::DEFAULT,
        stc0: Stc(1_000_000_000),
        programs: vec![ProgramConfig {
            key: tb_mux::ProgramKey(0),
            number: 1,
            video,
            audio: vec![AudioConfig::eac3(Pid::new(APID).unwrap())],
            pcr_interval: 30 * MS,
        }],
        periods: Periods::default(),
        stt: None,
        queue_limit: 256,
        token_depth: 4,
    })
    .unwrap();
    m.set_tables(&tables(1));
    m
}

/// An H.264 access unit: AUD, then (at a random access point) SPS, PPS and an SEI of
/// `sei` bytes, then one slice of `slice` bytes (IDR at a key frame).
fn avc_au(key: bool, sei: usize, slice: usize) -> Vec<u8> {
    let mut d = vec![0, 0, 0, 1, 0x09, 0x10];
    if key {
        d.extend_from_slice(&[0, 0, 0, 1, 0x67, 100, 0, 40, 0xAA, 0xBB]);
        d.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80]);
        d.extend_from_slice(&[0, 0, 0, 1, 0x06]);
        d.extend(std::iter::repeat_n(0x55, sei));
    }
    d.extend_from_slice(&[0, 0, 0, 1, if key { 0x65 } else { 0x41 }]);
    d.extend(std::iter::repeat_n(0x77, slice));
    d
}

struct Pkt {
    pid: u16,
    pusi: bool,
    rai: bool,
    espi: bool,
    payload: Vec<u8>,
}

fn parse(p: &Packet) -> Pkt {
    let b = &p.0;
    let afc = (b[3] >> 4) & 3;
    let (rai, espi, off) = if afc & 2 != 0 && b[4] > 0 {
        (b[5] & 0x40 != 0, b[5] & 0x20 != 0, 5 + usize::from(b[4]))
    } else if afc & 2 != 0 {
        (false, false, 5)
    } else {
        (false, false, 4)
    };
    Pkt {
        pid: (u16::from(b[1] & 0x1F) << 8) | u16::from(b[2]),
        pusi: b[1] & 0x40 != 0,
        rai,
        espi,
        payload: if afc & 1 != 0 {
            b[off..].to_vec()
        } else {
            vec![]
        },
    }
}

fn run(m: &mut Mux, slots: u64) -> Vec<(u64, Pkt)> {
    (0..slots)
        .map(|_| {
            let (n, p) = m.next_slot();
            (m.clock().stc(n).0, parse(&p))
        })
        .collect()
}

/// SCTE 128-2 §6.4.2.1: random_access_indicator on the packet with the PES header of a random
/// access point; elementary_stream_priority_indicator on the packet with the first slice: the
/// same packet when it fits, else the next packet of the PID; neither on other pictures.
#[test]
fn random_access_flags_follow_the_first_slice() {
    for (sei, same) in [(20usize, true), (200, false)] {
        let mut m = h264_mux(4_000_000, true);
        let now = m.clock().stc(0).0;
        for k in 0..3u64 {
            let dts = now + D + k * FRAME;
            m.push_video(
                tb_mux::ProgramKey(0),
                VideoAu {
                    data: avc_au(k == 0, sei, 3000),
                    pts: Stc(dts + FRAME),
                    dts: Stc(dts),
                    keyframe: k == 0,
                    max_bps: None,
                    reconfig: None,
                },
            )
            .unwrap();
        }
        let v: Vec<Pkt> = run(&mut m, 40_000)
            .into_iter()
            .map(|(_, p)| p)
            .filter(|p| p.pid == VPID && !p.payload.is_empty())
            .collect();
        let rai: Vec<usize> = (0..v.len()).filter(|&i| v[i].rai).collect();
        let espi: Vec<usize> = (0..v.len()).filter(|&i| v[i].espi).collect();
        assert_eq!(rai, vec![0], "sei {sei}");
        assert!(v[0].pusi);
        assert_eq!(espi, vec![if same { 0 } else { 1 }], "sei {sei}");
        // The flagged packet carries the slice's NAL header (0x65).
        let es: Vec<u8> = v[..=espi[0]]
            .iter()
            .flat_map(|p| p.payload.clone())
            .collect();
        let at = es.windows(4).position(|w| w == [0, 0, 1, 0x65]).unwrap() + 3;
        let before: usize = v[..espi[0]].iter().map(|p| p.payload.len()).sum();
        assert!(at >= before, "the slice starts before the flagged packet");
        assert_eq!(
            m.program_stats(tb_mux::ProgramKey(0))
                .unwrap()
                .srap_slice_late,
            0
        );
    }
}

/// An SEI so long that the slice starts in the third packet: the flag still marks the slice's
/// packet and the mux counts the breach of the "immediately follow" rule.
#[test]
fn a_slice_beyond_the_second_packet_is_counted() {
    let mut m = h264_mux(4_000_000, true);
    let now = m.clock().stc(0).0;
    m.push_video(
        tb_mux::ProgramKey(0),
        VideoAu {
            data: avc_au(true, 600, 3000),
            pts: Stc(now + D + FRAME),
            dts: Stc(now + D),
            keyframe: true,
            max_bps: None,
            reconfig: None,
        },
    )
    .unwrap();
    let v: Vec<Pkt> = run(&mut m, 30_000)
        .into_iter()
        .map(|(_, p)| p)
        .filter(|p| p.pid == VPID && !p.payload.is_empty())
        .collect();
    let espi: Vec<usize> = (0..v.len()).filter(|&i| v[i].espi).collect();
    assert_eq!(espi.len(), 1);
    assert!(espi[0] >= 3);
    assert_eq!(
        m.program_stats(tb_mux::ProgramKey(0))
            .unwrap()
            .srap_slice_late,
        1
    );
}

/// H.264 with a B pyramid: PTS up to four frames after DTS. Every access unit goes in decoding
/// order with its PTS and DTS, before its DTS, and none is dropped.
#[test]
fn deep_reordering_is_delivered_in_decoding_order() {
    let mut m = h264_mux(6_000_000, true);
    let now = m.clock().stc(0).0;
    // Display order within each group of 8: decode 0 8 4 2 1 3 6 5 7 → pts offsets.
    let order = [0u64, 4, 2, 1, 3, 6, 5, 7];
    let mut sent = Vec::new();
    for k in 0..48u64 {
        let dts = now + D + k * FRAME;
        let pts = now + D + ((k / 8) * 8 + order[(k % 8) as usize]) * FRAME + 4 * FRAME;
        sent.push((dts / 300, pts / 300));
        m.push_video(
            tb_mux::ProgramKey(0),
            VideoAu {
                data: avc_au(k % 8 == 0, 30, 20_000),
                pts: Stc(pts),
                dts: Stc(dts),
                keyframe: k % 8 == 0,
                max_bps: None,
                reconfig: None,
            },
        )
        .unwrap();
    }
    let pk = run(&mut m, 38_800_000 / 1504 * 3);
    let mut got = Vec::new();
    for (at, p) in &pk {
        if p.pid == VPID && p.pusi {
            let h = &p.payload;
            let ts = |b: &[u8]| {
                (u64::from(b[0] >> 1 & 7) << 30)
                    | (u64::from(b[1]) << 22)
                    | (u64::from(b[2] >> 1) << 15)
                    | (u64::from(b[3]) << 7)
                    | u64::from(b[4] >> 1)
            };
            assert_eq!(h[7] >> 6, 3, "PTS and DTS on every access unit");
            let (pts, dts) = (ts(&h[9..14]), ts(&h[14..19]));
            assert!(at / 300 <= dts);
            got.push((dts, pts));
        }
    }
    assert_eq!(got, sent);
    let s = m.program_stats(tb_mux::ProgramKey(0)).unwrap();
    assert_eq!(
        (s.video_aus, s.video_dropped, s.video_sent_late),
        (48, 0, 0)
    );
}

/// MBn: a program delivered faster than Rbx waits for MBn, so the payload sent over any span
/// stays within MBS plus what Rbx drains in it.
#[test]
fn the_multiplexing_buffer_holds_back_a_fast_program() {
    let tstd = VideoTstd::h264(77, 30, None).unwrap(); // Rbx 12 Mbit/s, MBS 8,000 bytes
    let video = VideoConfig::new(Pid::new(VPID).unwrap(), &tstd, 30_000_000, D);
    let mut m = Mux::new(MuxConfig {
        rate: TsRate::DEFAULT,
        stc0: Stc(1_000_000_000),
        programs: vec![ProgramConfig {
            key: tb_mux::ProgramKey(0),
            number: 1,
            video,
            audio: vec![],
            pcr_interval: 30 * MS,
        }],
        periods: Periods::default(),
        stt: None,
        queue_limit: 64,
        token_depth: 4,
    })
    .unwrap();
    let now = m.clock().stc(0).0;
    m.push_video(
        tb_mux::ProgramKey(0),
        VideoAu {
            data: avc_au(true, 10, 400_000),
            pts: Stc(now + D),
            dts: Stc(now + D),
            keyframe: true,
            max_bps: None,
            reconfig: None,
        },
    )
    .unwrap();
    let pk = run(&mut m, 38_800_000 / 1504 / 2);
    let mut fill = 0.0f64;
    let mut last = pk[0].0;
    for (at, p) in &pk {
        fill = (fill - (at - last) as f64 / STC_HZ as f64 * 12e6 / 8.0).max(0.0);
        last = *at;
        if p.pid == VPID {
            // (the PES header, in the first packet, is not PES payload: MBn discards it,
            // H.222.0 §2.4.2.3; the mux counts only the payload)
            let header = if p.payload.starts_with(&[0, 0, 1]) {
                9 + usize::from(p.payload[8])
            } else {
                0
            };
            fill += (p.payload.len() - header) as f64;
            assert!(fill <= tstd.mb.bytes as f64 + 1.0, "MBn at {fill:.0}");
        }
    }
    assert!(m.program_stats(tb_mux::ProgramKey(0)).unwrap().mb_waits > 0);
}

/// D longer than the codec allows is refused: 2 s for MPEG-2, 11 s for H.264.
#[test]
fn buffer_delay_limits() {
    let make = |codec, d| {
        let tstd = match codec {
            VideoCodec::Mpeg2 => VideoTstd::mpeg2(Mpeg2Level::High, 488 * 16_384, 15_000_000),
            VideoCodec::H264 => VideoTstd::h264(100, 40, None).unwrap(),
        };
        Mux::new(MuxConfig {
            rate: TsRate::DEFAULT,
            stc0: Stc(0),
            programs: vec![ProgramConfig {
                key: tb_mux::ProgramKey(0),
                number: 1,
                video: VideoConfig::new(Pid::new(VPID).unwrap(), &tstd, 4_000_000, d),
                audio: vec![],
                pcr_interval: 30 * MS,
            }],
            periods: Periods::default(),
            stt: None,
            queue_limit: 64,
            token_depth: 4,
        })
        .map(|_| ())
    };
    assert!(make(VideoCodec::Mpeg2, STC_HZ).is_ok());
    assert!(make(VideoCodec::Mpeg2, 2 * STC_HZ).is_err());
    assert!(make(VideoCodec::H264, 2 * STC_HZ).is_ok());
    assert!(make(VideoCodec::H264, 11 * STC_HZ).is_err());
}

fn audio_mux(cfg: fn(Pid) -> AudioConfig) -> Mux {
    let tstd = VideoTstd::mpeg2(Mpeg2Level::High, 488 * 16_384, 15_000_000);
    Mux::new(MuxConfig {
        rate: TsRate::DEFAULT,
        stc0: Stc(1_000_000_000),
        programs: vec![ProgramConfig {
            key: tb_mux::ProgramKey(0),
            number: 1,
            video: VideoConfig::new(Pid::new(VPID).unwrap(), &tstd, 1_000_000, D),
            audio: vec![cfg(Pid::new(APID).unwrap())],
            pcr_interval: 30 * MS,
        }],
        periods: Periods::default(),
        stt: None,
        queue_limit: 64,
        token_depth: 4,
    })
    .unwrap()
}

fn frame(bytes: usize, pts: u64, reconfig: Option<AudioReconfig>) -> AudioAu {
    let mut data = vec![0u8; bytes];
    data[0] = 0x0B;
    data[1] = 0x77;
    AudioAu {
        data,
        pts: Stc(pts),
        reconfig,
    }
}

/// E-AC-3 frames of 4,000 bytes (1 Mbit/s): too large for the AC-3 buffer of 2,592 bytes,
/// so an AC-3 stream drops them as late; an E-AC-3 stream (12,896 bytes) sends them all, and
/// an AC-3 stream that changes coding at a frame sends every frame from that one on.
#[test]
fn eac3_frames_fit_the_eac3_buffer() {
    let sent = |cfg: fn(Pid) -> AudioConfig, switch_at: Option<u64>| {
        let mut m = audio_mux(cfg);
        let now = m.clock().stc(0).0;
        for k in 0..20u64 {
            let r = (Some(k) == switch_at)
                .then(|| AudioReconfig::of(&AudioConfig::eac3(Pid::new(APID).unwrap())));
            let bytes = if switch_at.is_some_and(|s| k < s) {
                768
            } else {
                4000
            };
            m.push_audio(
                tb_mux::ProgramKey(0),
                Pid::new(APID).unwrap(),
                frame(bytes, now + 100 * MS + k * AC3, r),
            )
            .unwrap();
        }
        run(&mut m, 38_800_000 / 1504);
        m.program_stats(tb_mux::ProgramKey(0)).unwrap()
    };
    let ac3 = sent(AudioConfig::ac3, None);
    assert_eq!(ac3.audio_aus, 0);
    let eac3 = sent(AudioConfig::eac3, None);
    assert_eq!((eac3.audio_aus, eac3.audio_dropped), (20, 0));
    let switched = sent(AudioConfig::ac3, Some(5));
    assert_eq!(
        (
            switched.audio_aus,
            switched.audio_dropped,
            switched.audio_reconfigs
        ),
        (20, 0, 1)
    );
}

/// A frame tied to a PMT switch that is too late to send passes the switch to the next frame:
/// the PMT goes once, after the frame before and ahead of that frame, and the switch counts
/// once. Before any table set there is no PMT to switch, and the frame goes at once.
#[test]
fn a_switch_on_a_late_frame_moves_to_the_next() {
    let mut p = program(1);
    if let tb_psip::lineup::AudioCodec::Ac3(d) = &mut p.audio[0].codec {
        d.surround_mode = 2;
    }
    let mut versions = tb_psip::version::Versions::new();
    tb_psip::build::pmt_table(&program(1), &mut versions).unwrap();
    let (pmt, _) = tb_psip::build::pmt_table(&p, &mut versions).unwrap();
    assert_eq!(pmt.version.get(), 1);
    for with_tables in [true, false] {
        let mut m = audio_mux(AudioConfig::ac3);
        if with_tables {
            m.set_tables(&tables(1));
        }
        let now = m.clock().stc(0).0;
        m.push_audio(
            tb_mux::ProgramKey(0),
            Pid::new(APID).unwrap(),
            frame(768, now + 100 * MS, None),
        )
        .unwrap();
        m.pmt_at(
            tb_mux::ProgramKey(0),
            Stream::Audio(Pid::new(APID).unwrap()),
            pmt.clone(),
        )
        .unwrap();
        // Too large to fit beside the first in the buffer, so due before it can be sent.
        m.push_audio(
            tb_mux::ProgramKey(0),
            Pid::new(APID).unwrap(),
            frame(2400, now + 100 * MS + 1, None),
        )
        .unwrap();
        m.push_audio(
            tb_mux::ProgramKey(0),
            Pid::new(APID).unwrap(),
            frame(768, now + 100 * MS + AC3, None),
        )
        .unwrap();
        let pk = run(&mut m, 38_800_000 / 1504 / 2);
        let s = m.program_stats(tb_mux::ProgramKey(0)).unwrap();
        assert_eq!((s.audio_aus, s.audio_dropped, s.pmt_switches), (2, 1, 1));
        let v1: Vec<u64> = pk
            .iter()
            .filter(|(_, p)| p.pid == 0x30 && p.pusi && (p.payload[6] >> 1) & 0x1F == 1)
            .map(|(at, _)| *at)
            .collect();
        let audio: Vec<u64> = pk
            .iter()
            .filter(|(_, p)| p.pid == APID && p.pusi)
            .map(|(at, _)| *at)
            .collect();
        if with_tables {
            assert!(v1[0] > audio[0] && v1[0] < audio[1], "{v1:?} {audio:?}");
        } else {
            assert!(v1.is_empty());
        }
    }
    // Not the program's PMT; not a stream of the program.
    let mut m = audio_mux(AudioConfig::ac3);
    let mut other = pmt.clone();
    other.kind = tb_psip::build::TableKind::Pat;
    assert_eq!(
        m.pmt_at(
            tb_mux::ProgramKey(0),
            Stream::Audio(Pid::new(APID).unwrap()),
            other
        ),
        Err(PushError::NotPmt)
    );
    assert_eq!(
        m.pmt_at(
            tb_mux::ProgramKey(0),
            Stream::Audio(Pid::new(0x35).unwrap()),
            pmt
        ),
        Err(PushError::NoStream)
    );
}
