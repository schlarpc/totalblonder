//! What DVD-sourced MPEG-2 has, written with the test writer at 720×480 interlaced 29.97: 3:2
//! soft telecine (repeat_first_field and top_field_first on progressive frames) mixed with
//! video in one sequence, open groups with leading B pictures, broken_link, sequence ends
//! between groups, and caption user data in DVD ('CC') and SCTE 20 form. What the standards
//! allow passes bit for bit on the program's grid by field counts; the rest is refused with
//! its rule.
#![allow(clippy::unwrap_used, clippy::print_stdout, reason = "tests")]

mod common;

use common::*;
use tb_passthrough::{GateConfig, SwitchPlan};
use tb_timeline::Ticks27;

const FIELD: i64 = P2997 / 2;

fn spec(cadence: Cadence, frames: u16) -> GroupSpec {
    GroupSpec {
        seq: seq_480i(720, 2),
        frames,
        cadence,
        ..GroupSpec::default()
    }
}

/// Groups of film (12 frames, 30 fields) and video (15 frames) in turns of `turn` groups.
fn mixed(n: u32, turn: u32, f: impl Fn(u32, &mut GroupSpec)) -> Vec<Vec<Au>> {
    (0..n)
        .map(|k| {
            let mut s = if (k / turn).is_multiple_of(2) {
                spec(Cadence::Film { phase: 0 }, 12)
            } else {
                spec(Cadence::Video, 15)
            };
            f(k, &mut s);
            m2v_group_fields(&s, k * 15)
        })
        .collect()
}

/// The released pictures follow each other by their own fields: in display order each starts
/// when the one before it has shown its two or three fields; every one on the field grid.
fn timed_by_fields(log: &Log, gs: &[Vec<Au>]) {
    let all: Vec<&Au> = gs.iter().flatten().collect();
    // runs: from each access unit with mux parameters to the next
    let mut runs: Vec<Vec<(i64, i64)>> = Vec::new();
    for a in &log.released {
        if a.reconfig.is_some() {
            runs.push(Vec::new());
        }
        let body_len = a.data.len();
        let au = all
            .iter()
            .find(|x| x.0 == a.data || (body_len >= 4 && x.0 == a.data[..body_len - 4]))
            .unwrap();
        runs.last_mut().unwrap().push((a.pts.0, au.3));
        assert_eq!(a.pts.0 % FIELD, 0);
        assert!(a.pts.0 >= a.dts.0);
    }
    let mut checked = 0;
    for mut r in runs {
        r.sort_unstable();
        for w in r.windows(2) {
            assert_eq!(w[1].0 - w[0].0, w[0].1 * FIELD, "at {}", w[0].0);
            checked += 1;
        }
    }
    assert!(checked > 100, "{checked}");
}

#[test]
fn film_and_video_in_one_sequence_pass_timed_by_their_fields() {
    let gs = mixed(60, 8, |_, _| {});
    let three = gs.iter().flatten().filter(|a| a.3 == 3).count();
    assert!(three > 100);
    let (log, sent) = run_fields(target_480i(), &gs, FIELD);
    assert!(entered(&log), "{:?}", log.rules());
    assert_eq!(log.rules(), ["PT-INPUT-ENDED"]);
    bit_exact(&log, &sent);
    timed_by_fields(&log, &gs);
}

#[test]
fn open_groups_with_leading_b_pictures_pass_inside_a_run() {
    // closed only every 20th group; broken_link on one open group inside the run
    let gs = mixed(60, 8, |k, s| {
        s.leading = true;
        s.closed = k % 20 == 0;
        s.broken_link = k == 33;
        if matches!(s.cadence, Cadence::Film { .. }) {
            // the leading B pictures are the pattern's first two frames
            s.cadence = Cadence::Film { phase: 0 };
        }
    });
    let (log, sent) = run_fields(target_480i(), &gs, FIELD);
    let ins: Vec<_> = log
        .switches
        .iter()
        .filter(|s| matches!(s.1, SwitchPlan::ToPassthrough { .. }))
        .collect();
    assert_eq!(ins.len(), 1, "{:?}", log.rules());
    // entered at a closed group (40: the first after 10 s of compliance from group 0)
    let entry = gs
        .iter()
        .position(|g| g[0].0 == log.released[0].data)
        .unwrap();
    assert_eq!(entry % 20, 0);
    // waited for it with the reason said
    assert!(log.rules().iter().any(|r| r == "PT-ENTRY-OPEN"));
    bit_exact(&log, &sent);
    timed_by_fields(&log, &gs);
}

