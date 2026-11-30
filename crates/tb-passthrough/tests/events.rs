//! The events a person reads: one line per change of mode or of the reasons, not per group.
#![allow(clippy::unwrap_used, clippy::print_stdout, reason = "tests")]

mod common;

use common::*;
use tb_media::{CodecId, Rational};
use tb_passthrough::{Cause, Mode, VideoGate};
use tb_timeline::Ticks27;

/// A stream in another format whose groups are now too long and now short (what a real
/// H.264 1080p23.976 input into a 1080i program did: 45 lines in 195 s, alternating
/// `ineligible PT-FORMAT-RATE` and `refused PT-GROUP-DURATION`). It is ineligible once, with
/// every mismatch in that line, and its groups are not judged until its format changes; then
/// it is eligible, and passes after the hysteresis.
#[test]
fn a_stream_in_another_format_is_said_once_with_every_mismatch() {
    let wrong = Seq {
        w: 96,
        h: 64,
        frc: 4, // 29.97
        progressive: false,
        ..Seq::tiny()
    };
    let mut gs = Vec::new();
    for k in 0..120usize {
        // 3 s and 0.2 s groups, alternating
        let frames = if k % 2 == 0 { 180 } else { 12 };
        let spec = GroupSpec {
            seq: wrong.clone(),
            frames,
            ..GroupSpec::default()
        };
        gs.push(m2v_group(&spec, 0));
    }
    let wrong_aus: usize = gs.iter().map(Vec::len).sum();
    for _ in 0..40 {
        let spec = GroupSpec {
            seq: Seq::tiny(),
            ..GroupSpec::default()
        };
        gs.push(m2v_group(&spec, 0));
    }
    let sent = produce_m2v(&gs, P5994, 0.0, HZ / 10);
    let mut g = VideoGate::new("video", target_tiny(), cfg()).unwrap();
    g.start(
        Ticks27(0),
        &info(CodecId::Mpeg2Video, Rational::MPEG_90K, Vec::new()),
    );
    let mut log = Log::default();
    run_video(&mut g, &sent, &mut log);
    let causes: Vec<Cause> = log.events.iter().map(|e| e.cause).collect();
    assert_eq!(
        causes,
        vec![Cause::Ineligible, Cause::Eligible, Cause::Compliant],
        "{causes:?}"
    );
    let first: Vec<&str> = log.events[0]
        .reasons
        .iter()
        .map(|r| r.rule.id.as_str())
        .collect();
    assert_eq!(
        first,
        ["PT-FORMAT-SIZE", "PT-FORMAT-SCAN", "PT-FORMAT-RATE"]
    );
    assert_eq!(log.events[0].to, Mode::Ineligible);
    // the groups in the other format went to the decoder as they came, unjudged
    assert!(log.decoded >= wrong_aus);
    assert_eq!(g.status().stats.units_refused, 0);
    assert_eq!(g.mode(), Mode::Passing);
}
