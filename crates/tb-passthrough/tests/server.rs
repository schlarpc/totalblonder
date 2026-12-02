//! What the server needs of a gate beyond verification: a block of its own (the program's
//! source is not live, a switch it could not carry out), a re-anchor when the program's
//! timeline moves, a waiting reason said once, the coded vbv_delay policy, and the PMT
//! descriptor of an audio track.
#![allow(clippy::unwrap_used, clippy::print_stdout, reason = "tests")]

mod common;

use common::*;
use tb_media::{CodecId, Packet, Rational, StreamIndex};
use tb_passthrough::{
    AudioCodec, AudioGate, AudioOutput, AudioSwitch, AudioTarget, Cause, Described,
    DescribedChannels, DescribedRate, DialnormPolicy, Layout, Mode, Reason, Rule, SwitchPlan,
    VbvDelay, VideoGate, VideoTarget,
};
use tb_timeline::Ticks27;

fn gate(t: VideoTarget) -> VideoGate {
    let mut g = VideoGate::new("video", t, cfg()).unwrap();
    g.start(
        Ticks27(0),
        &info(CodecId::Mpeg2Video, Rational::MPEG_90K, Vec::new()),
    );
    g
}

fn packet(s: &Sent) -> Packet {
    Packet {
        stream: StreamIndex(1),
        pts: Some(s.pts),
        dts: Some(s.dts),
        duration: None,
        keyframe: false,
        data: s.data.clone(),
    }
}

/// Feeds `sent`, calling `at(index, now, gate)` before each access unit.
fn drive(
    g: &mut VideoGate,
    sent: &[Sent],
    log: &mut Log,
    mut at: impl FnMut(usize, i64, &mut VideoGate),
) {
    let mut now = sent.first().map_or(0, |s| s.arrival);
    for (i, s) in sent.iter().enumerate() {
        while now + 270_000 < s.arrival {
            now += 270_000;
            g.tick(Ticks27(now));
            log.drain(now, g);
        }
        now = now.max(s.arrival);
        at(i, now, g);
        log.drain(now, g);
        g.push(Ticks27(now), &packet(s), Ticks27(s.arrival), s.loss);
        log.drain(now, g);
    }
}

fn plain(n: usize) -> Vec<Vec<(Vec<u8>, u16, u8)>> {
    (0..n)
        .map(|k| m2v_group(&GroupSpec::default(), (k * 30) as u32))
        .collect()
}

#[test]
fn a_block_ends_passthrough_after_what_was_released_and_is_said_once() {
    let gs = plain(80);
    let sent = produce_m2v(&gs, P5994, 0.0, HZ / 10);
    let first = |k: usize| sent.iter().position(|s| s.data == gs[k][0].0).unwrap();
    let (on, off) = (first(40), first(55));
    let mut g = gate(target_720p());
    let mut log = Log::default();
    drive(&mut g, &sent, &mut log, |i, now, g| {
        if (on..off).contains(&i) {
            let r = Reason::gate(Rule::SourceNotLive, "standby on air", "live on air");
            g.set_block(Ticks27(now), Some(r));
        } else if i == off {
            g.set_block(Ticks27(now), None);
        }
    });
    // in, out at the block (the tail ends the stream), in again after it
    let kinds: Vec<bool> = log
        .switches
        .iter()
        .map(|s| matches!(s.1, SwitchPlan::ToPassthrough { .. }))
        .collect();
    assert_eq!(kinds, vec![true, false, true], "{:?}", log.switches);
    let blocked: Vec<_> = log
        .events
        .iter()
        .filter(|e| e.reasons.iter().any(|r| r.rule.id == "PT-SOURCE"))
        .collect();
    assert_eq!(blocked.len(), 1, "said once while it lasts");
    assert_eq!(blocked[0].cause, Cause::Blocked);
    assert_eq!(blocked[0].to, Mode::Transcoding);
    // the hysteresis kept counting: in again at the first closed group after the block
    let back = log.switches[2].0;
    assert!(
        back - sent[off].arrival < HZ,
        "{}",
        back - sent[off].arrival
    );
    assert!(log.released.iter().any(|a| a.ends_stream));
    check_claims(&log, 10_000_000);
}