#[test]
fn sequence_ends_between_groups_pass_through() {
    // every fifth group ends its sequence; the next starts the same sequence again
    let gs = mixed(60, 10, |k, s| s.seq_end = k % 5 == 4);
    let (log, sent) = run_fields(target_480i(), &gs, FIELD);
    assert!(entered(&log), "{:?}", log.rules());
    assert_eq!(log.rules(), ["PT-INPUT-ENDED"]);
    bit_exact(&log, &sent);
    // the input's own ends went out, and the last access unit has exactly one
    let ends = log
        .released
        .iter()
        .filter(|a| a.data.ends_with(&[0, 0, 1, 0xB7]))
        .count();
    assert!(ends >= 6, "{ends}");
    let last = &log.released.last().unwrap().data;
    assert!(!last[..last.len() - 4].ends_with(&[0, 0, 1, 0xB7]));
    timed_by_fields(&log, &gs);
}

#[test]
fn a_new_sequence_that_breaks_the_field_parity_ends_the_run() {
    // video ends on a bottom field; after the sequence end at group 29 a film sequence starts
    // with a bottom field (pattern frame 1)
    let gs: Vec<Vec<Au>> = (0..50)
        .map(|k| {
            let mut s = spec(Cadence::Video, 15);
            if k == 29 {
                s.seq_end = true;
            }
            if k == 30 {
                s = spec(Cadence::Film { phase: 1 }, 12);
            }
            m2v_group_fields(&s, k * 15)
        })
        .collect();
    let (log, _) = run_fields(target_480i(), &gs, FIELD);
    let r = log
        .events
        .iter()
        .flat_map(|e| e.reasons.iter())
        .find(|r| r.rule.id == "PT-SEQUENCE-END")
        .unwrap();
    println!("{r}");
    assert!(
        r.observed.contains("bottom after a bottom"),
        "{}",
        r.observed
    );
    // the run ended with group 29, which ends with the input's own sequence end
    let end = log.released.iter().position(|a| a.ends_stream).unwrap();
    let tail = &log.released[end].data;
    assert_eq!(tail, &gs[29].last().unwrap().0);
}

#[test]
fn zero_stuffing_after_the_input_s_sequence_end_gets_no_second_one() {
    // group 36 ends its sequence and has zero stuffing after the end; group 37 is refused,
    // so passthrough ends with group 36's last access unit as it came
    let mut gs = mixed(40, 10, |k, s| {
        s.seq_end = k == 36;
        s.corrupt = k == 37;
    });
    gs[36].last_mut().unwrap().0.extend([0, 0]);
    let (log, _) = run_fields(target_480i(), &gs, FIELD);
    assert!(entered(&log));
    assert!(log.rules().iter().any(|r| r == "SLICE-GAP"));
    let end = log.released.iter().position(|a| a.ends_stream).unwrap();
    assert_eq!(log.released[end].data, gs[36].last().unwrap().0);
}

/// MPEG_cc_data() with `n` constructs of DTVCC padding (A/53-4 Table 6.10; CTA-708-E §4.3).
fn a53_cc(n: u8) -> Vec<u8> {
    let mut v = b"GA94".to_vec();
    v.extend([0x03, 0xC0 | n, 0xFF]);
    for _ in 0..n {
        v.extend([0xFA, 0x00, 0x00]);
    }
    v.push(0xFF);
    v
}

/// DVD-Video caption user data after a GOP header: 'CC', 0x01, 0xF8, then pairs.
fn dvd_cc() -> Vec<u8> {
    let mut v = b"CC".to_vec();
    v.extend([0x01, 0xF8, 0x8F]);
    for _ in 0..15 {
        v.extend([0xFF, 0x80, 0x80, 0xFE, 0x80, 0x80]);
    }
    v
}

fn video_with(f: impl Fn(&mut GroupSpec)) -> Vec<Vec<Au>> {
    (0..30)
        .map(|k| {
            let mut s = spec(Cadence::Video, 15);
            f(&mut s);
            m2v_group_fields(&s, k * 15)
        })
        .collect()
}

