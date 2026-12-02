//! The program's format class (SCTE 43 Table 3): an MPEG-2 stream passes at any raster the
//! cable table allows at the program's line count, scan and frame rate, with its own T-STD;
//! other rasters, and a raster's aspect ratios outside its row, are refused with the legal
//! set.
#![allow(clippy::unwrap_used, clippy::print_stdout, reason = "tests")]

mod common;

use common::*;
use tb_passthrough::{Mode, VideoTarget};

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
        h264_widths: Vec::new(),
        display_aspect: None,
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

/// SPEC §9.4.3: a program whose 480-line frames have a fixed display aspect passes only a
/// stream that signals that aspect (so a passthrough switch does not change the frame's
/// shape); a program that follows its input's aspect passes either.
#[test]
fn a_fixed_display_aspect_passes_only_that_aspect() {
    use tb_passthrough::DisplayAspect::{FourByThree, SixteenByNine};
    for (pin, code, pass) in [
        (Some(FourByThree), 2, true),
        (Some(FourByThree), 3, false),
        (Some(SixteenByNine), 3, true),
        (Some(SixteenByNine), 2, false),
        (None, 2, true),
        (None, 3, true),
    ] {
        let t = VideoTarget {
            display_aspect: pin,
            ..target_480i()
        };
        let (log, sent) = run_fields(t, &groups(&seq_480i(720, code), 25), P2997 / 2);
        assert_eq!(entered(&log), pass, "{pin:?} {code}: {:?}", log.rules());
        if pass {
            bit_exact(&log, &sent);
            continue;
        }
        let r = log
            .events
            .iter()
            .flat_map(|e| e.reasons.iter())
            .find(|r| r.rule.id == "PT-FORMAT-ASPECT")
            .unwrap();
        println!("{r}");
        let (seen, want) = if code == 3 {
            ("16:9", "4:3")
        } else {
            ("4:3", "16:9")
        };
        assert_eq!((r.observed.as_str(), r.required.as_str()), (seen, want));
        assert!(log.events.iter().any(|e| e.to == Mode::Ineligible));
    }
    // what each codec's headers say
    use tb_passthrough::DisplayAspect as A;
    assert_eq!(A::of_mpeg2(640, 480, 1), Some(FourByThree));
    assert_eq!(A::of_mpeg2(720, 480, 0), None);
    // SCTE 128-1 Table 9A: 10:11 is 4:3 and 40:33 is 16:9 at 720 and 704
    for w in [720, 704] {
        assert_eq!(A::of_h264(w, 480, 3, None), Some(FourByThree));
        assert_eq!(A::of_h264(w, 480, 5, None), Some(SixteenByNine));
    }
    assert_eq!(A::of_h264(640, 480, 1, None), Some(FourByThree));
    assert_eq!(A::of_h264(544, 480, 5, None), Some(FourByThree));
    assert_eq!(
        A::of_h264(720, 480, 255, Some((32, 27))),
        Some(SixteenByNine)
    );
    assert_eq!(A::of_h264(720, 480, 255, Some((0, 1))), None);
    assert_eq!(A::of_h264(720, 480, 0, None), None);
}

fn target_1080i() -> VideoTarget {
    VideoTarget {
        h264_widths: Vec::new(),
        display_aspect: None,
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
