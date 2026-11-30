//! Whole scenarios with AC-3 and E-AC-3 tracks from `tb-ac3`'s encoders.
#![allow(clippy::unwrap_used, clippy::print_stdout, reason = "tests")]

mod common;

use common::*;
use tb_media::{CodecId, Packet, Rational, StreamIndex};
use tb_passthrough::{
    AudioCodec, AudioGate, AudioSwitch, AudioTarget, DialnormPolicy, FRAME_TICKS, InputMap, Layout,
    Mode,
};
use tb_timeline::Ticks27;

fn target() -> AudioTarget {
    AudioTarget {
        codec: AudioCodec::Ac3,
        max_bps: 192_000,
        layout: Layout::Stereo,
        dialnorm: DialnormPolicy::Exactly(24),
        origin: Ticks27(0),
        lead: Ticks27::from_ms(40),
        described: tb_passthrough::Described {
            rate: tb_passthrough::DescribedRate::AtMost(448_000),
            bsmod: 0,
            channels: tb_passthrough::DescribedChannels::AtMost(6),
        },
    }
}

/// `n` frames, cycling through `frames`, one per packet with millisecond timestamps (RTMP),
/// arriving 100 ms after their time.
fn packets(frames: &[Vec<u8>], n: usize) -> Vec<(Packet, i64)> {
    (0..n)
        .map(|k| {
            let pts = k as i64 * 32;
            (
                Packet {
                    stream: StreamIndex(1),
                    pts: Some(pts),
                    dts: Some(pts),
                    duration: None,
                    keyframe: true,
                    data: frames[k % frames.len()].clone(),
                },
                pts * 27_000 + HZ / 10,
            )
        })
        .collect()
}

fn run(t: AudioTarget, codec: CodecId, pk: &[(Packet, i64)]) -> (AudioGate, ALog) {
    let mut g = AudioGate::new("audio.1", t, cfg()).unwrap();
    g.start(Ticks27(0), &info(codec, Rational::MILLIS, Vec::new()));
    let mut log = ALog::default();
    for (p, a) in pk {
        g.push(Ticks27(*a), p, Ticks27(*a), false);
        log.drain(&mut g);
    }
    (g, log)
}

#[test]
fn a_compliant_ac3_track_passes_after_the_hysteresis_with_its_bytes() {
    let frames = ac3_frames(16);
    let pk = packets(&frames, 500);
    let (g, log) = run(target(), CodecId::Ac3, &pk);
    assert_eq!(g.mode(), Mode::Passing);
    let AudioSwitch::ToPassthrough { at } = log.switches[0] else {
        panic!("{:?}", log.switches)
    };
    // 10 s of compliant frames first: 312.5 frames
    let first = pk.len() - log.released.len();
    assert!(first >= 312, "passed from frame {first}");
    assert_eq!(log.released[0].pts, at);
    for (k, f) in log.released.iter().enumerate() {
        assert_eq!(f.data, pk[first + k].0.data, "bytes of frame {k}");
        assert_eq!(f.pts.0, at.0 + k as i64 * FRAME_TICKS);
        assert_eq!(f.pts.0 % FRAME_TICKS, 0, "on the 32 ms grid");
    }
    // the decoder had everything up to and including the entry frame
    assert_eq!(log.decoded, first + 1);
}

#[test]
fn a_crc_error_switches_at_that_frame_and_comes_back() {
    let frames = ac3_frames(16);
    let mut pk = packets(&frames, 1000);
    let bad = 400;
    let mid = pk[bad].0.data.len() / 2;
    pk[bad].0.data[mid] ^= 0x10;
    let (g, log) = run(target(), CodecId::Ac3, &pk);
    assert_eq!(g.mode(), Mode::Passing);
    let rules: Vec<String> = log
        .events
        .iter()
        .flat_map(|e| e.reasons.iter().map(|r| r.rule.id.clone()))
        .collect();
    assert!(rules.contains(&"PT-A-CRC".to_string()), "{rules:?}");
    // in, out at the bad frame, in again after 10 s
    assert_eq!(log.switches.len(), 3, "{:?}", log.switches);
    let AudioSwitch::ToEncoder { at } = log.switches[1] else {
        panic!()
    };
    let before: Vec<_> = log.released.iter().filter(|f| f.pts.0 < at.0).collect();
    let last = before.last().unwrap();
    assert_eq!(
        last.pts.0 + FRAME_TICKS,
        at.0,
        "the switch is at the bad frame"
    );
    assert!(log.released.iter().all(|f| f.data != pk[bad].0.data));
    let AudioSwitch::ToPassthrough { at: back } = log.switches[2] else {
        panic!()
    };
    assert!(back.0 - at.0 >= 10 * HZ);
}

