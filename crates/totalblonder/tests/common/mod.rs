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

/// The worker binary as the server finds it: `TB_ENCWORKER`, else `tb-encworker` in the
/// directory above the test's (`target/<profile>/tb-encworker` for
/// `target/<profile>/deps/h264-…`).
pub fn worker() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("TB_ENCWORKER") {
        return Some(PathBuf::from(p));
    }
    let me = std::env::current_exe().ok()?;
    let p = me.parent()?.parent()?.join("tb-encworker");
    p.is_file().then_some(p)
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
