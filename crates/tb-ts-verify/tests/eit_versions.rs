//! The scope of an EIT's version_number: the table EIT-k as a whole, every instance on its
//! PID, not one instance (one source_id).
//!
//! A/65 §6.5 (p.42–43): "version_number – This 5-bit field is the version number of EIT-i.
//! The version number shall be incremented by 1 modulo 32 when any field in the EIT-i
//! changes. [...] The value of this field shall be identical to that of the corresponding
//! entry in the MGT." The MGT has one table_type_version_number for EIT-k (§6.2, p.27: "the
//! value of this field for EIT-3 will be the same as that of the version_number that appears
//! in the actual EIT-3"), and the scope of a version is the table's PID (§6.2, p.26; Annex
//! D.9, p.123–124). So when one channel's instance changes, every instance on the PID takes
//! the new version, the unchanged ones with their content as it was. That is not a version
//! "with identical content" (`SECT-VERSION-NOOP`): the table it versions changed. A new
//! version of EIT-k in which no instance changed is one (§6.5: "when any field in the EIT-i
//! changes", and only then), and the checker says so.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use tb_ts_verify::check;

/// Packets of `b` replace those of `a` from time `t` on (as `tests/rules.rs` does).
fn splice(spec_a: &Spec, spec_b: &Spec, t: f64) -> Stream {
    let a = build(spec_a);
    let b = build(spec_b);
    let k = a.at(spec_a, t);
    let mut packets = a.packets[..k].to_vec();
    packets.extend_from_slice(&b.packets[k..]);
    Stream { packets }
}

/// Two channels, each with its EIT-0 instance on one PID, version 0.
fn two() -> Spec {
    Spec {
        programs: vec![Prog::new(1), Prog::new(2)],
        ..Spec::default()
    }
}

/// Version 1 of EIT-0 (every instance) and of the MGT, whose EIT-0 entry says 1. The
/// MGT's body is 1 byte of protocol_version, 2 of tables_defined, then 11 bytes per entry:
/// the CVCT's, then EIT-0's, whose version byte is the fifth (A/65 Table 6.2).
fn eit0_version_1(s: &mut Vec<u8>) {
    match s[0] {
        0xCB => s[5] = 0xC1 | (1 << 1),
        0xC7 => {
            s[5] = 0xC1 | (1 << 1);
            assert_eq!(&s[22..24], &[0x01, 0x00], "the MGT's second entry is EIT-0");
            s[26] = 0xE0 | 1;
        }
        _ => {}
    }
}

/// As [`eit0_version_1`], and the event of source 2 is a second shorter (its
/// length_in_seconds, the low bits of the event's sixth to eighth bytes).
fn eit0_version_1_source_2_changed(s: &mut Vec<u8>) {
    eit0_version_1(s);
    if s[0] == 0xCB && s[3..5] == [0, 2] && s[9] > 0 {
        s[18] -= 1;
    }
}

fn ids(r: &tb_ts_verify::Report) -> Vec<&'static str> {
    let mut got: Vec<&str> = r.counts.keys().map(|r| r.info().id).collect();
    got.sort_unstable();
    got
}

/// One channel's events change: EIT-0 takes version 1 on every instance (A/65 §6.5), the
/// other channel's as it was. Nothing is wrong.
#[test]
#[ignore = "a finding, not fixed: SECT-VERSION-NOOP is judged per instance, while A/65 §6.5 \
            and §6.2 version EIT-k as a whole"]
fn one_instance_changed_steps_every_instance_and_is_no_noop() {
    let a = two();
    let b = Spec {
        hook: Some(eit0_version_1_source_2_changed),
        ..two()
    };
    let r = check(&splice(&a, &b, 1.5).bytes(), &opts(&a));
    assert_eq!(ids(&r), Vec::<&str>::new(), "{}", r.details());
}

/// EIT-0 takes version 1 on every instance and no instance changed: a new version of an
/// unchanged table, found once, for the table on its PID.
#[test]
fn no_instance_changed_is_a_noop_of_the_table() {
    let a = two();
    let b = Spec {
        hook: Some(eit0_version_1),
        ..two()
    };
    let r = check(&splice(&a, &b, 1.5).bytes(), &opts(&a));
    assert_eq!(
        ids(&r),
        // the MGT changed (its EIT-0 entry), so its own version is right
        vec!["SECT-VERSION-NOOP"],
        "{}",
        r.details()
    );
    let details = r.details();
    let noop: Vec<&str> = details
        .lines()
        .filter(|l| l.contains("SECT-VERSION-NOOP") && l.contains("0xCB"))
        .collect();
    assert!(!noop.is_empty(), "{details}");
}
