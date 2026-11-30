//! A producer whose clock is 100 ppm fast or slow: the hold grows deeper or shallower, the
//! gate slips at its bounds (a short excursion through the encoder) and anchors anew. Tiny
//! MPEG-2 pictures keep the five minutes of stream fast to verify.
#![allow(clippy::unwrap_used, clippy::print_stdout, reason = "tests")]

mod common;

use common::*;
use tb_media::{CodecId, Rational};
use tb_passthrough::{GateConfig, Mode, SwitchPlan, VideoGate};
use tb_timeline::Ticks27;

fn tiny_groups(n: usize) -> Vec<Vec<(Vec<u8>, u16, u8)>> {
    let spec = GroupSpec {
        seq: Seq::tiny(),
        ..GroupSpec::default()
    };
    (0..n).map(|k| m2v_group(&spec, (k * 30) as u32)).collect()
}

fn run(cfg: GateConfig, ppm: f64, groups: usize) -> (VideoGate, Log) {
    let gs = tiny_groups(groups);
    let sent = produce_m2v(&gs, P5994, ppm, HZ / 10);
    let mut g = VideoGate::new("video", target_tiny(), cfg).unwrap();
    g.start(
        Ticks27(0),
        &info(CodecId::Mpeg2Video, Rational::MPEG_90K, Vec::new()),
    );
    let mut log = Log::default();
    run_video(&mut g, &sent, &mut log);
    (g, log)
}

fn base() -> GateConfig {
    GateConfig {
        latency: Ticks27::from_secs(3),
        max_drift: Ticks27::from_ms(20),
        ..GateConfig::default()
    }
}

fn entries(log: &Log) -> Vec<Ticks27> {
    log.switches
        .iter()
        .filter_map(|s| match s.1 {
            SwitchPlan::ToPassthrough { first_dts, .. } => Some(first_dts),
            _ => None,
        })
        .collect()
}

#[test]
fn on_our_clock_nothing_slips() {
    let (g, log) = run(base(), 0.0, 120);
    let st = g.status();
    assert_eq!(st.mode, Mode::Passing);
    assert_eq!(st.stats.slips, 0);
    assert!(st.drift.unwrap().0.abs() < 27_000, "{:?}", st.drift);
    check_claims(&log, 1_000_000);
}

#[test]
fn a_fast_producer_slips_when_the_hold_is_too_deep_and_anchors_again() {
    // 20 ms of drift at 100 ppm: 200 s
    let (g, log) = run(base(), 100.0, 640);
    let st = g.status();
    println!("{st:?}");
    assert!(st.stats.slips >= 1);
    assert!(
        log.rules().iter().any(|r| r == "PT-SLIP-DEEP"),
        "{:?}",
        log.rules()
    );
    assert!(!log.rules().iter().any(|r| r == "PT-LATE"));
    // back on air after the excursion, on a new anchor with the hold as deep as at first
    let e = entries(&log);
    assert!(e.len() >= 2, "{e:?}");
    assert_eq!(st.mode, Mode::Passing);
    assert!(st.drift.unwrap().0 < 20 * 27_000);
    // the passthrough streams follow each other in time
    let ends: Vec<_> = log.released.iter().filter(|a| a.ends_stream).collect();
    assert!(ends[0].dts.0 < e[1].0);
    check_claims(&log, 1_000_000);
}

#[test]
fn a_slow_producer_slips_when_the_hold_is_too_shallow() {
    // the slack the hold starts with, on our clock
    let (g, _) = run(base(), 0.0, 60);
    let s0 = g.status().slack.unwrap();
    // a lower bound 20 ms below it: 200 s at 100 ppm slow
    let cfg = GateConfig {
        min_slack: Ticks27(s0.0 - 20 * 27_000),
        ..base()
    };
    let (g, log) = run(cfg, -100.0, 640);
    let st = g.status();
    println!("{st:?}");
    assert!(st.stats.slips >= 1);
    assert!(
        log.rules().iter().any(|r| r == "PT-SLIP-SHALLOW"),
        "{:?}",
        log.rules()
    );
    assert!(!log.rules().iter().any(|r| r == "PT-LATE"));
    assert!(entries(&log).len() >= 2);
    assert_eq!(st.mode, Mode::Passing);
    check_claims(&log, 1_000_000);
}
