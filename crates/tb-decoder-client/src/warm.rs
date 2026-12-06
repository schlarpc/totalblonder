//! Workers made ahead (SPEC §13.4, "Decoder workers made ahead").
//!
//! A worker's start is the costly part of its life, and on an NVIDIA card it costs the
//! others: while a process makes its CUDA context the card serves every other context late
//! (STATUS §1.6v, §1.6x). So no context is made at the moment an input needs a decoder. A
//! pool keeps workers that are as far along as a worker can be without knowing its input:
//! the process made and confined, its `Hello` read, `Configure` sent with its input ring,
//! the hardware device opened, the system-call filter on, `Ready` said, the confinement
//! report checked, and the device used once (the check below, whose first time is slow). Such a worker is the same for any input of the pool, and a decoder that
//! needs a worker takes one and has it at once.
//!
//! - **One at a time, when the card is free.** One thread (the keeper) makes the workers,
//!   one after the other. Before it sends `Configure`, which is what makes the worker open
//!   its device, it asks the pool's [`RefillGate`], which waits until the caller says that
//!   a device may be opened now without cost to anything on air. Until then the worker is a
//!   confined process that has opened nothing. A pool that is low while its refill waits
//!   says so ([`ReadyStats::waiting`]).
//! - **Never used twice.** A worker that has been handed to a decoder is that decoder's
//!   until it ends. Nothing comes back to the pool.
//! - **Checked when handed out.** A ready worker may have idled for hours. When it is taken
//!   its exit is looked for (its pidfd), and it is asked to do a little work on its device
//!   (`ToWorker::CardCheck`); one that has ended, does not answer in [`CHECK_MS`] or says
//!   that its device does not answer is discarded and the next one is tried. With none left
//!   the decoder starts a worker as it always did. The keeper also looks for the exits of
//!   the workers that wait, once a second, and replaces those that died.
//! - **More decoders than ready workers.** The decoders that find none wait for the keeper's
//!   next worker while it is making one ([`TRICKLE_MS`] at most), each taking the next as
//!   it is ready, so the devices are still opened one at a time. While the keeper waits
//!   for its gate, or cannot make workers, or before the pool has been full once (a
//!   start: every input wants a worker at once), a decoder that finds none starts its own,
//!   as without a pool.
//! - **A pool's workers are of its settings.** They are made from the pool's
//!   [`crate::PoolConfig`], which does not change: a caller whose settings change makes a
//!   new pool, and the old pool's ready workers end with it.
//!
//! A decoder takes a worker only when its supervisor says to start one, so a worker that
//! crashes again and again takes ready workers no faster than it was restarted before, and
//! the circuit breaker stops both.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use rustix::fd::{AsFd, OwnedFd};
use rustix::io::Errno;
use tb_decoder_proto::wire::{Configure, FromWorker, HwDecode, MAX_MESSAGE, ToWorker};
use tb_sandbox::shm::Mapping;
use tb_sandbox::{Confinement, Layer};

use crate::{PoolConfig, worker_policy};

/// Milliseconds a ready worker has to answer `CardCheck` when it is handed out. The check
/// is half a millisecond of work; a worker that takes this long is not one to give an input.
pub const CHECK_MS: u64 = 250;

/// Milliseconds a decoder that found no ready worker waits for the keeper's next one, while
/// the keeper is making workers, before it starts its own.
pub const TRICKLE_MS: u64 = 20_000;

/// The most ready workers a pool keeps.
pub const MAX_READY: usize = 64;

/// Failed worker starts in a row from which a pool says that its workers cannot be started
/// ([`crate::DecoderPool::starts_failing`]). One failure that the next start recovers from
/// is not reported: the next start comes 1 s later from the keeper, 100 ms later (the first
/// restart's backoff) from a decoder, so a start that cannot succeed is reported that much
/// later. A failure after which nothing starts again (a decoder's fatal one) is reported at
/// once.
pub const FAILING_AFTER: u64 = 2;

/// A pool's worker starts fail ([`crate::DecoderPool::starts_failing`]): every start since
/// `since` failed, the last of them for `last_error`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartsFailing {
    /// When the first failure of the run came.
    pub since: SystemTime,
    /// Failed starts in a row.
    pub failures: u64,
    /// Why the last one failed.
    pub last_error: String,
}

