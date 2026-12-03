//! A passed MPEG-2 stream's delivery, planned by the gate (`delivery::Planner`) and replayed
//! through the multiplexer and the independent checker (`tb-ts-verify`).
//!
//! The stream is synthetic, shaped after the plant's DVD stream (720×480i, 6 Mbit/s CBR,
//! vbv_buffer_size the Main level's largest, vbv_delay coded, closed groups of 12 and a few
//! of 3 with two I pictures close together; measured 2026-12-01): picture sizes from a seeded
//! generator held by the VBV of H.262 Annex C.3.1 at bit_rate, its buffer run close to full,
//! and the vbv_delay values that schedule gives. No content of the DVD is here.
//!
//! What was measured on the plant with the gate's delivery before 2026-12-01 (each group at
//! the least rate that stays within a frame period of the ceiling's): the stream's PES began
//! as little as 4.5 ms before the largest DTS sent before them (the modulator drops the
//! carrier at 0 for a stream at its cap), up to 84 ms later than the stream's own schedule.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::cast_possible_wrap,
    missing_docs,
    reason = "tests"
)]

use tb_m2v_syntax::PicType;
use tb_m2v_syntax::headers::{PicInfo, SeqInfo, write_headers, write_skip_slices};
use tb_m2v_syntax::profile::{Profile, SeqConfig, check as seq_check};
use tb_passthrough::delivery::{
    DRY_MARGIN, Planned, Planner, Unit, packets_sent, pcr_loss, ticks_for, ts_rate_for,
};

const HZ: i64 = 27_000_000;
const FRAME: i64 = 900_900;
const RATE: u64 = 6_000_000;
const VBV: u64 = 112 * 16_384;
const D: i64 = (VBV as i64) * HZ / RATE as i64;
const PCR_MS: u64 = 30;

/// One picture of the synthetic stream.
#[derive(Debug, Clone, Copy)]
struct Pic {
    ty: PicType,
    /// Bytes of its access unit.
    bytes: usize,
    /// Its decoding time, ticks.
    dts: i64,
    /// vbv_delay, ticks (H.262 Annex C.3.1 at bit_rate).
    tau: i64,
    /// The first of a group.
    key: bool,
}

/// A seeded generator (a 64-bit LCG): the same stream every run.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// `n` pictures from DTS `t0`: groups of 12 (I, then P B B three times, then B B, in decoding
/// order), every 9th group a group of 3 with a heavy I picture (the next group's I picture as
/// heavy), sizes about the plant stream's (I 50 to 84 kB, P 28 to 40 kB, B 12 to 20 kB), each
/// held within the VBV at bit_rate: no underflow (a picture all in the buffer at its DTS) and
/// no overflow (vbv_buffer_size), the buffer starting 270 ms full. vbv_delay is then the
/// buffer's fullness at the picture's DTS over bit_rate.
fn stream(n: usize, t0: i64, seed: u64) -> Vec<Pic> {
    stream_with(n, t0, seed, 69_000.0)
}

/// [`stream`] with the heavy I pictures from `heavy` bytes (to 15 kB more).
fn stream_with(n: usize, t0: i64, seed: u64, heavy_i: f64) -> Vec<Pic> {
    let mut r = Lcg(seed);
    let per_frame = (RATE as f64) * 1001.0 / 30_000.0; // bits a frame period brings
    let mut occ = 0.27 * RATE as f64; // bits in the buffer before the first removal
    let mut out = Vec::with_capacity(n);
    let mut k = 0usize; // position in the group
    let mut group = 0usize;
    let mut len = 12;
    while out.len() < n {
        if k == len {
            k = 0;
            group += 1;
            len = if group.is_multiple_of(9) { 3 } else { 12 };
        }
        let heavy = group % 9 <= 1;
        let ty = match k {
            0 => PicType::I,
            _ if len == 3 => PicType::B,
            _ if k % 3 == 1 && k < 10 => PicType::P,
            _ => PicType::B,
        };
        let want = match ty {
            PicType::I if heavy => heavy_i + 15_000.0 * r.next(),
            PicType::I => 50_000.0 + 25_000.0 * r.next(),
            PicType::P => 28_000.0 + 12_000.0 * r.next(),
            _ => 12_000.0 + 8_000.0 * r.next(),
        } * 8.0;
        // within the VBV: the picture is all in the buffer at its DTS, and the buffer never
        // holds more than vbv_buffer_size when the next picture's DTS comes
        let lo = (occ + per_frame - VBV as f64).max(8.0 * 2_000.0);
        let hi = occ - 8.0 * 1_000.0;
        let bits = want.clamp(lo, hi.max(lo));
        let bytes = (bits / 8.0) as usize;
        let dts = t0 + out.len() as i64 * FRAME;
        out.push(Pic {
            ty,
            bytes,
            dts,
            tau: (occ / RATE as f64 * HZ as f64) as i64,
            key: k == 0,
        });
        occ = occ - (bytes * 8) as f64 + per_frame;
        k += 1;
    }
    out
}

