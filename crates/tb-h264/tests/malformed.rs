//! Untrusted input: truncated streams, flipped bits, random bytes, hostile lengths and
//! Exp-Golomb values. Nothing may panic, and every run must end; errors are values.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "tests"
)]

mod common;

use tb_h264::au::Assembler;
use tb_h264::nal::{AnnexBSplitter, AvcConfig, Nal, split_annex_b, split_length_prefixed};
use tb_h264::order::{OrderKey, PictureClock};
use tb_h264::pps::Pps;
use tb_h264::sei::{BufferingPeriod, PicTiming, RecoveryPoint, T35, split_sei};
use tb_h264::slice::SliceHeader;
use tb_h264::sps::Sps;
use tb_h264::verify::{AuTiming, Config, Verifier};
use tb_h264::write::{Repackage, repackage};

/// xorshift64*: a fixed sequence, so failures repeat.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// The whole pipeline on arbitrary bytes, fed in chunks of the given sizes.
fn run(stream: &[u8], rng: &mut Rng) {
    let mut sp = AnnexBSplitter::new(1 << 20);
    let mut nals = Vec::new();
    let mut errs = Vec::new();
    let mut pos = 0;
    while pos < stream.len() {
        let n = 1 + rng.below(4096);
        let end = (pos + n).min(stream.len());
        sp.push(&stream[pos..end], &mut nals, &mut errs);
        pos = end;
    }
    sp.finish(&mut nals, &mut errs);
    let mut asm = Assembler::new();
    let mut aus = Vec::new();
    for n in nals {
        // every parser on every NAL unit, directly
        if let Ok(rbsp) = n.rbsp() {
            let _ = Sps::parse(&rbsp);
            let _ = SliceHeader::peek(&rbsp);
            let _ = split_sei(&rbsp).map(|m| {
                for msg in m {
                    let _ = T35::parse(&msg.payload);
                    let _ = RecoveryPoint::parse(&msg.payload);
                    if let Some(sps) = asm.parameter_sets().sps(0) {
                        let _ = PicTiming::parse(&msg.payload, sps);
                        let _ = BufferingPeriod::parse(&msg.payload, |_| Some(sps.as_ref()));
                    }
                }
            });
            if let Some(sps) = asm.parameter_sets().sps(0) {
                let _ = Pps::parse(&rbsp, sps);
            }
        }
        aus.extend(asm.push(n));
    }
    aus.extend(asm.finish());
    let mut v = Verifier::new(Config::default());
    let mut clock = PictureClock::new(450_450, 4, 0);
    let keys: Vec<OrderKey> = aus.iter().filter_map(OrderKey::of).collect();
    let _ = clock.stamp_run(&keys);
    let mut out = Vec::new();
    for (k, au) in aus.iter().enumerate() {
        let t = k as i64 * 900_900;
        v.push(
            au,
            AuTiming {
                dts: t,
                pts: t + 1_801_800,
            },
        );
        if k % 7 == 6 {
            let _ = v.end_group(Some(t + 900_900));
        }
        out.clear();
        repackage(
            au,
            &Repackage {
                insert_aud: true,
                parameter_sets: &[],
            },
            &mut out,
        );
    }
    let _ = v.end_group(None);
}

const FIXTURES: [&str; 7] = [
    "sd_ibbp_hrd.264",
    "hd1080i_mbaff.264",
    "hd1080i_mbaff_poc_mismatch.264",
    "sd_23976p.264",
    "sd_opengop.264",
    "hd720p_baseline.264",
    "cif_baseline.264",
];

#[test]
fn truncated_streams() {
    let mut rng = Rng(1);
    for name in FIXTURES {
        let data = common::read(name);
        for _ in 0..12 {
            let cut = rng.below(data.len());
            run(&data[..cut], &mut rng);
        }
        // the head of every NAL unit cut at every length (headers are short)
        let (nals, _) = split_annex_b(&data);
        for n in nals.iter().take(12) {
            for cut in 1..n.len().min(48) {
                let mut s = vec![0, 0, 0, 1];
                s.extend_from_slice(&n[..cut]);
                run(&s, &mut rng);
            }
        }
    }
}

#[test]
fn flipped_bits() {
    let mut rng = Rng(2);
    for name in FIXTURES {
        let data = common::read(name);
        for _ in 0..24 {
            let mut d = data.clone();
            for _ in 0..1 + rng.below(16) {
                // flip bits in the first bytes of NAL units more often: that is where the
                // headers are
                let at = if rng.below(2) == 0 {
                    rng.below(d.len())
                } else {
                    let (nals, _) = split_annex_b(&data);
                    let n = nals[rng.below(nals.len())];
                    let off = n.as_ptr() as usize - data.as_ptr() as usize;
                    (off + rng.below(n.len().min(40))).min(d.len() - 1)
                };
                d[at] ^= 1 << rng.below(8);
            }
            run(&d, &mut rng);
        }
    }
}

#[test]
fn random_bytes() {
    let mut rng = Rng(3);
    for round in 0..300 {
        let len = rng.below(4000);
        let mut d: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        // sprinkle start codes and plausible NAL headers
        for _ in 0..rng.below(40) {
            let at = rng.below(d.len().max(1));
            let hdr = [0x67u8, 0x68, 0x65, 0x41, 0x01, 0x06, 0x09, 0x0A, 0x0C][rng.below(9)];
            let ins = [0, 0, 1, hdr];
            if at <= d.len() {
                d.splice(at..at, ins);
            }
        }
        if round % 3 == 0 {
            // a valid SPS and PPS first, so slice headers get parsed
            let mut s = Vec::new();
            let fx = common::read("sd_ibbp_hrd.264");
            s.extend_from_slice(&fx[..fx.len().min(60)]);
            s.extend(d);
            d = s;
        }
        run(&d, &mut rng);
    }
}

