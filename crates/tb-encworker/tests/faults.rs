//! A worker that dies, lies or hangs is reported as a typed event, the parent goes on, and
//! the next worker starts with an IDR picture where the last left off.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

mod common;

use std::time::{Duration, Instant};

use common::*;
use tb_encoder_client::proto::params::{FrameRate, Scan};
use tb_encoder_client::proto::supervise::{ExitClass, KillReason, RestartPolicy};
use tb_encoder_client::proto::wire::Fault;
use tb_encoder_client::{Encoder, EncoderConfig, Event, PicStruct, SubmitError};

const RATE: FrameRate = FrameRate::Fps29_97;

fn quick(c: &mut EncoderConfig) {
    c.restart = RestartPolicy {
        initial_backoff_ms: 50,
        ..RestartPolicy::default()
    };
}

/// Submits pictures (dropping those refused, as the server does) and collects until `stop`
/// says so or `timeout` passes; returns the run.
fn feed_until(
    e: &mut Encoder,
    src: &Source,
    start: u64,
    timeout: Duration,
    mut stop: impl FnMut(&Run) -> bool,
) -> (Run, u64) {
    let g = grid(RATE, 0);
    let mut r = Run::default();
    let end = Instant::now() + timeout;
    let mut i = start;
    while !stop(&r) {
        assert!(Instant::now() < end, "not seen: {:?}", r.events);
        let res = match e.slot() {
            Ok(mut slot) => {
                src.fill(i, slot.planes_mut().unwrap());
                slot.submit(g(i), false, Vec::new())
            }
            Err(err) => Err(err),
        };
        match res {
            Ok(()) => r.submitted.push(g(i)),
            Err(SubmitError::Full | SubmitError::Unavailable) => {}
            Err(err) => panic!("{err:?}"),
        }
        // the grid goes on whether or not the picture was taken
        i += 1;
        e.wait(Instant::now() + Duration::from_millis(3));
        collect(e, &mut r);
    }
    (r, i)
}

fn exits(evs: &[Event]) -> Vec<ExitClass> {
    evs.iter()
        .filter_map(|e| match e {
            Event::Exited { class, .. } => Some(*class),
            _ => None,
        })
        .collect()
}

fn opened(r: &Run, generation: u64) -> bool {
    r.events
        .iter()
        .any(|e| matches!(e, Event::Opened { generation: g, .. } if *g == generation))
}

#[test]
fn a_killed_worker_is_reported_and_restarted_with_an_idr_picture() {
    let mut c = config();
    quick(&mut c);
    let mut e = open(c, params(704, 480, RATE, Scan::InterlacedTff, 3_000_000));
    let src = Source::new(704, 480);
    let (r1, next) = feed_until(&mut e, &src, 0, Duration::from_secs(30), |r| {
        r.aus.len() >= 20
    });
    let pid = e.worker_pid().unwrap();
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(pid).unwrap(),
        rustix::process::Signal::KILL,
    )
    .unwrap();
    let (r2, _) = feed_until(&mut e, &src, next, Duration::from_secs(30), |r| {
        opened(r, 2) && r.aus.iter().filter(|a| a.generation == 2).count() >= 20
    });
    // reported: the exit (killed by a signal nobody here sent: a crash), the pictures lost,
    // the restart
    assert!(
        exits(&r2.events).contains(&ExitClass::Crash(9)),
        "{:?}",
        r2.events
    );
    assert!(
        r2.events
            .iter()
            .any(|e| matches!(e, Event::Lost { frames } if *frames > 0))
    );
    assert!(
        r2.events
            .iter()
            .any(|e| matches!(e, Event::Restarting { .. }))
    );
    // the new worker's first access unit is an IDR picture; time goes on
    let gen2: Vec<_> = r2.aus.iter().filter(|a| a.generation == 2).collect();
    assert!(gen2[0].idr);
    let last1 = r1
        .aus
        .iter()
        .chain(r2.aus.iter().filter(|a| a.generation == 1))
        .last()
        .unwrap();
    assert!(gen2[0].dts > last1.dts && gen2[0].pts > last1.pts);
    for w in gen2.windows(2) {
        assert!(w[1].dts > w[0].dts);
    }
    assert!(e.stats().lost > 0);
}

