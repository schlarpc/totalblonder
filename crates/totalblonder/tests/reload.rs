//! Reloads of the configuration, offline (SPEC §13.4): the main proof that a reload changes
//! only what it names. Each run is compared with a run of the same plant without the reload,
//! packet by packet and PID by PID: every PID of the programs the change does not touch, and
//! the carrier's tables the change need not alter, are identical; every carrier stays clean
//! for `tb-ts-verify` at S1 to S3 (`EQAM-VIDEO-DRY` among them); a switched MPEG-2 stream
//! passes `tb-m2v-verify`; a CVCT that names a new name steps its version by exactly one.
//!
//! The MPEG-2 encoder on the reference kernels codes about a second of a 480i program in 20 s,
//! so the test is not run by default: `cargo nextest run --release -p totalblonder --test
//! reload --run-ignored ignored-only`, with `TB_RELOAD_TEST_GPU=hip` (or `cuda`) to encode on a
//! card (a few seconds each). They need the encoder worker `tb-encworker` (found as the server
//! finds it, and built beside the test binary when it is not there: `common::worker`) and
//! ffmpeg; without either they fail, unless `TB_ALLOW_SKIP` is set. Each run takes the card
//! for itself (`common::card`, a lock the test processes share), so they run together with
//! the default runner: several at once on one card stalled it.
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

use common::{check_h264, demux, ts_findings, worker};

const RATE: u64 = 38_600_000;

/// Each carrier's packets by PID.
type Pids = BTreeMap<u16, Vec<[u8; 188]>>;

fn pids(ts: &[u8]) -> Pids {
    let mut m: Pids = BTreeMap::new();
    for p in ts.as_chunks::<188>().0 {
        let pid = (u16::from(p[1] & 0x1F) << 8) | u16::from(p[2]);
        m.entry(pid).or_default().push(*p);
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
    /// Every report, in order: each reload's, and the end of each reload of several steps.
    reports: Vec<totalblonder::reload::Report>,
    /// Every carrier's file, by id (carriers a reload added among them).
    files: BTreeMap<u8, Vec<u8>>,
    /// The file of a carrier's stream before a reload made the carrier anew, by id.
    before: BTreeMap<u8, Vec<u8>>,
}

/// Runs `text` offline for `seconds`, with reloads at stream times from the given texts.
fn run(dir: &Path, name: &str, text: &str, reloads: &[(f64, String)], seconds: f64) -> Run {
    run_opt(dir, name, text, reloads, seconds, false, false)
}

/// [`run`] with every reload planned first (`--reload --dry-run`): its report comes before
/// the reload's.
fn run_planned(dir: &Path, name: &str, text: &str, reloads: &[(f64, String)], s: f64) -> Run {
    run_opt(dir, name, text, reloads, s, false, true)
}

/// [`run`] with every input played as a synthetic source on the virtual clock
/// (`live::run_synthetic`): what a reload does to inputs, on the program side, byte for byte.
fn run_inputs(dir: &Path, name: &str, text: &str, reloads: &[(f64, String)], seconds: f64) -> Run {
    run_opt(dir, name, text, reloads, seconds, true, false)
}

fn run_opt(
    dir: &Path,
    name: &str,
    text: &str,
    reloads: &[(f64, String)],
    seconds: f64,
    synthetic_inputs: bool,
    dry_first: bool,
) -> Run {
    // (the encoder worker built if it is not: a reload may make a program H.264)
    let _ = worker();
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
            synthetic_inputs,
        },
        totalblonder::runtime::Reloads {
            path: None,
            text: text.to_owned(),
            at,
            host: Some(totalblonder::config::Host::default()),
            reports: Some(log.clone()),
            dry_first,
            experiment: None,
        },
        tel(),
    )
    .unwrap();
    let reports = log.lock().unwrap().clone();
    for r in &reports {
        eprintln!("{name}: {}", r.text());
    }
    let files: BTreeMap<u8, Vec<u8>> = (1..=16u8)
        .filter_map(|c| {
            std::fs::read(out.join(format!("carrier-{c}.ts")))
                .ok()
                .map(|b| (c, b))
        })
        .collect();
    Run {
        ts: [1, 2].map(|c| files.get(&c).cloned().unwrap()),
        results: reports.iter().map(|r| r.result.name()).collect(),
        reports,
        files,
        before: (1..=16u8)
            .filter_map(|c| {
                std::fs::read(out.join(format!("carrier-{c}-before-1.ts")))
                    .ok()
                    .map(|b| (c, b))
            })
            .collect(),
    }
}

/// How much later than at 1.2 s the plant of `text` presents its frame 0 (its start
/// preamble, SPEC §5.6): times chosen against a start without one move by this much.
fn shift(text: &str) -> f64 {
    let p = totalblonder::config::load(text).unwrap();
    totalblonder::runtime::StartTimes::of(&p).p0 as f64 / 27e6 - 1.2
}