/// The groups of a stream, by index.
fn groups(pics: &[Pic]) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    let mut from = 0;
    for (i, p) in pics.iter().enumerate().skip(1) {
        if p.key {
            out.push(from..i);
            from = i;
        }
    }
    out.push(from..pics.len());
    out
}

fn units(pics: &[Pic]) -> Vec<Unit> {
    pics.iter()
        .map(|p| Unit {
            bytes: p.bytes,
            dts: p.dts,
        })
        .collect()
}

/// The stream's own schedule (`VideoGate::own_schedule`): its first byte at `DTS − τ`.
fn own(pics: &[Pic]) -> Vec<Option<i64>> {
    pics.iter().map(|p| Some(p.dts - p.tau)).collect()
}

/// The ceiling's transport rate for the stream (its bit_rate, 29.97 Hz).
fn ceiling() -> u64 {
    ts_rate_for(RATE, 30_000, 1001, PCR_MS)
}

/// Each unit's start when the run is delivered as early as possible at `rate` from `carry`
/// (tb-mux's arithmetic, as `delivery`'s model).
fn asap(carry: i64, units: &[Unit], rate: u64) -> Vec<i64> {
    let payload = rate - pcr_loss(PCR_MS);
    let mut end = carry;
    units
        .iter()
        .map(|u| {
            let from = end.max(u.dts - D);
            end = from + ticks_for(packets_sent(u.bytes), payload);
            from
        })
        .collect()
}

/// The run planned from group `entry` on: (the start at the switch, each group's plan).
fn plan(pics: &[Pic], entry: usize) -> (i64, Vec<(std::ops::Range<usize>, Planned)>) {
    let gs = groups(pics);
    let link = (D, PCR_MS);
    let mut out = Vec::new();
    let g0 = gs[entry].clone();
    let (at, first) = Planner::enter(
        &units(&pics[g0.clone()]),
        &own(&pics[g0.clone()]),
        link,
        ceiling(),
        FRAME,
    )
    .unwrap();
    let mut p = Planner::default();
    p.commit(&first);
    out.push((g0, first));
    for g in gs[entry + 1..gs.len() - 1].iter().cloned() {
        let x = p
            .plan(
                &units(&pics[g.clone()]),
                &own(&pics[g.clone()]),
                link,
                ceiling(),
                FRAME,
            )
            .unwrap();
        p.commit(&x);
        out.push((g, x));
    }
    (at, out)
}

/// `dry` of every PES after the first of the run: its start less the largest DTS before it.
fn dry(pics: &[Pic], starts: &[(usize, i64)]) -> Vec<i64> {
    let mut last: Option<i64> = None;
    let mut out = Vec::new();
    for &(i, s) in starts {
        if let Some(l) = last {
            out.push(s - l);
        }
        last = Some(last.map_or(pics[i].dts, |l| l.max(pics[i].dts)));
    }
    out
}

fn pct(v: &[i64], q: f64) -> f64 {
    let mut s = v.to_vec();
    s.sort_unstable();
    let k = ((s.len() as f64 - 1.0) * q).round() as usize;
    s[k] as f64 / 27_000.0
}

/// `dry` of the run's PES (the plan before 2026-12-01, the plan, delivery as early as
/// possible at the ceiling) and the starts less the own schedule (before, now), ticks, after
/// checking the plan's invariants: no access unit begins later than in the delivery planned
/// before (`today`), none before `DTS − D`, no group above the ceiling; every PES begins
/// `DRY_MARGIN` before the largest DTS before it wherever delivery at the ceiling allows it
/// (and else no later than there), and no later than the stream's own schedule wherever the
/// ceiling allows that.
struct Dist {
    before: Vec<i64>,
    now: Vec<i64>,
    best: Vec<i64>,
    own_before: Vec<i64>,
    own_now: Vec<i64>,
}

