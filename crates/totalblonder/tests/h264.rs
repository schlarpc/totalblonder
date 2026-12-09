//! H.264 programs through the whole server, offline: the carriers the server writes are read
//! back with the two independent checkers, `tb-ts-verify` on the transport stream and
//! `tb_h264::verify` on each H.264 elementary stream with its PES time stamps, and the
//! captions are read back from the SEI.
//!
//! The encoder worker (`tb-encworker`) runs in its strict sandbox, as in production. Where it
//! is not built (`TB_ENCWORKER`, or beside the test binary's directory) or the system has no
//! strict sandbox, the end-to-end test says so and passes without running.
//!
//! `verify_dir` is a tool more than a test: it checks the carriers of an offline run made by
//! hand (`TB_H264_VERIFY_DIR`), every H.264 program of every `carrier-*.ts` in it, and prints
//! what it found.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "tests"
)]

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{Pes, check_h264, demux, ts_findings, worker};

/// Whether the first PES of a PID is H.264 (an access unit delimiter first).
fn is_h264(pes: &[Pes]) -> bool {
    pes.first().is_some_and(|p| {
        p.data.starts_with(&[0, 0, 0, 1, 0x09]) || p.data.starts_with(&[0, 0, 1, 0x09])
    })
}

/// The caption, on the input's clock: after the 3 s a live input runs before it is cut to
/// (`source::FallbackTimes::promote_after`).
const SUBS: &str = "1\n00:00:04,000 --> 00:00:04,900\nHello from the first caption\n";

/// The run, s.
const RUN_S: f64 = 8.0;