/// What a pool's worker starts have come to: those made ahead, and those a decoder makes
/// for itself. A start ends well when its worker has said `Ready` (and, made ahead, has
/// passed its first check) with the confinement required; it fails when the worker cannot
/// be made, ends before it is ready, or is not confined as required.
#[derive(Debug, Default)]
pub(crate) struct Starts {
    /// Failed starts since the last that ended well.
    failures: u64,
    /// When the first of them failed.
    since: Option<SystemTime>,
    last_error: String,
    /// The last failure is not tried again by its starter.
    last_final: bool,
}

impl Starts {
    /// A start ended well: the run of failures, if any, is over.
    pub(crate) fn ok(&mut self) {
        *self = Self::default();
    }

    /// A start failed for `why`, at `now`; `final_`: its starter does not try again.
    pub(crate) fn failed(&mut self, why: &str, final_: bool, now: SystemTime) {
        if self.failures == 0 {
            self.since = Some(now);
        }
        self.failures += 1;
        why.clone_into(&mut self.last_error);
        self.last_final = final_;
    }

    /// The run of failures, once it counts ([`FAILING_AFTER`]).
    pub(crate) fn failing(&self) -> Option<StartsFailing> {
        let counts = self.failures >= FAILING_AFTER || (self.failures > 0 && self.last_final);
        if !counts {
            return None;
        }
        Some(StartsFailing {
            since: self.since?,
            failures: self.failures,
            last_error: self.last_error.clone(),
        })
    }
}

/// Says when a worker may open its hardware device.
///
/// The keeper calls [`RefillGate::wait`] with a worker started and confined, before the
/// message that makes it open its device. The call returns `true` when the device may be
/// opened now, or `false` when `stop` was set while it waited (the pool is going, or wants
/// fewer workers). It may wait as long as it must: the pool then stays low, and says so.
pub trait RefillGate: Send + Sync {
    /// Waits until a device may be opened; `false`: `stop` was set first.
    fn wait(&self, stop: &AtomicBool) -> bool;

    /// Whether the decoders are to wait now before they take a ready worker or start one:
    /// the caller is making calls of the driver of its own that a worker's first calls (its
    /// decoder's making) would hold up. A decoder asks at each of its polls, and waits
    /// [`TRICKLE_MS`] at most.
    fn hold_starts(&self) -> bool {
        false
    }

    /// A worker of the pool is about to open its device, or one that waited ready is let
    /// go (it ended, was unfit when it was handed out, or is one too many): its device
    /// context is being made or taken down in the driver from now, for a second or so. For
    /// a caller that keeps its own calls of the driver away from such times.
    fn context_event(&self) {}
}

/// The gate of a pool nobody gave one: a device may be opened at any time.
#[derive(Debug, Default)]
pub struct AlwaysFree;

impl RefillGate for AlwaysFree {
    fn wait(&self, stop: &AtomicBool) -> bool {
        !stop.load(Ordering::Acquire)
    }
}

/// Why a ready worker was not handed to an input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Discard {
    /// Its process had ended while it waited.
    Died,
    /// It did not answer the check of its device in [`CHECK_MS`], or answered something else.
    NoAnswer,
    /// It said that its device does not answer.
    DeviceLost,
    /// The pool wants fewer workers than it has, or is going (its settings changed).
    Surplus,
}

/// What a pool of ready workers has done, and has now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReadyStats {
    /// Workers ready now.
    pub ready: u64,
    /// Workers the pool is to keep ready.
    pub wanted: u64,
    /// The keeper has a worker started and waits for the gate to let it open its device (1)
    /// or not (0).
    pub waiting: u64,
    /// Workers made ready since the pool began.
    pub refills: u64,
    /// Workers that could not be made ready (the start failed or timed out).
    pub refill_failures: u64,
    /// Workers handed to decoders.
    pub handed_out: u64,
    /// Decoders that needed a worker and found none ready: started as before.
    pub found_none: u64,
    /// Discarded: ended while waiting.
    pub discarded_died: u64,
    /// Discarded: no answer to the device check.
    pub discarded_no_answer: u64,
    /// Discarded: the device did not answer.
    pub discarded_device_lost: u64,
    /// Discarded: more than wanted, or the pool ended.
    pub discarded_surplus: u64,
}