#[test]
fn a_reanchor_leaves_and_passes_again_after_the_short_resume() {
    let gs = plain(80);
    let sent = produce_m2v(&gs, P5994, 0.0, HZ / 10);
    let at = sent.iter().position(|s| s.data == gs[40][0].0).unwrap();
    let mut g = gate(target_720p());
    let mut log = Log::default();
    drive(&mut g, &sent, &mut log, |i, now, g| {
        if i == at {
            let r = Reason::gate(Rule::Reanchor, "the map moved by 16.7 ms", "one map");
            g.reanchor(Ticks27(now), r);
        }
    });
    let ins: Vec<i64> = log
        .switches
        .iter()
        .filter(|s| matches!(s.1, SwitchPlan::ToPassthrough { .. }))
        .map(|s| s.0)
        .collect();
    assert_eq!(ins.len(), 2, "{:?}", log.switches);
    // the resume after a slip (3 s of compliant stream), not the hysteresis (10 s)
    let back = ins[1] - sent[at].arrival;
    assert!((2 * HZ..6 * HZ).contains(&back), "{back}");
    assert!(log.events.iter().any(|e| e.cause == Cause::Slip));
}

fn coded_vbv(n: usize) -> Vec<Vec<(Vec<u8>, u16, u8)>> {
    let spec = GroupSpec {
        vbv_delay: 20_000,
        ..GroupSpec::default()
    };
    (0..n).map(|k| m2v_group(&spec, (k * 30) as u32)).collect()
}

#[test]
fn coded_vbv_delay_is_checked_and_accepted_unless_strict() {
    let gs = coded_vbv(40);
    let sent = produce_m2v(&gs, P5994, 0.0, HZ / 10);
    let strict = VideoTarget {
        h264_widths: Vec::new(),
        display_aspect: None,
        m2v_vbv_delay: VbvDelay::Strict,
        ..target_720p()
    };
    let mut g = gate(strict);
    let mut log = Log::default();
    run_video(&mut g, &sent, &mut log);
    assert!(log.switches.is_empty());
    assert!(log.rules().iter().any(|r| r == "PT-M2V-VBV-STRICT"));
    // said when the stream became eligible and when the reason first came: not every group
    assert!(log.events.len() <= 3, "{}", log.events.len());

    // the default: consistent values pass, bytes and all
    let mut g = gate(target_720p());
    let mut log = Log::default();
    run_video(&mut g, &sent, &mut log);
    assert_eq!(g.mode(), Mode::Passing, "{:?}", log.rules());
    let first = log.released.first().unwrap();
    let k = gs.iter().position(|g| g[0].0 == first.data).unwrap();
    for (a, b) in log.released.iter().zip(gs[k..].iter().flatten()) {
        assert_eq!(a.data, b.0);
    }
    check_claims(&log, 10_000_000);
}

#[test]
fn coded_vbv_delay_that_disagrees_with_the_picture_sizes_is_refused() {
    // a constant vbv_delay says every picture's bits enter in one frame period: pictures of
    // 60 kB in a 1/60 s period need 29 Mbit/s, above the sequence's 8 Mbit/s
    let spec = GroupSpec {
        vbv_delay: 20_000,
        padding: 60_000,
        ..GroupSpec::default()
    };
    let gs: Vec<_> = (0..20).map(|k| m2v_group(&spec, k * 30)).collect();
    let sent = produce_m2v(&gs, P5994, 0.0, HZ / 10);
    let mut g = gate(target_720p());
    let mut log = Log::default();
    run_video(&mut g, &sent, &mut log);
    assert!(log.switches.is_empty());
    let r = g
        .status()
        .reasons
        .into_iter()
        .chain(log.events.iter().flat_map(|e| e.reasons.clone()))
        .find(|r| r.rule.id == "PT-M2V-VBV-DELAY")
        .unwrap();
    assert!(
        r.observed.contains("above bit_rate 8000000"),
        "{}",
        r.observed
    );
}

