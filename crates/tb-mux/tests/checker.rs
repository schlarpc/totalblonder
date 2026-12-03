//! The scheduler of the mux is not verified (`CLAUDE.md` rule 16): this is its independent
//! check. Generated programs go through the real mux, and its output is read by
//! `tb-ts-verify`, whose T-STD is written from H.222.0 §2.4.2 apart from the mux's code
//! (TBsys per program, whole packets in the smoothing buffer, TBn, MBn and EBn, Bn), and by a
//! second reader here that knows what the wire does not say: what was pushed, the delivery
//! rate each program was granted, and the time before which an access unit may not start
//! (`DTS − D`).
//!
//! The inputs are the ones the findings of 2026-12-02 needed: a PMT of two packets next to
//! the PAT, a PMT switch, a PCR interval of 100 ms at several carrier rates, a picture of
//! 97 % of the decoder's buffer, and 18 and 40 programs on a carrier.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    missing_docs,
    reason = "tests"
)]

mod common;
use common::{AC3, FRAME, MS, UNIX0, program};

use std::collections::HashMap;

use tb_m2v_syntax::PicType;
use tb_m2v_syntax::headers::{PicInfo, SeqInfo, write_headers, write_skip_slices};
use tb_m2v_syntax::profile::{Profile, SeqConfig, check as seq_check};
use tb_mux::*;
use tb_psip::build::{GuideConfig, TableSet, build, pmt_table};
use tb_psip::gps::{GpsSeconds, LeapSeconds};
use tb_psip::lineup::{Carrier, Program};
use tb_psip::text::Mss;
use tb_psip::version::Versions;
use tb_ts::{Pid, STC_HZ, Stc};
use tb_ts_verify::{Options, Rule, Severity};

/// A small generator of random numbers (xorshift).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// In `lo..hi`.
    fn in_range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.next() % (hi - lo).max(1)
    }
}

/// One program of a run.
#[derive(Clone, Copy)]
struct Spec {
    /// Its video's elementary rate, bit/s, and vbv_buffer_size, bits.
    es_bps: u64,
    vbv_bits: u64,
    /// Its PMT takes two packets (an audio track with a long name).
    fat: bool,
    /// The picture (an I picture: a multiple of 15) that takes 97 % of the buffer.
    big: Option<usize>,
    /// Its PMT is switched at this access unit (`Mux::pmt_at`).
    switch: Option<usize>,
    /// The pictures before the switch are small.
    calm: bool,
}

/// A run: a carrier and its programs.
struct Run {
    rate: u64,
    pcr_ms: u64,
    seconds: u64,
    seed: u64,
    programs: Vec<Spec>,
}

/// The lineup's program `n`; `fat`: its audio track has a name of 200 characters, so its
/// PMT is two packets; `leak`: with an STD descriptor (the content a switch changes).
fn lineup(n: u16, fat: bool, leak: bool) -> Program {
    let mut p = program(n);
    if fat {
        p.audio[0].component_name = Some(Mss::eng(&"n".repeat(200)));
    }
    p.video.leak_valid = leak;
    p
}

fn table_set(programs: Vec<Program>, versions: &mut Versions) -> TableSet {
    let leap = LeapSeconds(18);
    // (with many programs only EIT-0: the later windows of forty services do not come
    // round in the seconds of a run, and the checker counts a guide it saw part of)
    let guide = GuideConfig {
        windows: if programs.len() > 6 { 1 } else { 8 },
        ..GuideConfig::default()
    };
    build(
        &Carrier::new(0x0101, programs).unwrap(),
        &[],
        &guide,
        GpsSeconds::from_unix(UNIX0, leap).unwrap(),
        leap,
        versions,
    )
    .unwrap()
}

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