fn check_plan(pics: &[Pic]) -> Dist {
    let (at, plan) = plan(pics, 3);
    let cap = ceiling();
    let mut new = Vec::new();
    let mut old = Vec::new();
    let mut own_late = Vec::new();
    for (g, p) in &plan {
        assert!(p.ts <= cap, "group {g:?}: {} above {cap}", p.ts);
        // (a group today's delivery could not carry, which the gate refused before: the plan
        // carries it from an earlier end)
        let today = p.today.clone().unwrap_or_else(|| p.starts.clone());
        for (k, i) in g.clone().enumerate() {
            let (s, t) = (p.starts[k], today[k]);
            assert!(
                s <= t,
                "unit {i}: begins {} ms later than before",
                (s - t) / 27_000
            );
            assert!(s >= pics[i].dts - D, "unit {i} before DTS - D");
            new.push((i, s));
            old.push((i, t));
            own_late.push(s - (pics[i].dts - pics[i].tau));
        }
    }
    // as early as possible at the ceiling from the switch: what the margin can be at best
    let first = plan[0].0.start;
    let all = units(&pics[first..plan.last().unwrap().0.end]);
    let best = asap(at, &all, cap);
    let (dn, dold, dbest) = (
        dry(pics, &new),
        dry(pics, &old),
        dry(
            pics,
            &best
                .iter()
                .enumerate()
                .map(|(k, &s)| (first + k, s))
                .collect::<Vec<_>>(),
        ),
    );
    for (k, (&n, &b)) in dn.iter().zip(&dbest).enumerate() {
        assert!(
            n <= (-DRY_MARGIN).max(b),
            "PES {}: dry {:.1} ms, at the ceiling {:.1}",
            first + k + 1,
            n as f64 / 27e3,
            b as f64 / 27e3
        );
    }
    // the stream's own schedule, where the ceiling allows it
    for (k, &l) in own_late.iter().enumerate() {
        let i = first + k;
        let b = best[k] - (pics[i].dts - pics[i].tau);
        assert!(
            l <= b.max(0),
            "unit {i}: {:.1} ms after its own schedule",
            l as f64 / 27e3
        );
    }
    let late_old: Vec<i64> = old
        .iter()
        .map(|&(i, s)| s - (pics[i].dts - pics[i].tau))
        .collect();
    eprintln!(
        "dry ms, before: max {:.1} p99.9 {:.1} p99 {:.1}; now: max {:.1} p99.9 {:.1} p99 {:.1}; at the ceiling: max {:.1}",
        pct(&dold, 1.0),
        pct(&dold, 0.999),
        pct(&dold, 0.99),
        pct(&dn, 1.0),
        pct(&dn, 0.999),
        pct(&dn, 0.99),
        pct(&dbest, 1.0),
    );
    eprintln!(
        "start less the own schedule ms, before: p50 {:.1} max {:.1}; now: p50 {:.1} max {:.1}",
        pct(&late_old, 0.5),
        pct(&late_old, 1.0),
        pct(&own_late, 0.5),
        pct(&own_late, 1.0)
    );
    Dist {
        before: dold,
        now: dn,
        best: dbest,
        own_before: late_old,
        own_now: own_late,
    }
}

/// 200 s of the stream: before, its PES began as little as 42.7 ms before the largest DTS
/// before them (the plant's stream: 4.5 to 29.7 ms, with the late entry of `SPEC §9.4`), up to
/// 33 ms after its own schedule; now every one at least `DRY_MARGIN` before, and none after
/// its own schedule.
#[test]
fn the_plan_keeps_the_margin_and_the_own_schedule() {
    let d = check_plan(&stream(6_000, 10 * HZ, 7));
    let m = -(DRY_MARGIN as f64) / 27e3;
    assert!(pct(&d.before, 1.0) > m);
    assert!(pct(&d.now, 1.0) <= m);
    assert!(pct(&d.own_before, 1.0) > 30.0);
    assert!(pct(&d.own_now, 1.0) <= 0.0);
}

/// The invariants of `check_plan` (never later than before, never before `DTS − D`, never
/// above the ceiling, the margin and the own schedule wherever the ceiling allows them) on
/// streams of 16 seeds, from light to heavier than the ceiling can carry with the margin.
#[test]
fn the_invariants_hold_on_many_streams() {
    for seed in 1..=16u64 {
        let heavy = 55_000.0 + (seed as f64 * 1_700.0) % 28_000.0;
        check_plan(&stream_with(1_500, 10 * HZ, seed, heavy));
    }
}

