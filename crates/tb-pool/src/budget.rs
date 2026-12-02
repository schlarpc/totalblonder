//! The card's memory as a budget (SPEC §13.4): what the server may still take from the
//! driver, and what it has promised to decoders whose memory the driver has yet to take.
//!
//! The server does not place the driver's memory: its own blocks (the base arena, extents,
//! picture regions) are driver allocations, and the video decoders' memory is allocated by
//! the driver inside the decoder workers. What it can do is ask the driver how much of the
//! card is free, and never grant more than that leaves:
//!
//! - [`Budget::grant`] answers a request for bytes against the free memory just read:
//!   granted only when the free memory holds the request, everything promised and not yet
//!   taken, and the floor that stays free.
//! - A grant for a decoder is a *promise*: the worker takes the memory some time later.
//!   [`Budget::settle`] ends a promise when the memory has shown up in the free memory read,
//!   or the decoder is gone.
//! - [`Estimate`] is what a decoder of one kind is taken to need: the most one of the kind
//!   was measured to take in this run, and, as the margin added to every promise, the
//!   largest amount by which a measurement of this run exceeded the estimate made before
//!   it. Nothing in it is a guess after the first measurement of a kind; before it, the
//!   prior the caller gives: a constant, or what the last run kept. The first measurement
//!   takes the prior's place, estimate and margin, so **what a run kept wrongly lasts until
//!   the next run's first measurement**, and no longer.
//!
//! Proven: a grant leaves at least the floor and what is promised ([`Budget::grant`]); the
//! promises never go below zero or above what was granted and not settled; after its first
//! measurement an estimate never falls, covers every measurement it has seen, and the margin
//! covers every surprise since ([`Estimate::observe`]). Not proven, and not provable here: that a decoder takes no more
//! than the estimate plus the margin (the driver decides; the floor is what is left when it
//! takes more), and that the free memory read is true at the moment of the allocation (other
//! processes allocate too).

#![allow(
    clippy::assign_op_pattern,
    clippy::implicit_saturating_sub,
    reason = "the forms the verifier takes: plain arithmetic it can bound"
)]

use vstd::prelude::*;

verus! {

/// The budget of one card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    /// Bytes that stay free whatever is asked: the driver's own needs.
    pub floor: u64,
    /// Bytes promised to decoders that the driver has not taken yet.
    pub promised: u64,
}

impl Budget {
    /// The budget as the contracts written from SPEC alone see it (`blind`).
    pub open spec fn v(self) -> crate::blind::BudgetV {
        crate::blind::BudgetV { floor: crate::blind::Bytes(self.floor as nat), promised: crate::blind::Bytes(self.promised as nat) }
    }

    /// A budget with nothing promised.
    pub fn new(floor: u64) -> (r: Budget)
        ensures
            r.floor == floor,
            r.promised == 0,
            crate::blind::post_budget_new(crate::blind::Bytes(floor as nat), r.v()),
    {
        Budget { floor, promised: 0 }
    }

    /// Whether `want` bytes may be taken when the driver says `free` bytes are free. With
    /// `promise`, the bytes are a decoder's, taken later: they are added to what is promised.
    ///
    /// Proven: granted exactly when `free` holds the request, the promises and the floor, so
    /// that after the request is taken in full the free memory still holds the promises made
    /// before and the floor; a refusal changes nothing.
    pub fn grant(&mut self, free: u64, want: u64, promise: bool) -> (r: bool)
        ensures
            final(self).floor == old(self).floor,
            r <==> free >= want + old(self).promised + old(self).floor,
            r && promise ==> final(self).promised == old(self).promised + want,
            !(r && promise) ==> final(self).promised == old(self).promised,
            // what is left when the request has been taken
            r ==> free - want >= old(self).promised + old(self).floor,
            // and with the new promise counted, the free memory read still holds everything
            r ==> free >= final(self).promised + final(self).floor,
            crate::blind::post_grant(
                old(self).v(),
                crate::blind::Bytes(free as nat),
                crate::blind::Bytes(want as nat),
                promise,
                final(self).v(),
                r,
            ),
    {
        let need = match want.checked_add(self.promised) {
            Some(x) => match x.checked_add(self.floor) {
                Some(y) => y,
                None => {
                    return false;
                },
            },
            None => {
                return false;
            },
        };
        if free < need {
            return false;
        }
        if promise {
            self.promised = self.promised + want;
        }
        true
    }

