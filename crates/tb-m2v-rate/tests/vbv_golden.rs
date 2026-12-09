//! The buffer model against the golden `vbv` records (work package R1): every session of the
//! cases that run rate control, replayed on a fresh model, compared exactly. The records'
//! operands are the integers the model takes; its state is in them as the nearest doubles
//! (`tb_m2v_rate::approx`), which the replay must reproduce bit for bit.
#![allow(
    clippy::unwrap_used,
    clippy::cast_precision_loss,
    reason = "test code: the replay helpers are not #[test] functions; rates are far below 2^53"
)]

use tb_golden::{GoldenError, Record, case};
use tb_m2v_rate::approx;
use tb_m2v_rate::vbv::{RateChange, Vbv};

/// The rate history as the records print it: `[t0, r0, t1, r1, ...]`, times in seconds, the
/// first -1e18 while it is the rate since forever.
fn history(v: &Vbv) -> Vec<f64> {
    v.changes
        .iter()
        .flat_map(|c| [c.t.map_or(-1e18, |t| approx::seconds(v, t)), c.rate as f64])
        .collect()
}

fn u(r: &Record, field: &str) -> Result<u64, GoldenError> {
    Ok(u64::try_from(r.int(field)?).unwrap())
}

fn replay(name: &str) -> Result<usize, GoldenError> {
    let recs = case(name)?;
    let opens: Vec<&Record> = recs.iter().filter(|r| r.kind() == "open").collect();
    let mut checked = 0;
    for open in opens {
        let s = open.int("s")?;
        if !open.text("error")?.is_empty() {
            continue;
        }
        let mut v = Vbv::new(
            u32::try_from(u(open, "fps_n")?).unwrap(),
            u32::try_from(u(open, "fps_d")?).unwrap(),
            if open.flag("interlaced")? { 2 } else { 1 },
            u(open, "max_bitrate")?,
            u(open, "vbv_bits")?,
            u(open, "bitrate")?,
        );
        assert_eq!(approx::d_seconds(&v), open.num("D")?, "{name} s{s} D");
        assert_eq!(
            v.changes,
            [RateChange {
                t: None,
                rate: v.rate()
            }]
        );
        for (i, r) in recs
            .iter()
            .filter(|r| r.kind() == "vbv" && r.int("s").ok() == Some(s))
            .enumerate()
        {
            let at = format!("{name} s{s} vbv #{i}: {r:?}");
            match r.text("op")? {
                "advance" => {
                    v.advance(v.ticks(u(r, "to")?));
                    assert_eq!(approx::cap_bits(&v), r.num("cap")?, "{at}");
                }
                "set_rate" => {
                    // a change is made at the time of the picture it comes with
                    assert_eq!(v.ticks(u(r, "at")?), v.t, "{at}");
                    v.set_rate(u(r, "rate")?);
                }
                "add" => {
                    v.add(u(r, "bits")?);
                    assert_eq!(approx::room_bits(&v), r.num("room")?, "{at}");
                }
                op => panic!("{at}: unknown op {op}"),
            }
            assert_eq!(approx::d_seconds(&v), r.num("D")?, "{at}");
            assert_eq!(approx::queue_bits(&v), r.num("queue")?, "{at}");
            assert_eq!(approx::t_seconds(&v), r.num("t")?, "{at}");
            assert_eq!(history(&v), r.nums("chg")?, "{at}");
            checked += 1;
        }
    }
    Ok(checked)
}

/// The reader must parse the recorded doubles to the same IEEE value (serde_json needs its
/// `float_roundtrip` feature for that; see Cargo.toml).
#[test]
fn reader_round_trips_doubles() {
    let recs = tb_golden::parse("t", r#"{"k":"x","t":0.10010000000000001}"#).unwrap();
    assert_eq!(
        recs[0].num("t").unwrap(),
        "0.10010000000000001".parse::<f64>().unwrap()
    );
}

#[test]
fn cbr() {
    assert_eq!(replay("cbr").unwrap(), 62);
}

#[test]
fn ladder() {
    assert_eq!(replay("ladder").unwrap(), 48);
}

#[test]
fn interlaced() {
    assert_eq!(replay("interlaced").unwrap(), 49);
}

#[test]
fn shed() {
    assert_eq!(replay("shed").unwrap(), 120);
}

/// The cases recorded by the Rust encoder (crates/tb-golden/vectors/generate.sh): all-skipped pictures and I
/// pictures replaced, a real deadline, sessions at run time, device-written frames, two formats.
#[test]
fn cases_of_the_rust_recorder() {
    for name in [
        "skip", "deadline", "churn", "devin", "twofmt", "film", "film60", "film25",
    ] {
        assert!(replay(name).unwrap() > 20, "{name}");
    }
}