/// Heavier pictures, where even delivery at the ceiling begins a PES within the margin: the
/// plan is as early as the ceiling, a frame period earlier than before.
#[test]
fn where_the_ceiling_cannot_keep_the_margin_the_plan_is_as_early_as_it() {
    let d = check_plan(&stream_with(6_000, 10 * HZ, 7, 75_000.0));
    assert!(pct(&d.best, 1.0) > -(DRY_MARGIN as f64) / 27e3);
    assert_eq!(pct(&d.now, 1.0), pct(&d.best, 1.0));
    assert!(pct(&d.before, 1.0) - pct(&d.now, 1.0) > 30.0);
}

/// The stream's own schedule is a valid VBV schedule (Annex C.3.1: every picture in the buffer
/// at its DTS, never more than vbv_buffer_size), which the generator holds by construction.
#[test]
fn the_synthetic_stream_keeps_its_own_vbv() {
    let pics = stream(6_000, 10 * HZ, 7);
    for w in pics.windows(2) {
        // the bits between two picture start codes enter at R(n) = d / (τ(n) − τ(n+1) + Δt)
        let span = w[0].tau - w[1].tau + (w[1].dts - w[0].dts);
        let r = (w[0].bytes * 8) as f64 * HZ as f64 / span as f64;
        assert!(r <= RATE as f64 * 1.001, "R(n) {r}");
        assert!(w[0].tau * RATE as i64 / HZ <= VBV as i64);
        assert!(w[0].tau * RATE as i64 / HZ >= (w[0].bytes * 8) as i64);
    }
}

// ---------------------------------------------------------------- through the multiplexer

mod replay {
    use super::*;
    use tb_mux::{
        AudioConfig, DryHistogram, Mpeg2Level, Mux, MuxConfig, Periods, ProgramConfig, ProgramKey,
        TsRate, VideoAu, VideoConfig, VideoReconfig, VideoTstd,
    };
    use tb_psip::build::{GuideConfig, build};
    use tb_psip::descriptor::Ac3Descriptor;
    use tb_psip::gps::{GpsSeconds, LeapSeconds};
    use tb_psip::lineup::*;
    use tb_psip::text::{Lang, Mss, ShortName};
    use tb_psip::version::Versions;
    use tb_ts::{Pid, Stc};
    use tb_ts_verify::{Options, Rule};

    const VPID: u16 = 0x31;
    const UNIX0: i64 = 1_795_660_000;

    fn lineup() -> Carrier {
        Carrier::new(
            0x0101,
            vec![Program {
                number: ProgramNumber::new(1).unwrap(),
                pmt_pid: EsPid::new(0x30).unwrap(),
                video: Video {
                    pid: EsPid::new(VPID).unwrap(),
                    codec: tb_psip::lineup::VideoCodec::Mpeg2,
                    captions: vec![],
                    leak_valid: true,
                },
                audio: vec![Audio {
                    pid: EsPid::new(0x34).unwrap(),
                    codec: AudioCodec::Ac3(Ac3Descriptor {
                        bit_rate_index: 10,
                        surround_mode: 0,
                        bsmod: 0,
                        acmod: 2,
                        max_channels: None,
                        rate_upper_limit: false,
                        mainid: 0,
                        priority: 1,
                        asvcflags: 0,
                        lang: Lang::ENG,
                    }),
                    audio_type: 0,
                    component_name: None,
                    max_channels: tb_psip::descriptor::MaxChannels::new(6).unwrap(),
                }],
                rating: None,
                channel: Channel {
                    number: ChannelNumber::new(50, 1).unwrap(),
                    short_name: ShortName::new("TB-1").unwrap(),
                    long_name: Some(Mss::eng("test")),
                    source_id: SourceId::new(1).unwrap(),
                    service_type: ServiceType::DigitalTv,
                    hidden: false,
                    hide_guide: false,
                    etm: EtmLocation::None,
                },
            }],
        )
        .unwrap()
    }

    fn seq() -> SeqInfo {
        let c = SeqConfig {
            width: 720,
            height: 480,
            fps_n: 30_000,
            fps_d: 1001,
            interlaced: true,
            aspect: 2,
            max_bitrate: RATE,
            vbv_bits: VBV,
            color: None,
        };
        SeqInfo {
            width: 720,
            height: 480,
            interlaced: true,
            par: seq_check(&c, Profile::Scte43Qam256).unwrap(),
        }
    }