#[test]
fn captions_only_in_dvd_or_scte20_form_are_not_passed() {
    let dvd = video_with(|s| s.gop_user_data = vec![dvd_cc()]);
    let (log, _) = run_fields(target_480i(), &dvd, FIELD);
    assert!(!entered(&log));
    let r = log
        .events
        .iter()
        .flat_map(|e| e.reasons.iter())
        .find(|r| r.rule.id == "PT-CAPTIONS-FORM")
        .unwrap();
    println!("{r}");
    assert!(r.observed.contains("DVD"));
    let scte20 = video_with(|s| s.pic_user_data = vec![vec![0x03, 0x81, 0x00, 0x00, 0x80]]);
    let (log, _) = run_fields(target_480i(), &scte20, FIELD);
    assert!(!entered(&log));
    assert!(log.rules().iter().any(|r| r == "PT-CAPTIONS-FORM"));
    // with A/53 captions as well, they pass
    let both = video_with(|s| {
        s.gop_user_data = vec![dvd_cc()];
        s.pic_user_data = vec![a53_cc(20)];
    });
    let (log, sent) = run_fields(target_480i(), &both, FIELD);
    assert!(entered(&log), "{:?}", log.rules());
    bit_exact(&log, &sent);
    // unknown user data is the receivers' to skip (A/53-4 §6.2.2): it passes
    let other = video_with(|s| s.gop_user_data = vec![b"tbtest".to_vec()]);
    let (log, _) = run_fields(target_480i(), &other, FIELD);
    assert!(entered(&log), "{:?}", log.rules());
}

#[test]
fn eighteen_picture_film_groups_fit_the_group_limit() {
    // DVD-Video's longest NTSC group: 18 pictures, 45 fields of 3:2 film (0.75 s)
    let gs: Vec<Vec<Au>> = (0..30)
        .map(|k| {
            let s = spec(
                Cadence::Film {
                    phase: (k * 18) % 4,
                },
                18,
            );
            m2v_group_fields(&s, k * 18)
        })
        .collect();
    let quick = GateConfig {
        hysteresis: Ticks27::from_secs(3),
        ..cfg()
    };
    let (log, sent) = run_fields_with(target_480i(), quick, &gs, FIELD);
    assert!(entered(&log), "{:?}", log.rules());
    bit_exact(&log, &sent);
    timed_by_fields(&log, &gs);
}

// ------------------------------------------------------------------ real encoders' streams

fn dvd_like() -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dvd_like.m2v");
    std::fs::read(p).unwrap()
}

fn quick() -> GateConfig {
    GateConfig {
        hysteresis: Ticks27::from_secs(1),
        ..cfg()
    }
}

/// `fixtures/dvd_like.sh`: mpeg2enc's 3:2 soft telecine and ffmpeg's interlaced video, open
/// groups, a sequence header per group, four sequences. After the hysteresis the gate enters
/// at the first closed group (the video sequence's start) and passes everything after it bit
/// for bit, through two sequence ends and two cadence changes, each picture starting when the
/// one before has shown its fields.
#[test]
fn mpeg2enc_film_and_ffmpeg_video_pass_bit_for_bit() {
    let gs = split_m2v(&dvd_like());
    assert_eq!(gs.iter().map(Vec::len).sum::<usize>(), 300);
    assert!(gs.iter().flatten().filter(|a| a.3 == 3).count() >= 60);
    let (log, sent) = run_fields_with(target_480i(), quick(), &gs, FIELD);
    println!("{:?}", log.rules());
    assert!(entered(&log), "{:?}", log.rules());
    assert!(
        log.rules()
            .iter()
            .all(|r| r == "PT-INPUT-ENDED" || r == "PT-ENTRY-OPEN"),
        "{:?}",
        log.rules()
    );
    bit_exact(&log, &sent);
    // entered at the start of the video sequence (group 4: a has four groups)
    assert_eq!(log.released[0].data, gs[4][0].0);
    // from there to the last complete group
    let last_group: usize = gs[4..gs.len() - 1].iter().map(Vec::len).sum();
    assert_eq!(log.released.len(), last_group);
    // two sequence ends inside the run
    let ends = log.released[..log.released.len() - 1]
        .iter()
        .filter(|a| a.data.ends_with(&[0, 0, 1, 0xB7]))
        .count();
    assert_eq!(ends, 2);
    timed_by_fields(&log, &gs);
}

/// The same stream as a DVD authoring tool writes it, video_format 2 (NTSC) in the sequence
/// display extension: SCTE 43 Table 5 allows 0 only, so it is refused, saying so.
#[test]
fn a_dvd_video_format_is_refused_by_scte43() {
    let mut es = dvd_like();
    for i in 0..es.len() - 4 {
        if es[i..i + 5] == [0, 0, 1, 0xB5, 0x21] {
            es[i + 4] = 0x25;
        }
    }
    let gs = split_m2v(&es);
    let (log, _) = run_fields_with(target_480i(), quick(), &gs, FIELD);
    assert!(
        log.rules().iter().any(|r| r == "BC-VIDEO-FORMAT"),
        "{:?}",
        log.rules()
    );
    // every film sequence is refused; a run starts again at each video sequence, whose only
    // closed group is its first, so nothing is passed
    assert!(!entered(&log));
}
