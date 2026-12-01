//! Dialnorm verified by measurement (`tb_passthrough::loudness`), end to end through the audio
//! gate: AC-3 frames with a dialnorm, and the "decoded" sound at a known loudness given to the
//! gate 2.56 s after the frames, as the server's decoder hold gives it.
#![allow(clippy::unwrap_used, clippy::print_stdout, reason = "tests")]

mod common;

use common::*;
use tb_media::{CodecId, Packet, Rational, StreamIndex};
use tb_passthrough::{
    AudioCodec, AudioGate, AudioSwitch, AudioTarget, DialnormPolicy, FRAME_TICKS, InputMap, Layout,
    Mode, Verdict,
};
use tb_timeline::Ticks27;

fn target() -> AudioTarget {
    AudioTarget {
        codec: AudioCodec::Ac3,
        max_bps: 192_000,
        layout: Layout::Stereo,
        dialnorm: DialnormPolicy::default(),
        service: tb_ac3::broadcast::ServiceType::DigitalTelevision,
        origin: Ticks27(0),
        lead: Ticks27::from_ms(40),
        described: tb_passthrough::Described {
            rate: tb_passthrough::DescribedRate::AtMost(448_000),
            bsmod: 0,
            channels: tb_passthrough::DescribedChannels::AtMost(6),
        },
    }
}

/// A few AC-3 stereo frames with `dialnorm`.
fn frames_with(dialnorm: u8) -> Vec<Vec<u8>> {
    use tb_ac3::{AudioCodingMode, BitRate, ConfigBuilder, Dialnorm, Encoder};
    let mut b = ConfigBuilder::new(AudioCodingMode::STEREO, false, BitRate::Kbps192);
    b.dialnorm = Dialnorm::new(dialnorm).unwrap();
    let mut enc = Encoder::new(b.build().unwrap());
    (0..4)
        .map(|k| {
            let s: Vec<f32> = (0..1536)
                .map(|i| ((k * 1536 + i) as f32 * 0.05).sin() * 0.1)
                .collect();
            enc.encode_frame(&[&s, &s]).unwrap().to_vec()
        })
        .collect()
}

/// The decoded sound of frame `k`: a stereo 1 kHz sine whose BS.1770 loudness is `lkfs`
/// (EBU Tech 3341 case 1: a sine of peak `10^(L/20)` in both channels reads `L`), or
/// silence.
fn sound(k: usize, lkfs: Option<f64>) -> Vec<Vec<f32>> {
    let a = lkfs.map_or(0.0, |l| 10f64.powf(l / 20.0) as f32);
    let ch: Vec<f32> = (0..1536)
        .map(|i| {
            let n = (k * 1536 + i) as f32;
            a * (n * 2.0 * std::f32::consts::PI * 1000.0 / 48_000.0).sin()
        })
        .collect();
    vec![ch.clone(), ch]
}

/// How far behind its frame the decoded sound reaches the gate: 80 frames (2.56 s).
const LAG: usize = 80;

/// What happened in a run.
struct Run {
    gate: AudioGate,
    log: ALog,
    /// (frame, switch) in order.
    switches: Vec<(usize, AudioSwitch)>,
}

