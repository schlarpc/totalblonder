//! The pacer (SPEC §4.3): one thread per output interface sends every carrier's datagrams at
//! their slot times, and owns time.
//!
//! - Datagram `k` of a carrier holds slots `k·p … k·p + p − 1` (`p` packets per datagram) and is
//!   due at `epoch + clock.nanos(k·p)`, computed from the index, never accumulated.
//! - The mux thread produces [`Block`]s ahead of time into a bounded queue. When a datagram is
//!   due and its block has not arrived, the pacer sends `p` null packets in its place and moves
//!   on; the mux thread reads the pacer's position ([`Position`]) and skips the slots it
//!   missed. Every PCR therefore stays exact even when the mux is late; only payload is
//!   delayed, and the event is counted.
//! - Which of the two it is, a block or nulls, is decided once per datagram, by whichever
//!   comes first ([`Position`]): the mux claims a datagram before it makes its packets, the
//!   pacer gives one up when it is due and unclaimed. A datagram whose block is claimed and
//!   not yet queued (the mux thread lost the CPU while it made it) is waited for, inside its
//!   send window. Before, the mux read the position once and filled the queue from it; a
//!   thread stopped in between made blocks for slots the pacer had already sent as nulls,
//!   and those blocks were thrown away (`stale`) with their packets, whose continuity
//!   counters and PCRs the mux had counted as sent (a continuity error and a PCR gap on a
//!   carrier file written under load, 2026-12-06).
//! - The pacer never waits for the mux but for a block claimed, and the mux never waits for
//!   the network. A send error is counted and the datagram is lost; it is never sent again.
//! - Sleeping: until `wake_early` before the earliest deadline. Lateness is measured and kept
//!   as a histogram.
//!
//! # Time is never made up by bursting
//!
//! Every datagram has a *send window* around its own due time `d`: from `d − batch` to
//! `d + max_late` ([`PacerTiming`]). A datagram is sent inside its window or not at all.
//! When the pacer thread comes back from a stall (no CPU, a slow send), the datagrams whose
//! windows have closed are *skipped*: they are counted in [`TxStats::skipped`], their content
//! is lost, and the carrier resumes at the first datagram whose window is still open. For the
//! receiver a skipped datagram is a lost datagram (a continuity gap in the transport stream),
//! which it must handle anyway. A burst is what the modulator must never see.
//!
//! The invariant: of one carrier, the datagrams sent in any interval of length `T` number at
//! most
//!
//! ```text
//! rate × (T + max_late + batch) + 2
//! ```
//!
//! with `rate` in datagrams per second. This is the nominal count `rate × T` plus a constant
//! (under 21 datagrams at 38.8 Mbit/s with the default timing), however long the stall was.
//! The reason: a datagram is released by a clock reading `r` inside its window, so its due
//! time is between `r − max_late` and `r + batch`. The thread reads the clock, then sends, in
//! turn; so all sends in the interval but the first have their reading inside the interval
//! too. Their due times lie in a span of `T + max_late + batch`, and due times are one
//! datagram period apart.
//!
//! The code makes this hold by construction, not by a check at a call site:
//!
//! - The only way to send is `CarrierTx::emit`, which takes a `Release`. The only source of a
//!   `Release` is `Schedule::turn`, which takes the clock reading and gives out the next
//!   datagram only when the reading is inside that datagram's window, after it has moved past
//!   every datagram whose window has closed. One `turn` gives out at most one datagram.
//! - The loop (`pass`) reads the clock anew for every datagram and visits the carriers in
//!   turn, one datagram each. So a carrier that catches up (at most `rate × (max_late +
//!   batch) + 1` datagrams) cannot hold back the others for longer than one send per pass.
//!
//! # Carriers that join and leave
//!
//! A carrier may join a running pacer ([`Joiner::join`]) and leaves it when its mux side is
//! done: once its [`Feeder`] is dropped ([`Feeder::finish`]) and every block it queued has
//! been sent at its time, the carrier is taken out of the pass and its sink flushed and
//! dropped (its socket closed). So a carrier a reload takes off sends its last packets at
//! their times and then nothing: no null datagram follows its end. A pacer whose datagrams
//! go to the kernel ahead of time ([`PacerTiming::ahead`]) takes only a carrier whose sink
//! is timed too: [`Joiner::join`] gives an untimed one back, so it can never be sent early.
//!
//! # A carrier's start
//!
//! A carrier's first datagram is the first block its mux made, whichever of the two threads
//! comes up first; nothing is sent before it. Its time line begins at its first slot that
//! the mux claims:
//!
//! - The mux claims nothing until the pacer has *opened* the carrier, at its first turn. The
//!   pacer opens it at the start it was given (`carrier_output`'s `start`), or, when it comes
//!   to the carrier later than `lead` before that start, at the first datagram due `lead`
//!   (and the release margin, `batch` or `ahead`) after the clock then: the mux has its whole
//!   lead to make the first blocks, as it has for every block after.
//! - Until the mux claims the carrier's first datagram, the pacer neither sends nor gives up
//!   anything of it: when that datagram comes to its release unclaimed, the start moves on,
//!   by compare-and-swap on [`Position`]'s ledger, to the datagram due `lead` later. The mux
//!   then starts there ([`Mux::start_at`]); its first slot carries its tables and PCR.
//! - Once the first datagram is claimed the carrier has started, and all is as above: a mux
//!   late after that costs nulls (`underruns`), a pacer stalled past a window `skipped`.
//!
//! So a carrier's first datagram is due at `epoch + clock.nanos(first)` for the first slot its
//! mux made, its RTP sequence number is 0, and its datagrams follow one period apart from
//! there. Before, the start was fixed before the threads ran and the pacer decided every slot
//! from it on: a pacer that came up late skipped the mux's first blocks (on nixark on
//! 2026-12-07 both pacers came up 24 ms after their carriers' first slot, 71 datagrams each,
//! with the first PAT, PMT and PCRs), or, on a file, sent nulls for the backlog the mux had
//! not claimed; a mux that came up late was preceded by nulls. A carrier that joins a running
//! pacer (a reload adds it, or restarts it as a new carrier) starts the same way.
//!
//! RTP: the sequence number is a function of the datagram's index (`k` minus the first index,
//! modulo 2¹⁶), so it advances over skipped datagrams and the receiver sees the loss as a gap.
//! The timestamp is the STC of the datagram's first slot, as always (RFC 2250 §2); a skip
//! shows there as the jump it is.
//!
//! Counters after a stall of the pacer: the datagrams never sent are in `skipped`. Blocks the
//! mux had queued for them are dropped at the skip and are part of `skipped`, not of `stale`.
//! `stale` keeps its meaning: a block that came out of the queue after the pacer had passed
//! its slot, which now happens only to a block claimed before such a stall and queued after
//! it. The mux reads [`Position`], which jumps with the skip, and skips its own slots to
//! there; until its next blocks arrive the pacer sends nulls and counts `underruns` as usual.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, TrySendError, sync_channel};
use std::time::{Duration, Instant};

use tb_mux::{Mux, SlotClock};
use tb_ts::{PACKET_LEN, Packet};

use crate::frame::{Framing, MAX_DATAGRAM, PerDatagram, datagram};
use crate::sink::Sink;

/// `p` consecutive packets of one carrier, starting at slot `first`.
#[derive(Clone)]
pub struct Block {
    /// The first slot.
    pub first: u64,
    /// The packets (only the first `p` are used).
    pub packets: [[u8; PACKET_LEN]; 7],
}

/// The pacer's position on a carrier, shared with the mux thread: the next slot it will send,
/// and the ledger of who holds each datagram.
///
/// Every datagram is decided once, by one of two holders: the mux *claims* it before it
/// makes its packets (its block is then queued or on its way, and the pacer sends it), or
/// the pacer *gives it up* when it is due and its block is not here and not claimed (nulls
/// go out in its place, and the mux skips its slots). Both move the same counter, `decided`
/// (every slot below it is decided), by compare-and-swap, so a datagram the pacer gave up is
/// never made and a datagram the mux claimed is never replaced by nulls: a packet the mux
/// made is lost only when the pacer itself stalls past its window (`skipped`).
///
/// Before the carrier's start (module documentation, "A carrier's start") the mux claims
/// nothing until the pacer has opened the carrier, and the pacer gives up nothing: it moves
/// the start, the first undecided slot, by compare-and-swap from the slot the mux may be
/// claiming, so the start is either claimed by the mux or moved, once.
#[derive(Debug, Default)]
pub struct Position {
    next: AtomicU64,
    decided: AtomicU64,
    open: AtomicBool,
}

