//! Partial transport streams (`Options::partial`, `--partial`): one program filtered out of a
//! two-program stream, as the server's virtual tuner sends one (SPEC §13.6), by a filter
//! written here from H.222.0 (not from the tuner): keep the program's PMT, PCR and
//! elementary PIDs, the PAT rewritten to list the program alone, drop the rest.
//!
//! Both directions: such a stream passes as a partial stream and fails as a complete one
//! (and the two reports differ only by the rules of `PARTIAL_OFF`, which measure arrival
//! times); and a filtered stream with a defect of content still fails as a partial stream.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use tb_ts_verify::rules::{PARTIAL_ONLY, partial_off};
use tb_ts_verify::{Options, Report, check};

/// The two-program stream: programs 1 (PMT 0x30, video 0x31, audio 0x34) and 2 (PMT 0x40,
/// video 0x41, audio 0x44), with PSIP.
fn two() -> Spec {
    let mut spec = Spec::default();
    spec.programs.push(Prog::new(2));
    spec
}

/// What to keep besides program 1's PMT, PCR and elementary PIDs.
#[derive(Clone, Copy, PartialEq)]
enum Keep {
    /// Nothing else.
    Program,
    /// And the PSIP base PID 0x1FFB, byte for byte.
    Psip,
    /// And the PAT as it is (both programs).
    CarrierPat,
}

/// Program 1 of `s` (built from [`two`]), from its first PAT on.
fn filter(spec: &Spec, s: &Stream, keep: Keep) -> Stream {
    let one = Spec {
        programs: vec![spec.programs[0].clone()],
        ..spec.clone()
    };
    let pat1 = pat(&one);
    let p = &spec.programs[0];
    let mut pids = vec![p.pmt_pid, p.pcr_pid, p.video_pid];
    pids.extend(p.audio_pid);
    let first_pat = s.of_pid(0)[0];
    let mut packets = Vec::new();
    for q in &s.packets[first_pat..] {
        let pid = (u16::from(q[1] & 0x1F) << 8) | u16::from(q[2]);
        if pid == 0 {
            let mut q = *q;
            if keep != Keep::CarrierPat {
                // pointer_field 0, then the one-program PAT, stuffing after it
                q[4] = 0;
                q[5..5 + pat1.len()].copy_from_slice(&pat1);
                q[5 + pat1.len()..].fill(0xFF);
            }
            packets.push(q);
        } else if pids.contains(&pid) || (keep == Keep::Psip && pid == 0x1FFB) {
            packets.push(*q);
        }
    }
    Stream { packets }
}

fn partial_opts(spec: &Spec) -> Options {
    Options {
        partial: true,
        rate: None,
        ..opts(spec)
    }
}

fn complete_opts(spec: &Spec) -> Options {
    Options {
        rate: None,
        ..opts(spec)
    }
}

fn ids(r: &Report) -> Vec<&'static str> {
    r.counts.keys().map(|r| r.info().id).collect()
}

/// The filtered program passes as a partial stream. As a complete stream it fails, on rules
/// that measure arrival times only (the T-STD, the PAT's interval, the PCR intervals: the
/// bytes taken out between PCRs change each byte's arrival, H.222.0 §2.4.2.2): every rule the complete check reports and the partial
/// one does not is one of `PARTIAL_OFF`, and the complete check reports some.
#[test]
fn a_filtered_program_passes_as_partial_and_fails_as_complete() {
    let spec = two();
    let s = filter(&spec, &build(&spec), Keep::Program);
    let r = check(&s.bytes(), &partial_opts(&spec));
    expect(&r, &[]);
    assert!(r.stats.partial);
    assert_eq!(r.stats.programs.len(), 1);
    // the program clock: the stream's 3 s, less the time before its first PAT
    let d = r.stats.duration_s.unwrap();
    assert!((2.8..3.0).contains(&d), "duration {d}");
    let full = check(&s.bytes(), &complete_opts(&spec));
    let only_full: Vec<_> = full
        .counts
        .keys()
        .filter(|k| !r.counts.contains_key(k))
        .copied()
        .collect();
    // (as on the viewer streams of the server: the video's transport buffer overflows)
    assert!(
        ids(&full).contains(&"TSTD-TB-OVERFLOW"),
        "{}",
        full.summary()
    );
    assert!(!only_full.is_empty(), "{}", full.summary());
    for k in &only_full {
        assert!(
            partial_off(*k).is_some(),
            "{} fails the complete check and is not an arrival rule\n{}",
            k.info().id,
            full.details()
        );
    }
}

/// A complete, conformant stream is a partial one too (a subset of itself): clean.
#[test]
fn a_complete_stream_is_a_clean_partial_one() {
    let spec = two();
    let r = check(&build(&spec).bytes(), &partial_opts(&spec));
    expect(&r, &[]);
}

