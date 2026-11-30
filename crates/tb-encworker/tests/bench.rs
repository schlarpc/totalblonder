//! Encode speed of one session: pictures per second as fast as it goes, and the CPU the
//! worker spends per second of video (cores per session at real time). `#[ignore]`d: it
//! measures, and it takes a minute. Run it in a release build on the machine of interest:
//!
//! ```text
//! nix develop -c cargo test --release -p tb-encworker --test bench -- --ignored --nocapture
//! ```
//!
//! `TB_BENCH_SECS` sets the seconds of video per case (default 10). The CPU time is the
//! workers' (this process's reaped children, from `/proc/self/stat`), so nothing else may
//! run children meanwhile: the cases run one after the other in one test.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "tests: the table is the report"
)]

mod common;

use std::time::{Duration, Instant};

use common::*;
use tb_encoder_client::proto::params::{FrameRate, Preset, Scan};

/// CPU seconds of this process's reaped children (`cutime + cstime`, in USER_HZ = 100).
fn children_cpu() -> f64 {
    let s = std::fs::read_to_string("/proc/self/stat").unwrap();
    let rest = &s[s.rfind(')').unwrap() + 2..];
    let f: Vec<&str> = rest.split(' ').collect();
    // fields 16 and 17 of stat(5), counted from 1 with pid; `rest` starts at field 3
    let cutime: f64 = f[13].parse().unwrap();
    let cstime: f64 = f[14].parse().unwrap();
    (cutime + cstime) / 100.0
}

#[test]
#[ignore = "measures; run by hand in release"]
fn encode_speed() {
    let secs: u64 = std::env::var("TB_BENCH_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(10);
    let cases = [
        (
            "1080i29.97",
            1920,
            1080,
            FrameRate::Fps29_97,
            Scan::InterlacedTff,
            12_000_000,
        ),
        (
            "720p59.94",
            1280,
            720,
            FrameRate::Fps59_94,
            Scan::Progressive,
            8_000_000,
        ),
        (
            "480i29.97",
            704,
            480,
            FrameRate::Fps29_97,
            Scan::InterlacedTff,
            3_000_000,
        ),
        (
            "1080p29.97",
            1920,
            1080,
            FrameRate::Fps29_97,
            Scan::Progressive,
            10_000_000,
        ),
    ];
    let presets: Vec<(Preset, u8)> = match std::env::var("TB_BENCH_PRESETS").as_deref() {
        Ok("all") => vec![
            (Preset::Superfast, 2),
            (Preset::Veryfast, 1),
            (Preset::Veryfast, 2),
            (Preset::Veryfast, 4),
            (Preset::Faster, 2),
        ],
        _ => vec![(Preset::Veryfast, 2)],
    };
    println!(
        "| format | preset | threads | frames | wall s | fps | CPU s | cores at real time | Mbit/s |"
    );
    println!("|---|---|---|---|---|---|---|---|---|");
    for (name, w, h, rate, scan, bps) in cases {
        let src = Source::new(w, h);
        let (n, d) = rate.rational();
        let frames = secs * u64::from(n) / u64::from(d);
        for &(preset, threads) in &presets {
            let mut p = params(w, h, rate, scan, bps);
            p.preset = preset;
            p.threads = threads;
            let cpu0 = children_cpu();
            let mut c = config();
            c.slots = 8;
            let mut e = open(c, p);
            let t0 = Instant::now();
            let r = run(
                &mut e,
                &src,
                frames,
                grid(rate, 0),
                |_| Vec::new(),
                |_, _, _| {},
            );
            let wall = t0.elapsed().as_secs_f64();
            e.shutdown(Duration::from_secs(5));
            let cpu = children_cpu() - cpu0;
            let bytes: usize = r.aus.iter().map(|a| a.data.len()).sum();
            assert_eq!(r.aus.len() as u64, frames);
            println!(
                "| {name} | {} | {threads} | {frames} | {wall:.2} | {:.0} | {cpu:.2} | {:.2} | {:.2} |",
                preset.name(),
                frames as f64 / wall,
                cpu / secs as f64,
                bytes as f64 * 8.0 / secs as f64 / 1e6,
            );
        }
    }
}
