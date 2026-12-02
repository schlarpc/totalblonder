//! Who gives when something is short (SPEC §12.1, §13.4): the rule of every selection the
//! server makes under a shortage, as a check of the selection made.
//!
//! The overload governor chooses programs to step down for the work that did not fit; the
//! memory manager chooses decoders to take off the card for the bytes an extent needs. Both
//! choose among *candidates*, each with an importance and the most it can give by one step,
//! for a *need*. How the best selection is found (the least picture lost) is the chooser's
//! business and is tested there. What must hold of any selection is checked here, on the
//! selection itself, each time one is made: [`sound`] is run on it and a selection it does
//! not pass is not carried out.
//!
//! Proven of a selection [`sound`] passes ([`ok`]):
//!
//! - **A real step each.** A pick names a candidate and gives more than nothing and no more
//!   than that candidate can give.
//! - **One step per candidate.** No candidate is picked twice.
//! - **Importance is strict** (SPEC §12.1: "a program steps only when every program of a
//!   lower `priority` is on the rung of its ladder that sheds the most work, and that was
//!   not enough"). Whenever a candidate is picked, every candidate of lower importance
//!   gives its most in this selection ([`at_most`]), and all of them together, each giving
//!   its most, do not cover the need ([`most_below`]). Until 2026-12-02 the rule had the
//!   second half alone: that those below *could* not have covered it. A selection that
//!   spared the less important altogether passed
//!   (`a_selection_that_spares_the_less_important_is_not_sound`).
//! - **The need is covered, or everything is given.** The picks give at least the need, or
//!   every candidate gives its most.
//!
//! `sound` is a loop over the picks and the candidates: it ends.

#![allow(
    clippy::ptr_arg,
    clippy::collapsible_if,
    clippy::single_match,
    clippy::manual_map,
    reason = "the forms the verifier takes: vectors with their views, plain conditions and matches"
)]

use vstd::prelude::*;

verus! {

/// One that can give.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cand {
    /// Its importance: a lower one gives first.
    pub prio: i32,
    /// The most it can give by one step (0: nothing).
    pub most: u64,
}

/// One step of a selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pick {
    /// The candidate, by index.
    pub cand: usize,
    /// What its step gives.
    pub gain: u64,
}

/// The most the first `n` candidates of importance below `p` can give together.
pub open spec fn most_below(c: Seq<Cand>, p: i32, n: nat) -> int
    decreases n,
{
    if n == 0 {
        0
    } else {
        most_below(c, p, (n - 1) as nat) + if c[n - 1].prio < p {
            c[n - 1].most as int
        } else {
            0
        }
    }
}

/// The most the first `n` candidates can give together.
pub open spec fn most_all(c: Seq<Cand>, n: nat) -> int
    decreases n,
{
    if n == 0 {
        0
    } else {
        most_all(c, (n - 1) as nat) + c[n - 1].most
    }
}

/// What the first `n` picks give together.
pub open spec fn gain_all(k: Seq<Pick>, n: nat) -> int
    decreases n,
{
    if n == 0 {
        0
    } else {
        gain_all(k, (n - 1) as nat) + k[n - 1].gain
    }
}

