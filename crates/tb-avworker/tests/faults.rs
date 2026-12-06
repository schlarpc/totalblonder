//! Every fault-injection mode of the worker is detected and classified, the parent keeps
//! running, and the restart policy acts; from inside the worker, the sandbox denies what it
//! must. These need no `ffmpeg` (faults trigger on the packet count; packets are junk).
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

mod common;

use std::time::{Duration, Instant};

use common::*;
use tb_decoder_client::proto::supervise::{ExitClass, KillReason, RestartPolicy};
use tb_decoder_client::proto::wire::{Fault, ProbeOp, ProbeStage, SeccompMode};
use tb_decoder_client::{Decoder, Event};
use tb_media::{CodecId, InputEvent};

fn faulty(fault: Fault) -> tb_decoder_client::PoolConfig {
    let mut c = config();
    c.fault = fault;
    c.watchdog.heartbeat_interval_ms = 100;
    c.watchdog.heartbeat_timeout_ms = 1_000;
    c.watchdog.stall_ms = 1_000;
    c.restart = RestartPolicy {
        initial_backoff_ms: 50,
        ..RestartPolicy::default()
    };
    c
}

/// Feeds junk H.264 packets (a key frame every 10) until an event matches.
fn feed_until(d: &mut Decoder, timeout: Duration, pred: impl Fn(&Event) -> bool) -> Vec<Event> {
    let end = Instant::now() + timeout;
    let mut evs = Vec::new();
    let _ = d.try_send(InputEvent::Streams(vec![video_stream(0, CodecId::H264)]));
    let mut i = 0i64;
    loop {
        let _ = d.try_send(packet(
            0,
            i * 3000,
            3000,
            i % 10 == 0,
            vec![0, 0, 0, 1, 9, 0xf0, 1, 2, 3],
        ));
        i += 1;
        let _ = d.poll(Some(Instant::now() + Duration::from_millis(5)));
        let new: Vec<Event> = d.events().collect();
        let hit = new.iter().any(&pred);
        evs.extend(new);
        if hit {
            return evs;
        }
        assert!(Instant::now() < end, "event not seen: {}", brief(&evs));
    }
}

