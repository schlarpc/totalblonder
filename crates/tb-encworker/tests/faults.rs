//! A worker that dies, lies or hangs is reported as a typed event, the parent goes on, and
//! the next worker starts with an IDR picture where the last left off.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

mod common;

use std::time::{Duration, Instant};

use common::*;
use tb_encoder_client::proto::params::{FrameRate, Scan};
use tb_encoder_client::proto::supervise::{ExitClass, KillReason, RestartPolicy};
use tb_encoder_client::proto::wire::Fault;
use tb_encoder_client::{Encoder, EncoderConfig, Event, SubmitError};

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
            eprintln!("SKIPPED: no strict sandbox here: {e}");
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
