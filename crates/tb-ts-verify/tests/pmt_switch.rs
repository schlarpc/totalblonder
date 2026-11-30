//! A PMT that changes with the stream it describes (SPEC §7.8): an E-AC-3 track that goes from
//! 2/0 to 3/2 + LFE at one frame, with a PMT whose E-AC-3 descriptor says so. The checker
//! judges each frame by the PMT valid when the frame arrives, that is once the PMT's last byte
//! has left Bsys (H.222.0 §2.4.4, p.46). A frame-exact switch gives no finding; a PMT sent
//! after the frame, or before it but too close for Bsys, or before the last frame of the old
//! layout, gives DESC-EAC3-STREAM.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use tb_ts_verify::Report;

const APID: u16 = 0x34;
const PMT: u16 = 0x30;

/// Where the new PMT goes.
#[derive(Clone, Copy, Debug)]
enum At {
    /// After the last frame of the old layout, early enough to be valid at the first new one.
    Exact,
    /// Just before the first new frame: it arrives first, but is still in Bsys.
    Tight,
    /// After the first new frame has begun.
    Late,
    /// Before the last frame of the old layout.
    Early,
}

fn spec() -> Spec {
    let mut p = Prog::avc(1);
    // 768-byte frames (five packets): a gap of about 27 ms between frames.
    p.eac3.size = 768;
    // PAT and PMT every 95 ms, so that three frames fit between them.
    Spec {
        programs: vec![p],
        pat_period: 0.095,
        pmt_period: 0.095,
        ..Spec::default()
    }
}

/// The stream of [`spec`], its track in 3/2 + LFE from a frame on, and a PMT of version 1 that
/// says so sent `at` and then in place of every later instance.
fn switched(at: At) -> Report {
    let spec = spec();
    let mut s = build(&spec);
    let slot = 1504.0 / spec.rate as f64;
    let starts = s.starts(APID);
    let audio = s.of_pid(APID);
    let end_of = |j: usize| *audio.iter().rfind(|&&i| i < starts[j]).unwrap();
    let psi: Vec<usize> = (0..s.packets.len())
        .filter(|&i| matches!(s.pid(i), 0 | PMT))
        .collect();
    // The first new frame j: no PAT or PMT in the 40 ms before the gap the PMT goes in (the
    // one before frame j, or before frame j - 1 for `Early`) or in it, so Bsys holds only the
    // new PMT when it matters. `end_of(k)` is the last packet of frame k - 1.
    let quiet = (0.04 / slot) as usize;
    let calm = |k: usize| {
        !psi.iter()
            .any(|&i| i + quiet >= end_of(k) && i <= starts[k])
    };
    let j = (20..starts.len() - 5)
        .find(|&j| match at {
            At::Early => calm(j - 1),
            _ => calm(j),
        })
        .unwrap();
    let null_before = |i: usize| (0..i).rev().find(|&k| s.pid(k) == 0x1FFF).unwrap();
    let x = match at {
        At::Exact => s.null_after(end_of(j) + 1),
        At::Tight => null_before(starts[j]),
        At::Late => s.null_after(starts[j] + 1),
        At::Early => s.null_after(end_of(j - 1) + 1),
    };
    for &k in &starts[j..] {
        let p = &mut s.packets[k];
        let at = (4..186)
            .find(|&i| p[i] == 0x0B && p[i + 1] == 0x77)
            .unwrap();
        // fscod 48 kHz, six blocks, acmod 3/2, LFE.
        p[at + 4] = 0x3F;
    }
    let mut spec1 = spec.clone();
    spec1.version = 1;
    let mut p1 = spec.programs[0].clone();
    p1.audio_desc = [
        vec![0x05, 0x04, b'A', b'C', b'-', b'3'],
        eac3_desc_with(0, 4, Some((0, 1)), b"eng"),
        iso639(b"eng"),
    ]
    .concat();
    let payload = packetize_section(&pmt(&spec1, &p1));
    assert_eq!(payload.len(), 1);
    let mut pkt = [0u8; 188];
    pkt[..4].copy_from_slice(&[0x47, 0x40 | (PMT >> 8) as u8, PMT as u8, 0x10]);
    pkt[4..].copy_from_slice(&payload[0]);
    s.packets[x] = pkt;
    for i in s.of_pid(PMT) {
        if i > x && s.packets[i][1] & 0x40 != 0 {
            s.packets[i][4..].copy_from_slice(&payload[0]);
        }
    }
    for (n, i) in s.of_pid(PMT).into_iter().enumerate() {
        s.packets[i][3] = (s.packets[i][3] & 0xF0) | (n as u8 & 0x0F);
    }
    let gap = |a: usize, b: usize| (b as f64 - a as f64) * slot * 1000.0;
    eprintln!(
        "{at:?}: PMT {:.1} ms after the old layout's last packet, {:.1} ms before the new one's first",
        gap(end_of(j), x),
        gap(x, starts[j])
    );
    run(&spec, &s)
}

#[test]
fn a_frame_exact_switch_passes() {
    let base = ids(&run(&spec(), &build(&spec())));
    assert_eq!(ids(&switched(At::Exact)), base);
}

#[test]
fn a_switch_sent_late_is_found() {
    let base = ids(&run(&spec(), &build(&spec())));
    for at in [At::Late, At::Tight, At::Early] {
        let r = switched(at);
        let mut want = base.clone();
        want.push("DESC-EAC3-STREAM");
        want.sort_unstable();
        let mut got = ids(&r);
        got.sort_unstable();
        assert_eq!(got, want, "{at:?}\n{}", r.details());
        assert_eq!(
            r.counts
                .iter()
                .find(|(k, _)| k.info().id == "DESC-EAC3-STREAM")
                .map(|x| *x.1),
            Some(1),
            "{at:?}: one frame is judged by the wrong PMT"
        );
    }
}
