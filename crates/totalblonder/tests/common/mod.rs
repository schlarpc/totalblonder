//! What the end-to-end tests of the server share: the PES packets of a PID, the transport
//! stream checker, the encoder worker.
#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "tests; each test file uses what it needs"
)]

use std::path::PathBuf;

/// One PES packet of a PID: its payload and time stamps (90 kHz).
pub struct Pes {
    pub data: Vec<u8>,
    pub pts: i64,
    pub dts: i64,
}

/// The PES packets of `pid` in a transport stream.
pub fn demux(ts: &[u8], pid: u16) -> Vec<Pes> {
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

/// The transport stream checked by `tb-ts-verify` at the carrier's rate: violations at S1 to
/// S3.
pub fn ts_findings(ts: &[u8], rate: u64) -> (u64, Vec<String>) {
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
    // (what was found, where: for whoever reads a failure)
    if n > 0 {
        for l in report
            .details()
            .lines()
            .filter(|l| l.starts_with("S1") || l.starts_with("S2") || l.starts_with("S3"))
            .take(20)
        {
            eprintln!("{l}");
        }
    }
    (n, rules)
}

/// The card, for a test that encodes on it (`on`; off for the reference kernels on the CPU,
/// which hold nothing): an exclusive lock on a file the test processes of this machine share,
/// held until the guard is dropped. A test takes it before it first touches the card and
/// keeps it to its end, so the GPU tests run one at a time on the card whatever the runner
/// (nextest's process per test, `cargo test`'s threads in one process), with no flag. Why:
/// several test processes on one card (an RX 7900 XTX, HIP) stalled it. Plans did not
/// finish within the hub's 5 s, their pictures became repeats and the plans after them
/// failed ("host region overlaps one named by a plan still in flight"), so two runs of one
/// plant differed; with no limit they did not finish in six minutes, the card 8 % busy. A
/// lock taken per run was not enough: a process that had run once kept the card slow for
/// the others (its runtime's queues stay until the process ends; with ten such processes a
/// 5 s test took minutes), so the lock is per test, and the process ends with it.
pub fn card(on: bool) -> Option<std::fs::File> {
    if !on {
        return None;
    }
    // (`/tmp`, not the temporary directory: a Nix shell gives each shell its own)
    let dir = PathBuf::from("/tmp");
    let path = if dir.is_dir() {
        dir
    } else {
        std::env::temp_dir()
    }
    .join("totalblonder-gpu-tests.lock");
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    f.lock()
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    Some(f)
}

/// The worker binary as the server finds it: `TB_ENCWORKER`, else `tb-encworker` in the
/// directory above the test's (`target/<profile>/tb-encworker` for
/// `target/<profile>/deps/h264-…`). Cargo does not build another package's binary for a
/// test, so when it is not there it is built there first (`cargo build -p tb-encworker`, the
/// test's profile and target; once per process, the build serialized by Cargo's own lock):
/// a test that needs the worker finds it without `TB_ENCWORKER` set by hand.
pub fn worker() -> Option<PathBuf> {
    static BUILT: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    // (where the server looks for it, which a run in this process relies on)
    if let Ok(p) = totalblonder::runtime::encworker_path() {
        return Some(p);
    }
    // (not in the Nix checks' sandbox, which sets TB_ALLOW_SKIP: it has no registry to build
    // from, and its tests skip what needs the worker)
    if std::env::var_os("TB_ALLOW_SKIP").is_some() {
        return None;
    }
    BUILT.get_or_init(build_worker);
    totalblonder::runtime::encworker_path().ok()
}

/// Builds `tb-encworker` into the directory above the test binary's (see [`worker`]); what
/// went wrong is said on stderr (the caller then finds no worker).
fn build_worker() {
    let Ok(me) = std::env::current_exe() else {
        return;
    };
    // target[/<triple>]/<profile>/deps/<test>
    let Some(profile_dir) = me.parent().and_then(|d| d.parent()) else {
        return;
    };
    let profile = profile_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("debug")
        .to_owned();
    let triple = std::env::var("CARGO_BUILD_TARGET").ok();
    let mut target_dir = profile_dir.parent().map(PathBuf::from);
    if let (Some(t), Some(d)) = (&triple, &target_dir)
        && d.file_name().and_then(|n| n.to_str()) == Some(t.as_str())
    {
        target_dir = d.parent().map(PathBuf::from);
    }
    let Some(target_dir) = target_dir else {
        return;
    };
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut cmd = std::process::Command::new(cargo);
    cmd.args(["build", "-p", "tb-encworker", "--bin", "tb-encworker"])
        .arg("--target-dir")
        .arg(&target_dir)
        .current_dir(env!("CARGO_MANIFEST_DIR"));
    match profile.as_str() {
        "debug" => {}
        "release" => {
            cmd.arg("--release");
        }
        p => {
            cmd.args(["--profile", p]);
        }
    }
    if let Some(t) = &triple {
        cmd.args(["--target", t]);
    }
    eprintln!("tb-encworker not built: building it ({cmd:?})");
    match cmd.status() {
        Ok(s) if s.success() => {}
        Ok(s) => eprintln!("building tb-encworker failed: {s}"),
        Err(e) => eprintln!("building tb-encworker: {e}"),
    }
}

use tb_h264::au::{AccessUnit, Assembler};
use tb_h264::nal::{Nal, split_annex_b};
use tb_h264::verify::{AuTiming, Config, Verifier};

/// Rules libx264 cannot meet truthfully (as in tb-encworker's tests/verify.rs): it writes
/// chroma_loc_info only for types 1 to 5, and the pictures are sited as MPEG-2's (type 0,
/// also the meaning of an absent element).
const EXPECTED: [&str; 1] = ["VUI-CHROMA-LOC"];

/// What the H.264 checks found in one stream.
#[derive(Debug, Default)]
pub struct H264Report {
    pub access_units: usize,
    pub idr: usize,
    /// Blocking findings of the verifier, other than [`EXPECTED`].
    pub bad: Vec<String>,
    /// Pictures with an Active Format Description.
    pub afd: usize,
    /// The aspect_ratio_idc of the sequence parameter sets, in order, each change once.
    pub aspect_idcs: Vec<u8>,
    /// Pictures with cc_data().
    pub captioned: usize,
    /// The printable characters of CEA-608 field 1.
    pub text: String,
    /// The last access unit ends its sequence.
    pub ends: bool,
    /// Every PES has a PTS, and DTS ≤ PTS.
    pub times_ok: bool,
    /// Pictures with a user_data_unregistered SEI (x264's version string, which the server
    /// drops).
    pub unregistered: usize,
}

/// The H.264 checks of one stream's PES packets: the cable verifier group by group (a group
/// starts at an IDR picture) with the stream's own time stamps, and its side data.
pub fn check_h264(pes: &[Pes]) -> H264Report {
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
        if let Some(idc) = a
            .sps
            .as_ref()
            .and_then(|s| s.vui.as_ref())
            .and_then(|v| v.aspect_ratio_idc)
            && r.aspect_idcs.last() != Some(&idc)
        {
            r.aspect_idcs.push(idc);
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

/// A caption service, as a PMT announces it and as a picture carries it: the CEA-608 data
/// stream, one whatever fields carry it (CTA-708-E §4.5: "at most one CEA-608 datastream
/// signaled. The CEA-608 data itself signals the individual CEA-608 caption channels"), or a
/// CEA-708 service number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CaptionSvc {
    Cea608,
    Digital(u8),
}

/// A caption service and its language, as a caption_service_descriptor entry says them.
pub type CaptionEntry = (CaptionSvc, [u8; 3]);

/// A PMT's version and its caption services.
type Announced = (Option<u8>, Vec<CaptionSvc>);

/// One picture of a video PID with what it carries in its captions and what the program's PMT
/// announced when its first byte went.
#[derive(Debug, Clone)]
pub struct CaptionedPicture {
    /// Its presentation time, 90 kHz.
    pub pts: i64,
    /// The services of the PMT in force at its first packet (the video entry's
    /// caption_service_descriptor, A/65 §6.9.2 Table 6.26), and the PMT's version.
    pub announced: Vec<CaptionSvc>,
    pub pmt_version: Option<u8>,
    /// The services it carries bytes of: a CEA-608 construct with cc_valid 1 on a field; a
    /// DTVCC packet (CTA-708-E §5) that begins in it, with a service block of the service.
    pub sent: Vec<CaptionSvc>,
    /// Its CEA-608 pairs with cc_valid 1, (field 2, the bytes).
    pub pairs: Vec<(bool, [u8; 2])>,
    /// It carries cc_data at all.
    pub has_cc: bool,
    /// Its constructs.
    pub constructs: Vec<[u8; 3]>,
}

/// The caption services of a PMT section's elementary stream `video_pid` (None: not a PMT).
fn pmt_captions(sec: &[u8], video_pid: u16) -> Option<(u8, Vec<CaptionSvc>)> {
    pmt_caption_entries(sec, video_pid).map(|(v, e)| (v, e.into_iter().map(|(s, _)| s).collect()))
}

/// The caption services of the last PMT on `pmt_pid` for `video_pid`, each with its language
/// as the caption_service_descriptor writes it (A/65 §6.9.2 Table 6.26).
pub fn last_caption_entries(ts: &[u8], pmt_pid: u16, video_pid: u16) -> Vec<CaptionEntry> {
    let mut last = Vec::new();
    for p in ts.as_chunks::<188>().0 {
        let pid = (u16::from(p[1] & 0x1F) << 8) | u16::from(p[2]);
        let afc = (p[3] >> 4) & 3;
        if p[0] != 0x47 || afc & 1 == 0 || pid != pmt_pid || p[1] & 0x40 == 0 {
            continue;
        }
        let at = if afc & 2 != 0 {
            5 + usize::from(p[4])
        } else {
            4
        };
        let Some(payload) = p.get(at..) else { continue };
        let ptr = usize::from(payload[0]);
        if let Some((_, e)) = payload
            .get(1 + ptr..)
            .and_then(|sec| pmt_caption_entries(sec, video_pid))
        {
            last = e;
        }
    }
    last
}

/// [`pmt_captions`], each service with its language.
fn pmt_caption_entries(sec: &[u8], video_pid: u16) -> Option<(u8, Vec<CaptionEntry>)> {
    if sec.first() != Some(&0x02) || sec.len() < 12 {
        return None;
    }
    let len = (usize::from(sec[1] & 0x0F) << 8) | usize::from(sec[2]);
    let end = (3 + len).min(sec.len()).saturating_sub(4);
    let version = (sec[5] >> 1) & 0x1F;
    let pil = (usize::from(sec[10] & 0x0F) << 8) | usize::from(sec[11]);
    let mut i = 12 + pil;
    let mut out = Vec::new();
    while i + 5 <= end {
        let pid = (u16::from(sec[i + 1] & 0x1F) << 8) | u16::from(sec[i + 2]);
        let n = (usize::from(sec[i + 3] & 0x0F) << 8) | usize::from(sec[i + 4]);
        let ds = &sec[i + 5..(i + 5 + n).min(end)];
        if pid == video_pid {
            let mut j = 0;
            while j + 2 <= ds.len() {
                let (tag, l) = (ds[j], usize::from(ds[j + 1]));
                let body = &ds[j + 2..(j + 2 + l).min(ds.len())];
                if tag == 0x86 && !body.is_empty() {
                    let count = usize::from(body[0] & 0x1F);
                    for k in 0..count {
                        let Some(e) = body.get(1 + 6 * k..7 + 6 * k) else {
                            break;
                        };
                        let svc = if e[3] & 0x80 != 0 {
                            CaptionSvc::Digital(e[3] & 0x3F)
                        } else {
                            CaptionSvc::Cea608
                        };
                        out.push((svc, [e[0], e[1], e[2]]));
                    }
                }
                j += 2 + l;
            }
        }
        i += 5 + n;
    }
    out.sort();
    Some((version, out))
}

/// The cc_data() constructs of an MPEG-2 picture's user data (A/53-4 §6.2.3: user_data_start_code,
/// 'GA94', user_data_type_code 0x03, then cc_count and the constructs).
fn mpeg2_cc(es: &[u8]) -> Option<Vec<[u8; 3]>> {
    let at = es
        .windows(9)
        .position(|w| w == [0, 0, 1, 0xB2, b'G', b'A', b'9', b'4', 0x03])?;
    let b = es.get(at + 9..)?;
    let n = usize::from(b.first()? & 0x1F);
    let c = b.get(2..2 + 3 * n)?;
    Some(c.as_chunks::<3>().0.to_vec())
}

/// Every picture of `video_pid` (MPEG-2) in display order, with its captions and the caption
/// services of `pmt_pid`'s PMT in force when it went (a checker of the transport stream,
/// independent of the server: what a receiver sees).
pub fn captions_on_air(ts: &[u8], pmt_pid: u16, video_pid: u16) -> Vec<CaptionedPicture> {
    let mut announced: Announced = (None, Vec::new());
    let mut pics: Vec<(Vec<u8>, Announced)> = Vec::new();
    let mut cur: Option<(Vec<u8>, Announced)> = None;
    for p in ts.as_chunks::<188>().0 {
        let pid = (u16::from(p[1] & 0x1F) << 8) | u16::from(p[2]);
        let afc = (p[3] >> 4) & 3;
        if p[0] != 0x47 || afc & 1 == 0 {
            continue;
        }
        let at = if afc & 2 != 0 {
            5 + usize::from(p[4])
        } else {
            4
        };
        let Some(payload) = p.get(at..) else { continue };
        let start = p[1] & 0x40 != 0;
        if pid == pmt_pid && start {
            let ptr = usize::from(payload[0]);
            if let Some((v, s)) = payload
                .get(1 + ptr..)
                .and_then(|sec| pmt_captions(sec, video_pid))
            {
                announced = (Some(v), s);
            }
        } else if pid == video_pid {
            if start && let Some(c) = cur.replace((Vec::new(), announced.clone())) {
                pics.push(c);
            }
            if let Some((b, _)) = cur.as_mut() {
                b.extend_from_slice(payload);
            }
        }
    }
    pics.extend(cur);
    let mut out: Vec<CaptionedPicture> = pics
        .into_iter()
        .filter_map(|(buf, (v, a))| {
            let h = tb_ts::pes::parse(&buf).ok()?;
            let es = &buf[h.header_len..];
            let cc = mpeg2_cc(es);
            let mut sent = Vec::new();
            let mut pairs = Vec::new();
            for c in cc.iter().flatten() {
                if c[0] & 0x04 != 0 && c[0] & 0x03 < 2 {
                    let f2 = c[0] & 0x03 == 1;
                    sent.push(CaptionSvc::Cea608);
                    pairs.push((f2, [c[1], c[2]]));
                }
            }
            Some(CaptionedPicture {
                pts: h.pts.map_or(-1, |t| t.get() as i64),
                announced: a,
                pmt_version: v,
                sent,
                pairs,
                has_cc: cc.is_some(),
                constructs: cc.unwrap_or_default(),
            })
        })
        .collect();
    out.sort_by_key(|p| p.pts);
    // DTVCC packets, in display order: each one's services to the picture it begins in
    let ccs: Vec<Vec<[u8; 3]>> = out.iter().map(|p| p.constructs.clone()).collect();
    let mut open: Option<(usize, Vec<u8>, usize)> = None;
    let mut done: Vec<(usize, Vec<u8>)> = Vec::new();
    for (k, cs) in ccs.iter().enumerate() {
        for c in cs {
            if c[0] & 0x04 == 0 || c[0] & 0x03 < 2 {
                continue;
            }
            if c[0] & 0x03 == 3 {
                if let Some((s, b, _)) = open.take() {
                    done.push((s, b));
                }
                let code = usize::from(c[1] & 0x3F);
                open = Some((k, vec![c[1], c[2]], if code == 0 { 128 } else { 2 * code }));
            } else if let Some((_, b, _)) = open.as_mut() {
                b.extend_from_slice(&c[1..]);
            }
            if open.as_ref().is_some_and(|(_, b, want)| b.len() >= *want)
                && let Some((s, b, _)) = open.take()
            {
                done.push((s, b));
            }
        }
    }
    for (k, pk) in done {
        let mut i = 1;
        while i < pk.len() {
            let h = pk[i];
            if h == 0 {
                break;
            }
            let mut sn = h >> 5;
            let size = usize::from(h & 0x1F);
            i += 1;
            if sn == 7 && size != 0 {
                sn = pk.get(i).map_or(0, |e| e & 0x3F);
                i += 1;
            }
            if let Some(p) = out.get_mut(k) {
                p.sent.push(CaptionSvc::Digital(sn));
            }
            i += size;
        }
    }
    for p in &mut out {
        p.sent.sort();
        p.sent.dedup();
    }
    out
}