#[derive(Debug, Default)]
struct Counters {
    waiting: AtomicU64,
    refills: AtomicU64,
    refill_failures: AtomicU64,
    handed_out: AtomicU64,
    found_none: AtomicU64,
    died: AtomicU64,
    no_answer: AtomicU64,
    device_lost: AtomicU64,
    surplus: AtomicU64,
}

/// A worker made ahead: started, confined, configured, its device open, `Ready` said.
pub(crate) struct Ready {
    pub child: tb_sandbox::Child,
    /// The parent's end of its socket (blocking, as the keeper left it).
    pub sock: OwnedFd,
    /// Its input ring, mapped (the worker has the memfd).
    pub ring_map: Mapping,
    /// What its sandbox reported, checked against the policy.
    pub confinement: Confinement,
    /// When it said `Ready`.
    pub since: Instant,
    /// Its name (its `argv[1]`).
    pub name: String,
}

#[derive(Default)]
struct State {
    ready: VecDeque<Ready>,
    wanted: usize,
    gate: Option<Arc<dyn RefillGate>>,
    stop: bool,
    /// Workers started, for their names.
    made: u64,
    /// The pool has had every worker it was to keep, once: its start is over.
    filled_once: bool,
    /// No ready worker is handed out before this ([`PoolConfig::ready_gap_ms`] after the
    /// last one).
    next_take: Option<Instant>,
    /// Ready workers the pool may have beyond `wanted`: those [`Warm::prefill`] made for the
    /// decoders that are about to come, less one for each worker taken since.
    over: usize,
    /// The last worker could not be made ready.
    failing: bool,
}

struct Shared {
    cfg: Arc<PoolConfig>,
    state: Mutex<State>,
    wake: Condvar,
    /// Set when the keeper must give up a wait in the gate: the pool is going, or wants no
    /// more workers than it has.
    stop_wait: AtomicBool,
    n: Counters,
    /// The pool's starts, ahead and on demand.
    starts: Mutex<Starts>,
}

/// The ready workers of a pool, and the thread that makes them. Dropped with the last copy
/// of the pool: the thread ends and the workers with it.
pub(crate) struct Warm {
    shared: Arc<Shared>,
    keeper: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// The threads of [`Warm::prefill`]: each lives as long as the pool, because the
    /// workers it made end with it.
    makers: Mutex<Vec<std::thread::JoinHandle<()>>>,
}

impl std::fmt::Debug for Warm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Warm")
            .field("stats", &self.stats())
            .finish()
    }
}