/// Where the test encodes (`TB_RELOAD_TEST_GPU`: "hip", "cuda", or "ref", the default), and
/// the card for the whole test when on one (`common::card`): held until the test's end.
fn gpu() -> (String, Option<std::fs::File>) {
    let gpu = std::env::var("TB_RELOAD_TEST_GPU").unwrap_or_else(|_| "ref".into());
    let card = common::card(gpu != "ref");
    (gpu, card)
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

/// The versions of the PMT on `pid` in the order they first appear.
fn pmt_versions(ts: &[u8], pid: u16) -> Vec<u8> {
    section_versions(ts, pid, 0x02)
}

/// The versions of the sections `table_id` on `pid` (each starting a packet) in the order they
/// first appear.
fn section_versions(ts: &[u8], want: u16, table_id: u8) -> Vec<u8> {
    let mut v: Vec<u8> = Vec::new();
    for p in ts.as_chunks::<188>().0 {
        let pid = (u16::from(p[1] & 0x1F) << 8) | u16::from(p[2]);
        if pid != want || p[1] & 0x40 == 0 {
            continue;
        }
        let af = (p[3] >> 4) & 3;
        let mut i = 4;
        if af & 2 != 0 {
            i += 1 + usize::from(p[4]);
        }
        let Some(&ptr) = p.get(i) else { continue };
        let s = i + 1 + usize::from(ptr);
        if p.get(s) == Some(&table_id)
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

/// The video PES of `pid`, split where the codec changes: (MPEG-2, H.264), each in order.
fn split_codecs(ts: &[u8], pid: u16) -> (Vec<common::Pes>, Vec<common::Pes>) {
    demux(ts, pid).into_iter().partition(|p| {
        !(p.data.starts_with(&[0, 0, 0, 1, 0x09]) || p.data.starts_with(&[0, 0, 1, 0x09]))
    })
}

/// `ffmpeg -xerror` decodes `es` (an elementary stream in the format `fmt`) without an error,
/// when ffmpeg is on the PATH (true when it is not: said on stderr).
fn ffmpeg_clean(dir: &Path, name: &str, es: &[u8], fmt: &str) -> bool {
    let f = dir.join(name);
    std::fs::write(&f, es).unwrap();
    match std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-xerror", "-f", fmt, "-i"])
        .arg(&f)
        .args(["-f", "null", "-"])
        .output()
    {
        Ok(o) => o.status.success() && o.stderr.is_empty(),
        Err(_) => {
            {
                let why = format!("ffmpeg not found: {name} not decoded");
                assert!(
                    std::env::var_os("TB_ALLOW_SKIP").is_some(),
                    "this test cannot run here: {why} (TB_ALLOW_SKIP=1 lets it skip)"
                );
                eprintln!("SKIPPED, NOT A PASS: {why}")
            };
            true
        }
    }
}

/// The versions of the CVCT (table 0xC9 on 0x1FFB) in the order they first appear.
fn cvct_versions(ts: &[u8]) -> Vec<u8> {
    let mut v: Vec<u8> = Vec::new();
    for p in ts.as_chunks::<188>().0 {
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

/// The PSIP's PIDs: the base PID (MGT, CVCT, STT), the EIT and ETT PIDs.
fn psip(pid: u16) -> bool {
    pid == 0x1FFB || (0x1D00..=0x1E80).contains(&pid)
}

#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn reloads_change_only_what_they_name() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let secs = 6.0;
    let at = 2.0;
    let base = plant(&gpu, false, "", "A", B480);
    let none = run(d, "none", &base, &[], secs);
    let (n1, n2) = (pids(&none.ts[0]), pids(&none.ts[1]));
    clean(&none.ts[0], "no reload, carrier 1");
    clean(&none.ts[1], "no reload, carrier 2");

    // Refused (the output's delay, with a name change and an audio layout that alone would
    // apply), invalid (a syntax error), and unchanged (a comment): the stream is that of no
    // reload, byte for byte.
    let refused = plant(&gpu, false, "[output]\ndelay_ms = 1500\n", "NEW", B480).replace(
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
    // … and to a format of a shorter frame period than any the plant started with, 480i to
    // 720p: a switch like any other (the hub's tick is the same for every line-up; until
    // 2026-12-03 this was refused, and the plant had to be restarted for it)
    let up = plant(
        &gpu,
        false,
        "",
        "A",
        "format = \"720p\", max_kbps = 8000, ladder = []",
    );
    let r = run(d, "format-up-720", &base, &[(at, up)], secs);
    assert_eq!(r.results, vec!["applied"]);
    let diff = differing(&n1, &pids(&r.ts[0]));
    assert!(
        diff.iter().all(|p| [0x41, 0x1FFF].contains(p)),
        "480i to 720p: {diff:x?}"
    );
    assert_eq!(differing(&n2, &pids(&r.ts[1])), Vec::<u16>::new());
    clean(&r.ts[0], "480i to 720p, carrier 1");
    m2v_clean(&r.ts[0], 0x41, 2);
    let gap = pts_gap_ms(&r.ts[0], 0x41);
    assert!(
        gap < 70.0,
        "480i to 720p: a hole of {gap:.1} ms in b's pictures"
    );
    assert_eq!(m2v_sizes(&r.ts[0], 0x41).last(), Some(&(1280, 720, 7)));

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
                // (refused: until 2026-12-03 this was a channel number, which is now the
                // tables' and applied)
                _ => sm("").replace("[statmux]", "[output]\ndelay_ms = 1500\n[statmux]"),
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

/// A reload that changes program b's PMT video entry (SPEC §13.4, §7.8): its codec, MPEG-2 to
/// H.264 and back, and its captions turned on. b switches encoders through the fill, its PMT
/// (and the CVCT, whose service_location_descriptor names the stream_type) take the next
/// version exactly once, the PMT at the new stream's first access unit; program a, the PAT,
/// b's audio and carrier 2 are untouched; each carrier is clean for `tb-ts-verify` at S1 to
/// S3 (a PMT that described a picture wrongly, or a CVCT that disagreed with it for a second,
/// would be found); each codec's part of b's PID passes its verifier and ffmpeg's strict
/// decode; no picture is missing for more than three frame periods.
/// The size and aspect_ratio_information of each MPEG-2 sequence header of `pid`, each
/// change once.
fn m2v_frames(ts: &[u8], pid: u16) -> Vec<(u32, u32, u8)> {
    let es: Vec<u8> = demux(ts, pid).into_iter().flat_map(|p| p.data).collect();
    let mut v: Vec<(u32, u32, u8)> = Vec::new();
    for i in 0..es.len().saturating_sub(8) {
        if es[i..i + 4] == [0, 0, 1, 0xB3] {
            let w = (u32::from(es[i + 4]) << 4) | u32::from(es[i + 5] >> 4);
            let h = (u32::from(es[i + 5] & 0x0F) << 8) | u32::from(es[i + 6]);
            let f = (w, h, es[i + 7] >> 4);
            if v.last() != Some(&f) {
                v.push(f);
            }
        }
    }
    v
}

/// SPEC §9.4.3: a 480-line program as a 16:9 frame. Fixed from the start, every sequence
/// header says 704×480 with aspect_ratio_information 3; fixed by a reload, the program
/// switches from a 4:3 sequence to a 16:9 one at the same raster (the switch a change of the
/// input's aspect makes, through the same machinery), and back. Each stream is clean for
/// `tb-m2v-verify` under SCTE 43 and each carrier for `tb-ts-verify`. An H.264 program
/// likewise: aspect_ratio_idc 3 (10:11), then 5 (40:33), SCTE 128-1 Table 9A.
#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn a_480_line_program_is_made_16_9_and_back() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let wide = "format = \"480i\", max_kbps = 4000, aspect = \"16:9\"";
    let narrow = "format = \"480i\", max_kbps = 4000, aspect = \"4:3\"";

    // from the start
    let r = run(d, "wide", &plant(&gpu, false, "", "A", wide), &[], 2.0);
    clean(&r.ts[0], "16:9 from the start, carrier 1");
    m2v_clean(&r.ts[0], 0x41, 1);
    assert_eq!(m2v_frames(&r.ts[0], 0x41), vec![(704, 480, 3)]);
    assert_eq!(m2v_frames(&r.ts[0], 0x31), vec![(704, 480, 2)]);

    // by a reload, and back by another
    let base = plant(&gpu, false, "", "A", B480);
    let r = run(
        d,
        "to-wide",
        &base,
        &[
            (2.0, plant(&gpu, false, "", "A", wide)),
            (4.5, plant(&gpu, false, "", "A", narrow)),
        ],
        7.0,
    );
    assert_eq!(r.results, vec!["applied", "applied"]);
    clean(&r.ts[0], "to 16:9 and back, carrier 1");
    clean(&r.ts[1], "to 16:9 and back, carrier 2");
    m2v_clean(&r.ts[0], 0x41, 3);
    assert_eq!(
        m2v_frames(&r.ts[0], 0x41),
        vec![(704, 480, 2), (704, 480, 3), (704, 480, 2)]
    );
    assert_eq!(m2v_frames(&r.ts[0], 0x31), vec![(704, 480, 2)]);
    let es: Vec<u8> = demux(&r.ts[0], 0x41)
        .into_iter()
        .flat_map(|p| p.data)
        .collect();
    assert!(
        ffmpeg_clean(d, "to-wide.m2v", &es, "mpegvideo"),
        "ffmpeg MPEG-2"
    );

    // H.264
    let h264 = |aspect: &str| {
        plant(
            &gpu,
            false,
            "",
            "A",
            &format!("format = \"480i\", codec = \"h264\", max_kbps = 4000{aspect}"),
        )
    };
    let r = run(
        d,
        "h264-to-wide",
        &h264(""),
        &[(2.0, h264(", aspect = \"16:9\""))],
        4.5,
    );
    assert_eq!(r.results, vec!["applied"]);
    clean(&r.ts[0], "H.264 to 16:9, carrier 1");
    let report = check_h264(&demux(&r.ts[0], 0x41));
    assert!(report.bad.is_empty(), "H.264: {:?}", report.bad);
    assert_eq!(report.aspect_idcs, vec![3, 5]);
}

#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn the_video_entry_switches_at_a_frame() {
    let (gpu, _card) = gpu();
    if worker().is_none() {
        {
            let why = String::from("skipped: no tb-encworker (set TB_ENCWORKER)");
            assert!(
                std::env::var_os("TB_ALLOW_SKIP").is_some(),
                "this test cannot run here: {why} (TB_ALLOW_SKIP=1 lets it skip)"
            );
            eprintln!("SKIPPED, NOT A PASS: {why}")
        };
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let (secs, at) = (6.0, 2.0);
    let h264 = "format = \"480i\", max_kbps = 4000, codec = \"h264\"";
    // (b's own PIDs, its PMT, and the CVCT; the null packets fill what the others leave)
    let b_or_tables = |p: &u16| [0x40, 0x41, 0x1FFB, 0x1FFF].contains(p);
    for (name, from, to) in [("to-h264", B480, h264), ("to-mpeg2", h264, B480)] {
        let base = plant(&gpu, false, "", "A", from);
        let none = run(d, &format!("{name}-none"), &base, &[], secs);
        let r = run(
            d,
            name,
            &base,
            &[(at, plant(&gpu, false, "", "A", to))],
            secs,
        );
        assert_eq!(r.results, vec!["applied"], "{name}");
        let diff = differing(&pids(&none.ts[0]), &pids(&r.ts[0]));
        assert!(diff.iter().all(b_or_tables), "{name}: {diff:x?}");
        assert!(
            diff.contains(&0x41) && diff.contains(&0x40),
            "{name}: {diff:x?}"
        );
        assert_eq!(
            differing(&pids(&none.ts[1]), &pids(&r.ts[1])),
            Vec::<u16>::new(),
            "{name}: carrier 2"
        );
        clean(&r.ts[0], name);
        let (before, after) = (
            pmt_versions(&none.ts[0], 0x40),
            pmt_versions(&r.ts[0], 0x40),
        );
        assert_eq!(
            after,
            vec![before[0], (before[0] + 1) % 32],
            "{name}: PMT versions"
        );
        let c = cvct_versions(&r.ts[0]);
        assert_eq!(c.len(), 2, "{name}: CVCT versions {c:?}");
        let (m2v, avc) = split_codecs(&r.ts[0], 0x41);
        assert!(
            !m2v.is_empty() && !avc.is_empty(),
            "{name}: both codecs on air"
        );
        let m2v_es: Vec<u8> = m2v.iter().flat_map(|p| p.data.clone()).collect();
        let avc_es: Vec<u8> = avc.iter().flat_map(|p| p.data.clone()).collect();
        // the codec before comes first, every one of its PES before the other's
        let kinds: Vec<bool> = demux(&r.ts[0], 0x41)
            .iter()
            .map(|p| p.data.starts_with(&[0, 0, 0, 1, 0x09]))
            .collect();
        let ordered = if name == "to-h264" {
            kinds.windows(2).all(|w| w[0] <= w[1])
        } else {
            kinds.windows(2).all(|w| w[0] >= w[1])
        };
        assert!(ordered, "{name}: the codecs interleave");
        let report = check_h264(&avc);
        assert!(report.bad.is_empty(), "{name}: H.264: {:?}", report.bad);
        let seqs = m2v_es.windows(4).filter(|w| *w == [0, 0, 1, 0xB3]).count();
        assert!(seqs >= 1, "{name}: no MPEG-2 sequence");
        let verify = tb_m2v_verify::verify(
            &m2v_es,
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
        .map(|s| verify.count_severity(s))
        .sum();
        assert_eq!(s123, 0, "{name}: tb-m2v-verify");
        assert!(
            ffmpeg_clean(d, &format!("{name}.m2v"), &m2v_es, "mpegvideo"),
            "{name}: ffmpeg MPEG-2"
        );
        assert!(
            ffmpeg_clean(d, &format!("{name}.h264"), &avc_es, "h264"),
            "{name}: ffmpeg H.264"
        );
        let gap = pts_gap_ms(&r.ts[0], 0x41);
        assert!(gap < 110.0, "{name}: a hole of {gap:.1} ms in b's pictures");
        eprintln!("{name}: largest gap between pictures {gap:.1} ms; PMT {after:?}; CVCT {c:?}");
    }
    // Captions turned on: in b's running stream (no new stream), its PMT announcing them
    // before their first byte. b's live input is a file input (synthetic, offline) with a
    // subtitle file.
    let srt = d.join("b.srt");
    std::fs::write(&srt, "1\n00:00:00,500 --> 00:00:05,000\nHello\n").unwrap();
    let file = subtitled_input(d, &srt);
    let with = |from: &str| {
        plant(
            &gpu,
            false,
            &file,
            "A",
            &format!("{B480} }}\nlive_input = \"f\"\ncaptions = {{ from = \"{from}\""),
        )
    };
    let base = with("off");
    let none = run_inputs(d, "captions-none", &base, &[], secs);
    let r = run_inputs(
        d,
        "captions-on",
        &base,
        &[(at, with("input_subtitles"))],
        secs,
    );
    assert_eq!(r.results, vec!["applied"], "captions on");
    let diff = differing(&pids(&none.ts[0]), &pids(&r.ts[0]));
    // (and the guide: the EIT describes each event's caption services, A/65 §6.9.2)
    assert!(
        diff.iter()
            .all(|p| [0x40, 0x41, 0x1FFF].contains(p) || psip(*p)),
        "captions on: {diff:x?}"
    );
    assert_eq!(
        differing(&pids(&none.ts[1]), &pids(&r.ts[1])),
        Vec::<u16>::new(),
        "captions on: carrier 2"
    );
    clean(&r.ts[0], "captions on");
    m2v_clean(&r.ts[0], 0x41, 1);
    no_new_stream(&r.ts[0], 0x41, "captions on");
    captions_announced(&r.ts[0], 0x40, 0x41, "captions on");
    let (before, after) = (
        pmt_versions(&none.ts[0], 0x40),
        pmt_versions(&r.ts[0], 0x40),
    );
    assert_eq!(
        after,
        vec![before[0], (before[0] + 1) % 32],
        "captions: PMT versions"
    );
}

/// A file input `f` with the subtitle file `srt` (played as a synthetic input offline:
/// `run_inputs`).
fn subtitled_input(d: &Path, srt: &Path) -> String {
    std::fs::write(d.join("f.ts"), []).unwrap();
    format!(
        "[[input.file]]\nid = \"f\"\npath = \"{}\"\nsubtitles = [ {{ path = \"{}\" }} ]\n",
        d.join("f.ts").display(),
        srt.display()
    )
}

/// The MPEG-2 stream of `pid` is one encoder session: no sequence_end_code before its last
/// picture (an encoder switch ends one stream and starts another, `m2v_clean`).
fn no_new_stream(ts: &[u8], pid: u16, what: &str) {
    let es: Vec<u8> = demux(ts, pid).into_iter().flat_map(|p| p.data).collect();
    let ends: Vec<usize> = es
        .windows(4)
        .enumerate()
        .filter(|(_, w)| *w == [0, 0, 1, 0xB7])
        .map(|(i, _)| i)
        .collect();
    assert!(
        ends.iter().all(|&i| i + 4 >= es.len()),
        "{what}: a sequence end code inside the stream (a new encoder session) at {ends:?} of {}",
        es.len()
    );
}

/// Every picture of `video` carries only caption services that the PMT on `pmt` announced
/// before its first byte (A/65 §6.9.2; `common::captions_on_air`, which reads the stream as a
/// receiver does). Returns the pictures.
fn captions_announced(
    ts: &[u8],
    pmt: u16,
    video: u16,
    what: &str,
) -> Vec<common::CaptionedPicture> {
    let pics = common::captions_on_air(ts, pmt, video);
    for p in &pics {
        assert!(
            p.sent.iter().all(|s| p.announced.contains(s)),
            "{what}: the picture at {} ms carries {:?}, the PMT (version {:?}) announces {:?}",
            p.pts / 90,
            p.sent,
            p.pmt_version,
            p.announced
        );
    }
    pics
}

/// A reload that turns a program's captions off, and one that turns them on again, change
/// them in its running stream (SPEC "Captions", GUIDE's reload table): no new encoder session,
/// the captions' erase (EDM then ENM on CC1, each twice) after the last caption, the PMT
/// without the services after their last byte and with them before their first byte again,
/// each a new version; the carrier clean for `tb-ts-verify`, the other programs untouched.
#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn captions_change_in_the_running_stream() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let srt = d.join("b.srt");
    // a caption every second, each a second long
    let cues: String = (0..20)
        .map(|k| {
            format!(
                "{}\n00:00:{k:02},100 --> 00:00:{k:02},900\nline {k}\n\n",
                k + 1
            )
        })
        .collect();
    std::fs::write(&srt, cues).unwrap();
    let file = subtitled_input(d, &srt);
    let with = |captions: &str| {
        plant(
            &gpu,
            false,
            &file,
            "A",
            // (the format's raster and aspect: no encoder switch when the input comes on)
            &format!(
                "{B480}, raster = \"format\", aspect = \"4:3\" }}\nlive_input = \"f\"\n\
                 captions = {{ {captions}"
            ),
        )
    };
    let on = with("from = \"input_subtitles\"");
    let off = with("from = \"off\"");
    let none = run_inputs(d, "cc-none", &on, &[], 8.0);
    let r = run_inputs(d, "cc-off-on", &on, &[(2.5, off), (5.0, on.clone())], 8.0);
    assert_eq!(r.results, vec!["applied", "applied"]);
    clean(&r.ts[0], "captions off and on");
    m2v_clean(&r.ts[0], 0x41, 1);
    no_new_stream(&r.ts[0], 0x41, "captions off and on");
    // the other programs: not touched (b's PIDs, the tables and the null packets differ)
    let diff = differing(&pids(&none.ts[0]), &pids(&r.ts[0]));
    assert!(
        diff.iter()
            .all(|p| [0x40, 0x41, 0x1FFF].contains(p) || psip(*p)),
        "{diff:x?}"
    );
    assert_eq!(
        differing(&pids(&none.ts[1]), &pids(&r.ts[1])),
        Vec::<u16>::new()
    );
    // b's PMT: four versions (none until its input says its tracks, with, without, with)
    let v = pmt_versions(&r.ts[0], 0x40);
    assert_eq!(v.len(), 4, "PMT versions {v:?}");
    let pics = captions_announced(&r.ts[0], 0x40, 0x41, "captions off and on");
    // captions, then none (no cc_data at all), then captions
    let mut runs: Vec<(bool, usize)> = Vec::new();
    for p in &pics {
        let on = p.has_cc;
        match runs.last_mut() {
            Some((o, n)) if *o == on => *n += 1,
            _ => runs.push((on, 1)),
        }
    }
    assert_eq!(
        runs.iter().map(|(o, _)| *o).collect::<Vec<_>>(),
        [true, false, true],
        "{runs:?}"
    );
    // the last CEA-608 pairs before the gap: EDM, EDM, ENM, ENM on CC1 (0x14 0x2C and
    // 0x14 0x2E with odd parity)
    let last_on = runs[0].1;
    let tail: Vec<[u8; 2]> = pics[..last_on]
        .iter()
        .flat_map(|p| p.pairs.iter().filter(|(f2, _)| !f2).map(|(_, d)| *d))
        .filter(|d| *d != [0x80, 0x80])
        .collect();
    let n = tail.len();
    assert_eq!(
        tail[n.saturating_sub(4)..],
        [[0x94, 0x2C], [0x94, 0x2C], [0x94, 0xAE], [0x94, 0xAE]],
        "the erase"
    );
    // withdrawn: no service announced in the gap (its pictures still in the encoder when the
    // services came back go out after that PMT, with nothing in them); announced again with
    // the first picture of the captions after it
    let gap = &pics[last_on..last_on + runs[1].1];
    assert!(
        gap.iter().any(|p| p.announced.is_empty()),
        "withdrawn in the gap"
    );
    let back = &pics[last_on + runs[1].1];
    assert_eq!(
        back.announced,
        [common::CaptionSvc::Cea608, common::CaptionSvc::Digital(1)]
    );
    let gap_ms = gap.len() as f64 * 1001.0 / 30.0;
    eprintln!("captions off for {gap_ms:.0} ms of pictures; PMT versions {v:?}");
}

/// Two caption languages (GUIDE "Captions": `captions.services`), English and Spanish, from
/// two subtitle files of b's live file input: on the air, read as a receiver reads them, CC1
/// and CEA-708 service 1 show the English, CC3 and service 2 the Spanish (CTA-608-E §4.1,
/// CTA-708-E §6.1), each picture carries only services its PMT announced before (A/65
/// §6.9.2), and the PMT says one CEA-608 data stream (CTA-708-E §4.5) and each CEA-708
/// service in its language. The carrier is clean for `tb-ts-verify` and the MPEG-2 for
/// `tb-m2v-verify`, every picture's `cc_data()` checked by the encoder as it is given it.
#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn two_caption_languages_on_air() {
    use tb_captions::cea608::Channel;
    use tb_captions::cea608::decode::Decoder as Dec608;
    use tb_captions::cea708::ServiceNumber;
    use tb_captions::cea708::decode::Decoder as Dec708;
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    // (on the input's clock: it is cut to 3 s after it starts)
    let (eng, spa) = (d.join("b.en.srt"), d.join("b.es.srt"));
    std::fs::write(&eng, "1\n00:00:04,000 --> 00:00:06,000\nHello\n").unwrap();
    std::fs::write(&spa, "1\n00:00:04,000 --> 00:00:06,000\nHola\n").unwrap();
    std::fs::write(d.join("f.ts"), []).unwrap();
    let file = format!(
        "[[input.file]]\nid = \"f\"\npath = \"{}\"\nsubtitles = [ \
         {{ path = \"{}\", language = \"spa\" }}, {{ path = \"{}\", language = \"eng\" }} ]\n",
        d.join("f.ts").display(),
        spa.display(),
        eng.display()
    );
    let text = plant(
        &gpu,
        false,
        &file,
        "A",
        &format!(
            "{B480}, raster = \"format\", aspect = \"4:3\" }}\nlive_input = \"f\"\n\
             captions = {{ from = \"input_subtitles\", services = [ {{ language = \"eng\" }}, \
             {{ language = \"spa\" }} ] "
        ),
    );
    let r = run_inputs(d, "two-languages", &text, &[], 8.0);
    clean(&r.ts[0], "two languages");
    m2v_clean(&r.ts[0], 0x41, 1);
    let pics = captions_announced(&r.ts[0], 0x40, 0x41, "two languages");
    let entries = common::last_caption_entries(&r.ts[0], 0x40, 0x41);
    assert_eq!(
        entries,
        [
            (common::CaptionSvc::Cea608, *b"eng"),
            (common::CaptionSvc::Digital(1), *b"eng"),
            (common::CaptionSvc::Digital(2), *b"spa"),
        ]
    );
    // read as a receiver reads them, in display order
    let mut cc1 = Dec608::new(Channel::Cc1);
    let mut cc3 = Dec608::new(Channel::Cc3);
    let mut s1 = Dec708::new(ServiceNumber::new(1).unwrap());
    let mut s2 = Dec708::new(ServiceNumber::new(2).unwrap());
    let (mut t1, mut t3, mut u1, mut u2) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for p in &pics {
        for c in &p.constructs {
            let (valid, ty, data) = (c[0] & 0x04 != 0, c[0] & 0x03, [c[1], c[2]]);
            match ty {
                0 if valid && cc1.feed(data) => t1.push(cc1.text().trim().to_owned()),
                1 if valid && cc3.feed(data) => t3.push(cc3.text().trim().to_owned()),
                0 | 1 => {}
                _ => {
                    if s1.feed(valid, ty, data) {
                        u1.push(s1.svc.text().trim().to_owned());
                    }
                    if s2.feed(valid, ty, data) {
                        u2.push(s2.svc.text().trim().to_owned());
                    }
                }
            }
        }
    }
    for (what, seen, want, not) in [
        ("CC1", &t1, "Hello", "Hola"),
        ("CC3", &t3, "Hola", "Hello"),
        ("service 1", &u1, "Hello", "Hola"),
        ("service 2", &u2, "Hola", "Hello"),
    ] {
        assert!(
            seen.iter().any(|t| t == want) && !seen.iter().any(|t| t == not),
            "{what}: {seen:?}"
        );
    }
    assert_eq!(cc1.parity_errors + cc3.parity_errors, 0);
    assert_eq!(s1.reassembler().seq_breaks, 0);
}

/// Each change of what a receiver shows, with the presentation time (90 kHz) of the picture
/// that made it.
type ShownChanges = Vec<(i64, String)>;

/// What a receiver shows of CC1 and of CEA-708 service 1 through `pics` (display order): each
/// change of the text on the screen, the first state (nothing) left out. Service 1's text is
/// followed by ` @` and the horizontal anchor of each window showing text (CTA-708-E §8.4.5:
/// on the grid of the display's aspect, 210 columns at 16:9, 160 at 4:3).
fn shown_changes(pics: &[common::CaptionedPicture]) -> (ShownChanges, ShownChanges) {
    use tb_captions::cea608::Channel;
    use tb_captions::cea608::decode::Decoder as Dec608;
    use tb_captions::cea708::ServiceNumber;
    use tb_captions::cea708::decode::Decoder as Dec708;
    let mut cc1 = Dec608::new(Channel::Cc1);
    let mut s1 = Dec708::new(ServiceNumber::new(1).unwrap());
    let (mut t1, mut u1): (ShownChanges, ShownChanges) = (Vec::new(), Vec::new());
    let push = |v: &mut ShownChanges, pts: i64, t: String| {
        if v.last().map_or(!t.is_empty(), |(_, l)| *l != t) {
            v.push((pts, t));
        }
    };
    for p in pics {
        for c in &p.constructs {
            let (valid, ty, data) = (c[0] & 0x04 != 0, c[0] & 0x03, [c[1], c[2]]);
            match ty {
                0 if valid && cc1.feed(data) => push(&mut t1, p.pts, cc1.text().trim().into()),
                0 | 1 => {}
                _ => {
                    if s1.feed(valid, ty, data) {
                        let mut t: String = s1.svc.text().trim().into();
                        for (id, rows) in s1.svc.screen() {
                            if let (false, Some(w)) = (rows.is_empty(), s1.svc.window(id)) {
                                t.push_str(&format!(" @{}", w.ah));
                            }
                        }
                        push(&mut u1, p.pts, t);
                    }
                }
            }
        }
    }
    assert_eq!(cc1.parity_errors, 0);
    assert_eq!(s1.reassembler().seq_breaks, 0);
    (t1, u1)
}

/// Program b, captions from its live input's subtitle file, its video entry `video` before a
/// reload at 6 s and `after` from it: what a receiver shows of CC1 and of CEA-708 service 1
/// ([`shown_changes`]). The first caption is on the screen at the reload (on the input's clock
/// 4 to 9 s; the input is on air from about 3 s, `source::FallbackTimes::promote_after`), the
/// second, 10 to 11 s, after it. The reload's switch is made: two MPEG-2 sessions, each clean,
/// the carrier clean.
fn captions_across_a_switch(name: &str, video: &str, after: &str) -> (ShownChanges, ShownChanges) {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let srt = d.join("b.srt");
    std::fs::write(
        &srt,
        "1\n00:00:04,000 --> 00:00:09,000\nBefore and after\n\n\
         2\n00:00:10,000 --> 00:00:11,000\nAfter the switch\n",
    )
    .unwrap();
    let file = subtitled_input(d, &srt);
    let with = |v: &str| {
        plant(
            &gpu,
            false,
            &file,
            "A",
            &format!("{v} }}\nlive_input = \"f\"\ncaptions = {{ from = \"input_subtitles\""),
        )
    };
    let r = run_inputs(d, name, &with(video), &[(6.0, with(after))], 14.0);
    assert_eq!(r.results, vec!["applied"], "{name}");
    clean(&r.ts[0], name);
    m2v_clean(&r.ts[0], 0x41, 2);
    let pics = captions_announced(&r.ts[0], 0x40, 0x41, name);
    let (t1, u1) = shown_changes(&pics);
    eprintln!("{name}: CC1: {t1:?}\n{name}: service 1: {u1:?}");
    (t1, u1)
}

/// The changes `seen` are `want`, and the second caption (`want[at]`) comes six seconds after
/// the first, as the cues say, within two frames (67 ms; CTA-608-E B.11.7 calls 1 to 4 frames
/// unobjectionable, and the captioner places a cue within a field period: a frame for the
/// rounding of each of the two times). The pictures between have the input's time: a switch
/// freezes the picture and the input goes on, so the output's time of an input picture is the
/// same before and after it.
fn shown_as(what: &str, seen: &ShownChanges, want: &[&str], at: usize) {
    let texts: Vec<&str> = seen.iter().map(|(_, t)| t.as_str()).collect();
    assert_eq!(texts, want, "{what}: {seen:?}");
    let apart_ms = (seen[at].0 - seen[0].0) as f64 / 90.0;
    assert!(
        (apart_ms - 6000.0).abs() <= 2.0 * 1001.0 / 30.0,
        "{what}: the captions {apart_ms:.0} ms apart, not 6000: {seen:?}"
    );
}

/// An encoder switch with the same caption source goes on showing the same caption (GUIDE §4:
/// the clear is for a change of caption source, "what the old source put on the screen is
/// cleared"; here the source does not change). A reload changes b's `max_kbps` (a new encoder
/// session, SPEC §12.1) while a caption of its live input's subtitle file is on the screen:
/// a receiver shows it without a break (no EDM on CC1, no DeleteWindows on CEA-708 service 1
/// before the cue's end), and the next caption comes in time with the pictures
/// ([`shown_as`]).
#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn an_encoder_switch_keeps_the_caption_on_the_screen() {
    // (the format's raster and aspect: no encoder switch when the input comes on)
    let v = |kbps: u32| {
        format!("format = \"480i\", max_kbps = {kbps}, raster = \"format\", aspect = \"4:3\"")
    };
    let (t1, u1) = captions_across_a_switch("cc-switch", &v(4000), &v(5000));
    let want = ["Before and after", "", "After the switch", ""];
    shown_as("CC1", &t1, &want, 2);
    let want = ["Before and after @79", "", "After the switch @79", ""];
    shown_as("CEA-708 service 1", &u1, &want, 2);
}

/// A switch that changes the display aspect (4:3 to 16:9, SPEC §8.2) is a switch with the
/// same caption source too: CC1 shows the caption without a break, and CEA-708 service 1
/// moves it onto the 16:9 grid (its centered window anchored at column 104 of 210, not 79 of
/// 160: CTA-708-E §8.2, §8.4.5) without a break: the caption is replaced, never cleared first.
#[test]
#[ignore = "fault: at an aspect switch the captioner starts anew on the other CEA-708 grid with its own erase (EDM, DeleteWindows), so the caption on the screen blinks; GUIDE §4 clears only for a change of caption source"]
fn an_aspect_switch_moves_the_caption_without_a_break() {
    let v = |aspect: &str| {
        format!("format = \"480i\", max_kbps = 4000, raster = \"format\", aspect = \"{aspect}\"")
    };
    let (t1, u1) = captions_across_a_switch("cc-aspect", &v("4:3"), &v("16:9"));
    let want = ["Before and after", "", "After the switch", ""];
    shown_as("CC1", &t1, &want, 2);
    let want = [
        "Before and after @79",
        "Before and after @104",
        "",
        "After the switch @104",
        "",
    ];
    shown_as("CEA-708 service 1", &u1, &want, 3);
}

/// A second reload that changes the video entry again while the first one's switch is still
/// on its way (its new stream's first access unit not yet coded) must not separate any PMT
/// from the MGT and CVCT that describe it: the storm's `VCT-SLD` (SPEC §13.4). Each switch
/// carries its own tables, built for exactly the entry it puts on air; none proceeds without
/// them. The second reload comes 0.05 to 0.6 s after the first: before, at and after the first
/// H.264 access unit (x264's latency is about 0.37 s).
#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn a_switch_never_goes_without_its_tables() {
    let (gpu, _card) = gpu();
    if worker().is_none() {
        {
            let why = String::from("skipped: no tb-encworker (set TB_ENCWORKER)");
            assert!(
                std::env::var_os("TB_ALLOW_SKIP").is_some(),
                "this test cannot run here: {why} (TB_ALLOW_SKIP=1 lets it skip)"
            );
            eprintln!("SKIPPED, NOT A PASS: {why}")
        };
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let h264 = "format = \"480i\", max_kbps = 4000, codec = \"h264\"";
    let base = plant(&gpu, false, "", "A", B480);
    let none = run(d, "race-none", &base, &[], 8.0);
    for (k, gap) in [0.05, 0.2, 0.35, 0.6].into_iter().enumerate() {
        let name = format!("race-{k}");
        let r = run(
            d,
            &name,
            &base,
            &[
                (2.0, plant(&gpu, false, "", "A", h264)),
                (2.0 + gap, plant(&gpu, false, "", "A", B480)),
            ],
            8.0,
        );
        assert_eq!(r.results, vec!["applied", "applied"], "{name}");
        clean(&r.ts[0], &name);
        assert_eq!(
            differing(&pids(&none.ts[1]), &pids(&r.ts[1])),
            Vec::<u16>::new(),
            "{name}: carrier 2"
        );
        let (pmt, cvct) = (pmt_versions(&r.ts[0], 0x40), cvct_versions(&r.ts[0]));
        // (each version one more than the last; the CVCT moves with the PMT)
        assert!(
            pmt.windows(2).all(|w| w[1] == (w[0] + 1) % 32),
            "{name}: PMT {pmt:?}"
        );
        assert!(
            cvct.windows(2).all(|w| w[1] == (w[0] + 1) % 32),
            "{name}: CVCT {cvct:?}"
        );
        let gap_ms = pts_gap_ms(&r.ts[0], 0x41);
        assert!(gap_ms < 110.0, "{name}: a hole of {gap_ms:.1} ms");
        eprintln!("{name}: PMT {pmt:?} CVCT {cvct:?} largest gap {gap_ms:.1} ms");
    }
}

/// Program b's audio line in the plant, with `tracks` in place of its one stereo track.
fn with_b_audio(text: &str, tracks: &str) -> String {
    let at = text.find("number = 2\n").unwrap();
    let k = at + text[at..].find("audio = [ { rate_kbps = 192 } ]").unwrap();
    format!(
        "{}audio = [ {tracks} ]{}",
        &text[..k],
        &text[k + "audio = [ { rate_kbps = 192 } ]".len()..]
    )
}

/// The AC-3 (or E-AC-3) frames of `pid`, as one elementary stream.
fn audio_es(ts: &[u8], pid: u16) -> Vec<u8> {
    demux(ts, pid).into_iter().flat_map(|p| p.data).collect()
}

/// Audio tracks by reload (SPEC §13.4): a track added, recoded (layout and rate) and taken
/// off on program b, each step at its frame. Carrier 2 and program a are byte-identical to a
/// run without the reload; so are b's video and, where it is not the stepped track, its
/// other audio; the PMT steps by one per track, the CVCT with it; `tb-ts-verify` nothing at
/// S1-S3 (`EQAM-VIDEO-DRY` among them); ffmpeg decodes each track strictly.
#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn audio_tracks_change_at_their_frames() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let secs = 6.0;
    let one = "{ rate_kbps = 192 }";
    let two = "{ rate_kbps = 192 }, { language = \"spa\", rate_kbps = 192 }";
    let wide = "{ rate_kbps = 384, layout = \"5.1\" }";
    let b_untouched = |p: &u16| [0x40, 0x1FFB, 0x1FFF].contains(p) || psip(*p);
    for (name, from, to, stepped) in [
        ("add", one, two, 0x45u16),
        ("remove", two, one, 0x45),
        ("recode", one, wide, 0x44),
    ] {
        let base = with_b_audio(&plant(&gpu, false, "", "A", B480), from);
        let none = run(d, &format!("{name}-none"), &base, &[], secs);
        let r = run(
            d,
            name,
            &base,
            &[(2.0, with_b_audio(&plant(&gpu, false, "", "A", B480), to))],
            secs,
        );
        assert_eq!(r.results, vec!["applied"], "{name}");
        assert_eq!(
            differing(&pids(&none.ts[1]), &pids(&r.ts[1])),
            Vec::<u16>::new(),
            "{name}: carrier 2"
        );
        let diff = differing(&pids(&none.ts[0]), &pids(&r.ts[0]));
        assert!(
            diff.iter().all(|p| *p == stepped || b_untouched(p)),
            "{name}: {diff:x?}"
        );
        assert!(
            diff.contains(&stepped) && diff.contains(&0x40),
            "{name}: {diff:x?}"
        );
        clean(&r.ts[0], name);
        let (before, after) = (
            pmt_versions(&none.ts[0], 0x40),
            pmt_versions(&r.ts[0], 0x40),
        );
        assert_eq!(after, vec![before[0], (before[0] + 1) % 32], "{name}: PMT");
        let c = cvct_versions(&r.ts[0]);
        assert!(
            c.windows(2).all(|w| w[1] == (w[0] + 1) % 32),
            "{name}: CVCT {c:?}"
        );
        for pid in [0x44u16, 0x45] {
            let es = audio_es(&r.ts[0], pid);
            if !es.is_empty() {
                assert!(
                    ffmpeg_clean(d, &format!("{name}-{pid:x}.ac3"), &es, "ac3"),
                    "{name}: ffmpeg on 0x{pid:x}"
                );
            }
        }
        eprintln!("{name}: differs on {diff:x?}; PMT {after:?}; CVCT {c:?}");
    }
}

/// With the statmux, a wider track takes rate only after video has given it up: the
/// program's track goes from stereo 192 to 5.1 448 by reload; video makes room first
/// (`Σ mux rates ≤ pool` holds in the controller at every command, its test), every carrier
/// is clean at S1-S3 with no PID running dry, and carrier 2 is byte-identical. Program a's
/// video is not byte-identical here: it shares the pool with b's audio.
#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn a_wider_track_waits_for_the_statmux() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let base = plant(&gpu, true, "", "A", B480);
    let none = run(d, "sm-none", &base, &[], 6.0);
    let wide = with_b_audio(
        &plant(&gpu, true, "", "A", B480),
        "{ rate_kbps = 448, layout = \"5.1\" }, { language = \"spa\", rate_kbps = 192 }",
    );
    let r = run(d, "sm-wide", &base, &[(2.0, wide.clone())], 6.0);
    assert_eq!(r.results, vec!["applied"]);
    assert_eq!(
        differing(&pids(&none.ts[1]), &pids(&r.ts[1])),
        Vec::<u16>::new(),
        "carrier 2"
    );
    clean(&r.ts[0], "statmux wide");
    assert!(!audio_es(&r.ts[0], 0x45).is_empty(), "the added track");
    // and back, the PID's guard: the track taken off and added again at once. The server
    // waits the guard out (refused until 2026-12-03): the reload is started, and applied
    // 5 s after the reload that took the track off (the guard counts from that reload; the
    // old track's last frames leave the mux a delay later, so the PID is silent a little less)
    let back = run(
        d,
        "sm-back",
        &base,
        &[(2.0, wide.clone()), (4.0, base.clone()), (4.5, wide)],
        12.0,
    );
    assert_eq!(
        back.results,
        vec!["applied", "applied", "started", "applied"]
    );
    assert!(
        back.reports[2].waiting.iter().any(|w| w.contains("0x0045")),
        "{:?}",
        back.reports[2]
    );
    clean(&back.ts[0], "statmux back");
    let (gap, from, to) = longest_silence_s(&back.ts[0], 0x45);
    assert!(
        gap > 3.5 && from > 4.0 && to >= 9.0,
        "PID 0x45 rested {gap:.2} s, from {from:.2} to {to:.2}"
    );
    assert!(to < 11.5, "the track came back at {to:.2} s");
}

/// For each PES of `pid`: its DTS less the STC at its last packet, ms (how long before its
/// decoding time it was in the decoder's buffer whole). The STC is the last PCR's (on any PID)
/// carried on at the carrier's rate.
fn end_margins_ms(ts: &[u8], pid: u16) -> Vec<(i64, f64)> {
    let tick = 188.0 * 8.0 * 27e6 / RATE as f64;
    let mut pcr: Option<(usize, f64)> = None;
    let mut out = Vec::new();
    let mut open: Option<i64> = None;
    let mut last_at = 0.0;
    for (i, p) in ts.as_chunks::<188>().0.iter().enumerate() {
        let afc = (p[3] >> 4) & 3;
        if afc & 2 != 0 && p[4] >= 7 && p[5] & 0x10 != 0 {
            let b = &p[6..12];
            let base = (u64::from(b[0]) << 25)
                | (u64::from(b[1]) << 17)
                | (u64::from(b[2]) << 9)
                | (u64::from(b[3]) << 1)
                | (u64::from(b[4]) >> 7);
            let ext = (u64::from(b[4] & 1) << 8) | u64::from(b[5]);
            pcr = Some((i, (base * 300 + ext) as f64));
        }
        if ((u16::from(p[1] & 0x1F) << 8) | u16::from(p[2])) != pid || afc & 1 == 0 {
            continue;
        }
        let Some((i0, c0)) = pcr else { continue };
        let at = c0 + (i - i0) as f64 * tick;
        if p[1] & 0x40 != 0 {
            if let Some(dts) = open.take() {
                out.push((dts, (dts * 300) as f64 / 27_000.0 - last_at / 27_000.0));
            }
            let off = if afc & 2 != 0 {
                5 + usize::from(p[4])
            } else {
                4
            };
            if let Ok(h) = tb_ts::pes::parse(&p[off..]) {
                open = h.dts.or(h.pts).map(|t| t.get() as i64);
            }
        }
        last_at = at;
    }
    if let Some(dts) = open {
        out.push((dts, (dts * 300) as f64 / 27_000.0 - last_at / 27_000.0));
    }
    out
}

/// The STC of the first packet with a payload on `pid`, s (the last PCR's, carried on at the
/// carrier's rate).
fn first_packet_s(ts: &[u8], pid: u16) -> Option<f64> {
    let tick = 188.0 * 8.0 * 27e6 / RATE as f64;
    let mut pcr: Option<(usize, f64)> = None;
    for (i, p) in ts.as_chunks::<188>().0.iter().enumerate() {
        let afc = (p[3] >> 4) & 3;
        if afc & 2 != 0 && p[4] >= 7 && p[5] & 0x10 != 0 {
            let b = &p[6..12];
            let base = (u64::from(b[0]) << 25)
                | (u64::from(b[1]) << 17)
                | (u64::from(b[2]) << 9)
                | (u64::from(b[3]) << 1)
                | (u64::from(b[4]) >> 7);
            pcr = Some((
                i,
                (base * 300 + (u64::from(b[4] & 1) << 8 | u64::from(b[5]))) as f64,
            ));
        }
        if ((u16::from(p[1] & 0x1F) << 8) | u16::from(p[2])) == pid
            && afc & 1 != 0
            && let Some((i0, c0)) = pcr
        {
            return Some((c0 + (i - i0) as f64 * tick) / 27e6);
        }
    }
    None
}

/// The longest time without a packet on `pid` between its first packet and its last, s, with
/// the stream times it began and ended at (by the packets' places at the carrier's rate).
fn longest_silence_s(ts: &[u8], pid: u16) -> (f64, f64, f64) {
    let at = |i: usize| i as f64 * 188.0 * 8.0 / RATE as f64;
    let mut best = (0.0, 0.0, 0.0);
    let mut last: Option<usize> = None;
    for (i, p) in ts.as_chunks::<188>().0.iter().enumerate() {
        if ((u16::from(p[1] & 0x1F) << 8) | u16::from(p[2])) != pid {
            continue;
        }
        if let Some(l) = last
            && at(i) - at(l) > best.0
        {
            best = (at(i) - at(l), at(l), at(i));
        }
        last = Some(i);
    }
    best
}

/// The PTS (s) of the first PES of `pid`.
fn first_pts_s(ts: &[u8], pid: u16) -> Option<f64> {
    demux(ts, pid).first().map(|p| p.pts as f64 / 90_000.0)
}

/// The order of a stream's start (SPEC §5.6): each carrier's audio leaves only once the video
/// of every program of the carrier has sent its first packet (the modulator re-buffers about
/// 150 ms after the first audio packet, and video that begins after that re-buffer makes a
/// second one, measured on the plant), and the sound begins with the first picture: the
/// audio's first PTS at or after the video's, within a frame (32 ms). The same within a program
/// a reload adds to a running carrier. Every carrier clean at S1 to S3 from its first packet.
#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn a_start_begins_with_the_video() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let r = run(
        dir.path(),
        "start",
        &plant(&gpu, false, "", "A", B480),
        &[],
        5.0,
    );
    let order = |ts: &[u8], progs: &[(u16, u16)], what: &str| {
        let last_video = progs
            .iter()
            .map(|(v, _)| first_packet_s(ts, *v).unwrap())
            .fold(0.0, f64::max);
        for (v, a) in progs {
            let fa = first_packet_s(ts, *a).unwrap();
            let (pv, pa) = (first_pts_s(ts, *v).unwrap(), first_pts_s(ts, *a).unwrap());
            eprintln!(
                "{what}: video PID {v:#x} first packet {:.3} s, audio {fa:.3} s; first PTS \
                 video {pv:.3} s, audio {pa:.3} s",
                first_packet_s(ts, *v).unwrap()
            );
            assert!(
                fa > last_video,
                "{what}: audio {fa:.3} s before video {last_video:.3} s"
            );
            assert!(
                pa >= pv && pa < pv + 0.032,
                "{what}: PTS video {pv:.3}, audio {pa:.3}"
            );
        }
    };
    clean(&r.ts[0], "start");
    clean(&r.ts[1], "start");
    order(&r.ts[0], &[(0x31, 0x34), (0x41, 0x44)], "start, carrier 1");
    order(&r.ts[1], &[(0x31, 0x34)], "start, carrier 2");
    // a program added to a running carrier: its video first too
    let base = plant_of(&gpu, false, &[(1, "a")], &[(1, "c")]);
    let more = plant_of(&gpu, false, &[(1, "a"), (2, "b")], &[(1, "c")]);
    let r = run(dir.path(), "added", &base, &[(2.0, more)], 7.0);
    assert_eq!(r.results, ["applied"]);
    clean(&r.ts[0], "added");
    order(&r.ts[0], &[(0x41, 0x44)], "program added");
}