    /// The access unit of picture `i` (`j` its place in its group): its headers (a sequence
    /// header and a GOP header at a group's first), its vbv_delay, skipped slices, padded to
    /// its size.
    fn au(p: &Pic, j: u64, base: u64, s: &SeqInfo) -> Vec<u8> {
        let pi = PicInfo {
            pic_type: p.ty,
            disp: base + j,
            time: base + j,
            tref_base: base,
            f_code: [[3; 2]; 2],
            tff: true,
            rff: false,
            frame_pred_frame_dct: true,
            intra_vlc_format: false,
            alt_scan: false,
            progressive_frame: false,
        };
        let mut data = Vec::new();
        write_headers(&mut data, s, &pi, p.key, p.key, &[]);
        write_skip_slices(&mut data, 45, 30, PicType::P, true);
        data.resize(data.len().max(p.bytes), 0);
        // vbv_delay: 16 bits after the picture start code, temporal_reference and type
        let k = data.windows(4).position(|w| w == [0, 0, 1, 0]).unwrap() + 4;
        let mut word = u32::from_be_bytes([data[k], data[k + 1], data[k + 2], data[k + 3]]);
        let v = (p.tau / 300).min(0xFFFE) as u32;
        word = (word & !(0xFFFF << 3)) | (v << 3);
        data[k..k + 4].copy_from_slice(&word.to_be_bytes());
        data
    }

    /// What one replay found: the checker's T-STD and modulator findings, the mux's counters
    /// and the `dry` of the passed stream's PES.
    struct Found {
        tstd: u64,
        dry_rule: u64,
        dropped: u64,
        late: u64,
        hist: DryHistogram,
        mb_waits: u64,
    }

    /// The plan from group 3 on through the mux at a 12 Mbit/s carrier, the grant the largest
    /// claim released and not over (the server's need); with `planned`, each access unit at
    /// its group's rate (`max_bps`) and the stream's buffers kept within its vbv_buffer_size,
    /// else as before 2026-12-01 (today's plan, at the grant). `boost` raises the grant for
    /// the last 2 s before the stream ends (the encoder's, before a switch out).
    fn run(pics: &[Pic], planned: bool, boost: u64) -> Found {
        let (at, plan) = plan(pics, 3);
        let stc0 = 1_000_000_000u64;
        let rate = TsRate::new(12_000_000).unwrap();
        let tstd = VideoTstd::mpeg2(Mpeg2Level::Main, VBV, RATE);
        let mut video = VideoConfig::new(Pid::new(VPID).unwrap(), &tstd, ceiling(), D as u64);
        if planned && let Some(mb) = video.mb.as_mut() {
            mb.within_bytes = Some(VBV / 8);
        }
        let mut m = Mux::new(MuxConfig {
            rate,
            stc0: Stc(stc0),
            programs: vec![ProgramConfig {
                key: ProgramKey(0),
                number: 1,
                video,
                audio: vec![AudioConfig::ac3(Pid::new(0x34).unwrap())],
                pcr_interval: 30 * 27_000,
            }],
            periods: Periods::default(),
            stt: None,
            queue_limit: 1024,
            token_depth: 2,
        })
        .unwrap();
        let leap = LeapSeconds(18);
        let tables = build(
            &lineup(),
            &[],
            &GuideConfig::default(),
            GpsSeconds::from_unix(UNIX0, leap).unwrap(),
            leap,
            &mut Versions::new(),
        )
        .unwrap();
        m.set_tables(&tables);
        let s = seq();
        // the access units, their claims (from, until, ts)
        let mut aus = Vec::new();
        let mut claims = Vec::new();
        for (g, p) in &plan {
            let base = g.start as u64;
            let ts = if planned {
                p.ts
            } else {
                p.today_ts.unwrap_or(p.ts)
            };
            for (j, i) in g.clone().enumerate() {
                let pic = &pics[i];
                let mut data = au(pic, j as u64, base, &s);
                let last = i + 1 == plan.last().unwrap().0.end;
                if last {
                    data.extend_from_slice(&[0, 0, 1, 0xB7]);
                }
                let pts = pic.dts + if pic.ty == PicType::B { 0 } else { 3 * FRAME };
                let mut r = None;
                if i == plan[0].0.start {
                    let mut x = VideoReconfig::new(&tstd, ceiling(), D as u64);
                    x.rate_bps = None;
                    let today_at = p.today.as_ref().map_or(at, |t| t[0]);
                    x.not_before = Some(Stc(stc0 + if planned { at } else { today_at } as u64));
                    if planned && let Some(mb) = x.mb.as_mut() {
                        mb.within_bytes = Some(VBV / 8);
                    }
                    r = Some(x);
                }
                aus.push(VideoAu {
                    data,
                    pts: Stc(stc0 + pts as u64),
                    dts: Stc(stc0 + pic.dts as u64),
                    keyframe: j == 0,
                    reconfig: r,
                    max_bps: planned.then_some(ts),
                });
            }
            // (the gate's claim, from the group's release (the hold, 2.85 s, before its first
            // DTS) to its end: the server's need is the largest claim released and not over)
            claims.push((pics[g.start].dts - 2_850 * 27_000, p.until, ts));
        }
        let end = pics[plan.last().unwrap().0.end - 1].dts;
        let mut next = 0;
        let mut granted = 0u64;
        let mut bytes = Vec::new();
        let mut dry = DryHistogram::new();
        let slots = rate.bps() * ((end / HZ) as u64 + 2) / 1504;
        for _ in 0..slots {
            let now = m.clock().stc(m.slot()).0;
            let t = now as i64 - stc0 as i64;
            while next < aus.len() && aus[next].dts.0 <= now + 27_000_000 {
                m.push_video(ProgramKey(0), aus[next].clone()).unwrap();
                next += 1;
            }
            let mut g = claims
                .iter()
                .filter(|c| c.0 <= t && t < c.1)
                .map(|c| c.2)
                .max()
                .unwrap_or(granted);
            if boost > 0 && t >= end - 2 * HZ {
                g += boost;
            }
            if g != granted && g > 0 {
                granted = g;
                m.set_video_rate(ProgramKey(0), g);
            }
            let (_, pkt) = m.next_slot();
            bytes.extend_from_slice(&pkt.0);
            if let Some((a, b)) = m.take_dry_histograms(ProgramKey(0)) {
                dry.merge(&a);
                dry.merge(&b);
            }
        }
        let report = tb_ts_verify::check(
            &bytes,
            &Options {
                rate: Some(rate.bps() as f64),
                ..Options::default()
            },
        );
        let st = m.program_stats(ProgramKey(0)).unwrap();
        Found {
            tstd: report.count(Rule::TstdMbOverflow) + report.count(Rule::TstdEbUnderflow),
            dry_rule: report.count(Rule::EqamVideoDry),
            dropped: st.video_dropped + st.resync_dropped,
            late: st.video_sent_late,
            hist: dry,
            mb_waits: st.mb_waits,
        }
    }

