//! The decoder workers made ahead, the server's side (SPEC §13.4, "Decoder workers made
//! ahead"): how many the decoder pool keeps ready, when it may make one, and what it says.
//!
//! The pool itself is `tb_decoder_client`'s. Here are:
//!
//! - **The number.** `[tuning.decode] ready_workers`, which a reload changes in place, less
//!   the workers the card's account has taken back ([`ReadyWorkers::give_up`]: a ready
//!   worker holds a context on the card, and goes before any input leaves the card).
//! - **The gate** ([`CardGate`]). While a process makes a CUDA context the card's compute
//!   engine is shared with it for about 25 ms, and a tick of the hub that falls in that time
//!   ends later than it would have: by up to 11 ms beside twelve decoders, by up to 24 ms
//!   beside 28 (STATUS §1.6x). The video hub tells the gate the length of each tick it
//!   works at; the gate lets a worker open its device only while every tick of the last
//!   seconds would still have ended before its deadline had it been that much longer, and
//!   otherwise holds the refill and says that it does. (At a start the workers are made
//!   before the plant goes on air, `runtime::decoders_ahead`: the gate has no part in it.)
//! - **The series** `decoder_ready_*` and `decoder_workers_failing` (SERVER §4), and the
//!   reason `/healthz` gives while no decoder worker can be started ([`ReadyWorkers::health`]).

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tb_decoder_client::{DecoderPool, ReadyStats, RefillGate, StartsFailing};

use crate::control::{Registry, Value};

/// The most a tick ends later because a process makes a context on the card meanwhile,
/// microseconds: the card's compute engine is shared with that process for about this long
/// (measured on an RTX 2000 Ada: at most 24.2 ms, beside 28 decoders; STATUS §1.6x).
pub const SHARED_US: u64 = 25_000;

/// What a tick ends later for each decoder that works on the card meanwhile, microseconds,
/// while that is less than [`SHARED_US`] (measured: at most 10.7 ms beside twelve decoders,
/// 22 to 24 ms beside 28), and what it ends later beside none.
pub const PER_INPUT_US: u64 = 1_000;
/// See [`PER_INPUT_US`].
pub const NO_INPUT_US: u64 = 2_000;

/// The share of a tick's period after which the tick is late (`video`: 85 %).
pub const DEADLINE_PERCENT: u64 = 85;

/// The share of a tick's period that is left free on top: a tick is not planned to its last
/// microsecond.
pub const MARGIN_PERCENT: u64 = 5;

/// How many of the last ticks must each have had room: four seconds of ticks at 59.94 Hz.
/// One long tick among them holds the refill until it is that old.
pub const WINDOW_TICKS: usize = 240;

/// What a ready worker holds on the card, bytes: its context, with no decoder open
/// (measured: STATUS §1.6x). Counted as the server's own in the card's account.
pub const CONTEXT_BYTES: u64 = 96 << 20;

/// How long after the card's account last changed the number of ready workers one that was
/// given up is kept again, 27 MHz ticks (30 s).
pub const REGAIN: u64 = 30 * crate::time::HZ;

/// How long the inputs of a reload wait at the most for the hub to take the reload's
/// programs in, and how long when the reload sends the hub nothing.
pub const HOLD_MOST: Duration = Duration::from_secs(15);
/// See [`HOLD_MOST`].
pub const HOLD_UNSENT: Duration = Duration::from_secs(1);

/// The gap between two ready workers handed out, milliseconds
/// (`tb_decoder_client::PoolConfig::ready_gap_ms`): a decoder's making takes the driver 26
/// ms (52 at the most measured), one at a time for the whole machine.
pub const HANDOUT_GAP_MS: u64 = 100;

/// How long the refill has waited when the server says so in its log, and again each time
/// this long has passed.
const SAY_AFTER: Duration = Duration::from_secs(30);

