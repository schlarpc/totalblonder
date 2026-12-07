//! An H.264 and E-AC-3 program from the lineup's tables to the mux's packets, checked by the
//! independent checker (`tb-ts-verify`): the PMT and service location descriptor of
//! `tb-psip`, the PES packets, flags, PCRs and buffer models of `tb-mux`.
#![allow(clippy::unwrap_used, clippy::expect_used, missing_docs)]

mod common;

use common::{AC3, D, FRAME, MS, UNIX0, program};
use tb_mux::*;
use tb_psip::build::{GuideConfig, OnAir, build, build_on_air, pmt_table};
use tb_psip::descriptor::Eac3Descriptor;
use tb_psip::gps::{DstRule, GpsSeconds, LeapSeconds};
use tb_psip::lineup::{AudioCodec, Carrier};
use tb_psip::text::Lang;
use tb_psip::version::Versions;
use tb_ts::{Pid, STC_HZ, Stc};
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
    let r = h264_and_eac3(2, 4, |_| eac3_frame(1536));
    let serious: Vec<&str> = r
        .counts
        .keys()
        .filter(|k| k.info().severity <= Severity::S3)
        .map(|k| k.info().id)
        .collect();
    assert!(serious.is_empty(), "{serious:?}\n{}", r.details());
    // The one note: the AVC component of the 0x07 channel has no stream_info_details.
    let notes: Vec<&str> = r.counts.keys().map(|k| k.info().id).collect();
    assert!(
        notes.iter().all(|n| *n == "VCT-CLIST-AVC-DETAILS"),
        "{notes:?}"
    );
}

/// 7.1 access units from the tb-ac3 encoder (independent substream 0 and its dependent
/// substream, 1024 kbit/s: 4,096 bytes) through the mux: each access unit goes whole into
/// one PES packet that begins with independent substream 0 (A/52 §G3.3), the E-AC-3 buffer of
/// 12,896 bytes holds them, and the PTS steps by one access unit. The program is on a
/// service_type 0x07 channel described as 7.1 (number_of_channels 101, max_channels 8): the
/// checker parses the dependent substreams and finds them as described. The one note is the
/// AVC component's empty stream_info_details.
#[test]
fn seven_one_access_units_through_the_mux() {
    let cfg = tb_ac3::Eac3SevenOneConfig::new(1024).unwrap();
    let mut enc = tb_ac3::Eac3SevenOneEncoder::new(cfg);
    let tones: Vec<Vec<f32>> = (0..8)
        .map(|c| {
            (0..1536 * 130)
                .map(|n| 0.1 * (n as f32 * 0.01 * (c + 1) as f32).sin())
                .collect()
        })
        .collect();
    let aus: Vec<Vec<u8>> = (0..130)
        .map(|j| {
            let refs: Vec<&[f32]> = tones.iter().map(|t| &t[j * 1536..(j + 1) * 1536]).collect();
            enc.encode_frame(&refs).unwrap().to_vec()
        })
        .collect();
    assert!(aus.iter().all(|a| a.len() == 4096));
    let r = h264_and_eac3(5, 4, |j| aus[j as usize].clone());
    let ids: Vec<&str> = r.counts.keys().map(|k| k.info().id).collect();
    assert_eq!(ids, vec!["VCT-CLIST-AVC-DETAILS"], "{}", r.details());
}