/// No picture of a switch's new stream is dropped as late (found on the plant, 2026-12-01: 14
/// pictures dropped about 7 s after the start, after the 704-to-720 raster switch of a
/// passthrough program's DVD input, before its first entry into passthrough). Two causes,
/// each shown here by program b, live on a synthetic input at 1080i near its ceiling, whose
/// ceiling a reload raises 10 % (a switch):
///
/// - The switch fill. The old session went on to the new stream's first picture by coding its
///   last frame again: after a B picture that is a P picture against the anchor before it,
///   full size at the cap, and the new stream's first group waited behind those pictures.
///   Without the statmux: 10 pictures dropped. Now the old session holds (its pictures are
///   repeats, a few hundred bytes).
/// - The statmux's grant. The mux took the rate the program had when the switch was decided
///   with the new stream's first access unit, a second or more later, and so undid the raise
///   the statmux had made meanwhile: the encoder coded at 2.75 Mbit/s, the mux delivered at
///   2.5. With the statmux and the fill fixed: 28 pictures dropped, `PTS-REPETITION`.
///
/// Now, with and without the statmux: the carrier clean, the stream clean, every picture whole
/// in the decoder's buffer before its DTS, no hole in the pictures.
#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn a_switch_drops_no_picture_as_late() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    std::fs::write(d.join("x.ts"), b"").unwrap();
    let input = format!(
        "[[input.file]]\nid = \"x\"\npath = \"{}\"\n",
        d.join("x.ts").display()
    );
    for statmux in [false, true] {
        // (1080i at a low ceiling: the synthetic picture fills the encoder's rate)
        let with = |kbps: u32| {
            plant(
                &gpu,
                statmux,
                &input,
                "A",
                &format!(
                    "format = \"1080i\", max_kbps = {kbps}, min_kbps = 2100, raster = \"format\""
                ),
            )
            .replace("id = \"b\"\n", "id = \"b\"\nlive_input = \"x\"\n")
        };
        let name = format!("raise-{statmux}");
        let r = run_inputs(d, &name, &with(2500), &[(7.0, with(2750))], 14.0);
        assert_eq!(r.results, vec!["applied"]);
        let margins = end_margins_ms(&r.ts[0], 0x41);
        let worst = margins.iter().map(|m| m.1).fold(f64::INFINITY, f64::min);
        eprintln!(
            "{name}: b: {} PES, least end margin {worst:.1} ms",
            margins.len()
        );
        clean(&r.ts[0], &name);
        m2v_clean(&r.ts[0], 0x41, 2);
        assert!(
            worst > 0.0,
            "{name}: a picture of b was not whole by its DTS"
        );
        // no picture lost (a late one is dropped up to the next key frame)
        let gap = pts_gap_ms(&r.ts[0], 0x41);
        assert!(gap <= 70.0, "{name}: {gap:.1} ms between two pictures of b");
    }
}