#[test]
fn eac3_passes_and_a_codec_mismatch_is_said_once() {
    let frames = eac3_frames(4);
    let pk = packets(&frames, 400);
    let t = AudioTarget {
        codec: AudioCodec::Eac3,
        ..target()
    };
    let (g, log) = run(t, CodecId::Eac3, &pk);
    assert_eq!(g.mode(), Mode::Passing);
    assert!(!log.released.is_empty());
    let (g, log) = run(target(), CodecId::Eac3, &pk);
    assert_eq!(g.mode(), Mode::Ineligible);
    assert_eq!(log.events.len(), 1);
    assert_eq!(log.decoded, pk.len());
}

#[test]
fn policy_rate_and_layout_are_reasons() {
    let frames = ac3_frames(4);
    let pk = packets(&frames, 20);
    for (t, rule) in [
        (
            AudioTarget {
                dialnorm: DialnormPolicy::Range(27, 31),
                ..target()
            },
            "PT-A-DIALNORM",
        ),
        (
            AudioTarget {
                max_bps: 128_000,
                ..target()
            },
            "PT-A-BIT-RATE",
        ),
        (
            AudioTarget {
                layout: Layout::Surround51,
                ..target()
            },
            "PT-A-LAYOUT",
        ),
    ] {
        let (g, log) = run(t, CodecId::Ac3, &pk);
        let st = g.status();
        assert!(
            st.reasons.iter().any(|r| r.rule.id == rule),
            "{rule}: {:?}",
            st.reasons
        );
        // one event for the reason, not one per frame
        assert_eq!(log.events.len(), 1, "{rule}");
        assert_eq!(st.reasons[0].count, 20);
    }
}

#[test]
fn a_missing_frame_is_a_gap() {
    let frames = ac3_frames(4);
    let mut pk = packets(&frames, 600);
    pk.remove(450);
    let (_, log) = run(target(), CodecId::Ac3, &pk);
    let rules: Vec<String> = log
        .events
        .iter()
        .flat_map(|e| e.reasons.iter().map(|r| r.rule.id.clone()))
        .collect();
    assert!(rules.contains(&"PT-A-CONTINUITY".to_string()), "{rules:?}");
    assert!(matches!(log.switches[1], AudioSwitch::ToEncoder { .. }));
}

#[test]
fn frames_split_and_joined_across_packets() {
    let frames = ac3_frames(4);
    let pk = packets(&frames, 500);
    let stream: Vec<u8> = pk.iter().flat_map(|p| p.0.data.clone()).collect();
    // packets of 1000 bytes: frames of 768 split and joined; a packet's PTS is that of the
    // first frame starting in it, which the gate does not rely on
    let mut g = AudioGate::new("audio.1", target(), cfg()).unwrap();
    g.start(
        Ticks27(0),
        &info(CodecId::Ac3, Rational::MILLIS, Vec::new()),
    );
    let mut log = ALog::default();
    for (i, c) in stream.chunks(1000).enumerate() {
        let off = i * 1000;
        let frame = off.div_ceil(768) as i64;
        let a = frame * 32 * 27_000 + HZ / 10;
        let p = Packet {
            stream: StreamIndex(1),
            pts: None,
            dts: None,
            duration: None,
            keyframe: true,
            data: c.to_vec(),
        };
        g.push(Ticks27(a), &p, Ticks27(a), false);
        log.drain(&mut g);
    }
    assert!(!log.released.is_empty());
    let out: Vec<u8> = log.released.iter().flat_map(|f| f.data.clone()).collect();
    assert!(stream.ends_with(&out));
}

#[test]
fn the_video_map_anchors_audio_to_the_nearest_frame() {
    let frames = ac3_frames(4);
    let pk = packets(&frames, 400);
    let mut g = AudioGate::new("audio.1", target(), cfg()).unwrap();
    // input time 0 is presented at 5 s + 10 ms
    g.set_map(Some(InputMap {
        input: 0,
        output: Ticks27(5 * HZ + 270_000),
    }));
    g.start(
        Ticks27(0),
        &info(CodecId::Ac3, Rational::MILLIS, Vec::new()),
    );
    let mut log = ALog::default();
    for (p, a) in &pk {
        g.push(Ticks27(*a), p, Ticks27(*a), false);
        log.drain(&mut g);
    }
    let f = &log.released[0];
    let k = (pk.len() - log.released.len()) as i64;
    // frame k of the input on the map, rounded to the nearest 32 ms: within 16 ms
    let exact = 5 * HZ + 270_000 + k * FRAME_TICKS;
    assert!((f.pts.0 - exact).abs() <= FRAME_TICKS / 2);
}
