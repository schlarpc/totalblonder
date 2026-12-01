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
