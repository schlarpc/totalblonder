//! The buffer model as it was in `f64` arithmetic (the port of the C++ `Vbv`), kept as the
//! reference of the differential test: the exact model in `src/vbv.rs` must compute what
//! this one computed, up to this one's rounding.
//!
//! Unchanged but for the corrections made to the model since, each marked `CORRECTION` where
//! it is made, so that the test goes on comparing everything else:
//!
//! - a rate set before the session's first picture replaces the opening rate
//!   (`contracts/blind.rs`, O4; H.222.0 2.4.2.6);
//! - a change is made now, at the time of the present picture: `set_rate` takes no time (one
//!   before the last entry's replaced that entry's rate at its later time, and rewrote
//!   `rhobar` for time already delivered);
//! - a second change at one time that brings back the rate before undoes the change (it left
//!   two neighbors with one rate);
//! - time does not run backwards: `advance` to an earlier time does nothing, `delivered` over
//!   an interval of negative length is nothing (H.262 C.9 to C.12; both took `rbar` at the
//!   middle times the distance gone back).
//!
//! `rbar` and `delivered` answer for times from now on only, in both models: before now the
//! history is pruned.
#![allow(dead_code, missing_docs, reason = "a reference copy, used by one test")]

/// Time of the first history entry, "since forever" (the C++ `-1e18`).
const T_FIRST: f64 = -1e18;
/// End of the last history entry, "until forever" (the C++ `1e18`).
const T_LAST: f64 = 1e18;

/// A rate that applies from a time on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RateChange {
    /// Seconds on the session's picture clock.
    pub t: f64,
    /// Bit/s.
    pub rate: f64,
}

/// State of the buffer model of one session.
#[derive(Clone, Debug, PartialEq)]
pub struct Vbv {
    /// The buffer delay D in seconds.
    pub d: f64,
    /// Bits in the queue at time `t`, just after the last picture was added.
    pub queue: f64,
    /// Time of the last picture.
    pub t: f64,
    /// Rate history, ascending in time. Never empty after [`Vbv::new`].
    pub changes: Vec<RateChange>,
}

impl Vbv {
    /// A model with delay `d` and initial rate `rate`, empty queue, at time 0
    /// (`Vbv::init`; the first history entry is at -1e18).
    pub fn new(d: f64, rate: f64) -> Self {
        Self {
            d,
            queue: 0.0,
            t: 0.0,
            changes: vec![RateChange { t: T_FIRST, rate }],
        }
    }

    /// The current rate.
    pub fn rate(&self) -> f64 {
        self.changes.last().map_or(0.0, |c| c.rate)
    }

    /// Change the rate from now on (no entry when the rate is unchanged; an entry made at
    /// this time is overwritten).
    pub fn set_rate(&mut self, rate: f64) {
        // CORRECTION: a change is made now
        let at = self.t;
        // CORRECTION: no picture yet, so the session starts at this rate
        if self.t == 0.0
            && self.queue == 0.0
            && self.changes.len() == 1
            && self.changes[0].t == T_FIRST
        {
            self.changes[0].rate = rate;
            return;
        }
        let n = self.changes.len();
        match self.changes.last_mut() {
            Some(last) if rate != last.rate => {
                if last.t >= at {
                    last.rate = rate;
                    // CORRECTION: the rate before it again: the change is undone
                    if n >= 2 && self.changes[n - 2].rate == rate {
                        self.changes.pop();
                    }
                } else {
                    self.changes.push(RateChange { t: at, rate });
                }
            }
            Some(_) => {}
            None => self.changes.push(RateChange { t: at, rate }),
        }
    }

    /// `rhobar` at time `x`, from the history known now.
    pub fn rbar(&self, x: f64) -> f64 {
        let mut m = 0.0;
        for (i, c) in self.changes.iter().enumerate() {
            let end = self.changes.get(i + 1).map_or(T_LAST, |n| n.t);
            // std::max(m, r): r only when m < r.
            if c.t <= x && end + self.d > x && m < c.rate {
                m = c.rate;
            }
        }
        m
    }

    /// Integral of `rhobar` over `[a, b]`: bits the mux is assumed to deliver.
    ///
    /// The C++ (`gint`) collects the breakpoints `a`, `b`, every change time and every change
    /// time plus D strictly inside `(a, b)`, sorts them and sums `rbar(midpoint) * width` from
    /// left to right. The change times ascend strictly and adding D keeps that order (rounding
    /// is monotone), so both lists of interior points are already sorted and a merge yields
    /// the sorted sequence without allocating; the sum then runs over the same values in the
    /// same order.
    pub fn delivered(&self, a: f64, b: f64) -> f64 {
        if a > b {
            // CORRECTION: nothing over an interval of negative length. (The C++ sorts {b, a}:
            // no point lies strictly inside, one interval from b to a.)
            return 0.0;
        }
        let d = self.d;
        let inside = move |x: &f64| *x > a && *x < b;
        let mut starts = self.changes.iter().map(|c| c.t).filter(inside).peekable();
        let mut ends = self
            .changes
            .iter()
            .map(move |c| c.t + d)
            .filter(inside)
            .peekable();
        let interior = std::iter::from_fn(|| match (starts.peek(), ends.peek()) {
            (Some(s), Some(e)) if e < s => ends.next(),
            (Some(_), _) => starts.next(),
            (None, _) => ends.next(),
        });
        let mut s = 0.0;
        let mut lo = a;
        for hi in interior.chain(std::iter::once(b)) {
            s += self.rbar(0.5 * (lo + hi)) * (hi - lo);
            lo = hi;
        }
        s
    }

    /// Advance to the time of the next picture and drop history older than D. Returns the queue
    /// before the picture is added.
    pub fn advance(&mut self, t: f64) -> f64 {
        // CORRECTION: an earlier time is now
        if t < self.t {
            return self.queue;
        }
        let delivered = self.delivered(self.t, t);
        self.queue = max0(self.queue - delivered);
        self.t = t;
        let d = self.d;
        // Keep the newest entry that started at or before t - D and everything after it.
        let old = self
            .changes
            .iter()
            .skip(1)
            .take_while(|c| c.t + d < t)
            .count();
        self.changes.drain(..old);
        self.queue
    }

    /// Bits deliverable in the next D seconds.
    pub fn cap(&self) -> f64 {
        self.delivered(self.t, self.t + self.d)
    }

    /// `cap() - queue`: how large the next picture may be.
    pub fn room(&self) -> f64 {
        self.cap() - self.queue
    }

    /// Add a coded picture of `bits`.
    pub fn add(&mut self, bits: f64) {
        self.queue += bits;
    }
}

/// `std::max(0.0, x)`: `x` only when `0 < x`.
fn max0(x: f64) -> f64 {
    if 0.0 < x { x } else { 0.0 }
}
