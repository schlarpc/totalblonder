//! Reloads of the configuration, offline (SPEC §13.4): the main proof that a reload changes
//! only what it names. Each run is compared with a run of the same plant without the reload,
//! packet by packet and PID by PID: every PID of the programs the change does not touch, and
//! the carrier's tables the change need not alter, are identical; every carrier stays clean
//! for `tb-ts-verify` at S1 to S3 (`EQAM-VIDEO-DRY` among them); a switched MPEG-2 stream
//! passes `tb-m2v-verify`; a CVCT that names a new name steps its version by exactly one.
//!
//! The MPEG-2 encoder on the reference kernels codes about a second of a 480i program in 20 s,
//! so the test is not run by default: `cargo test --release -p totalblonder --test reload --
//! --ignored`, with `TB_RELOAD_TEST_GPU=hip` (or `cuda`) to encode on a card (a few seconds).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stderr,
    reason = "tests"
)]

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{demux, ts_findings};

const RATE: u64 = 38_600_000;

/// Each carrier's packets by PID.
type Pids = BTreeMap<u16, Vec<[u8; 188]>>;

fn pids(ts: &[u8]) -> Pids {
    let mut m: Pids = BTreeMap::new();
    for p in ts.chunks_exact(188) {
        let pid = (u16::from(p[1] & 0x1F) << 8) | u16::from(p[2]);
        m.entry(pid).or_default().push(p.try_into().unwrap());
    }
    m
}

/// The PIDs whose packets differ between two runs (by content or count).
fn differing(a: &Pids, b: &Pids) -> Vec<u16> {
    let mut keys: Vec<u16> = a.keys().chain(b.keys()).copied().collect();
    keys.sort_unstable();
    keys.dedup();
    keys.into_iter().filter(|k| a.get(k) != b.get(k)).collect()
}

/// A plant of two carriers: carrier 1 with programs `a` (PIDs 0x30..) and `b` (0x40..),
/// carrier 2 with `c`; every program 480i with a stereo AC-3 track. `extra` goes at the top;
/// `video_b` is program b's video table.
fn plant(gpu: &str, statmux: bool, extra: &str, short_a: &str, video_b: &str) -> String {
    let program = |n: u16, id: &str, short: &str, video: &str| {
        format!(
            "[[carrier.program]]\nnumber = {n}\nid = \"{id}\"\nshort_name = \"{short}\"\n\
             virtual_channel = \"20.{s}\"\nsource_id = {s}\nvideo = {{ {video} }}\n\
             audio = [ {{ rate_kbps = 192 }} ]\n",
            s = u16::from(id.as_bytes()[0]),
        )
    };
    format!(
        "{extra}\n[tuning.gpu]\nkind = \"{gpu}\"\n[statmux]\nenabled = {statmux}\n\
         [[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n{a}{b}\
         [[carrier]]\nid = 2\ndestination = \"udp://239.1.1.2:5000\"\n{c}",
        a = program(1, "a", short_a, "format = \"480i\", max_kbps = 4000"),
        b = program(2, "b", "B", video_b),
        c = program(1, "c", "C", "format = \"480i\", max_kbps = 4000"),
    )
}

const B480: &str = "format = \"480i\", max_kbps = 4000";

/// What one run gave: each carrier's stream, and each reload's result.
struct Run {
    ts: [Vec<u8>; 2],
    results: Vec<&'static str>,
}

/// Runs `text` offline for `seconds`, with reloads at stream times from the given texts.
fn run(dir: &Path, name: &str, text: &str, reloads: &[(f64, String)], seconds: f64) -> Run {
    let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let at: Vec<(Duration, PathBuf)> = reloads
        .iter()
        .enumerate()
        .map(|(k, (t, body))| {
            let p = dir.join(format!("{name}-{k}.toml"));
            std::fs::write(&p, body).unwrap();
            (Duration::from_secs_f64(*t), p)
        })
        .collect();
    let out = dir.join(name);
    let plant = totalblonder::config::load(text).unwrap();
    totalblonder::runtime::run_with(
        plant,
        totalblonder::runtime::Mode::Offline {
            duration: Duration::from_secs_f64(seconds),
            dir: out.clone(),
            unix0: Some(1_800_000_000),
        },
        totalblonder::runtime::Reloads {
            path: None,
            text: text.to_owned(),
            at,
            host: Some(totalblonder::config::Host::default()),
            reports: Some(log.clone()),
        },
        tel(),
    )
    .unwrap();
    let reports = log.lock().unwrap().clone();
    for r in &reports {
        eprintln!("{name}: {}", r.text());
    }
    Run {
        ts: [1, 2].map(|c| std::fs::read(out.join(format!("carrier-{c}.ts"))).unwrap()),
        results: reports.iter().map(|r| r.result.name()).collect(),
    }
}