/// When a worker made ahead may open its device: while every tick of the last
/// [`WINDOW_TICKS`] the hub worked at would still have ended before its deadline had it
/// fallen in the time the card is shared ([`CardGate::added`]).
///
/// The hub calls [`CardGate::tick`] after each tick it worked at. Before the first tick (the
/// plant is not on air yet) and in a server without a hub's ticks a device may be opened at
/// any time.
#[derive(Debug, Default)]
pub struct CardGate {
    /// The most a tick of the window would have ended after its deadline, microseconds: 0
    /// means every tick had room.
    short_us: AtomicU64,
    /// The ticks of the window, a ring: what each would have been short of, microseconds.
    ring: Mutex<(Vec<u64>, usize)>,
    /// The inputs that have a decoder now.
    inputs: AtomicU64,
    /// A reload is adding programs: the hub's messages sent when the hold began, and when.
    hold: Mutex<Option<(u64, Instant)>>,
    /// The messages a reload has sent to the hub, and what the hub says of them.
    hub_sent: AtomicU64,
    hub: std::sync::OnceLock<Arc<crate::reload::HubProgress>>,
}

impl CardGate {
    /// The most a tick ends later when a process makes a context on the card meanwhile,
    /// beside `inputs` decoders, microseconds.
    pub const fn added(inputs: u64) -> u64 {
        let by_inputs = NO_INPUT_US + PER_INPUT_US * inputs;
        if by_inputs < SHARED_US {
            by_inputs
        } else {
            SHARED_US
        }
    }

    /// The plant has `inputs` inputs with a decoder now.
    pub fn set_inputs(&self, inputs: usize) {
        self.inputs.store(inputs as u64, Ordering::Release);
    }

    /// A tick the hub worked at: it took `work_us` from its wake to its end, of a period of
    /// `period_us`.
    pub fn tick(&self, work_us: u64, period_us: u64) {
        let need = work_us
            + Self::added(self.inputs.load(Ordering::Acquire))
            + period_us * MARGIN_PERCENT / 100;
        let short = need.saturating_sub(period_us * DEADLINE_PERCENT / 100);
        let mut g = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        let (ring, at) = &mut *g;
        if ring.len() < WINDOW_TICKS {
            ring.push(short);
        } else if let Some(slot) = ring.get_mut(*at) {
            *slot = short;
        }
        *at = (*at + 1) % WINDOW_TICKS;
        let worst = ring.iter().copied().max().unwrap_or(0);
        self.short_us.store(worst, Ordering::Release);
    }

    /// A reload is about to start inputs and to send the hub programs to add: the inputs'
    /// decoders take their workers when the hub has taken the programs in
    /// ([`RefillGate::hold_starts`]). The hub makes an extent for a program that needs
    /// one, a call of the driver that it waits for; a worker that makes its decoder at that
    /// moment holds the driver, the call takes 40 to 250 ms where it takes 2, and the
    /// hub's next tick wakes that much late (STATUS §1.6x).
    pub fn hold_for_hub(&self) {
        let sent = self.hub_sent.load(Ordering::Acquire);
        *self.hold.lock().unwrap_or_else(|e| e.into_inner()) = Some((sent, Instant::now()));
    }

    /// A reload sent the hub its message number `seq`; `progress` is where the hub says
    /// what it has taken and carried out.
    pub fn hub_sent(&self, seq: u64, progress: &Arc<crate::reload::HubProgress>) {
        let _ = self.hub.set(Arc::clone(progress));
        self.hub_sent.store(seq, Ordering::Release);
    }

    /// Whether a device may be opened now, and if not, how many microseconds the fullest
    /// tick of the window would have ended after its deadline.
    pub fn free(&self) -> Result<(), u64> {
        match self.short_us.load(Ordering::Acquire) {
            0 => Ok(()),
            n => Err(n),
        }
    }
}

impl RefillGate for CardGate {
    /// A context is made or taken down from now: no picture region is made or freed
    /// meanwhile (`memory::card_context_event`, as when a decoder's worker starts or ends).
    fn context_event(&self) {
        crate::memory::card_context_event();
    }

