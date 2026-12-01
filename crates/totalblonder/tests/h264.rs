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

use common::{Pes, demux, ts_findings, worker};

use tb_h264::au::{AccessUnit, Assembler};
use tb_h264::nal::{Nal, split_annex_b};
use tb_h264::verify::{AuTiming, Config, Verifier};

/// Rules libx264 cannot meet truthfully (as in tb-encworker's tests/verify.rs): it writes
/// chroma_loc_info only for types 1 to 5, and the pictures are sited as MPEG-2's (type 0,
/// also the meaning of an absent element).
const EXPECTED: [&str; 1] = ["VUI-CHROMA-LOC"];

/// What the H.264 checks found in one stream.
#[derive(Debug, Default)]
struct H264Report {
    access_units: usize,
    idr: usize,
    /// Blocking findings of the verifier, other than [`EXPECTED`].
    bad: Vec<String>,
    /// Pictures with an Active Format Description.
    afd: usize,
    /// Pictures with cc_data().
    captioned: usize,
    /// The printable characters of CEA-608 field 1.
    text: String,
    /// The last access unit ends its sequence.
    ends: bool,
    /// Every PES has a PTS, and DTS ≤ PTS.
    times_ok: bool,
    /// Pictures with a user_data_unregistered SEI (x264's version string, which the server
    /// drops).
    unregistered: usize,
}

/// The H.264 checks of one stream's PES packets: the cable verifier group by group (a group
/// starts at an IDR picture) with the stream's own time stamps, and its side data.
fn check_h264(pes: &[Pes]) -> H264Report {
    let mut r = H264Report {
        times_ok: true,
        ..H264Report::default()
    };
    // one access unit per PES (H.222.0 §2.14.1, SCTE 128-2 §6.5): the verifier's own cut
    // must agree
    let mut asm = Assembler::new();
    let mut cut: Vec<AccessUnit> = Vec::new();
    for p in pes {
        r.times_ok &= p.pts >= 0 && p.dts <= p.pts;
        let (nals, _) = split_annex_b(&p.data);
        for n in nals {
            if let Ok(n) = Nal::new(n.to_vec()) {
                cut.extend(asm.push(n));
            }
        }
        r.ends = p.data.ends_with(&[0, 0, 1, 0x0A]);
    }
    cut.extend(asm.finish());
    if cut.len() != pes.len() {
        r.bad.push(format!(
            "{} PES packets, {} access units as the verifier cuts them",
            pes.len(),
            cut.len()
        ));
    }
    let aus: Vec<(AccessUnit, i64, i64)> = cut
        .into_iter()
        .zip(pes)
        .map(|(a, p)| (a, p.dts, p.pts))
        .collect();
    r.access_units = aus.len();
    // the output grid: a clock tick of the VUI (a field at 29.97 Hz, half a frame period at
    // 59.94: SCTE 128-1 Table 11), 27 MHz. (Not from the presentation times: in film mode the
    // pictures are of unequal length.)
    let field_ticks = aus
        .iter()
        .find_map(|a| a.0.sps.as_ref().and_then(|s| s.timing()))
        .map(|(n, ts)| 27_000_000 * i64::from(n) / i64::from(ts.max(1)));
    let mut v = Verifier::new(Config {
        field_ticks,
        ..Config::default()
    });
    let judge = |verdict: tb_h264::verify::GroupVerdict, bad: &mut Vec<String>| {
        for f in verdict.blocking() {
            if !EXPECTED.contains(&f.rule.info().id) {
                bad.push(format!("{} AU {}: {}", f.citation(), f.au, f.message));
            }
        }
    };
    let mut field1: Vec<(i64, [u8; 2])> = Vec::new();
    for (k, (a, dts, pts)) in aus.iter().enumerate() {
        // our encoder's streams can always be followed by the mux's repeats (SPEC §6.6): the
        // syntax a passthrough gate refuses as PT-H264-REPEAT never appears
        if let (Some(s), Some(p)) = (&a.sps, &a.pps)
            && let Err(e) = tb_h264::repeat::syntax_allows(s, p)
        {
            r.bad.push(format!("AU {k}: no repeat could follow: {e}"));
        }
        if a.picture.as_ref().is_some_and(|p| p.mmco5) {
            r.bad
                .push(format!("AU {k}: memory_management_control_operation 5"));
        }
        let idr = a.picture.as_ref().is_some_and(|p| p.idr);
        if idr {
            r.idr += 1;
        }
        if k > 0 && idr {
            judge(v.end_group(Some(dts * 300)), &mut r.bad);
        }
        let _ = v.push(
            a,
            AuTiming {
                dts: dts * 300,
                pts: pts * 300,
            },
        );
        if a.sei
            .t35
            .iter()
            .any(|t| matches!(t, tb_h264::sei::T35::Afd(_)))
        {
            r.afd += 1;
        }
        r.unregistered += usize::from(a.sei.messages.iter().any(|m| m.1 == 5));
        let mut any = false;
        for cc in a.sei.captions() {
            any = true;
            for c in &cc.constructs {
                if c.valid && c.cc_type == 0 {
                    field1.push((*pts, c.data));
                }
            }
        }
        r.captioned += usize::from(any);
    }
    judge(v.end_group(None), &mut r.bad);
    // CEA-608 field 1 in display order, as a receiver reads it
    field1.sort_by_key(|(pts, _)| *pts);
    for b in field1.iter().flat_map(|(_, d)| d.iter()) {
        let b = b & 0x7F;
        if (0x20..0x7F).contains(&b) {
            r.text.push(char::from(b));
        }
    }
    r
}

