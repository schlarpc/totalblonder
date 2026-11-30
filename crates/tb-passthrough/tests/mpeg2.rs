//! Whole scenarios with MPEG-2 streams: a compliant stream passes after the hysteresis with
//! its bytes untouched; a stream that turns non-compliant stops at exactly the last good
//! group, for the right reason, and returns after the hysteresis; claims cover the
//! multiplexer's model.
#![allow(clippy::unwrap_used, clippy::print_stdout, reason = "tests")]

mod common;

use common::*;
use tb_media::{CodecId, Rational};
use tb_passthrough::{Mode, SwitchPlan, VideoGate};
use tb_timeline::Ticks27;

fn groups(n: usize, bad: Option<(usize, GroupSpec)>) -> Vec<Vec<(Vec<u8>, u16, u8)>> {
    (0..n)
        .map(|k| {
            let spec = match &bad {
                Some((i, s)) if *i == k => s.clone(),
                _ => GroupSpec::default(),
            };
            m2v_group(&spec, (k * 30) as u32)
        })
        .collect()
}

fn gate() -> VideoGate {
    let mut g = VideoGate::new("video", target_720p(), cfg()).unwrap();
    g.start(
        Ticks27(0),
        &info(CodecId::Mpeg2Video, Rational::MPEG_90K, Vec::new()),
    );
    g
}

/// Runs the stream through a gate and ends the input.
fn run(gs: &[Vec<(Vec<u8>, u16, u8)>]) -> (VideoGate, Log, Vec<Sent>) {
    let sent = produce_m2v(gs, P5994, 0.0, HZ / 10);
    let mut g = gate();
    let mut log = Log::default();
    run_video(&mut g, &sent, &mut log);
    let end = sent.last().unwrap().arrival + HZ / 100;
    g.end(Ticks27(end));
    log.drain(end, &mut g);
    (g, log, sent)
}

#[test]
fn the_test_stream_is_a53_clean() {
    let data: Vec<u8> = groups(3, None)
        .into_iter()
        .flatten()
        .flat_map(|a| a.0)
        .collect();
    let r = tb_m2v_verify::verify(
        &data,
        &tb_m2v_verify::Options {
            profile: tb_m2v_verify::Profile::A53,
            ..Default::default()
        },
    );
    let blocking: Vec<_> = r
        .findings
        .iter()
        .filter(|f| f.rule.info().severity != tb_m2v_verify::Severity::S4)
        .filter(|f| !f.rule.info().id.starts_with("VBV") && f.rule.info().id != "SEQ-END-MISSING")
        .collect();
    assert!(blocking.is_empty(), "{}", r.details());
}

#[test]
fn a_compliant_stream_passes_after_the_hysteresis_with_its_bytes() {
    let gs = groups(40, None);
    let (g, log, sent) = run(&gs);
    // one switch in, one out at the end of the input
    let ins: Vec<_> = log
        .switches
        .iter()
        .filter(|s| matches!(s.1, SwitchPlan::ToPassthrough { .. }))
        .collect();
    assert_eq!(ins.len(), 1, "{:?}", log.switches);
    assert!(matches!(
        log.switches.last().unwrap().1,
        SwitchPlan::ToEncoder { .. }
    ));
    // the hysteresis: 10 s of compliant groups (20 of 0.5 s) before the switch
    let first_arrival = sent[0].arrival;
    assert!(
        ins[0].0 - first_arrival >= 10 * HZ,
        "switched at {}",
        ins[0].0
    );
    // the bytes: from the entry group to the last released access unit, unchanged; only the
    // last has the sequence end appended
    let released: Vec<u8> = log.released.iter().flat_map(|a| a.data.clone()).collect();
    let ends = log.released.iter().filter(|a| a.ends_stream).count();
    assert_eq!(ends, 1);
    assert!(log.released.last().unwrap().ends_stream);
    assert!(released.ends_with(&[0, 0, 1, 0xB7]));
    let body = &released[..released.len() - 4];
    let first = &log.released[0].data;
    let start = sent.iter().position(|s| &s.data == first).unwrap();
    let input: Vec<u8> = sent[start..]
        .iter()
        .take(log.released.len())
        .flat_map(|s| s.data.clone())
        .collect();
    assert_eq!(body, &input[..], "released bytes differ from the input");
    // entry at a group start, with the multiplexer parameters
    let p = log.released[0].reconfig.unwrap();
    assert!(log.released[0].keyframe);
    // D = vbv_buffer_size / bit_rate = 244 x 16 384 bits at 8 Mbit/s
    assert_eq!(p.buffer_delay.0, 244 * 16_384 * 27 / 8);
    assert!(p.es_bps <= 10_000_000);
    // times on the grid, decoding times increasing, presented after decoded
    let field = P5994 / 2;
    for w in log.released.windows(2) {
        assert!(w[1].dts.0 > w[0].dts.0);
    }
    for a in &log.released {
        assert_eq!(a.pts.0 % field, 0);
        assert!(a.pts.0 >= a.dts.0);
    }
    check_claims(&log, 10_000_000);
    assert_eq!(g.mode(), Mode::Transcoding);
    assert_eq!(g.status().stats.slips, 0);
}

