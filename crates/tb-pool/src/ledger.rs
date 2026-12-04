//! The decoders on the card as a ledger (SPEC §13.4): which inputs are let onto the card,
//! what is promised to each and since when, who was told to leave. The server's
//! `admit::Decoders` holds one and calls it; what `admit` keeps for itself is what touches
//! the state file (the region kept, what changed since it was written).
//!
//! This is the bookkeeping that was `admit.rs`'s own until 2026-12-02, moved here so that
//! Verus checks the code the server runs: the iterator chains are loops, the sort of an
//! eviction's order is a search for the next candidate. It was moved unchanged in what it
//! did (a test ran it beside the code as it was); since then it differs where the
//! contracts found that code wrong, and the server's test
//! `admit::tests::the_ledger_keeps_its_invariants` checks the steps' preconditions and
//! answers over random sequences of calls.
//!
//! The contracts are those written from SPEC alone (`blind`, section F), as far as the code
//! keeps them:
//!
//! - **Every promise an input holds is in the budget** ([`counted`]): kept by every step.
//! - **The budget holds nothing but what the inputs hold, and only an input that is let on
//!   holds a promise** ([`tight`]): kept by every step. `evict` settles the promise of each
//!   input it takes off the card: the input gave it up (the server's test
//!   `a_promise_is_not_lost_when_its_holder_leaves_and_comes_back`; until 2026-12-02 the
//!   promise stayed with an input that was not let on, the next promise was written over
//!   it, and the budget counted the first for good).
//! - **One told to leave is not let on** ([`left`]): kept by every step. `sample` may let
//!   an input on again before its thread has reported that it left: the word is taken
//!   back, and the mark with it (`one_told_to_leave_and_let_on_again_can_leave_again`;
//!   until 2026-12-02 the mark stayed for good, the input could not be told to leave again
//!   and every later eviction counted its decoder as memory about to come free). The
//!   contract written from SPEC had it the other way (`blind::post_sample`: nobody still
//!   leaving is let on). That is more than SPEC says ("they come back when the card has
//!   room") and costs the input a minute in software for nothing when the card has room
//!   again within the second: an error of the contract, decided for the code's reading.
//! - **A promise ends on evidence** ([`after_taken`], `blind::settled_means_taken`): `sample`
//!   settles a promise only when its holder's decoder is reported on the card and has been
//!   for the time the caller gives (the memory is in the free memory read by then), and
//!   `evict` when the holder gives it up. Until 2026-12-02 a promise ended by its age alone
//!   (20 s): an input let on after the start is moved onto the card by the placement
//!   governor a minute or more later, so its promise ended with no byte taken and the same
//!   free memory was granted to the next input that waited, every 20 s
//!   (`free_memory_is_granted_once_while_a_decoder_let_on_has_not_started`). SPEC had both
//!   readings (`blind`, VAGUE 6); the ledger's is the one that keeps the account.
//! - **A region is not a promise** (`start`): the grant at start holds each decoder's
//!   promise and its picture region, and the input holds the decoder's part. The server
//!   makes the regions before the free memory is read again.
//! - **One account**: when `start` or `sample` lets an input on, the free memory read (less
//!   what is held for the server) holds every promise the budget counts and the floor.
//! - **Who leaves**: every input `evict` returns could give (let on, not leaving, and
//!   either its decoder is on the card or it holds a promise), leaves once, and the
//!   selection keeps `select::ok` for the inputs' importances ([`by_the_rule`]); nothing
//!   else changes.
//!
//! **What must come free** (`evict`; not a contract here: tests have the numbers). The
//! extent and the floor, and what is still to be taken out of the free memory read: the
//! promises of inputs whose decoders are not on the card. Less what is free, and what the
//! decoders already told to leave will give. A promise of a holder whose decoder is on the
//! card is not in it: that decoder has its memory, the free memory read has lost it, and
//! the promise ends within seconds. SPEC had "the extent, the floor and what is promised",
//! which counted the memory of every decoder that had just started a second time (and at
//! start its region with it): an extent 56 MiB short took all eight decoders off the card
//! (`an_eviction_while_decoders_start_takes_what_is_short`). One that leaves gives its
//! kind's estimate if its decoder is on the card (when it has left); if it is not, the
//! promise it holds, at once. They are taken in the order of importance, the least first
//! and among equals the one let on last, until the need is covered; then, of the
//! importance of the last one taken, whoever the need does not take stays (not proven:
//! `admit::tests::nobody_leaves_whom_the_need_does_not_take`). What is proven of the
//! selection is the rule of `select`, which is run on it.
//!
//! **The measurement** (not a contract here: tests have it, `admit::tests`). What the
//! decoders hold is read against the threads' reports, which are up to a second old and
//! say "on the card" only once a picture was decoded there. So a read is used only from a
//! time in which the reports did not change, and the least of them: the decoders are
//! measured when no input has come onto the card, left it or changed its kind for `settle`
//! ticks, at the least remainder read in that time (the read at which a change was first
//! seen is not among them), and then again after as long. A decoder that opens or closes
//! between its report and the read raises some reads or is seen as a change; it does not
//! raise the least of twenty. (Until 2026-12-02 the memory read now was divided by the
//! reports of the last second whenever no promise stood: one decoder that opened in
//! between doubled the measurement of two, and the estimate kept it.)
//!
//! Not stated here (tests have it, `admit::tests`): how many `start` lets on, what the
//! measurement gives each kind, that `evict` takes the least important first.

#![allow(
    clippy::ptr_arg,
    clippy::collapsible_if,
    clippy::needless_range_loop,
    clippy::manual_unwrap_or,
    clippy::assign_op_pattern,
    reason = "the forms the verifier takes: loops over indices, plain conditions"
)]

use vstd::prelude::*;

use crate::budget::{Budget, Estimate};
use crate::select::{Cand, Pick, sound};