/// Candidate `i` gives its most in selection `k`: a pick of it gives that, or it can give
/// nothing.
pub open spec fn at_most(c: Seq<Cand>, k: Seq<Pick>, i: int) -> bool {
    c[i].most == 0 || exists|y: int| 0 <= y < k.len() && (#[trigger] k[y]).cand == i && k[y].gain == c[i].most
}

/// The rule of a selection `k` among candidates `c` for `need`.
pub open spec fn ok(c: Seq<Cand>, need: u64, k: Seq<Pick>) -> bool {
    // a real step each
    &&& forall|x: int|
        0 <= x < k.len() ==> (#[trigger] k[x]).cand < c.len() && 0 < k[x].gain <= c[k[x].cand as int].most
    // one step per candidate
    &&& forall|x: int, y: int| 0 <= x < y < k.len() ==> (#[trigger] k[x]).cand != (#[trigger] k[y]).cand
    // importance is strict: those below one that gives could not have covered the need
    &&& forall|x: int|
        0 <= x < k.len() ==> most_below(c, c[(#[trigger] k[x]).cand as int].prio, c.len()) < need
    // and each of them gives its most
    &&& forall|x: int, i: int|
        0 <= x < k.len() && 0 <= i < c.len() && c[i].prio < c[(#[trigger] k[x]).cand as int].prio
            ==> #[trigger] at_most(c, k, i)
    // the need is covered, or everything is given
    &&& (gain_all(k, k.len()) >= need || gain_all(k, k.len()) == most_all(c, c.len()))
}

/// What the first picks give is no more than what more of them give.
pub proof fn lemma_gain_grows(k: Seq<Pick>, a: nat, b: nat)
    requires
        a <= b,
    ensures
        0 <= gain_all(k, a) <= gain_all(k, b),
    decreases b,
{
    if a < b {
        lemma_gain_grows(k, a, (b - 1) as nat);
    } else if a > 0 {
        lemma_gain_grows(k, (a - 1) as nat, (a - 1) as nat);
    }
}

/// What the first candidates can give is no more than what more of them can.
pub proof fn lemma_most_grows(c: Seq<Cand>, a: nat, b: nat)
    requires
        a <= b,
    ensures
        0 <= most_all(c, a) <= most_all(c, b),
    decreases b,
{
    if a < b {
        lemma_most_grows(c, a, (b - 1) as nat);
    } else if a > 0 {
        lemma_most_grows(c, (a - 1) as nat, (a - 1) as nat);
    }
}

/// Whether the candidates of importance below `p` can give less than `need` together.
fn below_is_short(c: &Vec<Cand>, p: i32, need: u64) -> (r: bool)
    ensures
        r == (most_below(c@, p, c@.len()) < need),
{
    let n = c.len();
    // the sum, counted up to `need`
    let mut sum: u64 = 0;
    let mut i: usize = 0;
    while i < n
        invariant
            i <= n,
            n == c@.len(),
            sum <= need,
            most_below(c@, p, i as nat) >= 0,
            most_below(c@, p, i as nat) >= need ==> sum == need,
            most_below(c@, p, i as nat) < need ==> sum == most_below(c@, p, i as nat),
        decreases n - i,
    {
        if c[i].prio < p {
            sum = if c[i].most >= need - sum {
                need
            } else {
                sum + c[i].most
            };
        }
        i += 1;
    }
    sum < need
}

/// Whether selection `k` among candidates `c` for `need` keeps the rule ([`ok`]). `false`
/// also when a sum does not fit in 64 bits.
pub fn sound(c: &Vec<Cand>, need: u64, k: &Vec<Pick>) -> (r: bool)
    ensures
        r ==> ok(c@, need, k@),
        // (blind contract, `blind::post_sound`: the other direction. A selection that keeps
        // the rule is passed, unless a sum does not fit: the check stops no sound decision)
        ok(c@, need, k@) && gain_all(k@, k@.len()) <= u64::MAX && most_all(c@, c@.len()) <= u64::MAX
            ==> r,
{
    let (n, m) = (c.len(), k.len());
    // a real step each, one per candidate, importance strict
    let mut x: usize = 0;
    while x < m
        invariant
            x <= m,
            m == k@.len(),
            n == c@.len(),
            forall|z: int|
                0 <= z < x ==> (#[trigger] k@[z]).cand < n && 0 < k@[z].gain <= c@[k@[z].cand as int].most,
            forall|z: int, y: int| 0 <= z < y < x ==> (#[trigger] k@[z]).cand != (#[trigger] k@[y]).cand,
            forall|z: int| 0 <= z < x ==> most_below(c@, c@[(#[trigger] k@[z]).cand as int].prio, n as nat) < need,
            forall|z: int, i: int|
                0 <= z < x && 0 <= i < n && c@[i].prio < c@[(#[trigger] k@[z]).cand as int].prio ==> #[trigger] at_most(
                    c@,
                    k@,
                    i,
                ),
        decreases m - x,
    {
        let pk = k[x];
        if pk.cand >= n || pk.gain == 0 || pk.gain > c[pk.cand].most {
            return false;
        }
        let mut y: usize = 0;
        while y < x
            invariant
                y <= x,
                x < m,
                m == k@.len(),
                pk == k@[x as int],
                forall|z: int| 0 <= z < y ==> (#[trigger] k@[z]).cand != pk.cand,
            decreases x - y,
        {
            if k[y].cand == pk.cand {
                return false;
            }
            y += 1;
        }
        let p = c[pk.cand].prio;
        if !below_is_short(c, p, need) {
            return false;
        }
        // every candidate below it gives its most
        let mut i: usize = 0;
        while i < n
            invariant
                i <= n,
                n == c@.len(),
                m == k@.len(),
                x < m,
                pk == k@[x as int],
                pk.cand < n,
                p == c@[pk.cand as int].prio,
                forall|j: int| 0 <= j < i && c@[j].prio < p ==> #[trigger] at_most(c@, k@, j),
            decreases n - i,
        {
            let ci = c[i];
            if ci.prio < p && ci.most > 0 {
                let mut gives = false;
                let mut y: usize = 0;
                while y < m
                    invariant
                        y <= m,
                        m == k@.len(),
                        i < n,
                        ci == c@[i as int],
                        gives ==> at_most(c@, k@, i as int),
                        !gives ==> forall|w: int|
                            0 <= w < y ==> !((#[trigger] k@[w]).cand == i && k@[w].gain == ci.most),
                    decreases m - y,
                {
                    if k[y].cand == i && k[y].gain == ci.most {
                        gives = true;
                    }
                    y += 1;
                }
                if !gives {
                    proof {
                        assert(!at_most(c@, k@, i as int));
                        assert(c@[i as int].prio < c@[k@[x as int].cand as int].prio);
                    }
                    return false;
                }
            }
            i += 1;
        }
        x += 1;
    }
    // what the picks give, and what everything could
    let mut gain: u64 = 0;
    let mut x: usize = 0;
    while x < m
        invariant
            x <= m,
            m == k@.len(),
            gain == gain_all(k@, x as nat),
        decreases m - x,
    {
        gain = match gain.checked_add(k[x].gain) {
            Some(g) => g,
            None => {
                proof {
                    lemma_gain_grows(k@, (x + 1) as nat, m as nat);
                }
                return false;
            },
        };
        x += 1;
    }
    if gain >= need {
        return true;
    }
    let mut all: u64 = 0;
    let mut i: usize = 0;
    while i < n
        invariant
            i <= n,
            n == c@.len(),
            all == most_all(c@, i as nat),
        decreases n - i,
    {
        all = match all.checked_add(c[i].most) {
            Some(a) => a,
            None => {
                proof {
                    lemma_most_grows(c@, (i + 1) as nat, n as nat);
                }
                return false;
            },
        };
        i += 1;
    }
    gain == all
}

} // verus!