fn tel() -> &'static tb_telemetry::Telemetry {
    static TEL: std::sync::OnceLock<tb_telemetry::Telemetry> = std::sync::OnceLock::new();
    TEL.get_or_init(|| tb_telemetry::init(&tb_telemetry::Config::default()).unwrap())
}

fn clean(ts: &[u8], what: &str) {
    let (n, rules) = ts_findings(ts, RATE);
    assert_eq!(n, 0, "{what}: tb-ts-verify at S1-S3: {rules:?}");
}

/// The MPEG-2 video of `pid` passes `tb-m2v-verify` (SCTE 43 at 256-QAM), and has `n`
/// sequences at least (a switch ends one and starts another).
fn m2v_clean(ts: &[u8], pid: u16, sequences: usize) {
    let es: Vec<u8> = demux(ts, pid).into_iter().flat_map(|p| p.data).collect();
    let report = tb_m2v_verify::verify(
        &es,
        &tb_m2v_verify::Options {
            profile: tb_m2v_verify::Profile::Scte43Qam256,
            ..tb_m2v_verify::Options::default()
        },
    );
    let s123: u64 = [
        tb_m2v_verify::Severity::S1,
        tb_m2v_verify::Severity::S2,
        tb_m2v_verify::Severity::S3,
    ]
    .into_iter()
    .map(|s| report.count_severity(s))
    .sum();
    let ids: Vec<&str> = report.rules().iter().map(|r| r.info().id).collect();
    assert_eq!(s123, 0, "tb-m2v-verify PID {pid:#x}: {ids:?}");
    let seqs = es.windows(4).filter(|w| *w == [0, 0, 1, 0xB3]).count();
    let ends = es.windows(4).filter(|w| *w == [0, 0, 1, 0xB7]).count();
    assert!(seqs >= sequences, "PID {pid:#x}: {seqs} sequence headers");
    assert!(
        ends >= sequences.min(2) - 1,
        "PID {pid:#x}: {ends} sequence end codes"
    );
}

/// The longest time between two pictures of `pid` in presentation order, ms (each PES one
/// picture).
fn pts_gap_ms(ts: &[u8], pid: u16) -> f64 {
    let mut pts: Vec<i64> = demux(ts, pid).iter().map(|p| p.pts).collect();
    pts.sort_unstable();
    pts.windows(2)
        .map(|w| (w[1] - w[0]) as f64 / 90.0)
        .fold(0.0, f64::max)
}

/// The versions of the CVCT (table 0xC9 on 0x1FFB) in the order they first appear.
fn cvct_versions(ts: &[u8]) -> Vec<u8> {
    let mut v: Vec<u8> = Vec::new();
    for p in ts.chunks_exact(188) {
        let pid = (u16::from(p[1] & 0x1F) << 8) | u16::from(p[2]);
        if pid != 0x1FFB || p[1] & 0x40 == 0 {
            continue;
        }
        let af = (p[3] >> 4) & 3;
        let mut i = 4;
        if af & 2 != 0 {
            i += 1 + usize::from(p[4]);
        }
        let Some(&ptr) = p.get(i) else { continue };
        let s = i + 1 + usize::from(ptr);
        if p.get(s) == Some(&0xC9)
            && let Some(b) = p.get(s + 5)
        {
            let ver = (b >> 1) & 0x1F;
            if v.last() != Some(&ver) {
                v.push(ver);
            }
        }
    }
    v
}

/// The PIDs of carrier 1's program a and the carrier's PAT.
const A_PIDS: [u16; 4] = [0x0000, 0x0030, 0x0031, 0x0034];