/// An H.264 program with E-AC-3 audio described with `channels` (A/52 Table G.3), muxed for
/// `seconds` with access unit `au(j)` every 32 ms, and the checker's report. E-AC-3 alone
/// needs a parameterized channel (0x07; A/53-3 §5.1.3.1, A/53-6 §7.2).
fn h264_and_eac3(channels: u8, seconds: u64, au: impl Fn(u64) -> Vec<u8>) -> tb_ts_verify::Report {
    let mut p = program(1);
    p.video.codec = tb_psip::lineup::VideoCodec::H264 {
        profile_idc: 100,
        constraint_flags: 0,
        level_idc: 40,
    };
    p.audio[0].codec = AudioCodec::Eac3(Eac3Descriptor {
        audio_service_type: 0,
        number_of_channels: channels,
        main: Some((0, 1)),
        asvc: None,
        lang: Lang::ENG,
    });
    p.channel.service_type = tb_psip::lineup::ServiceType::Parameterized;
    if channels == 5 {
        p.audio[0].max_channels = tb_psip::descriptor::MaxChannels::new(8).unwrap();
    }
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
            key: tb_mux::ProgramKey(0),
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
    for k in 0..(seconds * 30) {
        let dts = t0 + k * FRAME;
        m.push_video(
            tb_mux::ProgramKey(0),
            VideoAu {
                data: avc_au(k, es_bps),
                pts: Stc(dts + FRAME),
                dts: Stc(dts),
                keyframe: k.is_multiple_of(15),
                max_bps: None,
                reconfig: None,
            },
        )
        .unwrap();
    }
    for j in 0..(seconds * 1000 / 32) {
        m.push_audio(
            tb_mux::ProgramKey(0),
            Pid::new(0x34).unwrap(),
            AudioAu {
                data: au(j),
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
    let s = m.program_stats(tb_mux::ProgramKey(0)).unwrap();
    assert_eq!(
        (s.video_dropped, s.audio_dropped, s.srap_slice_late),
        (0, 0, 0)
    );
    check(
        &bytes,
        &Options {
            rate: Some(TsRate::DEFAULT.bps() as f64),
            tsid: Some(0x0101),
            ..Options::default()
        },
    )
}

/// An E-AC-3 syncframe of `size` bytes in `acmod` (with the LFE for 3/2), otherwise as
/// [`eac3_frame`].
fn eac3_frame_in(size: usize, acmod: u8) -> Vec<u8> {
    let mut f = eac3_frame(size);
    f[4] = 0x30 | (acmod << 1) | u8::from(acmod == 7);
    f
}

/// The number_of_channels of A/52 Table G.3 for an acmod.
fn channels_of(acmod: u8) -> u8 {
    match acmod {
        1 => 0,
        2 => 2,
        _ => 4,
    }
}

/// A PMT section's version and its E-AC-3 descriptor's number_of_channels.
fn pmt_fields(section: &[u8]) -> (u8, Option<u8>) {
    let version = (section[5] >> 1) & 0x1F;
    let len = usize::from(u16::from_be_bytes([section[1], section[2]]) & 0x0FFF) + 3;
    let pil = usize::from(u16::from_be_bytes([section[10], section[11]]) & 0x0FFF);
    let mut i = 12 + pil;
    while i + 5 <= len - 4 {
        let st = section[i];
        let eil = usize::from(u16::from_be_bytes([section[i + 3], section[i + 4]]) & 0x0FFF);
        let mut d = i + 5;
        while st == 0x87 && d + 2 <= i + 5 + eil {
            if section[d] == 0xCC {
                return (version, Some(section[d + 3] & 7));
            }
            d += 2 + usize::from(section[d + 1]);
        }
        i += 5 + eil;
    }
    (version, None)
}

/// One audio frame a script pushes: its acmod, its size (`None`: the mode's), how far its PTS
/// is from the frame's slot on the time line, and whether the mux must refuse it.
#[derive(Clone, Copy)]
struct Push {
    acmod: u8,
    size: Option<usize>,
    shift: i64,
    refused: bool,
}

impl Push {
    fn of(acmod: u8) -> Self {
        Push {
            acmod,
            size: None,
            shift: 0,
            refused: false,
        }
    }
}

/// What a run of [`switching`] gave.
struct Switched {
    /// (slot, version, number_of_channels) of each PMT sent.
    pmts: Vec<(u64, u8, u8)>,
    /// (first slot, last slot, acmod) of each audio frame sent.
    frames: Vec<(u64, u64, u8)>,
    stats: ProgramStats,
    slot_ticks: u64,
}

/// A program of H.264 video and one E-AC-3 track, 5 s, the track's frames from `script` (the
/// pushes for frame j, at their time less 600 ms). Whenever a push's acmod is not the one on
/// air, its PMT is stamped (`pmt_table`) and tied to it (`Mux::pmt_at`), and the table set the
/// table thread would build next is given at once (it must wait for the switch). Checked for
/// every run: each frame sent is described by the PMT valid when it arrives (the PMT's own
/// packet out of TBsys and Bsys), the version on air steps by exactly one, and
/// `tb-ts-verify` finds nothing at S1 to S3 (SECT-VERSION-STEP among them).
fn switching(script: impl Fn(u64) -> Vec<Push>) -> Switched {
    let leap = LeapSeconds(18);
    let now = GpsSeconds::from_unix(UNIX0, leap).unwrap();
    let mut versions = Versions::new();
    let eac3 = |acmod: u8| {
        AudioCodec::Eac3(Eac3Descriptor {
            audio_service_type: 0,
            number_of_channels: channels_of(acmod),
            main: Some((0, 1)),
            asvc: None,
            lang: Lang::ENG,
        })
    };
    let mut p = program(1);
    p.video.codec = tb_psip::lineup::VideoCodec::H264 {
        profile_idc: 100,
        constraint_flags: 0,
        level_idc: 40,
    };
    // The lineup plans 5.1; what is on air is the mode's.
    p.audio[0].codec = eac3(7);
    // E-AC-3 alone needs a parameterized channel (A/53-3 §5.1.3.1; A/53-6 §7.2).
    p.channel.service_type = tb_psip::lineup::ServiceType::Parameterized;
    let carrier = Carrier::new(0x0101, vec![p]).unwrap();
    let on_air = |acmod: u8| OnAir {
        video: None,
        video_entry: None,
        audio_entries: None,
        audio: vec![Some(eac3(acmod))],
        ..OnAir::default()
    };
    let tables_in = |acmod: u8, versions: &mut Versions| {
        let cfg = GuideConfig::default();
        build_on_air(
            &carrier,
            &[on_air(acmod)],
            &[],
            &cfg,
            &[],
            now,
            leap,
            versions,
        )
        .unwrap()
    };
    let mut aired = 2;
    let first = tables_in(aired, &mut versions);
    let es_bps = 4_000_000;
    let tstd = VideoTstd::h264(100, 40, None).unwrap();
    let video_cfg = VideoConfig::new(
        Pid::new(0x31).unwrap(),
        &tstd,
        ts_rate_for(es_bps * 2, 30_000, 1001, 30),
        D,
    );
    let mut m = Mux::new(MuxConfig {
        rate: TsRate::DEFAULT,
        stc0: Stc(1_000_000_000),
        programs: vec![ProgramConfig {
            key: tb_mux::ProgramKey(0),
            number: 1,
            video: video_cfg,
            audio: vec![AudioConfig::eac3(Pid::new(0x34).unwrap())],
            pcr_interval: 30 * MS,
        }],
        periods: Periods::default(),
        stt: Some(SttConfig {
            leap,
            dst: DstRule::Us,
        }),
        queue_limit: 64,
        token_depth: 4,
    })
    .unwrap();
    m.set_tables(&first);
    m.set_wall_clock(WallClock {
        stc: 1_000_000_000,
        unix_nanos: i128::from(UNIX0) * 1_000_000_000,
    });
    let size = |acmod: u8| match acmod {
        1 => 384,
        2 => 768,
        _ => 1792,
    };
    let t0 = m.clock().stc(0).0 + D;
    let seconds = 5;
    let mut coded = 0u64;
    let slots = TsRate::DEFAULT.bps() * seconds / 1504;
    let mut bytes = Vec::with_capacity(slots as usize * 188);
    let mut pmts: Vec<(u64, u8, u8)> = Vec::new();
    let mut frames: Vec<(u64, u64, u8)> = Vec::new();
    let mut produce = |m: &mut Mux, until: u64| {
        while m.slot() < until.min(slots) {
            let (n, p) = m.next_slot();
            bytes.extend_from_slice(&p.0);
            let v = p.view().unwrap();
            let pid = v.pid().get();
            if pid == 0x30 && v.pusi() {
                let (ver, ch) = pmt_fields(&v.payload()[1..]);
                pmts.push((n, ver, ch.unwrap()));
            } else if pid == 0x34 {
                if v.pusi() {
                    let pl = v.payload();
                    let es = &pl[9 + usize::from(pl[8])..];
                    assert_eq!(&es[..2], &[0x0B, 0x77]);
                    frames.push((n, n, (es[4] >> 1) & 7));
                } else if let Some(f) = frames.last_mut() {
                    f.1 = n;
                }
            }
        }
    };
    let stc0 = m.clock().stc(0).0;
    let slot_of = |t: u64| (t.saturating_sub(stc0)) * TsRate::DEFAULT.bps() / 1504 / STC_HZ;
    for j in 0..(seconds * 1000 / 32) {
        // Each frame is given 600 ms before its time, the video a buffer delay ahead.
        produce(&mut m, slot_of((t0 + j * AC3).saturating_sub(600 * MS)));
        while t0 + coded * FRAME <= t0 + j * AC3 + D {
            let dts = t0 + coded * FRAME;
            m.push_video(
                tb_mux::ProgramKey(0),
                VideoAu {
                    data: avc_au(coded, es_bps),
                    pts: Stc(dts + FRAME),
                    dts: Stc(dts),
                    keyframe: coded.is_multiple_of(15),
                    max_bps: None,
                    reconfig: None,
                },
            )
            .unwrap();
            coded += 1;
        }
        for push in script(j) {
            if push.acmod != aired {
                aired = push.acmod;
                let program = on_air(aired).apply(&carrier.programs()[0]);
                let (pmt, _) = pmt_table(&program, &mut versions).unwrap();
                m.pmt_at(
                    tb_mux::ProgramKey(0),
                    Stream::Audio(Pid::new(0x34).unwrap()),
                    pmt,
                )
                .unwrap();
                // The table thread's next set, built after the switch: it waits for it.
                m.set_tables(&tables_in(aired, &mut versions));
            }
            let r = m.push_audio(
                tb_mux::ProgramKey(0),
                Pid::new(0x34).unwrap(),
                AudioAu {
                    data: eac3_frame_in(push.size.unwrap_or(size(push.acmod)), push.acmod),
                    pts: Stc((t0 + j * AC3).saturating_add_signed(push.shift)),
                    reconfig: None,
                },
            );
            assert_eq!(r.is_err(), push.refused, "frame {j}: {r:?}");
        }
    }
    produce(&mut m, slots);
    drop(produce);
    let slot_ticks = m.clock().slot_ticks();
    // The PMT's own packet out of TBsys (1 Mbit/s) and Bsys (80 kbit/s), after its slot.
    let own = 188 * 8 * STC_HZ / 1_000_000 + 184 * 8 * STC_HZ / 80_000 + slot_ticks;
    for &(start, _, acmod) in &frames {
        let in_force = pmts
            .iter()
            .rev()
            .find(|p| p.0 < start && (start - p.0) * slot_ticks >= own)
            .unwrap();
        assert_eq!(in_force.2, channels_of(acmod), "frame at slot {start}");
    }
    let mut vers: Vec<u8> = pmts.iter().map(|p| p.1).collect();
    vers.dedup();
    assert!(
        vers.windows(2).all(|w| w[1] == (w[0] + 1) % 32),
        "versions on air {vers:?}"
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
    Switched {
        pmts,
        frames,
        stats: m.program_stats(tb_mux::ProgramKey(0)).unwrap(),
        slot_ticks,
    }
}

/// A program whose E-AC-3 track changes its coding mode three times: the PMT of each mode is
/// tied to the mode's first frame (`Mux::pmt_at`). Each new PMT is sent after the last frame
/// of the old mode and is valid (its packet has left Bsys at 80 kbit/s) before the first byte
/// of the new mode's first frame, and the versions on air are 0, 1, 2, 3.
#[test]
fn a_pmt_switch_takes_effect_at_its_frame() {
    // 2/0, then 3/2 + LFE from frame 40, 1/0 from 70, 2/0 from 100.
    let modes = [(0u64, 2u8), (40, 7), (70, 1), (100, 2)];
    let mode_at = |j: u64| modes.iter().rev().find(|(f, _)| j >= *f).unwrap().1;
    let r = switching(|j| vec![Push::of(mode_at(j))]);
    let s = r.stats;
    assert_eq!(
        (s.audio_dropped, s.video_dropped, s.pmt_switches),
        (0, 0, 3)
    );
    let mut switches = 0;
    for w in r.frames.windows(2) {
        let ((_, prev_end, a), (start, _, b)) = (w[0], w[1]);
        if a != b {
            switches += 1;
            let (at, ..) = *r
                .pmts
                .iter()
                .find(|p| p.2 == channels_of(b) && p.0 > prev_end)
                .unwrap();
            assert!(
                r.pmts.iter().all(|p| p.0 <= prev_end || p.0 >= at),
                "no PMT between the old frame and the switch"
            );
            eprintln!(
                "switch {a} -> {b}: PMT {} slots after the last old packet, {:.1} ms before \
                 the first new one",
                at - prev_end,
                ((start - at) * r.slot_ticks) as f64 / 27_000.0
            );
        }
    }
    assert_eq!(switches, 3);
    let mut vers: Vec<u8> = r.pmts.iter().map(|p| p.1).collect();
    vers.dedup();
    assert_eq!(vers, vec![0, 1, 2, 3]);
}

/// A switch whose frame the mux refuses (here: a time stamp out of order), followed by a
/// switch of the next frame to another mode: the first never finds a frame of its own, and
/// still takes effect, just before the second. The version on air steps 0, 1, 2: none is
/// skipped.
#[test]
fn a_switch_whose_frame_is_refused_still_takes_its_version() {
    let r = switching(|j| match j {
        // A 1/0 frame the mux refuses, then the frame in 3/2 + LFE.
        40 => vec![
            Push {
                shift: -(AC3 as i64),
                refused: true,
                ..Push::of(1)
            },
            Push::of(7),
        ],
        41.. => vec![Push::of(7)],
        _ => vec![Push::of(2)],
    });
    let s = r.stats;
    assert_eq!((s.audio_dropped, s.pmt_switches), (0, 2));
    let mut vers: Vec<u8> = r.pmts.iter().map(|p| p.1).collect();
    vers.dedup();
    assert_eq!(vers, vec![0, 1, 2]);
    let modes: Vec<u8> = r.frames.iter().map(|f| f.2).collect();
    assert_eq!(modes.iter().filter(|&&a| a == 1).count(), 0);
}

/// A switch whose frame is given up as late (too large to fit beside the frame before in the
/// buffer before its time), the next frame switching again: the dropped frame's switch moves
/// to the next frame ahead of its own, and both take effect. The versions on air step 0, 1,
/// 2, 3.
#[test]
fn a_switch_on_a_dropped_frame_still_takes_its_version() {
    let r = switching(|j| match j {
        // After frame 39 (2/0), a 3/2 + LFE frame due a tick after it, of 12,500 bytes: with
        // frame 39 it is more than the 12,896-byte buffer holds.
        39 => vec![
            Push::of(2),
            Push {
                size: Some(12_500),
                shift: 1,
                ..Push::of(7)
            },
        ],
        40..80 => vec![Push::of(1)],
        80.. => vec![Push::of(2)],
        _ => vec![Push::of(2)],
    });
    let s = r.stats;
    assert_eq!((s.audio_dropped, s.pmt_switches), (1, 3));
    let mut vers: Vec<u8> = r.pmts.iter().map(|p| p.1).collect();
    vers.dedup();
    assert_eq!(vers, vec![0, 1, 2, 3]);
}

/// A reload adds an audio track to a running program and later takes it off (SPEC §13.4):
/// the added PID's first byte arrives under the PMT (and CVCT) that list it, its last byte
/// before the PMT that drops it; the PID added again later goes on with its continuity
/// counter. `tb-ts-verify` finds nothing at S1–S3 across the three changes.
#[test]
fn an_audio_track_is_added_and_taken_off_at_its_frames() {
    let leap = LeapSeconds(18);
    let now = GpsSeconds::from_unix(UNIX0, leap).unwrap();
    let mut p = program(1);
    p.video.codec = tb_psip::lineup::VideoCodec::H264 {
        profile_idc: 100,
        constraint_flags: 0,
        level_idc: 40,
    };
    let stereo = AudioCodec::Eac3(Eac3Descriptor {
        audio_service_type: 0,
        number_of_channels: channels_of(2),
        main: Some((0, 1)),
        asvc: None,
        lang: Lang::ENG,
    });
    p.audio[0].codec = stereo.clone();
    p.channel.service_type = tb_psip::lineup::ServiceType::Parameterized;
    let mut two = p.clone();
    let mut extra = p.audio[0].clone();
    extra.pid = tb_psip::lineup::EsPid::new(0x35).unwrap();
    extra.codec = AudioCodec::Eac3(Eac3Descriptor {
        audio_service_type: 0,
        number_of_channels: channels_of(2),
        main: Some((1, 2)),
        asvc: None,
        lang: Lang::SPA,
    });
    two.audio.push(extra);
    let mut versions = Versions::new();
    // (the lineup is the two tracks, the EIT's plan; the PMT and CVCT describe the tracks on
    // air, as the server's reload does)
    let lineup = Carrier::new(0x0101, vec![two.clone()]).unwrap();
    let mut set_of = |p: &tb_psip::lineup::Program| {
        let on = OnAir {
            audio_entries: Some(p.audio.clone()),
            ..OnAir::default()
        };
        build_on_air(
            &lineup,
            &[on],
            &[],
            &GuideConfig::default(),
            &[],
            now,
            leap,
            &mut versions,
        )
        .unwrap()
    };
    let one_set = set_of(&p);
    let two_set = set_of(&two);
    let back_set = set_of(&p);
    let again_set = set_of(&two);
    let pick = |s: &tb_psip::build::TableSet| {
        let pmt = s
            .tables
            .iter()
            .find(|t| matches!(t.kind, tb_psip::build::TableKind::Pmt(_)))
            .unwrap()
            .clone();
        let also: Vec<_> = s
            .tables
            .iter()
            .filter(|t| {
                matches!(
                    t.kind,
                    tb_psip::build::TableKind::Mgt | tb_psip::build::TableKind::Cvct
                )
            })
            .cloned()
            .collect();
        (pmt, also)
    };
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
            key: tb_mux::ProgramKey(0),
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
    m.set_tables(&one_set);
    m.set_wall_clock(WallClock {
        stc: 1_000_000_000,
        unix_nanos: i128::from(UNIX0) * 1_000_000_000,
    });
    let seconds = 8u64;
    let t0 = m.clock().stc(0).0 + D;
    for k in 0..(seconds * 30) {
        let dts = t0 + k * FRAME;
        m.push_video(
            tb_mux::ProgramKey(0),
            VideoAu {
                data: avc_au(k, es_bps),
                pts: Stc(dts + FRAME),
                dts: Stc(dts),
                keyframe: k.is_multiple_of(15),
                max_bps: None,
                reconfig: None,
            },
        )
        .unwrap();
    }
    let frames = seconds * 1000 / 32;
    let frame = |j: u64| AudioAu {
        data: eac3_frame_in(768, 2),
        pts: Stc(t0 + j * AC3),
        reconfig: None,
    };
    let (a34, a35) = (Pid::new(0x34).unwrap(), Pid::new(0x35).unwrap());
    // (frame j is pushed one second before its PTS; the extra track from frame 60 to 120,
    // then again from 180)
    let mut pushed = 0;
    let mut ended = false;
    let slots = TsRate::DEFAULT.bps() * seconds / 1504;
    let mut bytes = Vec::with_capacity(slots as usize * 188);
    for _ in 0..slots {
        let now = m.clock().stc(m.slot()).0;
        while pushed < frames && t0 + pushed * AC3 <= now + STC_HZ {
            let j = pushed;
            if j == 60 || j == 180 {
                m.add_audio(tb_mux::ProgramKey(0), AudioConfig::eac3(a35))
                    .unwrap();
                let (pmt, also) = pick(if j == 60 { &two_set } else { &again_set });
                m.pmt_at_with(tb_mux::ProgramKey(0), Stream::Audio(a35), pmt, also)
                    .unwrap();
            }
            if j == 120 {
                let (pmt, also) = pick(&back_set);
                m.end_audio(tb_mux::ProgramKey(0), a35, pmt, also).unwrap();
                ended = true;
                // (no more frames: the stream is going)
                assert_eq!(
                    m.push_audio(tb_mux::ProgramKey(0), a35, frame(j)),
                    Err(PushError::NoStream)
                );
            }
            m.push_audio(tb_mux::ProgramKey(0), a34, frame(j)).unwrap();
            if (60..120).contains(&j) || j >= 180 {
                m.push_audio(tb_mux::ProgramKey(0), a35, frame(j)).unwrap();
            }
            pushed += 1;
        }
        if ended && pushed < 180 && pushed > 150 {
            assert_eq!(m.audio_pids(tb_mux::ProgramKey(0)), vec![a34]);
        }
        let (_, pk) = m.next_slot();
        bytes.extend_from_slice(&pk.0);
    }
    assert_eq!(m.audio_pids(tb_mux::ProgramKey(0)), vec![a34, a35]);
    let s = m.program_stats(tb_mux::ProgramKey(0)).unwrap();
    assert_eq!((s.video_dropped, s.audio_dropped), (0, 0));
    assert_eq!(s.pmt_switches, 3);
    let r = check(
        &bytes,
        &Options {
            rate: Some(TsRate::DEFAULT.bps() as f64),
            tsid: Some(0x0101),
            ..Options::default()
        },
    );
    let bad: Vec<&str> = r
        .counts
        .keys()
        .filter(|k| k.info().severity <= Severity::S3)
        .map(|k| k.info().id)
        .collect();
    assert!(bad.is_empty(), "{bad:?}\n{}", r.details());
    // the PMT versions step by one: 0, 1, 2, 3
    // and each takes effect at its frame: the added PID's packets lie between the PMT that
    // lists it and the one that drops it (packet indices)
    let mut pmts: Vec<(u8, usize)> = Vec::new();
    let mut extra: Vec<usize> = Vec::new();
    for (k, pk) in bytes.as_chunks::<188>().0.iter().enumerate() {
        let pid = (u16::from(pk[1] & 0x1F) << 8) | u16::from(pk[2]);
        if pid == 0x35 {
            extra.push(k);
        }
        if pid == 0x30 && pk[1] & 0x40 != 0 && pk[5 + usize::from(pk[4])] == 0x02 {
            let v = (pk[10 + usize::from(pk[4])] >> 1) & 0x1F;
            if pmts.last().is_none_or(|l| l.0 != v) {
                pmts.push((v, k));
            }
        }
    }
    let versions: Vec<u8> = pmts.iter().map(|p| p.0).collect();
    assert_eq!(versions, vec![0, 1, 2, 3]);
    let (on, off, again) = (pmts[1].1, pmts[2].1, pmts[3].1);
    assert!(extra.iter().all(|&k| (k > on && k < off) || k > again));
    assert!(extra.iter().any(|&k| k < off) && extra.iter().any(|&k| k > again));
}

/// The H.264 and stereo E-AC-3 program `n` of these tests.
fn avc_program(n: u16) -> tb_psip::lineup::Program {
    let mut p = program(n);
    p.video.codec = tb_psip::lineup::VideoCodec::H264 {
        profile_idc: 100,
        constraint_flags: 0,
        level_idc: 40,
    };
    p.audio[0].codec = AudioCodec::Eac3(Eac3Descriptor {
        audio_service_type: 0,
        number_of_channels: channels_of(2),
        main: Some((0, 1)),
        asvc: None,
        lang: Lang::ENG,
    });
    p.channel.service_type = tb_psip::lineup::ServiceType::Parameterized;
    p
}

/// The mux's configuration of [`avc_program`] `n`.
fn avc_config(n: u16, es_bps: u64) -> ProgramConfig {
    let base = 0x30 + 0x10 * (n - 1);
    let tstd = VideoTstd::h264(100, 40, None).unwrap();
    ProgramConfig {
        key: tb_mux::ProgramKey(u32::from(n)),
        number: n,
        video: VideoConfig::new(
            Pid::new(base + 1).unwrap(),
            &tstd,
            ts_rate_for(es_bps * 2, 30_000, 1001, 30),
            D,
        ),
        audio: vec![AudioConfig::eac3(Pid::new(base + 4).unwrap())],
        pcr_interval: 30 * MS,
    }
}

/// A program added to a running mux and taken off again (SPEC §13.4): its PAT and PMT go
/// before any packet of its own, every packet of it lies between the PAT that lists it and
/// the PAT that drops it, the PAT's version steps by one at each, the other program loses
/// nothing, table sets given while a change waits wait behind it, and the independent
/// checker finds nothing at S1 to S3 (no video PID runs dry, no PMT or PCR goes missing).
#[test]
fn a_program_is_added_and_taken_off_while_the_mux_runs() {
    let leap = LeapSeconds(18);
    let now = GpsSeconds::from_unix(UNIX0, leap).unwrap();
    let one = Carrier::new(0x0101, vec![avc_program(1)]).unwrap();
    let two = Carrier::new(0x0101, vec![avc_program(1), avc_program(2)]).unwrap();
    let mut versions = Versions::new();
    let mut set_of =
        |c: &Carrier| build(c, &[], &GuideConfig::default(), now, leap, &mut versions).unwrap();
    let es_bps = 4_000_000;
    let mut m = Mux::new(MuxConfig {
        rate: TsRate::DEFAULT,
        stc0: Stc(1_000_000_000),
        programs: vec![avc_config(1, es_bps)],
        periods: Periods::default(),
        stt: Some(SttConfig {
            leap,
            dst: DstRule::Us,
        }),
        queue_limit: 512,
        token_depth: 4,
    })
    .unwrap();
    m.set_tables(&set_of(&one));
    m.set_wall_clock(WallClock {
        stc: 1_000_000_000,
        unix_nanos: i128::from(UNIX0) * 1_000_000_000,
    });
    let split = |s: &tb_psip::build::TableSet, n: u16| {
        use tb_psip::build::TableKind;
        let pat = s
            .tables
            .iter()
            .find(|t| t.kind == TableKind::Pat)
            .unwrap()
            .clone();
        let pmt = s
            .tables
            .iter()
            .find(|t| matches!(t.kind, TableKind::Pmt(x) if x.get() == n))
            .cloned();
        let also: Vec<_> = s
            .tables
            .iter()
            .filter(|t| !matches!(t.kind, TableKind::Pat | TableKind::Pmt(_)))
            .cloned()
            .collect();
        (pat, pmt, also)
    };
    let (k1, k2) = (tb_mux::ProgramKey(1), tb_mux::ProgramKey(2));
    let a = |n: u16| Pid::new(0x34 + 0x10 * (n - 1)).unwrap();
    let seconds = 10u64;
    let t0 = m.clock().stc(0).0 + D;
    // program 2: from 2 s to 6 s of stream time (its first access unit's DTS), pushed one
    // second ahead; its tables given when the first is pushed, its removal after its last
    let (add_at, end_at) = (t0 + 2 * STC_HZ, t0 + 6 * STC_HZ);
    let (mut v1, mut v2, mut j) = (0u64, 0u64, 0u64);
    let (mut added, mut removed) = (false, false);
    let frame = |pts: u64| AudioAu {
        data: eac3_frame_in(768, 2),
        pts: Stc(pts),
        reconfig: None,
    };
    let slots = TsRate::DEFAULT.bps() * seconds / 1504;
    let mut bytes = Vec::with_capacity(slots as usize * 188);
    let mut done = Vec::new();
    for _ in 0..slots {
        let now = m.clock().stc(m.slot()).0;
        while t0 + v1 * FRAME <= now + STC_HZ && v1 < seconds * 30 {
            let dts = t0 + v1 * FRAME;
            let au = VideoAu {
                data: avc_au(v1, es_bps),
                pts: Stc(dts + FRAME),
                dts: Stc(dts),
                keyframe: v1.is_multiple_of(15),
                max_bps: None,
                reconfig: None,
            };
            m.push_video(k1, au).unwrap();
            v1 += 1;
        }
        while t0 + j * AC3 <= now + STC_HZ && j < seconds * 1000 / 32 {
            let pts = t0 + j * AC3;
            m.push_audio(k1, a(1), frame(pts)).unwrap();
            if added && !removed && pts >= add_at && pts < end_at {
                m.push_audio(k2, a(2), frame(pts)).unwrap();
            }
            j += 1;
        }
        if !added && add_at <= now + STC_HZ {
            let (pat, pmt, also) = split(&set_of(&two), 2);
            m.add_program(avc_config(2, es_bps), pat, pmt.unwrap(), also)
                .unwrap();
            assert!(m.tag_last(k2, 7));
            // (the table thread's next build, with the program: it waits for the announcement)
            m.set_tables(&set_of(&two));
            added = true;
        }
        while added && !removed && add_at + v2 * FRAME <= (now + STC_HZ).min(end_at) {
            let dts = add_at + v2 * FRAME;
            let au = VideoAu {
                data: avc_au(v2, es_bps),
                pts: Stc(dts + FRAME),
                dts: Stc(dts),
                keyframe: v2.is_multiple_of(15),
                max_bps: None,
                reconfig: None,
            };
            m.push_video(k2, au).unwrap();
            v2 += 1;
        }
        if added && !removed && end_at <= now + STC_HZ {
            let (pat, _, also) = split(&set_of(&one), 2);
            m.remove_program(k2, pat, also).unwrap();
            assert!(m.tag_last(k2, 8));
            m.audio_done(k2, a(2));
            m.set_tables(&set_of(&one));
            removed = true;
        }
        let (_, pk) = m.next_slot();
        bytes.extend_from_slice(&pk.0);
        done.extend(m.take_done());
    }
    assert_eq!(done, vec![7, 8], "the announcement, then the removal");
    assert_eq!(m.programs().collect::<Vec<_>>(), vec![k1]);
    let s = m.program_stats(k1).unwrap();
    assert_eq!((s.video_dropped, s.audio_dropped), (0, 0));
    let r = check(
        &bytes,
        &Options {
            rate: Some(TsRate::DEFAULT.bps() as f64),
            tsid: Some(0x0101),
            ..Options::default()
        },
    );
    let bad: Vec<&str> = r
        .counts
        .keys()
        .filter(|k| k.info().severity <= Severity::S3)
        .map(|k| k.info().id)
        .collect();
    assert!(bad.is_empty(), "{bad:?}\n{}", r.details());
    // packet indices: the PAT's versions as they start, program 2's PMT, its own packets
    let mut pats: Vec<(u8, usize)> = Vec::new();
    let (mut pmt2, mut own) = (None, Vec::new());
    for (k, pk) in bytes.as_chunks::<188>().0.iter().enumerate() {
        let pid = (u16::from(pk[1] & 0x1F) << 8) | u16::from(pk[2]);
        if pid == 0 && pk[1] & 0x40 != 0 {
            let v = (pk[10 + usize::from(pk[4])] >> 1) & 0x1F;
            if pats.last().is_none_or(|l| l.0 != v) {
                pats.push((v, k));
            }
        }
        if pid == 0x40 && pmt2.is_none() {
            pmt2 = Some(k);
        }
        if pid == 0x41 || pid == 0x44 {
            own.push(k);
        }
    }
    let versions: Vec<u8> = pats.iter().map(|p| p.0).collect();
    assert_eq!(versions, vec![0, 1, 2]);
    let (listed, dropped) = (pats[1].1, pats[2].1);
    let pmt2 = pmt2.unwrap();
    assert!(listed < pmt2, "the PAT goes before the new PMT");
    assert!(!own.is_empty());
    // (its PCR goes on until the PAT that drops it; its PIDs are silent after)
    assert!(own.iter().all(|&k| k > pmt2 && k < dropped));
}

/// The last program of a carrier taken off: the carrier goes on with its tables (an empty PAT,
/// the PSIP) and nothing else, clean.
#[test]
fn the_last_program_taken_off_leaves_the_tables() {
    let leap = LeapSeconds(18);
    let now = GpsSeconds::from_unix(UNIX0, leap).unwrap();
    let one = Carrier::new(0x0101, vec![avc_program(1)]).unwrap();
    let none = Carrier::new(0x0101, vec![]).unwrap();
    let mut versions = Versions::new();
    let mut set_of =
        |c: &Carrier| build(c, &[], &GuideConfig::default(), now, leap, &mut versions).unwrap();
    let es_bps = 4_000_000;
    let mut m = Mux::new(MuxConfig {
        rate: TsRate::DEFAULT,
        stc0: Stc(1_000_000_000),
        programs: vec![avc_config(1, es_bps)],
        periods: Periods::default(),
        stt: Some(SttConfig {
            leap,
            dst: DstRule::Us,
        }),
        queue_limit: 512,
        token_depth: 4,
    })
    .unwrap();
    m.set_tables(&set_of(&one));
    m.set_wall_clock(WallClock {
        stc: 1_000_000_000,
        unix_nanos: i128::from(UNIX0) * 1_000_000_000,
    });
    let k1 = tb_mux::ProgramKey(1);
    let a = Pid::new(0x34).unwrap();
    let t0 = m.clock().stc(0).0 + D;
    let seconds = 6u64;
    let end_at = t0 + 2 * STC_HZ;
    let (mut v, mut j, mut removed) = (0u64, 0u64, false);
    let slots = TsRate::DEFAULT.bps() * seconds / 1504;
    let mut bytes = Vec::with_capacity(slots as usize * 188);
    for _ in 0..slots {
        let now = m.clock().stc(m.slot()).0;
        while !removed && t0 + v * FRAME <= (now + STC_HZ).min(end_at) {
            let dts = t0 + v * FRAME;
            m.push_video(
                k1,
                VideoAu {
                    data: avc_au(v, es_bps),
                    pts: Stc(dts + FRAME),
                    dts: Stc(dts),
                    keyframe: v.is_multiple_of(15),
                    max_bps: None,
                    reconfig: None,
                },
            )
            .unwrap();
            v += 1;
        }
        while !removed && t0 + j * AC3 <= (now + STC_HZ).min(end_at) {
            m.push_audio(
                k1,
                a,
                AudioAu {
                    data: eac3_frame_in(768, 2),
                    pts: Stc(t0 + j * AC3),
                    reconfig: None,
                },
            )
            .unwrap();
            j += 1;
        }
        if !removed && end_at <= now + STC_HZ {
            let s = set_of(&none);
            let pat = s
                .tables
                .iter()
                .find(|t| t.kind == tb_psip::build::TableKind::Pat)
                .unwrap()
                .clone();
            let also = s
                .tables
                .iter()
                .filter(|t| t.kind != tb_psip::build::TableKind::Pat)
                .cloned()
                .collect();
            m.remove_program(k1, pat, also).unwrap();
            m.audio_done(k1, a);
            m.set_tables(&set_of(&none));
            removed = true;
        }
        let (_, pk) = m.next_slot();
        bytes.extend_from_slice(&pk.0);
    }
    assert_eq!(m.programs().count(), 0);
    let r = check(
        &bytes,
        &Options {
            rate: Some(TsRate::DEFAULT.bps() as f64),
            tsid: Some(0x0101),
            ..Options::default()
        },
    );
    let bad: Vec<&str> = r
        .counts
        .keys()
        .filter(|k| k.info().severity <= Severity::S3)
        .map(|k| k.info().id)
        .collect();
    assert!(bad.is_empty(), "{bad:?}\n{}", r.details());
}

/// What a run with a start preamble gave.
struct Preambled {
    bytes: Vec<u8>,
    /// The slot index (in `bytes`) from which the streams may go.
    from: usize,
    stats: ProgramStats,
    mux: MuxStats,
}

/// Program 1 ([`avc_program`]) muxed for `seconds`: with a start preamble until `hold` s of
/// stream time (`Mux::hold_streams`; `None`: none), its access units and audio frames from
/// `first` s (the first DTS and PTS), each pushed a second ahead; its tables given after
/// `tables_after` slots.
fn preambled(hold: Option<f64>, first: f64, seconds: u64, tables_after: u64) -> Preambled {
    let leap = LeapSeconds(18);
    let now = GpsSeconds::from_unix(UNIX0, leap).unwrap();
    let one = Carrier::new(0x0101, vec![avc_program(1)]).unwrap();
    let set = build(
        &one,
        &[],
        &GuideConfig::default(),
        now,
        leap,
        &mut Versions::new(),
    )
    .unwrap();
    let es_bps = 4_000_000;
    let mut m = Mux::new(MuxConfig {
        rate: TsRate::DEFAULT,
        stc0: Stc(1_000_000_000),
        programs: vec![avc_config(1, es_bps)],
        periods: Periods::default(),
        stt: Some(SttConfig {
            leap,
            dst: DstRule::Us,
        }),
        queue_limit: 512,
        token_depth: 4,
    })
    .unwrap();
    m.set_wall_clock(WallClock {
        stc: 1_000_000_000,
        unix_nanos: i128::from(UNIX0) * 1_000_000_000,
    });
    let s0 = m.clock().stc(0).0;
    let at = |s: f64| s0 + (s * STC_HZ as f64) as u64;
    if let Some(h) = hold {
        m.hold_streams(Stc(at(h)));
    }
    let k1 = tb_mux::ProgramKey(1);
    let t0 = at(first);
    let (mut v, mut j) = (0u64, 0u64);
    let slots = TsRate::DEFAULT.bps() * seconds / 1504;
    let mut bytes = Vec::with_capacity(slots as usize * 188);
    let mut from = None;
    for n in 0..slots {
        if n == tables_after {
            m.set_tables(&set);
        }
        let now = m.clock().stc(m.slot()).0;
        if from.is_none() && hold.is_none_or(|h| now >= at(h)) {
            from = Some(n as usize);
        }
        while t0 + v * FRAME <= now + STC_HZ && v < seconds * 30 {
            let dts = t0 + v * FRAME;
            let au = VideoAu {
                data: avc_au(v, es_bps),
                pts: Stc(dts + FRAME),
                dts: Stc(dts),
                keyframe: v.is_multiple_of(15),
                max_bps: None,
                reconfig: None,
            };
            m.push_video(k1, au).unwrap();
            v += 1;
        }
        while t0 + j * AC3 <= now + STC_HZ && j < seconds * 1000 / 32 {
            let f = AudioAu {
                data: eac3_frame_in(768, 2),
                pts: Stc(t0 + j * AC3),
                reconfig: None,
            };
            m.push_audio(k1, Pid::new(0x34).unwrap(), f).unwrap();
            j += 1;
        }
        let (_, pk) = m.next_slot();
        bytes.extend_from_slice(&pk.0);
    }
    Preambled {
        bytes,
        from: from.unwrap(),
        stats: m.program_stats(k1).unwrap(),
        mux: m.stats(),
    }
}

fn pid_of(pk: &[u8; 188]) -> u16 {
    (u16::from(pk[1] & 0x1F) << 8) | u16::from(pk[2])
}

/// The packet carries a PCR.
fn has_pcr(pk: &[u8; 188]) -> bool {
    pk[3] & 0x20 != 0 && pk[4] > 0 && pk[5] & 0x10 != 0
}

fn serious(bytes: &[u8], stream_start_s: f64) -> Vec<&'static str> {
    let r = check(
        bytes,
        &Options {
            rate: Some(TsRate::DEFAULT.bps() as f64),
            tsid: Some(0x0101),
            stream_start_s,
            ..Options::default()
        },
    );
    r.counts
        .keys()
        .filter(|k| k.info().severity <= Severity::S3)
        .map(|k| k.info().id)
        .collect()
}

/// A preamble that holds nothing back (every stream planned to start after it) changes no
/// packet of the streams, and no packet at all from shortly after it (SPEC §5.6).
#[test]
fn a_preamble_that_holds_nothing_back_changes_nothing() {
    let first = 1.5 + D as f64 / STC_HZ as f64 + 0.05;
    let with = preambled(Some(1.5), first, 4, 0);
    let without = preambled(None, first, 4, 0);
    // (the PCR waits for the PMT's first packet: the tables and the PCR take other slots at
    // first, and are in the same ones again within half a second of the preamble's end; the
    // streams' packets are in the same slots throughout)
    let (a, b) = (
        with.bytes.as_chunks::<188>().0,
        without.bytes.as_chunks::<188>().0,
    );
    let last_diff = a.iter().zip(b).rposition(|(x, y)| x != y).unwrap_or(0);
    let half = (TsRate::DEFAULT.bps() / 1504 / 2) as usize;
    assert!(last_diff < with.from + half, "{last_diff} {}", with.from);
    assert_eq!(a.len(), b.len());
    for pid in [0x31, 0x34] {
        let es = |pks: &[[u8; 188]]| -> Vec<(usize, Vec<u8>)> {
            pks.iter()
                .enumerate()
                .filter(|(_, pk)| pid_of(pk) == pid && pk[3] & 0x10 != 0)
                .map(|(k, pk)| (k, pk[payload_at(pk)..].to_vec()))
                .collect()
        };
        assert!(es(a) == es(b), "PID {pid:#x}: its payload differs");
    }
    assert_eq!(serious(&with.bytes, 3.0), Vec::<&str>::new());
}

/// In a preamble only the tables and the PCR go: no audio packet and no video payload before
/// its end; then the video starts at a key frame and the audio at a frame whose time has
/// not passed; the independent checker finds nothing at S1 to S3, and with a stream start
/// allowance of 1 s it finds the preamble (TR 101 290 §5.2.1 item 1.6).
#[test]
fn only_tables_and_pcr_go_in_a_preamble() {
    let r = preambled(Some(1.5), 0.6, 5, 0);
    let pks = r.bytes.as_chunks::<188>().0;
    let mut pcrs = 0;
    for pk in &pks[..r.from] {
        match pid_of(pk) {
            0x0031 => {
                assert_eq!(
                    pk[3] & 0x30,
                    0x20,
                    "a video packet with a payload in the preamble"
                );
                assert!(has_pcr(pk));
                pcrs += 1;
            }
            0x0034 => panic!("audio in the preamble"),
            _ => {}
        }
    }
    assert!(pcrs >= 49, "{pcrs} PCRs in 1.5 s");
    // the first video PES is a key frame's (an IDR access unit: AUD of primary_pic_type 0)
    let at = r.from
        + pks[r.from..]
            .iter()
            .position(|pk| pid_of(pk) == 0x31 && pk[1] & 0x40 != 0)
            .unwrap();
    let first = &pks[at];
    // (the mux says where its first slot and its first picture were)
    assert_eq!(r.mux.first_slot, Some(0));
    assert_eq!(r.mux.first_video_slot, Some(at as u64));
    let pes = &first[payload_at(first)..];
    let hl = usize::from(pes[8]);
    assert_eq!(&pes[9 + hl..9 + hl + 6], &[0, 0, 0, 1, 0x09, 0x10]);
    assert!(r.stats.video_dropped > 0 && r.stats.audio_dropped > 0);
    assert_eq!(serious(&r.bytes, 2.0), Vec::<&str>::new());
    let strict = serious(&r.bytes, 1.0);
    assert!(strict.contains(&"PID-MISSING"), "{strict:?}");
}

/// Where a packet's payload begins.
fn payload_at(pk: &[u8; 188]) -> usize {
    if pk[3] & 0x20 != 0 {
        5 + usize::from(pk[4])
    } else {
        4
    }
}

/// In a preamble a program's PCR waits for its PMT: none before the PMT's first packet.
#[test]
fn a_pcr_waits_for_its_pmt_in_a_preamble() {
    let r = preambled(Some(1.5), 2.1, 3, 1000);
    let pks = r.bytes.as_chunks::<188>().0;
    let pmt = pks.iter().position(|pk| pid_of(pk) == 0x30).unwrap();
    let pcr = pks
        .iter()
        .position(|pk| pid_of(pk) == 0x31 && has_pcr(pk))
        .unwrap();
    assert!(pmt >= 1000 && pcr > pmt, "PMT at {pmt}, PCR at {pcr}");
    assert_eq!(serious(&r.bytes, 3.0), Vec::<&str>::new());
    // without a preamble the PCR goes from the first slot
    let r = preambled(None, 2.1, 1, 1000);
    let pks = r.bytes.as_chunks::<188>().0;
    assert!(pid_of(&pks[0]) == 0x31 && has_pcr(&pks[0]));
}

/// A program added during a preamble (a carrier a reload adds, SPEC §13.4) is announced as
/// soon as its first access unit is queued: its PAT and PMT go, and its PCR runs, before the
/// preamble ends; its streams start after it; the announcement is reported done.
#[test]
fn a_program_added_in_a_preamble_is_announced_before_its_streams() {
    let leap = LeapSeconds(18);
    let now = GpsSeconds::from_unix(UNIX0, leap).unwrap();
    let one = Carrier::new(0x0101, vec![avc_program(1)]).unwrap();
    let two = Carrier::new(0x0101, vec![avc_program(1), avc_program(2)]).unwrap();
    let mut versions = Versions::new();
    let mut set_of =
        |c: &Carrier| build(c, &[], &GuideConfig::default(), now, leap, &mut versions).unwrap();
    let es_bps = 4_000_000;
    let mut m = Mux::new(MuxConfig {
        rate: TsRate::DEFAULT,
        stc0: Stc(1_000_000_000),
        programs: vec![avc_config(1, es_bps)],
        periods: Periods::default(),
        stt: Some(SttConfig {
            leap,
            dst: DstRule::Us,
        }),
        queue_limit: 512,
        token_depth: 4,
    })
    .unwrap();
    m.set_tables(&set_of(&one));
    m.set_wall_clock(WallClock {
        stc: 1_000_000_000,
        unix_nanos: i128::from(UNIX0) * 1_000_000_000,
    });
    let s0 = m.clock().stc(0).0;
    let hold = s0 + 3 * STC_HZ / 2;
    m.hold_streams(Stc(hold));
    let k2 = tb_mux::ProgramKey(2);
    let t0 = hold + D + 50 * MS;
    let seconds = 4u64;
    let (mut v, mut j, mut added) = (0u64, 0u64, false);
    let slots = TsRate::DEFAULT.bps() * seconds / 1504;
    let mut bytes = Vec::with_capacity(slots as usize * 188);
    let mut from = None;
    let mut done = Vec::new();
    for n in 0..slots {
        let now = m.clock().stc(m.slot()).0;
        if from.is_none() && now >= hold {
            from = Some(n as usize);
        }
        if !added && now >= s0 + STC_HZ / 5 {
            let s = set_of(&two);
            let pick = |f: &dyn Fn(&tb_psip::build::TableKind) -> bool| {
                s.tables.iter().find(|t| f(&t.kind)).unwrap().clone()
            };
            use tb_psip::build::TableKind;
            let pat = pick(&|k| *k == TableKind::Pat);
            let pmt = pick(&|k| matches!(k, TableKind::Pmt(x) if x.get() == 2));
            let also: Vec<_> = s
                .tables
                .iter()
                .filter(|t| !matches!(t.kind, TableKind::Pat | TableKind::Pmt(_)))
                .cloned()
                .collect();
            m.add_program(avc_config(2, es_bps), pat, pmt, also)
                .unwrap();
            assert!(m.tag_last(k2, 9));
            m.set_tables(&s);
            added = true;
        }
        while added && t0 + v * FRAME <= now + STC_HZ && v < seconds * 30 {
            let dts = t0 + v * FRAME;
            let au = VideoAu {
                data: avc_au(v, es_bps),
                pts: Stc(dts + FRAME),
                dts: Stc(dts),
                keyframe: v.is_multiple_of(15),
                max_bps: None,
                reconfig: None,
            };
            m.push_video(tb_mux::ProgramKey(1), au.clone()).unwrap();
            m.push_video(k2, au).unwrap();
            v += 1;
        }
        while added && t0 + j * AC3 <= now + STC_HZ && j < seconds * 1000 / 32 {
            let f = AudioAu {
                data: eac3_frame_in(768, 2),
                pts: Stc(t0 + j * AC3),
                reconfig: None,
            };
            m.push_audio(tb_mux::ProgramKey(1), Pid::new(0x34).unwrap(), f.clone())
                .unwrap();
            m.push_audio(k2, Pid::new(0x44).unwrap(), f).unwrap();
            j += 1;
        }
        let (_, pk) = m.next_slot();
        bytes.extend_from_slice(&pk.0);
        done.extend(m.take_done());
    }
    assert_eq!(done, vec![9]);
    let from = from.unwrap();
    let pks = bytes.as_chunks::<188>().0;
    let first = |f: &dyn Fn(&[u8; 188]) -> bool| pks.iter().position(f).unwrap();
    let pmt2 = first(&|pk| pid_of(pk) == 0x40);
    let pcr2 = first(&|pk| pid_of(pk) == 0x41 && has_pcr(pk));
    let pes2 = first(&|pk| [0x41, 0x44].contains(&pid_of(pk)) && pk[3] & 0x10 != 0);
    assert!(
        pmt2 < pcr2 && pcr2 < from && from <= pes2,
        "{pmt2} {pcr2} {from} {pes2}"
    );
    let s = m.program_stats(k2).unwrap();
    assert_eq!((s.video_dropped, s.audio_dropped), (0, 0));
    assert_eq!(serious(&bytes, 3.0), Vec::<&str>::new());
}