/// The plant of [`plant`] with inputs: two files `x` and `y` and a UDP input `u` (none of
/// them read: offline, every input is a synthetic source, distinct by its name), program b
/// on `b_live` (and `b_standby`), program a on `a_live`. `dir` holds the files the host
/// checks find readable.
fn plant_inputs(
    gpu: &str,
    dir: &Path,
    a_live: Option<&str>,
    b_live: Option<&str>,
    b_standby: Option<&str>,
    udp: &str,
) -> String {
    for f in ["x.ts", "y.ts"] {
        std::fs::write(dir.join(f), b"").unwrap();
    }
    let inputs = format!(
        "[[input.file]]\nid = \"x\"\npath = \"{x}\"\n\
         [[input.file]]\nid = \"y\"\npath = \"{y}\"\n\
         [[input.udp]]\nid = \"u\"\nbind = \"{udp}\"\n",
        x = dir.join("x.ts").display(),
        y = dir.join("y.ts").display(),
    );
    let wire = |id: &str, live: Option<&str>, standby: Option<&str>| {
        let mut s = format!("id = \"{id}\"\n");
        if let Some(l) = live {
            s.push_str(&format!("live_input = \"{l}\"\n"));
        }
        if let Some(l) = standby {
            s.push_str(&format!("standby_input = \"{l}\"\n"));
        }
        s
    };
    plant(gpu, false, &inputs, "A", B480)
        .replace("id = \"a\"\n", &wire("a", a_live, None))
        .replace("id = \"b\"\n", &wire("b", b_live, b_standby))
}

/// Whether the PES packets of `pid` (payload, PTS and DTS) are the same in two streams: the
/// elementary stream and its timing, whatever slots of the carrier its packets took.
fn same_pes(a: &[u8], b: &[u8], pid: u16) -> bool {
    let key = |ts: &[u8]| -> Vec<(i64, i64, Vec<u8>)> {
        demux(ts, pid)
            .into_iter()
            .map(|p| (p.pts, p.dts, p.data))
            .collect()
    };
    key(a) == key(b)
}

/// What every input change keeps (against `none`, the run without the reload): program a's
/// elementary streams (every PES: payload, PTS, DTS), its PMT and the PAT byte-identical, and
/// carrier 2 packet for packet; carrier 1 clean for `tb-ts-verify` at S1 to S3
/// (`EQAM-VIDEO-DRY` among them); b's video passes `tb-m2v-verify` and ffmpeg's strict decode
/// with no picture missing for more than two frame periods. The PIDs that differ.
fn input_change_kept(dir: &Path, name: &str, none: &Run, r: &Run, want: &[&str]) -> Vec<u16> {
    assert_eq!(r.results, want, "{name}");
    let diff = differing(&pids(&none.ts[0]), &pids(&r.ts[0]));
    // (a's packets share the carrier's slots with b's: when b's stream changes, as it does
    // with every change of its content, a's packets, and the PCRs in them, may go a slot or
    // two later; what they carry does not change)
    assert!(
        !diff.contains(&0x00) && !diff.contains(&0x30),
        "{name}: the PAT or a's PMT changed: {diff:x?}"
    );
    for pid in [0x31, 0x34] {
        assert!(
            same_pes(&none.ts[0], &r.ts[0], pid),
            "{name}: program a's PID {pid:#x} changed"
        );
    }
    assert_eq!(
        differing(&pids(&none.ts[1]), &pids(&r.ts[1])),
        Vec::<u16>::new(),
        "{name}: carrier 2"
    );
    clean(&r.ts[0], name);
    m2v_clean(&r.ts[0], 0x41, 1);
    let gap = pts_gap_ms(&r.ts[0], 0x41);
    assert!(gap < 70.0, "{name}: a hole of {gap:.1} ms in b's pictures");
    let es: Vec<u8> = demux(&r.ts[0], 0x41)
        .into_iter()
        .flat_map(|p| p.data)
        .collect();
    assert!(
        ffmpeg_clean(dir, &format!("{name}.m2v"), &es, "mpegvideo"),
        "{name}: ffmpeg"
    );
    diff
}

/// A reload that changes inputs (SPEC §9.5, §13.4), offline with synthetic inputs: program
/// b's live input reassigned, taken away, given back with a standby; a UDP input re-addressed
/// (its runner made anew, its program falls back and comes back); a storm of such reloads
/// with refused and invalid files mixed in. What every change keeps: [`input_change_kept`].
#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn inputs_change_through_the_fallback_chain() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let udp = "127.0.0.1:45871";
    let base = plant_inputs(&gpu, d, Some("u"), Some("x"), None, udp);
    let s = shift(&base);
    let (secs, at) = (12.0 + s, 5.0 + s);
    let none = run_inputs(d, "in-none", &base, &[], secs);
    clean(&none.ts[0], "inputs, no reload");
    // (a synthetic input is the same run after run: the comparisons below mean something)
    let again = run_inputs(d, "in-none-2", &base, &[], secs);
    assert_eq!(
        differing(&pids(&none.ts[0]), &pids(&again.ts[0])),
        Vec::<u16>::new(),
        "two runs of synthetic inputs differ"
    );
    // b's live input from x to y: b's video and sound change (they show y after the chain
    // has gone down and come back up), nothing else
    let r = run_inputs(
        d,
        "in-reassign",
        &base,
        &[(at, plant_inputs(&gpu, d, Some("u"), Some("y"), None, udp))],
        secs,
    );
    let diff = input_change_kept(d, "in-reassign", &none, &r, &["applied"]);
    assert!(
        diff.contains(&0x41),
        "in-reassign: b's video did not change: {diff:x?}"
    );
    // taken away, then given back with a standby
    let r = run_inputs(
        d,
        "in-away",
        &base,
        &[
            (at, plant_inputs(&gpu, d, Some("u"), None, None, udp)),
            (
                at + 3.0,
                plant_inputs(&gpu, d, Some("u"), Some("x"), Some("y"), udp),
            ),
        ],
        secs,
    );
    input_change_kept(d, "in-away", &none, &r, &["applied", "applied"]);
    // program a's UDP input re-addressed: a falls back and comes back on the new address;
    // b, which nothing changed, is untouched
    let r = run_inputs(
        d,
        "in-readdress",
        &base,
        &[(
            at,
            plant_inputs(&gpu, d, Some("u"), Some("x"), None, "127.0.0.1:45873"),
        )],
        secs,
    );
    assert_eq!(r.results, vec!["applied"]);
    assert!(
        !same_pes(&none.ts[0], &r.ts[0], 0x31),
        "in-readdress: a is the same"
    );
    for pid in [0x41, 0x44] {
        assert!(
            same_pes(&none.ts[0], &r.ts[0], pid),
            "in-readdress: b's PID {pid:#x} changed"
        );
    }
    clean(&r.ts[0], "in-readdress");
    // a storm: every 0.25 s b's inputs change, refused and invalid files mixed in
    let bodies = [
        plant_inputs(&gpu, d, Some("u"), Some("y"), None, udp),
        plant_inputs(&gpu, d, Some("u"), None, Some("x"), udp),
        format!("{base}\n[[carrier]]\nid = "),
        plant_inputs(&gpu, d, Some("u"), Some("x"), Some("y"), udp)
            .replace("[statmux]", "[output]\ndelay_ms = 1500\n[statmux]"),
        plant_inputs(&gpu, d, Some("u"), Some("x"), None, udp),
    ];
    let storm: Vec<(f64, String)> = (0..24)
        .map(|k| {
            (
                2.0 + s + 0.25 * f64::from(k),
                bodies[k as usize % 5].clone(),
            )
        })
        .collect();
    let want: Vec<&str> = (0..24)
        .map(|k| ["applied", "applied", "invalid", "refused", "applied"][k % 5])
        .collect();
    let r = run_inputs(d, "in-storm", &base, &storm, secs);
    input_change_kept(d, "in-storm", &none, &r, &want);
}

/// [`plant_inputs`] with program c (carrier 2) on `c_live` and `c_standby`.
fn plant_shared(
    gpu: &str,
    dir: &Path,
    b_live: Option<&str>,
    c_live: Option<&str>,
    c_standby: Option<&str>,
) -> String {
    let mut c = "id = \"c\"\n".to_owned();
    if let Some(l) = c_live {
        c.push_str(&format!("live_input = \"{l}\"\n"));
    }
    if let Some(l) = c_standby {
        c.push_str(&format!("standby_input = \"{l}\"\n"));
    }
    plant_inputs(gpu, dir, Some("u"), b_live, None, "127.0.0.1:45875").replace("id = \"c\"\n", &c)
}

/// One network input feeding several programs (SPEC §9.6), attached and detached by reloads
/// while it runs, offline with synthetic inputs. Program a is on UDP input `u` throughout.
/// Program c (carrier 2) is attached to `u` as its live input and detached again, then as its
/// standby: carrier 1, a's carrier, is identical to a run without the reloads packet for
/// packet, so the first program is not disturbed at all; carrier 2 stays clean and c's video
/// passes `tb-m2v-verify` and ffmpeg's strict decode. Program b moved from its file onto `u`
/// beside a: a's elementary streams are identical (its packets share carrier 1's slots with
/// b's), carrier 2 packet for packet.
#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn a_shared_input_attaches_and_detaches_programs() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let (secs, at) = (14.0, 5.0);
    let base = plant_shared(&gpu, d, Some("x"), None, None);
    let none = run_inputs(d, "sh-none", &base, &[], secs);
    let c_clean = |name: &str, r: &Run| {
        clean(&r.ts[1], name);
        m2v_clean(&r.ts[1], 0x31, 1);
        let gap = pts_gap_ms(&r.ts[1], 0x31);
        assert!(gap < 70.0, "{name}: a hole of {gap:.1} ms in c's pictures");
        let es: Vec<u8> = demux(&r.ts[1], 0x31)
            .into_iter()
            .flat_map(|p| p.data)
            .collect();
        assert!(
            ffmpeg_clean(d, &format!("{name}.m2v"), &es, "mpegvideo"),
            "{name}: ffmpeg"
        );
    };
    for (name, reloads) in [
        (
            "sh-live",
            vec![
                (at, plant_shared(&gpu, d, Some("x"), Some("u"), None)),
                (at + 5.0, base.clone()),
            ],
        ),
        (
            "sh-standby",
            vec![
                (at, plant_shared(&gpu, d, Some("x"), Some("y"), Some("u"))),
                (at + 5.0, plant_shared(&gpu, d, Some("x"), None, Some("u"))),
            ],
        ),
    ] {
        let r = run_inputs(d, name, &base, &reloads, secs);
        assert_eq!(r.results, vec!["applied", "applied"], "{name}");
        assert!(
            r.ts[0] == none.ts[0],
            "{name}: carrier 1 (program a on u) changed"
        );
        assert!(r.ts[1] != none.ts[1], "{name}: c did not change");
        c_clean(name, &r);
    }
    // b onto u beside a, and back
    let r = run_inputs(
        d,
        "sh-beside",
        &base,
        &[
            (at, plant_shared(&gpu, d, Some("u"), None, None)),
            (at + 5.0, base.clone()),
        ],
        secs,
    );
    let diff = input_change_kept(d, "sh-beside", &none, &r, &["applied", "applied"]);
    assert!(
        diff.contains(&0x41),
        "sh-beside: b did not change: {diff:x?}"
    );
}

/// A plant of two carriers with the programs `c1` and `c2` (number, id), each 480i with a
/// stereo AC-3 track, its channel `20.<the id's first byte>` and its source_id the same
/// number wherever it is (a program moved keeps its service: SPEC §13.4).
fn plant_of(gpu: &str, statmux: bool, c1: &[(u16, &str)], c2: &[(u16, &str)]) -> String {
    let with = |v: &[(u16, &str)]| -> Vec<(u16, String, String)> {
        v.iter()
            .map(|(n, id)| (*n, (*id).to_owned(), B480.to_owned()))
            .collect()
    };
    plant_videos(gpu, statmux, &with(c1), &with(c2))
}

/// [`plant_of`] with each program's video table (number, id, video).
fn plant_videos(
    gpu: &str,
    statmux: bool,
    c1: &[(u16, String, String)],
    c2: &[(u16, String, String)],
) -> String {
    let program = |(n, id, video): &(u16, String, String)| {
        format!(
            "[[carrier.program]]\nnumber = {n}\nid = \"{id}\"\nshort_name = \"{u}\"\n\
             virtual_channel = \"20.{s}\"\nsource_id = {s}\nvideo = {{ {video} }}\n\
             audio = [ {{ rate_kbps = 192 }} ]\n",
            s = u16::from(id.as_bytes()[0]),
            u = id.to_uppercase(),
        )
    };
    let all = |v: &[(u16, String, String)]| v.iter().map(program).collect::<String>();
    format!(
        "[tuning.gpu]\nkind = \"{gpu}\"\n[statmux]\nenabled = {statmux}\n\
         [[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n{}\
         [[carrier]]\nid = 2\ndestination = \"udp://239.1.1.2:5000\"\n{}",
        all(c1),
        all(c2)
    )
}

