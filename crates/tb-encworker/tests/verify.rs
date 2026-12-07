//! The worker's output through the server's own H.264 cable verifier (`tb_h264::verify`),
//! group by group, with the decoding and presentation times the client computed: no
//! blocking finding in any group, for each format in use, before and after rate changes.
//!
//! One rule cannot be met by libx264 truthfully, and is expected (listed in
//! `common::EXPECTED`, with why); any other blocking finding fails the test. (No NAL HRD is
//! `HRD-PARAMS`, which is advisory: the verifier tests the CPB with SCTE 128-1 Table 10's
//! schedule.)
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

mod common;

use common::*;
use tb_encoder_client::proto::params::{FrameRate, Preset, RateCap, Scan};

fn case(w: u32, h: u32, rate: FrameRate, scan: Scan, bps: u64, frames: u64, origin_27: i64) {
    case_at(Preset::Veryfast, w, h, rate, scan, bps, frames, origin_27);
}

#[allow(clippy::too_many_arguments, reason = "a test's case")]
fn case_at(
    preset: Preset,
    w: u32,
    h: u32,
    rate: FrameRate,
    scan: Scan,
    bps: u64,
    frames: u64,
    origin_27: i64,
) {
    let mut p = params(w, h, rate, scan, bps);
    p.preset = preset;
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
    let at = format!("{} {w}x{h} {scan:?}", preset.name());
    eprintln!("{at}: expected findings seen: {seen:?}");
    assert!(bad.is_empty(), "{at}:\n{}", bad.join("\n"));
}

/// The fastest preset, which turns off every tool x264 would otherwise say High by (it wrote
/// Constrained Baseline before the worker turned the 8x8 transform on), on the server's four
/// formats.
#[test]
fn ultrafast_passes_the_cable_verifier() {
    let fps = FrameRate::Fps29_97;
    let i = Scan::InterlacedTff;
    let p = Scan::Progressive;
    let u = Preset::Ultrafast;
    case_at(u, 1920, 1080, fps, i, 12_000_000, 60, 0);
    case_at(u, 1920, 1080, fps, p, 10_000_000, 60, 0);
    case_at(
        u,
        1280,
        720,
        FrameRate::Fps59_94,
        p,
        8_000_000,
        120,
        1_234_567,
    );
    case_at(u, 704, 480, fps, i, 3_000_000, 60, 0);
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
