//! Whole scenarios with AC-3 and E-AC-3 tracks from `tb-ac3`'s encoders.
#![allow(clippy::unwrap_used, clippy::print_stdout, reason = "tests")]

mod common;

use common::*;
use tb_media::{CodecId, Packet, Rational, StreamIndex};
use tb_passthrough::{
    AudioCodec, AudioGate, AudioSwitch, AudioTarget, Cause, DialnormPolicy, FRAME_TICKS, InputMap,
    Layout, Mode,
};
use tb_timeline::Ticks27;

fn target() -> AudioTarget {
    AudioTarget {
        codec: AudioCodec::Ac3,
        max_bps: 192_000,
        layout: Layout::Stereo,
        dialnorm: DialnormPolicy::Exactly(24),
        service: tb_ac3::broadcast::ServiceType::DigitalTelevision,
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
fn the_map_anchors_audio_in_the_middle_of_the_lip_sync_window() {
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
    // frame k of the input on the map, on the grid frame nearest the middle of the lip-sync
    // window (15 ms ahead, 45 ms behind): 1 ms ahead to 31 ms behind
    let exact = 5 * HZ + 270_000 + k * FRAME_TICKS;
    let e = f.pts.0 - exact;
    assert!((-27_000..31 * 27_000).contains(&e), "{e}");
    // and every frame since: the status says it
    assert_eq!(g.status().sync, Some(Ticks27(e)));
}

/// 7.1 E-AC-3 access units at 768 kbit/s from the `tb-ac3` encoder: independent substream 0
/// (the 5.1 downmix) and dependent substream 0, one access unit each.
fn seven_one_units(n: usize) -> Vec<Vec<u8>> {
    use tb_ac3::{AnyEncoder, Eac3SevenOneConfig};
    let mut enc = AnyEncoder::new(Eac3SevenOneConfig::new(768).unwrap());
    (0..n)
        .map(|k| {
            let s: Vec<f32> = (0..1536)
                .map(|i| ((k * 1536 + i) as f32 * 0.03).sin() * 0.1)
                .collect();
            let planes = [&s[..]; 8];
            enc.encode_frame(&planes).unwrap().to_vec()
        })
        .collect()
}

/// A 7.1 track's target on a channel of `service`.
fn seven_one_target(service: tb_ac3::broadcast::ServiceType) -> AudioTarget {
    AudioTarget {
        codec: AudioCodec::Eac3,
        max_bps: 768_000,
        layout: Layout::Surround71,
        service,
        described: tb_passthrough::Described {
            rate: tb_passthrough::DescribedRate::AtMost(768_000),
            bsmod: 0,
            channels: tb_passthrough::DescribedChannels::Eac3(0b101),
        },
        ..target()
    }
}

/// On a parameterized service (0x07) a 7.1 input passes: each release is one whole access
/// unit, both substreams, byte for byte the input's, on the 32 ms grid; split across packets
/// of 1000 bytes the same access units come out. On service_type 0x02 the same input is
/// refused by PT-A-BROADCAST with a reason that names A/53-6 §7.1.5 and the parameterized
/// service; nothing is released.
#[test]
fn seven_one_passes_on_a_parameterized_service_only() {
    use tb_ac3::broadcast::ServiceType;
    let units = seven_one_units(8);
    assert!(
        units[0].len() > 2 * 1000,
        "two substreams: {}",
        units[0].len()
    );
    let pk = packets(&units, 500);
    let (g, log) = run(
        seven_one_target(ServiceType::Parameterized),
        CodecId::Eac3,
        &pk,
    );
    assert_eq!(g.mode(), Mode::Passing, "{:?}", g.status().reasons);
    assert!(!log.released.is_empty());
    let first = pk.len() - log.released.len();
    for (k, f) in log.released.iter().enumerate() {
        assert_eq!(f.data, pk[first + k].0.data, "access unit {k}, whole");
        let au = tb_ac3::inspect::inspect_access_unit(&f.data).unwrap();
        assert_eq!(au.dependent_substreams(), 1);
        assert_eq!(au.program(0).unwrap().channels(), 8);
    }
    for w in log.released.windows(2) {
        assert_eq!(w[1].pts.0 - w[0].pts.0, FRAME_TICKS);
    }

    let stream: Vec<u8> = pk.iter().flat_map(|p| p.0.data.clone()).collect();
    let mut gate = AudioGate::new(
        "audio.1",
        seven_one_target(ServiceType::Parameterized),
        cfg(),
    )
    .unwrap();
    gate.start(
        Ticks27(0),
        &info(CodecId::Eac3, Rational::MILLIS, Vec::new()),
    );
    let mut log = ALog::default();
    let per_byte = 27_000_000 / 96_000;
    for (k, chunk) in stream.chunks(1000).enumerate() {
        let a = k as i64 * 1000 * per_byte + HZ / 10;
        let p = Packet {
            stream: StreamIndex(1),
            pts: None,
            dts: None,
            duration: None,
            keyframe: true,
            data: chunk.to_vec(),
        };
        gate.push(Ticks27(a), &p, Ticks27(a), false);
        log.drain(&mut gate);
    }
    assert!(!log.released.is_empty());
    assert!(
        log.released.iter().all(|f| units.contains(&f.data)),
        "split input: whole access units out"
    );

    let (g, log) = run(
        seven_one_target(ServiceType::DigitalTelevision),
        CodecId::Eac3,
        &pk,
    );
    assert_ne!(g.mode(), Mode::Passing);
    assert!(log.released.is_empty());
    let st = g.status();
    let r = st
        .reasons
        .iter()
        .find(|r| r.rule.id == "PT-A-BROADCAST")
        .expect("refused by the broadcast rule");
    let text = format!("{} / {}", r.observed, r.required);
    assert!(text.contains("§7.1.5"), "{text}");
    assert!(text.contains("parameterized"), "{text}");
    assert!(text.contains("8 channels"), "{text}");
    assert_eq!(
        log.decoded,
        pk.len(),
        "every access unit goes to the decoder"
    );
}

/// A 7.1 access unit on a track whose descriptor says 5.1 (`100`) is refused by
/// PT-A-DESCRIPTOR, which reads `101` from the access unit; a 5.1 track's layout refuses it.
#[test]
fn seven_one_against_a_five_one_descriptor() {
    use tb_ac3::broadcast::ServiceType;
    let pk = packets(&seven_one_units(4), 20);
    let t = AudioTarget {
        described: tb_passthrough::Described {
            rate: tb_passthrough::DescribedRate::AtMost(768_000),
            bsmod: 0,
            channels: tb_passthrough::DescribedChannels::Eac3(0b100),
        },
        layout: Layout::Surround51,
        ..seven_one_target(ServiceType::Parameterized)
    };
    let (g, _) = run(t, CodecId::Eac3, &pk);
    let st = g.status();
    let ids: Vec<&str> = st.reasons.iter().map(|r| r.rule.id.as_str()).collect();
    assert!(ids.contains(&"PT-A-DESCRIPTOR"), "{ids:?}");
    assert!(ids.contains(&"PT-A-LAYOUT"), "{ids:?}");
    let d = st
        .reasons
        .iter()
        .find(|r| r.rule.id == "PT-A-DESCRIPTOR")
        .map(|r| r.observed.clone())
        .unwrap();
    assert!(d.contains("number_of_channels 5"), "{d}");
}

/// A track whose timestamps jump now and then, more often than the hysteresis (a gap every
/// 4 s): it never passes, and says so in one line with the count, not a refused line and a
/// cleared line at each jump (45 lines in 195 s, as a real input did).
#[test]
fn a_refusal_now_and_then_is_one_line() {
    let frames = ac3_frames(16);
    let mut pk = packets(&frames, 6_000);
    // from every 125th frame on the timestamps are 100 ms later
    for (k, (p, _)) in pk.iter_mut().enumerate() {
        let shift = (k / 125) as i64 * 100;
        p.pts = p.pts.map(|t| t + shift);
        p.dts = p.pts;
    }
    let (g, log) = run(target(), CodecId::Ac3, &pk);
    assert_eq!(g.mode(), Mode::Transcoding);
    assert_eq!(log.events.len(), 1, "{:?}", log.events);
    let st = g.status();
    assert_eq!(st.reasons.len(), 1);
    let r = &st.reasons[0];
    assert_eq!(r.rule.id, "PT-A-CONTINUITY");
    assert_eq!(r.count, 47);
    assert_eq!((r.at.group, r.last.group), (Some(125), Some(5875)));
    assert_eq!(st.refusals, vec![("PT-A-CONTINUITY".to_string(), 47)]);
    // compliant for the hysteresis after the last jump: cleared, said once
    let mut pk2 = packets(&frames, 6_000 + 400);
    for (k, (p, _)) in pk2.iter_mut().enumerate() {
        let shift = (k.min(5_999) / 125) as i64 * 100;
        p.pts = p.pts.map(|t| t + shift);
        p.dts = p.pts;
    }
    let (g, log) = run(target(), CodecId::Ac3, &pk2);
    assert_eq!(g.mode(), Mode::Passing);
    let causes: Vec<_> = log.events.iter().map(|e| e.cause).collect();
    assert_eq!(causes, vec![Cause::Refused, Cause::Compliant], "{causes:?}");
}

/// An input whose first frames come in a burst, late (a file opened, a server starting): the
/// run's depth is its fastest frame's of the first seconds, so the frames after the burst
/// are no drift and the track passes without a slip.
#[test]
fn a_late_burst_at_the_start_is_no_drift() {
    let frames = ac3_frames(16);
    let mut pk = packets(&frames, 1_000);
    // the first 25 frames (800 ms) all come with the 25th
    let burst = pk[24].1;
    for (_, a) in pk.iter_mut().take(25) {
        *a = burst;
    }
    let (g, log) = run(target(), CodecId::Ac3, &pk);
    assert_eq!(g.mode(), Mode::Passing);
    assert_eq!(g.status().stats.slips, 0, "{:?}", log.events);
    assert!(g.status().drift.unwrap().0.abs() < 27_000);
}
