//! Untrusted input: random bytes, headers with absurd values, extreme timestamps, packets
//! larger than the hold. Nothing panics (the tests run with overflow checks), memory stays
//! bounded, and nothing hostile is released.
#![allow(clippy::unwrap_used, clippy::print_stdout, reason = "tests")]

mod common;

use common::*;
use tb_media::{CodecId, Packet, Rational, StreamIndex};
use tb_passthrough::{
    AudioCodec, AudioGate, AudioTarget, DialnormPolicy, GateConfig, Layout, VideoCodec, VideoGate,
};
use tb_timeline::Ticks27;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
    fn ts(&mut self) -> Option<i64> {
        match self.next() % 6 {
            0 => None,
            1 => Some(i64::MAX),
            2 => Some(i64::MIN),
            3 => Some(-(self.next() as i64 % 1_000_000)),
            _ => Some((self.next() % (1 << 40)) as i64),
        }
    }
}

fn small() -> GateConfig {
    GateConfig {
        max_group_bytes: 1 << 20,
        max_group_aus: 64,
        ..GateConfig::default()
    }
}

/// Random packets with start codes sprinkled in, for either codec.
fn hostile_packets(seed: u64, n: usize) -> Vec<(Packet, bool)> {
    let mut r = Rng(seed);
    (0..n)
        .map(|_| {
            let len = (r.next() % 3000) as usize;
            let mut d = r.bytes(len);
            for _ in 0..(r.next() % 8) {
                if d.len() > 8 {
                    let at = (r.next() as usize) % (d.len() - 5);
                    let code = [
                        0x00, 0xB3, 0xB5, 0xB8, 0xB7, 0x01, 0x09, 0x67, 0x68, 0x65, 0x41,
                    ];
                    d[at..at + 4].copy_from_slice(&[0, 0, 1, code[(r.next() % 11) as usize]]);
                }
            }
            (
                Packet {
                    stream: StreamIndex(1),
                    pts: r.ts(),
                    dts: r.ts(),
                    duration: None,
                    keyframe: r.next().is_multiple_of(2),
                    data: d,
                },
                r.next().is_multiple_of(10),
            )
        })
        .collect()
}

fn drive(g: &mut VideoGate, packets: &[(Packet, bool)]) -> (usize, usize) {
    let mut released = 0;
    let mut outputs = 0;
    let mut now = 0i64;
    for (p, loss) in packets {
        now += HZ / 60;
        g.push(Ticks27(now), p, Ticks27(now), *loss);
        g.tick(Ticks27(now));
        while let Some(o) = g.poll() {
            outputs += 1;
            if let tb_passthrough::VideoOutput::Release(v) = o {
                released += v.len();
            }
        }
        let _ = g.status();
        let _ = g.claim_at(Ticks27(now));
    }
    g.end(Ticks27(now));
    while g.poll().is_some() {}
    (released, outputs)
}

#[test]
fn random_bytes_into_both_video_codecs() {
    for seed in 1..40u64 {
        let packets = hostile_packets(seed * 7919, 300);
        for (codec, id, extra) in [
            (VideoCodec::Mpeg2, CodecId::Mpeg2Video, Vec::new()),
            (VideoCodec::H264, CodecId::H264, Vec::new()),
            // a configuration record of garbage, and one that is almost right
            (
                VideoCodec::H264,
                CodecId::H264,
                vec![1, 100, 0, 30, 0xFF, 0xE1, 0xFF, 0xFF],
            ),
        ] {
            let t = tb_passthrough::VideoTarget {
                h264_widths: Vec::new(),
                display_aspect: None,
                codec,
                ..target_720p()
            };
            let mut g = VideoGate::new("video", t, small()).unwrap();
            g.start(Ticks27(0), &info(id, Rational::MPEG_90K, extra));
            let (released, outputs) = drive(&mut g, &packets);
            assert_eq!(released, 0, "seed {seed}: garbage was released");
            assert!(
                outputs <= packets.len() * 4 + 10,
                "seed {seed}: {outputs} outputs"
            );
        }
    }
}