/// `secs` of a track whose frame `k` has dialnorm `d(k)` and sound of loudness `l(k)`.
fn run(secs: f64, d: impl Fn(usize) -> u8, l: impl Fn(usize) -> Option<f64>) -> Run {
    let mut by_dialnorm: Vec<(u8, Vec<Vec<u8>>)> = Vec::new();
    let mut g = AudioGate::new("audio.1", target(), cfg()).unwrap();
    g.set_map(Some(InputMap {
        input: 0,
        output: Ticks27(5 * HZ),
    }));
    g.start(
        Ticks27(0),
        &info(CodecId::Ac3, Rational::MILLIS, Vec::new()),
    );
    let mut log = ALog::default();
    let mut switches = Vec::new();
    let n = (secs * 1000.0 / 32.0) as usize;
    for k in 0..n {
        let dk = d(k);
        if !by_dialnorm.iter().any(|(x, _)| *x == dk) {
            by_dialnorm.push((dk, frames_with(dk)));
        }
        let fr = &by_dialnorm.iter().find(|(x, _)| *x == dk).unwrap().1;
        let pts = k as i64 * 32;
        let arrival = Ticks27(pts * 27_000 + HZ / 10);
        let p = Packet {
            stream: StreamIndex(1),
            pts: Some(pts),
            dts: Some(pts),
            duration: None,
            keyframe: true,
            data: fr[k % fr.len()].clone(),
        };
        if k >= LAG {
            let j = k - LAG;
            let s = sound(j, l(j));
            let r: Vec<&[f32]> = s.iter().map(Vec::as_slice).collect();
            g.measure(j as i64 * FRAME_TICKS, &r);
        }
        let before = log.switches.len();
        g.push(arrival, &p, arrival, false);
        log.drain(&mut g);
        for s in &log.switches[before..] {
            switches.push((k, *s));
        }
    }
    Run {
        gate: g,
        log,
        switches,
    }
}

fn rules(r: &Run) -> Vec<String> {
    r.log
        .events
        .iter()
        .flat_map(|e| e.reasons.iter().map(|x| x.rule.id.clone()))
        .collect()
}

/// The right dialnorm passes, once 3 minutes of it have been measured (and not before);
/// the status says the loudness measured and the dialnorm.
#[test]
fn the_right_dialnorm_passes_after_three_minutes_measured() {
    let r = run(260.0, |_| 24, |_| Some(-24.0));
    assert_eq!(r.gate.mode(), Mode::Passing);
    assert_eq!(r.switches.len(), 1, "{:?}", r.switches);
    let (k, AudioSwitch::ToPassthrough { .. }) = r.switches[0] else {
        panic!()
    };
    // 180 s of the sound measured, which reaches the gate 2.56 s after its frames
    let secs = k as f64 * 0.032;
    assert!((182.0..186.0).contains(&secs), "passed at {secs} s");
    let l = r.gate.status().loudness.unwrap();
    assert_eq!(l.dialnorm, 24);
    assert_eq!(l.verdict, Verdict::Agrees);
    assert!((l.lkfs.unwrap() + 24.0).abs() < 0.2, "{l:?}");
    // meanwhile it said once why it waits
    let waits = r
        .log
        .events
        .iter()
        .filter(|e| e.reasons.iter().any(|x| x.rule.id == "PT-A-LOUDNESS"))
        .count();
    assert_eq!(waits, 1);
}

/// Content 4 dB louder than its dialnorm says (−20 LKFS, dialnorm 24) is refused, never
/// passed, with the measured loudness, the dialnorm and the window in the reason.
#[test]
fn a_dialnorm_four_db_wrong_is_refused() {
    let r = run(420.0, |_| 24, |_| Some(-20.0));
    assert_eq!(r.gate.mode(), Mode::Transcoding);
    assert!(r.switches.is_empty(), "{:?}", r.switches);
    let ev = r
        .log
        .events
        .iter()
        .find(|e| e.cause == tb_passthrough::Cause::Refused)
        .unwrap();
    let why = ev
        .reasons
        .iter()
        .find(|x| x.rule.id == "PT-A-LOUDNESS")
        .unwrap();
    println!("{why}");
    assert!(why.observed.contains("-20.0 LKFS"), "{}", why.observed);
    assert!(why.observed.contains("180 s"), "{}", why.observed);
    assert!(why.required.contains("dialnorm 24"), "{}", why.required);
    assert!(why.required.contains("±2.0 dB"), "{}", why.required);
    // judged on fresh evidence after a refusal: refused again 3 minutes later, not at once
    assert_eq!(
        r.gate
            .status()
            .refusals
            .iter()
            .find(|x| x.0 == "PT-A-LOUDNESS")
            .unwrap()
            .1,
        2
    );
    // 2 dB is within the tolerance
    let r = run(260.0, |_| 24, |_| Some(-22.1));
    assert_eq!(r.gate.mode(), Mode::Passing);
}

