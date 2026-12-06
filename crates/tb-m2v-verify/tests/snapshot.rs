//! The verifier's whole result on a fixed corpus, pinned: every finding (rule, position,
//! message), every count, every feature, the totals, for whole streams and group by group.
//!
//! This is the proof of the refactor that moved the syntax layer (bit reader, tables, slice
//! and macroblock parsing) into `tb-m2v-parse` (CLAUDE.md rule 15): the snapshot was written
//! by the verifier before the move and is checked by it after. The corpus:
//!
//! - every coded stream of the golden vectors (`crates/tb-golden/vectors`: the access units
//!   of each session, in order), our encoder's output;
//! - `crates/tb-passthrough/tests/fixtures/dvd_like.m2v` (mpeg2enc and ffmpeg);
//! - hand-built streams of the tests' writer (frame and field pictures, 4:2:2);
//! - seeded mutants of all of them (bit flips, cuts, deleted and duplicated ranges), which
//!   take the error paths: aborts in every layer, resynchronization, concealment vectors
//!   read from damaged data.
//!
//! `TB_SNAPSHOT_WRITE=1 cargo test -p tb-m2v-verify --test snapshot` rewrites the file; a
//! change of it is a change of the verifier's behavior and needs its own explanation.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

mod common;

use common::{B, Bld, I, P, Pic, Seq, base_stream};
use std::fmt::Write as _;
use tb_m2v_verify::{Delivery, Options, Profile, Report, StreamVerifier, verify};

const SNAPSHOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/snapshot.txt");

fn fnv(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= u64::from(b);
        *h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
}

/// The digest of everything a report holds, and a short readable line.
fn digest(r: &Report) -> String {
    let mut h = 0xCBF2_9CE4_8422_2325u64;
    fnv(&mut h, r.summary().as_bytes());
    fnv(&mut h, r.details().as_bytes());
    fnv(&mut h, r.to_json().to_string().as_bytes());
    let mut rules = String::new();
    for (rule, n) in &r.counts {
        let _ = write!(rules, " {}={}", rule.info().id, n);
    }
    format!(
        "{h:016x} bytes={} pics={} frames={} findings={}{}",
        r.bytes,
        r.pictures,
        r.frames,
        r.findings.len(),
        rules
    )
}

fn options() -> [(&'static str, Options); 2] {
    [
        ("h262", Options::default()),
        (
            "scte43",
            Options {
                profile: Profile::Scte43Qam256,
                delivery: Delivery::Operating { rate: None },
                ..Options::default()
            },
        ),
    ]
}

/// The coded streams of the golden vectors: per case and session, the access units in order.
fn golden() -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    for case in tb_golden::case_names() {
        let mut sessions: Vec<Vec<u8>> = Vec::new();
        for r in tb_golden::case(case).unwrap() {
            if r.kind() != "au" || !r.has("data") {
                continue;
            }
            let s = usize::try_from(r.int("s").unwrap()).unwrap();
            if sessions.len() <= s {
                sessions.resize(s + 1, Vec::new());
            }
            sessions[s].extend(r.bytes("data").unwrap());
        }
        for (s, d) in sessions.into_iter().enumerate() {
            if !d.is_empty() {
                out.push((format!("golden/{case}/s{s}"), d));
            }
        }
    }
    out
}

/// A stream that uses most of the syntax (as in the mutation test).
fn rich_stream() -> Vec<u8> {
    let mut b = Bld::new(Seq::interlaced());
    b.seq();
    b.sde(0, Some((1, 1, 1)), true);
    b.gop(0, true);
    b.picture(&Pic::interlaced(I, 0));
    b.picture(&Pic::interlaced(P, 3));
    b.picture(&Pic::interlaced(B, 1));
    b.picture(&Pic::interlaced(B, 2));
    b.picture(&Pic::field(P, 4, 1));
    b.picture(&Pic::field(P, 4, 2));
    b.picture(&Pic::field(B, 5, 2));
    b.picture(&Pic::field(B, 5, 1));
    b.seq_end();
    b.finish()
}

/// Field pictures only, I then P (the P field after the I field of its frame), 4:2:2.
fn fields_422() -> Vec<u8> {
    let seq = Seq {
        chroma: 2,
        pli: 0x85, // 4:2:2 profile at main level
        ..Seq::interlaced()
    };
    let mut b = Bld::new(seq);
    b.seq();
    b.gop(0, true);
    b.picture(&Pic::field(I, 0, 1));
    b.picture(&Pic::field(P, 0, 2));
    b.picture(&Pic::field(P, 3, 1));
    b.picture(&Pic::field(P, 3, 2));
    b.picture(&Pic::field(B, 1, 1));
    b.picture(&Pic::field(B, 1, 2));
    b.seq_end();
    b.finish()
}

/// concealment_motion_vectors set on pictures whose intra macroblocks the writer codes
/// without the vectors: the vector is read from the coefficients (the error paths).
fn conceal_misread() -> Vec<u8> {
    let mut b = Bld::new(Seq::interlaced());
    b.seq();
    b.gop(0, true);
    b.picture(&Pic {
        cmv: true,
        f_code: [[3, 3], [15, 15]],
        ..Pic::interlaced(I, 0)
    });
    b.picture(&Pic {
        cmv: true,
        f_code: [[1, 2], [15, 15]],
        ..Pic::field(I, 1, 1)
    });
    b.seq_end();
    b.finish()
}

