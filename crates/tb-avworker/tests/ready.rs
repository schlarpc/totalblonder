//! Workers made ahead (SPEC §13.4, "Decoder workers made ahead"): a decoder takes one and
//! has it at once; a worker that died, hangs or has lost its device while it waited is never
//! handed out; the pool refills one at a time when its gate lets it; a crash loop takes ready
//! workers no faster than it was restarted before; a ready worker is as confined as any.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use common::*;
use tb_decoder_client::proto::supervise::RestartPolicy;
use tb_decoder_client::proto::wire::Fault;
use tb_decoder_client::{CHECK_MS, Decoded, DecoderPool, Event, ReadyStats, RefillGate};
use tb_media::CodecId;

/// Waits until the pool's numbers satisfy `ok`.
fn until(pool: &DecoderPool, what: &str, ok: impl Fn(&ReadyStats) -> bool) -> ReadyStats {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        let s = pool.ready_stats();
        if ok(&s) {
            return s;
        }
        assert!(Instant::now() < end, "{what}: {s:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn pool(c: tb_decoder_client::PoolConfig, ready: usize) -> DecoderPool {
    let p = DecoderPool::new(c).unwrap();
    p.set_ready_workers(ready);
    until(&p, "the pool did not fill", |s| s.ready == ready as u64);
    p
}

fn alive(pid: i32) -> bool {
    // (a process that has ended and is not reaped yet still has its pid: look at its state)
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .is_ok_and(|s| !s.contains(") Z ") && !s.contains(") X "))
}

/// Waits until the process has ended.
fn gone(pid: i32) {
    let end = Instant::now() + Duration::from_secs(5);
    while alive(pid) {
        assert!(Instant::now() < end, "{pid} does not end");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The program's own process: with a PID namespace `pid` is the namespace's init, and the
/// program is its child.
fn program(pid: i32) -> i32 {
    std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse().ok())
        .unwrap_or(pid)
}

fn signal(pid: i32, sig: rustix::process::Signal) {
    rustix::process::kill_process(rustix::process::Pid::from_raw(pid).unwrap(), sig).unwrap();
}

/// Ready workers discarded on the way to a decoder ([`tb_decoder_client::Discard`]: ended,
/// no answer to the device check, device lost).
fn discards(s: &ReadyStats) -> u64 {
    s.discarded_died + s.discarded_no_answer + s.discarded_device_lost
}

/// A decoder takes the oldest ready worker: it is ready when the decoder is made, nothing
/// is started for it, and the pool makes another. "Oldest" is the oldest whose device answers
/// its check within [`CHECK_MS`] (`warm::check`): on a loaded machine the oldest can miss
/// that and is discarded, counted, and the next one taken, so the worker expected is the one
/// after those discarded.
#[test]
fn a_decoder_takes_a_worker_made_ahead() {
    let p = pool(config(), 2);
    let pids = p.ready_pids();
    assert_eq!(pids.len(), 2);
    let t = Instant::now();
    let mut d = p.spawn("first").unwrap();
    let took = t.elapsed();
    let skipped = discards(&p.ready_stats());
    assert!(d.is_ready(), "the decoder's worker is not ready at once");
    let first = d.worker_pid();
    assert_eq!(
        first,
        pids.get(skipped as usize).copied(),
        "{skipped} discarded"
    );
    let evs: Vec<Event> = d.events().collect();
    assert!(
        evs.iter()
            .any(|e| matches!(e, Event::Started { generation: 1, .. })),
        "{evs:?}"
    );
    eprintln!("a decoder with a worker made ahead in {took:?} ({skipped} discarded)");
    // (each worker discarded on the way had CHECK_MS to answer; the one taken answers its
    // own check, which load stretches: a spawn took 1.9 s on a loaded builder. "At once" is
    // that no worker is started: is_ready above, and found_none below)
    let most = Duration::from_millis(2_000 + CHECK_MS * skipped);
    assert!(took < most, "{took:?}");
    let s = until(&p, "no refill", |s| {
        s.ready == 2 && s.refills == 3 + skipped
    });
    assert_eq!((s.handed_out, s.found_none), (1, 0), "{s:?}");
    // the second decoder takes the oldest that is left: the other one of the first two when
    // neither was discarded
    let order = p.ready_pids();
    if skipped == 0 {
        assert_eq!(order[0], pids[1]);
    }
    let d2 = p.spawn("second").unwrap();
    let k = discards(&p.ready_stats()) - skipped;
    let second = d2.worker_pid();
    assert_eq!(second, order.get(k as usize).copied(), "{k} discarded");
    // a worker that served a decoder does not come back: it ends with its decoder
    d.shutdown(Duration::from_secs(2));
    drop(d2);
    until(&p, "no refill", |s| s.ready == 2);
    for pid in [first.unwrap(), second.unwrap()] {
        assert!(!p.ready_pids().contains(&pid));
        gone(pid);
    }
}

/// A worker made ahead decodes as one started for its input does.
#[test]
fn a_worker_made_ahead_decodes_as_any() {
    if !have_ffmpeg() {
        return;
    }
    let d = dir("ready");
    let evs = av_session(&d, "320x240", 20);
    let run = |mut dec: tb_decoder_client::Decoder| -> Vec<Vec<u8>> {
        let mut pics = Vec::new();
        let mut out = |f: Decoded| {
            if let Decoded::Video(v) = f {
                pics.push(packed_yuv(&v));
            }
        };
        let mut all = evs.clone();
        all.push(end());
        send_all(&mut dec, all, &mut out);
        drain(&mut dec, &mut out, Duration::from_secs(20));
        pics
    };
    let cold = run(spawn(config()));
    let p = pool(config(), 1);
    let pid = p.ready_pids()[0];
    let dec = p.spawn("ahead").unwrap();
    assert_eq!(dec.worker_pid(), Some(pid));
    let ahead = run(dec);
    assert_eq!(cold.len(), 20);
    assert!(cold == ahead, "the pictures differ");
}

/// A ready worker that ended while it waited is not handed out: the decoder that comes
/// first takes the next one, and the keeper replaces the dead one.
#[test]
fn a_ready_worker_that_died_is_never_handed_out() {
    let p = pool(config(), 2);
    let pids = p.ready_pids();
    signal(pids[0], rustix::process::Signal::KILL);
    // (a worker that ends in the very moment it is handed out is its decoder's to see end,
    // as any worker's end is; this one has ended before)
    gone(pids[0]);
    let d = p.spawn("after-a-death").unwrap();
    assert!(d.is_ready());
    assert_eq!(d.worker_pid(), Some(pids[1]));
    let s = until(&p, "the dead worker was not replaced", |s| s.ready == 2);
    assert_eq!(
        (s.discarded_died, s.handed_out, s.found_none),
        (1, 1, 0),
        "{s:?}"
    );
    // and one that dies with no decoder asking is found by the keeper's own look
    let pids = p.ready_pids();
    signal(pids[1], rustix::process::Signal::KILL);
    let s = until(&p, "the keeper did not see the death", |s| {
        s.discarded_died == 2 && s.ready == 2
    });
    assert!(!p.ready_pids().contains(&pids[1]), "{s:?}");
}

/// A ready worker whose device does not answer any more (here: every worker says so, the
/// tests' lost device) is discarded when it is handed out; with none fit, the decoder
/// starts a worker as it did before there was a pool, and works.
#[test]
fn a_ready_worker_whose_device_is_lost_is_discarded() {
    let mut c = config();
    c.fault = Fault::CardLost;
    let p = pool(c, 2);
    let pids = p.ready_pids();
    let mut d = p.spawn("lost").unwrap();
    assert!(
        d.wait_ready(Duration::from_secs(10)),
        "no worker after the lost ones"
    );
    assert!(!pids.contains(&d.worker_pid().unwrap()));
    let s = p.ready_stats();
    // the two that were ready, and any the keeper made in their place before the decoder had
    // looked at all it found (a loaded builder made one: 3)
    assert!(s.discarded_device_lost >= 2, "{s:?}");
    assert_eq!((s.handed_out, s.found_none), (0, 1), "{s:?}");
    assert!(!alive(pids[0]) && !alive(pids[1]));
}

/// A ready worker that does not answer the check (stopped: it is alive and says nothing) is
/// discarded after the check's time, and the next one is taken. (On a loaded machine the
/// next one may miss its check too, and the decoder then starts its own: the test expects
/// what the pool counts.)
#[test]
fn a_ready_worker_that_does_not_answer_is_discarded() {
    let p = pool(config(), 2);
    let pids = p.ready_pids();
    signal(program(pids[0]), rustix::process::Signal::STOP);
    let t = Instant::now();
    let mut d = p.spawn("silent").unwrap();
    let took = t.elapsed();
    let s = p.ready_stats();
    assert!(s.discarded_no_answer >= 1, "{s:?}");
    // (the stopped one had its CHECK_MS; the rest is the next worker's check and the
    // decoder's start, which load stretches: 1.9 s seen on a loaded builder; it does not
    // wait for ever)
    assert!(
        took >= Duration::from_millis(CHECK_MS) && took < Duration::from_secs(10),
        "{took:?}"
    );
    if discards(&s) == 1 {
        assert!(d.is_ready());
        assert_eq!(d.worker_pid(), Some(pids[1]));
        assert_eq!((s.handed_out, s.found_none), (1, 0), "{s:?}");
    } else {
        assert_eq!((s.handed_out, s.found_none), (0, 1), "{s:?}");
        assert!(d.wait_ready(Duration::from_secs(10)));
        assert!(!pids.contains(&d.worker_pid().unwrap()));
    }
    gone(pids[0]);
}

struct Gate(AtomicBool);

impl RefillGate for Gate {
    fn wait(&self, stop: &AtomicBool) -> bool {
        while !self.0.load(Ordering::Acquire) {
            if stop.load(Ordering::Acquire) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        true
    }
}

/// A gate that holds the starts while its flag is set.
struct Hold(AtomicBool);

impl RefillGate for Hold {
    fn wait(&self, stop: &AtomicBool) -> bool {
        !stop.load(Ordering::Acquire)
    }
    fn hold_starts(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// While the pool's gate holds the starts no decoder takes a ready worker or starts one
/// (the caller is at its own calls of the driver); when it lets go they take theirs, one
/// after the other with the pool's gap between two, each ready at once when its turn comes.
/// The times are those the test sees a decoder ready, after its own round trip to the worker
/// (the device check), which a loaded machine stretches (120 ms seen, and 1.9 s for a whole
/// spawn): the gap is made long (2 s) beside it, so "at once" is "within half a gap".
#[test]
fn the_gate_holds_the_starts_and_handouts_keep_their_gap() {
    let mut c = config();
    c.ready_gap_ms = 2_000;
    let p = DecoderPool::new(c).unwrap();
    let gate = Arc::new(Hold(AtomicBool::new(true)));
    p.set_refill_gate(gate.clone());
    p.set_ready_workers(3);
    until(&p, "the pool did not fill", |s| s.ready == 3);
    let pids = p.ready_pids();
    let mut decs: Vec<_> = (0..3)
        .map(|i| p.spawn(&format!("held{i}")).unwrap())
        .collect();
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(400) {
        for d in &mut decs {
            let _ = d.poll(Some(Instant::now() + Duration::from_millis(5)));
            assert!(
                !d.is_ready(),
                "a worker was taken while the starts were held"
            );
        }
    }
    let s = p.ready_stats();
    assert_eq!((s.handed_out, s.found_none, s.ready), (0, 0, 3), "{s:?}");
    gate.0.store(false, Ordering::Release);
    let t = Instant::now();
    let mut at = Vec::new();
    while at.len() < 3 {
        for d in &mut decs {
            let _ = d.poll(Some(Instant::now() + Duration::from_millis(2)));
        }
        let ready = decs.iter().filter(|d| d.is_ready()).count();
        while at.len() < ready {
            at.push(t.elapsed());
        }
        assert!(t.elapsed() < Duration::from_secs(20), "{at:?}");
    }
    eprintln!("handed out at {at:?}");
    assert!(at[0] < Duration::from_millis(1_000), "{at:?}");
    assert!(
        at[1] >= Duration::from_millis(2_000) && at[2] >= Duration::from_millis(4_000),
        "{at:?}"
    );
    // the decoders have the three workers that waited, but those the pool discarded at a
    // decoder's turn (a worker that missed its device check on a loaded machine: that
    // decoder then took a worker made ready since, or started its own); each decoder has
    // one worker, handed out or started
    let s = p.ready_stats();
    let lost = discards(&s);
    let taken: Vec<i32> = decs.iter().filter_map(|d| d.worker_pid()).collect();
    let waited = taken.iter().filter(|w| pids.contains(w)).count() as u64;
    assert_eq!(
        (waited, s.handed_out + s.found_none),
        (3 - lost, 3),
        "{taken:?} of {pids:?}: {s:?}"
    );
    if lost == 0 {
        assert_eq!(s.found_none, 0, "{s:?}");
    }
}

/// The pool makes no worker ready while its gate is shut, and says that it waits; a decoder
/// that comes meanwhile starts its own worker; fewer workers wanted ends the wait, and lets
/// the newest ready ones go; the workers end with their pool.
#[test]
fn the_gate_holds_the_refill_and_the_pool_follows_its_number() {
    let p = DecoderPool::new(config()).unwrap();
    let gate = Arc::new(Gate(AtomicBool::new(false)));
    p.set_refill_gate(gate.clone());
    p.set_ready_workers(3);
    let s = until(&p, "the keeper does not wait", |s| s.waiting == 1);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!((s.ready, p.ready_stats().ready, s.wanted), (0, 0, 3));
    let mut d = p.spawn("meanwhile").unwrap();
    assert!(!d.is_ready());
    assert!(d.wait_ready(Duration::from_secs(10)));
    assert_eq!(p.ready_stats().found_none, 1);
    // none wanted: the wait ends, nothing was made ready
    p.set_ready_workers(0);
    let s = until(&p, "the wait did not end", |s| s.waiting == 0);
    assert_eq!((s.ready, s.refills), (0, 0), "{s:?}");
    // the gate opens: three, one after the other
    gate.0.store(true, Ordering::Release);
    p.set_ready_workers(3);
    until(&p, "the pool did not fill", |s| s.ready == 3);
    let pids = p.ready_pids();
    p.set_ready_workers(1);
    let s = until(&p, "the pool did not shrink", |s| {
        s.ready == 1 && s.discarded_surplus == 2
    });
    assert_eq!(s.discarded_surplus, 2, "{s:?}");
    assert_eq!(p.ready_pids(), [pids[0]]);
    drop(d);
    drop(p);
    assert!(
        pids.iter().all(|pid| !alive(*pid)),
        "a ready worker outlived its pool"
    );
}

/// A ready worker that ends while the pool's refill waits at its gate is seen then, not
/// when the gate opens: the pool says one fewer and counts the death.
#[test]
fn a_death_is_seen_while_the_refill_waits() {
    let p = DecoderPool::new(config()).unwrap();
    let gate = Arc::new(Gate(AtomicBool::new(true)));
    p.set_refill_gate(gate.clone());
    p.set_ready_workers(3);
    until(&p, "the pool did not fill", |s| s.ready == 3);
    gate.0.store(false, Ordering::Release);
    let d = p.spawn("first").unwrap();
    assert!(d.is_ready());
    until(&p, "the keeper does not wait", |s| s.waiting == 1);
    let pids = p.ready_pids();
    signal(pids[1], rustix::process::Signal::KILL);
    let s = until(&p, "the death was not seen while the gate was shut", |s| {
        s.discarded_died == 1 && s.ready == 1
    });
    assert_eq!((s.waiting, s.refills), (1, 3), "{s:?}");
    assert_eq!(p.ready_pids(), [pids[0]]);
    gate.0.store(true, Ordering::Release);
    until(&p, "the pool did not refill", |s| s.ready == 3);
}

/// More decoders than ready workers, once the pool has been full: the first take what is
/// ready and the others wait for the keeper's next worker, one after the other; none starts
/// a worker of its own. With the gate shut the pool cannot make any, and the decoders that
/// find none start their own at once.
#[test]
fn more_decoders_than_ready_workers_wait_for_the_next() {
    let p = DecoderPool::new(config()).unwrap();
    let gate = Arc::new(Gate(AtomicBool::new(true)));
    p.set_refill_gate(gate.clone());
    p.set_ready_workers(2);
    until(&p, "the pool did not fill", |s| s.ready == 2);
    let mut decs: Vec<_> = (0..5).map(|i| p.spawn(&format!("d{i}")).unwrap()).collect();
    for d in &mut decs {
        assert!(d.wait_ready(Duration::from_secs(10)), "no worker");
    }
    let s = until(&p, "no refill", |s| s.ready == 2);
    assert_eq!((s.handed_out, s.found_none), (5, 0), "{s:?}");
    // the gate shuts: the two that are ready are taken, the third decoder starts its own
    gate.0.store(false, Ordering::Release);
    let mut more: Vec<_> = (0..3).map(|i| p.spawn(&format!("m{i}")).unwrap()).collect();
    for d in &mut more {
        assert!(d.wait_ready(Duration::from_secs(10)), "no worker");
    }
    let s = p.ready_stats();
    assert_eq!((s.handed_out, s.found_none, s.ready), (7, 1, 0), "{s:?}");
}

/// A pool filled before its first decoders come (a server that is not on air yet): a worker
/// for each of them and those it keeps, made three at a time; each decoder has one at once,
/// none is started, the pool is full afterwards without making another, and the workers
/// live on after the fill (each lives with the thread that made it).
#[test]
fn a_pool_filled_ahead_has_a_worker_for_every_first_decoder() {
    let p = DecoderPool::new(config()).unwrap();
    assert_eq!(p.fill_ready(7, 3), 7);
    p.set_ready_workers(2);
    let pids = p.ready_pids();
    assert_eq!(pids.len(), 7);
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        pids.iter().all(|pid| alive(*pid)),
        "a worker ended after the fill"
    );
    let decs: Vec<_> = (0..5)
        .map(|i| {
            let d = p.spawn(&format!("first{i}")).unwrap();
            assert!(d.is_ready(), "decoder {i} has no worker");
            d
        })
        .collect();
    let s = p.ready_stats();
    assert_eq!(
        (
            s.ready,
            s.handed_out,
            s.found_none,
            s.refills,
            s.discarded_surplus
        ),
        (2, 5, 0, 7, 0),
        "{s:?}"
    );
    assert_eq!(p.ready_pids(), pids[5..]);
    drop(decs);
}

/// A worker that crashes at once, again and again: with ready workers the decoder is
/// started exactly as often as without them before its circuit opens, and takes no more
/// ready workers than that.
#[test]
fn a_crash_loop_takes_ready_workers_no_faster_than_restarts() {
    let crashing = || {
        let mut c = config();
        c.fault = Fault::CrashAfter(2);
        c.restart = RestartPolicy {
            initial_backoff_ms: 50,
            breaker_failures: 3,
            breaker_cooldown_ms: 60_000,
            ..RestartPolicy::default()
        };
        c
    };
    let run = |mut d: tb_decoder_client::Decoder| -> (usize, usize) {
        let end = Instant::now() + Duration::from_secs(20);
        let mut evs = Vec::new();
        let _ = d.try_send(tb_media::InputEvent::Streams(vec![video_stream(
            0,
            CodecId::H264,
        )]));
        let mut i = 0i64;
        loop {
            let _ = d.try_send(packet(0, i * 3000, 3000, i % 10 == 0, vec![0, 0, 0, 1, 9]));
            i += 1;
            let _ = d.poll(Some(Instant::now() + Duration::from_millis(5)));
            evs.extend(d.events());
            if evs.iter().any(|e| matches!(e, Event::CircuitOpen { .. })) {
                break;
            }
            assert!(Instant::now() < end, "the circuit did not open");
        }
        let n = |f: fn(&Event) -> bool| evs.iter().filter(|e| f(e)).count();
        (
            n(|e| matches!(e, Event::Started { .. })),
            n(|e| matches!(e, Event::Exited { .. })),
        )
    };
    let without = run(spawn(crashing()));
    let p = pool(crashing(), 6);
    let with = run(p.spawn("crashing").unwrap());
    // Compared by exits, which the circuit counts and each start ends in: a worker that
    // crashes before the decoder has seen it start is an exit without a Started event (on a
    // loaded machine the run without the pool once counted 2 starts and 3 exits).
    assert_eq!(with.1, without.1, "exits before the circuit opened");
    assert!(
        with.0 <= with.1 && without.0 <= without.1,
        "{with:?} {without:?}"
    );
    let s = p.ready_stats();
    assert_eq!(s.handed_out + s.found_none, with.1 as u64, "{s:?}");
    assert_eq!(s.handed_out, 3, "{s:?}");
    // (each of those workers was ready before it crashed: no start failed)
    assert_eq!(p.starts_failing(), None);
}

/// A worker path that is first a program that ends at once (as `tb-avworker` did on nixark
/// when its sandbox could not mount its /proc), and is then pointed at the real worker.
struct Swap {
    link: std::path::PathBuf,
    dir: std::path::PathBuf,
}

impl Swap {
    fn failing(name: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = dir(name);
        let bad = dir.join("ends-at-once");
        std::fs::write(&bad, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = dir.join("worker");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&bad, &link).unwrap();
        Swap { link, dir }
    }

    /// From now on the path is the real worker.
    fn fix(&self) {
        let tmp = self.dir.join("worker.new");
        let _ = std::fs::remove_file(&tmp);
        std::os::unix::fs::symlink(WORKER, &tmp).unwrap();
        std::fs::rename(&tmp, &self.link).unwrap();
    }
}

/// SPEC §13.4, "Decoder workers made ahead": the pool says that its workers cannot be
/// started once two starts in a row failed, and stops saying so at the next start that
/// ends well; one failure that the next start recovers from is never said.
#[test]
fn failing_starts_are_said_after_two_and_cleared_by_the_next_good_one() {
    // two failures: said; the path fixed: the keeper's next worker clears it
    let swap = Swap::failing("failing-starts");
    let p = DecoderPool::new(config_at(&swap.link)).unwrap();
    assert_eq!(p.starts_failing(), None, "nothing started yet");
    p.set_ready_workers(1);
    until(&p, "no failure", |s| s.refill_failures >= 2);
    let f = p.starts_failing().expect("two starts failed");
    assert!(f.failures >= 2, "{f:?}");
    assert!(f.since <= std::time::SystemTime::now());
    swap.fix();
    until(&p, "the pool did not fill once fixed", |s| s.ready == 1);
    assert_eq!(p.starts_failing(), None, "a start ended well");
    drop(p);
    // one failure, then the path fixed before the next start: never said
    let swap = Swap::failing("one-failure");
    let p = DecoderPool::new(config_at(&swap.link)).unwrap();
    p.set_ready_workers(1);
    until(&p, "no failure", |s| s.refill_failures >= 1);
    swap.fix();
    // (the keeper tries again 1 s after a failure)
    let end = Instant::now() + Duration::from_secs(20);
    while p.ready_stats().ready < 1 {
        assert_eq!(p.starts_failing(), None, "one failure was said");
        assert!(Instant::now() < end, "the pool did not fill");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(p.ready_stats().refill_failures, 1);
    assert_eq!(p.starts_failing(), None);
}

/// The same for the workers a decoder starts for itself (`ready_workers = 0`): its worker
/// ends before it is ready, again and again, and the pool says so; once the path is fixed,
/// the decoder's next worker says `Ready` and the pool stops saying so.
#[test]
fn failing_starts_on_demand_are_said_and_cleared() {
    let swap = Swap::failing("failing-on-demand");
    let mut c = config_at(&swap.link);
    // (no open circuit in the test's time)
    c.restart = RestartPolicy {
        initial_backoff_ms: 50,
        max_backoff_ms: 200,
        breaker_failures: 1_000,
        ..RestartPolicy::default()
    };
    let p = DecoderPool::new(c).unwrap();
    let mut d = p.spawn("in").unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    while p.starts_failing().is_none() {
        assert!(!d.wait_ready(Duration::from_millis(20)));
        assert!(Instant::now() < end, "never said");
    }
    let f = p.starts_failing().unwrap();
    assert!(f.last_error.contains("the worker"), "{f:?}");
    swap.fix();
    assert!(
        d.wait_ready(Duration::from_secs(20)),
        "the fixed worker is not ready"
    );
    assert_eq!(p.starts_failing(), None);
    assert_eq!(p.ready_stats().found_none, 0, "(no pool kept: not counted)");
}

fn config_at(worker: &std::path::Path) -> tb_decoder_client::PoolConfig {
    let mut c = config();
    c.worker = worker.to_owned();
    c
}

/// Under the strict policy a worker made ahead has every layer, as one started for its
/// input has, while it waits and when it is a decoder's.
#[test]
fn a_worker_made_ahead_is_as_confined_as_any() {
    let mut c = tb_decoder_client::PoolConfig::new(WORKER);
    c.sandbox.set_stderr(tb_sandbox::Stderr::Inherit);
    let p = match DecoderPool::new(c) {
        Ok(p) => p,
        Err(e) => {
            let why = format!("SKIPPED: the strict sandbox is not available here: {e}");
            assert!(
                std::env::var_os("TB_ALLOW_SKIP").is_some(),
                "this test cannot run here: {why} (TB_ALLOW_SKIP=1 lets it skip)"
            );
            eprintln!("SKIPPED, NOT A PASS: {why}");
            return;
        }
    };
    p.set_ready_workers(1);
    until(&p, "the pool did not fill", |s| s.ready == 1);
    let pid = p.ready_pids()[0];
    let d = p.spawn("strict").unwrap();
    assert!(d.is_ready());
    assert_eq!(d.worker_pid(), Some(pid));
    let conf = d.confinement().cloned().unwrap();
    eprintln!("confinement: {conf}");
    for l in tb_sandbox::Layer::ALL {
        assert!(conf.satisfied(l), "{l:?} missing: {conf}");
    }
    assert_eq!(conf.get(tb_sandbox::Layer::Seccomp).unwrap().detail, 2);
}