fn target(described: Described) -> AudioTarget {
    AudioTarget {
        codec: AudioCodec::Ac3,
        max_bps: 448_000,
        layout: Layout::Auto,
        dialnorm: DialnormPolicy::Exactly(24),
        service: tb_ac3::broadcast::ServiceType::DigitalTelevision,
        origin: Ticks27(0),
        lead: Ticks27::from_ms(40),
        described,
    }
}

fn audio(t: AudioTarget, frames: usize) -> (AudioGate, Vec<String>, usize) {
    let fr = ac3_frames(8);
    let mut g = AudioGate::new("audio.1", t, cfg()).unwrap();
    let mut i = info(CodecId::Ac3, Rational::MPEG_90K, Vec::new());
    i.index = StreamIndex(2);
    g.start(Ticks27(0), &i);
    let mut rules = Vec::new();
    let mut released = 0;
    for k in 0..frames {
        let pts = k as i64 * 2880;
        let arrival = Ticks27(pts * 300 + HZ / 10);
        let p = Packet {
            stream: StreamIndex(2),
            pts: Some(pts),
            dts: Some(pts),
            duration: None,
            keyframe: true,
            data: fr[k % fr.len()].clone(),
        };
        g.push(arrival, &p, arrival, false);
        while let Some(o) = g.poll() {
            match o {
                AudioOutput::Event(e) => {
                    rules.extend(e.reasons.iter().map(|r| r.rule.id.clone()));
                }
                AudioOutput::Release(_) => released += 1,
                _ => {}
            }
        }
    }
    rules.sort();
    rules.dedup();
    (g, rules, released)
}

const OK: Described = Described {
    rate: DescribedRate::AtMost(192_000),
    bsmod: 0,
    channels: DescribedChannels::AtMost(6),
};

#[test]
fn an_audio_frame_the_descriptor_does_not_describe_is_not_passed() {
    // the test frames: AC-3 2/0 at 192 kbit/s, bsmod 0
    let (g, rules, released) = audio(target(OK), 500);
    assert_eq!(g.mode(), Mode::Passing, "{rules:?}");
    assert!(released > 100);
    for bad in [
        Described {
            rate: DescribedRate::Exactly(384_000),
            ..OK
        },
        Described { bsmod: 2, ..OK },
        Described {
            channels: DescribedChannels::Acmod(7),
            ..OK
        },
        Described {
            channels: DescribedChannels::AtMost(1),
            ..OK
        },
    ] {
        let (g, rules, released) = audio(target(bad), 500);
        assert_ne!(g.mode(), Mode::Passing);
        assert_eq!(released, 0);
        assert!(rules.iter().any(|r| r == "PT-A-DESCRIPTOR"), "{rules:?}");
    }
}

#[test]
fn an_audio_block_goes_back_to_the_encoder_at_the_next_frame() {
    let (mut g, _, _) = audio(target(OK), 500);
    assert_eq!(g.mode(), Mode::Passing);
    let now = Ticks27(500 * 864_000);
    g.set_block(
        now,
        Some(Reason::gate(Rule::SourceNotLive, "slate", "live")),
    );
    let mut out = Vec::new();
    while let Some(o) = g.poll() {
        out.push(o);
    }
    assert!(matches!(
        out[0],
        AudioOutput::Switch(AudioSwitch::ToEncoder { .. })
    ));
    assert_eq!(g.mode(), Mode::Transcoding);
    // said once
    g.set_block(
        now,
        Some(Reason::gate(Rule::SourceNotLive, "slate", "live")),
    );
    assert!(g.poll().is_none());
}