#[test]
fn absurd_mpeg2_headers() {
    // zero rates and buffers, sizes that are not the program's, a group far too long
    for seq in [
        Seq {
            bit_rate: 0,
            ..Seq::tiny()
        },
        Seq {
            vbv: 0,
            ..Seq::tiny()
        },
        Seq {
            frc: 0,
            ..Seq::tiny()
        },
        Seq {
            w: 4095,
            h: 16,
            ..Seq::tiny()
        },
    ] {
        let spec = GroupSpec {
            seq,
            frames: 3,
            ..GroupSpec::default()
        };
        let gs: Vec<_> = (0..40).map(|k| m2v_group(&spec, k * 3)).collect();
        let sent = produce_m2v(&gs, P5994, 0.0, 0);
        let mut g = VideoGate::new("video", target_tiny(), small()).unwrap();
        g.start(
            Ticks27(0),
            &info(CodecId::Mpeg2Video, Rational::MPEG_90K, Vec::new()),
        );
        let mut log = Log::default();
        run_video(&mut g, &sent, &mut log);
        assert!(log.released.is_empty(), "{:?}", log.rules());
        assert!(!log.rules().is_empty());
    }
    // one picture after another without a sequence header: no group ever completes
    let spec = GroupSpec {
        seq: Seq::tiny(),
        frames: 2000,
        ..GroupSpec::default()
    };
    let gs = vec![m2v_group(&spec, 0)];
    let sent = produce_m2v(&gs, P5994, 0.0, 0);
    let mut g = VideoGate::new("video", target_tiny(), small()).unwrap();
    g.start(
        Ticks27(0),
        &info(CodecId::Mpeg2Video, Rational::MPEG_90K, Vec::new()),
    );
    let mut log = Log::default();
    run_video(&mut g, &sent, &mut log);
    assert!(
        log.rules()
            .iter()
            .any(|r| r == "PT-HOLD-LIMIT" || r == "PT-GROUP-DURATION")
    );
}

#[test]
fn a_packet_larger_than_the_hold() {
    let mut g = VideoGate::new("video", target_720p(), small()).unwrap();
    g.start(
        Ticks27(0),
        &info(CodecId::Mpeg2Video, Rational::MPEG_90K, Vec::new()),
    );
    let mut data = vec![0, 0, 1, 0xB3];
    data.extend(std::iter::repeat_n(0x5A, 8 << 20));
    let p = Packet {
        stream: StreamIndex(1),
        pts: Some(0),
        dts: Some(0),
        duration: None,
        keyframe: true,
        data,
    };
    let (released, _) = drive(&mut g, &[(p.clone(), false), (p, false)]);
    assert_eq!(released, 0);
}

#[test]
fn hostile_audio() {
    let frames = ac3_frames(2);
    for seed in 1..60u64 {
        let mut r = Rng(seed * 104_729);
        let mut g = AudioGate::new(
            "audio.1",
            AudioTarget {
                codec: AudioCodec::Ac3,
                max_bps: 448_000,
                layout: Layout::Auto,
                dialnorm: DialnormPolicy::Range(1, 31),
                service: tb_ac3::broadcast::ServiceType::DigitalTelevision,
                origin: Ticks27(0),
                lead: Ticks27::from_ms(40),
                described: tb_passthrough::Described {
                    rate: tb_passthrough::DescribedRate::AtMost(448_000),
                    bsmod: 0,
                    channels: tb_passthrough::DescribedChannels::AtMost(6),
                },
            },
            small(),
        )
        .unwrap();
        g.start(
            Ticks27(0),
            &info(CodecId::Ac3, Rational::MILLIS, Vec::new()),
        );
        let mut now = 0i64;
        let mut released = 0usize;
        for _ in 0..400 {
            now += HZ / 30;
            let mut d = match r.next() % 4 {
                0 => {
                    let n = (r.next() % 5000) as usize;
                    r.bytes(n)
                }
                1 => frames[0].clone(),
                2 => {
                    // a frame cut short, or two frames with a byte flipped
                    let mut f = frames[1].clone();
                    f.extend_from_slice(&frames[0]);
                    let n = f.len();
                    f[(r.next() as usize) % n] ^= 0x40;
                    f
                }
                _ => frames[1][..(r.next() as usize) % frames[1].len()].to_vec(),
            };
            if r.next().is_multiple_of(5) && d.len() > 6 {
                d[0] = 0x0B;
                d[1] = 0x77;
            }
            let p = Packet {
                stream: StreamIndex(1),
                pts: r.ts(),
                dts: None,
                duration: None,
                keyframe: true,
                data: d,
            };
            g.push(Ticks27(now), &p, Ticks27(now), r.next().is_multiple_of(13));
            while let Some(o) = g.poll() {
                if let tb_passthrough::AudioOutput::Release(f) = o {
                    // only whole, checked frames are released
                    assert!(tb_ac3::inspect::inspect(&f.data).is_ok());
                    released += 1;
                }
            }
        }
        g.end(Ticks27(now));
        while g.poll().is_some() {}
        let _ = released;
    }
}
