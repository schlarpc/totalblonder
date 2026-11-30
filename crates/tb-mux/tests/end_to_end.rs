//! An H.264 and E-AC-3 program from the lineup's tables to the mux's packets, checked by the
//! independent checker (`tb-ts-verify`): the PMT and service location descriptor of
//! `tb-psip`, the PES packets, flags, PCRs and buffer models of `tb-mux`.
#![allow(clippy::unwrap_used, clippy::expect_used, missing_docs)]

mod common;

use common::{AC3, D, FRAME, MS, UNIX0, program};
use tb_mux::*;
use tb_psip::build::{GuideConfig, build};
use tb_psip::descriptor::Eac3Descriptor;
use tb_psip::gps::{DstRule, GpsSeconds, LeapSeconds};
use tb_psip::lineup::{AudioCodec, Carrier};
use tb_psip::text::Lang;
use tb_psip::version::Versions;
use tb_ts::{Pid, Stc};
use tb_ts_verify::{Options, Severity, check};

/// Bits most significant first.
#[derive(Default)]
struct Bits {
    out: Vec<u8>,
    acc: u8,
    n: u32,
}

impl Bits {
    fn put(&mut self, v: u64, bits: u32) {
        for i in (0..bits).rev() {
            self.acc = (self.acc << 1) | ((v >> i) & 1) as u8;
            self.n += 1;
            if self.n == 8 {
                self.out.push(self.acc);
                self.acc = 0;
                self.n = 0;
            }
        }
    }
    fn ue(&mut self, v: u64) {
        let x = v + 1;
        let len = 64 - x.leading_zeros();
        self.put(0, len - 1);
        self.put(x, len);
    }
    fn finish(mut self) -> Vec<u8> {
        self.put(1, 1);
        while self.n != 0 {
            self.put(0, 1);
        }
        // emulation_prevention_three_byte (H.264 §7.4.1)
        let mut out = Vec::new();
        let mut zeros = 0;
        for b in self.out {
            if zeros >= 2 && b <= 3 {
                out.push(3);
                zeros = 0;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            out.push(b);
        }
        out
    }
}

/// A High profile level 4.0 SPS with VUI timing for 29.97 Hz (SCTE 128-1 Tables 6, 7, 11).
fn sps() -> Vec<u8> {
    let mut b = Bits::default();
    b.put(100, 8);
    b.put(0, 8);
    b.put(40, 8);
    b.ue(0);
    b.ue(1);
    b.ue(0);
    b.ue(0);
    b.put(0, 2);
    b.ue(0);
    b.ue(2);
    b.ue(1);
    b.put(0, 1);
    b.ue(119);
    b.ue(67);
    b.put(0b111, 3);
    for v in [0, 0, 0, 4] {
        b.ue(v);
    }
    b.put(1, 1);
    b.put(1, 1);
    b.put(1, 8);
    b.put(0, 1);
    b.put(1, 1);
    b.put(5, 3);
    b.put(0, 1);
    b.put(1, 1);
    b.put(0x01_01_01, 24);
    b.put(0, 1);
    b.put(1, 1);
    b.put(1001, 32);
    b.put(60000, 32);
    b.put(1, 1);
    b.put(0, 4);
    b.finish()
}

/// Access unit `k`: an IDR random access point every 15 pictures (AUD, SPS, PPS, SEI, IDR
/// slice), P pictures between; sizes for about `es_bps`.
fn avc_au(k: u64, es_bps: u64) -> Vec<u8> {
    let key = k.is_multiple_of(15);
    let mut d = vec![0, 0, 0, 1, 0x09, if key { 0x10 } else { 0x30 }];
    if key {
        d.extend_from_slice(&[0, 0, 0, 1, 0x67]);
        d.extend(sps());
        d.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80]);
        d.extend_from_slice(&[0, 0, 1, 0x06, 0x05, 0x10]);
        d.extend(std::iter::repeat_n(0x55, 16));
        d.push(0x80);
        d.extend_from_slice(&[0, 0, 1, 0x65, 0x88, 0x84]);
    } else {
        d.extend_from_slice(&[0, 0, 1, 0x41, 0x9A, 0x02]);
    }
    let per = es_bps / 30 / 8;
    let size = if key { per * 4 } else { per * 3 / 4 } as usize;
    d.resize(size, 0x55);
    d
}

