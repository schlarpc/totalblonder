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

use std::path::{Path, PathBuf};
use std::time::Duration;

use tb_h264::au::{AccessUnit, Assembler};
use tb_h264::nal::{Nal, split_annex_b};
use tb_h264::verify::{AuTiming, Config, Verifier};

/// Rules libx264 cannot meet truthfully (as in tb-encworker's tests/verify.rs): it writes
/// chroma_loc_info only for types 1 to 5, and the pictures are sited as MPEG-2's (type 0,
/// also the meaning of an absent element).
const EXPECTED: [&str; 1] = ["VUI-CHROMA-LOC"];

/// One PES packet of a PID: its payload and time stamps (90 kHz).
struct Pes {
    data: Vec<u8>,
    pts: i64,
    dts: i64,
}

/// The PES packets of `pid` in a transport stream.
fn demux(ts: &[u8], pid: u16) -> Vec<Pes> {
    let mut out = Vec::new();
    let mut cur: Option<Vec<u8>> = None;
    let finish = |buf: Vec<u8>, out: &mut Vec<Pes>| {
        if let Ok(h) = tb_ts::pes::parse(&buf) {
            let pts = h.pts.map_or(-1, |t| t.get() as i64);
            out.push(Pes {
                data: buf[h.header_len..].to_vec(),
                pts,
                dts: h.dts.map_or(pts, |t| t.get() as i64),
            });
        }
    };
    for p in ts.as_chunks::<188>().0 {
        if p[0] != 0x47 || ((u16::from(p[1] & 0x1F) << 8) | u16::from(p[2])) != pid {
            continue;
        }
        let afc = (p[3] >> 4) & 3;
        if afc & 1 == 0 {
            continue;
        }
        let at = if afc & 2 != 0 {
            5 + usize::from(p[4])
        } else {
            4
        };
        let Some(payload) = p.get(at..) else { continue };
        if p[1] & 0x40 != 0
            && let Some(b) = cur.replace(Vec::new())
        {
            finish(b, &mut out);
        }
        if let Some(b) = cur.as_mut() {
            b.extend_from_slice(payload);
        }
    }
    if let Some(b) = cur {
        finish(b, &mut out);
    }
    out
}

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
    // the frame period from the presentation times: per field, 27 MHz
    let mut pts: Vec<i64> = aus.iter().map(|a| a.2).collect();
    pts.sort_unstable();
    let frame = match (pts.first(), pts.last()) {
        (Some(a), Some(b)) if pts.len() > 1 => (b - a) * 300 / (pts.len() as i64 - 1),
        _ => 900_900,
    };
    let mut v = Verifier::new(Config {
        // (the 90 kHz stamps round: the nearest of the two grids, 29.97 and 59.94 Hz fields)
        field_ticks: [450_450i64, 225_225]
            .into_iter()
            .min_by_key(|f| (f - frame / 2).abs()),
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

/// The transport stream checked by `tb-ts-verify` at the carrier's rate: violations at S1 to
/// S3.
fn ts_findings(ts: &[u8], rate: u64) -> (u64, Vec<String>) {
    let report = tb_ts_verify::check(
        ts,
        &tb_ts_verify::Options {
            rate: Some(rate as f64),
            ..tb_ts_verify::Options::default()
        },
    );
    let n = [
        tb_ts_verify::Severity::S1,
        tb_ts_verify::Severity::S2,
        tb_ts_verify::Severity::S3,
    ]
    .into_iter()
    .map(|s| report.count_severity(s))
    .sum();
    let rules = report
        .rules()
        .into_iter()
        .map(|r| format!("{} ({:?})", r.info().id, r.info().severity))
        .collect();
    (n, rules)
}

/// The worker binary as the server finds it: `TB_ENCWORKER`, else `tb-encworker` in the
/// directory above the test's (`target/<profile>/tb-encworker` for
/// `target/<profile>/deps/h264-…`).
fn worker() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("TB_ENCWORKER") {
        return Some(PathBuf::from(p));
    }
    let me = std::env::current_exe().ok()?;
    let p = me.parent()?.parent()?.join("tb-encworker");
    p.is_file().then_some(p)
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
        "[output]\nts_rate = 38_600_000\n[video]\ndevice = \"ref\"\n[control]\nbind = \"127.0.0.1:0\"\n[statmux]\nenabled = true\n\
         [[carrier]]\nid = 1\ndestination = \"file:{d}/c1.ts\"\n\
         [[carrier.program]]\nnumber = 1\nservice = \"a\"\nvideo = {{ format = \"480i\", codec = \"h264\", max_kbps = 4000 }}\naudio = [ {{ kbps = 192 }} ]\nsubtitles = \"{s}\"\n\
         [[carrier.program]]\nnumber = 2\nservice = \"b\"\nvideo = {{ format = \"720p\", codec = \"h264\", max_kbps = 6000 }}\naudio = [ {{ kbps = 192 }} ]\n\
         [[service]]\nid = \"a\"\nname = \"A\"\nchannel = \"20.1\"\nsource_id = 1\n\
         [[service]]\nid = \"b\"\nname = \"B\"\nchannel = \"20.2\"\nsource_id = 2\n",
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