#[test]
fn a_lying_worker_is_a_violation_and_is_replaced() {
    let mut c = config();
    quick(&mut c);
    c.fault = Fault::LieAfter(12);
    let mut e = open(c, params(704, 480, RATE, Scan::Progressive, 3_000_000));
    let src = Source::new(704, 480);
    let (r, _) = feed_until(&mut e, &src, 0, Duration::from_secs(30), |r| opened(r, 2));
    assert!(
        r.events
            .iter()
            .any(|e| matches!(e, Event::Violation { .. })),
        "{:?}",
        r.events
    );
    assert!(exits(&r.events).contains(&ExitClass::Killed(KillReason::Violation)));
    // nothing of the lie reached the caller: every access unit delivered is well formed
    for a in &r.aus {
        assert_eq!(nals(&a.data)[0].0, 9);
    }
    assert_eq!(e.stats().violations, 1);
}

#[test]
fn a_hung_worker_is_killed_by_the_watchdog() {
    let mut c = config();
    quick(&mut c);
    c.fault = Fault::HangAfter(8);
    c.watchdog.stall_ms = 500;
    c.watchdog.heartbeat_interval_ms = 100;
    c.watchdog.heartbeat_timeout_ms = 500;
    let mut e = open(c, params(704, 480, RATE, Scan::Progressive, 3_000_000));
    let src = Source::new(704, 480);
    let (r, _) = feed_until(&mut e, &src, 0, Duration::from_secs(30), |r| {
        !exits(&r.events).is_empty()
    });
    let ex = exits(&r.events);
    assert!(
        matches!(
            ex[0],
            ExitClass::Killed(KillReason::Stall | KillReason::Heartbeat)
        ),
        "{ex:?}"
    );
}

#[test]
fn a_crashing_worker_is_classified() {
    let mut c = config();
    quick(&mut c);
    c.fault = Fault::CrashAfter(5);
    let mut e = open(c, params(704, 480, RATE, Scan::Progressive, 3_000_000));
    let src = Source::new(704, 480);
    let (r, _) = feed_until(&mut e, &src, 0, Duration::from_secs(30), |r| {
        !exits(&r.events).is_empty()
    });
    assert_eq!(exits(&r.events)[0], ExitClass::Crash(11), "{:?}", r.events);
}

/// The strict sandbox where the system offers it: every layer in effect, seccomp kills, and
/// x264 opens and codes under it (its threads, its memory) without a call outside the list.
#[test]
fn under_the_strict_sandbox_where_available() {
    let mut c = EncoderConfig::new(WORKER);
    c.sandbox.set_stderr(tb_sandbox::Stderr::Inherit);
    let pool = match tb_encoder_client::EncoderPool::new(c) {
        Ok(p) => p,
        Err(e) => {
            {
                let why = format!("SKIPPED: no strict sandbox here: {e}");
                assert!(
                    std::env::var_os("TB_ALLOW_SKIP").is_some(),
                    "this test cannot run here: {why} (TB_ALLOW_SKIP=1 lets it skip)"
                );
                eprintln!("SKIPPED, NOT A PASS: {why}")
            };
            return;
        }
    };
    let mut e = pool
        .open(
            "strict",
            params(1280, 720, FrameRate::Fps59_94, Scan::Progressive, 6_000_000),
        )
        .unwrap();
    assert!(e.wait_ready(Duration::from_secs(30)));
    let src = Source::new(1280, 720);
    let r = run(
        &mut e,
        &src,
        40,
        grid(FrameRate::Fps59_94, 0),
        |_| Vec::new(),
        |_, _, _| {},
    );
    assert_eq!(r.aus.len(), 40);
    assert!(exits(&r.events).is_empty(), "{:?}", r.events);
    let conf = e.confinement().unwrap().clone();
    eprintln!("strict: {conf}");
}