/// An E-AC-3 syncframe of `size` bytes: independent substream 0, 48 kHz, six blocks, 2/0,
/// bsid 16, bsmod 0 (A/52 Table E1.2).
fn eac3_frame(size: usize) -> Vec<u8> {
    let mut f = vec![0u8; size];
    f[0] = 0x0B;
    f[1] = 0x77;
    let frmsiz = size / 2 - 1;
    f[2] = (frmsiz >> 8) as u8 & 7;
    f[3] = frmsiz as u8;
    f[4] = 0x34;
    let mut b = Bits::default();
    b.put(16, 5);
    b.put(24, 5);
    b.put(0b001, 3);
    b.put(0, 3);
    f[5..7].copy_from_slice(&b.out);
    f
}

#[test]
fn h264_and_eac3_pass_the_checker() {
    let mut p = program(1);
    p.video.codec = tb_psip::lineup::VideoCodec::H264 {
        profile_idc: 100,
        constraint_flags: 0,
        level_idc: 40,
    };
    p.audio[0].codec = AudioCodec::Eac3(Eac3Descriptor {
        audio_service_type: 0,
        number_of_channels: 2,
        main: Some((0, 1)),
        asvc: None,
        lang: Lang::ENG,
    });
    let carrier = Carrier::new(0x0101, vec![p]).unwrap();
    let leap = LeapSeconds(18);
    let now = GpsSeconds::from_unix(UNIX0, leap).unwrap();
    let tables = build(
        &carrier,
        &[],
        &GuideConfig::default(),
        now,
        leap,
        &mut Versions::new(),
    )
    .unwrap();

    let es_bps = 6_000_000;
    let tstd = VideoTstd::h264(100, 40, None).unwrap();
    let video = VideoConfig::new(
        Pid::new(0x31).unwrap(),
        &tstd,
        ts_rate_for(es_bps * 2, 30_000, 1001, 30),
        D,
    );
    let mut m = Mux::new(MuxConfig {
        rate: TsRate::DEFAULT,
        stc0: Stc(1_000_000_000),
        programs: vec![ProgramConfig {
            number: 1,
            video,
            audio: vec![AudioConfig::eac3(Pid::new(0x34).unwrap())],
            pcr_interval: 30 * MS,
        }],
        periods: Periods::default(),
        stt: Some(SttConfig {
            leap,
            dst: DstRule::Us,
        }),
        queue_limit: 512,
        token_depth: 4,
    })
    .unwrap();
    m.set_tables(&tables);
    m.set_wall_clock(WallClock {
        stc: 1_000_000_000,
        unix_nanos: i128::from(UNIX0) * 1_000_000_000,
    });

    let t0 = m.clock().stc(0).0 + D;
    let seconds = 4;
    for k in 0..(seconds * 30) {
        let dts = t0 + k * FRAME;
        m.push_video(
            0,
            VideoAu {
                data: avc_au(k, es_bps),
                pts: Stc(dts + FRAME),
                dts: Stc(dts),
                keyframe: k.is_multiple_of(15),
                reconfig: None,
            },
        )
        .unwrap();
    }
    for j in 0..(seconds * 1000 / 32) {
        m.push_audio(
            0,
            0,
            AudioAu {
                data: eac3_frame(1536),
                pts: Stc(t0 + j * AC3),
                reconfig: None,
            },
        )
        .unwrap();
    }
    // (the content ends after `seconds`: so does the output, or the last PTS would be old)
    let slots = TsRate::DEFAULT.bps() * seconds / 1504;
    let mut bytes = Vec::with_capacity(slots as usize * 188);
    for _ in 0..slots {
        let (_, p) = m.next_slot();
        bytes.extend_from_slice(&p.0);
    }
    let s = m.program_stats(0).unwrap();
    assert_eq!(
        (s.video_dropped, s.audio_dropped, s.srap_slice_late),
        (0, 0, 0)
    );
    let r = check(
        &bytes,
        &Options {
            rate: Some(TsRate::DEFAULT.bps() as f64),
            tsid: Some(0x0101),
            ..Options::default()
        },
    );
    let serious: Vec<&str> = r
        .counts
        .keys()
        .filter(|k| k.info().severity <= Severity::S3)
        .map(|k| k.info().id)
        .collect();
    assert!(serious.is_empty(), "{serious:?}\n{}", r.details());
    // The one note: E-AC-3 is the only complete main audio (A/53-3 asks for AC-3).
    let notes: Vec<&str> = r.counts.keys().map(|k| k.info().id).collect();
    assert!(notes.iter().all(|n| *n == "PMT-AUDIO-AC3-CM"), "{notes:?}");
}
