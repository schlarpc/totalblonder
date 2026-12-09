//! The kernels that read pictures load packed words that may run past a row (`kernels.h`,
//! above `me_search`). This runs the whole encoder on the reference adapter with its isolation
//! check on (`tb_device_ref::isolate`): before every launch of `k_pyr`, `k_mbstat`, `k_me`,
//! `k_mvsmooth` and `k_xf`, each session is run alone, twice, with every byte around the
//! batch that is not one of the session's own planes (the planes of the other sessions and
//! slots, the guard bytes, the rest of the arena) set to a pattern and to its complement, and
//! the two runs must write the same bytes. With the feature `asan` of `tb-device-ref` the
//! same runs fault on a load that reaches further outside a plane than `isolate::planes`
//! states (`cargo test -p tb-m2venc --features tb-device-ref/asan --test isolation`).
//!
//! Cases: every golden case (their streams must also be the recorded ones, so the check
//! changes nothing), and the placements and sizes the golden cases lack: three sessions in a
//! batch, so that a middle session has a neighbor on both sides and the last session ends
//! the buffer; 1080i (coded 1088 lines), 720p, 480i, a width and a height that are not
//! multiples of 16, the smallest picture, the widest search range. The arena of every run is
//! exactly what the encoder needs, so the last batch ends where the device memory ends.
//! 720p and 1080i take minutes on the reference adapter and are `#[ignore]`d (`hd_sizes`).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] functions"
)]

mod common;

use common::{Scratch, command, encode_isolated, parse, sha256};
use tb_device_ref::IsolationReport;
use tb_m2venc::Status;
use tb_m2venc::clip::{ClipKind, make_clip};

/// Kernels every run with P and B pictures must have had checked.
const CHECKED: [&str; 4] = ["k_pyr", "k_mbstat", "k_me", "k_mvsmooth"];

fn clean(what: &str, r: &IsolationReport) {
    assert!(
        r.findings.is_empty(),
        "{what}: {} findings, the first: {}",
        r.findings.len(),
        r.findings[0]
    );
    for k in CHECKED {
        assert!(r.runs.get(k).copied().unwrap_or(0) > 0, "{what}: no {k}");
    }
    assert!(
        r.runs.keys().any(|k| k.starts_with("k_xf")),
        "{what}: no k_xf"
    );
    assert!(r.poisoned > 0, "{what}");
}

fn golden(case: &str) {
    let recs = tb_golden::case(case).unwrap();
    let dir = Scratch::new(&format!("iso-{case}"));
    let (out, report) = encode_isolated(&parse(&command(&recs, &dir, case)));
    assert_eq!(out.status, Status::Complete, "{case}");
    clean(case, &report);
    // every stream the case writes is the recorded one
    let mut got: Vec<String> = std::fs::read_dir(&dir.0)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "m2v"))
        .map(|p| sha256(&std::fs::read(p).unwrap()))
        .collect();
    let mut want: Vec<String> = tb_golden::digests(case)
        .into_iter()
        .map(str::to_owned)
        .collect();
    got.sort();
    want.sort();
    assert_eq!(got, want, "{case}: the streams");
}

#[test]
fn no_foreign_byte_reaches_a_result_in_the_golden_cases() {
    for case in ["cbr", "ladder", "fixedq", "interlaced", "shed", "skip"] {
        golden(case);
    }
}

/// The cases with several batches, sessions that come and go, frames written on the device
/// and film mode.
#[test]
fn no_foreign_byte_reaches_a_result_in_the_later_golden_cases() {
    for case in [
        "deadline", "churn", "devin", "twofmt", "film", "film60", "film25",
    ] {
        golden(case);
    }
}

/// A texture that moves three samples right and one line down per frame over noise, for
/// sizes the clip generator does not make (it needs a width above 48).
fn small_clip(w: u32, h: u32, frames: u32) -> Vec<u8> {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut out = Vec::new();
    for t in 0..frames {
        for (pw, ph, step) in [(w, h, 1), (w / 2, h / 2, 2), (w / 2, h / 2, 2)] {
            for y in 0..ph {
                for x in 0..pw {
                    state = state
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1_442_695_040_888_963_407);
                    let (sx, sy) = (x * step + 3 * t, y * step + t);
                    let v = 60 + (sx * 13 + sy * 7) % 120 + ((sx / 5 + sy / 3) % 2) * 50;
                    out.push((v + (state >> 60) as u32) as u8);
                }
            }
        }
    }
    out
}