    fn hold_starts(&self) -> bool {
        let mut hold = self.hold.lock().unwrap_or_else(|e| e.into_inner());
        let Some((at_hold, since)) = *hold else {
            return false;
        };
        let sent = self.hub_sent.load(Ordering::Acquire);
        let done = if sent > at_hold {
            // the hub has the reload's message: until it has carried it out
            self.hub.get().is_none_or(|p| {
                p.taken.load(Ordering::Acquire) >= sent && p.pending.load(Ordering::Acquire) == 0
            })
        } else {
            // (a reload that sends the hub nothing after all)
            since.elapsed() >= HOLD_UNSENT
        };
        if done || since.elapsed() >= HOLD_MOST {
            *hold = None;
            return false;
        }
        true
    }

    fn wait(&self, stop: &AtomicBool) -> bool {
        let began = Instant::now();
        let mut said = began;
        // (said after SAY_AFTER, then at twice the wait each time: a card that stays busy for
        // an hour is said a handful of times, not every 30 s)
        let mut next = SAY_AFTER;
        loop {
            if stop.load(Ordering::Acquire) {
                return false;
            }
            match self.free() {
                Ok(()) => {
                    if began.elapsed() >= SAY_AFTER {
                        tracing::info!(
                            waited_s = began.elapsed().as_secs(),
                            "decoder workers: the card has room again; the pool refills"
                        );
                    }
                    return true;
                }
                Err(short_us) => {
                    if said.elapsed() >= next {
                        said = Instant::now();
                        next = next.saturating_mul(2);
                        tracing::warn!(
                            waited_s = began.elapsed().as_secs(),
                            short_us,
                            "decoder workers: the pool is low and its refill waits: a worker \
                             that opens its device now could make a tick late (an input that \
                             needs a worker meanwhile starts one, as without a pool)"
                        );
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// The server's handle on the workers made ahead.
#[derive(Debug, Default)]
pub struct ReadyWorkers {
    pool: Mutex<Option<Arc<DecoderPool>>>,
    /// `[tuning.decode] ready_workers`.
    configured: AtomicUsize,
    /// Workers the card's account has taken back.
    given_up: AtomicUsize,
    /// When the account last took a worker back or gave one back, 27 MHz ticks.
    account_at: AtomicU64,
    /// The gate of the pool.
    gate: Arc<CardGate>,
}

impl ReadyWorkers {
    /// No pool yet; `configured` workers once there is one.
    pub fn new(configured: usize) -> Arc<Self> {
        Arc::new(Self {
            configured: AtomicUsize::new(configured),
            ..Self::default()
        })
    }

    /// The gate of the pool.
    pub fn gate(&self) -> &Arc<CardGate> {
        &self.gate
    }

    /// A tick the hub worked at ([`CardGate::tick`]).
    pub fn tick(&self, work_us: u64, period_us: u64) {
        self.gate.tick(work_us, period_us);
    }

    /// The decoder pool is made: it keeps the workers from now. A pool whose workers open no
    /// hardware device (`[input] decode = "cpu"`) has no gate: such a worker's start does
    /// not touch the card.
    pub fn attach(&self, pool: &Arc<DecoderPool>) {
        if pool.config().hw != tb_decoder_client::proto::wire::HwDecode::Off {
            pool.set_refill_gate(self.gate.clone());
        }
        *self.pool.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(pool));
        self.apply();
    }

    fn apply(&self) {
        let wanted = self.kept();
        if let Some(p) = &*self.pool.lock().unwrap_or_else(|e| e.into_inner()) {
            p.set_ready_workers(wanted);
        }
    }

    /// `[tuning.decode] ready_workers` is `n` now.
    pub fn set_configured(&self, n: usize) {
        if self.configured.swap(n, Ordering::AcqRel) != n {
            self.apply();
        }
    }

    /// The number of the file.
    pub fn configured(&self) -> usize {
        self.configured.load(Ordering::Acquire)
    }

    /// The workers the pool is to keep now: the file's number less those the card's account
    /// has taken back.
    pub fn kept(&self) -> usize {
        self.configured()
            .saturating_sub(self.given_up.load(Ordering::Acquire))
    }

    /// The card is short of memory: `n` of the configured workers are not kept (0: all are
    /// again). The newest ready ones go at once.
    pub fn give_up(&self, n: usize) {
        if self.given_up.swap(n, Ordering::AcqRel) != n {
            self.apply();
        }
    }

    /// What the ready workers hold on the card now, bytes: [`CONTEXT_BYTES`] each.
    pub fn card_bytes(&self) -> u64 {
        self.stats().ready * CONTEXT_BYTES
    }

    /// The card's account wants memory back, at the time `now` (27 MHz ticks): every worker
    /// (`all`: a session's extent found no room) or one more (an input waits for room on
    /// the card). Whether there was anything to give: then the card is looked at again
    /// before anything else leaves it.
    pub fn yield_card(&self, now: u64, all: bool) -> bool {
        let kept = self.kept();
        if kept == 0 {
            return false;
        }
        let n = if all {
            self.configured()
        } else {
            self.configured() - kept + 1
        };
        tracing::warn!(
            kept = self.configured().saturating_sub(n),
            of = self.configured(),
            "decoder workers: the card is short of memory: ready workers are given up \
             before any input leaves the card"
        );
        self.account_at.store(now, Ordering::Release);
        self.give_up(n);
        true
    }

    /// The card has `free` bytes with `promised` of them promised, at the time `now`: a
    /// worker given up is kept again when that leaves room for two contexts and
    /// [`REGAIN`] has passed since the account last changed the number.
    pub fn regain_card(&self, now: u64, free: u64, promised: u64) {
        let given = self.given_up.load(Ordering::Acquire);
        if given == 0
            || now < self.account_at.load(Ordering::Acquire) + REGAIN
            || free < promised + 2 * CONTEXT_BYTES
        {
            return;
        }
        self.account_at.store(now, Ordering::Release);
        tracing::info!(
            kept = self.configured().saturating_sub(given - 1),
            of = self.configured(),
            "decoder workers: the card has room again: one more ready worker is kept"
        );
        self.give_up(given - 1);
    }

    /// The pool's numbers (all 0 without a pool).
    pub fn stats(&self) -> ReadyStats {
        self.pool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map_or_else(ReadyStats::default, |p| p.ready_stats())
    }

    /// Whether the pool's workers cannot be started, ahead or on demand
    /// ([`DecoderPool::starts_failing`]; `None` without a pool).
    pub fn starts_failing(&self) -> Option<StartsFailing> {
        self.pool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|p| p.starts_failing())
    }

    /// The reason `/healthz` gives while no decoder worker can be started: since when, how
    /// many starts failed, and the last error, briefly.
    pub fn health(&self) -> Option<String> {
        self.starts_failing().map(|f| failing_reason(&f))
    }

    /// One line for a reload's report: what the pool has for the `inputs` inputs the reload
    /// starts.
    pub fn report(&self, inputs: usize) -> String {
        let s = self.stats();
        let from_pool = (s.ready as usize).min(inputs);
        let mut line = format!(
            "decoder workers ready ahead: {} of {} wanted",
            s.ready, s.wanted
        );
        if inputs > 0 {
            line.push_str(&format!(
                "; this reload starts {inputs} decoder{} (one per network input, one per \
                 program and role of a file input): {from_pool} take{} a ready worker at once",
                if inputs == 1 { "" } else { "s" },
                if from_pool == 1 { "s" } else { "" },
            ));
            if inputs > from_pool {
                line.push_str(&format!(
                    ", {} wait for the pool's next workers while it can make them (about \
                     three a second), and start a worker of their own while its refill \
                     waits (each such start may make a tick late on an NVIDIA card)",
                    inputs - from_pool
                ));
            }
        }
        if s.waiting > 0 {
            line.push_str("; the refill waits for the card to have room");
        }
        line
    }

    /// The pool's series (SERVER §4).
    pub fn register(self: &Arc<Self>, reg: &mut Registry) {
        let probe = |f: fn(&ReadyStats) -> u64| -> Value {
            let me = Arc::clone(self);
            Value::Probe(Arc::new(move || f(&me.stats())))
        };
        let me = Arc::clone(self);
        reg.add(
            "decoder_workers_failing",
            vec![],
            Value::Probe(Arc::new(move || u64::from(me.starts_failing().is_some()))),
        );
        let me = Arc::clone(self);
        reg.add_health(Arc::new(move || me.health()));
        reg.add("decoder_ready_workers", vec![], probe(|s| s.ready));
        reg.add("decoder_ready_workers_wanted", vec![], probe(|s| s.wanted));
        reg.add("decoder_ready_refill_waiting", vec![], probe(|s| s.waiting));
        reg.add("decoder_ready_refills_total", vec![], probe(|s| s.refills));
        reg.add(
            "decoder_ready_refill_failures_total",
            vec![],
            probe(|s| s.refill_failures),
        );
        reg.add(
            "decoder_ready_handed_out_total",
            vec![],
            probe(|s| s.handed_out),
        );
        reg.add(
            "decoder_ready_found_none_total",
            vec![],
            probe(|s| s.found_none),
        );
        for (reason, f) in [
            ("died", (|s| s.discarded_died) as fn(&ReadyStats) -> u64),
            ("no_answer", |s| s.discarded_no_answer),
            ("lost_device", |s| s.discarded_device_lost),
            ("surplus", |s| s.discarded_surplus),
        ] {
            reg.add(
                "decoder_ready_discarded_total",
                vec![("reason", reason.to_owned())],
                probe(f),
            );
        }
    }
}

/// The most characters of a start's error that `/healthz` repeats (the log has it whole).
const REASON_CHARS: usize = 160;

/// `/healthz`'s reason for `f`: `decoder workers: none could be started since
/// 2026-12-04T21:00:00Z (3 starts failed; the last: the worker ended before its Hello); see
/// the log`.
fn failing_reason(f: &StartsFailing) -> String {
    let at = tb_telemetry::layer::rfc3339(f.since);
    // (to the second)
    let at = at
        .split_once('.')
        .map_or(at.clone(), |(s, _)| format!("{s}Z"));
    let mut last: String = f
        .last_error
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(REASON_CHARS)
        .collect();
    if f.last_error.chars().count() > REASON_CHARS {
        last.push('…');
    }
    format!(
        "decoder workers: none could be started since {at} ({} start{} failed; the last: \
         {last}); see the log",
        f.failures,
        if f.failures == 1 { "" } else { "s" },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The gate is open before the first tick and at a start; then while every tick of the
    /// window has room for what a context costs it beside the plant's decoders, and shut
    /// from a tick that has not until that tick has left the window.
    #[test]
    fn the_gate_follows_the_ticks_room() {
        assert_eq!(CardGate::added(0), 2_000);
        assert_eq!(CardGate::added(12), 14_000);
        assert_eq!(CardGate::added(28), 25_000);
        let g = CardGate::default();
        g.set_inputs(12);
        // before the first tick: open
        assert_eq!(g.free(), Ok(()));
        // 15 ms would have been 29 ms: 29,000 + 1,668 - 28,361
        g.tick(15_000, 33_367);
        assert_eq!(g.free(), Err(2_307));
        for _ in 0..WINDOW_TICKS - 1 {
            // (4.5 ms would have been 18.5 ms, which a period of 33 ms holds: the plant of
            // twelve inputs without a 59.94 Hz program, as measured)
            g.tick(4_500, 33_367);
            assert!(g.free().is_err());
        }
        g.tick(4_500, 33_367);
        assert_eq!(g.free(), Ok(()));
        // the same twelve inputs with a 59.94 Hz program: a tick of 4 ms would have ended
        // at 18 ms, after its deadline at 14.2 ms (measured: 14.1 ms)
        g.tick(4_000, 16_683);
        assert!(g.free().is_err());
        // 28 inputs: no room at 29.97 Hz either (measured: 30 ms)
        let g = CardGate::default();
        g.set_inputs(28);
        g.tick(7_000, 33_367);
        assert!(g.free().is_err());
        // no input: a plant at the slate has room at both rates
        g.set_inputs(0);
        for _ in 0..WINDOW_TICKS {
            g.tick(4_000, 16_683);
        }
        assert_eq!(g.free(), Ok(()));
        // a wait is given up when asked
        let g = CardGate::default();
        g.set_inputs(28);
        g.tick(7_000, 16_683);
        let stop = AtomicBool::new(true);
        assert!(!g.wait(&stop));
    }

    /// The card's account takes ready workers back before anything else (one for an input
    /// that waits, all for a session's extent), says when there was none to take, and
    /// gives them back one at a time, thirty seconds apart, while the card has room for
    /// two contexts beside what is promised.
    #[test]
    fn the_card_takes_ready_workers_first_and_gives_them_back_slowly() {
        let r = ReadyWorkers::new(3);
        assert!(r.yield_card(100, false));
        assert_eq!(r.kept(), 2);
        assert!(r.yield_card(101, true));
        assert_eq!(r.kept(), 0);
        assert!(!r.yield_card(102, true), "nothing left to give");
        let room = 3 * CONTEXT_BYTES;
        r.regain_card(101 + REGAIN - 1, room, CONTEXT_BYTES);
        assert_eq!(r.kept(), 0, "too soon");
        r.regain_card(101 + REGAIN, room, CONTEXT_BYTES + 1);
        assert_eq!(r.kept(), 0, "no room for two");
        r.regain_card(101 + REGAIN, room, CONTEXT_BYTES);
        assert_eq!(r.kept(), 1);
        r.regain_card(101 + REGAIN + 1, room, 0);
        assert_eq!(r.kept(), 1, "one every thirty seconds");
        r.regain_card(101 + 2 * REGAIN, room, 0);
        r.regain_card(101 + 3 * REGAIN, room, 0);
        r.regain_card(101 + 4 * REGAIN, room, 0);
        assert_eq!(r.kept(), 3);
        // a reload's number, with one given up
        assert!(r.yield_card(101 + 5 * REGAIN, false));
        r.set_configured(8);
        assert_eq!(r.kept(), 7);
        r.set_configured(0);
        assert_eq!(r.kept(), 0);
        assert_eq!(r.card_bytes(), 0);
    }

    /// A decoder worker program that ends at once, before its `Hello`: as `tb-avworker` did
    /// on nixark for two days when the unit's hardening kept its sandbox from mounting its
    /// /proc (264df6e7).
    fn ends_at_once(dir: &std::path::Path) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join("ends-at-once");
        std::fs::write(&p, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn pool_of(worker: &std::path::Path) -> Arc<DecoderPool> {
        let c = tb_decoder_client::PoolConfig::best_effort(worker);
        Arc::new(DecoderPool::new(c).unwrap())
    }

    /// The body of `GET /healthz` at `addr`.
    fn healthz(addr: std::net::SocketAddr) -> String {
        use std::io::{Read, Write};
        let mut s = std::net::TcpStream::connect(addr).unwrap();
        write!(
            s,
            "GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        assert!(out.starts_with("HTTP/1.1 200"), "{out}");
        out.split_once("\r\n\r\n").unwrap().1.to_owned()
    }

    /// The control API of `ready`'s series and health, served on a free port.
    fn api(ready: &Arc<ReadyWorkers>) -> (crate::control::Api, std::net::SocketAddr) {
        let mut reg = Registry::default();
        ready.register(&mut reg);
        let free = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let api = crate::control::Api::start(Arc::new(reg), Some(free));
        let addr = api.addr().unwrap();
        (api, addr)
    }

    /// Waits up to 20 s for `/healthz` at `addr` to satisfy `ok`, and returns it.
    fn health_until(addr: std::net::SocketAddr, what: &str, ok: impl Fn(&str) -> bool) -> String {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            let h = healthz(addr);
            if ok(&h) {
                return h;
            }
            assert!(Instant::now() < end, "{what}: /healthz says {h:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// `/healthz` is degraded while no decoder worker can be started ahead of its input
    /// (SPEC §13.4, "Decoder workers made ahead"; GUIDE §10): on nixark every worker ended
    /// before its `Hello` for two days and `/healthz` answered `ok` throughout. A pool that is
    /// asked for no worker is not degraded.
    #[test]
    fn healthz_is_degraded_while_no_worker_can_be_made_ahead() {
        let dir = tempfile::tempdir().unwrap();
        let ready = ReadyWorkers::new(1);
        let (_api, addr) = api(&ready);
        assert_eq!(healthz(addr), "ok\n");
        ready.attach(&pool_of(&ends_at_once(dir.path())));
        let h = health_until(addr, "never degraded", |h| h != "ok\n");
        assert!(ready.stats().refill_failures >= 2, "{:?}", ready.stats());
        assert_eq!(gauge(&ready, "decoder_workers_failing"), 1);
        assert!(
            h.starts_with("degraded: decoder workers: none could be started since ")
                && h.contains("starts failed; the last: ")
                && h.ends_with("); see the log\n"),
            "{h}"
        );
        // a pool that wants no worker made ahead and has started none is not degraded
        ready.set_configured(0);
        ready.attach(&pool_of(&ends_at_once(dir.path())));
        assert_eq!(healthz(addr), "ok\n");
        assert_eq!(gauge(&ready, "decoder_workers_failing"), 0);
    }

    /// The value of the series `name` that `ready` registers.
    fn gauge(ready: &Arc<ReadyWorkers>, name: &str) -> u64 {
        let mut reg = Registry::default();
        ready.register(&mut reg);
        reg.samples()
            .into_iter()
            .find(|(s, _)| s.name == name)
            .map(|(_, v)| v)
            .unwrap()
    }

    /// The reason says since when, how many, and the last error on one line, cut short.
    #[test]
    fn the_reason_is_one_short_line() {
        let f = StartsFailing {
            since: std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_796_418_000),
            failures: 3,
            last_error: "the worker ended before its Hello".into(),
        };
        assert_eq!(
            failing_reason(&f),
            "decoder workers: none could be started since 2026-12-04T21:00:00Z (3 starts \
             failed; the last: the worker ended before its Hello); see the log"
        );
        let f = StartsFailing {
            failures: 1,
            last_error: format!("missing:\n{}", "x".repeat(400)),
            ..f
        };
        let r = failing_reason(&f);
        assert!(r.contains("(1 start failed; the last: missing: xxx"), "{r}");
        assert!(r.ends_with("x…); see the log") && !r.contains('\n'), "{r}");
        assert!(r.len() < 300, "{r}");
    }

    /// The same for a worker started on demand, by a decoder that found none ready
    /// (`ready_workers = 0`): its worker ends before it is ready, again and again.
    #[test]
    fn healthz_is_degraded_while_no_worker_can_be_started_on_demand() {
        let dir = tempfile::tempdir().unwrap();
        let ready = ReadyWorkers::new(0);
        let (_api, addr) = api(&ready);
        let pool = pool_of(&ends_at_once(dir.path()));
        ready.attach(&pool);
        assert_eq!(healthz(addr), "ok\n");
        assert_eq!(gauge(&ready, "decoder_workers_failing"), 0);
        let mut d = pool.spawn("in").unwrap();
        let end = Instant::now() + Duration::from_secs(20);
        let h = loop {
            assert!(
                !d.wait_ready(Duration::from_millis(50)),
                "a worker that ends was ready"
            );
            let h = healthz(addr);
            if h != "ok\n" || Instant::now() >= end {
                break h;
            }
        };
        assert!(
            h.starts_with("degraded: decoder workers: none could be started since ")
                && h.contains("the last: the worker"),
            "{h}"
        );
        assert_eq!(gauge(&ready, "decoder_workers_failing"), 1);
    }
}