impl Position {
    /// The pacer has opened the carrier: the mux may claim.
    fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }
    /// The pacer opens the carrier at slot `first`, before which nothing is decided or sent.
    /// (Nothing is claimed before it is open.)
    fn open_at(&self, first: u64) {
        self.decided.fetch_max(first, Ordering::AcqRel);
        self.set(first);
        self.open.store(true, Ordering::Release);
    }
    /// The pacer moves the carrier's start from `from` to `to`: false if the mux has claimed
    /// the datagram at `from` (the carrier has started).
    fn move_start(&self, from: u64, to: u64) -> bool {
        self.decided
            .compare_exchange(from, to, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
    /// The next slot the pacer will send.
    pub fn get(&self) -> u64 {
        self.next.load(Ordering::Acquire)
    }
    fn set(&self, v: u64) {
        self.next.store(v, Ordering::Release);
    }
    /// The first slot no one has decided.
    fn decided(&self) -> u64 {
        self.decided.load(Ordering::Acquire)
    }
    /// The mux takes the datagram of `per` slots at `first`, the first undecided one: false
    /// if the pacer has given it up meanwhile.
    fn claim(&self, first: u64, per: u64) -> bool {
        self.decided
            .compare_exchange(first, first + per, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
    /// The pacer gives up the datagram of `per` slots at `first`: false if the mux has
    /// claimed it (its block is on its way).
    fn give_up(&self, first: u64, per: u64) -> bool {
        self.decided
            .try_update(Ordering::AcqRel, Ordering::Acquire, |d| {
                (d <= first).then_some(first + per)
            })
            .is_ok()
    }
    /// The pacer has moved past every slot before `first` (a stall closed their windows):
    /// none of them may be claimed any more.
    fn give_up_before(&self, first: u64) {
        self.decided.fetch_max(first, Ordering::AcqRel);
    }
}

/// Counters of one carrier's output, shared for metrics.
#[derive(Debug, Default)]
pub struct TxStats {
    /// Datagrams sent with the mux's content.
    pub sent: AtomicU64,
    /// Datagrams sent as nulls because the mux was late.
    pub underruns: AtomicU64,
    /// Blocks that arrived after their time and were discarded.
    pub stale: AtomicU64,
    /// Send errors, including datagrams the socket would not take without blocking. The
    /// datagram is lost; it is never sent again.
    pub send_errors: AtomicU64,
    /// Datagrams never sent because the pacer thread came to them after their send window
    /// had closed (it was stalled for longer than [`PacerTiming::max_late`]). Lost content.
    pub skipped: AtomicU64,
    /// Lateness histogram: < 50 µs, < 100, < 250, < 500, < 1000, < 5000, ≥ 5000.
    pub late_hist: [AtomicU64; 7],
    /// Largest lateness seen, ns.
    pub late_max_ns: AtomicU64,
}

const LATE_EDGES_US: [u64; 6] = [50, 100, 250, 500, 1000, 5000];

impl TxStats {
    fn late(&self, ns: u64) {
        let us = ns / 1000;
        let i = LATE_EDGES_US.iter().position(|&e| us < e).unwrap_or(6);
        self.late_hist[i].fetch_add(1, Ordering::Relaxed);
        self.late_max_ns.fetch_max(ns, Ordering::Relaxed);
    }
}

/// The mux side of one carrier's output: produces blocks ahead of the pacer.
pub struct Feeder {
    tx: SyncSender<Block>,
    pos: Arc<Position>,
    per: usize,
    lead_slots: u64,
}

/// What a carrier's output needs on the pacer side.
pub struct CarrierTx {
    rx: Receiver<Block>,
    pending: Option<Block>,
    sink: Box<dyn Sink>,
    framing: Framing,
    per: usize,
    schedule: Schedule,
    pos: Arc<Position>,
    /// Counters.
    pub stats: Arc<TxStats>,
    null: [[u8; PACKET_LEN]; 7],
    /// An instant and the kernel's clock then (`CLOCK_MONOTONIC`, ns), when datagrams are
    /// sent ahead with their transmit time ([`PacerTiming::ahead`]).
    txtime: Option<(Instant, u64)>,
    /// How far ahead of the pacer the mux keeps the queue filled: at the carrier's start, how
    /// long before its first datagram is due the mux may claim it.
    lead: Duration,
    /// The mux has claimed the carrier's first datagram (module documentation, "A carrier's
    /// start").
    started: bool,
}

impl CarrierTx {
    /// The carrier's sink sends at a transmit time given with each datagram
    /// ([`Sink::timed`]).
    pub fn timed(&self) -> bool {
        self.sink.timed()
    }

    /// Before the carrier has started, at clock reading `now`: opens it at its first turn,
    /// and moves its start on while its first datagram comes to its release unclaimed (module
    /// documentation, "A carrier's start"). Sends nothing and gives up nothing.
    fn start_line(&mut self, epoch: Instant, now: Instant, timing: PacerTiming) {
        let release = timing.batch.max(timing.ahead);
        // the first datagram due `lead` after now, past the release margin, or the start
        // given, whichever is later
        let at = (now + self.lead + release).saturating_duration_since(epoch);
        let later = self.schedule.first_due_at_or_after(at.as_nanos());
        if !self.pos.is_open() {
            self.schedule.start = later;
            self.schedule.next = later;
            self.pos.open_at(later);
            return;
        }
        let start = self.schedule.start;
        if self.pos.decided() > start {
            self.started = true;
            return;
        }
        if self.schedule.due(epoch, start) > now + release {
            return;
        }
        if self.pos.move_start(start, later) {
            self.schedule.start = later;
            self.schedule.next = later;
            self.pos.set(later);
        } else {
            // (the mux claimed it just now)
            self.started = true;
        }
    }

    /// Its mux side is done: the [`Feeder`] is gone and every block it queued has been taken.
    /// (A block that is here waits for its time; one in the queue is taken now.)
    fn finished(&mut self) -> bool {
        if self.pending.is_some() {
            return false;
        }
        match self.rx.try_recv() {
            Ok(b) => {
                self.pending = Some(b);
                false
            }
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) => true,
        }
    }
}

/// Makes the two halves of one carrier's output. `lead` is how far ahead of the pacer the mux
/// keeps the queue filled (SPEC §6.1: 20 ms).
pub fn carrier_output(
    clock: SlotClock,
    framing: Framing,
    per: PerDatagram,
    lead: Duration,
    sink: Box<dyn Sink>,
    start: u64,
) -> (Feeder, CarrierTx) {
    let per = per.get();
    let slots_per_sec = clock.rate().bps() / (PACKET_LEN as u64 * 8);
    let lead_slots = (u128::from(slots_per_sec) * lead.as_nanos() / 1_000_000_000) as u64;
    let lead_slots = lead_slots.max(per as u64 * 4);
    let cap = (lead_slots / per as u64 + 64) as usize;
    let (tx, rx) = sync_channel(cap);
    // The first datagram: `start` rounded down to a datagram boundary.
    let start = start - start % per as u64;
    let pos = Arc::new(Position::default());
    pos.set(start);
    pos.give_up_before(start);
    let stats = Arc::new(TxStats::default());
    (
        Feeder {
            tx,
            pos: pos.clone(),
            per,
            lead_slots,
        },
        CarrierTx {
            rx,
            pending: None,
            sink,
            framing,
            per,
            schedule: Schedule {
                clock,
                per: per as u64,
                start,
                next: start,
            },
            pos,
            stats,
            null: [Packet::null().0; 7],
            txtime: None,
            lead,
            started: false,
        },
    )
}

impl Feeder {
    /// Fills the queue up to `lead` ahead of the pacer, skipping the mux over slots the pacer
    /// has already sent as nulls. Returns the number of blocks produced.
    pub fn pump(&mut self, mux: &mut Mux) -> usize {
        self.pump_tap(mux, &mut |_| {})
    }

    /// As [`Feeder::pump`], showing every packet produced to `tap` (the self-check of SPEC
    /// §11.2 sits here: after the mux, before the pacer), and a null packet for each slot the
    /// mux skips because the pacer sent nulls there: the tap sees the slot stream as it goes
    /// out, but for datagrams a stall of the pacer itself leaves out (`skipped`).
    ///
    /// Each datagram is claimed ([`Position`]) before its packets are made, so a block made
    /// here is sent whenever this thread queues it: if the thread stops after the claim, the
    /// pacer waits for the block within the datagram's window instead of sending nulls. The
    /// pacer's position is read again for every datagram.
    pub fn pump_tap(&mut self, mux: &mut Mux, tap: &mut dyn FnMut(&[u8; PACKET_LEN])) -> usize {
        let per = self.per as u64;
        let mut made = 0;
        // (nothing before the pacer has opened the carrier: its start is the pacer's)
        if !self.pos.is_open() {
            return 0;
        }
        loop {
            // The datagrams the pacer gave up went out as nulls: the mux skips their slots.
            // (The mux stays aligned on datagram boundaries.)
            // The tap sees them as they went: as nulls (SPEC §11.2, the self-check checks
            // every PCR against its slot).
            let decided = self.pos.decided();
            if mux.stats().slots == 0 {
                mux.start_at(decided);
            } else if mux.slot() < decided {
                let null = Packet::null().0;
                for _ in mux.slot()..decided {
                    tap(&null);
                }
                mux.skip_to(decided);
            }
            let first = mux.slot();
            if first >= self.pos.get() + self.lead_slots {
                break;
            }
            if !self.pos.claim(first, per) {
                // (the pacer gave it up just now)
                continue;
            }
            let mut b = Block {
                first,
                packets: [[0u8; PACKET_LEN]; 7],
            };
            for p in b.packets.iter_mut().take(self.per) {
                *p = mux.next_slot().1.0;
                tap(p);
            }
            // The queue cannot be full: it holds the claimed blocks the pacer has not taken,
            // which are within the lead of its position but for the one it may be waiting
            // for, and it has room for 64 more. A pacer that has ended takes nothing.
            match self.tx.try_send(b) {
                Ok(()) => made += 1,
                Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => break,
            }
        }
        made
    }

    /// The pacer's position.
    pub fn position(&self) -> u64 {
        self.pos.get()
    }

    /// The carrier's last block is queued: the pacer sends what is queued at its times, then
    /// takes the carrier out and closes its sink.
    pub fn finish(self) {}
}

/// Timing of the pacer loop.
#[derive(Debug, Clone, Copy)]
pub struct PacerTiming {
    /// Wake this long before the earliest deadline.
    pub wake_early: Duration,
    /// A datagram may be sent at most this long before its due time.
    pub batch: Duration,
    /// A datagram may be sent at most this long after its due time. One that is later is
    /// never sent: it is skipped and counted ([`TxStats::skipped`]). This bounds the burst
    /// after a stall of the pacer thread to the datagrams of `max_late + batch`.
    pub max_late: Duration,
    /// The longest single sleep. A thread that sleeps makes its (virtual) CPU idle, and a
    /// machine wakes an idle CPU fast only for a while: a KVM host polls for a halted virtual
    /// CPU's wake-up for 200 µs by default (`halt_poll_ns`) and after that puts it to sleep
    /// itself, which costs the next wake-up up to milliseconds. The gap between two datagrams
    /// of a carrier is 271 µs. So the pacer sleeps in naps well under the host's poll time and
    /// looks at the clock in between: it is then never the one that let the CPU go.
    /// (Measured on nixark, a KVM guest, with `perf sched`: the pacer in `SCHED_FIFO` waited
    /// up to 1.5 ms for an idle CPU after sleeps of 250 µs, and several times a minute more
    /// than 5 ms, which skips datagrams.)
    pub nap: Duration,
    /// How long before its due time a datagram is handed to the kernel with its transmit
    /// time, when every sink of the pacer takes one ([`Sink::timed`]; zero: the pacer sends
    /// each datagram itself at its time). The kernel's queue then releases each datagram at
    /// its own time from a timer of its own, and this thread may come to a datagram up to
    /// `ahead` late without the stream showing it: the timing of the stream no longer hangs
    /// on a thread of a general-purpose scheduler waking 3,700 times a second within a
    /// fraction of a millisecond. At most half the mux's lead.
    pub ahead: Duration,
}

impl Default for PacerTiming {
    /// `max_late` is 5 ms: above the worst lateness measured on air (3.6 ms,
    /// `docs/notes/first-air-log.md`), so ordinary scheduling jitter loses nothing, and the
    /// last edge of the lateness histogram. At 38.8 Mbit/s it is 18 datagrams.
    fn default() -> Self {
        PacerTiming {
            wake_early: Duration::from_micros(60),
            batch: Duration::from_micros(100),
            max_late: Duration::from_millis(5),
            nap: Duration::from_micros(100),
            ahead: Duration::ZERO,
        }
    }
}

/// One datagram that may be sent now. Only [`Schedule::turn`] makes one, and only when the
/// clock reading it was given is inside the datagram's send window; `CarrierTx::emit` consumes
/// it. So nothing is sent outside its window, and nothing twice.
struct Release {
    /// The datagram's first slot.
    first: u64,
    /// Its RTP sequence number.
    seq: u16,
    /// How long after its due time the clock was read.
    late: Duration,
    /// Its due time.
    due: Instant,
}

/// What a carrier does at one clock reading.
enum Turn {
    /// Send this datagram.
    Send(Release),
    /// Nothing may be sent before `batch` ahead of this instant, the next datagram's due time.
    Wait(Instant),
}

/// The send times of one carrier's datagrams: which datagram is next, and whether it may be
/// sent at a given clock reading. Pure; the clock reading is an argument.
struct Schedule {
    clock: SlotClock,
    /// Slots per datagram.
    per: u64,
    /// The first slot of the first datagram (sequence number 0).
    start: u64,
    /// The first slot of the next datagram. Always `start` plus a multiple of `per`.
    next: u64,
}

impl Schedule {
    /// The due time of the datagram that starts at slot `first`.
    fn due(&self, epoch: Instant, first: u64) -> Instant {
        let ns = self.clock.nanos(first);
        epoch + Duration::from_nanos(u64::try_from(ns).unwrap_or(u64::MAX))
    }

    /// The first slot of the earliest datagram, not before `next`, that is due `ns` after the
    /// epoch or later.
    fn first_due_at_or_after(&self, ns: u128) -> u64 {
        // `clock.nanos(n)` is ⌊n·B·10⁹/R⌋ with B the bits of a slot, and it is ≥ ns exactly
        // when n ≥ ns·R/(B·10⁹).
        let den = PACKET_LEN as u128 * 8 * 1_000_000_000;
        let n = (ns * u128::from(self.clock.rate().bps())).div_ceil(den);
        let n = u64::try_from(n).unwrap_or(u64::MAX).max(self.next);
        // Up to the datagram boundary.
        let k = (n - self.start).div_ceil(self.per);
        self.start.saturating_add(k.saturating_mul(self.per))
    }

    /// One step at clock reading `now`. First moves past every datagram whose send window has
    /// closed (due more than `max_late` ago) and returns their number. Then gives out the
    /// next datagram if `now` is inside its window (not more than `batch` before its due
    /// time), at most one per call.
    fn turn(&mut self, epoch: Instant, now: Instant, timing: PacerTiming) -> (u64, Turn) {
        let mut skipped = 0;
        let oldest = now
            .checked_sub(timing.max_late)
            .and_then(|t| t.checked_duration_since(epoch));
        if let Some(oldest) = oldest {
            let first = self.first_due_at_or_after(oldest.as_nanos());
            skipped = (first - self.next) / self.per;
            self.next = first;
        }
        // Here due ≥ now − max_late.
        let due = self.due(epoch, self.next);
        if due > now + timing.batch.max(timing.ahead) {
            return (skipped, Turn::Wait(due));
        }
        let release = Release {
            first: self.next,
            // The index of the datagram modulo 2¹⁶: skipped datagrams leave a gap.
            seq: ((self.next - self.start) / self.per) as u16,
            late: now.saturating_duration_since(due),
            due,
        };
        self.next += self.per;
        (skipped, Turn::Send(release))
    }

    /// Takes back a datagram given out and not sent (its block is on its way): it is the
    /// next one again, and [`Schedule::turn`] gives it out again only inside its window.
    fn take_back(&mut self, r: Release) {
        self.next = r.first;
    }
}

impl CarrierTx {
    /// One step of this carrier at clock reading `now`: counts and forgets what can no longer
    /// be sent, then sends at most one datagram. Returns the due time of the next datagram if
    /// nothing was sent.
    fn turn(&mut self, epoch: Instant, now: Instant, mut timing: PacerTiming) -> Option<Instant> {
        if self.sink.untimed() {
            // (no datagram of a file is too late to write)
            timing.max_late = Duration::MAX;
        }
        if !self.started {
            self.start_line(epoch, now, timing);
        }
        let (skipped, turn) = self.schedule.turn(epoch, now, timing);
        if skipped > 0 {
            self.stats.skipped.fetch_add(skipped, Ordering::Relaxed);
            // The blocks queued for the skipped datagrams go with them. They were on time;
            // the pacer was not. So they are not `stale`. The mux makes none of them now.
            let resume = match &turn {
                Turn::Send(r) => r.first,
                Turn::Wait(_) => self.schedule.next,
            };
            self.pos.give_up_before(resume);
            self.discard_before(resume, false);
        }
        let out = match turn {
            Turn::Send(r) => {
                // The block is here, or the datagram is given up (nulls), or the mux has
                // claimed it and its block is on its way: then it is waited for, inside its
                // window, a nap at a time.
                self.discard_before(r.first, true);
                let here = self.pending.as_ref().is_some_and(|b| b.first == r.first);
                if here || self.pos.give_up(r.first, self.per as u64) {
                    self.emit(r);
                    None
                } else {
                    self.schedule.take_back(r);
                    Some(now + timing.ahead + timing.wake_early + timing.nap)
                }
            }
            Turn::Wait(due) => Some(due),
        };
        self.pos.set(self.schedule.next);
        out
    }

    /// Drops queued blocks for slots before `first`, so that `pending` is the block of `first`
    /// or a later one, or nothing.
    fn discard_before(&mut self, first: u64, count_stale: bool) {
        loop {
            if self.pending.is_none() {
                match self.rx.try_recv() {
                    Ok(b) => self.pending = Some(b),
                    Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
                }
            }
            match &self.pending {
                Some(b) if b.first < first => {
                    self.pending = None;
                    if count_stale {
                        self.stats.stale.fetch_add(1, Ordering::Relaxed);
                    }
                }
                _ => break,
            }
        }
    }

    /// Sends the released datagram: the mux's block for it, or nulls if the block is not here.
    fn emit(&mut self, r: Release) {
        self.stats.late(r.late.as_nanos() as u64);
        // Blocks that arrived after their slot had gone are stale.
        self.discard_before(r.first, true);
        let block = self.pending.take_if(|b| b.first == r.first);
        let use_block = block.is_some();
        if !use_block {
            self.stats.underruns.fetch_add(1, Ordering::Relaxed);
        }
        let packets = block.as_ref().map_or(&self.null, |b| &b.packets);
        let ts90k = (self.schedule.clock.stc(r.first).0 / 300) as u32;
        let mut out = [0u8; MAX_DATAGRAM];
        let n = datagram(self.framing, r.seq, ts90k, &packets[..self.per], &mut out);
        // With the kernel's pacing the datagram carries its due time, and the kernel sends it
        // then: this thread only has to be here some time before.
        let at = self.txtime.map(|(t0, ns0)| {
            ns0 + u64::try_from(r.due.saturating_duration_since(t0).as_nanos()).unwrap_or(0)
        });
        match self.sink.send_at(&out[..n], at) {
            Ok(()) => {
                if use_block {
                    self.stats.sent.fetch_add(1, Ordering::Relaxed);
                }
            }
            // Lost. The schedule has moved on, so it is not sent again.
            Err(_) => {
                self.stats.send_errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// What one pass over the carriers did.
enum Pass {
    /// At least one datagram was sent; more may be due.
    Sent,
    /// Nothing was due. The earliest due time of a next datagram, if there is a carrier.
    Idle(Option<Instant>),
}

/// One pass: every carrier in turn sends at most one datagram, each on its own reading of
/// `clock`. A carrier with several datagrams inside their windows therefore takes one send per
/// pass, between the sends of the others.
fn pass(
    carriers: &mut [CarrierTx],
    epoch: Instant,
    timing: PacerTiming,
    clock: &mut dyn FnMut() -> Instant,
) -> Pass {
    let mut sent = false;
    let mut wake: Option<Instant> = None;
    for c in carriers {
        match c.turn(epoch, clock(), timing) {
            None => sent = true,
            Some(due) => wake = Some(wake.map_or(due, |w| w.min(due))),
        }
    }
    if sent { Pass::Sent } else { Pass::Idle(wake) }
}

/// Runs the pacer for `carriers` until `stop` is set. `epoch` is the instant of slot 0 of every
/// carrier. Flushes the sinks on return. A carrier whose [`Feeder`] is dropped leaves once
/// its queue is sent; the pacer returns when none is left.
///
/// Datagrams that the thread could not send within [`PacerTiming::max_late`] of their due time
/// are skipped, never sent late in a burst; see the module documentation for the bound.
pub fn run(carriers: Vec<CarrierTx>, epoch: Instant, timing: PacerTiming, stop: &AtomicBool) {
    let (g, joiner) = group(carriers, timing);
    drop(joiner);
    g.run(epoch, stop);
}

/// A pacer's carriers and timing, to run on its thread ([`Group::run`]); carriers join it
/// through its [`Joiner`].
pub struct Group {
    carriers: Vec<CarrierTx>,
    timing: PacerTiming,
    /// The kernel's clock base, when datagrams go ahead with their transmit time.
    base: Option<(Instant, u64)>,
    joins: Receiver<CarrierTx>,
}

/// Where carriers join a running pacer ([`Group`]).
#[derive(Clone)]
pub struct Joiner {
    tx: std::sync::mpsc::Sender<CarrierTx>,
    ahead: bool,
}

impl Joiner {
    /// Hands `c` to the pacer, which sends its datagrams from its next pass. A pacer that
    /// sends ahead of time takes only a timed sink: an untimed carrier is given back, as is
    /// one whose pacer has ended.
    // (the carrier given back is the error: it is not lost)
    #[allow(clippy::result_large_err, reason = "the carrier itself is given back")]
    pub fn join(&self, c: CarrierTx) -> Result<(), CarrierTx> {
        if self.ahead && !c.timed() {
            return Err(c);
        }
        self.tx.send(c).map_err(|e| e.0)
    }

    /// The pacer hands datagrams to the kernel ahead of time: only timed sinks join it.
    pub fn ahead(&self) -> bool {
        self.ahead
    }
}

/// A pacer for `carriers` with `timing`, and where more carriers join it. Ahead of time
/// ([`PacerTiming::ahead`]) only if every sink sends at the time it is given (one that does
/// not would send its datagrams `ahead` early, in bursts) and the kernel's clock is read.
pub fn group(mut carriers: Vec<CarrierTx>, mut timing: PacerTiming) -> (Group, Joiner) {
    let mut base = None;
    if timing.ahead > Duration::ZERO {
        let b = crate::sink::monotonic_now();
        if carriers.iter().all(CarrierTx::timed) && b.is_some() {
            base = b;
            for c in &mut carriers {
                c.txtime = base;
            }
            // (the thread now has `ahead` of slack: it sleeps in ordinary sleeps)
            timing.nap = (timing.ahead / 8).max(Duration::from_micros(250));
        } else {
            timing.ahead = Duration::ZERO;
        }
    }
    let (tx, joins) = std::sync::mpsc::channel();
    (
        Group {
            carriers,
            timing,
            base,
            joins,
        },
        Joiner {
            tx,
            ahead: timing.ahead > Duration::ZERO,
        },
    )
}

impl Group {
    /// Runs the pacer until `stop` is set, or until it has no carrier and no [`Joiner`] is
    /// left. Flushes the sinks on return.
    pub fn run(mut self, epoch: Instant, stop: &AtomicBool) {
        let timing = self.timing;
        let mut open = true;
        while !stop.load(Ordering::Relaxed) {
            self.take_joins(&mut open);
            self.retire_finished();
            if self.carriers.is_empty() {
                if !open {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            self.step(epoch, timing);
        }
        for c in &mut self.carriers {
            let _ = c.sink.flush();
        }
    }

    /// The carriers that joined since the last pass.
    fn take_joins(&mut self, open: &mut bool) {
        loop {
            match self.joins.try_recv() {
                Ok(mut c) => {
                    c.txtime = self.base;
                    self.carriers.push(c);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    *open = false;
                    break;
                }
            }
        }
    }

    /// Takes out every carrier whose mux side is done and whose queue has been sent.
    fn retire_finished(&mut self) {
        self.carriers.retain_mut(|c| {
            if c.finished() {
                let _ = c.sink.flush();
                false
            } else {
                true
            }
        });
    }

    /// One pass, and the sleep to the next datagram when nothing was due.
    fn step(&mut self, epoch: Instant, timing: PacerTiming) {
        match pass(&mut self.carriers, epoch, timing, &mut Instant::now) {
            Pass::Sent | Pass::Idle(None) => {}
            Pass::Idle(Some(earliest)) => {
                let now = Instant::now();
                // (ahead of time: the next datagram may go `ahead` before it is due)
                let earliest = earliest.checked_sub(timing.ahead).unwrap_or(earliest);
                if earliest > now + timing.wake_early {
                    // Never sleep long, so `stop` is seen promptly.
                    let d = (earliest - now - timing.wake_early)
                        .min(Duration::from_millis(5))
                        .min(timing.nap);
                    std::thread::sleep(d);
                } else {
                    std::hint::spin_loop();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Collect(Arc<Mutex<Vec<Vec<u8>>>>);
    impl Sink for Collect {
        fn send(&mut self, d: &[u8]) -> std::io::Result<()> {
            if let Ok(mut v) = self.0.lock() {
                v.push(d.to_vec());
            }
            Ok(())
        }
    }

    fn mux() -> Mux {
        mux_at(tb_mux::TsRate::new(10_000_000).unwrap())
    }

    fn mux_at(rate: tb_mux::TsRate) -> Mux {
        Mux::new(tb_mux::MuxConfig {
            rate,
            stc0: tb_ts::Stc(0),
            programs: vec![],
            periods: tb_mux::Periods::default(),
            stt: None,
            queue_limit: 8,
            token_depth: 2,
        })
        .unwrap()
    }

    /// A sink that counts what it was sent, says whether it is timed, and is seen dropped.
    struct Counted {
        sent: Arc<Mutex<Vec<Vec<u8>>>>,
        timed: bool,
        _alive: Arc<()>,
    }
    impl Sink for Counted {
        fn send(&mut self, d: &[u8]) -> std::io::Result<()> {
            if let Ok(mut v) = self.sent.lock() {
                v.push(d.to_vec());
            }
            Ok(())
        }
        fn timed(&self) -> bool {
            self.timed
        }
    }

    /// A carrier joins a running pacer at the slot of its time and leaves it when its feeder
    /// is finished: every block it queued is sent, then nothing (no null datagram after its
    /// end), and its sink is dropped. The carrier that was there all along goes on.
    #[test]
    fn a_carrier_joins_and_leaves_a_running_pacer() {
        let ms = Duration::from_millis;
        let (a_got, b_got) = (
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(Mutex::new(Vec::new())),
        );
        let mut ma = mux();
        let (mut fa, ta) = carrier_output(
            *ma.clock(),
            Framing::Udp,
            PerDatagram::SEVEN,
            ms(20),
            Box::new(Collect(a_got.clone())),
            0,
        );
        let a_stats = ta.stats.clone();
        let (g, joiner) = group(vec![ta], PacerTiming::default());
        assert!(!joiner.ahead());
        let stop = Arc::new(AtomicBool::new(false));
        let epoch = Instant::now() + ms(5);
        let s2 = stop.clone();
        let h = std::thread::spawn(move || g.run(epoch, &s2));
        let pump_a = |fa: &mut Feeder, ma: &mut Mux, d: Duration| {
            let end = Instant::now() + d;
            while Instant::now() < end {
                fa.pump(ma);
                std::thread::sleep(ms(1));
            }
        };
        pump_a(&mut fa, &mut ma, ms(100));
        // B joins at the slot of now
        let alive = Arc::new(());
        let mut mb = mux();
        let now_stc = tb_ts::Stc((epoch.elapsed().as_nanos() * 27 / 1000) as u64 + 27_000);
        let start = mb.clock().slot_at_or_after(now_stc);
        let (mut fb, tb) = carrier_output(
            *mb.clock(),
            Framing::Udp,
            PerDatagram::SEVEN,
            ms(20),
            Box::new(Counted {
                sent: b_got.clone(),
                timed: false,
                _alive: alive.clone(),
            }),
            start,
        );
        let b_stats = tb.stats.clone();
        assert!(joiner.join(tb).is_ok());
        let end = Instant::now() + ms(150);
        while Instant::now() < end {
            fa.pump(&mut ma);
            fb.pump(&mut mb);
            std::thread::sleep(ms(1));
        }
        let queued_to = mb.slot();
        fb.finish();
        pump_a(&mut fa, &mut ma, ms(150));
        // B has left: its sink was dropped, and nothing was sent after its last block
        assert_eq!(Arc::strong_count(&alive), 1, "B's sink is still held");
        let sent_b = b_got.lock().unwrap().len() as u64;
        let (sk, un) = (
            b_stats.skipped.load(Ordering::Relaxed),
            b_stats.underruns.load(Ordering::Relaxed),
        );
        // every datagram of B from its start to its last queued slot, sent or skipped once
        // (its first datagram is its mux's first block: at `start` rounded down to a
        // datagram, or later when the pacer came to it later than the lead before that)
        let first = mb.stats().first_slot.unwrap();
        assert!(first >= start / 7 * 7 && (first - start / 7 * 7).is_multiple_of(7));
        assert_eq!(sent_b + sk, (queued_to - first) / 7, "{un} underruns");
        // nothing before its first block: the modulator gets the mux's first block first
        assert_eq!(un, 0);
        assert!(
            b_stats.sent.load(Ordering::Relaxed) + un == sent_b,
            "sent {sent_b}"
        );
        // A went on throughout
        let a_n = a_got.lock().unwrap().len() as u64 + a_stats.skipped.load(Ordering::Relaxed);
        assert!(a_n > 300, "A sent {a_n}");
        stop.store(true, Ordering::Relaxed);
        h.join().unwrap();
    }

    /// A pacer that hands datagrams to the kernel ahead of time takes no untimed carrier: it is
    /// given back. Without a joiner left and with no carrier, the pacer ends by itself.
    #[test]
    fn an_ahead_pacer_refuses_an_untimed_carrier() {
        let m = mux();
        let sink = |timed| {
            Box::new(Counted {
                sent: Arc::new(Mutex::new(Vec::new())),
                timed,
                _alive: Arc::new(()),
            })
        };
        let out = |timed| {
            carrier_output(
                *m.clock(),
                Framing::Udp,
                PerDatagram::SEVEN,
                Duration::from_millis(20),
                sink(timed),
                0,
            )
        };
        let (_fa, ta) = out(true);
        let timing = PacerTiming {
            ahead: Duration::from_millis(4),
            ..PacerTiming::default()
        };
        let (g, joiner) = group(vec![ta], timing);
        if crate::sink::monotonic_now().is_none() {
            return;
        }
        assert!(joiner.ahead());
        let (_fb, untimed) = out(false);
        assert!(joiner.join(untimed).is_err());
        let (_fc, timed) = out(true);
        assert!(joiner.join(timed).is_ok());
        drop(g);
        // a pacer with nothing to send and no joiner ends at once
        let (g, joiner) = group(Vec::new(), PacerTiming::default());
        drop(joiner);
        let stop = AtomicBool::new(false);
        g.run(Instant::now(), &stop);
    }

    #[test]
    fn paced_output_keeps_up_and_counts() {
        let got = Arc::new(Mutex::new(Vec::new()));
        let mut m = mux();
        let (mut feed, tx) = carrier_output(
            *m.clock(),
            Framing::Rtp { ssrc: 1 },
            PerDatagram::SEVEN,
            Duration::from_millis(20),
            Box::new(Collect(got.clone())),
            0,
        );
        let stats = tx.stats.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let epoch = Instant::now() + Duration::from_millis(5);
        let s2 = stop.clone();
        let h = std::thread::spawn(move || run(vec![tx], epoch, PacerTiming::default(), &s2));
        let t_end = Instant::now() + Duration::from_millis(300);
        while Instant::now() < t_end {
            feed.pump(&mut m);
            std::thread::sleep(Duration::from_millis(1));
        }
        stop.store(true, Ordering::Relaxed);
        h.join().unwrap();
        let v = got.lock().unwrap();
        // This test runs on the real clock, so a loaded machine can hold the pacer thread for
        // longer than `max_late`. The pacer then skips, and the counters must say so exactly.
        let skipped = stats.skipped.load(Ordering::Relaxed);
        // 10 Mbit/s = 6649 packets/s = 950 datagrams/s; about 0.295 s of them, sent or skipped.
        let all = v.len() as u64 + skipped;
        assert!(
            all > 200 && all < 320,
            "{} sent, {skipped} skipped",
            v.len()
        );
        // Sequence numbers are consecutive, but for the skipped datagrams.
        let mut gaps = 0u64;
        for w in v.windows(2) {
            gaps += u64::from(rtp_seq(&w[1]).wrapping_sub(rtp_seq(&w[0])).wrapping_sub(1));
        }
        assert!(gaps <= skipped, "{gaps} missing, {skipped} skipped");
        assert_eq!(stats.send_errors.load(Ordering::Relaxed), 0);
        let sent = stats.sent.load(Ordering::Relaxed);
        let underruns = stats.underruns.load(Ordering::Relaxed);
        assert_eq!(sent + underruns, v.len() as u64);
        // With no stall of the pacer, all but a few datagrams hold the mux's content.
        assert!(
            skipped > 0 || underruns <= 5,
            "only {sent} of {} from the mux",
            v.len()
        );
    }

    #[test]
    fn a_late_mux_is_covered_by_nulls_and_skipped() {
        let got = Arc::new(Mutex::new(Vec::new()));
        let mut m = mux();
        let (mut feed, tx) = carrier_output(
            *m.clock(),
            Framing::Udp,
            PerDatagram::SEVEN,
            Duration::from_millis(5),
            Box::new(Collect(got.clone())),
            0,
        );
        let stats = tx.stats.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let epoch = Instant::now();
        let s2 = stop.clone();
        let h = std::thread::spawn(move || run(vec![tx], epoch, PacerTiming::default(), &s2));
        // The mux thread fills the queue once the carrier has started (the pacer has opened
        // it and the mux has claimed its first datagram), then stalls for 50 ms: a mux late
        // after the start.
        while feed.pump(&mut m) == 0 {
            std::thread::sleep(Duration::from_micros(100));
        }
        std::thread::sleep(Duration::from_millis(50));
        // The pump skipped the mux to where the pacer is (the pacer keeps moving, so only the
        // counter is a stable witness).
        feed.pump(&mut m);
        // 50 ms at 950 datagrams/s with a 5 ms lead: tens of datagrams sent as nulls. On a
        // loaded machine the pacer thread may run late itself, so wait for it (not forever).
        let give_up = Instant::now() + Duration::from_secs(10);
        let seen = |m: &Mux| stats.underruns.load(Ordering::Relaxed) > 0 && m.stats().skipped > 0;
        for i in 0.. {
            feed.pump(&mut m);
            std::thread::sleep(Duration::from_millis(1));
            if (i >= 30 && seen(&m)) || Instant::now() > give_up {
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        h.join().unwrap();
        assert!(stats.underruns.load(Ordering::Relaxed) > 0);
        assert!(m.stats().skipped > 0);
    }

    /// A sink with no time of its own, as a file is ([`Sink::untimed`]): the pacer drops no
    /// datagram for being late, so what it is given is the whole stream.
    struct Untimed(Arc<Mutex<Vec<Vec<u8>>>>);
    impl Sink for Untimed {
        fn send(&mut self, d: &[u8]) -> std::io::Result<()> {
            if let Ok(mut v) = self.0.lock() {
                v.push(d.to_vec());
            }
            Ok(())
        }
        fn untimed(&self) -> bool {
            true
        }
    }

    /// Every packet the mux makes goes out (H.222.0 §2.4.3.3: a continuity_counter steps by
    /// one per packet of a PID, and the mux steps it as it makes each packet; SPEC §6.2,
    /// "Continuity counters ... never jump"; SPEC §4.3 and the module documentation: a late
    /// mux costs nulls and delay, never content). Here the mux thread loses the CPU in the
    /// middle of filling the queue (the tap is where the self-check runs; a CPU taken by
    /// other work stops the thread anywhere): it had read the pacer's position, and the
    /// blocks it then makes are for slots the pacer reaches before they are queued.
    ///
    /// Before the fix the pacer sent nulls in their place and threw the blocks away when
    /// they came (`stale`), and the mux's packets were lost: on bagel under load a carrier
    /// file lost 14 packets of a video PID (a continuity error) and the PCR-only packets of
    /// two programs (62 ms between PCRs), in 4 stale blocks.
    #[test]
    fn a_mux_stalled_while_it_fills_loses_nothing_it_made() {
        let ms = Duration::from_millis;
        let got = Arc::new(Mutex::new(Vec::new()));
        let mut m = mux();
        let (mut feed, tx) = carrier_output(
            *m.clock(),
            Framing::Udp,
            PerDatagram::SEVEN,
            ms(5),
            Box::new(Untimed(got.clone())),
            0,
        );
        let stats = tx.stats.clone();
        let stop = AtomicBool::new(false);
        let (g, joiner) = group(vec![tx], PacerTiming::default());
        drop(joiner);
        let epoch = Instant::now() + ms(5);
        std::thread::scope(|s| {
            s.spawn(|| g.run(epoch, &stop));
            for i in 0..150 {
                let mut first = true;
                feed.pump_tap(&mut m, &mut |_| {
                    // the 50th fill stops for 30 ms at its first packet
                    if i == 50 && std::mem::take(&mut first) {
                        std::thread::sleep(ms(30));
                    }
                });
                std::thread::sleep(ms(1));
            }
            // the pacer sends what is queued, then takes the carrier out and ends
            feed.finish();
        });
        let sent = stats.sent.load(Ordering::Relaxed);
        assert_eq!(stats.skipped.load(Ordering::Relaxed), 0);
        assert_eq!(stats.stale.load(Ordering::Relaxed), 0, "blocks thrown away");
        // the ledger of slots: each one the mux made went out with its content
        assert_eq!(
            m.stats().slots,
            7 * sent,
            "{} datagrams",
            got.lock().unwrap().len()
        );
    }

    /// The tap sees the carrier's slot stream as it goes out (SPEC §11.2: the self-check runs
    /// "on a tap of every carrier's slot stream" and checks "PCR value against slot index"):
    /// a slot the pacer sent as nulls because the mux was late is a null packet there too.
    /// Here the mux thread stops for 30 ms between two fills, the pacer sends nulls in
    /// the meantime and the mux skips those slots.
    ///
    /// Before the fix the tap never saw the skipped slots, so the self-check took the packets
    /// after a skip for earlier ones: it reported PCRs off their byte position by hundreds of
    /// µs (`PCR-ACCURACY`, S2) on streams the independent check of the written file found
    /// exact (reload_beside's `the_state_file_moves` on bagel, "PCR drift on two carriers at
    /// once").
    #[test]
    fn the_tap_sees_the_slots_that_went_as_nulls() {
        let ms = Duration::from_millis;
        let got = Arc::new(Mutex::new(Vec::new()));
        let mut m = pcr_mux();
        let (mut feed, tx) = carrier_output(
            *m.clock(),
            Framing::Udp,
            PerDatagram::SEVEN,
            ms(5),
            Box::new(Untimed(got.clone())),
            0,
        );
        let stats = tx.stats.clone();
        let stop = AtomicBool::new(false);
        let (g, joiner) = group(vec![tx], PacerTiming::default());
        drop(joiner);
        let epoch = Instant::now() + ms(5);
        let mut tapped: Vec<u8> = Vec::new();
        std::thread::scope(|s| {
            s.spawn(|| g.run(epoch, &stop));
            for i in 0..150 {
                feed.pump_tap(&mut m, &mut |p| tapped.extend_from_slice(p));
                std::thread::sleep(ms(if i == 50 { 30 } else { 1 }));
            }
            feed.finish();
        });
        assert!(m.stats().skipped > 0, "the mux did not skip");
        assert!(stats.underruns.load(Ordering::Relaxed) > 0);
        let sent: Vec<u8> = got.lock().unwrap().concat();
        // (before the mux's first fill the pacer may have sent nulls already)
        assert!(
            sent.len() >= tapped.len(),
            "{} {}",
            sent.len(),
            tapped.len()
        );
        let (before, rest) = sent.split_at(sent.len() - tapped.len());
        assert!(before.chunks(PACKET_LEN).all(|p| p == Packet::null().0));
        assert!(
            rest == &tapped[..],
            "the tap saw another stream than went out"
        );
    }

    /// A mux with one program and no input: its PCR-only packets on PID 0x31, one per 30 ms
    /// (`pcr_interval`), mark their slots.
    fn pcr_mux() -> Mux {
        Mux::new(tb_mux::MuxConfig {
            programs: vec![tb_mux::ProgramConfig {
                key: tb_mux::ProgramKey(0),
                number: 1,
                video: tb_mux::VideoConfig {
                    pid: tb_ts::Pid::new(0x31).unwrap(),
                    rx_bps: 96_000_000,
                    rate_bps: 2_000_000,
                    buffer_delay: 27_000_000 / 2,
                    es_priority_on_key: false,
                    codec: tb_mux::VideoCodec::Mpeg2,
                    mb: None,
                },
                audio: vec![],
                pcr_interval: 27_000 * 30,
            }],
            rate: tb_mux::TsRate::new(10_000_000).unwrap(),
            stc0: tb_ts::Stc(0),
            periods: tb_mux::Periods::default(),
            stt: None,
            queue_limit: 8,
            token_depth: 2,
        })
        .unwrap()
    }

    /// Whether `p` carries a PCR on PID 0x31 (H.222.0 §2.4.3.4: adaptation_field_control
    /// with an adaptation field, of non-zero length, with PCR_flag set).
    fn has_pcr(p: &[u8]) -> bool {
        let pid = u16::from_be_bytes([p[1] & 0x1F, p[2]]);
        pid == 0x31 && p[3] & 0x20 != 0 && p[4] > 0 && p[5] & 0x10 != 0
    }

    /// The longest wait for a PCR, in slots, from the first packet of `stream` (each packet
    /// with its slot): to the first PCR, and from each PCR to the next. A stream with no PCR
    /// waits its whole length.
    fn longest_pcr_wait(stream: &[(u64, [u8; PACKET_LEN])]) -> u64 {
        let Some(&(first, _)) = stream.first() else {
            return 0;
        };
        let (mut last, mut longest) = (first, 0);
        for (slot, p) in stream {
            if has_pcr(p) {
                longest = longest.max(slot - last);
                last = *slot;
            }
        }
        let end = stream.last().map_or(first, |s| s.0);
        longest.max(end - last)
    }

    /// The packets of RTP datagrams with their slots counted from the first datagram's
    /// (sequence number 0; a skipped datagram leaves its slots out, not its time).
    fn wire_slots(datagrams: &[Vec<u8>]) -> Vec<(u64, [u8; PACKET_LEN])> {
        let mut out = Vec::new();
        for d in datagrams {
            let seq = u64::from(rtp_seq(d));
            let (packets, _) = d[crate::frame::RTP_HEADER..].as_chunks::<PACKET_LEN>();
            for (j, p) in packets.iter().enumerate() {
                out.push((seq * 7 + j as u64, *p));
            }
        }
        out
    }

    /// One carrier started with its two threads in a given order, as a server starts them:
    /// the pacer thread comes up `pacer_after` after the carrier's first slot is due, the mux
    /// thread `mux_after` after it, and the mux keeps its lead until 400 ms after both are
    /// up. The sink is a
    /// socket's (sent by the pacer thread at its time, `max_late` at most) or, with
    /// `untimed`, a file's. Returns the datagrams sent, the packets the tap saw (the
    /// self-check's view, SPEC §11.2) and the counters.
    fn start_in_order(
        pacer_after: Duration,
        mux_after: Duration,
        untimed: bool,
    ) -> (Vec<Vec<u8>>, Vec<[u8; PACKET_LEN]>, Arc<TxStats>) {
        let ms = Duration::from_millis;
        let got = Arc::new(Mutex::new(Vec::new()));
        let mut m = pcr_mux();
        let sink: Box<dyn Sink> = if untimed {
            Box::new(Untimed(got.clone()))
        } else {
            Box::new(Collect(got.clone()))
        };
        let (mut feed, tx) = carrier_output(
            *m.clock(),
            Framing::Rtp { ssrc: 1 },
            PerDatagram::SEVEN,
            ms(20),
            sink,
            0,
        );
        let stats = tx.stats.clone();
        let stop = AtomicBool::new(false);
        let (g, joiner) = group(vec![tx], PacerTiming::default());
        drop(joiner);
        // (slot 0, the carrier's first, is due at the epoch)
        let epoch = Instant::now() + ms(5);
        let wait_until =
            |t: Instant| std::thread::sleep(t.saturating_duration_since(Instant::now()));
        let mut tapped = Vec::new();
        std::thread::scope(|s| {
            s.spawn(|| {
                wait_until(epoch + pacer_after);
                g.run(epoch, &stop);
            });
            wait_until(epoch + mux_after);
            let end = epoch + pacer_after.max(mux_after) + ms(400);
            while Instant::now() < end {
                feed.pump_tap(&mut m, &mut |p| tapped.push(*p));
                std::thread::sleep(ms(1));
            }
            // the pacer sends what is queued, then takes the carrier out and ends
            feed.finish();
        });
        let sent = got.lock().unwrap().clone();
        (sent, tapped, stats)
    }

    /// What the carrier's first packets must be, whichever thread came up first (the
    /// assertion of the two tests below): from the first packet the modulator is sent, and
    /// from the first packet the self-check sees, a PCR within 100 ms and every PCR within
    /// 100 ms of the one before (H.222.0 §2.7.2: "less than or equal to 0.1 s"; TR 101 290
    /// §5.2.2 item 2.3a, PCR_repetition_error); and the self-check sees what goes out (SPEC
    /// §11.2), unless the pacer itself stalled past a datagram's window (`skipped`).
    fn starts_on_time(
        (sent, tapped, stats): (Vec<Vec<u8>>, Vec<[u8; PACKET_LEN]>, Arc<TxStats>),
        case: &str,
    ) {
        let rate = pcr_mux().clock().rate().bps();
        let bound = rate / 10 / (PACKET_LEN as u64 * 8);
        let ms = |slots: u64| slots * PACKET_LEN as u64 * 8 * 1000 / rate;
        let wire = wire_slots(&sent);
        assert!(wire.len() > 1000, "{case}: {} packets sent", wire.len());
        let w = longest_pcr_wait(&wire);
        assert!(
            w <= bound,
            "{case}: the modulator is sent {} ms without a PCR from the carrier's first packet",
            ms(w)
        );
        let tap: Vec<(u64, [u8; PACKET_LEN])> = (0u64..).zip(tapped.iter().copied()).collect();
        let t = longest_pcr_wait(&tap);
        assert!(
            t <= bound,
            "{case}: the self-check sees {} ms without a PCR from the carrier's first packet",
            ms(t)
        );
        if stats.skipped.load(Ordering::Relaxed) == 0 {
            let out: Vec<[u8; PACKET_LEN]> = wire.iter().map(|w| w.1).collect();
            assert!(
                out == tapped,
                "{case}: the self-check saw {} packets, {} went out",
                tapped.len(),
                out.len()
            );
        }
    }

    /// The pacer thread comes up after the carrier's first slot is due, the mux thread at
    /// once (the server's start order: on nixark on 2026-12-07 the pacers came up 24 ms after
    /// it, both carriers skipped 71 datagrams of the mux's first blocks, `skipped`). The
    /// carrier must still begin with its PCR on time: see `starts_on_time`.
    ///
    /// Before the fix a socket's pacer skipped the datagrams whose windows had closed, the
    /// mux's first blocks with them (the self-check had seen them; the modulator never got
    /// them), and the mux skipped to where the pacer was: the self-check saw a hole of nulls
    /// at the carrier's start. A file's pacer sent the backlog at once and gave up what the
    /// mux had not claimed yet: a hole of nulls in the file (reload_beside's
    /// `the_state_file_moves`: 50.9 ms between PCRs at 0.088 s, STATUS §1.6zb).
    #[test]
    fn a_pacer_that_comes_up_late_starts_the_carrier_with_what_the_mux_made() {
        let ms = Duration::from_millis;
        starts_on_time(start_in_order(ms(150), ms(0), false), "a socket");
        starts_on_time(start_in_order(ms(300), ms(0), true), "a file");
    }

    /// The mux thread comes up after the carrier's first slot is due, the pacer at once. The
    /// carrier must still begin with its PCR on time: see `starts_on_time`.
    ///
    /// Before the fix the pacer gave up every datagram from the carrier's first as nulls
    /// until the mux came: the modulator was sent 150 ms of nulls before the first PCR, and
    /// the self-check, which began with the mux's first slot, saw none of them.
    #[test]
    fn a_mux_that_comes_up_late_starts_the_carrier_with_what_it_made() {
        let ms = Duration::from_millis;
        starts_on_time(start_in_order(ms(0), ms(150), false), "a socket");
        starts_on_time(start_in_order(ms(0), ms(150), true), "a file");
    }

    fn rtp_seq(d: &[u8]) -> u16 {
        u16::from_be_bytes([d[2], d[3]])
    }

    fn rtp_ts(d: &[u8]) -> u32 {
        u32::from_be_bytes([d[4], d[5], d[6], d[7]])
    }

    /// One send seen by a [`Timed`] sink: the carrier, the simulated time in ns, the bytes.
    type Sends = Arc<Mutex<Vec<(usize, u64, Vec<u8>)>>>;

    /// A sink that notes the simulated time of every send, and refuses those `refuse` picks.
    struct Timed {
        carrier: usize,
        now: Arc<AtomicU64>,
        log: Sends,
        calls: u64,
        refuse: fn(u64) -> bool,
    }

    impl Sink for Timed {
        fn send(&mut self, d: &[u8]) -> std::io::Result<()> {
            let t = self.now.load(Ordering::Relaxed);
            self.log.lock().unwrap().push((self.carrier, t, d.to_vec()));
            self.calls += 1;
            if (self.refuse)(self.calls) {
                return Err(std::io::ErrorKind::WouldBlock.into());
            }
            Ok(())
        }
    }

    /// A pacer thread on simulated time: the loop of [`run`] with a clock that the test owns.
    /// Every reading of the clock costs 1 µs, a sleep ends exactly when asked, and the thread
    /// loses the CPU for `len` at each `(at, len)` of `stalls` (ns since the start).
    struct Sim {
        base: Instant,
        epoch: Instant,
        now: Arc<AtomicU64>,
        log: Sends,
        carriers: Vec<CarrierTx>,
        feeds: Vec<(Feeder, Mux)>,
        clock: SlotClock,
    }

    const MS: u64 = 1_000_000;

    impl Sim {
        fn new(carriers: usize, refuse: fn(u64) -> bool) -> Sim {
            let base = Instant::now();
            let now = Arc::new(AtomicU64::new(0));
            let log: Sends = Arc::default();
            let mut sim = Sim {
                base,
                epoch: base + Duration::from_millis(1),
                now: now.clone(),
                log: log.clone(),
                carriers: vec![],
                feeds: vec![],
                clock: *mux_at(tb_mux::TsRate::DEFAULT).clock(),
            };
            for carrier in 0..carriers {
                let m = mux_at(tb_mux::TsRate::DEFAULT);
                let (feed, tx) = carrier_output(
                    *m.clock(),
                    Framing::Rtp { ssrc: 1 },
                    PerDatagram::SEVEN,
                    Duration::from_millis(20),
                    Box::new(Timed {
                        carrier,
                        now: now.clone(),
                        log: log.clone(),
                        calls: 0,
                        refuse,
                    }),
                    0,
                );
                sim.carriers.push(tx);
                sim.feeds.push((feed, m));
            }
            sim
        }

        fn run(&mut self, timing: PacerTiming, until: u64, stalls: &[(u64, u64)]) {
            let (base, now) = (self.base, self.now.clone());
            let mut clock = || base + Duration::from_nanos(now.fetch_add(1_000, Ordering::Relaxed));
            let mut stalls = stalls.iter().peekable();
            while self.now.load(Ordering::Relaxed) < until {
                if let Some(&(_, len)) =
                    stalls.next_if(|&&(at, _)| self.now.load(Ordering::Relaxed) >= at)
                {
                    self.now.fetch_add(len, Ordering::Relaxed);
                }
                // The mux threads are never late here.
                for (f, m) in &mut self.feeds {
                    f.pump(m);
                }
                match pass(&mut self.carriers, self.epoch, timing, &mut clock) {
                    Pass::Sent => {}
                    Pass::Idle(None) => break,
                    Pass::Idle(Some(due)) => {
                        let wake = (due - timing.wake_early - base).as_nanos() as u64;
                        self.now.fetch_max(wake, Ordering::Relaxed);
                    }
                }
            }
        }

        /// The sends of one carrier: time in ns and datagram.
        fn sends(&self, carrier: usize) -> Vec<(u64, Vec<u8>)> {
            let log = self.log.lock().unwrap();
            log.iter()
                .filter(|s| s.0 == carrier)
                .map(|s| (s.1, s.2.clone()))
                .collect()
        }

        /// The first slot of the datagram of `carrier` with RTP sequence number `seq` (no
        /// wrap: the tests send fewer than 2¹⁶): sequence number 0 is the carrier's first
        /// datagram, its start.
        fn slot(&self, carrier: usize, seq: u16) -> u64 {
            self.carriers[carrier].schedule.start + u64::from(seq) * 7
        }

        /// The due time, in ns of simulated time, of the datagram of `carrier` with RTP
        /// sequence number `seq`.
        fn due(&self, carrier: usize, seq: u16) -> u64 {
            let since_epoch = self.clock.nanos(self.slot(carrier, seq)) as u64;
            (self.epoch - self.base).as_nanos() as u64 + since_epoch
        }
    }

    /// The bound of the module documentation: the most datagrams of one carrier at
    /// 38.8 Mbit/s, seven packets each, that may be sent in any interval of `t` ns.
    fn bound(t: u64, timing: PacerTiming) -> u64 {
        let span = u128::from(t) + (timing.max_late + timing.batch).as_nanos();
        let period_bits = 7 * PACKET_LEN as u128 * 8 * 1_000_000_000;
        (span * u128::from(tb_mux::TsRate::DEFAULT.bps()) / period_bits) as u64 + 2
    }

    #[test]
    fn a_stalled_pacer_skips_and_never_bursts() {
        let timing = PacerTiming::default();
        let mut sim = Sim::new(2, |_| false);
        // 500 ms without the CPU (the audit's case), then 3 ms (inside `max_late`: nothing is
        // lost), then 7 ms.
        let stalls = [(200 * MS, 500 * MS), (800 * MS, 3 * MS), (900 * MS, 7 * MS)];
        sim.run(timing, 1000 * MS, &stalls);

        for carrier in 0..2 {
            let sends = sim.sends(carrier);
            let stats = &sim.carriers[carrier].stats;
            // About 0.49 s of 3,685 datagrams/s were sent, the rest skipped.
            assert!(sends.len() > 1700 && sends.len() < 1900, "{}", sends.len());

            // The invariant, for every interval that starts and ends at a send: no more than
            // rate × (T + max_late + batch) + 2 datagrams.
            for (i, a) in sends.iter().enumerate() {
                for (j, b) in sends.iter().enumerate().skip(i) {
                    let n = (j - i + 1) as u64;
                    let t = b.0 - a.0;
                    assert!(
                        n <= bound(t, timing),
                        "{n} datagrams in {t} ns, sends {i}..={j} of carrier {carrier}"
                    );
                }
            }
            // The audit's measure: the 10 ms after the long stall. Nominal 37; it was 1,880.
            let after = |t: u64| {
                sends
                    .iter()
                    .filter(|s| s.0 >= t && s.0 < t + 10 * MS)
                    .count()
            };
            let burst = after(700 * MS);
            assert!(
                burst as u64 <= bound(10 * MS, timing) && burst < 60,
                "{burst}"
            );

            // Every datagram was sent inside its own window, with its own timestamp.
            let (early, late) = (
                timing.batch.as_nanos() as u64,
                timing.max_late.as_nanos() as u64,
            );
            for (t, d) in &sends {
                let due = sim.due(carrier, rtp_seq(d));
                assert!(*t + early >= due && *t <= due + late, "sent {t}, due {due}");
                let stc = sim.clock.stc(sim.slot(carrier, rtp_seq(d))).0;
                assert_eq!(rtp_ts(d), (stc / 300) as u32);
            }

            // The sequence numbers leave a gap exactly where datagrams were skipped, and the
            // counter says how many. The 3 ms stall lost nothing.
            let mut gaps = 0u64;
            for w in sends.windows(2) {
                let gap = u64::from(rtp_seq(&w[1].1) - rtp_seq(&w[0].1) - 1);
                assert!(gap == 0 || w[1].0 < 800 * MS || w[1].0 >= 900 * MS);
                gaps += gap;
            }
            let skipped = stats.skipped.load(Ordering::Relaxed);
            assert_eq!(gaps, skipped);
            // (500 + 7 − 2 × 5) ms of datagrams, less the catch-up: about 1,830.
            assert!(skipped > 1800 && skipped < 1900, "{skipped}");

            // The blocks dropped with the skipped datagrams are not stale; after a skip the
            // mux is at most a few datagrams behind (nulls), and all else is its content.
            assert_eq!(stats.stale.load(Ordering::Relaxed), 0);
            let underruns = stats.underruns.load(Ordering::Relaxed);
            assert!(underruns <= 2 * 21, "{underruns}");
            assert_eq!(
                stats.sent.load(Ordering::Relaxed) + underruns,
                sends.len() as u64
            );
            assert_eq!(stats.send_errors.load(Ordering::Relaxed), 0);
        }

        // The carriers take turns, also while both catch up: neither sends two in a row.
        let log = sim.log.lock().unwrap();
        assert!(log.windows(2).all(|w| w[0].0 != w[1].0));
    }

    #[test]
    fn without_the_send_window_the_same_stall_is_a_burst() {
        // The check of the test above: with the window opened wide (the pacer as it was), the
        // backlog of the stall goes out at once.
        let timing = PacerTiming {
            max_late: Duration::from_secs(3600),
            ..PacerTiming::default()
        };
        let mut sim = Sim::new(1, |_| false);
        sim.run(timing, 800 * MS, &[(200 * MS, 500 * MS)]);
        let sends = sim.sends(0);
        let burst = sends.iter().filter(|s| s.0 >= 700 * MS && s.0 < 710 * MS);
        assert!(burst.count() > 1800);
        assert_eq!(sim.carriers[0].stats.skipped.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_refused_send_is_counted_and_not_sent_again() {
        // The socket refuses every third datagram (a full transmit queue).
        let mut sim = Sim::new(1, |call| call % 3 == 0);
        // (the carrier starts the mux's lead, 20 ms, after the pacer's first turn)
        sim.run(PacerTiming::default(), 120 * MS, &[]);
        let sends = sim.sends(0);
        assert!(sends.len() > 300, "{}", sends.len());
        // Every datagram was offered to the sink once, in order: none came back later.
        for w in sends.windows(2) {
            assert_eq!(rtp_seq(&w[1].1), rtp_seq(&w[0].1) + 1);
        }
        let stats = &sim.carriers[0].stats;
        assert_eq!(
            stats.send_errors.load(Ordering::Relaxed),
            sends.len() as u64 / 3
        );
        assert_eq!(stats.skipped.load(Ordering::Relaxed), 0);
        // And the pace is the nominal one, from the first send to the last.
        let span = sends.last().unwrap().0 - sends[0].0;
        assert!(sends.len() as u64 <= bound(span, PacerTiming::default()));
    }

    #[test]
    fn the_schedule_releases_a_datagram_only_inside_its_window() {
        let timing = PacerTiming::default();
        let epoch = Instant::now();
        let mut s = Schedule {
            clock: *mux_at(tb_mux::TsRate::DEFAULT).clock(),
            per: 7,
            start: 14,
            next: 14,
        };
        // Clock readings that move on by 0 to 12 ms in steps of pseudo-random length.
        let (mut now, mut x) = (epoch, 1u64);
        let (mut released, mut skipped_total, mut last) = (0u64, 0u64, None);
        for _ in 0..200_000 {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let step = if x >> 60 == 0 {
                (x >> 20) % 12_000_000
            } else {
                (x >> 20) % 300_000
            };
            now += Duration::from_nanos(step);
            let before = s.next;
            let (skipped, turn) = s.turn(epoch, now, timing);
            skipped_total += skipped;
            let resumed = before + skipped * 7;
            if skipped > 0 {
                // The last one skipped was really too late; nothing was skipped needlessly.
                assert!(s.due(epoch, resumed - 7) + timing.max_late < now);
            }
            match turn {
                Turn::Send(r) => {
                    assert_eq!(r.first, resumed);
                    let due = s.due(epoch, r.first);
                    assert!(due <= now + timing.batch && now <= due + timing.max_late);
                    assert_eq!(u64::from(r.seq), ((r.first - 14) / 7) & 0xFFFF);
                    assert!(last.is_none_or(|l| l < r.first));
                    last = Some(r.first);
                    released += 1;
                }
                Turn::Wait(due) => {
                    assert_eq!(due, s.due(epoch, s.next));
                    assert!(due > now + timing.batch);
                }
            }
        }
        // Each datagram was released or skipped, never both.
        assert_eq!(released + skipped_total, (s.next - 14) / 7);
        assert!(released > 10_000 && skipped_total > 1_000);
    }
}