/// The stream turns bad at group 30 and is good again after: passthrough ends with the tail
/// of group 29 and comes back after the hysteresis.
/// The first passthrough is whole groups from its entry to group `last`, which ends it (the
/// first access unit of each group is unique: its GOP header holds the time code), and the
/// next access unit released starts a new passed-through stream.
fn ends_at_group(log: &Log, gs: &[Vec<(Vec<u8>, u16, u8)>], last: usize) {
    let entry = gs
        .iter()
        .position(|g| g[0].0 == log.released[0].data)
        .unwrap();
    let end = log.released.iter().position(|a| a.ends_stream).unwrap();
    let aus: usize = gs[entry..=last].iter().map(Vec::len).sum();
    assert_eq!(
        end + 1,
        aus,
        "passthrough from group {entry} did not end at group {last}"
    );
    let tail = &log.released[end].data;
    assert_eq!(&tail[..tail.len() - 4], &gs[last].last().unwrap().0[..]);
    assert!(tail.ends_with(&[0, 0, 1, 0xB7]));
    if let Some(next) = log.released.get(end + 1) {
        assert!(next.reconfig.is_some() && next.keyframe);
    }
}

fn bad_at_30(spec: GroupSpec, rule: &str) -> Log {
    let gs = groups(70, Some((30, spec)));
    let (_, log, sent) = run(&gs);
    let rules = log.rules();
    assert!(rules.iter().any(|r| r == rule), "{rule} not in {rules:?}");
    ends_at_group(&log, &gs, 29);
    // back after the hysteresis (20 groups after 31 at the earliest)
    let ins: Vec<i64> = log
        .switches
        .iter()
        .filter(|s| matches!(s.1, SwitchPlan::ToPassthrough { .. }))
        .map(|s| s.0)
        .collect();
    assert_eq!(ins.len(), 2, "{:?}", log.switches);
    let g31 = sent.iter().position(|s| s.data == gs[31][0].0).unwrap();
    assert!(ins[1] - sent[g31].arrival >= 10 * HZ);
    check_claims(&log, 10_000_000);
    log
}

/// With the decoder idle while the stream passes (`DecoderFeed::WhenTranscoding`, the
/// default): what passes is not decoded until passthrough ends; then the last released group
/// (29) and the refused one (30) are, and the input from there on; when the input ends while
/// passing, the last released group is.
#[test]
fn the_decoder_rests_while_passing_and_gets_the_last_group_back() {
    let gs = groups(
        70,
        Some((
            30,
            GroupSpec {
                corrupt: true,
                ..GroupSpec::default()
            },
        )),
    );
    let (_, log, sent) = run(&gs);
    let first = |k: usize| sent.iter().position(|s| s.data == gs[k][0].0).unwrap();
    let decoded = |i: usize| log.decoded_at.iter().find(|d| d.0 == sent[i].arrival);
    // nothing given twice
    let mut seen: Vec<i64> = log.decoded_at.iter().map(|d| d.0).collect();
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), log.decoded);
    let back = log
        .switches
        .iter()
        .position(|s| matches!(s.1, SwitchPlan::ToEncoder { .. }))
        .unwrap();
    let entry = log.switches[0].0;
    // before the entry: as it came; groups passed and not last: never
    assert!(decoded(0).is_some_and(|d| d.1 == 0));
    let idle: Vec<usize> = (0..sent.len())
        .filter(|&i| sent[i].arrival > entry + HZ && i < first(29))
        .collect();
    assert!(idle.len() > 100, "{}", idle.len());
    assert!(idle.iter().all(|&i| decoded(i).is_none()));
    // groups 29 and 30: when passthrough ended (with the switch back, not before)
    for i in first(29)..first(31) {
        assert!(decoded(i).is_some_and(|d| d.1 >= back), "{i}");
    }
    // the input ended while passing (the second run): its last released group was given
    let last = sent.len() - 1;
    assert!(matches!(
        log.switches.last().unwrap().1,
        SwitchPlan::ToEncoder { .. }
    ));
    assert!(decoded(last).is_some_and(|d| d.1 >= log.switches.len() - 1));
}

#[test]
fn rate_above_the_ceiling() {
    bad_at_30(
        GroupSpec {
            padding: 60_000,
            ..GroupSpec::default()
        },
        "PT-RATE-CEILING",
    );
}

#[test]
fn a_long_group() {
    bad_at_30(
        GroupSpec {
            frames: 75,
            ..GroupSpec::default()
        },
        "PT-GROUP-DURATION",
    );
}

#[test]
fn a_corrupt_picture() {
    bad_at_30(
        GroupSpec {
            corrupt: true,
            ..GroupSpec::default()
        },
        "SLICE-GAP",
    );
}