/// A program's PIDs by its number (SPEC §7.1): PMT, video, its first audio track.
fn pids_of(n: u16) -> [u16; 3] {
    let base = 0x30 + 0x10 * (n - 1);
    [base, base + 1, base + 4]
}

/// The PES of `pid` (data and time stamps) are the same in both runs.
fn same_es(a: &[u8], b: &[u8], pid: u16) -> bool {
    let (x, y) = (demux(a, pid), demux(b, pid));
    x.len() == y.len()
        && x.iter()
            .zip(&y)
            .all(|(p, q)| p.data == q.data && p.pts == q.pts && p.dts == q.dts)
}

/// The packets of `pid` that differ between two runs, of how many, and how many carry a PCR
/// (the PCR is stamped by the slot a packet goes in, so a program added or taken off moves
/// it, and the PES bytes after an adaptation field move with it).
fn packet_diff(a: &Pids, b: &Pids, pid: u16) -> (usize, usize, usize) {
    let empty = Vec::new();
    let (x, y) = (a.get(&pid).unwrap_or(&empty), b.get(&pid).unwrap_or(&empty));
    let pcr = |p: &[u8; 188]| p[3] & 0x20 != 0 && p[4] > 0 && p[5] & 0x10 != 0;
    let differ = x.iter().zip(y).filter(|(p, q)| p != q).count() + x.len().abs_diff(y.len());
    let with_pcr = y.iter().filter(|p| pcr(p)).count();
    (differ, x.len().max(y.len()), with_pcr)
}

/// The first packet of `pid` (with `version` of a section starting in it, when given).
fn first_packet(ts: &[u8], pid: u16, version: Option<u8>) -> Option<usize> {
    ts.as_chunks::<188>().0.iter().position(|p| {
        let x = (u16::from(p[1] & 0x1F) << 8) | u16::from(p[2]);
        x == pid
            && version.is_none_or(|v| {
                p[1] & 0x40 != 0 && p[3] & 0x20 == 0 && (p[10 + usize::from(p[4])] >> 1) & 0x1F == v
            })
    })
}

/// Programs added to running carriers, taken off and moved by reload (SPEC §13.4).
///
/// - Added (d, carrier 1 number 3): its PAT and PMT go before its first packet, the PAT's
///   and CVCT's versions step by one; its video starts at a sequence header and decodes
///   strictly; its audio is on air and decodes.
/// - Taken off (b): its streams end (the end code, the last frame), then its tables; its
///   PIDs are silent after; its streams decode strictly to their last picture and frame.
/// - Moved (c from carrier 2 to carrier 1 number 3, its channel and source_id the same).
/// - Its PIDs given again within the guard: refused. With the statmux: added, then another
///   taken off.
///
/// Always: carrier 2 (when untouched) byte-identical to no reload; the other programs'
/// elementary streams identical (their transport packets differ where PCRs land: printed);
/// `tb-ts-verify` nothing at S1-S3 (`EQAM-VIDEO-DRY` among them) on every carrier.
#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn programs_join_and_leave_running_carriers() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let secs = 7.0;
    let base = plant_of(&gpu, false, &[(1, "a"), (2, "b")], &[(1, "c")]);
    let none = run(d, "m-none", &base, &[], secs);
    let n1 = pids(&none.ts[0]);
    for (k, ts) in none.ts.iter().enumerate() {
        clean(ts, &format!("no reload, carrier {}", k + 1));
    }
    let pat = |ts: &[u8]| section_versions(ts, 0, 0x00);
    assert_eq!(pat(&none.ts[0]), vec![0]);

    // added
    let added = plant_of(&gpu, false, &[(1, "a"), (2, "b"), (3, "d")], &[(1, "c")]);
    let r = run(d, "m-add", &base, &[(2.0, added)], secs);
    assert_eq!(r.results, vec!["applied"]);
    assert!(r.ts[1] == none.ts[1], "carrier 2 differs");
    clean(&r.ts[0], "added, carrier 1");
    let r1 = pids(&r.ts[0]);
    for pid in [0x31, 0x34, 0x41, 0x44] {
        assert!(
            same_es(&none.ts[0], &r.ts[0], pid),
            "PID {pid:#x}: its PES differ"
        );
        let (differ, of, pcr) = packet_diff(&n1, &r1, pid);
        eprintln!("added: PID {pid:#x}: {differ} of {of} packets differ, {pcr} carry a PCR");
    }
    assert_eq!(pat(&r.ts[0]), vec![0, 1], "the PAT's version steps by one");
    let cv = cvct_versions(&r.ts[0]);
    assert_eq!(cv.len(), 2, "the CVCT: {cv:?}");
    assert_eq!((cv[0] + 1) % 32, cv[1]);
    let [pmt_d, vid_d, aud_d] = pids_of(3);
    let pat1 = first_packet(&r.ts[0], 0, Some(1)).unwrap();
    let pmt = first_packet(&r.ts[0], pmt_d, None).unwrap();
    assert!(pat1 < pmt, "the PAT before the new PMT");
    assert!(pmt < first_packet(&r.ts[0], vid_d, None).unwrap());
    assert!(pmt < first_packet(&r.ts[0], aud_d, None).unwrap());
    m2v_clean(&r.ts[0], vid_d, 1);
    let es: Vec<u8> = demux(&r.ts[0], vid_d)
        .into_iter()
        .flat_map(|p| p.data)
        .collect();
    assert!(
        es.starts_with(&[0, 0, 1, 0xB3]),
        "the new video starts at a sequence header"
    );
    assert!(
        ffmpeg_clean(d, "added.m2v", &es, "mpegvideo"),
        "the new video decodes"
    );
    assert!(ffmpeg_clean(
        d,
        "added.ac3",
        &audio_es(&r.ts[0], aud_d),
        "ac3"
    ));

    // taken off
    let removed = plant_of(&gpu, false, &[(1, "a")], &[(1, "c")]);
    let r = run(d, "m-remove", &base, &[(2.0, removed)], secs);
    assert_eq!(r.results, vec!["applied"]);
    assert!(r.ts[1] == none.ts[1], "carrier 2 differs");
    clean(&r.ts[0], "taken off, carrier 1");
    let r1 = pids(&r.ts[0]);
    for pid in [0x31, 0x34] {
        assert!(
            same_es(&none.ts[0], &r.ts[0], pid),
            "PID {pid:#x}: its PES differ"
        );
        let (differ, of, pcr) = packet_diff(&n1, &r1, pid);
        eprintln!("taken off: PID {pid:#x}: {differ} of {of} packets differ, {pcr} carry a PCR");
    }
    assert_eq!(pat(&r.ts[0]), vec![0, 1]);
    let [_, vid_b, aud_b] = pids_of(2);
    let es: Vec<u8> = demux(&r.ts[0], vid_b)
        .into_iter()
        .flat_map(|p| p.data)
        .collect();
    assert!(
        es.ends_with(&[0, 0, 1, 0xB7]),
        "b's video ends with its end code"
    );
    m2v_clean(&r.ts[0], vid_b, 1);
    assert!(ffmpeg_clean(d, "removed.m2v", &es, "mpegvideo"));
    assert!(ffmpeg_clean(
        d,
        "removed.ac3",
        &audio_es(&r.ts[0], aud_b),
        "ac3"
    ));
    let last_b = r.ts[0]
        .as_chunks::<188>()
        .0
        .iter()
        .rposition(|p| {
            let pid = (u16::from(p[1] & 0x1F) << 8) | u16::from(p[2]);
            pid == vid_b || pid == aud_b
        })
        .unwrap();
    let packets = r.ts[0].len() / 188;
    assert!(
        last_b < packets * 5 / 7,
        "b's PIDs are silent after it is taken off ({last_b} of {packets})"
    );

    // moved: c to carrier 1 as program 3, its channel and source_id the same
    let moved = plant_of(&gpu, false, &[(1, "a"), (2, "b"), (3, "c")], &[]);
    let r = run(d, "m-move", &base, &[(2.0, moved)], secs);
    assert_eq!(r.results, vec!["applied"]);
    clean(&r.ts[0], "moved, carrier 1");
    clean(&r.ts[1], "moved, carrier 2");
    for pid in [0x31, 0x34, 0x41, 0x44] {
        assert!(
            same_es(&none.ts[0], &r.ts[0], pid),
            "PID {pid:#x}: its PES differ"
        );
    }
    assert!(!demux(&r.ts[0], 0x51).is_empty(), "c on carrier 1");
    assert_eq!(pat(&r.ts[1]), vec![0, 1], "carrier 2's PAT drops c");

    // its PIDs again within the guard: the server waits the guard out (refused until
    // 2026-12-03), then the program joins
    let back = plant_of(&gpu, false, &[(1, "a"), (2, "e")], &[(1, "c")]);
    let r = run(
        d,
        "m-guard",
        &base,
        &[
            (2.0, plant_of(&gpu, false, &[(1, "a")], &[(1, "c")])),
            (3.0, back),
        ],
        11.0,
    );
    assert_eq!(r.results, vec!["applied", "started", "applied"]);
    clean(&r.ts[0], "guard, carrier 1");
    let (gap, _, to) = longest_silence_s(&r.ts[0], 0x41);
    assert!(
        gap > 4.0 && to >= 7.0,
        "PID 0x41 rested {gap:.2} s, to {to:.2}"
    );
    assert_eq!(last_pat_programs(&r.ts[0]), [1, 2]);

    // with the statmux: added, then another taken off
    let sm_base = plant_of(&gpu, true, &[(1, "a"), (2, "b")], &[(1, "c")]);
    let sm_add = plant_of(&gpu, true, &[(1, "a"), (2, "b"), (3, "d")], &[(1, "c")]);
    let sm_off = plant_of(&gpu, true, &[(1, "a"), (3, "d")], &[(1, "c")]);
    let r = run(d, "m-sm", &sm_base, &[(1.5, sm_add), (4.0, sm_off)], 8.0);
    assert_eq!(r.results, vec!["applied", "applied"]);
    clean(&r.ts[0], "statmux add and remove, carrier 1");
    clean(&r.ts[1], "statmux add and remove, carrier 2");
    assert!(
        !demux(&r.ts[0], 0x51).is_empty(),
        "d on air with the statmux"
    );
}

/// The size and frame_rate_code of each sequence header of the MPEG-2 video on `pid`, in
/// order, a run of equal ones as one.
fn m2v_sizes(ts: &[u8], pid: u16) -> Vec<(u32, u32, u8)> {
    let es: Vec<u8> = demux(ts, pid).into_iter().flat_map(|p| p.data).collect();
    let mut v = Vec::new();
    for i in 0..es.len().saturating_sub(8) {
        if es[i..i + 4] == [0, 0, 1, 0xB3] {
            let w = (u32::from(es[i + 4]) << 4) | u32::from(es[i + 5] >> 4);
            let h = (u32::from(es[i + 5] & 0xF) << 8) | u32::from(es[i + 6]);
            let x = (w, h, es[i + 7] & 0xF);
            if v.last() != Some(&x) {
                v.push(x);
            }
        }
    }
    v
}

/// A plant that started without a 59.94 Hz program takes one by reload (SPEC §13.4; until
/// 2026-12-03 refused, "the video hub's tick was set at start"): a 720p program is added to
/// carrier 1 of a plant of 480i and 1080i programs.
///
/// - The reload is applied. The new program's video is 1280×720 at 59.94 Hz
///   (frame_rate_code 7), starts at a sequence header, passes `tb-m2v-verify` and decodes;
///   its pictures are 1/59.94 s apart.
/// - The programs that did not change show nothing: carrier 2 is byte-identical to the run
///   without the reload, and on carrier 1 the elementary streams of a (480i) and b (1080i)
///   are the same, with the same time stamps.
/// - `tb-ts-verify` finds nothing at S1 to S3 on either carrier.
#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn a_720p_program_joins_a_plant_that_had_none() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let secs = 7.0;
    let p = |n: u16, id: &str, video: &str| (n, id.to_owned(), video.to_owned());
    let hd = "format = \"1080i\", max_kbps = 12000";
    let c1 = vec![p(1, "a", B480), p(2, "b", hd)];
    let c2 = vec![p(1, "c", B480)];
    let base = plant_videos(&gpu, false, &c1, &c2);
    let none = run(d, "t-none", &base, &[], secs);
    for (k, ts) in none.ts.iter().enumerate() {
        clean(ts, &format!("no reload, carrier {}", k + 1));
    }
    let mut c1_new = c1.clone();
    c1_new.push(p(3, "d", "format = \"720p\", max_kbps = 8000, ladder = []"));
    let added = plant_videos(&gpu, false, &c1_new, &c2);
    let r = run(d, "t-add", &base, &[(2.0, added)], secs);
    assert_eq!(r.results, vec!["applied"]);
    assert!(r.ts[1] == none.ts[1], "carrier 2 differs");
    clean(&r.ts[0], "720p added, carrier 1");
    for pid in [0x31, 0x34, 0x41, 0x44] {
        assert!(
            same_es(&none.ts[0], &r.ts[0], pid),
            "PID {pid:#x}: its PES differ"
        );
    }
    let [_, vid_d, aud_d] = pids_of(3);
    m2v_clean(&r.ts[0], vid_d, 1);
    assert_eq!(m2v_sizes(&r.ts[0], vid_d), vec![(1280, 720, 7)]);
    let es: Vec<u8> = demux(&r.ts[0], vid_d)
        .into_iter()
        .flat_map(|p| p.data)
        .collect();
    assert!(
        es.starts_with(&[0, 0, 1, 0xB3]),
        "the new video starts at a sequence header"
    );
    assert!(
        ffmpeg_clean(d, "t-added.m2v", &es, "mpegvideo"),
        "the new video decodes"
    );
    // every picture of d one 59.94 Hz period after the one before (1501.5 ticks of 90 kHz)
    let mut pts: Vec<i64> = demux(&r.ts[0], vid_d).iter().map(|p| p.pts).collect();
    pts.sort_unstable();
    assert!(pts.len() > 120, "{} pictures of d", pts.len());
    assert!(
        pts.windows(2)
            .all(|w| (1501..=1502).contains(&(w[1] - w[0]))),
        "d's pictures are not 1/59.94 s apart"
    );
    assert!(!audio_es(&r.ts[0], aud_d).is_empty(), "d's audio is on air");
}

/// A carrier `id` with the programs `v` (id, video), numbered from 1; each program's channel
/// and source_id from its id's first byte, as [`plant_of`] has them.
fn carrier_of(id: u8, v: &[(&str, &str)]) -> String {
    let mut s = format!("[[carrier]]\nid = {id}\ndestination = \"udp://239.1.1.{id}:5000\"\n");
    for (k, (p, video)) in v.iter().enumerate() {
        s += &format!(
            "[[carrier.program]]\nnumber = {n}\nid = \"{p}\"\nshort_name = \"{u}\"\n\
             virtual_channel = \"20.{c}\"\nsource_id = {c}\nvideo = {{ {video} }}\n\
             audio = [ {{ rate_kbps = 192 }} ]\n",
            n = k + 1,
            c = u16::from(p.as_bytes()[0]),
            u = p.to_uppercase(),
        );
    }
    s
}

