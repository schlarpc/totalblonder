//! The worker's output through the server's own H.264 cable verifier (`tb_h264::verify`),
//! group by group, with the decoding and presentation times the client computed: no
//! blocking finding in any group, for each format in use, before and after rate changes.
//!
//! One rule cannot be met by libx264 truthfully, and is expected (listed in [`EXPECTED`],
//! with why); any other blocking finding fails the test. (No NAL HRD is `HRD-PARAMS`, which
//! is advisory: the verifier tests the CPB with SCTE 128-1 Table 10's schedule.)
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

mod common;

use common::*;
use tb_encoder_client::AccessUnit;
use tb_encoder_client::proto::params::{FrameRate, RateCap, Scan};
use tb_h264::au::Assembler;
use tb_h264::nal::{Nal, split_annex_b};
use tb_h264::rules::Rule;
use tb_h264::verify::{AuTiming, Config, Verifier};

/// Rules the stream breaks on purpose, by the verifier's strict reading:
///
/// - `VUI-CHROMA-LOC`: libx264 writes `chroma_loc_info_present_flag` only for
///   `chroma_sample_loc_type` 1 to 5. The pictures are sited as MPEG-2 4:2:0 (type 0, which
///   is also what an absent element means), so signaling a type x264 can write would be
///   false.
const EXPECTED: [&str; 1] = ["VUI-CHROMA-LOC"];

fn expected(r: Rule) -> bool {
    EXPECTED.contains(&r.info().id)
}

/// Feeds every access unit, with its own DTS and PTS (27 MHz), group by group (a group starts
/// at an IDR picture); returns the blocking findings that are not expected, and every
/// expected rule seen.
fn verify(aus: &[AccessUnit], field_ticks: i64) -> (Vec<String>, Vec<&'static str>) {
    let mut asm = Assembler::new();
    let mut assembled = Vec::new();
    for au in aus {
        let (nals, _) = split_annex_b(&au.data);
        for n in nals {
            assembled.extend(asm.push(Nal::new(n.to_vec()).unwrap()));
        }
    }
    assembled.extend(asm.finish());
    assert_eq!(
        assembled.len(),
        aus.len(),
        "access units as the verifier cuts them"
    );
    let mut v = Verifier::new(Config {
        field_ticks: Some(field_ticks),
        ..Config::default()
    });
    let (mut bad, mut seen) = (Vec::new(), Vec::new());
    let mut judge = |verdict: tb_h264::verify::GroupVerdict| {
        for f in verdict.blocking() {
            if expected(f.rule) {
                if !seen.contains(&f.rule.info().id) {
                    seen.push(f.rule.info().id);
                }
            } else {
                bad.push(format!("{} AU {}: {}", f.citation(), f.au, f.message));
            }
        }
    };
    for (k, (a, ours)) in assembled.iter().zip(aus).enumerate() {
        if k > 0 && ours.idr {
            judge(v.end_group(Some(ours.dts * 300)));
        }
        let _ = v.push(
            a,
            AuTiming {
                dts: ours.dts * 300,
                pts: ours.pts * 300,
            },
        );
    }
    judge(v.end_group(None));
    (bad, seen)
}

fn case(w: u32, h: u32, rate: FrameRate, scan: Scan, bps: u64, frames: u64, origin_27: i64) {
    let mut p = params(w, h, rate, scan, bps);
    let low = RateCap::with_standard_delay(bps / 3);
    p.crf = 12;
    let mut e = open(config(), p);
    let src = Source::new(w, h);
    let r = run(
        &mut e,
        &src,
        frames,
        grid(rate, origin_27),
        |_| Vec::new(),
        |i, e, _| {
            if i == frames / 3 {
                e.set_rate(low).unwrap();
            } else if i == 2 * frames / 3 {
                e.set_rate(RateCap::with_standard_delay(bps)).unwrap();
            }
        },
    );
    let (n, d) = rate.rational();
    let field_ticks = 27_000_000 * i64::from(d) / i64::from(n) / 2;
    let (bad, seen) = verify(&r.aus, field_ticks);
    eprintln!("{w}x{h} {scan:?}: expected findings seen: {seen:?}");
    assert!(bad.is_empty(), "{w}x{h} {scan:?}:\n{}", bad.join("\n"));
}

#[test]
fn hd_1080i_passes_the_cable_verifier() {
    case(
        1920,
        1080,
        FrameRate::Fps29_97,
        Scan::InterlacedTff,
        12_000_000,
        60,
        0,
    );
}

#[test]
fn hd_1080p30_passes_the_cable_verifier() {
    case(
        1920,
        1080,
        FrameRate::Fps29_97,
        Scan::Progressive,
        10_000_000,
        60,
        0,
    );
}

#[test]
fn hd_720p60_passes_the_cable_verifier() {
    case(
        1280,
        720,
        FrameRate::Fps59_94,
        Scan::Progressive,
        8_000_000,
        120,
        1_234_567,
    );
}

#[test]
fn sd_480i_passes_the_cable_verifier() {
    case(
        704,
        480,
        FrameRate::Fps29_97,
        Scan::InterlacedTff,
        3_000_000,
        60,
        0,
    );
    case(
        704,
        480,
        FrameRate::Fps29_97,
        Scan::InterlacedBff,
        3_000_000,
        60,
        0,
    );
}