    /// A promise of `bytes` is over: the decoder's memory is in the free memory read now, or
    /// the decoder is gone.
    pub fn settle(&mut self, bytes: u64)
        ensures
            final(self).floor == old(self).floor,
            final(self).promised == if bytes <= old(self).promised {
                old(self).promised - bytes
            } else {
                0
            },
            // (the ledger's reading: a holder settles what it holds; then nothing is
            // hidden by the floor at zero. Whether the callers keep it: `ledger`)
            crate::blind::pre_settle(old(self).v(), crate::blind::Bytes(bytes as nat)) ==> crate::blind::post_settle(
                old(self).v(),
                crate::blind::Bytes(bytes as nat),
                final(self).v(),
            ),
    {
        self.promised = if bytes <= self.promised {
            self.promised - bytes
        } else {
            0
        };
    }
}

/// What a decoder of one kind is taken to need.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Estimate {
    /// Bytes: the prior, then the most measured in this run.
    pub bytes: u64,
    /// The largest amount by which a measurement of this run exceeded the estimate made
    /// before it (before the first: the prior's own margin, if it was kept with one).
    pub surprise: u64,
    /// Measurements taken in this run.
    pub seen: u64,
}

impl Estimate {
    /// The estimate as the contracts written from SPEC alone see it (`blind`).
    pub open spec fn v(self) -> crate::blind::EstimateV {
        crate::blind::EstimateV {
            bytes: crate::blind::Bytes(self.bytes as nat),
            surprise: crate::blind::Bytes(self.surprise as nat),
            seen: self.seen as nat,
        }
    }

    /// An estimate from a prior, with no measurement.
    pub fn new(prior: u64) -> (r: Estimate)
        ensures
            r.bytes == prior,
            r.surprise == 0,
            r.seen == 0,
            crate::blind::post_estimate_new(crate::blind::Bytes(prior as nat), r.v()),
    {
        Estimate { bytes: prior, surprise: 0, seen: 0 }
    }

    /// One decoder of the kind was measured to take `measured` bytes. The first measurement
    /// takes the prior's place (a prior is a guess, or what another run measured: the kind
    /// is taken to need what it is measured to need, more or less), and the margin is what
    /// it exceeded the prior by; later ones raise the estimate.
    ///
    /// Proven: the estimate covers the measurement; after the first measurement it never
    /// falls; after the first the surprise never falls; it covers the amount by which the
    /// measurement exceeded the estimate made before it (the prior, for the first).
    pub fn observe(&mut self, measured: u64)
        ensures
            final(self).bytes >= measured,
            old(self).seen == 0 ==> final(self).bytes == measured,
            old(self).seen > 0 ==> final(self).bytes >= old(self).bytes,
            old(self).seen > 0 ==> final(self).bytes == if measured > old(self).bytes {
                measured
            } else {
                old(self).bytes
            },
            old(self).seen > 0 ==> final(self).surprise >= old(self).surprise,
            measured > old(self).bytes ==> final(self).surprise >= measured - old(self).bytes,
            final(self).seen > 0,
            // (blind contract, `blind::observe`: exactly, not at least. "Nothing in it is a
            // guess": the margin is the largest surprise of the run, and no more)
            final(self).surprise == if measured > old(self).bytes && (old(self).seen == 0 || measured
                - old(self).bytes > old(self).surprise) {
                (measured - old(self).bytes) as u64
            } else if old(self).seen == 0 {
                0
            } else {
                old(self).surprise
            },
            final(self).seen == if old(self).seen < u64::MAX {
                (old(self).seen + 1) as u64
            } else {
                old(self).seen
            },
            crate::blind::post_observe(old(self).v(), crate::blind::Bytes(measured as nat), final(self).v()),
    {
        if self.seen == 0 {
            // the first of the run: what was there was a prior, margin and all
            self.surprise = if measured > self.bytes {
                measured - self.bytes
            } else {
                0
            };
            self.bytes = measured;
        } else if measured > self.bytes {
            let over = measured - self.bytes;
            if over > self.surprise {
                self.surprise = over;
            }
            self.bytes = measured;
        }
        if self.seen < u64::MAX {
            self.seen = self.seen + 1;
        }
    }

    /// What to promise a decoder of the kind: the estimate and the margin. `None`: it does
    /// not fit in 64 bits.
    pub fn promise(&self) -> (r: Option<u64>)
        ensures
            match r {
                Some(p) => p == self.bytes + self.surprise,
                None => self.bytes + self.surprise > u64::MAX,
            },
            crate::blind::post_promise(
                self.v(),
                match r {
                    Some(p) => Some(crate::blind::Bytes(p as nat)),
                    None => None,
                },
            ),
    {
        self.bytes.checked_add(self.surprise)
    }
}

} // verus!