    /// 30 s of the stream through the mux, the plan of today and the plan with dues: the
    /// independent T-STD finds nothing, no access unit is late or dropped, and the planned
    /// stream's every PES begins at least `DRY_MARGIN` before the largest DTS before it
    /// (today's: within it). With the grant raised 3 Mbit/s for the last 2 s (the encoder's,
    /// before a switch out) the planned stream leaves as it did.
    #[test]
    fn the_planned_stream_through_the_mux() {
        let pics = stream(1_000, 3 * HZ, 7);
        let f = run(&pics, true, 0);
        assert_eq!((f.tstd, f.dry_rule, f.dropped, f.late), (0, 0, 0, 0));
        let worst = f.hist.worst().unwrap();
        eprintln!(
            "mux, planned: {} PES, worst dry {:.1} ms, 1st percentile margin {:.1} ms, \
             MBn waits {}",
            f.hist.count(),
            worst as f64 / 27e3,
            f.hist.margin_quantile(0.01).unwrap() as f64 / 27e3,
            f.mb_waits
        );
        assert!(worst <= -DRY_MARGIN, "{worst}");
        let b = run(&pics, true, 3_000_000);
        assert_eq!((b.tstd, b.dry_rule, b.dropped, b.late), (0, 0, 0, 0));
        assert_eq!(b.hist, f.hist);
        let t = run(&pics, false, 0);
        assert_eq!((t.tstd, t.dropped, t.late), (0, 0, 0));
        eprintln!(
            "mux, before: worst dry {:.1} ms, 1st percentile margin {:.1} ms",
            t.hist.worst().unwrap() as f64 / 27e3,
            t.hist.margin_quantile(0.01).unwrap() as f64 / 27e3
        );
        assert!(t.hist.worst().unwrap() < 0);
    }
}