/// The PSIP's PIDs: the base PID (MGT, CVCT, STT), the EIT and ETT PIDs.
fn psip(pid: u16) -> bool {
    pid == 0x1FFB || (0x1D00..=0x1E80).contains(&pid)
}

#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn reloads_change_only_what_they_name() {
    let gpu = std::env::var("TB_RELOAD_TEST_GPU").unwrap_or_else(|_| "ref".into());
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let secs = 6.0;
    let at = 2.0;
    let base = plant(&gpu, false, "", "A", B480);
    let none = run(d, "none", &base, &[], secs);
    let (n1, n2) = (pids(&none.ts[0]), pids(&none.ts[1]));
    clean(&none.ts[0], "no reload, carrier 1");
    clean(&none.ts[1], "no reload, carrier 2");

    // Refused (an audio track's layout, with a name change that alone would apply), invalid
    // (a syntax error), and unchanged (a comment): the stream is that of no reload, byte for
    // byte.
    let refused = plant(&gpu, false, "", "NEW", B480).replace(
        "audio = [ { rate_kbps = 192 } ]\n[[carrier]]\nid = 2",
        "audio = [ { rate_kbps = 384, layout = \"5.1\" } ]\n[[carrier]]\nid = 2",
    );
    assert_ne!(refused, plant(&gpu, false, "", "NEW", B480));
    let invalid = format!("{base}\n[[carrier]]\nid = ");
    let comment = format!("# a comment\n{base}");
    for (name, body, want) in [
        ("refused", refused, "refused"),
        ("invalid", invalid, "invalid"),
        ("comment", comment, "unchanged"),
    ] {
        let r = run(d, name, &base, &[(at, body)], secs);
        assert_eq!(r.results, vec![want], "{name}");
        assert!(
            r.ts == none.ts,
            "{name}: the stream differs from no reload's"
        );
    }

    // In place, and with no effect on an offline stream: importance, the overload settings.
    let in_place = plant(&gpu, false, "[overload]\nenabled = false\n", "A", B480)
        .replace("number = 2\n", "number = 2\nimportance = 5\n");
    let r = run(d, "in-place", &base, &[(at, in_place)], secs);
    assert_eq!(r.results, vec!["applied"]);
    assert!(
        r.ts == none.ts,
        "importance and overload: the stream differs"
    );

    // Names: only the PSIP changes (the CVCT, and the guide's placeholder events, which carry
    // the name), the CVCT's version by exactly one; every stream and the PMTs are the same.
    let names = plant(&gpu, false, "", "NEWNAME", B480);
    let r = run(d, "names", &base, &[(at, names)], secs);
    assert_eq!(r.results, vec!["applied"]);
    let diff = differing(&n1, &pids(&r.ts[0]));
    assert!(
        diff.contains(&0x1FFB) && diff.iter().all(|p| psip(*p) || *p == 0x1FFF),
        "names: {diff:x?}"
    );
    assert_eq!(differing(&n2, &pids(&r.ts[1])), Vec::<u16>::new());
    let (before, after) = (cvct_versions(&none.ts[0]), cvct_versions(&r.ts[0]));
    assert_eq!(before.len(), 1, "{before:?}");
    assert_eq!(
        after,
        vec![before[0], (before[0] + 1) % 32],
        "CVCT versions"
    );
    clean(&r.ts[0], "names, carrier 1");

    // A switch: program b's ceiling. Program a, the PAT, the tables and carrier 2 are
    // untouched; b's video changes (a new sequence after an end code) and stays clean.
    let ceiling = plant(&gpu, false, "", "A", "format = \"480i\", max_kbps = 3000");
    let r = run(d, "ceiling", &base, &[(at, ceiling)], secs);
    assert_eq!(r.results, vec!["applied"]);
    let diff = differing(&n1, &pids(&r.ts[0]));
    assert!(
        diff.contains(&0x41),
        "ceiling: b's video did not change: {diff:x?}"
    );
    assert!(
        diff.iter().all(|p| [0x41, 0x1FFF].contains(p)),
        "ceiling: {diff:x?}"
    );
    assert_eq!(differing(&n2, &pids(&r.ts[1])), Vec::<u16>::new());
    clean(&r.ts[0], "ceiling, carrier 1");
    m2v_clean(&r.ts[0], 0x41, 2);

    // A format switch down the ladder program b was built with: 1080i to 480i.
    let base_hd = plant(&gpu, false, "", "A", "format = \"1080i\", max_kbps = 15000");
    let none_hd = run(d, "none-hd", &base_hd, &[], secs);
    let down = plant(
        &gpu,
        false,
        "",
        "A",
        "format = \"480i\", max_kbps = 4000, ladder = []",
    );
    let r = run(d, "format", &base_hd, &[(at, down.clone())], secs);
    assert_eq!(r.results, vec!["applied"]);
    let diff = differing(&pids(&none_hd.ts[0]), &pids(&r.ts[0]));
    assert!(
        diff.iter().all(|p| [0x41, 0x1FFF].contains(p)),
        "format: {diff:x?}"
    );
    clean(&r.ts[0], "format, carrier 1");
    m2v_clean(&r.ts[0], 0x41, 2);
    assert!(
        pts_gap_ms(&r.ts[0], 0x41) < 70.0,
        "format: a hole in b's pictures"
    );
    // … from a shorter frame period to a longer one, 720p to 480i: the switch fill ends a
    // 480i period before the new stream (until 2026-12-01 it ended one 720p period before,
    // the new stream's first access unit was refused as out of order, and with it the mux's
    // new parameters, and its first half second was lost)
    let base_720 = plant(&gpu, false, "", "A", "format = \"720p\", max_kbps = 8000");
    let r = run(d, "format-720", &base_720, &[(at, down)], secs);
    assert_eq!(r.results, vec!["applied"]);
    clean(&r.ts[0], "720p to 480i, carrier 1");
    m2v_clean(&r.ts[0], 0x41, 2);
    let gap = pts_gap_ms(&r.ts[0], 0x41);
    assert!(
        gap < 70.0,
        "720p to 480i: a hole of {gap:.1} ms in b's pictures"
    );
    // … and a format it has no room for, refused
    let up = plant(
        &gpu,
        false,
        "",
        "A",
        "format = \"720p\", max_kbps = 8000, ladder = []",
    );
    let r = run(d, "format-refused", &base, &[(at, up)], secs);
    assert_eq!(r.results, vec!["refused"]);
    assert!(r.ts == none.ts, "a refused format: the stream differs");

    // With the statmux: a floor and weight on carrier 1 leave carrier 2 alone; a storm of
    // reloads (applied, refused, invalid, alternating) too, and carrier 1 stays clean.
    let sm = |w: &str| plant(&gpu, true, "", "A", &format!("{B480}{w}"));
    let base_sm = sm("");
    let none_sm = run(d, "none-sm", &base_sm, &[], secs);
    let r = run(
        d,
        "weight",
        &base_sm,
        &[(at, sm(", min_kbps = 2500, weight = 3.0"))],
        secs,
    );
    assert_eq!(r.results, vec!["applied"]);
    assert_eq!(
        differing(&pids(&none_sm.ts[1]), &pids(&r.ts[1])),
        Vec::<u16>::new()
    );
    clean(&r.ts[0], "weight, carrier 1");
    let storm: Vec<(f64, String)> = (0..16)
        .map(|k| {
            let t = 1.5 + 0.2 * f64::from(k);
            let body = match k % 4 {
                0 => sm(", weight = 2.0"),
                1 => sm(", min_kbps = 3000"),
                2 => format!("{}\n[[carrier]]\nid = ", sm("")),
                _ => sm("").replace("\"20.98\"", "\"20.90\""),
            };
            (t, body)
        })
        .collect();
    let r = run(d, "storm", &base_sm, &storm, secs);
    let want: Vec<&str> = (0..16)
        .map(|k| ["applied", "applied", "invalid", "refused"][k % 4])
        .collect();
    assert_eq!(r.results, want);
    assert_eq!(
        differing(&pids(&none_sm.ts[1]), &pids(&r.ts[1])),
        Vec::<u16>::new()
    );
    clean(&r.ts[0], "storm, carrier 1");
}