/// Film mode (pictures of three and two fields, 3:2) through workers that are killed with
/// pictures in flight, as a busy machine's watchdog kills a worker that does not answer in
/// time. A new worker continues the field order of the last picture coded, not of the last one
/// given: the pictures lost leave a gap, after which the next planned picture may start with
/// the wrong field. A caller that fits each picture to its slot's worker (`FrameSlot::fit`) is
/// never refused for its field order (until 2026-11-30 the film test, which did not, failed
/// under load with `PicStruct(TopBottomTop)`), and every worker's stream keeps H.264 §D.2.3's
/// field order (the verifier finds nothing blocking).
#[test]
fn film_pictures_fitted_to_their_worker_survive_a_killed_worker() {
    let mut c = config();
    quick(&mut c);
    let mut sp = params(704, 480, RATE, Scan::InterlacedTff, 3_000_000);
    sp.film = true;
    let mut e = open(c, sp);
    let src = Source::new(704, 480);
    // a field at 29.97 Hz, 27 MHz
    let field = 450_450i64;
    let pts_of = |fields: i64| (fields * field + 150).div_euclid(300);
    let mut r = Run::default();
    let (mut at, mut top, mut i) = (0i64, true, 0u64);
    let (mut kills, mut fitted) = (0u64, 0);
    let end = Instant::now() + Duration::from_secs(120);
    loop {
        assert!(Instant::now() < end, "{:?}", r.events);
        let generation = r.aus.last().map_or(1, |a| a.generation);
        let in_gen = r.aus.iter().filter(|a| a.generation == generation).count();
        // a worker killed once it has coded 12 pictures, three times
        if in_gen >= 12 && kills < 3 && generation == kills + 1 {
            let pid = e.worker_pid().unwrap();
            rustix::process::kill_process(
                rustix::process::Pid::from_raw(pid).unwrap(),
                rustix::process::Signal::KILL,
            )
            .unwrap();
            kills += 1;
        }
        if kills == 3 && generation == 4 && in_gen >= 30 {
            break;
        }
        let units: u8 = if i % 2 == 0 { 3 } else { 2 };
        let shown = PicStruct::of_units(true, units, top).unwrap();
        let res = match e.slot() {
            Ok(mut slot) => {
                let (pts, p) = slot.fit(pts_of(at), shown);
                if p != shown {
                    fitted += 1;
                }
                src.fill(i, slot.planes_mut().unwrap());
                slot.submit_shown(pts, p, false, Vec::new())
            }
            Err(err) => Err(err),
        };
        match res {
            Ok(()) => {}
            Err(SubmitError::Full | SubmitError::Unavailable) => {}
            Err(err) => panic!("refused: {err:?}"),
        }
        // the plan goes on whether or not the picture was taken
        at += i64::from(units);
        if units % 2 == 1 {
            top = !top;
        }
        i += 1;
        e.wait(Instant::now() + Duration::from_millis(3));
        collect(&mut e, &mut r);
    }
    // the last worker codes everything it was given (its B pictures too)
    e.drain().unwrap();
    while !r.events.iter().any(|ev| matches!(ev, Event::Drained)) {
        assert!(Instant::now() < end, "no Drained: {:?}", r.events);
        e.wait(Instant::now() + Duration::from_millis(20));
        collect(&mut e, &mut r);
    }
    eprintln!(
        "{} pictures coded by {} workers, {} fitted to a new worker's field order",
        r.aus.len(),
        kills + 1,
        fitted
    );
    assert!(fitted > 0, "no picture needed fitting");
    // The last worker's stream (never killed): its field order, as the verifier checks it
    // (pictures given up for want of a slot leave gaps in time, so its timing rules, such as
    // the random access interval, are not this test's). A killed worker's own stream may end
    // with a hole in display order: it had coded a P picture and not yet the B pictures
    // before it.
    let last: Vec<_> = r
        .aus
        .iter()
        .filter(|a| a.generation == 4)
        .cloned()
        .collect();
    let (bad, _) = verify(&last, field);
    let order: Vec<&String> = bad
        .iter()
        .filter(|b| {
            ["FIELD-PARITY", "FIELD-UNPAIRED", "SEI-PIC-STRUCT"]
                .iter()
                .any(|r| b.starts_with(r))
        })
        .collect();
    assert!(order.is_empty(), "{order:?}");
    // Across workers: each new worker's first picture starts with the field after the last
    // field of the latest picture the worker before coded (H.264 §D.2.3).
    for g in 2..=4 {
        let before = r
            .aus
            .iter()
            .filter(|a| a.generation == g - 1)
            .max_by_key(|a| a.pts)
            .unwrap();
        let first = r
            .aus
            .iter()
            .filter(|a| a.generation == g)
            .min_by_key(|a| a.pts)
            .unwrap();
        assert_eq!(
            first.pic_struct.bottom_first(),
            !before.pic_struct.ends_bottom(),
            "worker {g}: {:?} after {:?}",
            first.pic_struct,
            before.pic_struct
        );
        assert!(first.pts > before.pts);
    }
}