impl Warm {
    pub fn new(cfg: Arc<PoolConfig>) -> Self {
        Self {
            shared: Arc::new(Shared {
                cfg,
                state: Mutex::default(),
                wake: Condvar::new(),
                stop_wait: AtomicBool::new(false),
                n: Counters::default(),
                starts: Mutex::default(),
            }),
            keeper: Mutex::new(None),
            makers: Mutex::default(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.shared.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// How many workers to keep ready (at most [`MAX_READY`]); the keeper thread starts with
    /// the first number above 0. Fewer than there are: the newest go.
    pub fn set_wanted(&self, wanted: usize) {
        let wanted = wanted.min(MAX_READY);
        let mut st = self.lock();
        // (workers made before the number was known count toward it)
        st.over = st.over.saturating_sub(wanted.saturating_sub(st.wanted));
        st.wanted = wanted;
        // a wait in the gate for a worker nobody wants any more ends
        self.shared
            .stop_wait
            .store(st.ready.len() >= wanted, Ordering::Release);
        drop(st);
        self.shared.wake.notify_all();
        if wanted > 0 {
            let mut k = self.keeper.lock().unwrap_or_else(|e| e.into_inner());
            if k.is_none() {
                let shared = Arc::clone(&self.shared);
                *k = std::thread::Builder::new()
                    .name("decoder-ready".into())
                    .spawn(move || keeper(&shared))
                    .ok();
            }
        }
    }

    /// Makes `target` workers ready now, `at_once` at a time, without asking the gate, and
    /// returns when they are (how many: fewer if a worker could not be made). For a caller
    /// that is not on air yet: its first decoders then find a worker each, and the pool is
    /// full when it goes on air. The workers beyond the number the pool is to keep are kept
    /// until decoders have taken as many.
    pub fn prefill(&self, target: usize, at_once: usize) -> usize {
        /// What the makers of one fill share: workers still to make, made, makers at work.
        struct Fill {
            left: std::sync::atomic::AtomicUsize,
            made: std::sync::atomic::AtomicUsize,
            busy: Mutex<usize>,
            done: Condvar,
        }
        let threads = at_once.clamp(1, 8);
        let fill = Arc::new(Fill {
            left: std::sync::atomic::AtomicUsize::new(target),
            made: std::sync::atomic::AtomicUsize::new(0),
            busy: Mutex::new(threads),
            done: Condvar::new(),
        });
        {
            let mut st = self.lock();
            st.over = target.saturating_sub(st.wanted);
        }
        let mut makers = self.makers.lock().unwrap_or_else(|e| e.into_inner());
        for k in 0..threads {
            let unstarted = Arc::clone(&fill);
            let (shared, fill) = (Arc::clone(&self.shared), Arc::clone(&fill));
            let spawned = std::thread::Builder::new()
                .name(format!("decoder-ready-{k}"))
                .spawn(move || {
                    while fill
                        .left
                        .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
                        .is_ok()
                    {
                        let name = {
                            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                            st.made += 1;
                            format!("ready-{}", st.made)
                        };
                        match make_ready(&shared, &name, &AlwaysFree) {
                            Ok(Some(r)) => {
                                shared.start_ok();
                                shared.n.refills.fetch_add(1, Ordering::Relaxed);
                                fill.made.fetch_add(1, Ordering::Relaxed);
                                let mut st =
                                    shared.state.lock().unwrap_or_else(|e| e.into_inner());
                                st.ready.push_back(r);
                            }
                            Ok(None) => break,
                            Err(e) => {
                                shared.start_failed(&e, false);
                                shared.n.refill_failures.fetch_add(1, Ordering::Relaxed);
                                tracing::error!(worker = %name, error = %e, "a decoder worker could not be made ready ahead");
                                break;
                            }
                        }
                    }
                    *fill.busy.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
                    fill.done.notify_all();
                    // A sandboxed child ends with the thread that made it: this thread
                    // stays, doing nothing, for as long as the pool does.
                    let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                    while !st.stop {
                        st = shared.wake.wait(st).unwrap_or_else(|e| e.into_inner());
                    }
                });
            match spawned {
                Ok(h) => makers.push(h),
                Err(_) => *unstarted.busy.lock().unwrap_or_else(|e| e.into_inner()) -= 1,
            }
        }
        drop(makers);
        let mut busy = fill.busy.lock().unwrap_or_else(|e| e.into_inner());
        while *busy > 0 {
            busy = fill.done.wait(busy).unwrap_or_else(|e| e.into_inner());
        }
        drop(busy);
        let mut st = self.lock();
        st.filled_once = true;
        // (what could not be made is not owed)
        st.over = st.over.min(st.ready.len());
        fill.made.load(Ordering::Relaxed)
    }

    /// The gate the keeper asks before a worker opens its device.
    pub fn set_gate(&self, gate: Arc<dyn RefillGate>) {
        self.lock().gate = Some(gate);
    }

    /// The oldest ready worker, if there is one.
    pub fn take(&self) -> Option<Ready> {
        let mut st = self.lock();
        let r = st.ready.pop_front();
        if r.is_some() {
            st.over = st.over.saturating_sub(1);
            st.next_take =
                Some(Instant::now() + Duration::from_millis(self.shared.cfg.ready_gap_ms));
        }
        drop(st);
        if r.is_some() {
            self.shared.wake.notify_all();
        }
        r
    }

    /// Whether a decoder is to wait at this poll before it takes or starts a worker: the
    /// pool's gate holds the starts ([`RefillGate::hold_starts`]), or a ready worker was
    /// handed out less than [`PoolConfig::ready_gap_ms`] ago and another waits (the workers'
    /// first calls of the driver, each decoder's making, then come one after the other and
    /// leave the driver time for the caller's own).
    pub fn held(&self) -> bool {
        let st = self.lock();
        let gap = !st.ready.is_empty() && st.next_take.is_some_and(|t| Instant::now() < t);
        let gate = st.gate.clone();
        drop(st);
        gap || gate.is_some_and(|g| g.hold_starts())
    }

    /// Whether a worker is on its way for a decoder that found none: the pool is past its
    /// start (it has been full once), is to keep workers, and its keeper is making them now
    /// (it does not wait for its gate, and its last worker did not fail). The decoder then
    /// waits for the next one instead of starting its own, so that no two devices are
    /// opened at once and none against the gate.
    pub fn trickling(&self) -> bool {
        let st = self.lock();
        st.wanted > 0
            && st.filled_once
            && !st.stop
            && !st.failing
            && self.shared.n.waiting.load(Ordering::Relaxed) == 0
    }

    /// A decoder starts a worker of its own: counted when the pool is to keep workers (it
    /// had none fit for it).
    pub fn found_none(&self) {
        if self.lock().wanted > 0 {
            self.shared.n.found_none.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// A worker taken was given to a decoder.
    pub fn handed_out(&self) {
        self.shared.n.handed_out.fetch_add(1, Ordering::Relaxed);
    }

    /// A worker taken was not fit to be given to a decoder (the caller drops it, which
    /// kills it).
    pub fn discarded(&self, why: Discard) {
        self.shared.discarded(why);
    }

    /// The ready workers' process ids, oldest first.
    pub fn pids(&self) -> Vec<i32> {
        self.lock().ready.iter().map(|r| r.child.pid()).collect()
    }

    /// A worker a decoder started for itself said `Ready` with the confinement required.
    pub fn start_ok(&self) {
        self.shared.start_ok();
    }

    /// A worker a decoder started for itself could not be made, ended before it was ready,
    /// or is not confined as required; `final_`: the decoder does not try again.
    pub fn start_failed(&self, why: &str, final_: bool) {
        self.shared.start_failed(why, final_);
    }

    /// The pool's worker starts fail ([`FAILING_AFTER`]).
    pub fn starts_failing(&self) -> Option<StartsFailing> {
        self.shared.starts().failing()
    }

    pub fn stats(&self) -> ReadyStats {
        let (ready, wanted) = {
            let st = self.lock();
            (st.ready.len() as u64, st.wanted as u64)
        };
        let n = &self.shared.n;
        let get = |a: &AtomicU64| a.load(Ordering::Relaxed);
        ReadyStats {
            ready,
            wanted,
            waiting: get(&n.waiting),
            refills: get(&n.refills),
            refill_failures: get(&n.refill_failures),
            handed_out: get(&n.handed_out),
            found_none: get(&n.found_none),
            discarded_died: get(&n.died),
            discarded_no_answer: get(&n.no_answer),
            discarded_device_lost: get(&n.device_lost),
            discarded_surplus: get(&n.surplus),
        }
    }
}

impl Drop for Warm {
    fn drop(&mut self) {
        {
            let mut st = self.lock();
            st.stop = true;
            st.wanted = 0;
        }
        self.shared.stop_wait.store(true, Ordering::Release);
        self.shared.wake.notify_all();
        let k = self.keeper.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(k) = k {
            let _ = k.join();
        }
        let makers = std::mem::take(&mut *self.makers.lock().unwrap_or_else(|e| e.into_inner()));
        for m in makers {
            let _ = m.join();
        }
    }
}

impl Shared {
    fn starts(&self) -> std::sync::MutexGuard<'_, Starts> {
        self.starts.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn start_ok(&self) {
        self.starts().ok();
    }

    fn start_failed(&self, why: &str, final_: bool) {
        self.starts().failed(why, final_, SystemTime::now());
    }

    fn discarded(&self, why: Discard) {
        let gate = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gate
            .clone();
        if let Some(g) = gate {
            g.context_event();
        }
        self.count(why);
    }

    fn count(&self, why: Discard) {
        let n = match why {
            Discard::Died => &self.n.died,
            Discard::NoAnswer => &self.n.no_answer,
            Discard::DeviceLost => &self.n.device_lost,
            Discard::Surplus => &self.n.surplus,
        };
        n.fetch_add(1, Ordering::Relaxed);
    }
}

/// Takes out the workers that ended while they waited ready (their exit is seen on their
/// pidfd), and counts them.
fn reap(shared: &Shared, st: &mut State) {
    let mut i = 0;
    while i < st.ready.len() {
        let ended = st
            .ready
            .get_mut(i)
            .is_some_and(|r| !matches!(r.child.try_wait(), Ok(None)));
        if ended {
            if let Some(r) = st.ready.remove(i) {
                tracing::warn!(worker = %r.name, "a ready decoder worker ended while it waited: replaced");
            }
            // (its context went with it: said as for any worker let go; the gate's
            // answer to this asks nothing of the pool)
            if let Some(g) = &st.gate {
                g.context_event();
            }
            shared.count(Discard::Died);
        } else {
            i += 1;
        }
    }
}

/// How long the keeper sleeps between two looks at the waiting workers' exits.
const LOOK: Duration = Duration::from_secs(1);

/// The keeper: makes workers one at a time while the pool has fewer than it wants, lets the
/// newest go when it has more, and replaces those that end while they wait.
fn keeper(shared: &Shared) {
    // after a worker that could not be made ready the next is tried later, and later still
    // after each failure in a row (a worker binary that cannot start is not started without
    // end): 1 s, 2 s, ... 32 s
    let mut failures = 0u32;
    let mut not_before = Instant::now();
    loop {
        let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        reap(shared, &mut st);
        // more than wanted: the newest go (and all of them when the pool goes)
        let mut surplus = Vec::new();
        while st.ready.len() > st.wanted + st.over {
            surplus.extend(st.ready.pop_back());
        }
        if st.stop {
            surplus.extend(st.ready.drain(..));
        }
        let stop = st.stop;
        let make = !stop && st.ready.len() < st.wanted && Instant::now() >= not_before;
        let gate = st.gate.clone();
        if make {
            // (a wait in the gate is given up only for what happens from here on)
            shared.stop_wait.store(false, Ordering::Release);
        }
        st.made += u64::from(make);
        let name = format!("ready-{}", st.made);
        if !make && !stop && surplus.is_empty() {
            let wait = if st.ready.len() < st.wanted {
                not_before
                    .saturating_duration_since(Instant::now())
                    .min(LOOK)
            } else {
                LOOK
            };
            let _unused = shared.wake.wait_timeout(st, wait);
            continue;
        }
        drop(st);
        for r in surplus {
            shared.discarded(Discard::Surplus);
            // (the worker is killed and reaped here, on this thread)
            drop(r);
        }
        if stop {
            return;
        }
        if !make {
            continue;
        }
        let gate = gate.unwrap_or_else(|| Arc::new(AlwaysFree));
        match make_ready(shared, &name, &*gate) {
            Ok(Some(r)) => {
                failures = 0;
                shared.start_ok();
                shared.n.refills.fetch_add(1, Ordering::Relaxed);
                tracing::info!(worker = %r.name, confinement = %r.confinement, "decoder worker ready ahead of its input");
                let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                st.ready.push_back(r);
                st.failing = false;
                st.filled_once |= st.ready.len() >= st.wanted;
                drop(st);
                shared.wake.notify_all();
            }
            // the pool stopped wanting it while it waited for the gate
            Ok(None) => {}
            Err(e) => {
                failures = (failures + 1).min(6);
                shared.start_failed(&e, false);
                shared.n.refill_failures.fetch_add(1, Ordering::Relaxed);
                shared
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .failing = true;
                let wait = Duration::from_secs(1 << (failures - 1));
                not_before = Instant::now() + wait;
                tracing::error!(worker = %name, error = %e, again_in_s = wait.as_secs(), "a decoder worker could not be made ready ahead");
            }
        }
    }
}

/// The next message of a worker that is being made ready, within what is left until `end`.
fn next(sock: &OwnedFd, buf: &mut [u8], end: Instant, what: &str) -> Result<FromWorker, String> {
    loop {
        let left = end.saturating_duration_since(Instant::now());
        let ts = rustix::time::Timespec {
            tv_sec: left.as_secs() as i64,
            tv_nsec: i64::from(left.subsec_nanos()),
        };
        let mut p = [rustix::event::PollFd::new(
            sock,
            rustix::event::PollFlags::IN,
        )];
        match rustix::event::poll(&mut p, Some(&ts)) {
            Ok(0) => return Err(format!("no {what} in time")),
            Ok(_) => {}
            Err(Errno::INTR) => continue,
            Err(e) => return Err(format!("poll: {e}")),
        }
        let r = tb_sandbox::ipc::recv(sock.as_fd(), buf, true)
            .map_err(|e| format!("recv: {e}"))?
            .ok_or_else(|| format!("the worker ended before its {what}"))?;
        return FromWorker::decode(buf.get(..r.len).unwrap_or(&[]))
            .map_err(|e| format!("its {what} does not decode: {e}"));
    }
}

/// Makes one worker ready. `Ok(None)`: the gate's wait was stopped (the worker made so far
/// is let go).
fn make_ready(shared: &Shared, name: &str, gate: &dyn RefillGate) -> Result<Option<Ready>, String> {
    let cfg = &*shared.cfg;
    let sys = |what: &'static str| move |e: Errno| format!("{what}: {e}");
    let (ours, theirs) = tb_sandbox::ipc::pair().map_err(sys("socketpair"))?;
    let ring_fd = tb_sandbox::shm::create(c"tb-input-ring", cfg.input_ring_bytes)
        .map_err(sys("the input ring"))?;
    let len = usize::try_from(cfg.input_ring_bytes).map_err(|_| "the input ring's size")?;
    let ring_map = Mapping::map(&ring_fd, len, true).map_err(sys("mapping the input ring"))?;
    tb_sandbox::shm::seal(ring_fd.as_fd(), true).map_err(sys("sealing the input ring"))?;
    let policy = worker_policy(cfg, 1);
    let mut cmd = crate::worker_command(cfg);
    cmd.arg(name);
    let mut child = tb_sandbox::spawn(&cmd, theirs, &policy).map_err(|e| e.to_string())?;
    let startup = Duration::from_millis(cfg.watchdog.startup_ms);
    let mut buf = vec![0u8; MAX_MESSAGE];
    if !matches!(
        next(&ours, &mut buf, Instant::now() + startup, "Hello")?,
        FromWorker::Hello { .. }
    ) {
        return Err("the worker did not say Hello".into());
    }
    // The worker is a confined process that has opened nothing. What comes next makes it
    // open its device: only when the caller says that this costs nothing on air.
    // (the wait may be long: the workers that end meanwhile are still seen, by this thread,
    // while another one asks the gate; a gate that answers at once is not a wait)
    let go = std::thread::scope(|s| {
        let asked = s.spawn(|| gate.wait(&shared.stop_wait));
        let began = Instant::now();
        let mut looked = began;
        while !asked.is_finished() {
            std::thread::sleep(Duration::from_millis(1));
            if began.elapsed() >= Duration::from_millis(5) {
                shared.n.waiting.store(1, Ordering::Relaxed);
            }
            if looked.elapsed() >= LOOK {
                looked = Instant::now();
                reap(
                    shared,
                    &mut shared.state.lock().unwrap_or_else(|e| e.into_inner()),
                );
            }
        }
        asked.join().unwrap_or(false)
    });
    shared.n.waiting.store(0, Ordering::Relaxed);
    if !go {
        return Ok(None);
    }
    gate.context_event();
    let mut msg = Vec::new();
    ToWorker::Configure(ready_configure(cfg))
        .encode(&mut msg)
        .map_err(|e| format!("Configure: {e}"))?;
    tb_sandbox::ipc::send(ours.as_fd(), &msg, Some(ring_fd.as_fd()), false)
        .map_err(sys("sending Configure"))?;
    if !matches!(
        next(&ours, &mut buf, Instant::now() + startup, "Ready")?,
        FromWorker::Ready
    ) {
        return Err("the worker did not say Ready".into());
    }
    child.finish_reports(Duration::from_millis(200));
    let confinement = child.confinement().clone();
    let missing = confinement.missing(cfg.sandbox.policy().required());
    if !missing.is_empty() {
        return Err(format!(
            "required confinement missing: {missing:?} (have: {confinement})"
        ));
    }
    if Layer::ALL.iter().any(|l| !confinement.satisfied(*l)) {
        tracing::warn!(worker = name, %confinement, "a decoder worker is ready ahead with REDUCED confinement");
    }
    let mut r = Ready {
        child,
        sock: ours,
        ring_map,
        confinement,
        since: Instant::now(),
        name: name.to_owned(),
    };
    // Its device's first use, now and not when an input takes it: on an NVIDIA card the
    // first call that uses a new context takes the driver 90 ms, in a part of it that
    // serves one process at a time (sixteen workers handed out together made the server's
    // own call of the driver wait 250 ms and a tick 140 ms long, STATUS §1.6x). The check
    // when it is handed out is then the work alone.
    match check_within(&mut r, startup) {
        Ok(()) => Ok(Some(r)),
        Err(why) => Err(format!("its device's first check: {why:?}")),
    }
}

/// The `Configure` of a worker made ahead: the pool's settings, and device slots for any
/// input (a decoder without device memory denies the pools its worker asks for, as one
/// whose region has not come yet does).
pub(crate) fn ready_configure(cfg: &PoolConfig) -> Configure {
    Configure {
        input_ring_len: cfg.input_ring_bytes,
        threads: cfg.threads,
        hw: cfg.hw,
        seccomp: cfg.sandbox.seccomp(),
        video_slots: cfg.video_slots,
        audio_slots: cfg.audio_slots,
        device_slots: match cfg.hw {
            HwDecode::Vaapi | HwDecode::Cuda => cfg.device_slots,
            HwDecode::Off => 0,
        },
        slot_wait_ms: cfg.slot_wait_ms,
        max_frame_bytes: cfg.limits.max_frame_bytes,
        fault: cfg.fault,
    }
}

/// Asks a ready worker whether its device answers, and waits for the answer for
/// [`CHECK_MS`]. `Err`: why it is not fit to be handed out.
pub(crate) fn check(r: &mut Ready) -> Result<(), Discard> {
    check_within(r, Duration::from_millis(CHECK_MS))
}

/// [`check`] with the time the worker has to answer.
fn check_within(r: &mut Ready, within: Duration) -> Result<(), Discard> {
    if !matches!(r.child.try_wait(), Ok(None)) {
        return Err(Discard::Died);
    }
    let seq = r.since.elapsed().as_nanos() as u64 | 1;
    let mut msg = Vec::new();
    let ask = ToWorker::CardCheck { seq };
    if ask.encode(&mut msg).is_err()
        || tb_sandbox::ipc::send(r.sock.as_fd(), &msg, None, false).is_err()
    {
        return Err(Discard::Died);
    }
    let mut buf = vec![0u8; MAX_MESSAGE];
    let end = Instant::now() + within;
    match next(&r.sock, &mut buf, end, "CardChecked") {
        Ok(FromWorker::CardChecked { seq: s, ok }) if s == seq => {
            if ok {
                Ok(())
            } else {
                Err(Discard::DeviceLost)
            }
        }
        _ if !matches!(r.child.try_wait(), Ok(None)) => Err(Discard::Died),
        _ => Err(Discard::NoAnswer),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both directions of the rule: a run of [`FAILING_AFTER`] failures counts, from the
    /// time of its first, with its last error; one failure that the next start recovers
    /// from does not; a start that ends well ends the run; a failure after which nothing is
    /// tried again counts at once; no start at all is no failure.
    #[test]
    fn starts_fail_after_two_in_a_row_and_clear_on_the_next_good_one() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_780_000_000);
        let t1 = t0 + Duration::from_secs(32);
        let mut s = Starts::default();
        assert_eq!(s.failing(), None, "no start: not failing");
        s.ok();
        assert_eq!(s.failing(), None);
        // one failure, then a start that ends well: never reported
        s.failed("the worker ended before its Hello", false, t0);
        assert_eq!(s.failing(), None, "one failure is not reported");
        s.ok();
        assert_eq!(s.failing(), None);
        // two in a row: reported, from the first
        s.failed("the worker ended before its Hello", false, t0);
        s.failed("no Hello in time", false, t1);
        assert_eq!(
            s.failing(),
            Some(StartsFailing {
                since: t0,
                failures: 2,
                last_error: "no Hello in time".into(),
            })
        );
        s.failed("no Hello in time", false, t1 + Duration::from_secs(32));
        assert_eq!(s.failing().map(|f| (f.since, f.failures)), Some((t0, 3)));
        // the next start that ends well clears it, and a new run starts from its own first
        s.ok();
        assert_eq!(s.failing(), None);
        s.failed("x", false, t1);
        assert_eq!(s.failing(), None);
        s.failed("y", false, t1 + Duration::from_secs(1));
        assert_eq!(s.failing().map(|f| f.since), Some(t1));
        // a failure after which its starter does not try again counts at once
        s.ok();
        s.failed("required confinement missing", true, t1);
        assert_eq!(s.failing().map(|f| f.failures), Some(1));
        s.ok();
        assert_eq!(s.failing(), None);
    }
}