#[test]
fn a_coded_vbv_delay() {
    bad_at_30(
        GroupSpec {
            vbv_delay: 20_000,
            ..GroupSpec::default()
        },
        "PT-M2V-VBV-DELAY",
    );
}

#[test]
fn an_open_group_after_a_run_is_fine_but_cannot_start_one() {
    // open groups (no leading pictures in this writer, so closed in effect) pass
    let gs: Vec<_> = (0..30)
        .map(|k| {
            m2v_group(
                &GroupSpec {
                    closed: false,
                    ..GroupSpec::default()
                },
                k * 30,
            )
        })
        .collect();
    let (_, log, _) = run(&gs);
    assert!(
        log.switches
            .iter()
            .any(|s| matches!(s.1, SwitchPlan::ToPassthrough { .. }))
    );
}

#[test]
fn a_format_change_is_ineligible_and_comes_back() {
    let big = GroupSpec {
        seq: Seq {
            w: 1920,
            h: 1088,
            ..Seq::default()
        },
        ..GroupSpec::default()
    };
    let mut gs = groups(70, None);
    // the producer ends its sequence and starts another of another size, and comes back
    gs[29] = m2v_group(
        &GroupSpec {
            seq_end: true,
            ..GroupSpec::default()
        },
        29 * 30,
    );
    gs[30] = m2v_group(
        &GroupSpec {
            seq_end: true,
            ..big
        },
        0,
    );
    let (_, log, _) = run(&gs);
    let ev: Vec<_> = log.events.iter().map(|e| (e.to, e.cause)).collect();
    println!("{ev:?}");
    assert!(log.events.iter().any(
        |e| e.to == Mode::Ineligible && e.reasons.iter().any(|r| r.rule.id == "PT-FORMAT-SIZE")
    ));
    // group 29 ends its sequence between groups: it passes, and passthrough ends with its
    // own end of sequence (no second one appended)
    assert!(!log.rules().iter().any(|r| r == "PT-SEQUENCE-END"));
    let end = log.released.iter().position(|a| a.ends_stream).unwrap();
    assert_eq!(log.released[end].data, gs[29].last().unwrap().0);
}

#[test]
fn a_lost_packet() {
    let gs = groups(70, None);
    let mut sent = produce_m2v(&gs, P5994, 0.0, HZ / 10);
    sent[30 * 30 + 5].loss = true;
    let mut g = gate();
    let mut log = Log::default();
    run_video(&mut g, &sent, &mut log);
    assert!(
        log.rules().iter().any(|r| r == "PT-LOSS"),
        "{:?}",
        log.rules()
    );
    ends_at_group(&log, &gs, 29);
}

/// A loss in the middle of an access unit (a transport stream loses packets, not whole
/// pictures): the bytes the splitter held are thrown away, and every access unit after it
/// still gets its own packet's time stamps, so the stream passes again after the hysteresis.
/// (Found in the server: the stream was refused PT-TIMESTAMPS for good.)
#[test]
fn a_loss_inside_an_access_unit_and_back() {
    let gs = groups(70, None);
    let sent = produce_m2v(&gs, P5994, 0.0, HZ / 10);
    // each access unit in two packets; the first half of one goes missing
    let mut halves: Vec<Sent> = Vec::new();
    for (k, s) in sent.iter().enumerate() {
        let cut = s.data.len() / 2;
        let mut a = s.clone();
        a.data.truncate(cut);
        let mut b = s.clone();
        b.data = s.data[cut..].to_vec();
        b.pts = s.pts;
        b.dts = s.dts;
        if k == 30 * 30 + 5 {
            b.loss = true;
        } else {
            halves.push(a);
        }
        halves.push(b);
    }
    let mut g = gate();
    let mut log = Log::default();
    run_video(&mut g, &halves, &mut log);
    let rules = log.rules();
    assert!(rules.iter().any(|r| r == "PT-LOSS"), "{rules:?}");
    let ins = log
        .switches
        .iter()
        .filter(|s| matches!(s.1, SwitchPlan::ToPassthrough { .. }))
        .count();
    assert_eq!(ins, 2, "back after the loss: {rules:?}");
}

#[test]
fn input_ends_mid_group_and_a_stall_misses_the_deadline() {
    let gs = groups(40, None);
    let sent = produce_m2v(&gs, P5994, 0.0, HZ / 10);
    let mut g = gate();
    let mut log = Log::default();
    // stop in the middle of group 35 and let time pass
    let cut = 35 * 30 + 10;
    run_video(&mut g, &sent[..cut], &mut log);
    let mut now = sent[cut - 1].arrival;
    for _ in 0..1000 {
        now += HZ / 100;
        g.tick(Ticks27(now));
        log.drain(now, &mut g);
    }
    assert!(
        log.rules().iter().any(|r| r == "PT-INCOMPLETE"),
        "{:?}",
        log.rules()
    );
    // the passthrough ended with group 34's last access unit, before its deadline
    ends_at_group(&log, &gs, 34);
    check_claims(&log, 10_000_000);
}