#[test]
fn hostile_lengths() {
    let mut rng = Rng(4);
    for _ in 0..500 {
        let len = rng.below(64);
        let d: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        for size in [1u8, 2, 3, 4, 0, 7] {
            let _ = split_length_prefixed(&d, size);
        }
        let _ = AvcConfig::parse(&d);
        let mut rec = vec![1, 100, 0, 30, 0xFF, 0xE0 | (rng.below(32) as u8)];
        rec.extend_from_slice(&d);
        let _ = AvcConfig::parse(&rec);
    }
    // lengths that claim more than there is, up to 2^32 − 1
    assert!(split_length_prefixed(&[0xFF, 0xFF, 0xFF, 0xFF, 0x09], 4).is_err());
    assert!(AvcConfig::parse(&[1, 100, 0, 30, 0xFF, 0xE1, 0xFF, 0xFF, 0x67]).is_err());
    // SEI sizes coded with long runs of 0xFF
    let mut sei = vec![0x05];
    sei.extend(std::iter::repeat_n(0xFF, 100_000));
    assert!(split_sei(&sei).is_err());
}

/// An SPS with the largest value every ue(v) can carry where the syntax lets it.
#[test]
fn hostile_exp_golomb_values() {
    let mut b = common::Bits::default();
    // profile 100, level 40, sps id 0
    b.u(8, 100).u(8, 0).u(8, 40).ue(0);
    // chroma_format_idc 1, depths 0, flags 0
    b.ue(1).ue(0).ue(0).bit(false).bit(false);
    // log2_max_frame_num_minus4 12, POC type 1 with the largest cycle
    b.ue(12).ue(1).bit(false).se(i32::MAX).se(-i32::MAX).ue(255);
    for _ in 0..255 {
        b.se(i32::MAX);
    }
    b.ue(16)
        .bit(false)
        .ue(1054)
        .ue(1054)
        .bit(true)
        .bit(true)
        .bit(false);
    // VUI with HRD of 32 schedules at the top of the range
    b.bit(true);
    b.bit(false).bit(false).bit(false).bit(false);
    b.bit(true).u(32, 1).u(32, 60000).bit(true);
    b.bit(true).ue(31).u(4, 15).u(4, 15);
    for k in 0..32u32 {
        b.ue(u32::MAX - 64 + 2 * k)
            .ue(u32::MAX - 64 + 2 * k)
            .bit(true);
    }
    b.u(5, 31).u(5, 31).u(5, 31).u(5, 31);
    b.bit(false).bit(false).bit(true).bit(false);
    let nal = b.nal(0x67);
    let sps = Sps::parse(&Nal::new(nal.clone()).unwrap().rbsp().unwrap()).unwrap();
    assert_eq!(sps.pic_width_in_mbs, 1055);
    let h = sps.nal_hrd().unwrap();
    assert_eq!(h.schedules.len(), 32);
    // A stream of pictures under this SPS: POC type 1 arithmetic with the largest offsets.
    let mut stream = Vec::new();
    tb_h264::write::put_annex_b(&nal, true, &mut stream);
    let mut p = common::Bits::default();
    p.ue(0)
        .ue(0)
        .bit(false)
        .bit(false)
        .ue(0)
        .ue(0)
        .ue(0)
        .bit(false)
        .u(2, 0)
        .se(0)
        .se(0)
        .se(0);
    p.bit(false).bit(false).bit(false);
    tb_h264::write::put_annex_b(&p.nal(0x68), true, &mut stream);
    for k in 0..40u32 {
        let mut s = common::Bits::default();
        // P slices with frame_num alternating at the extremes, so FrameNumOffset grows
        let fnum: u32 = if k % 2 == 0 { 65535 } else { 0 };
        s.ue(0)
            .ue(if k == 0 { 2 } else { 0 })
            .ue(0)
            .u(16, u64::from(fnum));
        if k == 0 {
            s.ue(0);
        }
        s.se(i32::MAX); // delta_pic_order_cnt[0]
        if k != 0 {
            s.bit(false).bit(false);
        }
        if k == 0 {
            s.bit(false).bit(false);
        } else {
            s.bit(false);
        }
        s.se(0).u(8, 0xAA);
        let t = if k == 0 { 0x65 } else { 0x41 };
        tb_h264::write::put_annex_b(&s.nal(t), false, &mut stream);
    }
    let mut rng = Rng(5);
    run(&stream, &mut rng);
    let aus = common::assemble(&stream);
    assert!(
        aus.iter()
            .any(|a| a.picture.as_ref().is_some_and(|p| !p.poc.in_range()))
    );
}

#[test]
fn bounded_buffers() {
    // a stream of one endless NAL unit: the splitter drops it and stays bounded
    let mut sp = AnnexBSplitter::new(4096);
    let mut out = Vec::new();
    let mut errs = Vec::new();
    sp.push(&[0, 0, 1, 0x65], &mut out, &mut errs);
    for _ in 0..10_000 {
        sp.push(&[0x5A; 1000], &mut out, &mut errs);
    }
    sp.finish(&mut out, &mut errs);
    assert!(out.is_empty());
    assert_eq!(errs.len(), 1);
    // an access unit of very many slices is cut at MAX_NALS_PER_AU
    let mut asm = Assembler::new();
    let mut aus = 0;
    for _ in 0..20_000 {
        if asm
            .push(Nal::new(vec![0x0C, 0xFF, 0x80]).unwrap())
            .is_some()
        {
            aus += 1;
        }
    }
    assert!(aus >= 2);
}