/// A stream of closed GOPs of 15 (I B B P ...) with sequence headers, DTS from `t0`, of
/// random sizes that keep the encoder's promise: delivered at `es_bps` from `DTS − D`
/// (`D = vbv / es_bps`), every picture is in a decoder buffer of `vbv_bits` at its decoding
/// time (H.262 Annex C), with room to spare for the packets around it (`spare` bits: the
/// mux gives a picture up when the PES after it could not start by its decoding time).
fn stream(sp: &Spec, t0: u64, n: usize, spare: u64, r: &mut Rng) -> Vec<VideoAu> {
    const ORDER: [u64; 15] = [0, 3, 1, 2, 6, 4, 5, 9, 7, 8, 12, 10, 11, 14, 13];
    let s = seq(sp.vbv_bits, sp.es_bps);
    let per_frame = sp.es_bps * 1001 / 30_000;
    // bits in the decoder's buffer at the next decoding time
    let mut full = sp.vbv_bits;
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
                f_code: [[3; 2]; 2],
                tff: true,
                rff: false,
                frame_pred_frame_dct: true,
                intra_vlc_format: false,
                alt_scan: false,
                progressive_frame: false,
            };
            let mut data = Vec::new();
            write_headers(&mut data, &s, &pi, k == 0, k == 0, &[]);
            write_skip_slices(&mut data, 45, 30, PicType::P, true);
            // I 4, P 1, B 0.6 of 14 units a GOP, each from half to one and a half of its share
            let share = match ty {
                PicType::I => 40,
                PicType::P => 10,
                _ => 6,
            };
            let want = per_frame * 15 * share / 140 * r.in_range(50, 150) / 100;
            // (before a PMT switch the pictures are small, so the stream has its buffer's
            // lead when the access unit of the switch is held for the PMT: see
            // `a_pmt_switch_on_a_stream_with_no_lead_runs_its_pid_dry`)
            let calm = sp.calm && sp.switch.is_some_and(|sw| j + 15 >= sw && j <= sw + 2);
            let want = if calm { want / 3 } else { want };
            let most = full.saturating_sub(spare);
            let bits = if sp.big == Some(j) {
                full * 97 / 100
            } else {
                want.min(most)
            };
            data.resize(data.len().max(bits as usize / 8), 0);
            let bits = data.len() as u64 * 8;
            assert!(
                bits <= full,
                "picture {j}: the generator's own buffer underflows"
            );
            full = (full - bits + per_frame).min(sp.vbv_bits);
            let dts = t0 + j as u64 * FRAME;
            VideoAu {
                data,
                pts: Stc(dts + if ty == PicType::B { 0 } else { 3 * FRAME }),
                dts: Stc(dts),
                keyframe: k == 0,
                max_bps: None,
                reconfig: None,
            }
        })
        .collect()
}

/// A 192 kbit/s AC-3 frame at 48 kHz, 2/0 (A/52 §5.3, §5.4.1, §5.4.2): 768 bytes.
fn ac3_frame() -> Vec<u8> {
    let mut f = vec![0u8; 768];
    f[..7].copy_from_slice(&[0x0B, 0x77, 0, 0, 0x14, 0x40, 0x40]);
    f
}

/// What the run found.
struct Found {
    /// The checker's report.
    report: tb_ts_verify::Report,
    /// Per program: its counters, and the longest gap between two of its PCRs on the wire.
    stats: Vec<(ProgramStats, u64)>,
    /// The PMT versions seen on the wire, per program, in order.
    pmt_versions: Vec<Vec<u8>>,
}

fn video_pid(n: u16) -> u16 {
    0x30 + 0x10 * (n - 1) + 1
}

