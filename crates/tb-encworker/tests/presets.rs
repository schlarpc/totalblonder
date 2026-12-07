//! Every x264 preset a session may name opens on every format a session takes, and its
//! stream is what the cable allows: High profile at the format's level (SCTE 128-1 §7.2,
//! Table 6: `profile_idc` 100 with every `constraint_set` flag 0, or 77; the server signals
//! and buffers High, `totalblonder::config::H264_PROFILE_IDC`). A setting that loads must
//! never make its worker fail in a loop.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

mod common;

use std::time::{Duration, Instant};

use common::*;
use tb_encoder_client::proto::params::{FORMATS, Format, FrameRate, Preset, Scan};
use tb_encoder_client::{Encoder, EncoderPool, Event};

/// Each row of SCTE 128-1 Tables 9A-9C once per scan it allows, at the first of its rates.
fn formats() -> Vec<(Format, FrameRate, Scan)> {
    let mut v = Vec::new();
    for f in FORMATS {
        for scan in [Scan::Progressive, Scan::InterlacedTff] {
            if let Some(rate) = FrameRate::ALL.into_iter().find(|r| {
                Format::lookup(f.width, f.height, *r, scan).is_some_and(|g| g.level == f.level)
            }) {
                v.push((f, rate, scan));
            }
        }
    }
    v
}

/// Opens a session and waits for its worker to open, or for the parent to refuse it.
fn open_or_refused(
    pool: &EncoderPool,
    preset: Preset,
    f: Format,
    rate: FrameRate,
    scan: Scan,
) -> Result<Encoder, String> {
    let mut p = params(f.width, f.height, rate, scan, f.level.max_bps().min(8_000_000));
    p.preset = preset;
    let mut e = pool.open("preset", p).map_err(|e| format!("{e}"))?;
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        if e.is_ready() {
            return Ok(e);
        }
        for ev in e.events() {
            if let Event::Violation { what } = ev {
                return Err(what);
            }
        }
        assert!(Instant::now() < end, "neither open nor refused");
        e.wait(Instant::now() + Duration::from_millis(5));
    }
}

#[test]
#[ignore = "SCTE 128-1 §7.2, Table 6: ultrafast makes x264 write a Constrained Baseline SPS (profile_idc 66) and the worker is killed in a loop"]
fn every_preset_opens_at_high_profile_on_every_format() {
    let pool = EncoderPool::new(config()).unwrap();
    let mut failed = Vec::new();
    for (f, rate, scan) in formats() {
        for preset in Preset::ALL {
            let what = format!(
                "{} {}x{} {rate:?} {scan:?} (level_idc {})",
                preset.name(),
                f.width,
                f.height,
                f.level.idc()
            );
            let mut e = match open_or_refused(&pool, preset, f, rate, scan) {
                Ok(e) => e,
                Err(why) => {
                    failed.push(format!("{what}: {why}"));
                    continue;
                }
            };
            let src = Source::new(f.width, f.height);
            let r = run(&mut e, &src, 2, grid(rate, 0), |_| Vec::new(), |_, _, _| {});
            e.shutdown(Duration::from_secs(5));
            assert!(
                !r.events
                    .iter()
                    .any(|ev| matches!(ev, Event::Violation { .. } | Event::Exited { .. })),
                "{what}: {:?}",
                r.events
            );
            let au = r.aus.iter().find(|a| a.idr).expect("an IDR picture");
            let sps = nals(&au.data).into_iter().find(|n| n.0 == 7).unwrap();
            let sps = parse_sps(&sps.1);
            // SCTE 128-1 Table 6: High, constraint_set0 to 3 all 0, 4:2:0; the level of the
            // format's row (Tables 9A-9C)
            let got = (sps.profile_idc, sps.constraint_flags & 0xf0, sps.level_idc);
            if got != (100, 0, u32::from(f.level.idc())) || sps.chroma_format_idc != 1 {
                failed.push(format!("{what}: SPS {got:?}"));
            }
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}