/// A quiet scene (20 LU below the dialog, five minutes) and a minute of silence do not trip a
/// passing track: the gates leave them out.
#[test]
fn a_quiet_scene_and_silence_do_not_trip_it() {
    let s = |t: f64| (t * 1000.0 / 32.0) as usize;
    let (a, b, c) = (s(250.0), s(550.0), s(610.0));
    let r = run(
        700.0,
        |_| 24,
        |k| {
            if k < a {
                Some(-24.0)
            } else if k < b {
                Some(-44.0)
            } else if k < c {
                None
            } else {
                Some(-24.0)
            }
        },
    );
    assert_eq!(r.gate.mode(), Mode::Passing);
    assert_eq!(r.switches.len(), 1, "{:?}", r.switches);
    assert!(
        !r.gate
            .status()
            .refusals
            .iter()
            .any(|x| x.0 == "PT-A-LOUDNESS"),
        "{:?}",
        rules(&r)
    );
    assert_eq!(r.gate.status().loudness.unwrap().verdict, Verdict::Agrees);
}

/// A change of dialnorm is new content: the track leaves at the frame where it changes and
/// passes again once the new content has been measured for 3 minutes.
#[test]
fn a_dialnorm_change_is_measured_anew() {
    let at = 250 * 1000 / 32;
    let r = run(
        460.0,
        |k| if k < at { 24 } else { 20 },
        |k| Some(if k < at { -24.0 } else { -20.0 }),
    );
    assert_eq!(r.gate.mode(), Mode::Passing);
    assert_eq!(r.switches.len(), 3, "{:?}", r.switches);
    let (out, AudioSwitch::ToEncoder { .. }) = r.switches[1] else {
        panic!("{:?}", r.switches)
    };
    assert_eq!(out, at, "out at the change");
    let (back, AudioSwitch::ToPassthrough { .. }) = r.switches[2] else {
        panic!()
    };
    let secs = (back - at) as f64 * 0.032;
    assert!((182.0..186.0).contains(&secs), "back after {secs} s");
    let ev = r
        .log
        .events
        .iter()
        .find(|e| e.from == Mode::Passing)
        .unwrap();
    assert!(
        ev.reasons[0]
            .observed
            .contains("dialnorm changed from 24 to 20"),
        "{}",
        ev.reasons[0]
    );
    let l = r.gate.status().loudness.unwrap();
    assert_eq!((l.dialnorm, l.verdict), (20, Verdict::Agrees));
}

/// Content that becomes 5 dB louder than its unchanged dialnorm says (a program delivered hot
/// under a fixed dialnorm) is found while passing, within the window, and leaves.
#[test]
fn a_passing_track_leaves_when_its_content_disagrees() {
    let at = 250 * 1000 / 32;
    let r = run(700.0, |_| 24, |k| Some(if k < at { -24.0 } else { -19.0 }));
    assert_eq!(r.switches.len(), 2, "{:?}", r.switches);
    let (out, AudioSwitch::ToEncoder { .. }) = r.switches[1] else {
        panic!()
    };
    // the window holds the 250 s before and what came since: 2 dB is passed after 93 s of
    // content 5 dB louder (250 + 3.16 t > 1.585 (250 + t)), plus the decoder's lag and up to
    // a second of measure
    let secs = (out - at) as f64 * 0.032;
    assert!((92.0..100.0).contains(&secs), "left after {secs} s");
    let ev = r
        .log
        .events
        .iter()
        .find(|e| e.from == Mode::Passing)
        .unwrap();
    let why = &ev.reasons[0];
    println!("{why}");
    assert_eq!(why.rule.id, "PT-A-LOUDNESS");
    assert!(why.observed.contains("LKFS"), "{}", why.observed);
}