/// MPEG-2 programs past the extents the hub had at start are added by reload (SPEC §13.4).
/// Until 2026-12-03 the hub had a number of extents set at start (`[tuning.gpu]
/// max_extents`: by default twice what the programs at start needed, and four), each with
/// host memory set aside for it, and a reload whose programs needed as many or more was
/// refused: the plant had to be restarted.
///
/// A plant of three 480-line programs in extents of 64 MiB (one session of 1080 lines to an
/// extent, two of 720p) starts with two extents in use, and had eight. Two carriers are
/// added with five 1080i and four 720p programs: nine extents for the sessions and the
/// converter's, more than the eight.
///
/// - The reload is applied; every new program goes on air: its video in its format from a
///   sequence header, `tb-m2v-verify` clean; `tb-ts-verify` finds nothing at S1 to S3 on the
///   new carriers.
/// - The programs that did not change show nothing: carriers 1 and 2 are byte-identical to
///   the run without the reload.
#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn programs_join_past_the_extents_of_the_start() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let secs = 16.0;
    let base = plant_of(&gpu, false, &[(1, "a"), (2, "b")], &[(1, "c")])
        .replace("[statmux]", "extent_mib = 64\n[statmux]");
    let hd = "format = \"1080i\", max_kbps = 6000, ladder = []";
    let p60 = "format = \"720p\", max_kbps = 6000, ladder = []";
    let c3 = [("d", hd), ("e", hd), ("f", hd), ("g", hd), ("h", hd)];
    let c4 = [("i", p60), ("j", p60), ("k", p60), ("l", p60)];
    let more = format!("{base}{}{}", carrier_of(3, &c3), carrier_of(4, &c4));
    // what the start needed, what the new plan needs, and what the hub had until 2026-12-03
    let need = |text: &str| {
        let plant = totalblonder::config::load(text).unwrap();
        let plans: Vec<&totalblonder::config::ProgramPlan> =
            plant.carriers.iter().flat_map(|c| &c.programs).collect();
        totalblonder::video::extents_needed(&plans, plant.extents.bytes).unwrap()
    };
    let (at_start, now) = (need(&base), need(&more));
    eprintln!(
        "extents: {at_start} at start, {now} with the new programs; the hub had {}",
        2 * at_start + 4
    );
    assert_eq!((at_start, now), (2, 9));
    assert!(now >= 2 * at_start + 4, "the new plan fits the old number");

    let none = run(d, "x-none", &base, &[], secs);
    let r = run(d, "x-more", &base, &[(2.0, more)], secs);
    assert_eq!(r.results, vec!["applied"]);
    for k in 0..2 {
        assert!(r.ts[k] == none.ts[k], "carrier {} differs", k + 1);
        clean(&r.ts[k], &format!("carrier {}", k + 1));
    }
    for (c, programs, size) in [
        (3u8, c3.len(), (1920, 1088, 4)),
        (4, c4.len(), (1280, 720, 7)),
    ] {
        let f = r
            .files
            .get(&c)
            .unwrap_or_else(|| panic!("carrier {c}'s file"));
        clean(f, &format!("carrier {c}"));
        for n in 1..=programs as u16 {
            let [_, vid, aud] = pids_of(n);
            let pes = demux(f, vid);
            let first = pes.iter().map(|p| p.pts).min();
            eprintln!(
                "carrier {c} program {n}: {} pictures, the first at {:?} s",
                pes.len(),
                first.map(|t| t as f64 / 90_000.0)
            );
            assert!(
                pes.len() >= 30,
                "carrier {c} program {n}: {} pictures",
                pes.len()
            );
            m2v_clean(f, vid, 1);
            let sizes = m2v_sizes(f, vid);
            assert_eq!(sizes.len(), 1, "carrier {c} program {n}: {sizes:?}");
            assert_eq!((sizes[0].0, sizes[0].2), (size.0, size.2), "{sizes:?}");
            assert!(sizes[0].1 == size.1 || sizes[0].1 == 1080, "{sizes:?}");
            let es: Vec<u8> = pes.into_iter().flat_map(|p| p.data).collect();
            assert!(es.starts_with(&[0, 0, 1, 0xB3]), "carrier {c} program {n}");
            assert!(
                !demux(f, aud).is_empty(),
                "carrier {c} program {n}: no sound"
            );
        }
    }
}

/// H.264 programs past the picture memory the hub took at start (SPEC §13.4). Until
/// 2026-12-03 the hub's arenas held one picture for each H.264 program of the start and
/// `[tuning.gpu] spare_sessions` more (1 by default), each of the largest format the plant
/// had at start; a reload that made more programs H.264, or one with a larger picture, was
/// refused ("H.264 picture memory"), and the plant had to be restarted.
///
/// A plant of three MPEG-2 programs of 480 lines (no H.264 program: one spare picture of
/// 480 lines, as it was) is reloaded: program b becomes H.264, and a carrier is added with
/// three H.264 programs, one of them 1080i: four H.264 programs where there was memory for
/// one, and a picture six times the size the plant had.
///
/// - The reload is applied. b's video is MPEG-2 to an end code, then H.264; each new
///   program's video is H.264 from an IDR picture in its format; all of it passes the cable
///   verifier (`tb_h264`), the time stamps included, and ffmpeg decodes it.
/// - The programs that did not change show nothing: carrier 2 is byte-identical to the run
///   without the reload; on carrier 1, a's elementary streams and time stamps are the same.
/// - `tb-ts-verify` finds nothing at S1 to S3 on any carrier.
/// - Taken back by a second reload (b MPEG-2 again, the carrier off), and made again by a
///   third: applied each time, clean each time (the slots are given back and taken again).
#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn h264_programs_join_past_the_pictures_of_the_start() {
    let (gpu, _card) = gpu();
    if worker().is_none() {
        {
            let why = String::from("skipped: no tb-encworker (set TB_ENCWORKER)");
            assert!(
                std::env::var_os("TB_ALLOW_SKIP").is_some(),
                "this test cannot run here: {why} (TB_ALLOW_SKIP=1 lets it skip)"
            );
            eprintln!("SKIPPED, NOT A PASS: {why}")
        };
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let p = |n: u16, id: &str, video: &str| (n, id.to_owned(), video.to_owned());
    let avc = "format = \"480i\", max_kbps = 4000, codec = \"h264\"";
    let avc_hd = "format = \"1080i\", max_kbps = 8000, codec = \"h264\", ladder = []";
    let avc_720 = "format = \"720p\", max_kbps = 6000, codec = \"h264\", ladder = []";
    let base = plant_videos(
        &gpu,
        false,
        &[p(1, "a", B480), p(2, "b", B480)],
        &[p(1, "c", B480)],
    );
    let c3 = carrier_of(3, &[("d", avc_hd), ("e", avc_720), ("f", avc)]);
    let more = format!(
        "{}{c3}",
        plant_videos(
            &gpu,
            false,
            &[p(1, "a", B480), p(2, "b", avc)],
            &[p(1, "c", B480)],
        )
    );
    let none = run(d, "p-none", &base, &[], 9.0);
    let r = run(d, "p-more", &base, &[(2.0, more.clone())], 9.0);
    assert_eq!(r.results, vec!["applied"]);
    assert!(r.ts[1] == none.ts[1], "carrier 2 differs");
    for (k, ts) in r.ts.iter().enumerate() {
        clean(ts, &format!("carrier {}", k + 1));
    }
    for pid in [0x31, 0x34] {
        assert!(
            same_es(&none.ts[0], &r.ts[0], pid),
            "PID {pid:#x}: its PES differ"
        );
    }
    // b: MPEG-2 to its end code, then H.264
    let (m2v, b_avc) = split_codecs(&r.ts[0], 0x41);
    assert!(
        !m2v.is_empty() && !b_avc.is_empty(),
        "b: both codecs on air"
    );
    let m2v_es: Vec<u8> = m2v.iter().flat_map(|p| p.data.clone()).collect();
    assert!(
        m2v_es.ends_with(&[0, 0, 1, 0xB7]),
        "b's MPEG-2 ends with its end code"
    );
    let report = check_h264(&b_avc);
    assert!(
        report.bad.is_empty() && report.times_ok,
        "b: H.264: {:?}",
        report.bad
    );
    // the new carrier's programs: H.264 in their formats
    let f3 = r.files.get(&3).expect("carrier 3's file");
    clean(f3, "carrier 3");
    for (n, name) in [(1u16, "d (1080i)"), (2, "e (720p)"), (3, "f (480i)")] {
        let [_, vid, aud] = pids_of(n);
        let pes = demux(f3, vid);
        eprintln!("carrier 3 program {name}: {} pictures", pes.len());
        assert!(pes.len() >= 60, "{name}: {} pictures", pes.len());
        let report = check_h264(&pes);
        assert!(
            report.bad.is_empty() && report.times_ok,
            "{name}: H.264: {:?}",
            report.bad
        );
        let es: Vec<u8> = pes.into_iter().flat_map(|p| p.data).collect();
        assert!(
            ffmpeg_clean(d, &format!("p-{n}.h264"), &es, "h264"),
            "{name}: ffmpeg"
        );
        assert!(!demux(f3, aud).is_empty(), "{name}: no sound");
    }
    // back, and again (another carrier, other programs: a carrier's id and a program's PIDs
    // rest for seconds after they are taken off): the slots are given back and taken again
    let c4 = carrier_of(4, &[("g", avc_hd), ("h", avc_720), ("i", avc)]);
    let again = format!(
        "{}{c4}",
        plant_videos(
            &gpu,
            false,
            &[p(1, "a", B480), p(2, "b", avc)],
            &[p(1, "c", B480)],
        )
    );
    let r = run(
        d,
        "p-again",
        &base,
        &[(2.0, more), (5.0, base.clone()), (8.0, again)],
        13.0,
    );
    assert_eq!(r.results, vec!["applied", "applied", "applied"]);
    let none = run(d, "p-none-13", &base, &[], 13.0);
    assert!(r.ts[1] == none.ts[1], "again: carrier 2 differs");
    for (k, ts) in r.ts.iter().enumerate() {
        clean(ts, &format!("again, carrier {}", k + 1));
    }
    for pid in [0x31, 0x34] {
        let (x, y) = (demux(&none.ts[0], pid), demux(&r.ts[0], pid));
        assert!(
            x.iter()
                .zip(&y)
                .all(|(p, q)| p.data == q.data && p.pts == q.pts),
            "again: PID {pid:#x}: its PES differ"
        );
    }
    let f4 = r.files.get(&4).expect("carrier 4's file");
    clean(f4, "carrier 4");
    for n in 1..=3u16 {
        let [_, vid, _] = pids_of(n);
        let pes = demux(f4, vid);
        assert!(
            pes.len() >= 30,
            "carrier 4 program {n}: {} pictures",
            pes.len()
        );
        let report = check_h264(&pes);
        assert!(
            report.bad.is_empty(),
            "carrier 4 program {n}: {:?}",
            report.bad
        );
    }
}

/// A program a reload makes H.264 shows its input: its pictures are converted on the card
/// into its picture slot (taken at the reload, `pictures`; where pictures are converted on
/// the card the slot's picture lies in an extent of the encoder's) and downloaded from
/// there. Program b, fed by an input, is switched from MPEG-2 to H.264; once with input
/// `x` and once with input `y`, whose pictures differ.
///
/// - Applied; b's H.264 part passes the cable verifier, the time stamps included.
/// - The pictures coded are the input's: most IDR pictures of the H.264 stream with `x`
///   differ from those with `y` at the same times (the inputs are one moving gradient in
///   two tints; a slot the conversion did not reach would hold the same in both runs).
///   (Run by hand on 2026-12-03 with the build before the slots and with this one: the
///   same carriers byte for byte, STATUS §1.6r.)
/// - Nothing else changes: program a, fed by another input, has the elementary streams of
///   the run without the reload, and carrier 2 is byte-identical.
#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn an_h264_program_made_by_reload_shows_its_input() {
    let (gpu, _card) = gpu();
    if worker().is_none() {
        {
            let why = String::from("skipped: no tb-encworker (set TB_ENCWORKER)");
            assert!(
                std::env::var_os("TB_ALLOW_SKIP").is_some(),
                "this test cannot run here: {why} (TB_ALLOW_SKIP=1 lets it skip)"
            );
            eprintln!("SKIPPED, NOT A PASS: {why}")
        };
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let udp = "127.0.0.1:45873";
    // (b's video table is the second of the three)
    let to_h264 = |text: &str| {
        let v = format!("video = {{ {B480} }}");
        let at = text.match_indices(&v).nth(1).expect("b's video").0;
        format!(
            "{}video = {{ {B480}, codec = \"h264\" }}{}",
            &text[..at],
            &text[at + v.len()..]
        )
    };
    let mut streams = Vec::new();
    for input in ["x", "y"] {
        let base = plant_inputs(&gpu, d, Some("u"), Some(input), None, udp);
        let s = shift(&base);
        let (secs, at) = (9.0 + s, 3.0 + s);
        let none = run_inputs(d, &format!("hi-none-{input}"), &base, &[], secs);
        let r = run_inputs(
            d,
            &format!("hi-{input}"),
            &base,
            &[(at, to_h264(&base))],
            secs,
        );
        assert_eq!(r.results, vec!["applied"], "input {input}");
        assert!(r.ts[1] == none.ts[1], "input {input}: carrier 2 differs");
        clean(&r.ts[0], &format!("input {input}, carrier 1"));
        for pid in [0x31, 0x34] {
            assert!(
                same_pes(&none.ts[0], &r.ts[0], pid),
                "input {input}: program a's PID {pid:#x} changed"
            );
        }
        let (m2v, avc) = split_codecs(&r.ts[0], 0x41);
        assert!(
            !m2v.is_empty(),
            "input {input}: no MPEG-2 before the switch"
        );
        assert!(
            avc.len() >= 60,
            "input {input}: {} H.264 pictures",
            avc.len()
        );
        let report = check_h264(&avc);
        assert!(
            report.bad.is_empty() && report.times_ok,
            "input {input}: H.264: {:?}",
            report.bad
        );
        let bytes: usize = avc.iter().map(|p| p.data.len()).sum();
        eprintln!(
            "input {input}: {} H.264 pictures, {} bytes each on average",
            avc.len(),
            bytes / avc.len()
        );
        streams.push(avc);
    }
    // the pictures are the input's: the two runs differ in what they code, at the same times
    let (x, y) = (&streams[0], &streams[1]);
    assert_eq!(x.len(), y.len());
    assert!(x.iter().zip(y).all(|(p, q)| p.pts == q.pts));
    let differ = x.iter().zip(y).filter(|(p, q)| p.data != q.data).count();
    // (the inputs' pictures are the same moving gradient in two tints: what differs is what
    // codes the tint, every IDR picture and the pictures with a residue in chroma)
    let idr = |p: &common::Pes| {
        p.data
            .windows(4)
            .any(|w| w[..3] == [0, 0, 1] && w[3] & 0x1F == 5)
    };
    let idrs = x.iter().filter(|p| idr(p)).count();
    let idrs_differ = x
        .iter()
        .zip(y)
        .filter(|(p, q)| idr(p) && p.data != q.data)
        .count();
    eprintln!(
        "{differ} of {} H.264 pictures differ between the inputs, {idrs_differ} of {idrs} IDR \
         pictures",
        x.len()
    );
    // (not every one: the first IDR pictures after the switch are the same with either
    // input, as they were before the slots; 7 of 11 differ here)
    assert!(idrs >= 8, "{idrs} IDR pictures");
    assert!(
        idrs_differ * 2 >= idrs,
        "the H.264 program's key frames are the same whatever its input: {idrs_differ} of \
         {idrs} differ"
    );
}

/// Membership changes in quick succession, as a storm makes them (found by one, SPEC §13.4):
/// a program taken off before it has started (it never goes on air, nothing of it is left
/// behind), and a program moved to another number on its carrier, its channel and source_id
/// the same, which waits for the old program's tables to go (the two cannot be in one
/// lineup). Every change completes: what airs at the end is what the last file says.
#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn quick_membership_changes_complete() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let base = plant_of(&gpu, true, &[(1, "a"), (2, "b")], &[(1, "c")]);
    let with_d = plant_of(&gpu, true, &[(1, "a"), (2, "b"), (4, "d")], &[(1, "c")]);
    let moved = plant_of(&gpu, true, &[(1, "a"), (3, "b")], &[(1, "c")]);
    let s = shift(&base);
    let r = run(
        d,
        "quick",
        &base,
        &[(2.0 + s, with_d), (2.1 + s, base.clone()), (2.2 + s, moved)],
        8.0 + s,
    );
    assert_eq!(r.results, vec!["applied", "applied", "applied"]);
    clean(&r.ts[0], "quick, carrier 1");
    clean(&r.ts[1], "quick, carrier 2");
    // d never on air; b on its new number at the end, its old PIDs silent after its end
    assert!(demux(&r.ts[0], 0x61).is_empty(), "d went on air");
    assert!(!pids(&r.ts[0]).contains_key(&0x60), "d's PMT went on air");
    let new_b = demux(&r.ts[0], 0x51);
    assert!(!new_b.is_empty(), "b on number 3");
    let last_old = r.ts[0]
        .as_chunks::<188>()
        .0
        .iter()
        .rposition(|p| ((u16::from(p[1] & 0x1F) << 8) | u16::from(p[2])) == 0x41)
        .unwrap();
    let first_new = first_packet(&r.ts[0], 0x51, None).unwrap();
    assert!(last_old < first_new, "b's old and new streams overlap");
    assert_eq!(section_versions(&r.ts[0], 0, 0x00), vec![0, 1, 2]);
}

/// The PAT's program numbers in the last PAT section of `ts` that starts a packet.
fn last_pat_programs(ts: &[u8]) -> Vec<u16> {
    let mut last = Vec::new();
    for p in ts.as_chunks::<188>().0 {
        let pid = (u16::from(p[1] & 0x1F) << 8) | u16::from(p[2]);
        if pid != 0 || p[1] & 0x40 == 0 || p[3] & 0x20 != 0 {
            continue;
        }
        let s = &p[5 + usize::from(p[4])..];
        let len = (usize::from(s[1] & 0x0F) << 8) | usize::from(s[2]);
        // (the program loop: from byte 8 to the CRC)
        last = s[8..(3 + len).saturating_sub(4)]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|e| (u16::from(e[0]) << 8) | u16::from(e[1]))
            .filter(|n| *n != 0)
            .collect();
    }
    last
}