/// Two H.264 programs on one carrier with the statmux on, captions from the subtitle file of
/// one's live file input (a synthetic input, offline): the carrier passes `tb-ts-verify` with nothing at S1-S3, each H.264 stream passes the
/// cable verifier with no blocking finding, every picture is there with an IDR picture every
/// half second, every picture carries AFD and the captioned one cc_data(), the caption reads
/// back, and the streams end their sequence.
#[test]
fn h264_programs_offline() {
    let Some(w) = worker() else {
        {
            let why = String::from("skipped: no tb-encworker (set TB_ENCWORKER)");
            assert!(
                std::env::var_os("TB_ALLOW_SKIP").is_some(),
                "this test cannot run here: {why} (TB_ALLOW_SKIP=1 lets it skip)"
            );
            eprintln!("SKIPPED, NOT A PASS: {why}")
        };
        return;
    };
    if let Err(e) = tb_encoder_client::EncoderPool::new(tb_encoder_client::EncoderConfig::new(&w)) {
        {
            let why = format!("skipped: {e}");
            assert!(
                std::env::var_os("TB_ALLOW_SKIP").is_some(),
                "this test cannot run here: {why} (TB_ALLOW_SKIP=1 lets it skip)"
            );
            eprintln!("SKIPPED, NOT A PASS: {why}")
        };
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let subs = dir.path().join("subs.srt");
    std::fs::write(&subs, SUBS).unwrap();
    let out = dir.path().join("out");
    let text = format!(
        "[tuning.gpu]\nkind = \"ref\"\n[control]\nbind = \"127.0.0.1:0\"\n[statmux]\nenabled = true\n\
         [[input.file]]\nid = \"f\"\npath = \"{d}/f.ts\"\nsubtitles = [ {{ path = \"{s}\" }} ]\n\
         [[carrier]]\nid = 1\ndestination = \"file:{d}/c1.ts\"\n\
         [[carrier.program]]\nnumber = 1\nid = \"a\"\nshort_name = \"A\"\nvirtual_channel = \"20.1\"\nsource_id = 1\n\
         live_input = \"f\"\n\
         video = {{ format = \"480i\", codec = \"h264\", max_kbps = 4000 }}\naudio = [ {{ rate_kbps = 192 }} ]\n\
         captions = {{ from = \"input_subtitles\" }}\n\
         [[carrier.program]]\nnumber = 2\nid = \"b\"\nshort_name = \"B\"\nvirtual_channel = \"20.2\"\nsource_id = 2\n\
         video = {{ format = \"720p\", codec = \"h264\", max_kbps = 6000 }}\naudio = [ {{ rate_kbps = 192 }} ]\n",
        d = dir.path().display(),
        s = subs.display()
    );
    let plant = totalblonder::config::load(&text).unwrap();
    let p0_s = totalblonder::runtime::StartTimes::of(&plant).p0 as f64 / 27e6;
    let tel = tb_telemetry::init(&tb_telemetry::Config::default()).unwrap();
    totalblonder::runtime::run(
        plant,
        totalblonder::runtime::Mode::Offline {
            duration: Duration::from_secs_f64(RUN_S),
            dir: out.clone(),
            unix0: None,
            synthetic_inputs: true,
        },
        &tel,
    )
    .unwrap();
    let ts = std::fs::read(out.join("carrier-1.ts")).unwrap();
    let (n, rules) = ts_findings(&ts, 38_600_000);
    assert_eq!(n, 0, "tb-ts-verify: {rules:?}");
    // frames presented from frame 0 (after the start's preamble, SPEC §5.6) to the end
    for (pid, per_s, captions) in [
        (0x31, 30_000.0 / 1001.0, true),
        (0x41, 60_000.0 / 1001.0, false),
    ] {
        let pes = demux(&ts, pid);
        assert!(is_h264(&pes), "PID {pid:#x}");
        let r = check_h264(&pes);
        assert!(r.bad.is_empty(), "PID {pid:#x}:\n{}", r.bad.join("\n"));
        let want = ((RUN_S - p0_s) * per_s) as usize;
        assert!(
            r.access_units.abs_diff(want) <= 1,
            "PID {pid:#x}: {} pictures, {want} wanted",
            r.access_units
        );
        assert!(r.times_ok, "PID {pid:#x}: PTS on every PES, DTS ≤ PTS");
        assert!(
            r.ends,
            "PID {pid:#x}: the last access unit ends the sequence"
        );
        assert!(
            r.idr >= r.access_units * 2 / (per_s as usize),
            "PID {pid:#x}: {r:?}"
        );
        assert_eq!(r.afd, r.access_units, "PID {pid:#x}: AFD on every picture");
        assert_eq!(
            r.unregistered, 0,
            "PID {pid:#x}: x264's version SEI dropped"
        );
        if captions {
            assert_eq!(
                r.captioned, r.access_units,
                "PID {pid:#x}: cc_data on every picture"
            );
            assert!(
                r.text.contains("Hello from the first caption"),
                "PID {pid:#x}: {:?}",
                r.text
            );
        } else {
            assert_eq!(r.captioned, 0);
        }
    }
}

/// Checks every H.264 program of the carriers in `TB_H264_VERIFY_DIR` and prints the result
/// (rate from `TB_H264_VERIFY_RATE`, default 38,600,000).
#[test]
#[ignore = "checks the output of a run by hand: TB_H264_VERIFY_DIR"]
fn verify_dir() {
    let Some(dir) = std::env::var_os("TB_H264_VERIFY_DIR") else {
        {
            let why = String::from("set TB_H264_VERIFY_DIR");
            assert!(
                std::env::var_os("TB_ALLOW_SKIP").is_some(),
                "this test cannot run here: {why} (TB_ALLOW_SKIP=1 lets it skip)"
            );
            eprintln!("SKIPPED, NOT A PASS: {why}")
        };
        return;
    };
    let rate = std::env::var("TB_H264_VERIFY_RATE")
        .ok()
        .and_then(|r| r.parse().ok())
        .unwrap_or(38_600_000);
    let mut files: Vec<PathBuf> = std::fs::read_dir(Path::new(&dir))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "ts"))
        .collect();
    files.sort();
    let mut ok = true;
    for f in files {
        let ts = std::fs::read(&f).unwrap();
        let (n, rules) = ts_findings(&ts, rate);
        println!("{}: tb-ts-verify S1-S3 {n} {rules:?}", f.display());
        ok &= n == 0;
        for program in 1..=6u16 {
            let pid = 0x31 + 0x10 * (program - 1);
            let pes = demux(&ts, pid);
            if !is_h264(&pes) {
                continue;
            }
            let r = check_h264(&pes);
            println!(
                "  program {program} (PID {pid:#x}): {} pictures, {} IDR, AFD on {}, cc_data on {}, \
                 sequence ended {}, times ok {}, blocking findings {}; captions {:?}",
                r.access_units,
                r.idr,
                r.afd,
                r.captioned,
                r.ends,
                r.times_ok,
                r.bad.len(),
                r.text.chars().take(80).collect::<String>()
            );
            for b in r.bad.iter().take(10) {
                println!("    {b}");
            }
            ok &= r.bad.is_empty() && r.times_ok;
        }
    }
    assert!(ok);
}