/// One run at a size of its own: `frames` frames of the clip generator, `args` after the size.
fn sized(tag: &str, w: u32, h: u32, frames: u32, kind: ClipKind, args: &str) -> IsolationReport {
    let dir = Scratch::new(&format!("iso-{tag}"));
    let clip = dir.path("in.yuv");
    let data = if w > 48 {
        make_clip(w, h, frames, 9, kind)
    } else {
        small_clip(w, h, frames)
    };
    std::fs::write(&clip, data).unwrap();
    let line = format!(
        "--input {clip} --size {w}x{h} --gop 4 --bframes 1 {args} --output {}",
        dir.path("out")
    );
    let (out, report) = encode_isolated(&parse(&line));
    assert_eq!(out.status, Status::Complete, "{tag}");
    clean(tag, &report);
    report
}

/// A middle session with a neighbor on both sides, a first and a last one, in every buffer.
#[test]
fn three_sessions_of_a_batch_do_not_read_each_other() {
    sized(
        "three",
        176,
        144,
        6,
        ClipKind::Plain,
        "--bitrate 300000 --sessions 3",
    );
    sized(
        "three-i",
        176,
        144,
        6,
        ClipKind::Interlaced,
        "--interlaced --bitrate 300000 --sessions 3 --stagger",
    );
}

/// The largest reach of the search: the quarter-resolution loads go 32 bytes before a row
/// and 36 past it at `--range 30` (`ME_MAX_RANGE2`, the widest a progressive session may ask
/// for), 20 and 24 at `--range 19` (the widest with field prediction), on a picture whose
/// quarter-resolution rows are 16 bytes: the loads cross whole rows and leave the plane.
#[test]
fn the_widest_search_stays_inside_the_guard_bytes() {
    sized(
        "range30",
        64,
        48,
        6,
        ClipKind::Plain,
        "--q 6 --range 30 --sessions 2",
    );
    sized(
        "range30-i",
        64,
        48,
        6,
        ClipKind::Interlaced,
        "--interlaced --q 6 --range 19 --sessions 2",
    );
}

/// Padded columns and rows (neither size a multiple of 16), and the smallest pictures.
#[test]
fn odd_sizes_and_the_smallest_picture() {
    sized(
        "odd",
        190,
        130,
        6,
        ClipKind::Plain,
        "--q 5 --sessions 2 --tpred 1",
    );
    sized(
        "odd-i",
        190,
        130,
        6,
        ClipKind::Interlaced,
        "--interlaced --q 5",
    );
    sized("mb1", 16, 16, 6, ClipKind::Plain, "--q 5 --sessions 3");
    sized(
        "mb1-i",
        16,
        32,
        6,
        ClipKind::Interlaced,
        "--interlaced --q 5",
    );
    // (a 2x2 picture does not end: the encoder never returns from it, with or without this
    // check; 4x4 is the smallest that does)
    sized("px4", 4, 4, 6, ClipKind::Plain, "--q 5");
}

/// 480i: 30 x 30 macroblocks, field prediction and field DCT.
#[test]
fn sd_interlaced() {
    sized(
        "480i",
        720,
        480,
        4,
        ClipKind::Interlaced,
        "--interlaced --bitrate 4000000",
    );
}

/// 720p and 1080i (1088 coded lines).
#[test]
#[ignore = "three minutes on the reference adapter; run with --include-ignored"]
fn hd_sizes() {
    sized(
        "720p",
        1280,
        720,
        4,
        ClipKind::Plain,
        "--fps 60000/1001 --bitrate 12000000",
    );
    sized(
        "1080i",
        1920,
        1080,
        4,
        ClipKind::Interlaced,
        "--interlaced --bitrate 15000000",
    );
}
