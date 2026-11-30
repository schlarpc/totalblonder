//! The program's format class (SCTE 43 Table 3): an MPEG-2 stream passes at any raster the
//! cable table allows at the program's line count, scan and frame rate, with its own T-STD;
//! other rasters, and a raster's aspect ratios outside its row, are refused with the legal
//! set.
#![allow(clippy::unwrap_used, clippy::print_stdout, reason = "tests")]

mod common;

use common::*;
use tb_media::{CodecId, Rational};
use tb_passthrough::{Mode, SwitchPlan, VideoGate, VideoTarget};
use tb_timeline::Ticks27;

/// Runs groups through a gate of `target` (field period `field`) and ends the input.
pub fn run_fields(target: VideoTarget, gs: &[Vec<Au>], field: i64) -> (Log, Vec<Sent>) {
    let sent = produce_fields(gs, field, HZ / 10);
    let mut g = VideoGate::new("video", target, cfg()).unwrap();
    g.start(
        Ticks27(0),
        &info(CodecId::Mpeg2Video, Rational::MPEG_90K, Vec::new()),
    );
    let mut log = Log::default();
    run_video(&mut g, &sent, &mut log);
    let end = sent.last().unwrap().arrival + HZ / 100;
    g.end(Ticks27(end));
    log.drain(end, &mut g);
    (log, sent)
}

fn groups(seq: &Seq, n: u32) -> Vec<Vec<Au>> {
    (0..n)
        .map(|k| {
            m2v_group_fields(
                &GroupSpec {
                    seq: seq.clone(),
                    frames: 15,
                    cadence: Cadence::Video,
                    ..GroupSpec::default()
                },
                k * 15,
            )
        })
        .collect()
}

fn entered(log: &Log) -> bool {
    log.switches
        .iter()
        .any(|s| matches!(s.1, SwitchPlan::ToPassthrough { .. }))
}

/// Every released access unit is the input's, in order, from the entry on; the last has the
/// end of sequence appended.
fn bit_exact(log: &Log, sent: &[Sent]) {
    let first = &log.released[0].data;
    let start = sent.iter().position(|s| &s.data == first).unwrap();
    let n = log.released.len();
    for (k, a) in log.released.iter().enumerate() {
        let input = &sent[start + k].data;
        if k + 1 == n {
            assert_eq!(&a.data[..a.data.len() - 4], &input[..]);
            assert!(a.data.ends_with(&[0, 0, 1, 0xB7]));
        } else {
            assert_eq!(&a.data, input, "access unit {k}");
        }
    }
}

#[test]
fn a_720_wide_stream_passes_on_a_704_program_with_its_own_t_std() {
    for aspect in [2, 3] {
        let (log, sent) = run_fields(
            target_480i(),
            &groups(&seq_480i(720, aspect), 30),
            P2997 / 2,
        );
        assert!(entered(&log), "aspect {aspect}: {:?}", log.rules());
        bit_exact(&log, &sent);
        let p = log.released[0].reconfig.unwrap();
        // Main level: Rx = 1.2 x 15 Mbit/s; D = 112 x 16 384 bits at 8 Mbit/s
        assert_eq!(p.rx_bps, 18_000_000);
        assert_eq!(p.buffer_delay.0, 112 * 16_384 * 27 / 8);
        check_claims(&log, 8_000_000);
    }
}

#[test]
fn every_scte43_raster_of_480i_passes() {
    for w in [720, 704, 640, 544, 528, 352] {
        let (log, sent) = run_fields(target_480i(), &groups(&seq_480i(w, 2), 25), P2997 / 2);
        assert!(entered(&log), "{w}: {:?}", log.rules());
        bit_exact(&log, &sent);
    }
}

#[test]
fn other_rasters_are_refused_with_the_legal_set() {
    // a width the table does not have at 480 lines
    let (log, _) = run_fields(target_480i(), &groups(&seq_480i(480, 2), 6), P2997 / 2);
    assert!(!entered(&log));
    let r = log
        .events
        .iter()
        .flat_map(|e| e.reasons.iter())
        .find(|r| r.rule.id == "PT-FORMAT-SIZE")
        .unwrap();
    println!("{r}");
    assert_eq!(r.observed, "480×480");
    assert!(
        r.required.contains("720, 704, 640, 544, 528, 352") && r.required.contains("SCTE 43"),
        "{}",
        r.required
    );
    assert!(log.events.iter().any(|e| e.to == Mode::Ineligible));
    // A/53's table has 704 and 640 only
    let a53 = VideoTarget {
        m2v_profile: tb_m2v_verify::Profile::A53,
        ..target_480i()
    };
    let (log, _) = run_fields(a53, &groups(&seq_480i(720, 2), 6), P2997 / 2);
    let r = log
        .events
        .iter()
        .flat_map(|e| e.reasons.iter())
        .find(|r| r.rule.id == "PT-FORMAT-SIZE")
        .unwrap();
    assert!(r.required.contains("704, 640") && r.required.contains("A/53"));
}

#[test]
fn an_aspect_ratio_outside_the_row_is_refused_by_the_verifier() {
    // 544x480 is 4:3 only (SCTE 43 Table 3)
    let (log, _) = run_fields(target_480i(), &groups(&seq_480i(544, 3), 25), P2997 / 2);
    assert!(!entered(&log));
    assert!(
        log.rules().iter().any(|r| r == "BC-FORMAT"),
        "{:?}",
        log.rules()
    );
}

fn target_1080i() -> VideoTarget {
    VideoTarget {
        width: 1920,
        height: 1080,
        max_bps: 15_000_000,
        rx_bps: 96_000_000,
        ..target_480i()
    }
}

fn seq_1080i(w: u32, pli: u8) -> Seq {
    Seq {
        w,
        h: 1080,
        aspect: 3,
        frc: 4,
        bit_rate: 25_000, // 10 Mbit/s
        vbv: 305,         // D = 0.5 s
        pli,
        progressive: false,
    }
}

#[test]
fn fourteen_forty_passes_at_1080i_at_its_own_level() {
    let (log, sent) = run_fields(
        target_1080i(),
        &groups(&seq_1080i(1440, 0x46), 25),
        P2997 / 2,
    );
    assert!(entered(&log), "{:?}", log.rules());
    bit_exact(&log, &sent);
    // High-1440 level: Rx = 1.2 x 60 Mbit/s (the program's own encoder is at High level)
    assert_eq!(log.released[0].reconfig.unwrap().rx_bps, 72_000_000);
    // 1280x1080 is not a row of SCTE 43 Table 3
    let (log, _) = run_fields(
        target_1080i(),
        &groups(&seq_1080i(1280, 0x46), 6),
        P2997 / 2,
    );
    assert!(!entered(&log));
    let r = log
        .events
        .iter()
        .flat_map(|e| e.reasons.iter())
        .find(|r| r.rule.id == "PT-FORMAT-SIZE")
        .unwrap();
    assert!(r.required.contains("1920, 1440"), "{}", r.required);
}