/// Carriers added and taken off by reload (SPEC §13.4): carrier 3 added with a program at
/// 2 s, carrier 2 taken off at 6 s.
///
/// - Carrier 1 (untouched) is byte-identical to a run without the reloads, with and without
///   the statmux.
/// - Carrier 3's file starts at the reload: its PAT lists its program, whose video starts at
///   a sequence header and passes `tb-m2v-verify`; `tb-ts-verify` finds nothing at S1-S3.
/// - Carrier 2's program ends cleanly (its video to its end code), then its PAT has no
///   program, then its file ends (well before the run's end): `tb-ts-verify` finds nothing
///   at S1-S3 on it.
/// - Adding a carrier while one with its id is still ending is refused; once it has ended
///   (and its PIDs have rested), it is added.
#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn carriers_join_and_leave() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let c3 = |id: &str| {
        format!(
            "[[carrier]]\nid = 3\ndestination = \"udp://239.1.1.3:5000\"\n\
             [[carrier.program]]\nnumber = 1\nid = \"{id}\"\nshort_name = \"{u}\"\n\
             virtual_channel = \"20.{s}\"\nsource_id = {s}\nvideo = {{ {B480} }}\n\
             audio = [ {{ rate_kbps = 192 }} ]\n",
            s = u16::from(id.as_bytes()[0]),
            u = id.to_uppercase(),
        )
    };
    let without2 = |text: &str| text.split("[[carrier]]\nid = 2").next().unwrap().to_owned();
    for statmux in [false, true] {
        let base = plant_of(&gpu, statmux, &[(1, "a"), (2, "b")], &[(1, "c")]);
        let with3 = format!("{base}{}", c3("d"));
        let only13 = format!("{}{}", without2(&base), c3("d"));
        let name = |n: &str| format!("{n}-{statmux}");
        let none = run(d, &name("none"), &base, &[], 10.0);
        let r = run(
            d,
            &name("carriers"),
            &base,
            &[(2.0, with3), (6.0, only13)],
            10.0,
        );
        assert_eq!(r.results, ["applied", "applied"], "statmux {statmux}");
        // carrier 1: not touched
        assert!(
            r.ts[0] == none.ts[0],
            "statmux {statmux}: carrier 1 differs: PIDs {:?}",
            differing(&pids(&r.ts[0]), &pids(&none.ts[0]))
        );
        // carrier 3: from the reload, its program on air and clean
        let f3 = r.files.get(&3).expect("carrier 3's file");
        clean(f3, "carrier 3");
        assert_eq!(last_pat_programs(f3), [1], "carrier 3's PAT");
        let [_, v3, a3] = pids_of(1);
        m2v_clean(f3, v3, 1);
        assert!(!demux(f3, a3).is_empty(), "carrier 3's audio");
        let secs3 = f3.len() as f64 * 8.0 / RATE as f64;
        assert!((7.0..8.5).contains(&secs3), "carrier 3: {secs3:.2} s");
        // carrier 2: its program ended, then its PAT without it, then its file
        let f2 = &r.ts[1];
        clean(f2, "carrier 2");
        assert_eq!(
            last_pat_programs(f2),
            Vec::<u16>::new(),
            "carrier 2's last PAT"
        );
        let [_, v2, _] = pids_of(1);
        m2v_clean(f2, v2, 1);
        let secs2 = f2.len() as f64 * 8.0 / RATE as f64;
        let all2 = none.ts[1].len() as f64 * 8.0 / RATE as f64;
        eprintln!("statmux {statmux}: carrier 2 ends after {secs2:.2} s (whole run {all2:.2} s)");
        assert!(secs2 > 6.0 && secs2 < all2 - 1.0, "carrier 2: {secs2:.2} s");
    }
    // a carrier added again while it is still ending: the server waits (refused until
    // 2026-12-03) until it has ended and its program's PIDs have rested, then adds it; the
    // same file again is then unchanged
    let base = plant_of(&gpu, false, &[(1, "a")], &[(1, "c")]);
    let r = run(
        d,
        "again",
        &base,
        &[
            (2.0, without2(&base)),
            (2.1, base.clone()),
            (9.0, base.clone()),
        ],
        11.0,
    );
    assert_eq!(r.results, ["applied", "started", "applied", "unchanged"]);
    assert!(
        r.reports[1]
            .waiting
            .iter()
            .any(|w| w.contains("carrier 2") && w.contains("has ended")),
        "{:?}",
        r.reports[1]
    );
    // (the file of the carrier added again: from 7 s)
    clean(&r.ts[1], "carrier 2, added again");
    assert_eq!(last_pat_programs(&r.ts[1]), [1]);
    let secs2 = r.ts[1].len() as f64 * 8.0 / RATE as f64;
    assert!((2.0..4.5).contains(&secs2), "carrier 2 again: {secs2:.2} s");
}

/// `text` with program b's video (`video`) and its track (`audio`) opted into passthrough.
fn b_pass(text: &str, video: bool, audio: bool) -> String {
    let at = text.find("id = \"b\"\n").unwrap();
    let (head, tail) = text.split_at(at);
    let mut tail = tail.to_owned();
    if video {
        tail = tail.replacen(
            "max_kbps = 4000 }",
            "max_kbps = 4000, passthrough = true }",
            1,
        );
    }
    if audio {
        tail = tail.replacen(
            "{ rate_kbps = 192 }",
            "{ rate_kbps = 192, passthrough = true }",
            1,
        );
    }
    format!("{head}{tail}")
}

/// `text` with a program d (number 3 on carrier 1, PIDs 0x50..) on input y, its video and
/// its track opted into passthrough.
fn with_d_passing(text: &str) -> String {
    text.replace(
        "[[carrier]]\nid = 2\n",
        "[[carrier.program]]\nnumber = 3\nid = \"d\"\nshort_name = \"D\"\n\
         virtual_channel = \"20.100\"\nsource_id = 100\nlive_input = \"y\"\n\
         passthrough = true\nvideo = { format = \"480i\", max_kbps = 4000 }\n\
         audio = [ { rate_kbps = 192 } ]\n[[carrier]]\nid = 2\n",
    )
}

/// Passthrough opted into and out of by reload (SPEC §13.4), offline with synthetic inputs
/// (which have no gates: nothing passes; what is checked is everything around it). Program
/// b's video and track opt in, then out; its track alone; a passing program added and taken
/// off; a storm of opt-ins and opt-outs with refused and invalid files mixed in. Program a
/// (not opted in, before or after) keeps every PES of its streams, its PMT and the PAT, and
/// carrier 2 is byte-identical to the run without the reload; carrier 1 stays clean for
/// `tb-ts-verify` at S1 to S3 (`EQAM-VIDEO-DRY` among them); b's video passes `tb-m2v-verify`
/// and ffmpeg's strict decode. What must differ on b: its video (it goes down its fallback
/// chain and back up, and its MPEG-2 encoder is switched for the margin it keeps free), and
/// its PMT, whose STD_descriptor follows its video's passthrough (a new version at each
/// opt-in and opt-out of the video).
#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn passthrough_opts_in_and_out() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let udp = "127.0.0.1:45877";
    let base = plant_inputs(&gpu, d, Some("u"), Some("x"), None, udp);
    let s = shift(&base);
    let (secs, at) = (14.0 + s, 4.0 + s);
    let none = run_inputs(d, "pt-none", &base, &[], secs);
    clean(&none.ts[0], "passthrough, no reload");
    let both = b_pass(&base, true, true);
    assert_ne!(both, base);
    // b's video and track in, then out
    let r = run_inputs(
        d,
        "pt-inout",
        &base,
        &[(at, both.clone()), (at + 4.0, base.clone())],
        secs,
    );
    let diff = input_change_kept(d, "pt-inout", &none, &r, &["applied", "applied"]);
    assert!(diff.contains(&0x41), "pt-inout: b's video is the same");
    let v = pmt_versions(&r.ts[0], 0x40);
    assert_eq!(v.len(), 3, "pt-inout: b's PMT versions {v:?}");
    m2v_clean(&r.ts[0], 0x41, 3);
    // the track alone: the video's encoder and the PMT are not switched
    let r = run_inputs(
        d,
        "pt-track",
        &base,
        &[(at, b_pass(&base, false, true)), (at + 4.0, base.clone())],
        secs,
    );
    input_change_kept(d, "pt-track", &none, &r, &["applied", "applied"]);
    assert_eq!(pmt_versions(&r.ts[0], 0x40).len(), 1, "pt-track: b's PMT");
    // a passing program added, then taken off
    let r = run_inputs(
        d,
        "pt-member",
        &base,
        &[(at, with_d_passing(&base)), (at + 4.0, base.clone())],
        secs,
    );
    assert_eq!(r.results, vec!["applied", "applied"]);
    assert_eq!(
        differing(&pids(&none.ts[1]), &pids(&r.ts[1])),
        Vec::<u16>::new(),
        "pt-member: carrier 2"
    );
    for pid in [0x31, 0x34, 0x41, 0x44] {
        assert!(
            same_pes(&none.ts[0], &r.ts[0], pid),
            "pt-member: PID {pid:#x} changed"
        );
    }
    clean(&r.ts[0], "pt-member");
    m2v_clean(&r.ts[0], 0x51, 1);
    let es: Vec<u8> = demux(&r.ts[0], 0x51)
        .into_iter()
        .flat_map(|p| p.data)
        .collect();
    assert!(ffmpeg_clean(d, "pt-member.m2v", &es, "mpegvideo"));
    // a storm: b opts in and out every 0.25 s, refused and invalid files mixed in
    let bodies = [
        both.clone(),
        base.clone(),
        format!("{both}\n[[carrier]]\nid = "),
        b_pass(&base, false, true).replace("[statmux]", "[output]\ndelay_ms = 1500\n[statmux]"),
        b_pass(&base, false, true),
        base.clone(),
    ];
    let storm: Vec<(f64, String)> = (0..30)
        .map(|k| {
            (
                2.0 + s + 0.25 * f64::from(k),
                bodies[k as usize % 6].clone(),
            )
        })
        .collect();
    let want: Vec<&str> = (0..30)
        .map(|k| {
            [
                "applied", "applied", "invalid", "refused", "applied", "applied",
            ][k % 6]
        })
        .collect();
    let r = run_inputs(d, "pt-storm", &base, &storm, secs);
    input_change_kept(d, "pt-storm", &none, &r, &want);
}

/// `[input] clock` changed by reload (SPEC §13.4), offline with synthetic inputs: every input
/// is started again with mapper sessions of the new kind, so every program with an input
/// goes down its fallback chain and back up; carrier 2, whose program has none, is
/// byte-identical to the run without the reload; carrier 1 stays clean and its video decodes.
#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn the_input_clock_changes_through_the_fallback_chain() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let base = plant_inputs(&gpu, d, Some("u"), Some("x"), None, "127.0.0.1:45879");
    let s = shift(&base);
    let (secs, at) = (12.0 + s, 4.0 + s);
    let none = run_inputs(d, "clock-none", &base, &[], secs);
    let locked = format!("[input]\nclock = \"lock\"\n{base}");
    let r = run_inputs(
        d,
        "clock",
        &base,
        &[(at, locked), (at + 4.0, base.clone())],
        secs,
    );
    assert_eq!(r.results, vec!["applied", "applied"]);
    assert_eq!(
        differing(&pids(&none.ts[1]), &pids(&r.ts[1])),
        Vec::<u16>::new(),
        "clock: carrier 2"
    );
    clean(&r.ts[0], "clock");
    for pid in [0x31, 0x41] {
        m2v_clean(&r.ts[0], pid, 1);
        let es: Vec<u8> = demux(&r.ts[0], pid)
            .into_iter()
            .flat_map(|p| p.data)
            .collect();
        assert!(ffmpeg_clean(
            d,
            &format!("clock-{pid}.m2v"),
            &es,
            "mpegvideo"
        ));
        assert!(
            !same_pes(&none.ts[0], &r.ts[0], pid),
            "clock: {pid:#x} the same"
        );
    }
}

/// A reload the server makes in steps, and what happens around it (SPEC §13.4 "A reload in
/// several steps"). Program b is replaced by another service, e, at its number: one reload.
///
/// - The plan (`--reload --dry-run`) names both steps and changes nothing.
/// - The reload is `started` with step 1 applied (b taken off); step 2 (e joins) waits the
///   PID guard out, and the reload ends `applied`: PID 0x41 is silent for the guard time,
///   then e's stream starts at a sequence header; the PAT lists both programs at the end;
///   carrier 2 is byte-identical to a run without the reload; `tb-ts-verify` nothing at
///   S1-S3.
/// - A second reload mid-flight that is refused changes nothing: the first goes on.
/// - A second reload mid-flight that is accepted takes its place: it is planned from the
///   plan that runs (b gone), says so, and what airs at the end is its file's (f, not e).
#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn a_reload_in_steps_is_the_server_s() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let base = plant_of(&gpu, false, &[(1, "a"), (2, "b")], &[(1, "c")]);
    let with_e = plant_of(&gpu, false, &[(1, "a"), (2, "e")], &[(1, "c")]);
    let with_f = plant_of(&gpu, false, &[(1, "a"), (2, "f")], &[(1, "c")]);
    let none = run(d, "steps-none", &base, &[], 11.0);
    let r = run_planned(d, "steps", &base, &[(2.0, with_e.clone())], 11.0);
    assert_eq!(r.results, ["planned", "started", "applied"]);
    let plan = &r.reports[0];
    assert_eq!(plan.steps, (0, 2), "{plan:?}");
    assert!(
        plan.actions
            .iter()
            .any(|l| l.starts_with("step 1 of 2: b: taken off"))
            && plan
                .actions
                .iter()
                .any(|l| l.starts_with("step 2 of 2: e: added")),
        "{plan:?}"
    );
    let started = &r.reports[1];
    assert_eq!(started.steps, (1, 2), "{started:?}");
    assert!(
        started.waiting.iter().any(|w| w.contains("has rested")),
        "{started:?}"
    );
    assert_eq!(r.reports[2].steps, (2, 2));
    assert_eq!(r.reports[2].generation, 3, "one generation per step");
    assert_eq!(
        differing(&pids(&none.ts[1]), &pids(&r.ts[1])),
        Vec::<u16>::new(),
        "carrier 2"
    );
    clean(&r.ts[0], "steps, carrier 1");
    let (gap, from, to) = longest_silence_s(&r.ts[0], 0x41);
    assert!(
        gap > 4.0 && from > 2.0 && (7.0..9.0).contains(&to),
        "PID 0x41 rested {gap:.2} s, from {from:.2} to {to:.2}"
    );
    assert_eq!(last_pat_programs(&r.ts[0]), [1, 2]);
    for pid in [0x31, 0x34] {
        assert!(same_es(&none.ts[0], &r.ts[0], pid), "PID {pid:#x} (a)");
    }
    // a refused reload mid-flight: the one in flight goes on
    let bad = with_e.replace("[statmux]", "[output]\ndelay_ms = 1500\n[statmux]");
    let r2 = run(
        d,
        "steps-refused",
        &base,
        &[(2.0, with_e.clone()), (3.0, bad)],
        11.0,
    );
    assert_eq!(r2.results, ["started", "refused", "applied"]);
    assert!(
        r2.reports[1].notes.iter().any(|n| n.contains("in flight")),
        "{:?}",
        r2.reports[1]
    );
    assert!(
        r2.ts[0] == r.ts[0],
        "a refused reload mid-flight changed the stream"
    );
    // an accepted one takes its place, planned from the plan that runs
    let r3 = run(
        d,
        "steps-replaced",
        &base,
        &[(2.0, with_e), (3.0, with_f)],
        11.0,
    );
    assert_eq!(r3.results, ["started", "started", "applied"]);
    let second = &r3.reports[1];
    assert!(
        second
            .notes
            .iter()
            .any(|n| n.contains("replaced one in flight")),
        "{second:?}"
    );
    assert_eq!(
        second.steps,
        (0, 1),
        "planned from the plan without b: {second:?}"
    );
    let end = &r3.reports[2];
    assert!(
        end.actions.iter().any(|l| l.starts_with("f: added"))
            && !end.actions.iter().any(|l| l.contains("e: added")),
        "{end:?}"
    );
    clean(&r3.ts[0], "replaced, carrier 1");
    assert_eq!(last_pat_programs(&r3.ts[0]), [1, 2]);
    let (gap, _, to) = longest_silence_s(&r3.ts[0], 0x41);
    assert!(
        gap > 4.0 && to >= 7.0,
        "PID 0x41 rested {gap:.2} s, to {to:.2}"
    );
}

/// The channels of the last whole CVCT section of `ts`: each program number with its
/// channel number (major, minor), its source_id and its service_type (A/65 §6.3.2).
fn last_cvct_channels(ts: &[u8]) -> Vec<(u16, (u16, u16), u16, u8)> {
    let mut last = Vec::new();
    let mut sec: Vec<u8> = Vec::new();
    for p in ts.as_chunks::<188>().0 {
        if ((u16::from(p[1] & 0x1F) << 8) | u16::from(p[2])) != 0x1FFB {
            continue;
        }
        let af = (p[3] >> 4) & 3;
        if af & 1 == 0 {
            continue;
        }
        let mut i = 4;
        if af & 2 != 0 {
            i += 1 + usize::from(p[4]);
        }
        if p[1] & 0x40 != 0 {
            let Some(&ptr) = p.get(i) else { continue };
            sec.clear();
            i += 1 + usize::from(ptr);
        } else if sec.is_empty() {
            continue;
        }
        sec.extend_from_slice(p.get(i..).unwrap_or(&[]));
        if sec.len() < 3 {
            continue;
        }
        let len = 3 + ((usize::from(sec[1] & 0x0F) << 8) | usize::from(sec[2]));
        if sec.len() < len {
            continue;
        }
        if sec[0] == 0xC9 {
            let mut v = Vec::new();
            let mut at = 10;
            for _ in 0..sec[9] {
                let c = &sec[at..at + 32];
                let major = (u16::from(c[14] & 0x0F) << 6) | u16::from(c[15] >> 2);
                let minor = (u16::from(c[15] & 3) << 8) | u16::from(c[16]);
                let number = u16::from_be_bytes([c[24], c[25]]);
                let source = u16::from_be_bytes([c[28], c[29]]);
                let dlen = (usize::from(c[30] & 3) << 8) | usize::from(c[31]);
                v.push((number, (major, minor), source, c[27] & 0x3F));
                at += 32 + dlen;
            }
            last = v;
        }
        sec.clear();
    }
    last
}