/// Whether the first PES of a PID is H.264 (an access unit delimiter first).
fn is_h264(pes: &[Pes]) -> bool {
    pes.first().is_some_and(|p| {
        p.data.starts_with(&[0, 0, 0, 1, 0x09]) || p.data.starts_with(&[0, 0, 1, 0x09])
    })
}

const SUBS: &str = "1\n00:00:00,800 --> 00:00:01,700\nHello from the first caption\n";

/// Two H.264 programs on one carrier with the statmux on, captions from a subtitle file on
/// one: the carrier passes `tb-ts-verify` with nothing at S1-S3, each H.264 stream passes the
/// cable verifier with no blocking finding, every picture is there with an IDR picture every
/// half second, every picture carries AFD and the captioned one cc_data(), the caption reads
/// back, and the streams end their sequence.
#[test]
fn h264_programs_offline() {
    let Some(w) = worker() else {
        eprintln!("skipped: no tb-encworker (set TB_ENCWORKER)");
        return;
    };
    if let Err(e) = tb_encoder_client::EncoderPool::new(tb_encoder_client::EncoderConfig::new(&w)) {
        eprintln!("skipped: {e}");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let subs = dir.path().join("subs.srt");
    std::fs::write(&subs, SUBS).unwrap();
    let out = dir.path().join("out");
    let text = format!(
        "[tuning.gpu]\nkind = \"ref\"\n[control]\nbind = \"127.0.0.1:0\"\n[statmux]\nenabled = true\n\
         [[carrier]]\nid = 1\ndestination = \"file:{d}/c1.ts\"\n\
         [[carrier.program]]\nnumber = 1\nid = \"a\"\nshort_name = \"A\"\nvirtual_channel = \"20.1\"\nsource_id = 1\n\
         video = {{ format = \"480i\", codec = \"h264\", max_kbps = 4000 }}\naudio = [ {{ rate_kbps = 192 }} ]\n\
         captions = {{ from = \"file\", file = \"{s}\" }}\n\
         [[carrier.program]]\nnumber = 2\nid = \"b\"\nshort_name = \"B\"\nvirtual_channel = \"20.2\"\nsource_id = 2\n\
         video = {{ format = \"720p\", codec = \"h264\", max_kbps = 6000 }}\naudio = [ {{ rate_kbps = 192 }} ]\n",
        d = dir.path().display(),
        s = subs.display()
    );
    let plant = totalblonder::config::load(&text).unwrap();
    let tel = tb_telemetry::init(&tb_telemetry::Config::default()).unwrap();
    totalblonder::runtime::run(
        plant,
        totalblonder::runtime::Mode::Offline {
            duration: Duration::from_secs(3),
            dir: out.clone(),
            unix0: None,
        },
        &tel,
    )
    .unwrap();
    let ts = std::fs::read(out.join("carrier-1.ts")).unwrap();
    let (n, rules) = ts_findings(&ts, 38_600_000);
    assert_eq!(n, 0, "tb-ts-verify: {rules:?}");
    // frames presented from P0 = Δ + 0.1 s to the end at 3 s
    for (pid, per_s, captions) in [
        (0x31, 30_000.0 / 1001.0, true),
        (0x41, 60_000.0 / 1001.0, false),
    ] {
        let pes = demux(&ts, pid);
        assert!(is_h264(&pes), "PID {pid:#x}");
        let r = check_h264(&pes);
        assert!(r.bad.is_empty(), "PID {pid:#x}:\n{}", r.bad.join("\n"));
        let want = ((3.0 - 1.2) * per_s) as usize;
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
        println!("set TB_H264_VERIFY_DIR");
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
