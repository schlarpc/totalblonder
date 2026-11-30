//! The events a person reads: one line per change of mode or of the reasons, not per group.
#![allow(clippy::unwrap_used, clippy::print_stdout, reason = "tests")]

mod common;

use common::*;
use tb_media::{CodecId, Rational};
use tb_passthrough::{Cause, Mode, ModeEvent, Reason, Rule, VideoGate};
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

/// AC-3 frames every 32 ms, the server holding the track off (`PT-SOURCE`) for its first
/// `blocked` frames.
fn audio_blocked_for(blocked: usize, n: usize) -> (tb_passthrough::AudioGate, Vec<ModeEvent>) {
    use tb_media::{Packet, StreamIndex};
    let frames = ac3_frames(16);
    let t = tb_passthrough::AudioTarget {
        codec: tb_passthrough::AudioCodec::Ac3,
        max_bps: 192_000,
        layout: tb_passthrough::Layout::Stereo,
        dialnorm: tb_passthrough::DialnormPolicy::Exactly(24),
        service: tb_ac3::broadcast::ServiceType::DigitalTelevision,
        origin: Ticks27(0),
        lead: Ticks27::from_ms(40),
        described: tb_passthrough::Described {
            rate: tb_passthrough::DescribedRate::AtMost(448_000),
            bsmod: 0,
            channels: tb_passthrough::DescribedChannels::AtMost(6),
        },
    };
    let mut g = tb_passthrough::AudioGate::new("audio.1", t, cfg()).unwrap();
    g.start(
        Ticks27(0),
        &info(CodecId::Ac3, Rational::MILLIS, Vec::new()),
    );
    let mut log = ALog::default();
    for k in 0..n {
        let pts = k as i64 * 32;
        let now = Ticks27(pts * 27_000 + HZ / 10);
        let r = (k < blocked).then(|| {
            Reason::gate(
                Rule::SourceNotLive,
                "the live input is not on air yet",
                "the live input on air",
            )
        });
        g.set_block(now, r);
        let p = Packet {
            stream: StreamIndex(1),
            pts: Some(pts),
            dts: Some(pts),
            duration: None,
            keyframe: true,
            data: frames[k % frames.len()].clone(),
        };
        g.push(now, &p, now, false);
        log.drain(&mut g);
    }
    (g, log.events)
}

/// A track waiting at startup for its input to go on air is not news: no line says so, and
/// no later line carries it. Held off when it would pass, it says so once.
#[test]
fn waiting_for_the_input_at_startup_is_not_news() {
    let (g, events) = audio_blocked_for(100, 500);
    assert_eq!(g.mode(), Mode::Passing);
    let causes: Vec<Cause> = events.iter().map(|e| e.cause).collect();
    assert_eq!(causes, vec![Cause::Compliant], "{events:?}");
    // the status shows it while it lasts
    let (g, events) = audio_blocked_for(450, 300);
    assert!(events.is_empty(), "{events:?}");
    assert!(g.status().reasons.iter().any(|r| r.rule.id == "PT-SOURCE"));
    // still held off once the track is compliant for the hysteresis (312 frames): one line
    let (g, events) = audio_blocked_for(450, 800);
    assert_eq!(g.mode(), Mode::Passing);
    let causes: Vec<Cause> = events.iter().map(|e| e.cause).collect();
    assert_eq!(causes, vec![Cause::Blocked, Cause::Compliant], "{events:?}");
    assert_eq!(events[0].reasons.len(), 1);
    assert_eq!(events[0].reasons[0].rule.id, "PT-SOURCE");
}