/// Runs the mux over the programs of `run` and reads its output twice: `tb-ts-verify`, and
/// here against what was pushed.
fn run(run: &Run) -> Found {
    let mut r = Rng(run.seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let n = run.programs.len() as u16;
    let mut versions = Versions::new();
    let tables = table_set(
        (1..=n)
            .map(|i| lineup(i, run.programs[usize::from(i) - 1].fat, false))
            .collect(),
        &mut versions,
    );
    for (i, sp) in run.programs.iter().enumerate() {
        let pmt = tables
            .tables
            .iter()
            .find(|t| t.pid.get() == 0x30 + 0x10 * i as u16)
            .unwrap();
        let packets: usize = pmt.sections.iter().map(|s| s.packets()).sum();
        assert_eq!(packets, if sp.fat { 2 } else { 1 });
    }
    let rate = TsRate::new(run.rate).unwrap();
    let cfgs: Vec<(u64, u64)> = run
        .programs
        .iter()
        .map(|sp| {
            (
                ts_rate_for(sp.es_bps, 30_000, 1001, run.pcr_ms),
                sp.vbv_bits * STC_HZ / sp.es_bps,
            )
        })
        .collect();
    let mut m = Mux::new(MuxConfig {
        rate,
        stc0: Stc(1_000_000_000),
        programs: run
            .programs
            .iter()
            .enumerate()
            .map(|(i, sp)| ProgramConfig {
                key: ProgramKey(i as u32),
                number: i as u16 + 1,
                video: VideoConfig::new(
                    Pid::new(video_pid(i as u16 + 1)).unwrap(),
                    &VideoTstd::mpeg2(Mpeg2Level::Main, sp.vbv_bits, sp.es_bps),
                    cfgs[i].0,
                    cfgs[i].1,
                ),
                audio: vec![AudioConfig::ac3(
                    Pid::new(video_pid(i as u16 + 1) + 3).unwrap(),
                )],
                pcr_interval: run.pcr_ms * MS,
            })
            .collect(),
        periods: Periods::default(),
        stt: None,
        queue_limit: 64,
        token_depth: 4,
    })
    .unwrap();
    m.set_tables(&tables);
    let slot = m.clock().slot_ticks();
    let frames = (run.seconds * 30) as usize;
    // each program's stream starts within a frame of the others, at its own phase
    let streams: Vec<Vec<VideoAu>> = run
        .programs
        .iter()
        .zip(&cfgs)
        .map(|(sp, &(ts, d))| {
            let t0 = m.clock().stc(0).0 + d + 100 * MS + r.in_range(0, FRAME);
            // room for the first packet of the next PES and the slots it may wait for, at
            // the stream's own rate (the lateness test's), and three packets more
            let spare = 4 * 1504 + sp.es_bps * (32 * slot + 2 * MS) / STC_HZ;
            let _ = ts;
            stream(sp, t0, frames, spare, &mut r)
        })
        .collect();
    let mut next = vec![0usize; streams.len()];
    let mut audio_next: Vec<u64> = streams.iter().map(|s| s[0].dts.0).collect();
    let slots = run.rate * run.seconds / 1504;
    let mut bytes = Vec::with_capacity(slots as usize * 188);
    let mut out: Vec<(u64, tb_ts::Packet)> = Vec::with_capacity(slots as usize);
    for _ in 0..slots {
        let now = m.clock().stc(m.slot()).0;
        for (i, aus) in streams.iter().enumerate() {
            let key = ProgramKey(i as u32);
            // the encoder is on time: each access unit two frames before it may start
            while next[i] < aus.len() && aus[next[i]].dts.0 <= now + cfgs[i].1 + 2 * FRAME {
                if run.programs[i].switch == Some(next[i]) {
                    let p = lineup(i as u16 + 1, run.programs[i].fat, true);
                    let (pmt, _) = pmt_table(&p, &mut versions).unwrap();
                    m.pmt_at(key, Stream::Video, pmt).unwrap();
                    // (the table thread's next set, built after the switch: it waits for it)
                    let set = table_set(
                        (1..=n)
                            .map(|k| {
                                let sp = &run.programs[usize::from(k) - 1];
                                lineup(
                                    k,
                                    sp.fat,
                                    sp.switch.is_some_and(|s| s <= next[k as usize - 1]),
                                )
                            })
                            .collect(),
                        &mut versions,
                    );
                    m.set_tables(&set);
                }
                m.push_video(key, aus[next[i]].clone()).unwrap();
                next[i] += 1;
            }
            while audio_next[i] < now + 100 * MS {
                m.push_audio(
                    key,
                    Pid::new(video_pid(i as u16 + 1) + 3).unwrap(),
                    AudioAu {
                        data: ac3_frame(),
                        pts: Stc(audio_next[i]),
                        reconfig: None,
                    },
                )
                .unwrap();
                audio_next[i] += AC3;
            }
        }
        let (s, pkt) = m.next_slot();
        bytes.extend_from_slice(&pkt.0);
        out.push((s, pkt));
    }
    let report = tb_ts_verify::check(
        &bytes,
        &Options {
            rate: Some(run.rate as f64),
            tsid: Some(0x0101),
            pcr_target_ms: run.pcr_ms as f64,
            ..Options::default()
        },
    );

    // ---- the second reader: the wire against what was pushed
    let clock = *m.clock();
    let mut pes: HashMap<u16, Vec<(u64, u64, u64)>> = HashMap::new(); // (dts, first, last) slots
    let mut times: HashMap<u16, Vec<u64>> = HashMap::new();
    let mut pcrs: HashMap<u16, (Option<u64>, u64)> = HashMap::new();
    let mut pmt_versions = vec![Vec::new(); streams.len()];
    for (slot, p) in &out {
        let v = p.view().unwrap();
        let pid = v.pid().get();
        if pid & 0xF == 0 && (0x30..0x1D00).contains(&pid) && v.pusi() {
            // a PMT's first packet: pointer_field, then the section; version in byte 5
            let s = &v.payload()[1 + usize::from(v.payload()[0])..];
            let ver = (s[5] >> 1) & 0x1F;
            let list: &mut Vec<u8> = &mut pmt_versions[usize::from((pid - 0x30) / 0x10)];
            if list.last() != Some(&ver) {
                list.push(ver);
            }
        }
        if pid & 0xF != 1 || !(0x30..0x1D00).contains(&pid) {
            continue;
        }
        if v.has_payload() {
            times.entry(pid).or_default().push(clock.stc(*slot).0);
        }
        if v.pcr().is_some() {
            let t = clock.pcr_stc(*slot).0;
            let e = pcrs.entry(pid).or_insert((None, 0));
            if let Some(l) = e.0 {
                e.1 = e.1.max(t - l);
            }
            e.0 = Some(t);
        }
        if !v.has_payload() {
            continue;
        }
        let list = pes.entry(pid).or_default();
        if v.pusi() {
            let h = tb_ts::pes::parse(v.payload()).unwrap();
            let dts = h.dts.or(h.pts).unwrap().get() * 300;
            list.push((dts, *slot, *slot));
        } else if let Some(l) = list.last_mut() {
            l.2 = *slot;
        }
    }
    let mut stats = Vec::new();
    for (i, aus) in streams.iter().enumerate() {
        let pid = video_pid(i as u16 + 1);
        let (ts, d) = cfgs[i];
        let sent = &pes[&pid];
        let s = m.program_stats(ProgramKey(i as u32)).unwrap();
        // every access unit pushed went, in order, none dropped and none made up (the last
        // one seen may still be going)
        assert_eq!(
            (
                s.video_dropped,
                s.resync_dropped,
                s.repeats.total(),
                s.audio_dropped
            ),
            (0, 0, 0, 0),
            "program {i}: {s:?}"
        );
        // (the ones pushed and not yet due to start are still queued: `D` and two frames)
        let queued = (d / FRAME + 4) as usize;
        assert!(
            sent.len() + queued >= next[i],
            "program {i}: {} of {}",
            sent.len(),
            next[i]
        );
        for (k, (&(dts, first, last), au)) in sent.iter().zip(aus).enumerate() {
            // (PES time stamps are 90 kHz: within 300 ticks)
            assert!(
                au.dts.0 - dts < 300,
                "program {i}: PES {k} is not access unit {k}"
            );
            // not before `DTS − D` (the encoder's buffer contract), and whole by its DTS
            let start = clock.stc(first).0;
            assert!(
                start + d >= au.dts.0,
                "program {i}: PES {k} started before DTS − D"
            );
            if k + 1 < sent.len() {
                let end = clock.stc(last + 1).0;
                assert!(end <= au.dts.0, "program {i}: PES {k} ended after its DTS");
            }
        }
        // the rate granted: from the time the first access unit may start, never more
        // packets with payload than the rate has paid for and the bucket's depth (a stream
        // keeps the credit of the slots it waited for, and no more: SPEC §6.3)
        let t = &times[&pid];
        let from = aus[0].dts.0 - d;
        for (k, &now) in t.iter().enumerate() {
            let paid = u128::from(now + slot - from) * u128::from(ts) / (1504 * u128::from(STC_HZ));
            assert!(
                k as u128 <= paid + 4,
                "program {i}: packet {k} at {now}: {paid} paid for at {ts} bit/s"
            );
        }
        stats.push((s, pcrs[&pid].1));
    }
    Found {
        report,
        stats,
        pmt_versions,
    }
}

/// No finding of the checker that a receiver or the standards count as an error: every rule
/// of severity 1 to 3. `plant`: the carrier is the plant's (38.8 Mbit/s), so the modulator's
/// own rule counts too (`EQAM-VIDEO-DRY`, whose "back to back" is 1 ms: five slots of a
/// 8 Mbit/s carrier, which a frame of audio takes).
fn assert_clean(what: &str, f: &Found, plant: bool) {
    let serious: Vec<(&str, u64)> = f
        .report
        .counts
        .iter()
        .filter(|(k, _)| k.info().severity <= Severity::S3)
        .filter(|(k, _)| plant || **k != Rule::EqamVideoDry)
        .map(|(k, n)| (k.info().id, *n))
        .collect();
    assert!(
        serious.is_empty(),
        "{what}: {serious:?}\n{}",
        f.report.details()
    );
    // (the rules the findings were about, by name, so that a change of a rule's severity
    // does not take them out of this test)
    for rule in [
        Rule::TstdTbOverflow,
        Rule::TstdTbsysOverflow,
        Rule::TstdBsysOverflow,
        Rule::TstdMbOverflow,
        Rule::TstdEbUnderflow,
        Rule::TstdBOverflow,
        Rule::TstdBUnderflow,
        Rule::TstdDelay,
        Rule::PsipSbOverflow,
        Rule::PcrRepetition,
        Rule::PatInterval,
        Rule::PmtInterval,
        Rule::MgtInterval,
        Rule::VctInterval,
    ] {
        assert_eq!(f.report.count(rule), 0, "{what}: {}", rule.info().id);
    }
}

/// One program whose PMT is two packets and is switched once, with a picture of 97 % of the
/// buffer, at a PCR interval of 100 ms, on carriers from 2 to 38.8 Mbit/s: TBsys holds the
/// PAT and the PMT, the PCRs are within 0.1 s by their own values, and the picture arrives.
/// (The switch comes before the large picture, while the stream has its buffer's lead: see
/// `a_pmt_switch_on_a_stream_with_no_lead_runs_its_pid_dry`.)
#[test]
fn one_program_at_several_carrier_rates() {
    for (seed, (rate, es, vbv)) in [
        (2_000_000, 1_000_000, 30 * 16_384),
        (8_000_000, 4_000_000, 112 * 16_384),
        (19_392_658, 6_000_000, 112 * 16_384),
        (26_970_000, 6_000_000, 112 * 16_384),
        (38_800_000, 8_000_000, 112 * 16_384),
    ]
    .into_iter()
    .enumerate()
    {
        let f = run(&Run {
            rate,
            pcr_ms: 100,
            seconds: 6,
            seed: seed as u64 + 1,
            programs: vec![Spec {
                es_bps: es,
                vbv_bits: vbv,
                fat: true,
                big: Some(45),
                switch: Some(20),
                calm: true,
            }],
        });
        let what = format!("{rate} bit/s");
        assert_clean(&what, &f, rate == 38_800_000);
        let (s, gap) = f.stats[0];
        assert!(gap > 50 * MS && gap <= 100 * MS, "{what}: PCR gap {gap}");
        assert_eq!(s.max_pcr_gap, Some(gap), "{what}");
        assert_eq!((s.pmt_switches, s.video_sent_late), (1, 0), "{what}");
        assert_eq!(f.pmt_versions[0], vec![0, 1], "{what}");
    }
}

/// Six programs at the rates of a full carrier, every PMT two packets, three of them
/// switched, a picture of 97 % of the buffer in each.
#[test]
fn six_programs() {
    for seed in 1..=3u64 {
        let f = run(&Run {
            rate: 38_800_000,
            pcr_ms: 30,
            seconds: 6,
            seed,
            programs: (0..6)
                .map(|i| Spec {
                    es_bps: 5_400_000,
                    vbv_bits: 112 * 16_384,
                    fat: true,
                    big: Some(45 + 15 * (i % 3)),
                    switch: (i % 2 == 0).then_some(20 + 3 * i),
                    calm: true,
                })
                .collect(),
        });
        assert_clean(&format!("seed {seed}"), &f, true);
        for (i, (s, gap)) in f.stats.iter().enumerate() {
            assert!(*gap <= 30 * MS, "seed {seed}, program {i}: PCR gap {gap}");
            assert_eq!(s.video_sent_late, 0, "seed {seed}, program {i}");
            assert_eq!(s.pmt_switches, u64::from(i % 2 == 0));
        }
    }
}

/// Eighteen and forty programs on one carrier: the tables' budget follows them (their PMTs
/// alone are 90 and 200 kbit/s), every PMT within 400 ms and the MGT within 150 ms, each
/// program's TBsys within 512 bytes, each PCR within its interval.
#[test]
fn eighteen_and_forty_programs() {
    for (n, es, vbv, fat) in [
        (18u16, 1_500_000, 60 * 16_384, true),
        (40, 600_000, 24 * 16_384, false),
    ] {
        let f = run(&Run {
            rate: 38_800_000,
            pcr_ms: 30,
            seconds: 5,
            seed: u64::from(n),
            programs: (0..usize::from(n))
                .map(|i| Spec {
                    es_bps: es,
                    vbv_bits: vbv,
                    fat,
                    big: (i % 5 == 0).then_some(60),
                    switch: (i % 9 == 4).then_some(20),
                    calm: true,
                })
                .collect(),
        });
        let what = format!("{n} programs");
        assert_clean(&what, &f, true);
        for (i, (s, gap)) in f.stats.iter().enumerate() {
            assert!(*gap <= 30 * MS, "{what}, program {i}: PCR gap {gap}");
            assert_eq!(s.video_sent_late, 0, "{what}, program {i}");
        }
    }
}

/// FOUND by this harness, 2026-12-02, and open. SPEC §6.6: "The first byte of every video
/// PES leaves the mux no later than the largest DTS already sent on its PID" (the modulator
/// drops the carrier otherwise, §10.5). An access unit that carries a PMT switch
/// (`Mux::pmt_at` with `Stream::Video`) waits until the PMT is valid, which is the PMT's way
/// through Bsys at 80 kbit/s: 18 ms a packet. Meanwhile the mux holds the PID's repeats too
/// (`ProgramStats::repeats_held_for_switch`: a repeat of the old stream would go under the
/// new PMT). A stream with its buffer's lead (hundreds of ms) does not notice. A stream with
/// none does: after a picture of 97 % of the buffer every picture arrives a few ms before
/// its decoding time, and the one held for the switch starts 9 to 10 ms after the decoding
/// time before it.
///
/// The server ties a video PMT switch to the first access unit of a new stream, which comes
/// with its buffer's lead, so this needs a caller the server is not; the mux's API allows it.
#[test]
#[ignore = "open: a video PMT switch on a stream with no lead in its buffer runs the PID dry (SPEC §6.6)"]
fn a_pmt_switch_on_a_stream_with_no_lead_runs_its_pid_dry() {
    let f = run(&Run {
        rate: 38_800_000,
        pcr_ms: 30,
        seconds: 6,
        seed: 1,
        programs: (0..6)
            .map(|i| Spec {
                es_bps: 5_400_000,
                vbv_bits: 112 * 16_384,
                fat: true,
                big: Some(30 + 15 * (i % 3)),
                switch: (i % 2 == 0).then_some(50 + 7 * i),
                calm: false,
            })
            .collect(),
    });
    assert_eq!(
        f.report.count(Rule::EqamVideoDry),
        0,
        "{}",
        f.report.details()
    );
}