/// The same with the carrier's PSIP kept byte for byte (as the virtual tuner keeps 0x1FFB):
/// its VCT still names program 2 as a channel of this transport stream, which the stream does
/// not carry. A/65 §6.3.1: program_number 0 for a channel not present in the transport stream.
#[test]
fn a_filtered_program_whose_vct_names_the_other_program_is_refused() {
    let spec = two();
    let s = filter(&spec, &build(&spec), Keep::Psip);
    let r = check(&s.bytes(), &partial_opts(&spec));
    expect(&r, &["VCT-PROGRAM"]);
}

/// The carrier's PAT left in: it lists program 2, which is not there.
#[test]
fn a_pat_that_still_lists_the_other_program_is_refused() {
    let spec = two();
    let s = filter(&spec, &build(&spec), Keep::CarrierPat);
    let r = check(&s.bytes(), &partial_opts(&spec));
    expect(&r, &["PARTIAL-PAT-PROGRAM"]);
}

/// A video packet lost in the filter: a continuity error, partial or not.
#[test]
fn a_lost_packet_is_a_continuity_error() {
    let spec = two();
    let mut s = filter(&spec, &build(&spec), Keep::Program);
    let i = s.of_pid(0x31)[200];
    s.packets.remove(i);
    let r = check(&s.bytes(), &partial_opts(&spec));
    assert!(ids(&r).contains(&"CC-ERROR"), "{}", r.summary());
}

/// A PCR alone (adaptation field only) sent before the PID's first payload packet, with the
/// counter of a payload packet the filter did not send: the counter does not move in a
/// packet without payload (H.222.0 §2.4.3.3), so the next payload packet's is a jump.
#[test]
fn a_pcr_alone_with_the_counter_of_a_dropped_packet_is_a_continuity_error() {
    let spec = two();
    let mut s = filter(&spec, &build(&spec), Keep::Program);
    let first = s.of_pid(0x31)[0];
    let cc = s.packets[first][3] & 0x0F;
    let mut q = [0xFFu8; 188];
    q[..6].copy_from_slice(&[0x47, 0x00, 0x31, 0x20 | ((cc + 5) & 0x0F), 183, 0x10]);
    put_pcr(
        &mut q[6..12],
        get_pcr(&s.packets[s.pcr_packets(0x31)[0]][6..12]),
    );
    s.packets.insert(first, q);
    let r = check(&s.bytes(), &partial_opts(&spec));
    assert!(ids(&r).contains(&"CC-ERROR"), "{}", r.details());
}

/// A PMT with a bad CRC.
#[test]
fn a_bad_crc_is_refused() {
    let spec = two();
    let mut s = filter(&spec, &build(&spec), Keep::Program);
    let i = s.of_pid(0x30)[3];
    let off = sec_off(&s.packets[i]);
    s.packets[i][off + 12] ^= 0x01;
    let r = check(&s.bytes(), &partial_opts(&spec));
    assert!(ids(&r).contains(&"SECT-CRC"), "{}", r.summary());
}

/// Program 2's video left in, which nothing in the stream references.
#[test]
fn a_stream_the_tables_do_not_name_is_refused() {
    let spec = two();
    let full = build(&spec);
    let s = filter(&spec, &full, Keep::Program);
    let mut with2 = Stream {
        packets: Vec::new(),
    };
    // program 1's packets in their order, with program 2's video between them
    let first_pat = full.of_pid(0)[0];
    let mut it = s.packets.iter();
    for (k, q) in full.packets.iter().enumerate().skip(first_pat) {
        let pid = (u16::from(q[1] & 0x1F) << 8) | u16::from(q[2]);
        if pid == 0x41 {
            with2.packets.push(*q);
        } else if [0, 0x30, 0x31, 0x34].contains(&pid) {
            with2.packets.push(*it.next().unwrap());
        }
        let _ = k;
    }
    let r = check(&with2.bytes(), &partial_opts(&spec));
    expect(&r, &["PARTIAL-PID-UNREFERENCED"]);
    // and the rules only --partial has never fire on a complete stream
    let c = check(&with2.bytes(), &complete_opts(&spec));
    for k in PARTIAL_ONLY {
        assert!(!c.counts.contains_key(k));
    }
}

/// `--partial` with `--rate` is a usage error; `--partial` alone is accepted.
#[test]
fn the_command_line_refuses_a_rate_with_partial() {
    let exe = env!("CARGO_BIN_EXE_tb-ts-verify");
    let dir = std::env::temp_dir().join(format!("tb-ts-verify-partial-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("one.ts");
    let spec = two();
    std::fs::write(&f, filter(&spec, &build(&spec), Keep::Program).bytes()).unwrap();
    let st = std::process::Command::new(exe)
        .args(["--partial", "--rate", "38800000"])
        .arg(&f)
        .output()
        .unwrap();
    assert_eq!(st.status.code(), Some(2));
    let st = std::process::Command::new(exe)
        .args(["--partial", "--fail-on", "S4"])
        .arg(&f)
        .output()
        .unwrap();
    assert_eq!(
        st.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&st.stdout)
    );
    let st = std::process::Command::new(exe)
        .args(["--fail-on", "S4"])
        .arg(&f)
        .output()
        .unwrap();
    assert_eq!(st.status.code(), Some(1));
    std::fs::remove_dir_all(&dir).unwrap();
}