fn hand_built() -> Vec<(String, Vec<u8>)> {
    vec![
        ("built/conceal".to_string(), conceal_misread()),
        ("built/base".to_string(), base_stream()),
        ("built/rich".to_string(), rich_stream()),
        ("built/fields422".to_string(), fields_422()),
    ]
}

fn fixture() -> Vec<(String, Vec<u8>)> {
    vec![(
        "fixture/dvd_like".to_string(),
        include_bytes!("../../tb-passthrough/tests/fixtures/dvd_like.m2v").to_vec(),
    )]
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// `n` seeded mutants of a stream.
fn mutants(name: &str, d: &[u8], n: usize, seed: u64) -> Vec<(String, Vec<u8>)> {
    let mut rng = Rng(seed | 1);
    let mut out = Vec::new();
    for k in 0..n {
        let mut m = d.to_vec();
        match k % 5 {
            // a few bit flips anywhere
            0 | 1 => {
                for _ in 0..1 + rng.below(6) {
                    let bit = rng.below(m.len() * 8);
                    m[bit / 8] ^= 0x80 >> (bit % 8);
                }
            }
            // a burst of damage
            2 => {
                let at = rng.below(m.len());
                let len = 1 + rng.below(64);
                for b in m.iter_mut().skip(at).take(len) {
                    *b = rng.next() as u8;
                }
            }
            // a lost range (as a lost transport packet loses 184 bytes)
            3 => {
                let at = rng.below(m.len());
                let len = (1 + rng.below(400)).min(m.len() - at);
                m.drain(at..at + len);
            }
            // a cut, and a duplicated range
            _ => {
                let at = rng.below(m.len());
                let len = (1 + rng.below(300)).min(m.len() - at);
                let dup: Vec<u8> = m[at..at + len].to_vec();
                let to = rng.below(m.len());
                m.splice(to..to, dup);
                let cut = m.len() - rng.below(m.len() / 4 + 1);
                m.truncate(cut);
            }
        }
        out.push((format!("{name}/mutant{k}"), m));
    }
    out
}

/// Offsets at which a group starts: each sequence header, and each GOP header not right after
/// one.
fn group_cuts(d: &[u8]) -> Vec<usize> {
    let mut cuts = vec![0];
    let mut i = 0;
    let mut last_seq = None;
    while i + 3 < d.len() {
        if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
            let code = d[i + 3];
            if code == 0xB3 {
                last_seq = Some(i);
                if i > 0 {
                    cuts.push(i);
                }
            } else if code == 0xB8 && last_seq.is_none_or(|s| i > s + 200) && i > 0 {
                cuts.push(i);
            }
            i += 4;
        } else {
            i += 1;
        }
    }
    cuts.dedup();
    cuts
}

fn corpus() -> Vec<(String, Vec<u8>)> {
    let mut base = golden();
    base.extend(fixture());
    base.extend(hand_built());
    let mut all = base.clone();
    for (i, (name, d)) in base.iter().enumerate() {
        let n = if name.starts_with("fixture/") { 20 } else { 30 };
        all.extend(mutants(
            name,
            d,
            n,
            0x9E37_79B9_7F4A_7C15 ^ (i as u64) << 17,
        ));
    }
    all
}

fn lines() -> String {
    let mut out = String::new();
    for (name, d) in corpus() {
        for (oname, o) in options() {
            let r = verify(&d, &o);
            let _ = writeln!(out, "{name} {oname} whole {}", digest(&r));
        }
        // group by group (the passthrough's live use)
        let cuts = group_cuts(&d);
        let mut v = StreamVerifier::new(&Options::default());
        let mut h = 0xCBF2_9CE4_8422_2325u64;
        for (i, &c) in cuts.iter().enumerate() {
            let end = cuts.get(i + 1).copied().unwrap_or(d.len());
            let r = v.push_group(&d[c..end]);
            fnv(&mut h, digest(&r).as_bytes());
        }
        let _ = writeln!(out, "{name} h262 groups={} {h:016x}", cuts.len());
    }
    out
}

#[test]
fn findings_match_the_snapshot() {
    let now = lines();
    if std::env::var_os("TB_SNAPSHOT_WRITE").is_some() {
        std::fs::write(SNAPSHOT, &now).unwrap();
        return;
    }
    let then = std::fs::read_to_string(SNAPSHOT).expect("tests/snapshot.txt");
    let mut diffs = Vec::new();
    for (a, b) in then.lines().zip(now.lines()) {
        if a != b {
            diffs.push(format!("- {a}\n+ {b}"));
        }
    }
    assert_eq!(
        then.lines().count(),
        now.lines().count(),
        "the corpus changed size"
    );
    assert!(
        diffs.is_empty(),
        "{} of {} results differ from the snapshot:\n{}",
        diffs.len(),
        now.lines().count(),
        diffs
            .iter()
            .take(20)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