fn brief(evs: &[Event]) -> String {
    evs.iter()
        .map(|e| match e {
            Event::Started { generation, .. } => format!("Started({generation})"),
            e => format!("{e:?}"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn exited(evs: &[Event]) -> Vec<ExitClass> {
    evs.iter()
        .filter_map(|e| match e {
            Event::Exited { class, .. } => Some(*class),
            _ => None,
        })
        .collect()
}

#[test]
fn crash_is_classified_and_the_worker_restarts() {
    let mut d = spawn(faulty(Fault::CrashAfter(5)));
    let evs = feed_until(&mut d, Duration::from_secs(10), |e| {
        matches!(e, Event::Started { generation: 2, .. })
    });
    eprintln!("{}", brief(&evs));
    assert_eq!(exited(&evs)[0], ExitClass::Crash(libc::SIGSEGV));
    assert!(evs.iter().any(|e| matches!(e, Event::Restarting { .. })));
    assert_eq!(d.stats().supervisor.crash, 1);
}

#[test]
fn hang_is_killed_by_the_watchdog() {
    let mut d = spawn(faulty(Fault::HangAfter(3)));
    let evs = feed_until(&mut d, Duration::from_secs(10), |e| {
        matches!(e, Event::Exited { .. })
    });
    eprintln!("{}", brief(&evs));
    let c = exited(&evs)[0];
    assert!(
        matches!(
            c,
            ExitClass::Killed(KillReason::Heartbeat | KillReason::Stall)
        ),
        "{c:?}"
    );
}

#[test]
fn spin_is_killed_by_the_watchdog() {
    let mut d = spawn(faulty(Fault::SpinAfter(3)));
    let evs = feed_until(&mut d, Duration::from_secs(10), |e| {
        matches!(e, Event::Exited { .. })
    });
    eprintln!("{}", brief(&evs));
    assert!(matches!(
        exited(&evs)[0],
        ExitClass::Killed(KillReason::Heartbeat | KillReason::Stall)
    ));
}

#[test]
fn a_lying_worker_is_killed() {
    let mut d = spawn(faulty(Fault::BadDescriptorAfter(3)));
    let evs = feed_until(&mut d, Duration::from_secs(10), |e| {
        matches!(e, Event::Exited { .. })
    });
    eprintln!("{}", brief(&evs));
    assert!(evs.iter().any(|e| matches!(e, Event::Violation { .. })));
    assert_eq!(exited(&evs)[0], ExitClass::Killed(KillReason::Violation));
    assert_eq!(d.stats().violations, 1);
}

#[test]
fn unbounded_allocation_ends_in_the_address_space_limit() {
    let mut c = faulty(Fault::AllocAfter(3));
    c.sandbox.rlimits_mut().address_space = Some(1 << 30);
    let mut d = spawn(c);
    let evs = feed_until(&mut d, Duration::from_secs(20), |e| {
        matches!(e, Event::Exited { .. })
    });
    eprintln!("{}", brief(&evs));
    assert_eq!(exited(&evs)[0], ExitClass::OutOfMemory);
}

#[test]
fn repeated_crashes_open_the_circuit() {
    let mut c = faulty(Fault::CrashAfter(2));
    c.restart.breaker_failures = 3;
    c.restart.breaker_cooldown_ms = 60_000;
    let mut d = spawn(c);
    let evs = feed_until(&mut d, Duration::from_secs(20), |e| {
        matches!(e, Event::CircuitOpen { .. })
    });
    eprintln!("{}", brief(&evs));
    assert_eq!(exited(&evs).len(), 3);
    // the parent goes on: packets are refused, not blocked on
    assert_eq!(
        d.try_send(packet(0, 0, 3000, true, vec![1, 2, 3])),
        Err(tb_decoder_client::SendError::Unavailable)
    );
    assert_eq!(d.stats().supervisor.circuit_opens, 1);
}

fn probe(mode: SeccompMode) -> (Vec<Event>, Decoder) {
    let mut c = faulty(Fault::Probe);
    c.sandbox.best_effort_mut().unwrap().seccomp = mode;
    let mut d = DecoderPoolSpawn::spawn(c);
    let evs = wait_event(&mut d, Duration::from_secs(10), |e| match mode {
        SeccompMode::Kill => matches!(e, Event::Exited { .. }),
        _ => matches!(
            e,
            Event::Probe {
                stage: ProbeStage::AfterSeccomp,
                ..
            }
        ),
    });
    (evs, d)
}

struct DecoderPoolSpawn;
impl DecoderPoolSpawn {
    fn spawn(c: tb_decoder_client::PoolConfig) -> Decoder {
        tb_decoder_client::DecoderPool::new(c)
            .unwrap()
            .spawn("probe")
            .unwrap()
    }
}

fn results(evs: &[Event], stage: ProbeStage) -> Vec<(ProbeOp, i32)> {
    evs.iter()
        .find_map(|e| match e {
            Event::Probe { stage: s, results } if *s == stage => {
                Some(results.iter().map(|r| (r.op, r.errno)).collect())
            }
            _ => None,
        })
        .unwrap()
}

#[test]
fn inside_the_worker_the_sandbox_denies() {
    let (evs, d) = probe(SeccompMode::Errno);
    let conf = d.confinement().cloned();
    eprintln!("confinement: {conf:?}");
    let before = results(&evs, ProbeStage::BeforeSeccomp);
    let after = results(&evs, ProbeStage::AfterSeccomp);
    eprintln!("before seccomp: {before:?}\nafter seccomp: {after:?}");
    for (op, e) in &after {
        assert_ne!(*e, 0, "{op:?} succeeded inside the worker");
    }
    let get = |r: &[(ProbeOp, i32)], op| r.iter().find(|(o, _)| *o == op).unwrap().1;
    assert_eq!(get(&after, ProbeOp::Socket), libc::EPERM);
    assert_eq!(get(&after, ProbeOp::Exec), libc::EPERM);
    // the file system denies on its own, before the filter (mount namespace or Landlock)
    assert_ne!(get(&before, ProbeOp::ReadPasswd), 0);
    assert_ne!(get(&before, ProbeOp::WriteFile), 0);
}

#[test]
fn a_forbidden_call_in_kill_mode_is_a_seccomp_violation() {
    let (evs, _d) = probe(SeccompMode::Kill);
    eprintln!("{}", brief(&evs));
    assert_eq!(exited(&evs)[0], ExitClass::SeccompViolation);
}

/// The configuration the server uses (`PoolConfig::new`) never runs a worker in a degraded
/// sandbox: either the pool is made and its worker has every layer, with a filter that
/// kills, or the pool is refused at once with the reason.
#[test]
fn the_production_configuration_is_strict_or_refuses_to_start() {
    let mut c = tb_decoder_client::PoolConfig::new(WORKER);
    assert!(matches!(c.sandbox, tb_decoder_client::Sandbox::Strict(_)));
    assert!(c.sandbox.best_effort_mut().is_none());
    assert_eq!(c.sandbox.seccomp(), SeccompMode::Kill);
    c.sandbox.set_stderr(tb_sandbox::Stderr::Inherit);
    match tb_decoder_client::DecoderPool::new(c) {
        Ok(pool) => {
            let mut d = pool.spawn("strict").unwrap();
            assert!(d.wait_ready(Duration::from_secs(10)), "worker not ready");
            let conf = d.confinement().cloned().unwrap();
            eprintln!("confinement: {conf}");
            for l in tb_sandbox::Layer::ALL {
                assert!(
                    conf.satisfied(l),
                    "{l:?} missing under the strict sandbox: {conf}"
                );
            }
            assert_eq!(conf.get(tb_sandbox::Layer::Seccomp).unwrap().detail, 2);
            d.shutdown(Duration::from_secs(2));
        }
        Err(e) => {
            {
                let why = format!("SKIPPED: the strict sandbox is not available here: {e}");
                assert!(
                    std::env::var_os("TB_ALLOW_SKIP").is_some(),
                    "this test cannot run here: {why} (TB_ALLOW_SKIP=1 lets it skip)"
                );
                eprintln!("SKIPPED, NOT A PASS: {why}")
            };
            assert!(matches!(e, tb_decoder_client::DecoderError::Sandbox(_)));
        }
    }
}

/// The decoder thread's loop as the server runs it (`live.rs`): its input, a bounded batch
/// of frames, its events. Returns the events once `pred` holds, and the largest batch seen.
fn serve_until(
    d: &mut Decoder,
    timeout: Duration,
    pred: impl Fn(&Event) -> bool,
) -> (Vec<Event>, usize, u32) {
    let end = Instant::now() + timeout;
    let _ = d.try_send(InputEvent::Streams(vec![video_stream(0, CodecId::H264)]));
    let (mut evs, mut largest, mut turns) = (Vec::new(), 0usize, 0u32);
    let mut i = 0i64;
    loop {
        turns += 1;
        let _ = d.try_send(packet(
            0,
            i * 3000,
            3000,
            i % 10 == 0,
            vec![0, 0, 0, 1, 9, 0xf0, 1, 2, 3],
        ));
        i += 1;
        let deadline = Instant::now() + Duration::from_millis(5);
        // frames without a timestamp are dropped at once, as the server does
        let batch = d.frames(deadline).count();
        largest = largest.max(batch);
        let new: Vec<Event> = d.events().collect();
        let hit = new.iter().any(&pred);
        evs.extend(new);
        if hit {
            return (evs, largest, turns);
        }
        assert!(Instant::now() < end, "event not seen: {}", brief(&evs));
    }
}

/// A worker that sends frames the server drops at once, as fast as their slots come back,
/// used to keep the decoder thread in its frame loop for ever. Now each turn of the loop
/// hands out a bounded batch and comes round, and the flood empties the worker's message
/// budget: a violation, and the worker is killed. The budget's refill is made slow (50
/// frames a second, a bucket of 20 s of them: about 740 frames beside the pool's request, so
/// many batches), so that the flood outruns it on any machine, in 20 s from about 100
/// frames a second: with the default (500 a second, 8 s) the violation came only where this
/// loop handed slots back at over 700 frames a second for 20 s, and a loaded builder did
/// not.
#[test]
fn a_flood_of_frames_neither_holds_the_loop_nor_lasts() {
    let mut c = faulty(Fault::FrameFloodAfter(3));
    c.flood.tokens_per_stream_per_sec = 50;
    c.flood.burst_secs = 20;
    let (rate, bucket) = (
        u64::from(c.flood.tokens_per_stream_per_sec),
        u64::from(c.flood.tokens_per_stream_per_sec * c.flood.burst_secs),
    );
    let mut d = spawn(c);
    let budget = d.frame_budget();
    let t0 = Instant::now();
    let (evs, largest, turns) = serve_until(&mut d, Duration::from_secs(20), |e| {
        matches!(e, Event::Exited { .. })
    });
    eprintln!(
        "{}; largest batch {largest} of {budget}; {turns} turns in {:?}; {} frames",
        brief(&evs),
        t0.elapsed(),
        d.stats().video_frames
    );
    assert!(largest <= budget);
    // the loop came round many times while the flood ran
    assert!(turns > 10, "{turns}");
    assert!(
        evs.iter()
            .any(|e| matches!(e, Event::Violation { what } if what.contains("flood")))
    );
    assert_eq!(exited(&evs)[0], ExitClass::Killed(KillReason::Violation));
    // what the worker got through is at most its bucket and what it refilled meanwhile,
    // and more than a second of frames (the burst was served)
    let frames = d.stats().video_frames;
    let most = bucket + rate * (t0.elapsed().as_secs() + 1);
    assert!(
        (rate..=most).contains(&frames),
        "{frames} of at most {most}"
    );
}

/// A worker that repeats a stream's refusal for ever queued an event for each. Now a stream
/// is owed one refusal: the second is a violation, and one event is all the caller gets.
#[test]
fn a_flood_of_stream_statuses_is_a_violation() {
    let mut d = spawn(faulty(Fault::StatusFloodAfter(3)));
    let (evs, _, _) = serve_until(&mut d, Duration::from_secs(20), |e| {
        matches!(e, Event::Exited { .. })
    });
    eprintln!("{}", brief(&evs));
    let refusals = evs
        .iter()
        .filter(|e| matches!(e, Event::StreamRefused { .. }))
        .count();
    assert_eq!(refusals, 1);
    assert!(
        evs.iter()
            .any(|e| matches!(e, Event::Violation { what } if what.contains("status")))
    );
    assert_eq!(exited(&evs)[0], ExitClass::Killed(KillReason::Violation));
    assert_eq!(d.stats().events_lost, 0);
}
