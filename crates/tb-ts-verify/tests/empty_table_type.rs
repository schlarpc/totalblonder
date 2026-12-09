//! A table type the MGT lists with no bytes: a carrier with no virtual channel.
//!
//! A/65 §6.5 (p.40): each virtual channel has an instance of EIT-k, so with no channel EIT-k
//! has no instance and no section. A/65 §6.2 (p.27): the MGT's `tables_defined` ranges 2 to
//! 370 on cable, and `number_bytes` is "the total number of bytes used for the table_type"
//! (p.28): an EIT-k of no instance is listed with 0 bytes, and its PID carries nothing
//! because there is nothing to carry. SCTE 54 §7.8.1.2 (p.17): EITs are optional on cable.
//!
//! TR 101 290 §5.2.1 item 1.6 (PID_error, p.22-23) is "referred PID does not occur", for the
//! PIDs H.222.0 §2.4.4.8 refers to (a PMT's); the checker holds the MGT's PIDs to it too,
//! each at least every `--psip-pid-timeout`. A PID whose table type has bytes and does not
//! occur is the fault; one whose table type has none has nothing to occur with. Until
//! 2026-12-09 the checker reported every empty carrier's EIT PIDs after 60 s (the
//! production self-check, walkthrough F13: "S1 8" on PIDs 0x1D18 to 0x1D1F).

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use tb_ts_verify::{Rule, check};

/// A carrier of no program for 61 s: PAT, MGT, CVCT and STT, the MGT listing EIT-0 with
/// `bytes` (None: what it has, 0) on its PID, which carries nothing.
fn empty(bytes: Option<u32>) -> Spec {
    Spec {
        programs: Vec::new(),
        secs: 61.0,
        rate: 400_000,
        ett: false,
        events0: Vec::new(),
        mgt_bytes: bytes,
        ..Spec::default()
    }
}

#[test]
#[ignore = "finding: the checker waits for packets on an MGT PID whose table type has 0 bytes (A/65 §6.2 number_bytes; TR 101 290 1.6 is for a referred PID that does not occur)"]
fn a_table_type_of_no_bytes_is_not_awaited() {
    let spec = empty(None);
    let r = check(&build(&spec).bytes(), &opts(&spec));
    assert_eq!(r.count(Rule::PidMissing), 0, "{}", r.details());
    // the other direction: the same PID listed with bytes, and nothing on it, is a fault
    let spec = empty(Some(200));
    let r = check(&build(&spec).bytes(), &opts(&spec));
    assert!(r.count(Rule::PidMissing) > 0, "{}", r.details());
}