verus! {

/// The kind of an input whose pictures have not been seen.
pub const UNKNOWN: u32 = 0;

/// The least picture region an input is given, bytes (16 MiB).
pub const REGION_LEAST: u64 = 16_777_216;

/// A time, or a length of time, in 27 MHz ticks. A type of its own where the ledger is
/// called: its steps take times beside bytes, both 64-bit numbers, and a time passed for
/// bytes is then not a program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ticks(pub u64);

/// One input.
#[derive(Debug, Clone, Copy, Default)]
pub struct Input {
    /// Its kind's key ([`UNKNOWN`] until its pictures are seen).
    pub kind: u32,
    /// Its decoder runs on the card now (the decoder thread's report).
    pub on_card: bool,
    /// It may: the budget granted it.
    pub allowed: bool,
    /// What is promised to it and not yet settled: bytes of the card's free memory that its
    /// decoder has yet to take.
    pub promised: u64,
    /// Since when its decoder may have been taking them, 27 MHz ticks: when the promise was
    /// made, or the last time its decoder was seen not to be on the card.
    pub since: u64,
    /// The picture region it needs, as reported.
    pub need: u64,
    /// Its program's importance, as reported.
    pub prio: i32,
    /// It was told to leave the card and its thread has not reported that it has.
    pub leaving: bool,
}

/// The ledger of the decoders on one card.
#[derive(Debug)]
pub struct Ledger {
    /// The card's budget: the floor, and what is promised to the inputs.
    pub budget: Budget,
    /// What a decoder of a kind never measured is taken to need.
    pub prior: u64,
    /// Each kind's estimate, in the order the kinds were first measured.
    pub est: Vec<(u32, Estimate)>,
    /// The inputs, by index.
    pub inputs: Vec<Input>,
    /// Bytes in use on the card that are neither the server's nor the decoders'.
    pub other: u64,
    /// Bytes of the card the server waits to take for itself: no input is let on with them.
    pub hold: u64,
    /// An input came onto the card, left it, or changed its kind there, by the reports
    /// since the last sample.
    pub moved: bool,
    /// Since when none has, as sampled, 27 MHz ticks; or the last measurement.
    pub quiet: u64,
    /// The least the decoders were read to hold since then, bytes (`u64::MAX`: no read).
    pub low: u64,
}

/// What the first `n` inputs hold of promises, together.
pub open spec fn held(s: Seq<Input>, n: nat) -> int
    decreases n,
{
    if n == 0 {
        0
    } else {
        held(s, (n - 1) as nat) + s[n - 1].promised
    }
}

/// Every promise an input holds is in the budget.
pub open spec fn counted(l: Ledger) -> bool {
    held(l.inputs@, l.inputs@.len()) <= l.budget.promised
}

/// A promise is held only by an input that is let on.
pub open spec fn holders_on(s: Seq<Input>) -> bool {
    forall|i: int| 0 <= i < s.len() ==> ((#[trigger] s[i]).promised > 0 ==> s[i].allowed)
}

/// The budget holds what the inputs hold and nothing else, and only an input that is let on
/// holds a promise (`blind::ledger`).
pub open spec fn tight(l: Ledger) -> bool {
    held(l.inputs@, l.inputs@.len()) == l.budget.promised && holders_on(l.inputs@)
}

/// One told to leave is not let on (`blind::ledger`).
pub open spec fn left(s: Seq<Input>) -> bool {
    forall|i: int| 0 <= i < s.len() ==> ((#[trigger] s[i]).leaving ==> !s[i].allowed)
}

/// An input can give: it is let on and was not told to leave, and its decoder is on the
/// card (it gives the decoder's memory) or it holds a promise (it gives that).
pub open spec fn can_give(x: Input) -> bool {
    x.allowed && !x.leaving && (x.on_card || x.promised > 0)
}

/// The picture regions of the first `n` inputs, of which `on` are let on, each `region`
/// bytes.
pub open spec fn regions_of(on: Seq<bool>, region: u64, n: nat) -> int
    decreases n,
{
    if n == 0 {
        0
    } else {
        regions_of(on, region, (n - 1) as nat) + if on[n - 1] {
            region as int
        } else {
            0
        }
    }
}

/// The regions of the same inputs are the same, and not less than nothing.
pub proof fn lemma_regions_same(s: Seq<bool>, t: Seq<bool>, region: u64, n: nat)
    requires
        n <= s.len(),
        n <= t.len(),
        forall|i: int| 0 <= i < n ==> s[i] == t[i],
    ensures
        regions_of(s, region, n) == regions_of(t, region, n),
        regions_of(s, region, n) >= 0,
    decreases n,
{
    if n > 0 {
        lemma_regions_same(s, t, region, (n - 1) as nat);
    }
}

/// The inputs `r` were chosen by the rule of every selection under a shortage
/// (`select::ok`), among candidates with the inputs' importances of which only those that
/// can give give anything.
pub open spec fn by_the_rule(s: Seq<Input>, r: Seq<usize>) -> bool {
    exists|c: Seq<Cand>, need: u64, k: Seq<Pick>|
        {
            &&& #[trigger] crate::select::ok(c, need, k)
            &&& c.len() == s.len()
            &&& k.len() == r.len()
            &&& forall|i: int| 0 <= i < c.len() ==> (#[trigger] c[i]).prio == s[i].prio
            &&& forall|i: int| 0 <= i < c.len() ==> ((#[trigger] c[i]).most > 0 ==> can_give(s[i]))
            &&& forall|j: int| 0 <= j < k.len() ==> (#[trigger] k[j]).cand == r[j]
        }
}

pub proof fn lemma_held_nonneg(s: Seq<Input>, n: nat)
    ensures
        held(s, n) >= 0,
    decreases n,
{
    if n > 0 {
        lemma_held_nonneg(s, (n - 1) as nat);
    }
}

/// One input holds no more than all of them.
pub proof fn lemma_held_one(s: Seq<Input>, a: int, n: nat)
    requires
        0 <= a < n,
    ensures
        s[a].promised <= held(s, n),
    decreases n,
{
    if a == n - 1 {
        lemma_held_nonneg(s, (n - 1) as nat);
    } else {
        lemma_held_one(s, a, (n - 1) as nat);
    }
}

/// What changing one input's promise does to what they hold.
pub proof fn lemma_held_update(s: Seq<Input>, a: int, v: Input, n: nat)
    requires
        0 <= a < s.len(),
        n <= s.len(),
    ensures
        held(s.update(a, v), n) == held(s, n) + if a < n {
            v.promised - s[a].promised
        } else {
            0
        },
    decreases n,
{
    if n > 0 {
        lemma_held_update(s, a, v, (n - 1) as nat);
    }
}

/// Inputs with the same promises hold the same.
pub proof fn lemma_held_same(s: Seq<Input>, t: Seq<Input>, n: nat)
    requires
        n <= s.len(),
        n <= t.len(),
        forall|i: int| 0 <= i < n ==> (#[trigger] s[i]).promised == t[i].promised,
    ensures
        held(s, n) == held(t, n),
    decreases n,
{
    if n > 0 {
        lemma_held_same(s, t, (n - 1) as nat);
    }
}

impl Ledger {
    /// A ledger that keeps `floor` bytes of the card free, takes a decoder of a kind never
    /// measured to need `prior` bytes, and starts from the estimates `est`.
    pub fn new(floor: u64, prior: u64, est: Vec<(u32, Estimate)>) -> (r: Ledger)
        ensures
            tight(r),
            left(r.inputs@),
            r.inputs@.len() == 0,
            r.budget.floor == floor,
            r.budget.promised == 0,
            r.hold == 0,
    {
        Ledger {
            budget: Budget::new(floor),
            prior,
            est,
            inputs: Vec::new(),
            other: 0,
            hold: 0,
            moved: false,
            quiet: 0,
            low: u64::MAX,
        }
    }

    /// A kind's estimate. A kind neither measured nor kept: as the kinds measured in this
    /// run, at their largest (of several as large, the one measured last); if none was
    /// yet, as the kinds that were kept, at their largest; else the prior. (What was kept
    /// for a kind that this run has not seen is that kind's alone once the run has
    /// measured: a value kept wrongly for an input that is gone does not weigh on the
    /// others for good.)
    pub fn estimate(&self, kind: u32) -> (r: Estimate) {
        let n = self.est.len();
        let mut j: usize = 0;
        while j < n
            invariant
                j <= n,
                n == self.est@.len(),
            decreases n - j,
        {
            if self.est[j].0 == kind {
                return self.est[j].1;
            }
            j += 1;
        }
        let mut best = Estimate::new(self.prior);
        let mut key: u64 = 0;
        let mut any = false;
        let mut of_run = false;
        let mut j: usize = 0;
        while j < n
            invariant
                j <= n,
                n == self.est@.len(),
            decreases n - j,
        {
            let e = self.est[j].1;
            let k = e.bytes.saturating_add(e.surprise);
            let run = e.seen > 0;
            if !any || (run && !of_run) || (run == of_run && k >= key) {
                best = e;
                key = k;
                any = true;
                of_run = run;
            }
            j += 1;
        }
        best
    }

    /// What is promised to a decoder of `kind`: its estimate and margin.
    pub fn promise(&self, kind: u32) -> (r: u64) {
        match self.estimate(kind).promise() {
            Some(p) => p,
            None => u64::MAX,
        }
    }

    /// At start, before any decoder runs (`admit::Decoders::start`): which of `n` inputs
    /// get a decoder on the card, and the bytes of the picture region each of them gets.
    ///
    /// An input is let on when the free memory read holds its decoder's promise and its
    /// region beside the promises and regions of those let on before it and the floor. What
    /// it then holds as a promise is the decoder's part alone: the regions are the
    /// server's, made right after this, and are in the next read of the free memory; the
    /// decoder's memory is the driver's, taken when the worker opens it. (Until 2026-12-02
    /// the region was in the promise, and from the next read until the promise ended it
    /// was counted twice: `blind`, VAGUE 2.)
    ///
    /// Proven: the inputs are these `n` and nobody else; each one let on holds a promise
    /// made `now`, the same for all, and together they hold exactly what the budget's
    /// promises grew by; a ledger with nothing promised is tight afterwards; they are let
    /// on in their order as far as that goes (one refused, all after it are); if any is
    /// let on, the free memory read holds every promise, every region ([`regions_of`]) and
    /// the floor; and one not let on would not have fitted with what one let on was given.
    pub fn start(&mut self, in_use_not_ours: u64, free: u64, n: usize, region: u64, now: Ticks) -> (r: (
        Vec<bool>,
        u64,
    ))
        ensures
            final(self).inputs@.len() == n,
            r.0@.len() == n,
            final(self).budget.floor == old(self).budget.floor,
            final(self).other == in_use_not_ours,
            final(self).hold == old(self).hold,
            final(self).est@ == old(self).est@,
            final(self).prior == old(self).prior,
            forall|i: int| 0 <= i < n ==> r.0@[i] == (#[trigger] final(self).inputs@[i]).allowed,
            forall|i: int|
                0 <= i < n ==> {
                    let x = #[trigger] final(self).inputs@[i];
                    &&& !x.leaving && !x.on_card
                    &&& x.allowed ==> x.since == now.0
                    &&& !x.allowed ==> x.promised == 0
                },
            forall|i: int, j: int|
                0 <= i < n && 0 <= j < n && (#[trigger] final(self).inputs@[i]).allowed && (
                #[trigger] final(self).inputs@[j]).allowed ==> final(self).inputs@[i].promised
                    == final(self).inputs@[j].promised,
            // the promises: exactly what the inputs hold
            held(final(self).inputs@, n as nat) == final(self).budget.promised - old(self).budget.promised,
            old(self).budget.promised == 0 ==> tight(*final(self)),
            counted(*final(self)),
            left(final(self).inputs@),
            // in their order as far as that goes
            forall|i: int, j: int| 0 <= i < j < n && #[trigger] r.0@[j] ==> #[trigger] r.0@[i],
            // one account: the promises, the regions and the floor
            forall|i: int|
                0 <= i < n && #[trigger] r.0@[i] ==> free >= final(self).budget.promised + regions_of(
                    r.0@,
                    r.1,
                    n as nat,
                ) + final(self).budget.floor,
            // and the other direction: the rest did not fit
            forall|i: int, j: int|
                0 <= i < n && 0 <= j < n && !(#[trigger] r.0@[i]) && #[trigger] r.0@[j] ==> free
                    < final(self).inputs@[j].promised + r.1 + final(self).budget.promised + regions_of(
                    r.0@,
                    r.1,
                    n as nat,
                ) + final(self).budget.floor,
    {
        let now = now.0;
        self.other = in_use_not_ours;
        self.moved = false;
        self.quiet = now;
        self.low = u64::MAX;
        let mut inputs: Vec<Input> = Vec::new();
        let mut i: usize = 0;
        while i < n
            invariant
                i <= n,
                inputs@.len() == i,
                forall|k: int|
                    0 <= k < i ==> (#[trigger] inputs@[k]) == (Input {
                        kind: 0,
                        on_card: false,
                        allowed: false,
                        promised: 0,
                        since: 0,
                        need: 0,
                        prio: 0,
                        leaving: false,
                    }),
            decreases n - i,
        {
            inputs.push(
                Input {
                    kind: 0,
                    on_card: false,
                    allowed: false,
                    promised: 0,
                    since: 0,
                    need: 0,
                    prio: 0,
                    leaving: false,
                },
            );
            i += 1;
        }
        self.inputs = inputs;
        let p = self.promise(UNKNOWN);
        let promise = if p < self.prior {
            p
        } else {
            self.prior
        };
        let d = if n > 1 {
            n
        } else {
            1
        } as u64;
        let share = free.saturating_sub(self.budget.floor) / d;
        let room = share.saturating_sub(promise) & !0x000f_ffffu64;
        let most = if room > REGION_LEAST {
            room
        } else {
            REGION_LEAST
        };
        let region = if region < most {
            region
        } else {
            most
        };
        // what an input takes of the free memory read: its decoder's promise and its region
        let (want, fits) = match promise.checked_add(region) {
            Some(w) => (w, true),
            None => (u64::MAX, false),
        };
        // the account with the regions counted beside the promises, for the grants here
        let mut all = self.budget;
        let mut on: Vec<bool> = Vec::new();
        let ghost p0 = self.budget.promised;
        let ghost mut refused = false;
        proof {
            assert forall|k: int| 0 <= k < n implies (#[trigger] self.inputs@[k]).promised == 0 by {}
            lemma_zero(self.inputs@, n as nat);
        }
        let mut k: usize = 0;
        while k < n
            invariant
                k <= n,
                n == self.inputs@.len(),
                on@.len() == k,
                self.budget.floor == old(self).budget.floor,
                all.floor == self.budget.floor,
                all.promised == self.budget.promised + regions_of(on@, region, k as nat),
                regions_of(on@, region, k as nat) >= 0,
                fits ==> want == promise + region,
                !fits ==> promise + region > u64::MAX,
                self.other == in_use_not_ours,
                self.hold == old(self).hold,
                self.est@ == old(self).est@,
                self.prior == old(self).prior,
                p0 == old(self).budget.promised,
                forall|i: int| 0 <= i < k ==> on@[i] == (#[trigger] self.inputs@[i]).allowed,
                forall|i: int|
                    0 <= i < n ==> {
                        let x = #[trigger] self.inputs@[i];
                        &&& !x.leaving && !x.on_card
                        &&& x.allowed ==> x.since == now && x.promised == promise && i < k
                        &&& !x.allowed ==> x.promised == 0
                    },
                held(self.inputs@, n as nat) == self.budget.promised - p0,
                refused ==> free < promise + region + all.promised + all.floor,
                forall|i: int| 0 <= i < k && !(#[trigger] on@[i]) ==> refused,
                forall|i: int, j: int| 0 <= i < j < k && #[trigger] on@[j] ==> #[trigger] on@[i],
                forall|i: int| 0 <= i < k && #[trigger] on@[i] ==> free >= all.promised + all.floor,
            decreases n - k,
        {
            let ghost before = self.inputs@;
            let ghost on0 = on@;
            if fits && all.grant(free, want, true) {
                let x = self.inputs[k];
                if self.budget.grant(free, promise, true) {
                    self.inputs[k] = Input { allowed: true, promised: promise, since: now, ..x };
                    proof {
                        lemma_held_update(before, k as int, self.inputs@[k as int], n as nat);
                        assert(self.inputs@ == before.update(k as int, self.inputs@[k as int]));
                    }
                } else {
                    // (not reached: the decoder's part fits wherever the whole did)
                    proof {
                        assert(false);
                    }
                }
            } else {
                proof {
                    refused = true;
                }
            }
            let a = self.inputs[k].allowed;
            on.push(a);
            proof {
                lemma_regions_same(on0, on@, region, k as nat);
            }
            k += 1;
        }
        proof {
            lemma_held_nonneg(self.inputs@, n as nat);
        }
        (on, region)
    }

    /// What decoder thread `index` reports: its input's kind, whether its decoder runs on
    /// the card now, the picture region it needs, its importance. A report from an index
    /// nobody is listed at changes nothing.
    ///
    /// Proven: no promise is made or settled, nobody is let on or off; one that reports it
    /// has left is no longer leaving. (An input that comes onto the card, leaves it or
    /// changes its kind there is noted for the measurement: `moved`. A kind first seen is
    /// no change of the decoder.)
    pub fn report(&mut self, index: usize, kind: u32, on_card: bool, need: u64, prio: i32)
        ensures
            final(self).inputs@.len() == old(self).inputs@.len(),
            final(self).budget == old(self).budget,
            final(self).est@ == old(self).est@,
            final(self).other == old(self).other,
            final(self).hold == old(self).hold,
            final(self).prior == old(self).prior,
            forall|i: int|
                0 <= i < old(self).inputs@.len() && i != index ==> (#[trigger] final(self).inputs@[i]) == old(self).inputs@[i],
            index < old(self).inputs@.len() ==> final(self).inputs@[index as int] == (Input {
                kind,
                on_card,
                need,
                prio,
                leaving: old(self).inputs@[index as int].leaving && on_card,
                ..old(self).inputs@[index as int]
            }),
            counted(*old(self)) ==> counted(*final(self)),
            tight(*old(self)) ==> tight(*final(self)),
            left(old(self).inputs@) ==> left(final(self).inputs@),
    {
        if index < self.inputs.len() {
            let x = self.inputs[index];
            let ghost before = self.inputs@;
            if x.on_card != on_card || (on_card && x.kind != kind && x.kind != UNKNOWN) {
                self.moved = true;
            }
            self.inputs[index] = Input { kind, on_card, need, prio, leaving: x.leaving && on_card, ..x };
            proof {
                lemma_held_same(before, self.inputs@, before.len());
            }
        }
    }

    /// Once a second (`admit::Decoders::sample`): settles the promises whose holders have
    /// taken their memory, measures the decoders when the reports have not changed for
    /// `settle` ticks (the module's text), and lets the inputs that wait onto the card as far as the budget grants: their
    /// indices, and whether an estimate changed.
    ///
    /// A promise is settled when its holder's decoder is on the card (the decoder thread's
    /// report: it has decoded a picture there, so the driver has given it its memory) and
    /// has been at every sample for `taken` ticks (so the free memory read is from after
    /// that). A promise whose holder is not on the card stands, whatever its age: the
    /// placement governor may move the input up a minute after it was let on, and until
    /// then the bytes are in the free memory and are the input's.
    ///
    /// Proven: exactly those promises are settled ([`after_taken`]), each once, and the
    /// budget lowered by them; no promise of a holder that is not on the card is settled
    /// (`blind::settled_means_taken`); each input let on waited, holds the promise the budget made
    /// it `now`, and nobody else's leave changes; the indices rise; if any is let on, the
    /// free memory read, less what is held for the server, holds every promise the budget
    /// counts and the floor. A tight ledger stays tight. One let on is no longer leaving
    /// (it was told to leave and has not yet: the word is taken back), so nobody who is
    /// leaving is let on (`left`).
    pub fn sample(&mut self, now: Ticks, in_use_not_ours: u64, free: u64, taken: Ticks, settle: Ticks) -> (r: (
        Vec<usize>,
        bool,
    ))
        requires
            counted(*old(self)),
        ensures
            final(self).inputs@.len() == old(self).inputs@.len(),
            final(self).budget.floor == old(self).budget.floor,
            final(self).other == old(self).other,
            final(self).hold == old(self).hold,
            final(self).prior == old(self).prior,
            counted(*final(self)),
            tight(*old(self)) ==> tight(*final(self)),
            left(old(self).inputs@) ==> left(final(self).inputs@),
            // who is let on
            forall|j: int|
                0 <= j < r.0@.len() ==> {
                    let i = #[trigger] r.0@[j] as int;
                    &&& i < old(self).inputs@.len()
                    &&& !old(self).inputs@[i].allowed
                    &&& final(self).inputs@[i].allowed
                    &&& !final(self).inputs@[i].leaving
                    &&& final(self).inputs@[i].since == now.0
                },
            forall|a: int, b: int| 0 <= a < b < r.0@.len() ==> #[trigger] r.0@[a] < #[trigger] r.0@[b],
            // and nobody else: an input's leave changes only by being let on here
            forall|i: int|
                0 <= i < old(self).inputs@.len() ==> {
                    let (x, y) = (old(self).inputs@[i], #[trigger] final(self).inputs@[i]);
                    &&& y.kind == x.kind && y.on_card == x.on_card && y.need == x.need && y.prio == x.prio
                    &&& y.leaving == (x.leaving && !(y.allowed && !x.allowed))
                    &&& x.allowed ==> y.allowed
                    &&& y.allowed && !x.allowed ==> exists|j: int| 0 <= j < r.0@.len() && #[trigger] r.0@[j] == i
                    // the promises whose holders have taken their memory are settled, the
                    // others stand
                    &&& x.allowed ==> y.promised == after_taken(x, now.0, taken.0).promised
                    &&& x.allowed ==> y.since == after_taken(x, now.0, taken.0).since
                },
            // a promise ends on evidence: its holder's decoder is on the card
            holders_on(old(self).inputs@) ==> forall|i: int|
                0 <= i < old(self).inputs@.len() && old(self).inputs@[i].promised > 0 && (
                #[trigger] final(self).inputs@[i]).promised == 0 ==> old(self).inputs@[i].on_card,
            // one account
            r.0@.len() > 0 ==> sub0(free, old(self).hold) >= final(self).budget.promised + final(self).budget.floor,
    {
        let now = now.0;
        let taken = taken.0;
        let settle = settle.0;
        let n = self.inputs.len();
        let ghost e0 = self.inputs@;
        let ghost b0 = self.budget.promised;
        // the promises whose holders have taken their memory
        let mut k: usize = 0;
        while k < n
            invariant
                k <= n,
                n == self.inputs@.len(),
                n == e0.len(),
                self.budget.floor == old(self).budget.floor,
                self.other == old(self).other,
                self.hold == old(self).hold,
                self.prior == old(self).prior,
                held(self.inputs@, n as nat) <= self.budget.promised,
                b0 - held(e0, n as nat) == self.budget.promised - held(self.inputs@, n as nat),
                forall|i: int| k <= i < n ==> (#[trigger] self.inputs@[i]) == e0[i],
                forall|i: int| 0 <= i < k ==> (#[trigger] self.inputs@[i]) == after_taken(e0[i], now, taken),
            decreases n - k,
        {
            let x = self.inputs[k];
            let ghost before = self.inputs@;
            if x.promised > 0 && !x.on_card {
                // not on the card: the bytes are still in the free memory, and its
                self.inputs[k] = Input { since: now, ..x };
                proof {
                    lemma_held_update(before, k as int, self.inputs@[k as int], n as nat);
                    assert(self.inputs@ == before.update(k as int, self.inputs@[k as int]));
                }
            } else if x.promised > 0 && now >= x.since.saturating_add(taken) {
                proof {
                    lemma_held_one(before, k as int, n as nat);
                }
                self.budget.settle(x.promised);
                self.inputs[k] = Input { promised: 0, ..x };
                proof {
                    lemma_held_update(before, k as int, self.inputs@[k as int], n as nat);
                    assert(self.inputs@ == before.update(k as int, self.inputs@[k as int]));
                }
            }
            k += 1;
        }
        let ghost e1 = self.inputs@;
        // the decoders, measured at the least read of a time without a change
        let mut dirty = false;
        let mut on: Vec<u32> = Vec::new();
        let mut k: usize = 0;
        while k < n
            invariant
                k <= n,
                n == self.inputs@.len(),
            decreases n - k,
        {
            if self.inputs[k].on_card {
                on.push(self.inputs[k].kind);
            }
            k += 1;
        }
        let m = on.len();
        let read = in_use_not_ours.saturating_sub(self.other);
        if self.moved {
            // (this read may be from before the change: the time starts with the next)
            self.moved = false;
            self.quiet = now;
            self.low = u64::MAX;
        } else if read < self.low {
            self.low = read;
        }
        if m > 0 && self.low < u64::MAX && now >= self.quiet.saturating_add(settle) {
            let decoders = self.low;
            self.quiet = now;
            self.low = u64::MAX;
            // The estimates as they are before any kind is measured: what the remainder is
            // divided by, and what each kind's measurement is held against. (A kind never
            // measured is taken as the largest that was, which the measurement of another
            // kind changes: read after it, the kind's share was of the wrong whole.)
            let mut was: Vec<Estimate> = Vec::new();
            let mut all: u128 = 0;
            let mut j: usize = 0;
            while j < m
                invariant
                    j <= m,
                    m == on@.len(),
                    was@.len() == j,
                    all <= j * 0xffff_ffff_ffff_ffff,
                decreases m - j,
            {
                let e = self.estimate(on[j]);
                was.push(e);
                let b = e.bytes;
                let b1 = if b > 1 {
                    b
                } else {
                    1
                };
                all = all + b1 as u128;
                j += 1;
            }
            let den: u128 = if all > 1 {
                all
            } else {
                1
            };
            // each kind on the card once, in the order of the kinds' keys
            let mut last: u32 = 0;
            let mut first = true;
            let mut rounds: usize = 0;
            while rounds < m
                invariant
                    rounds <= m,
                    m == on@.len(),
                    m == was@.len(),
                    den >= 1,
                    self.inputs@ == e1,
                    self.budget.floor == old(self).budget.floor,
                    self.budget.promised - held(e1, n as nat) == b0 - held(e0, n as nat),
                    self.other == old(self).other,
                    self.hold == old(self).hold,
                    self.prior == old(self).prior,
                decreases m - rounds,
            {
                let mut next: u32 = 0;
                let mut at: usize = 0;
                let mut found = false;
                let mut j: usize = 0;
                while j < m
                    invariant
                        j <= m,
                        m == on@.len(),
                        found ==> at < m,
                    decreases m - j,
                {
                    let x = on[j];
                    if (first || x > last) && (!found || x < next) {
                        next = x;
                        at = j;
                        found = true;
                    }
                    j += 1;
                }
                if !found {
                    break;
                }
                let kind = next;
                let before = was[at];
                // the kind's share of what was measured, per decoder of the kind
                let mb = before.bytes;
                let mine: u128 = if mb > 1 {
                    mb
                } else {
                    1
                } as u128;
                assert((decoders as u128) * mine <= u128::MAX) by (nonlinear_arith)
                    requires
                        decoders <= 0xffff_ffff_ffff_ffff,
                        mine <= 0xffff_ffff_ffff_ffff,
                ;
                let each = ((decoders as u128) * mine / den) as u64;
                let en = self.est.len();
                let mut idx: usize = en;
                let mut j: usize = 0;
                while j < en
                    invariant
                        j <= en,
                        en == self.est@.len(),
                        idx == en || idx < j,
                    decreases en - j,
                {
                    if idx == en && self.est[j].0 == kind {
                        idx = j;
                    }
                    j += 1;
                }
                if idx == en {
                    self.est.push((kind, Estimate::new(before.bytes)));
                }
                let mut e = self.est[idx].1;
                e.observe(each);
                self.est[idx] = (kind, e);
                if e.bytes != before.bytes || e.surprise != before.surprise {
                    dirty = true;
                }
                last = kind;
                first = false;
                rounds += 1;
            }
        }
        // the inputs that wait, as far as the budget grants
        let mut let_on: Vec<usize> = Vec::new();
        let free_now = free.saturating_sub(self.hold);
        let mut k: usize = 0;
        while k < n
            invariant
                k <= n,
                n == self.inputs@.len(),
                n == e0.len(),
                n == e1.len(),
                self.budget.floor == old(self).budget.floor,
                self.other == old(self).other,
                self.hold == old(self).hold,
                self.prior == old(self).prior,
                free_now == sub0(free, old(self).hold),
                held(self.inputs@, n as nat) <= self.budget.promised,
                held(e0, n as nat) == b0 && holders_on(e0) ==> held(self.inputs@, n as nat)
                    == self.budget.promised && holders_on(self.inputs@),
                forall|i: int| k <= i < n ==> (#[trigger] self.inputs@[i]) == e1[i],
                forall|i: int|
                    0 <= i < k ==> {
                        let (x, y) = (e1[i], #[trigger] self.inputs@[i]);
                        &&& y.kind == x.kind && y.on_card == x.on_card && y.need == x.need && y.prio == x.prio
                        &&& y.leaving == (x.leaving && !(y.allowed && !x.allowed))
                        &&& x.allowed ==> y == x
                        &&& y.allowed && !x.allowed ==> y.since == now && exists|j: int|
                            0 <= j < let_on@.len() && #[trigger] let_on@[j] == i
                    },
                forall|j: int|
                    0 <= j < let_on@.len() ==> (#[trigger] let_on@[j]) < k && !e1[let_on@[j] as int].allowed
                        && self.inputs@[let_on@[j] as int].allowed,
                forall|a: int, b: int| 0 <= a < b < let_on@.len() ==> #[trigger] let_on@[a] < #[trigger] let_on@[b],
                let_on@.len() > 0 ==> free_now >= self.budget.promised + self.budget.floor,
            decreases n - k,
        {
            if !self.inputs[k].allowed {
                let want = self.promise(self.inputs[k].kind);
                if !self.budget.grant(free_now, want, true) {
                    break;
                }
                let x = self.inputs[k];
                let ghost before = self.inputs@;
                // (one told to leave that has not left yet: the word is taken back)
                self.inputs[k] = Input { allowed: true, promised: want, since: now, leaving: false, ..x };
                proof {
                    lemma_held_update(before, k as int, self.inputs@[k as int], n as nat);
                    assert(self.inputs@ == before.update(k as int, self.inputs@[k as int]));
                    lemma_held_nonneg(before, n as nat);
                    lemma_held_one(before, k as int, n as nat);
                }
                let ghost old_on = let_on@;
                let_on.push(k);
                proof {
                    assert forall|i: int| 0 <= i < k + 1 implies {
                        let (x, y) = (e1[i], #[trigger] self.inputs@[i]);
                        y.allowed && !x.allowed ==> exists|j: int|
                            0 <= j < let_on@.len() && #[trigger] let_on@[j] == i
                    } by {
                        if i < k {
                            if self.inputs@[i].allowed && !e1[i].allowed {
                                let j = choose|j: int| 0 <= j < old_on.len() && #[trigger] old_on[j] == i;
                                assert(let_on@[j] == i);
                            }
                        } else {
                            assert(let_on@[let_on@.len() - 1] == i);
                        }
                    }
                }
            }
            k += 1;
        }
        (let_on, dirty)
    }

    /// The server waits for `bytes` of the card for itself (0: no more).
    pub fn set_hold(&mut self, bytes: u64)
        ensures
            *final(self) == (Ledger { hold: bytes, ..*old(self) }),
    {
        self.hold = bytes;
    }

    /// The driver has no room for the `want` bytes a session's extent needs, with `free`
    /// read (`admit::Decoders::evict`): the inputs whose decoders leave the card for it.
    ///
    /// What must come free, and what each gives: the module's text.
    ///
    /// Proven: each input returned could give ([`can_give`]), is returned once, and is not
    /// let on afterwards; it is leaving if its decoder is on the card; the promise it held
    /// is settled (it gave it up: `blind::post_evict`); no other input changes, and no
    /// estimate; the selection keeps the rule of `select` for the inputs' importances; a
    /// ledger in which nobody leaving is let on stays so, and a tight ledger stays tight:
    /// the budget is lowered by exactly what those who leave held.
    pub fn evict(&mut self, want: u64, free: u64) -> (r: Vec<usize>)
        requires
            counted(*old(self)),
        ensures
            final(self).inputs@.len() == old(self).inputs@.len(),
            final(self).budget.floor == old(self).budget.floor,
            final(self).est@ == old(self).est@,
            final(self).other == old(self).other,
            final(self).hold == old(self).hold,
            final(self).prior == old(self).prior,
            forall|j: int|
                0 <= j < r@.len() ==> {
                    let i = #[trigger] r@[j] as int;
                    &&& i < old(self).inputs@.len()
                    &&& can_give(old(self).inputs@[i])
                    &&& final(self).inputs@[i] == (Input {
                        allowed: false,
                        leaving: old(self).inputs@[i].on_card,
                        promised: 0,
                        ..old(self).inputs@[i]
                    })
                },
            forall|a: int, b: int| 0 <= a < b < r@.len() ==> #[trigger] r@[a] != #[trigger] r@[b],
            forall|i: int|
                0 <= i < old(self).inputs@.len() ==> (#[trigger] final(self).inputs@[i]) == old(self).inputs@[i]
                    || exists|j: int| 0 <= j < r@.len() && #[trigger] r@[j] == i,
            r@.len() > 0 ==> by_the_rule(old(self).inputs@, r@),
            counted(*final(self)),
            // the promises of those who leave are settled, and nothing else
            final(self).budget.promised - held(final(self).inputs@, final(self).inputs@.len()) == old(self).budget.promised
                - held(old(self).inputs@, old(self).inputs@.len()),
            tight(*old(self)) ==> tight(*final(self)),
            left(old(self).inputs@) ==> left(final(self).inputs@),
    {
        let n = self.inputs.len();
        let ghost e0 = self.inputs@;
        let ghost b0 = self.budget.promised;
        // what the decoders already told to leave will give (counted up to what 64 bits
        // hold: an estimate is any number the state file had, and until 2026-12-02 the sum
        // wrapped, so that four leaving decoders of a kind kept at 2^62 bytes gave nothing
        // and two more left), and what is still to be taken out of the free memory read: the
        // promises of inputs whose decoders are not on the card
        let mut leaving: u64 = 0;
        let mut reserved: u64 = 0;
        let mut i: usize = 0;
        while i < n
            invariant
                i <= n,
                n == self.inputs@.len(),
            decreases n - i,
        {
            let x = self.inputs[i];
            if x.leaving {
                leaving = leaving.saturating_add(self.estimate(x.kind).bytes);
            }
            if !x.on_card {
                reserved = reserved.saturating_add(x.promised);
            }
            i += 1;
        }
        let need = want.saturating_add(self.budget.floor).saturating_add(reserved).saturating_sub(
            free.saturating_add(leaving),
        );
        if need == 0 {
            return Vec::new();
        }
        let mut cands: Vec<Cand> = Vec::new();
        let mut i: usize = 0;
        while i < n
            invariant
                i <= n,
                n == self.inputs@.len(),
                self.inputs@ == e0,
                cands@.len() == i,
                forall|j: int|
                    0 <= j < i ==> (#[trigger] cands@[j]).prio == e0[j].prio && (cands@[j].most > 0 ==> can_give(
                        e0[j],
                    )),
            decreases n - i,
        {
            let x = self.inputs[i];
            // (on the card: its decoder's memory, when it has left; not yet: its promise)
            let most = if !x.allowed || x.leaving {
                0
            } else if x.on_card {
                self.estimate(x.kind).bytes
            } else {
                x.promised
            };
            cands.push(Cand { prio: x.prio, most });
            i += 1;
        }
        // the least important first, among equals the one let on last (the later index),
        // until the need is covered
        let mut taken: Vec<bool> = Vec::new();
        let mut i: usize = 0;
        while i < n
            invariant
                i <= n,
                taken@.len() == i,
            decreases n - i,
        {
            taken.push(false);
            i += 1;
        }
        let mut first: Vec<Pick> = Vec::new();
        let mut gain: u64 = 0;
        let mut round: usize = 0;
        while round < n && gain < need
            invariant
                round <= n,
                taken@.len() == n,
                cands@.len() == n,
                forall|j: int| 0 <= j < first@.len() ==> (#[trigger] first@[j]).cand < n,
            decreases n - round,
        {
            let mut best: usize = n;
            let mut k: usize = 0;
            while k < n
                invariant
                    k <= n,
                    best <= n,
                    taken@.len() == n,
                    cands@.len() == n,
                decreases n - k,
            {
                if cands[k].most > 0 && !taken[k] && (best == n || cands[k].prio <= cands[best].prio) {
                    best = k;
                }
                k += 1;
            }
            if best == n {
                break;
            }
            taken[best] = true;
            gain = gain.saturating_add(cands[best].most);
            first.push(Pick { cand: best, gain: cands[best].most });
            round += 1;
        }
        // Only as many as needed. Those less important than the last one taken all leave
        // (the rule of priorities); of its own importance, one whose leaving the need does
        // not take stays: a small decoder taken before a large one that covers the need
        // alone.
        let m0 = first.len();
        let mut picks: Vec<Pick> = Vec::new();
        if m0 > 0 {
            let top = cands[first[m0 - 1].cand].prio;
            let mut j: usize = 0;
            while j < m0
                invariant
                    j <= m0,
                    m0 == first@.len(),
                    cands@.len() == n,
                    forall|j: int| 0 <= j < first@.len() ==> (#[trigger] first@[j]).cand < n,
                decreases m0 - j,
            {
                let pk = first[j];
                let mut stays = false;
                if cands[pk.cand].prio == top && gain >= pk.gain {
                    if gain - pk.gain >= need {
                        gain = gain - pk.gain;
                        stays = true;
                    }
                }
                if !stays {
                    picks.push(pk);
                }
                j += 1;
            }
        }
        if !sound(&cands, need, &picks) {
            return Vec::new();
        }
        let m = picks.len();
        let mut out: Vec<usize> = Vec::new();
        let mut j: usize = 0;
        while j < m
            invariant
                j <= m,
                m == picks@.len(),
                out@.len() == j,
                forall|a: int| 0 <= a < j ==> (#[trigger] out@[a]) == picks@[a].cand,
            decreases m - j,
        {
            out.push(picks[j].cand);
            j += 1;
        }
        let mut j: usize = 0;
        while j < m
            invariant
                j <= m,
                m == picks@.len(),
                m == out@.len(),
                n == self.inputs@.len(),
                n == e0.len(),
                n == cands@.len(),
                crate::select::ok(cands@, need, picks@),
                forall|a: int| 0 <= a < m ==> (#[trigger] out@[a]) == picks@[a].cand,
                self.budget.floor == old(self).budget.floor,
                self.est@ == old(self).est@,
                self.other == old(self).other,
                self.hold == old(self).hold,
                self.prior == old(self).prior,
                held(self.inputs@, n as nat) <= self.budget.promised,
                self.budget.promised - held(self.inputs@, n as nat) == b0 - held(e0, n as nat),
                forall|a: int|
                    0 <= a < j ==> self.inputs@[(#[trigger] out@[a]) as int] == (Input {
                        allowed: false,
                        leaving: e0[out@[a] as int].on_card,
                        promised: 0,
                        ..e0[out@[a] as int]
                    }),
                forall|i: int|
                    0 <= i < n ==> (#[trigger] self.inputs@[i]) == e0[i] || exists|a: int|
                        0 <= a < j && #[trigger] out@[a] == i,
            decreases m - j,
        {
            let k = out[j];
            assert(picks@[j as int].cand == k);
            let x = self.inputs[k];
            let ghost before = self.inputs@;
            // (a pick is of one candidate once: this input is as it was)
            assert(x == e0[k as int]) by {
                if x != e0[k as int] {
                    let a = choose|a: int| 0 <= a < j && #[trigger] out@[a] == k as int;
                    assert(picks@[a].cand == picks@[j as int].cand);
                }
            }
            // (it gives up the promise it holds: settled here, by its holder, once)
            proof {
                lemma_held_one(before, k as int, n as nat);
            }
            self.budget.settle(x.promised);
            self.inputs[k] = Input { allowed: false, leaving: x.on_card, promised: 0, ..x };
            proof {
                lemma_held_update(before, k as int, self.inputs@[k as int], n as nat);
                assert(self.inputs@ == before.update(k as int, self.inputs@[k as int]));
                assert forall|i: int| 0 <= i < n implies (#[trigger] self.inputs@[i]) == e0[i] || exists|a: int|
                    0 <= a < j + 1 && #[trigger] out@[a] == i by {
                    if i == k {
                        assert(out@[j as int] == i);
                    } else if self.inputs@[i] != e0[i] {
                        assert(before[i] == self.inputs@[i]);
                        let a = choose|a: int| 0 <= a < j && #[trigger] out@[a] == i;
                        assert(out@[a] == i);
                    }
                }
                assert forall|a: int| 0 <= a < j + 1 implies self.inputs@[(#[trigger] out@[a]) as int] == (Input {
                    allowed: false,
                    leaving: e0[out@[a] as int].on_card,
                    promised: 0,
                    ..e0[out@[a] as int]
                }) by {
                    if a < j {
                        assert(picks@[a].cand != picks@[j as int].cand);
                        assert(self.inputs@[out@[a] as int] == before[out@[a] as int]);
                    }
                }
            }
            j += 1;
        }
        proof {
            if m > 0 {
                assert(by_the_rule(e0, out@));
            }
            // (a holder is let on: one that left holds nothing, the others are as they were)
            assert(holders_on(e0) ==> holders_on(self.inputs@)) by {
                if holders_on(e0) {
                    assert forall|i: int| 0 <= i < n && (#[trigger] self.inputs@[i]).promised > 0 implies self.inputs@[i].allowed by {
                        if self.inputs@[i] != e0[i] {
                            let a = choose|a: int| 0 <= a < m && #[trigger] out@[a] == i;
                            assert(self.inputs@[out@[a] as int].promised == 0);
                        }
                    }
                }
            }
        }
        out
    }

    /// Inputs let onto the card, and inputs in all.
    pub fn counts(&self) -> (r: (usize, usize))
        ensures
            r.1 == self.inputs@.len(),
            r.0 <= r.1,
    {
        let n = self.inputs.len();
        let mut c: usize = 0;
        let mut i: usize = 0;
        while i < n
            invariant
                i <= n,
                n == self.inputs@.len(),
                c <= i,
            decreases n - i,
        {
            if self.inputs[i].allowed {
                c += 1;
            }
            i += 1;
        }
        (c, n)
    }
}

/// `a - b`, or 0.
pub open spec fn sub0(a: u64, b: u64) -> int {
    if a >= b {
        a - b
    } else {
        0
    }
}

/// The time `settle` after `since` (the time saturates).
pub open spec fn settle_at(since: u64, settle: u64) -> int {
    if since + settle > u64::MAX {
        u64::MAX as int
    } else {
        since + settle
    }
}

/// An input after the promises were looked at, at `now` (`Ledger::sample`): a promise whose
/// holder's decoder is not on the card stands, and its time starts over; one whose holder's
/// decoder has been on the card for `taken` is settled; anything else is as it was.
pub open spec fn after_taken(x: Input, now: u64, taken: u64) -> Input {
    if x.promised > 0 && !x.on_card {
        Input { since: now, ..x }
    } else if x.promised > 0 && now >= settle_at(x.since, taken) {
        Input { promised: 0, ..x }
    } else {
        x
    }
}

/// Inputs that hold nothing hold nothing together.
pub proof fn lemma_zero(s: Seq<Input>, n: nat)
    requires
        n <= s.len(),
        forall|i: int| 0 <= i < n ==> (#[trigger] s[i]).promised == 0,
    ensures
        held(s, n) == 0,
    decreases n,
{
    if n > 0 {
        lemma_zero(s, (n - 1) as nat);
    }
}

/// An input as the regions' contract sees it (`blind_regions::InputV`).
pub open spec fn input_v(x: Input) -> crate::blind_regions::InputV {
    crate::blind_regions::InputV {
        kind: crate::blind_regions::Kind(x.kind as nat),
        on_card: x.on_card,
        allowed: x.allowed,
        promised: crate::blind_regions::Bytes(x.promised as nat),
        since: crate::blind_regions::Ticks(x.since as nat),
        need: crate::blind_regions::Bytes(x.need as nat),
        prio: x.prio as int,
        leaving: x.leaving,
    }
}

/// The ledger as the regions' contract sees it (`blind_regions::LedgerV`): the inputs, the
/// budget, and the rest as the values of its other fields (the estimates by their number;
/// `join` says of them, beside this, that the list is the same).
pub open spec fn ledger_v(l: Ledger) -> crate::blind_regions::LedgerV {
    crate::blind_regions::LedgerV {
        budget: crate::blind_regions::AccountV {
            floor: crate::blind_regions::Bytes(l.budget.floor as nat),
            promised: crate::blind_regions::Bytes(l.budget.promised as nat),
        },
        inputs: Seq::new(l.inputs@.len(), |i: int| input_v(l.inputs@[i])),
        rest: seq![
            l.prior as int,
            l.other as int,
            l.hold as int,
            if l.moved { 1int } else { 0int },
            l.quiet as int,
            l.low as int,
            l.est@.len() as int,
        ],
    }
}

impl Ledger {
    /// A reload added an input (SPEC §13.4, "Picture regions on air", 7: "an input like any
    /// other"): it is listed after the others and its index is returned. It is not let onto
    /// the card and holds no promise: the next sample lets it on if the budget grants it.
    /// Nothing else of the ledger changes.
    ///
    /// Proven: the contract written from SPEC (`blind_regions::post_join`), and that the
    /// ledger's own invariants, which `sample` and `evict` ask of their callers, are kept.
    pub fn join(&mut self) -> (r: usize)
        ensures
            crate::blind_regions::post_join(
                ledger_v(*old(self)),
                crate::blind_regions::Kind(UNKNOWN as nat),
                ledger_v(*final(self)),
                r as nat,
            ),
            final(self).est@ == old(self).est@,
            final(self).budget == old(self).budget,
            counted(*old(self)) ==> counted(*final(self)),
            tight(*old(self)) ==> tight(*final(self)),
            left(old(self).inputs@) ==> left(final(self).inputs@),
    {
        let r = self.inputs.len();
        let ghost before = self.inputs@;
        self.inputs.push(
            Input {
                kind: UNKNOWN,
                on_card: false,
                allowed: false,
                promised: 0,
                since: 0,
                need: 0,
                prio: 0,
                leaving: false,
            },
        );
        proof {
            let after = self.inputs@;
            assert(after.drop_last() =~= before);
            lemma_held_same(after, before, before.len());
            assert(held(after, after.len()) == held(before, before.len()));
            assert(ledger_v(*self).inputs.drop_last() =~= ledger_v(*old(self)).inputs);
            assert(ledger_v(*self).rest =~= ledger_v(*old(self)).rest);
        }
        r
    }
}

} // verus!