/// A program's identity on air by reload (SPEC §13.4; refused until 2026-12-03): program b's
/// channel number, its source_id and its service type change in one reload. They are in
/// the tables alone: only the PSIP's PIDs differ from a run without the reload (every PMT,
/// the PAT, program a and b's audio are the same, packet for packet; b's video has the same
/// access units with other pictures, since its slate shows the number), the CVCT's version steps
/// by exactly one and its last section names the new number, source_id and service type for
/// b and the old ones for a; carrier 2 is byte-identical; `tb-ts-verify` nothing at S1-S3.
#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn a_channel_s_identity_changes_in_the_tables_alone() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let base = plant(&gpu, false, "", "A", B480);
    let none = run(d, "id-none", &base, &[], 6.0);
    assert_eq!(
        last_cvct_channels(&none.ts[0]),
        [(1, (20, 97), 97, 2), (2, (20, 98), 98, 2)]
    );
    let moved = base
        .replace("virtual_channel = \"20.98\"", "virtual_channel = \"21.5\"")
        .replace(
            "source_id = 98\n",
            "source_id = 500\nservice_type = \"parameterized\"\n",
        );
    assert_ne!(moved, base);
    let r = run_planned(d, "id", &base, &[(2.0, moved)], 6.0);
    assert_eq!(r.results, ["planned", "applied"]);
    assert!(
        r.reports[0]
            .actions
            .iter()
            .any(|l| l.starts_with("b: channel number")),
        "{:?}",
        r.reports[0]
    );
    // (b has no input: its slate shows its channel number, so its pictures change, and
    // nothing else of its video: the same access units at the same times, no new sequence)
    let diff = differing(&pids(&none.ts[0]), &pids(&r.ts[0]));
    assert!(
        diff.contains(&0x1FFB) && diff.iter().all(|p| psip(*p) || [0x41, 0x1FFF].contains(p)),
        "identity: {diff:x?}"
    );
    let times =
        |ts: &[u8]| -> Vec<(i64, i64)> { demux(ts, 0x41).iter().map(|p| (p.pts, p.dts)).collect() };
    assert_eq!(times(&none.ts[0]), times(&r.ts[0]), "b's access units");
    m2v_clean(&r.ts[0], 0x41, 1);
    assert_eq!(
        differing(&pids(&none.ts[1]), &pids(&r.ts[1])),
        Vec::<u16>::new(),
        "carrier 2"
    );
    let (before, after) = (cvct_versions(&none.ts[0]), cvct_versions(&r.ts[0]));
    assert_eq!(
        after,
        vec![before[0], (before[0] + 1) % 32],
        "CVCT versions"
    );
    assert_eq!(
        last_cvct_channels(&r.ts[0]),
        [(1, (20, 97), 97, 2), (2, (21, 5), 500, 7)]
    );
    clean(&r.ts[0], "identity, carrier 1");
}

/// A program that passes its input changes its video and its tracks in one reload (SPEC
/// §13.4; refused until 2026-12-03, with "turn its passthrough off in one reload and make
/// the change in the next"). Offline with synthetic inputs (which have no gates: nothing
/// passes; what is checked is the sequence and everything around it). Program b opts its
/// video and its track in from the start; one reload lowers its ceiling and adds a track,
/// passthrough still on.
///
/// - The plan names three steps: passthrough off, the change, passthrough on.
/// - The reload is `started` with step 1 applied, and ends `applied` with all three, one
///   generation a step.
/// - What every input change keeps ([`input_change_kept`]): program a's PES, its PMT and
///   the PAT, carrier 2 packet for packet, carrier 1 clean for `tb-ts-verify`, b's video
///   clean for `tb-m2v-verify` and ffmpeg with no hole in its pictures.
/// - b's new track is on air, and its PMT has a version for each step that changes it.
#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn a_passing_program_changes_in_one_reload() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let udp = "127.0.0.1:45879";
    let base = b_pass(
        &plant_inputs(&gpu, d, Some("u"), Some("x"), None, udp),
        true,
        true,
    );
    let s = shift(&base);
    let (secs, at) = (16.0 + s, 3.0 + s);
    let none = run_inputs(d, "pc-none", &base, &[], secs);
    clean(&none.ts[0], "passing, no reload");
    let changed = base
        .replace(
            "max_kbps = 4000, passthrough = true }",
            "max_kbps = 3000, passthrough = true }",
        )
        .replace(
            "[ { rate_kbps = 192, passthrough = true } ]",
            "[ { rate_kbps = 192, passthrough = true }, { language = \"spa\", rate_kbps = 192 } ]",
        );
    assert_ne!(changed, base);
    let r = run_opt(d, "pc", &base, &[(at, changed)], secs, true, true);
    let plan = &r.reports[0];
    assert_eq!(plan.steps, (0, 3), "{plan:?}");
    // (a step's line for b lists what changes, each item whole: "video" is the encoder's
    // switch, not "video entry in the tables")
    for (k, what) in [
        (1, "passthrough"),
        (2, "video"),
        (2, "audio tracks"),
        (3, "passthrough"),
    ] {
        assert!(
            plan.actions.iter().any(|l| l
                .strip_prefix(&format!("step {k} of 3: b: "))
                .is_some_and(|items| items.split(", ").any(|i| i == what))),
            "step {k}: {what}: {plan:?}"
        );
    }
    let diff = input_change_kept(d, "pc", &none, &r, &["planned", "started", "applied"]);
    assert!(diff.contains(&0x41), "b's video is the same");
    assert_eq!(r.reports[1].steps, (1, 3), "{:?}", r.reports[1]);
    assert_eq!(r.reports[2].steps, (3, 3), "{:?}", r.reports[2]);
    assert_eq!(r.reports[2].generation, 4, "one generation per step");
    assert!(!audio_es(&r.ts[0], 0x45).is_empty(), "b's new track");
    let v = pmt_versions(&r.ts[0], 0x40);
    assert!(v.len() >= 4, "b's PMT versions {v:?}");
}

/// The longest time between two PCRs on `pid`, ms (by the packets' places at the carrier's
/// rate).
fn longest_pcr_gap_ms(ts: &[u8], pid: u16) -> f64 {
    let mut last: Option<usize> = None;
    let mut most = 0usize;
    for (i, p) in ts.as_chunks::<188>().0.iter().enumerate() {
        let af = (p[3] >> 4) & 3;
        if ((u16::from(p[1] & 0x1F) << 8) | u16::from(p[2])) != pid
            || af & 2 == 0
            || p[4] < 7
            || p[5] & 0x10 == 0
        {
            continue;
        }
        if let Some(l) = last {
            most = most.max(i - l);
        }
        last = Some(i);
    }
    most as f64 * 188.0 * 8.0 * 1000.0 / RATE as f64
}

/// A running carrier made anew by one reload (SPEC §13.4; refused until 2026-12-03, with
/// "take the carrier off and add it again, in two reloads").
///
/// - Carrier 2's `destination` and `tsid` change. The plan names two steps. The reload is
///   `started` with step 1 applied (the carrier taken off: its program ends cleanly, its PAT
///   with no program, its stream stops) and ends `applied` (the carrier added again once
///   its old stream has ended and its program's PIDs have rested): the new stream's PAT
///   names the new tsid and its program, whose video starts at a sequence header. Carrier
///   1 is byte-identical to a run without the reload. Both of carrier 2's streams: nothing
///   at S1-S3 for `tb-ts-verify`.
/// - The PCR interval (`[tuning.output] pcr_interval_ms`) is every carrier's: both carriers
///   leave, no carrier runs, and both come back with the new interval, in one reload.
#[test]
#[ignore = "slow on the reference kernels (minutes): run by hand, see the module documentation"]
fn a_carrier_is_made_anew_in_one_reload() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let [_, v, a] = pids_of(1);
    let tsid = |ts: &[u8]| -> Option<u16> {
        ts.as_chunks::<188>().0.iter().rev().find_map(|p| {
            (((u16::from(p[1] & 0x1F) << 8) | u16::from(p[2])) == 0 && p[1] & 0x40 != 0)
                .then(|| u16::from_be_bytes([p[8], p[9]]))
        })
    };
    for statmux in [false, true] {
        let base = plant_of(&gpu, statmux, &[(1, "a"), (2, "b")], &[(1, "c")]);
        let moved = base.replace(
            "id = 2\ndestination = \"udp://239.1.1.2:5000\"\n",
            "id = 2\ntsid = 0x0777\ndestination = \"udp://239.1.1.9:5000\"\n",
        );
        assert_ne!(moved, base);
        let name = |n: &str| format!("{n}-{statmux}");
        let none = run(d, &name("anew-none"), &base, &[], 12.0);
        let r = run_planned(d, &name("anew"), &base, &[(2.0, moved)], 12.0);
        assert_eq!(r.results, ["planned", "started", "applied"], "{statmux}");
        let plan = &r.reports[0];
        assert_eq!(plan.steps, (0, 2), "{plan:?}");
        assert!(
            plan.actions
                .iter()
                .any(|l| l.starts_with("step 1 of 2: carrier 2: taken off"))
                && plan
                    .actions
                    .iter()
                    .any(|l| l.starts_with("step 2 of 2: carrier 2: added, TSID 1911")),
            "{plan:?}"
        );
        assert!(
            r.ts[0] == none.ts[0],
            "statmux {statmux}: carrier 1 differs: PIDs {:?}",
            differing(&pids(&r.ts[0]), &pids(&none.ts[0]))
        );
        // the old stream: its program ended, its PAT with no program, then its end
        let old = r.before.get(&2).expect("carrier 2's stream before");
        clean(old, "carrier 2 before");
        assert_eq!(last_pat_programs(old), Vec::<u16>::new());
        m2v_clean(old, v, 1);
        let old_s = old.len() as f64 * 8.0 / RATE as f64;
        assert!((2.0..5.0).contains(&old_s), "the old stream: {old_s:.2} s");
        // the new one: from the guard's end, its tsid, its program
        let new = &r.ts[1];
        clean(new, "carrier 2 made anew");
        assert_eq!(last_pat_programs(new), [1]);
        assert_eq!(tsid(new), Some(0x0777));
        assert_ne!(tsid(old), Some(0x0777));
        m2v_clean(new, v, 1);
        assert!(!demux(new, a).is_empty(), "the new stream's audio");
        let new_s = new.len() as f64 * 8.0 / RATE as f64;
        assert!((3.0..5.2).contains(&new_s), "the new stream: {new_s:.2} s");
        // (the channel is off the air from its last picture's packets to its first's)
        let at = |i: usize| i as f64 * 188.0 * 8.0 / RATE as f64;
        let is_v = |p: &[u8; 188]| ((u16::from(p[1] & 0x1F) << 8) | u16::from(p[2])) == v;
        let last_old = at(old.as_chunks::<188>().0.iter().rposition(is_v).unwrap());
        let first_new = 12.1 - new_s + at(new.as_chunks::<188>().0.iter().position(is_v).unwrap());
        eprintln!(
            "statmux {statmux}: old stream {old_s:.2} s, new stream {new_s:.2} s of 12.1; \
             video packets end at {last_old:.2} s and begin again at {first_new:.2} s"
        );
        assert!(
            first_new - last_old < 7.0,
            "off the air {:.2} s",
            first_new - last_old
        );
    }
    // the PCR interval: every carrier made anew
    let base = plant_of(&gpu, true, &[(1, "a"), (2, "b")], &[(1, "c")]);
    let faster = format!("[tuning.output]\npcr_interval_ms = 20\n{base}");
    let r = run_planned(d, "anew-pcr", &base, &[(2.0, faster)], 12.0);
    assert_eq!(r.results, ["planned", "started", "applied"]);
    assert_eq!(r.reports[0].steps, (0, 2), "{:?}", r.reports[0]);
    for c in [1u8, 2] {
        let (old, new) = (r.before.get(&c).expect("the stream before"), &r.files[&c]);
        clean(old, &format!("carrier {c} before"));
        clean(new, &format!("carrier {c} made anew"));
        assert_eq!(last_pat_programs(old), Vec::<u16>::new());
        assert_eq!(last_pat_programs(new).first(), Some(&1));
        m2v_clean(new, v, 1);
        let (was, is) = (longest_pcr_gap_ms(old, v), longest_pcr_gap_ms(new, v));
        eprintln!("carrier {c}: the longest PCR interval {was:.1} ms before, {is:.1} ms after");
        assert!(was > 21.0 && was <= 30.5, "carrier {c} before: {was:.1} ms");
        assert!(is <= 20.5, "carrier {c} after: {is:.1} ms");
    }
}

/// A program added to a running carrier steps no version of a table whose content stayed.
///
/// H.222.0 §2.4.4.5: the version_number "shall be incremented by 1 modulo 32 whenever the
/// definition of the [table] changes" (and so only then); SPEC §7.3. The EIT's table is EIT-k
/// as a whole, every instance on its PID (A/65 §6.5, p.42–43: "the version number of EIT-i
/// [...] incremented by 1 modulo 32 when any field in the EIT-i changes [...] identical to
/// that of the corresponding entry in the MGT"; §6.2, Annex D.9): the program added has an
/// instance in each, so each steps, the other programs' instances with it and with the
/// content they had. `tb-ts-verify` judges `SECT-VERSION-NOOP` (S4) so. Until 2026-12-07 it
/// judged each instance alone, and this test failed on the EITs of the programs that stayed
/// (8 sections): the checker's error, not the server's.
///
/// Offline: carrier 1 has programs a and b; a reload adds d. No table of the carrier may
/// take a new version with the content it had.
#[test]
#[ignore = "slow on the reference kernels: run by hand, see the module documentation"]
fn a_program_added_steps_no_version_of_an_unchanged_table() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let base = plant_of(&gpu, false, &[(1, "a"), (2, "b")], &[(1, "c")]);
    let added = plant_of(&gpu, false, &[(1, "a"), (2, "b"), (3, "d")], &[(1, "c")]);
    let r = run(dir.path(), "noop", &base, &[(2.0, added)], 7.0);
    assert_eq!(r.results, vec!["applied"]);
    let report = tb_ts_verify::check(
        &r.ts[0],
        &tb_ts_verify::Options {
            rate: Some(RATE as f64),
            ..tb_ts_verify::Options::default()
        },
    );
    let noop: Vec<String> = report
        .details()
        .lines()
        .filter(|l| l.contains("SECT-VERSION-NOOP"))
        .map(str::to_owned)
        .collect();
    assert!(
        noop.is_empty(),
        "{} sections took a new version with identical content:\n{}",
        noop.len(),
        noop.join("\n")
    );
}

/// SPEC §13.5.1: a host file with its lineup in a file of its own. The plan runs from the two
/// joined; a reload of the host file reads the lineup file again (a name changed there is a
/// change of the tables, applied), and a lineup file that holds a host key is invalid with
/// nothing applied.
#[test]
#[ignore = "slow on the reference kernels: run by hand, see the module documentation"]
fn a_lineup_file_reloads_with_its_host_file() {
    let (gpu, _card) = gpu();
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let whole = plant_of(&gpu, false, &[(1, "a"), (2, "b")], &[(1, "c")]);
    let at = whole.find("[statmux]").unwrap();
    let (host_part, lineup) = whole.split_at(at);
    let host = |n: &str| {
        format!(
            "{host_part}[lineup]\nfile = \"{}\"\n",
            d.join(format!("lineup-file-{n}.toml")).display()
        )
    };
    std::fs::write(d.join("lineup-file-0.toml"), lineup).unwrap();
    let renamed = lineup.replace("short_name = \"A\"", "short_name = \"RENAMED\"");
    assert_ne!(renamed, lineup);
    std::fs::write(d.join("lineup-file-1.toml"), &renamed).unwrap();
    std::fs::write(
        d.join("lineup-file-2.toml"),
        format!("{renamed}[tuning.output]\nnull_floor_share = 0.03\n"),
    )
    .unwrap();
    let base = totalblonder::config::source::read_host(host("0"))
        .unwrap()
        .text;
    let r = run(
        d,
        "lineup",
        &base,
        &[(2.0, host("1")), (3.0, host("2"))],
        5.0,
    );
    assert_eq!(r.results, ["applied", "invalid"], "{:?}", r.reports);
    assert!(
        r.reports[0].keys.iter().any(|k| k.contains("short_name")),
        "{:?}",
        r.reports[0]
    );
    assert!(
        r.reports[1]
            .error
            .as_deref()
            .is_some_and(|e| e.contains("belongs in the host file")),
        "{:?}",
        r.reports[1]
    );
}
