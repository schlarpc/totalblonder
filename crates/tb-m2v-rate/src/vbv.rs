//! The buffer model (the C++ `Vbv`), in exact integer arithmetic.
//!
//! - coded picture n enters the mux queue at `e_n = n * T` (T = frame period) and is removed by
//!   the decoder at `e_n + D`, `D = vbv_bits / max_bitrate`;
//! - `rho(t)` is the session's rate, piecewise constant, changed at a picture time;
//! - the mux drains the queue at a rate `a(t) >= rhobar(t) = max{rho(s) : t - D <= s <= t}`
//!   while data is queued;
//! - guarantee: every picture has completely left the queue by `e_n + D` (no decoder
//!   underflow), and the decoder never holds more than `max_bitrate * D = vbv_bits`.
//!
//! The session exists from its first picture's time, time 0: the mux delivers nothing for it
//! before. The rate it starts at is the one given to [`Vbv::new`] or, when one is set before
//! the first picture, that one ([`Vbv::set_rate`]): the model promises the first picture the
//! first D at the rate the mux was told, whatever the session was opened with.
//!
//! # Units
//!
//! A session has a constant frame rate `fps_n / fps_d`, `upf` display units per frame period
//! (2: fields of an interlaced sequence; 1: frames of a progressive one), a ceiling
//! `max_bitrate` and a buffer of `vbv_bits`. A picture's time is a whole number of display
//! units, `fps_d / (upf * fps_n)` seconds each, and D is `vbv_bits / max_bitrate` seconds. Both
//! are whole numbers of the model's time unit, the tick:
//!
//! - one tick is `1 / (fps_n * upf * max_bitrate)` seconds ([`Vbv::per_second`] ticks a second);
//! - a display unit is `fps_d * max_bitrate` ticks ([`Vbv::unit`]);
//! - D is `vbv_bits * fps_n * upf` ticks ([`Vbv::d`]).
//!
//! Amounts of data are kept in bit-ticks, bits times [`Vbv::per_second`]: a rate in bit/s times
//! an interval in ticks is a whole number of them. The model therefore never rounds; the values
//! in bits and seconds that the rate-control heuristics and the records want are conversions
//! made outside it ([`crate::approx`]). This module has no floating-point arithmetic.
//!
//! # Bounds
//!
//! Everything is a `u128`. With `fps_n`, `fps_d < 2^32` (their type), `upf <= 2`, `max_bitrate`
//! and every rate `<= 2^40` (H.262's bit_rate with its extension is 30 bits of 400 bit/s, under
//! 2^39) and `vbv_bits <= 2^33` (vbv_buffer_size with its extension is 18 bits of 16384 bits):
//!
//! - a display unit is under 2^72 ticks, a second under 2^73, D under 2^66;
//! - a time fits while it is under 2^54 display units (at 120 a second: four million years),
//!   and so does that time plus D;
//! - what is delivered over D ([`Vbv::cap`]) is under 2^106 bit-ticks;
//! - a picture of under 2^48 bits is under 2^121 bit-ticks.
//!
//! For the sessions of this project (60000/1001, two fields, 2^27 bit/s) a display unit is under
//! 2^37 ticks, a second under 2^45, and a century under 2^76. Outside the bounds the
//! operations saturate instead of wrapping (each says how), and nothing panics. One saturation
//! is exact: a delivery too large for a `u128` is larger than any queue, and
//! [`Vbv::advance`] only takes the smaller of the two.
#![deny(clippy::float_arithmetic, clippy::float_cmp)]

use vstd::prelude::*;

verus! {

/// A time or an interval in ticks of `1 / (fps_n * upf * max_bitrate)` seconds.
pub type Ticks = u128;

/// An amount of data in bit-ticks: bits times the ticks of a second, which is what a rate in
/// bit/s delivers in one tick.
pub type BitTicks = u128;

/// A rate that applies from a time on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateChange {
    /// On the session's picture clock. `None`: since forever (the C++ `-1e18`), which is
    /// before every time; the entry [`Vbv::new`] makes.
    pub t: Option<Ticks>,
    /// Bit/s.
    pub rate: u64,
}

/// State of the buffer model of one session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Vbv {
    /// Ticks of one display unit: `fps_d * max_bitrate`.
    pub unit: Ticks,
    /// Ticks of one second: `fps_n * upf * max_bitrate`.
    pub per_second: Ticks,
    /// The buffer delay D: `vbv_bits * fps_n * upf` ticks.
    pub d: Ticks,
    /// The queue at time `t`, just after the last picture was added.
    pub queue: BitTicks,
    /// Time of the last picture.
    pub t: Ticks,
    /// Rate history, ascending in time. Never empty after [`Vbv::new`]. The last entry runs
    /// until forever (the C++ `1e18`).
    pub changes: Vec<RateChange>,
}


// ---------------------------------------------------------------------------------------
// The specification (ghost): the blind contract of `contracts/blind.rs`, section 2, over the
// real types. Erased from the server's build.
// ---------------------------------------------------------------------------------------

/// A value as a saturating `u128` operation leaves it.
pub open spec fn sat(x: int) -> int {
    if x > u128::MAX as int { u128::MAX as int } else { x }
}

/// The entry began at or before `x` (`None`: since forever).
pub open spec fn began(c: RateChange, x: int) -> bool {
    match c.t {
        None => true,
        Some(t) => t as int <= x,
    }
}

/// "Ascending in time. Never empty." Only the first entry can be since forever.
pub open spec fn wf_history(h: Seq<RateChange>) -> bool {
    &&& h.len() >= 1
    &&& forall|i: int| 1 <= i < h.len() ==> (#[trigger] h[i]).t is Some
    &&& forall|i: int, j: int|
        0 <= i < j < h.len() && h[i].t is Some ==> (#[trigger] h[i]).t.unwrap() < (#[trigger] h[j]).t.unwrap()
}

/// rho(s): the rate in force at `s`; 0 before the first entry.
pub open spec fn rho(h: Seq<RateChange>, s: int) -> int
    decreases h.len(),
{
    if h.len() == 0 {
        0
    } else if began(h.last(), s) {
        h.last().rate as int
    } else {
        rho(h.drop_last(), s)
    }
}

/// Entry `i` is in force somewhere in `[x - d, x]`: it began at or before `x` and its
/// successor began after `x - d`.
pub open spec fn counts(h: Seq<RateChange>, d: int, x: int, i: int) -> bool {
    &&& began(h[i], x)
    &&& (i + 1 == h.len() || !began(h[i + 1], x - d))
}

/// The largest rate of the first `n` entries that count at `x`.
pub open spec fn rbar_upto(h: Seq<RateChange>, d: int, x: int, n: int) -> int
    decreases n,
{
    if n <= 0 {
        0
    } else {
        let m = rbar_upto(h, d, x, n - 1);
        if counts(h, d, x, n - 1) && h[n - 1].rate as int > m {
            h[n - 1].rate as int
        } else {
            m
        }
    }
}

/// rhobar(x) = max{ rho(s) : x - d <= s <= x }.
pub open spec fn rbar_spec(h: Seq<RateChange>, d: int, x: int) -> int {
    rbar_upto(h, d, x, h.len() as int)
}

/// rhobar as the module documentation defines it, as a predicate.
pub open spec fn is_rhobar(h: Seq<RateChange>, d: int, x: int, r: int) -> bool {
    &&& exists|s: int| x - d <= s <= x && #[trigger] rho(h, s) == r
    &&& forall|s: int| x - d <= s <= x ==> #[trigger] rho(h, s) <= r
}

/// The integral of rhobar over `[a, b)`: every breakpoint is a whole tick, so rhobar is
/// constant on each tick and the integral is this sum. Empty for `b <= a`.
pub open spec fn delivered_spec(h: Seq<RateChange>, d: int, a: int, b: int) -> int
    decreases b - a,
{
    if b <= a {
        0
    } else {
        delivered_spec(h, d, a, b - 1) + rbar_spec(h, d, b - 1)
    }
}

/// A breakpoint of the integral strictly inside `(a, b)`: the entry's time plus `d`.
pub open spec fn pt(c: RateChange, d: int, a: int, b: int) -> Option<int> {
    match c.t {
        None => None,
        Some(t) => if t as int + d > a && t as int + d < b {
            Some(t as int + d)
        } else {
            None
        },
    }
}

/// No change time and no change time plus `d` lies strictly inside `(lo, hi)`.
pub open spec fn no_break(h: Seq<RateChange>, d: int, lo: int, hi: int) -> bool {
    forall|k: int|
        0 <= k < h.len() ==> match (#[trigger] h[k]).t {
            None => true,
            Some(t) => !(lo < t as int && (t as int) < hi) && !(lo < t as int + d && t as int + d < hi),
        }
}

proof fn lemma_rbar_upto_const(h: Seq<RateChange>, d: int, lo: int, hi: int, x: int, y: int, n: int)
    requires
        no_break(h, d, lo, hi),
        lo <= x < hi,
        lo <= y < hi,
        0 <= n <= h.len(),
    ensures
        rbar_upto(h, d, x, n) == rbar_upto(h, d, y, n),
    decreases n,
{
    if n > 0 {
        lemma_rbar_upto_const(h, d, lo, hi, x, y, n - 1);
        let i = n - 1;
        assert(h[i] == h[i]);
        if i + 1 < h.len() {
            assert(h[i + 1] == h[i + 1]);
        }
        assert(counts(h, d, x, i) == counts(h, d, y, i));
    }
}

proof fn lemma_sum_const(h: Seq<RateChange>, d: int, a: int, lo: int, hi: int, r: int)
    requires
        a <= lo <= hi,
        forall|x: int| lo <= x < hi ==> #[trigger] rbar_spec(h, d, x) == r,
    ensures
        delivered_spec(h, d, a, hi) == delivered_spec(h, d, a, lo) + r * (hi - lo),
    decreases hi - lo,
{
    if hi > lo {
        lemma_sum_const(h, d, a, lo, hi - 1, r);
        assert(r * (hi - lo) == r * (hi - 1 - lo) + r) by (nonlinear_arith);
    } else {
        assert(r * (hi - lo) == 0) by (nonlinear_arith)
            requires
                hi - lo == 0,
        ;
    }
}

proof fn lemma_rbar_nonneg(h: Seq<RateChange>, d: int, x: int, n: int)
    requires
        0 <= n <= h.len(),
    ensures
        rbar_upto(h, d, x, n) >= 0,
    decreases n,
{
    if n > 0 {
        lemma_rbar_nonneg(h, d, x, n - 1);
    }
}

proof fn lemma_sum_nonneg(h: Seq<RateChange>, d: int, a: int, b: int)
    ensures
        delivered_spec(h, d, a, b) >= 0,
    decreases b - a,
{
    if b > a {
        lemma_sum_nonneg(h, d, a, b - 1);
        lemma_rbar_nonneg(h, d, b - 1, h.len() as int);
    }
}

/// The entry began more than `d` before `t` (or since forever): its predecessor is history.
pub open spec fn old_entry(c: RateChange, d: int, t: int) -> bool {
    match c.t {
        None => true,
        Some(e) => t > e as int + d,
    }
}

/// An entry whose successor began more than `d` before `t` does not count from `t` on, and
/// without it rhobar is the same.
proof fn lemma_drop_first_upto(h: Seq<RateChange>, d: int, t: int, x: int, m: int)
    requires
        h.len() >= 2,
        old_entry(h[1], d, t),
        x >= t,
        0 <= m < h.len(),
    ensures
        rbar_upto(h, d, x, m + 1) == rbar_upto(h.remove(0), d, x, m),
    decreases m,
{
    let g = h.remove(0);
    if m == 0 {
        assert(!counts(h, d, x, 0));
        assert(rbar_upto(h, d, x, 0) == 0);
    } else {
        lemma_drop_first_upto(h, d, t, x, m - 1);
        assert(g[m - 1] == h[m]);
        if m + 1 < h.len() {
            assert(g[m] == h[m + 1]);
        }
        assert(counts(h, d, x, m) == counts(g, d, x, m - 1));
    }
}

proof fn lemma_drop_first(h: Seq<RateChange>, d: int, t: int)
    requires
        wf_history(h),
        h.len() >= 2,
        old_entry(h[1], d, t),
    ensures
        wf_history(h.remove(0)),
        h.remove(0).last() == h.last(),
        forall|x: int| x >= t ==> #[trigger] rbar_spec(h.remove(0), d, x) == rbar_spec(h, d, x),
{
    let g = h.remove(0);
    assert forall|x: int| x >= t implies #[trigger] rbar_spec(g, d, x) == rbar_spec(h, d, x) by {
        lemma_drop_first_upto(h, d, t, x, h.len() - 1);
    }
    assert forall|i: int| 1 <= i < g.len() implies (#[trigger] g[i]).t is Some by {
        assert(g[i] == h[i + 1]);
    }
    assert forall|i: int, j: int| 0 <= i < j < g.len() && g[i].t is Some implies (#[trigger] g[i]).t.unwrap() < (
    #[trigger] g[j]).t.unwrap() by {
        assert(g[i] == h[i + 1]);
        assert(g[j] == h[j + 1]);
    }
}

/// One entry, since forever: rhobar is its rate everywhere.
proof fn lemma_single(h: Seq<RateChange>, d: int, a: int, b: int)
    requires
        h.len() == 1,
        h[0].t is None,
        a <= b,
    ensures
        delivered_spec(h, d, a, b) == h[0].rate as int * (b - a),
{
    assert forall|x: int| a <= x < b implies #[trigger] rbar_spec(h, d, x) == h[0].rate as int by {
        assert(counts(h, d, x, 0));
        assert(rbar_upto(h, d, x, 0) == 0);
        assert(rbar_upto(h, d, x, 1) == h[0].rate as int);
    }
    lemma_sum_const(h, d, a, a, b, h[0].rate as int);
    assert(delivered_spec(h, d, a, a) == 0);
}

/// The breakpoints of the first `upto` entries (their times plus `d`) inside `(a, b)` are at
/// or below `lo`: consumed.
pub closed spec fn below(h: Seq<RateChange>, d: int, a: int, b: int, upto: int, lo: int) -> bool {
    forall|k: int|
        0 <= k < upto && k < h.len() ==> match pt(#[trigger] h[k], d, a, b) {
            None => true,
            Some(p) => p <= lo,
        }
}

/// The breakpoints of the entries from `from` on inside `(a, b)` are at or above `lo`.
pub closed spec fn above(h: Seq<RateChange>, d: int, a: int, b: int, from: int, lo: int) -> bool {
    forall|k: int|
        0 <= from <= k < h.len() ==> match pt(#[trigger] h[k], d, a, b) {
            None => true,
            Some(p) => p >= lo,
        }
}

proof fn lemma_below_start(h: Seq<RateChange>, d: int, a: int, b: int)
    ensures
        below(h, d, a, b, 0, a),
        above(h, d, a, b, 0, a),
{
    reveal(below);
    reveal(above);
}

proof fn lemma_skip(h: Seq<RateChange>, d: int, a: int, b: int, i: int, lo: int)
    requires
        0 <= i < h.len(),
        below(h, d, a, b, i, lo),
        above(h, d, a, b, i, lo),
        pt(h[i], d, a, b) is None,
    ensures
        below(h, d, a, b, i + 1, lo),
        above(h, d, a, b, i + 1, lo),
{
    reveal(below);
    reveal(above);
}

/// One step of the merge in [`Vbv::delivered`]: the point taken is the next breakpoint, no
/// other lies strictly between it and the last one.
#[verifier::spinoff_prover]
#[verifier::rlimit(60)]
proof fn lemma_merge(
    h: Seq<RateChange>,
    d: int,
    a: int,
    b: int,
    lo: int,
    i: int,
    j: int,
    ps: Option<int>,
    pe: Option<int>,
) -> (r: (int, int, int))
    requires
        wf_history(h),
        d >= 0,
        a <= lo <= b,
        0 <= i <= h.len(),
        0 <= j <= h.len(),
        below(h, 0, a, b, i, lo),
        below(h, d, a, b, j, lo),
        above(h, 0, a, b, i, lo),
        above(h, d, a, b, j, lo),
        i < h.len() ==> ps is Some && pt(h[i], 0, a, b) == ps,
        i == h.len() ==> ps is None,
        j < h.len() ==> pe is Some && pt(h[j], d, a, b) == pe,
        j == h.len() ==> pe is None,
    ensures
        ({
            let take_end = match (ps, pe) {
                (Some(s0), Some(e)) => e < s0,
                (Some(_), None) => false,
                (None, _) => true,
            };
            let (hi, i1, j1) = r;
            &&& r == if take_end {
                match pe {
                    Some(e) => (e, i, j + 1),
                    None => (b, i, j),
                }
            } else {
                (ps.unwrap(), i + 1, j)
            }
            &&& lo <= hi <= b
            &&& no_break(h, d, lo, hi)
            &&& below(h, 0, a, b, i1, hi)
            &&& below(h, d, a, b, j1, hi)
            &&& above(h, 0, a, b, i1, hi)
            &&& above(h, d, a, b, j1, hi)
        }),
{
    reveal(below);
    reveal(above);
    let take_end = match (ps, pe) {
        (Some(s0), Some(e)) => e < s0,
        (Some(_), None) => false,
        (None, _) => true,
    };
    let r = if take_end {
        match pe {
            Some(e) => (e, i, j + 1),
            None => (b, i, j),
        }
    } else {
        (ps.unwrap(), i + 1, j)
    };
    let (hi, i1, j1) = r;
    let n = h.len() as int;
    // every later start is at or after the one peeked, every later end likewise
    assert forall|k: int| i <= k < n implies match pt(#[trigger] h[k], 0, a, b) {
        None => true,
        Some(p) => ps is Some && p >= ps.unwrap() && (k > i ==> p > ps.unwrap()),
    } by {
        if pt(h[k], 0, a, b) is Some {
            assert(h[i].t is Some);
            if k > i {
                assert(h[i].t.unwrap() < h[k].t.unwrap());
            }
        }
    }
    assert forall|k: int| j <= k < n implies match pt(#[trigger] h[k], d, a, b) {
        None => true,
        Some(p) => pe is Some && p >= pe.unwrap() && (k > j ==> p > pe.unwrap()),
    } by {
        if pt(h[k], d, a, b) is Some {
            assert(h[j].t is Some);
            if k > j {
                assert(h[j].t.unwrap() < h[k].t.unwrap());
            }
        }
    }
    if i < n {
        assert(pt(h[i], 0, a, b) == ps);
    }
    if j < n {
        assert(pt(h[j], d, a, b) == pe);
    }
    assert(lo <= hi <= b);
    assert forall|k: int| 0 <= k < h.len() implies match (#[trigger] h[k]).t {
        None => true,
        Some(t) => !(lo < t as int && (t as int) < hi) && !(lo < t as int + d && t as int + d < hi),
    } by {
        let _ = pt(h[k], 0, a, b);
        let _ = pt(h[k], d, a, b);
    }
    assert(below(h, 0, a, b, i1, hi)) by {
        assert forall|k: int| 0 <= k < i1 && k < h.len() implies match pt(#[trigger] h[k], 0, a, b) {
            None => true,
            Some(p) => p <= hi,
        } by {}
    }
    assert(below(h, d, a, b, j1, hi)) by {
        assert forall|k: int| 0 <= k < j1 && k < h.len() implies match pt(#[trigger] h[k], d, a, b) {
            None => true,
            Some(p) => p <= hi,
        } by {}
    }
    assert(above(h, 0, a, b, i1, hi));
    assert(above(h, d, a, b, j1, hi));
    r
}

/// One piece of the sum in [`Vbv::delivered`], with the saturation.
proof fn lemma_piece(h: Seq<RateChange>, d: int, a: int, lo: int, hi: int, rate: int, s: int, piece: int, s1: int)
    requires
        a <= lo <= hi,
        rate >= 0,
        s == sat(delivered_spec(h, d, a, lo)),
        lo < hi ==> forall|x: int| lo <= x < hi ==> #[trigger] rbar_spec(h, d, x) == rate,
        piece == sat(rate * (hi - lo)),
        s1 == sat(s + piece),
    ensures
        s1 == sat(delivered_spec(h, d, a, hi)),
{
    lemma_sum_nonneg(h, d, a, lo);
    assert(rate * (hi - lo) >= 0) by (nonlinear_arith)
        requires
            rate >= 0,
            hi - lo >= 0,
    ;
    if lo < hi {
        lemma_sum_const(h, d, a, lo, hi, rate);
    } else {
        assert(rate * (hi - lo) == 0) by (nonlinear_arith)
            requires
                hi - lo == 0,
        ;
    }
}


/// rho at `s` is the rate of the last entry that began at or before `s`.
proof fn lemma_rho_is(h: Seq<RateChange>, s: int, k: int)
    requires
        wf_history(h),
        0 <= k < h.len(),
        began(h[k], s),
        k + 1 == h.len() || !began(h[k + 1], s),
    ensures
        rho(h, s) == h[k].rate as int,
    decreases h.len() - k,
{
    if k + 1 < h.len() {
        let g = h.drop_last();
        let n = h.len() as int;
        assert(h[k + 1].t is Some);
        if k + 1 < n - 1 {
            assert(h[k + 1].t.unwrap() < h[n - 1].t.unwrap());
        }
        assert(!began(h.last(), s));
        assert(g[k] == h[k]);
        if k + 1 < g.len() {
            assert(g[k + 1] == h[k + 1]);
        }
        assert(wf_history(g)) by {
            assert forall|i: int| 1 <= i < g.len() implies (#[trigger] g[i]).t is Some by {
                assert(g[i] == h[i]);
            }
            assert forall|i: int, j: int| 0 <= i < j < g.len() && g[i].t is Some implies (#[trigger] g[i]).t.unwrap()
                < (#[trigger] g[j]).t.unwrap() by {
                assert(g[i] == h[i]);
                assert(g[j] == h[j]);
            }
        }
        lemma_rho_is(g, s, k);
    }
}

/// The last entry that began at or before `s`, searching down from `j`.
proof fn lemma_in_force(h: Seq<RateChange>, s: int, j: int) -> (k: int)
    requires
        wf_history(h),
        began(h[0], s),
        0 <= j < h.len(),
        j + 1 == h.len() || !began(h[j + 1], s),
    ensures
        0 <= k < h.len(),
        began(h[k], s),
        k + 1 == h.len() || !began(h[k + 1], s),
    decreases j,
{
    if began(h[j], s) {
        j
    } else {
        lemma_in_force(h, s, j - 1)
    }
}

proof fn lemma_rbar_ge(h: Seq<RateChange>, d: int, x: int, n: int, i: int)
    requires
        0 <= i < n <= h.len(),
        counts(h, d, x, i),
    ensures
        rbar_upto(h, d, x, n) >= h[i].rate as int,
    decreases n,
{
    if i < n - 1 {
        lemma_rbar_ge(h, d, x, n - 1, i);
    }
}

/// An entry whose rate rhobar is, or -1 when rhobar is 0 for want of one.
proof fn lemma_rbar_attained(h: Seq<RateChange>, d: int, x: int, n: int) -> (i: int)
    requires
        0 <= n <= h.len(),
    ensures
        (i == -1 && rbar_upto(h, d, x, n) == 0) || (0 <= i < n && counts(h, d, x, i) && rbar_upto(h, d, x, n)
            == h[i].rate as int),
    decreases n,
{
    if n <= 0 {
        -1
    } else {
        let m = rbar_upto(h, d, x, n - 1);
        if counts(h, d, x, n - 1) && h[n - 1].rate as int > m {
            n - 1
        } else {
            lemma_rbar_attained(h, d, x, n - 1)
        }
    }
}

/// What [`Vbv::rbar`] computes entry by entry IS the module's rhobar, the maximum of rho over
/// `[x - d, x]`, wherever the history reaches back to `x - d`.
proof fn lemma_rbar_is_rhobar(h: Seq<RateChange>, d: int, x: int)
    requires
        wf_history(h),
        d >= 0,
        began(h[0], x - d),
    ensures
        is_rhobar(h, d, x, rbar_spec(h, d, x)),
        rbar_spec(h, d, x) >= rho(h, x),
{
    let n = h.len() as int;
    let r = rbar_spec(h, d, x);
    assert forall|s: int| x - d <= s <= x implies #[trigger] rho(h, s) <= r by {
        let k = lemma_in_force(h, s, n - 1);
        lemma_rho_is(h, s, k);
        assert(counts(h, d, x, k));
        lemma_rbar_ge(h, d, x, n, k);
    }
    let i = lemma_rbar_attained(h, d, x, n);
    let s0 = if i == -1 {
        x
    } else {
        match h[i].t {
            None => x - d,
            Some(t) => if t as int > x - d {
                t as int
            } else {
                x - d
            },
        }
    };
    if i == -1 {
        let k = lemma_in_force(h, x, n - 1);
        lemma_rho_is(h, x, k);
        assert(counts(h, d, x, k));
        lemma_rbar_ge(h, d, x, n, k);
        assert(rho(h, s0) == r);
    } else {
        if i + 1 < n {
            assert(h[i + 1].t is Some);
            if h[i].t is Some {
                assert(h[i].t.unwrap() < h[i + 1].t.unwrap());
            }
        }
        lemma_rho_is(h, s0, i);
        assert(rho(h, s0) == r);
    }
    assert(x - d <= s0 <= x);
}

/// The time of a rate change, or that time plus D, when it lies strictly inside `(a, b)`: an
/// interior breakpoint of [`Vbv::delivered`] (what its two filters let through).
fn point(t: Option<Ticks>, d: Ticks, a: Ticks, b: Ticks) -> (r: Option<Ticks>)
    ensures
        match r {
            None => pt(RateChange { t, rate: 0 }, d as int, a as int, b as int) is None,
            Some(p) => pt(RateChange { t, rate: 0 }, d as int, a as int, b as int) == Some(p as int),
        },
{
    match t {
        None => None,
        Some(t) => {
            let x = t.saturating_add(d);
            if x > a && x < b {
                Some(x)
            } else {
                None
            }
        },
    }
}

/// `c.t.is_none_or(|ct| ct.saturating_add(d) < t)`: the entry began more than D before `t`.
fn began_before(ct: Option<Ticks>, d: Ticks, t: Ticks) -> (r: bool)
    ensures
        r == old_entry(RateChange { t: ct, rate: 0 }, d as int, t as int),
{
    match ct {
        None => true,
        Some(ct) => ct.saturating_add(d) < t,
    }
}

/// `i128::try_from(x).unwrap_or(i128::MAX)`.
fn signed(x: u128) -> (r: i128)
    ensures
        0 <= r,
        x <= i128::MAX ==> r == x,
        x > i128::MAX ==> r == i128::MAX,
{
    i128::try_from(x).unwrap_or(i128::MAX)
}

impl Vbv {
    /// The queue at time `to` when the mux delivers rhobar while data is queued.
    pub open spec fn drained(&self, to: int) -> int {
        let out = delivered_spec(self.changes@, self.d as int, self.t as int, to);
        if self.queue as int > out {
            self.queue as int - out
        } else {
            0
        }
    }

    /// What is deliverable in the next D, at the rates known now.
    pub open spec fn cap_spec(&self) -> int {
        delivered_spec(self.changes@, self.d as int, self.t as int, self.t as int + self.d as int)
    }

    /// A picture of `bits` bits fits now: it and all that is queued leave the mux within D.
    pub open spec fn fits(&self, bits: int) -> bool {
        self.queue as int + bits * self.per_second as int <= self.cap_spec()
    }

    /// The session has no picture yet: at its first picture's time, nothing queued, only the
    /// opening entry in the history. Nothing has been promised at the opening rate.
    pub open spec fn unstarted(&self) -> bool {
        &&& self.t == 0
        &&& self.queue == 0
        &&& self.changes@.len() == 1
        &&& self.changes@[0].t is None
    }

    /// The model of a session at `fps_n / fps_d` frames a second with `upf` display units per
    /// frame period, a buffer of `vbv_bits / max_bitrate` seconds and the initial rate `rate`:
    /// empty queue, at time 0, the rate in force since forever (`Vbv::init`; the C++ put the
    /// first history entry at -1e18).
    ///
    /// The products saturate (see the module's bounds). `fps_n`, `fps_d`, `upf` and
    /// `max_bitrate` are at least 1 in every session that can be opened; the model itself does
    /// not divide.
    pub fn new(
        fps_n: u32,
        fps_d: u32,
        upf: u8,
        max_bitrate: u64,
        vbv_bits: u64,
        rate: u64,
    ) -> (v: Self)
        ensures
            wf_history(v.changes@),
            v.unit as int == fps_d as int * max_bitrate as int,
            v.per_second as int == sat(fps_n as int * upf as int * max_bitrate as int),
            v.d as int == sat(vbv_bits as int * (fps_n as int * upf as int)),
            v.queue == 0,
            v.t == 0,
            v.changes@.len() == 1,
            v.changes@[0] == (RateChange { t: None, rate }),
            // C.3 "the VBV buffer is initially empty": all of the first D at `rate` is the
            // first picture's
            v.cap_spec() == rate as int * v.d as int,
    {
        // frame periods a second times units a frame: display units a second, as fps_n_upf / fps_d
        assert(fps_n as int * upf as int <= 0xffff_ffff * 0xff) by (nonlinear_arith)
            requires
                fps_n <= 0xffff_ffff,
                upf <= 0xff,
        ;
        assert(fps_d as int * max_bitrate as int <= 0xffff_ffff * 0xffff_ffff_ffff_ffff) by (nonlinear_arith)
            requires
                fps_d <= 0xffff_ffff,
                max_bitrate <= 0xffff_ffff_ffff_ffff,
        ;
        assert(fps_n as int * upf as int >= 0 && fps_d as int * max_bitrate as int >= 0) by (nonlinear_arith);
        assert(fps_n as int * upf as int * max_bitrate as int >= 0 && vbv_bits as int * (fps_n as int * upf as int)
            >= 0) by (nonlinear_arith);
        let fps_n_upf = u128::from(fps_n) * u128::from(upf);
        let v = Self {
            unit: u128::from(fps_d) * u128::from(max_bitrate),
            per_second: fps_n_upf.saturating_mul(u128::from(max_bitrate)),
            d: u128::from(vbv_bits).saturating_mul(fps_n_upf),
            queue: 0,
            t: 0,
            changes: vec![RateChange { t: None, rate }],
        };
        proof {
            lemma_single(v.changes@, v.d as int, 0, v.d as int);
        }
        v
    }

    /// The session has no picture yet ([`Vbv::unstarted`]): a rate set now is the rate it
    /// starts at.
    pub fn no_picture_yet(&self) -> (r: bool)
        ensures
            r == self.unstarted(),
    {
        self.t == 0 && self.queue == 0 && self.changes.len() == 1 && self.changes[0].t.is_none()
    }

    /// The time of a picture `units` display units after the session's first picture
    /// (saturates).
    pub fn ticks(&self, units: u64) -> (r: Ticks)
        ensures
            r as int == sat(units as int * self.unit as int),
    {
        assert(units as int * self.unit as int >= 0) by (nonlinear_arith);
        u128::from(units).saturating_mul(self.unit)
    }

    /// The current rate.
    pub fn rate(&self) -> (r: u64)
        ensures
            self.changes@.len() > 0 ==> r == self.changes@.last().rate,
            self.changes@.len() == 0 ==> r == 0,
            // rho now, when the entry in force has begun
            self.changes@.len() > 0 && began(self.changes@.last(), self.t as int) ==> r as int == rho(
                self.changes@,
                self.t as int,
            ),
    {
        let n = self.changes.len();
        if n == 0 {
            0
        } else {
            self.changes[n - 1].rate
        }
    }

    /// Change the rate at time `at` (no entry when the rate is unchanged; an entry at or after
    /// `at` is overwritten).
    ///
    /// Before the session's first picture ([`Vbv::unstarted`]) the rate set REPLACES the opening
    /// rate: the session exists from its first picture's time, nothing was accepted against
    /// the opening rate, and a mux that is told the new rate delivers the new rate from its
    /// first byte (H.222.0 2.4.2.6; `contracts/blind.rs`, O4 and
    /// `set_rate_before_first_picture`). All of the first D is then counted at `rate`, not at
    /// the larger of the two. From the first picture on, a rate that was in force counts for D
    /// after it is lowered: pictures were accepted against it, and the mux holds it that long.
    pub fn set_rate(&mut self, at: Ticks, rate: u64)
        requires
            wf_history(old(self).changes@),
            // O8: a change at a picture time, not before the entry in force began
            began(old(self).changes@.last(), at as int),
        ensures
            wf_history(final(self).changes@),
            final(self).unit == old(self).unit,
            final(self).per_second == old(self).per_second,
            final(self).d == old(self).d,
            final(self).queue == old(self).queue,
            final(self).t == old(self).t,
            final(self).changes@.last().rate == rate,
            began(final(self).changes@.last(), at as int),
            // the rate from `at` on
            forall|s: int| s >= at ==> #[trigger] rho(final(self).changes@, s) == rate,
            // O4, before the first picture: the opening rate is forgotten, and what the first
            // picture may be is the first D at the rate set (`set_rate_before_first_picture`)
            old(self).unstarted() ==> final(self).unstarted() && final(self).changes@[0].rate == rate
                && final(self).cap_spec() == rate as int * final(self).d as int,
            // from the first picture on: the past is not rewritten
            !old(self).unstarted() ==> forall|s: int|
                s < at ==> #[trigger] rho(final(self).changes@, s) == rho(old(self).changes@, s),
            // the history, as the body leaves it: unchanged, the last entry's rate replaced, or
            // one entry more
            !old(self).unstarted() && rate == old(self).changes@.last().rate ==> final(self).changes@ == old(self).changes@,
            !old(self).unstarted() && rate != old(self).changes@.last().rate && old(self).changes@.last().t == Some(at) ==> final(self).changes@ == old(self).changes@.update(
                old(self).changes@.len() - 1,
                RateChange { t: Some(at), rate },
            ),
            !old(self).unstarted() && rate != old(self).changes@.last().rate && old(self).changes@.last().t != Some(at) ==> final(self).changes@ == old(self).changes@.push(RateChange { t: Some(at), rate }),
    {
        let n = self.changes.len();
        let ghost h0 = self.changes@;
        if self.no_picture_yet() {
            // no picture yet: the session starts at this rate
            self.changes[0].rate = rate;
            proof {
                let h1 = self.changes@;
                assert(h1.len() == 1 && h1[0] == RateChange { t: None, rate });
                assert forall|s: int| #[trigger] rho(h1, s) == rate by {
                    assert(began(h1.last(), s));
                }
                lemma_single(h1, self.d as int, 0, self.d as int);
            }
            return;
        }
        if n > 0 {
            let last = self.changes[n - 1];
            if rate != last.rate {
                // (`None`, since forever, is before every `at`)
                let at_or_after = match last.t {
                    None => false,
                    Some(lt) => lt >= at,
                };
                if at_or_after {
                    self.changes[n - 1].rate = rate;
                    proof {
                        let h1 = self.changes@;
                        assert(h1.drop_last() == h0.drop_last());
                        assert(h1.last().t == Some(at));
                        assert forall|i: int, j: int| 0 <= i < j < h1.len() && h1[i].t is Some implies (
                        #[trigger] h1[i]).t.unwrap() < (#[trigger] h1[j]).t.unwrap() by {
                            assert(h1[i].t == h0[i].t);
                            assert(h1[j].t == h0[j].t);
                        }
                        assert forall|i: int| 1 <= i < h1.len() implies (#[trigger] h1[i]).t is Some by {
                            assert(h1[i].t == h0[i].t);
                        }
                    }
                } else {
                    self.changes.push(RateChange { t: Some(at), rate });
                    proof {
                        let h1 = self.changes@;
                        assert(h1.drop_last() == h0);
                    }
                }
            }
        } else {
            self.changes.push(RateChange { t: Some(at), rate });
        }
    }

    /// `rhobar` at time `x`, from the history known now: the largest rate of the entries that
    /// began at or before `x` and whose successor began after `x - D` (the last entry has
    /// none: it runs until forever).
    pub fn rbar(&self, x: Ticks) -> (r: u64)
        ensures
            // (at the last tick a `u128` holds, the successor's time plus D saturates)
            x < u128::MAX ==> r as int == rbar_spec(self.changes@, self.d as int, x as int),
            // the module's definition: the maximum of rho over [x - D, x], where the history
            // reaches back that far; never below the rate in force at x
            x < u128::MAX && wf_history(self.changes@) && began(self.changes@[0], x as int - self.d as int)
                ==> is_rhobar(self.changes@, self.d as int, x as int, r as int) && r as int >= rho(
                self.changes@,
                x as int,
            ),
    {
        proof {
            if wf_history(self.changes@) && began(self.changes@[0], x as int - self.d as int) {
                lemma_rbar_is_rhobar(self.changes@, self.d as int, x as int);
            }
        }
        let mut m = 0;
        let n = self.changes.len();
        let mut i: usize = 0;
        while i < n
            invariant
                i <= n,
                n == self.changes@.len(),
                x < u128::MAX ==> m as int == rbar_upto(self.changes@, self.d as int, x as int, i as int),
            decreases n - i,
        {
            let c = self.changes[i];
            let began = match c.t {
                None => true,
                Some(t) => t <= x,
            };
            let reaches = if i + 1 < n {
                match self.changes[i + 1].t {
                    None => false,
                    Some(end) => end.saturating_add(self.d) > x,
                }
            } else {
                // until forever
                true
            };
            // std::max(m, r): r only when m < r.
            if began && reaches && m < c.rate {
                m = c.rate;
            }
            i += 1;
        }
        m
    }

    /// `rhobar` at the middle of `[lo, hi]` (`lo <= hi`).
    ///
    /// The C++ evaluated `rbar(0.5 * (lo + hi))`. The middle may fall between two ticks, but
    /// [`Vbv::rbar`] compares its argument only with whole numbers of ticks `y` (a change time,
    /// a change time plus D), and for those `y <= (lo + hi) / 2` exactly when
    /// `y <= floor((lo + hi) / 2)`, and `y > (lo + hi) / 2` exactly when
    /// `y > floor((lo + hi) / 2)`: the value at the middle is the value at the tick at or below
    /// it.
    ///
    /// When no change time and no change time plus D lies strictly inside `(lo, hi)`, as for
    /// the pieces [`Vbv::delivered`] sums, neither comparison changes anywhere inside: an entry
    /// counts at the middle exactly when it began at or before `lo` and its successor began at
    /// or after `hi - D`. The value is then `rhobar` on the whole open interval, the maximum of
    /// the rates in force over it.
    fn rbar_mid(&self, lo: Ticks, hi: Ticks) -> (r: u64)
        ensures
            lo < hi && no_break(self.changes@, self.d as int, lo as int, hi as int) ==> forall|x: int|
                lo <= x < hi ==> #[trigger] rbar_spec(self.changes@, self.d as int, x) == r,
    {
        let mid = lo + hi.saturating_sub(lo) / 2;
        let r = self.rbar(mid);
        proof {
            if lo < hi && no_break(self.changes@, self.d as int, lo as int, hi as int) {
                assert forall|x: int| lo <= x < hi implies #[trigger] rbar_spec(self.changes@, self.d as int, x)
                    == r by {
                    lemma_rbar_upto_const(
                        self.changes@,
                        self.d as int,
                        lo as int,
                        hi as int,
                        x,
                        mid as int,
                        self.changes@.len() as int,
                    );
                }
            }
        }
        r
    }

    /// Integral of `rhobar` over `[a, b]`: what the mux is assumed to deliver (saturates).
    ///
    /// The C++ (`gint`) collects the breakpoints `a`, `b`, every change time and every change
    /// time plus D strictly inside `(a, b)`, sorts them and sums `rbar(midpoint) * width` from
    /// left to right. The change times ascend strictly and so do the times plus D, so both
    /// lists of interior points are already sorted and a merge yields the sorted sequence
    /// without allocating.
    ///
    /// With `a > b` the result is `rbar` at the middle of `[b, a]` times `a - b`, whatever
    /// changes lie in between (the C++ sorts `{b, a}` and looks for points strictly inside
    /// `(a, b)`, of which there are none).
    #[verifier::spinoff_prover]
    #[verifier::rlimit(60)]
    pub fn delivered(&self, a: Ticks, b: Ticks) -> (r: BitTicks)
        requires
            wf_history(self.changes@),
            // O7: time does not run backwards (H.262 C.9 to C.12). The body's answer for
            // `a > b` is a positive delivery; Annex C has none.
            a <= b,
        ensures
            r as int == sat(delivered_spec(self.changes@, self.d as int, a as int, b as int)),
    {
        if a > b {
            return u128::from(self.rbar_mid(b, a)).saturating_mul(a - b);
        }
        let d = self.d;
        let n = self.changes.len();
        let ghost h = self.changes@;
        let ghost dd = d as int;
        // `starts`: the change times strictly inside (a, b), from entry `i` on; `ends`: the
        // change times plus D strictly inside, from entry `j` on (the two peekable filters).
        let mut i: usize = 0;
        let mut j: usize = 0;
        let mut s: BitTicks = 0;
        let mut lo = a;
        let mut done = false;
        proof {
            lemma_sum_nonneg(h, dd, a as int, a as int);
            lemma_below_start(h, 0, a as int, b as int);
            lemma_below_start(h, dd, a as int, b as int);
        }
        while !done
            invariant
                h == self.changes@,
                dd == d as int,
                d == self.d,
                n == h.len(),
                wf_history(h),
                i <= n,
                j <= n,
                a <= lo <= b,
                done ==> lo == b,
                s as int == sat(delivered_spec(h, dd, a as int, lo as int)),
                !done ==> below(h, 0, a as int, b as int, i as int, lo as int),
                !done ==> below(h, dd, a as int, b as int, j as int, lo as int),
                !done ==> above(h, 0, a as int, b as int, i as int, lo as int),
                !done ==> above(h, dd, a as int, b as int, j as int, lo as int),
            decreases (n - i) + (n - j) + (if done { 0int } else { 1int }),
        {
            let ghost i_in = i;
            let ghost j_in = j;
            // starts.peek()
            let mut ps = if i < n {
                point(self.changes[i].t, 0, a, b)
            } else {
                None
            };
            while i < n && ps.is_none()
                invariant
                    h == self.changes@,
                    n == h.len(),
                    i_in <= i <= n,
                    below(h, 0, a as int, b as int, i as int, lo as int),
                    above(h, 0, a as int, b as int, i as int, lo as int),
                    i < n ==> match ps {
                        None => pt(h[i as int], 0, a as int, b as int) is None,
                        Some(p) => pt(h[i as int], 0, a as int, b as int) == Some(p as int),
                    },
                    i == n ==> ps is None,
                decreases n - i,
            {
                proof {
                    lemma_skip(h, 0, a as int, b as int, i as int, lo as int);
                }
                i += 1;
                ps = if i < n {
                    point(self.changes[i].t, 0, a, b)
                } else {
                    None
                };
            }
            // ends.peek()
            let mut pe = if j < n {
                point(self.changes[j].t, d, a, b)
            } else {
                None
            };
            while j < n && pe.is_none()
                invariant
                    h == self.changes@,
                    n == h.len(),
                    dd == d as int,
                    j_in <= j <= n,
                    below(h, dd, a as int, b as int, j as int, lo as int),
                    above(h, dd, a as int, b as int, j as int, lo as int),
                    j < n ==> match pe {
                        None => pt(h[j as int], dd, a as int, b as int) is None,
                        Some(p) => pt(h[j as int], dd, a as int, b as int) == Some(p as int),
                    },
                    j == n ==> pe is None,
                decreases n - j,
            {
                proof {
                    lemma_skip(h, dd, a as int, b as int, j as int, lo as int);
                }
                j += 1;
                pe = if j < n {
                    point(self.changes[j].t, d, a, b)
                } else {
                    None
                };
            }
            proof {
                let gs = match ps {
                    Some(p) => Some(p as int),
                    None => None,
                };
                let ge = match pe {
                    Some(p) => Some(p as int),
                    None => None,
                };
                lemma_merge(h, dd, a as int, b as int, lo as int, i as int, j as int, gs, ge);
            }
            // the merge: the smaller of the two, the start on a tie; then `b` once
            let take_end = match (ps, pe) {
                (Some(s0), Some(e)) => e < s0,
                (Some(_), None) => false,
                (None, _) => true,
            };
            let hi = if take_end {
                match pe {
                    Some(e) => {
                        j += 1;
                        e
                    },
                    None => {
                        done = true;
                        b
                    },
                }
            } else {
                match ps {
                    Some(s0) => {
                        i += 1;
                        s0
                    },
                    None => {
                        // (not reached: without a start the end is taken)
                        done = true;
                        b
                    },
                }
            };
            // (the points ascend because the history does; were it made not to, a piece that
            // runs backwards counts as empty)
            let width = hi.saturating_sub(lo);
            let rate = self.rbar_mid(lo, hi);
            let piece = u128::from(rate).saturating_mul(width);
            let ghost s0 = s;
            s = s.saturating_add(piece);
            proof {
                lemma_piece(h, dd, a as int, lo as int, hi as int, rate as int, s0 as int, piece as int, s as int);
            }
            lo = hi;
        }
        s
    }

    /// Advance to the time of the next picture and drop history older than D. Returns the queue
    /// before the picture is added.
    pub fn advance(&mut self, t: Ticks) -> (q: BitTicks)
        requires
            wf_history(old(self).changes@),
            // O7: picture times do not go backwards (H.262 C.9 to C.12)
            t >= old(self).t,
        ensures
            wf_history(final(self).changes@),
            final(self).unit == old(self).unit,
            final(self).per_second == old(self).per_second,
            final(self).d == old(self).d,
            final(self).t == t,
            q == final(self).queue,
            // the queue drains by exactly what the mux is assumed to deliver, not below empty
            q as int == old(self).drained(t as int),
            // no time, no delivery
            t == old(self).t ==> q == old(self).queue,
            // dropping history changes neither the rate in force nor rhobar from `t` on
            final(self).changes@.last() == old(self).changes@.last(),
            forall|x: int|
                x >= t ==> #[trigger] rbar_spec(final(self).changes@, final(self).d as int, x) == rbar_spec(
                    old(self).changes@,
                    old(self).d as int,
                    x,
                ),
    {
        let delivered = self.delivered(self.t, t);
        proof {
            lemma_sum_nonneg(self.changes@, self.d as int, self.t as int, t as int);
        }
        // max(0, queue - delivered); a saturated `delivered` is larger than any queue
        self.queue = self.queue.saturating_sub(delivered);
        self.t = t;
        let d = self.d;
        // Keep the newest entry that started at or before t - D and everything after it.
        let n = self.changes.len();
        let ghost h0 = self.changes@;
        let mut old_n: usize = 0;
        while old_n + 1 < n && began_before(self.changes[old_n + 1].t, d, t)
            invariant
                h0 == self.changes@,
                n == h0.len(),
                old_n < n,
                forall|m: int| 1 <= m <= old_n ==> old_entry(#[trigger] h0[m], d as int, t as int),
            decreases n - old_n,
        {
            old_n += 1;
        }
        // drain(..old_n)
        let mut k: usize = 0;
        while k < old_n
            invariant
                k <= old_n < n,
                n == h0.len(),
                d == self.d,
                self.changes@ == h0.subrange(k as int, n as int),
                wf_history(self.changes@),
                self.changes@.last() == h0.last(),
                forall|m: int| 1 <= m <= old_n ==> old_entry(#[trigger] h0[m], d as int, t as int),
                forall|x: int|
                    x >= t ==> #[trigger] rbar_spec(self.changes@, d as int, x) == rbar_spec(h0, d as int, x),
            decreases old_n - k,
        {
            proof {
                let cur = self.changes@;
                assert(cur[1] == h0[k as int + 1]);
                assert(old_entry(h0[k as int + 1], d as int, t as int));
                lemma_drop_first(cur, d as int, t as int);
                assert(cur.remove(0) =~= h0.subrange(k as int + 1, n as int));
            }
            self.changes.remove(0);
            k += 1;
        }
        self.queue
    }

    /// What can be delivered in the next D (saturates).
    pub fn cap(&self) -> (r: BitTicks)
        requires
            wf_history(self.changes@),
        ensures
            self.t as int + self.d as int <= u128::MAX ==> r as int == sat(self.cap_spec()),
    {
        self.delivered(self.t, self.t.saturating_add(self.d))
    }

    /// `cap() - queue`: how large the next picture may be. Negative when the queue holds more
    /// than can be delivered in D. (Each of the two saturates at `i128::MAX`.)
    pub fn room(&self) -> (r: i128)
        requires
            wf_history(self.changes@),
        ensures
            // inside the module's bounds: exactly cap - queue
            self.t as int + self.d as int <= u128::MAX && self.cap_spec() <= i128::MAX && self.queue <= i128::MAX
                ==> r as int == self.cap_spec() - self.queue as int,
            // and then the sign is the fit: the queue can be delivered within D
            self.t as int + self.d as int <= u128::MAX && self.cap_spec() <= i128::MAX && self.queue <= i128::MAX
                ==> (r >= 0 <==> self.fits(0)),
    {
        proof {
            lemma_sum_nonneg(self.changes@, self.d as int, self.t as int, self.t as int + self.d as int);
        }
        signed(self.cap()) - signed(self.queue)
    }

    /// Add a coded picture of `bits` (saturates). Returns whether it fits: whether it and all
    /// that was queued before it leave the mux within D, at the rates known now (H.262 C.6
    /// seen from the mux). The model takes the picture either way; a picture that does not fit
    /// is a buffer violation, and this is the one place that says so, in whole numbers.
    pub fn add(&mut self, bits: u64) -> (fit: bool)
        requires
            wf_history(old(self).changes@),
        ensures
            final(self).unit == old(self).unit,
            final(self).per_second == old(self).per_second,
            final(self).d == old(self).d,
            final(self).t == old(self).t,
            final(self).changes@ == old(self).changes@,
            final(self).queue as int == sat(old(self).queue as int + bits as int * old(self).per_second as int),
            // both directions of the fit, inside the module's bounds: the picture fitted
            // before exactly when what is queued after it can be delivered within D
            old(self).t as int + old(self).d as int <= u128::MAX
                && old(self).queue as int + bits as int * old(self).per_second as int <= u128::MAX
                ==> (fit <==> old(self).fits(bits as int)) && (fit <==> final(self).fits(0)),
    {
        assert(bits as int * self.per_second as int >= 0) by (nonlinear_arith);
        self.queue = self.queue.saturating_add(u128::from(bits).saturating_mul(self.per_second));
        proof {
            lemma_sum_nonneg(self.changes@, self.d as int, self.t as int, self.t as int + self.d as int);
        }
        // (a delivery too large to count is larger than any queue)
        self.cap() >= self.queue
    }
}

} // verus!

#[cfg(test)]
mod tests {
    use super::*;

    /// The C++ `gint` as written: a vector of breakpoints, sorted, summed left to right, the
    /// rate of each piece the one of the tick at or below its middle.
    fn gint_sorted(v: &Vbv, a: Ticks, b: Ticks) -> BitTicks {
        let mut bp = vec![a, b];
        for c in &v.changes {
            let Some(t) = c.t else { continue };
            if t > a && t < b {
                bp.push(t);
            }
            if t + v.d > a && t + v.d < b {
                bp.push(t + v.d);
            }
        }
        bp.sort_unstable();
        let mut s = 0;
        for w in bp.windows(2) {
            s += u128::from(v.rbar(w[0] + (w[1] - w[0]) / 2)) * (w[1] - w[0]);
        }
        s
    }

    /// `rhobar` over the open interval `(lo, hi)` when no breakpoint lies strictly inside: the
    /// largest rate of the entries that began at or before `lo` and whose successor began at or
    /// after `hi - D`.
    fn rbar_over(v: &Vbv, lo: Ticks, hi: Ticks) -> u64 {
        let mut m = 0;
        for (i, c) in v.changes.iter().enumerate() {
            let began = c.t.is_none_or(|t| t <= lo);
            let reaches = match v.changes.get(i + 1) {
                None => true,
                Some(n) => n.t.is_some_and(|end| end + v.d >= hi),
            };
            if began && reaches {
                m = m.max(c.rate);
            }
        }
        m
    }

    /// A fixed xorshift sequence.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        /// A value in `0..n`.
        fn below(&mut self, n: u128) -> u128 {
            u128::from(self.next() >> 11) % n.max(1)
        }
        /// A rate from 100 kbit/s to 10.1 Mbit/s.
        fn rate(&mut self) -> u64 {
            100_000 + self.next() % 10_000_000
        }
    }

    /// Random walks over the model: rate changes at picture times, pictures of random size.
    /// The callback gets the model, the generator and the next picture's time.
    fn walks(mut f: impl FnMut(&mut Vbv, &mut Rng, Ticks)) {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for walk in 0..64 {
            let (fps_n, fps_d, upf) =
                [(25, 1, 1), (30000, 1001, 2), (60000, 1001, 1), (5, 1, 1)][walk % 4];
            let max = 10_100_000;
            // D from 0.1 to 1.1 s
            let vbv_bits = max / 10 + rng.next() % max;
            let mut v = Vbv::new(fps_n, fps_d, upf, max, vbv_bits, rng.rate());
            for n in 0..300 {
                let t = v.ticks(n * u64::from(upf));
                f(&mut v, &mut rng, t);
            }
        }
    }

    #[test]
    fn units() {
        // 30000/1001 interlaced, 15 Mbit/s ceiling, the Main level buffer.
        let v = Vbv::new(30000, 1001, 2, 15_000_000, 1_835_008, 4_000_000);
        assert_eq!(v.unit, 1001 * 15_000_000);
        assert_eq!(v.per_second, 60000 * 15_000_000);
        assert_eq!(v.d, 1_835_008 * 60000);
        // 60000 fields are 1001 seconds
        assert_eq!(v.ticks(60000), 1001 * v.per_second);
        // D seconds times the ceiling is the buffer
        assert_eq!(u128::from(15_000_000u64) * v.d, 1_835_008 * v.per_second);
        assert_eq!(
            v.changes,
            [RateChange {
                t: None,
                rate: 4_000_000
            }]
        );
        assert_eq!((v.queue, v.t), (0, 0));
    }

    #[test]
    fn selftest_rate_decrease() {
        // D = 0.5 s; one display unit is 1/20 s.
        let mut v = Vbv::new(20, 1, 1, 8_000_000, 4_000_000, 8_000_000);
        let ps = v.per_second;
        let bits = |x: BitTicks| (x / ps, x % ps);
        v.advance(v.ticks(20));
        v.set_rate(v.ticks(20), 4_000_000);
        let c0 = bits(v.cap());
        v.advance(v.ticks(25));
        let c1 = bits(v.cap());
        v.advance(v.ticks(32));
        let c2 = bits(v.cap());
        // the old rate counts for D after the change: 8e6 * 0.5; 8e6 * 0.25 + 4e6 * 0.25; 4e6 * 0.5
        assert_eq!(c0, (4_000_000, 0));
        assert_eq!(c1, (3_000_000, 0));
        assert_eq!(c2, (2_000_000, 0));
    }

    #[test]
    fn a_rate_set_before_the_first_picture_is_the_opening_rate() {
        // The session is opened at its ceiling and told its rate before its first picture
        // (the server's start): the mux delivers that rate, and so does the model.
        let mut v = Vbv::new(20, 1, 1, 8_000_000, 4_000_000, 8_000_000);
        v.advance(0);
        v.set_rate(0, 2_000_000);
        assert_eq!(
            v.changes,
            [RateChange {
                t: None,
                rate: 2_000_000
            }]
        );
        assert_eq!(v.rbar(0), 2_000_000);
        assert_eq!(v.cap(), 2_000_000 * v.d);
        // and again, upwards: still no picture
        v.set_rate(0, 6_000_000);
        assert_eq!(v.changes.len(), 1);
        assert_eq!(v.cap(), 6_000_000 * v.d);
    }

    #[test]
    fn the_rate_of_the_first_picture_counts_for_d_after_it() {
        // A change after the first picture was accepted: the rate it was accepted against
        // still counts until D.
        let mut v = Vbv::new(20, 1, 1, 8_000_000, 4_000_000, 8_000_000);
        v.advance(0);
        v.add(1_000_000);
        v.set_rate(0, 2_000_000);
        assert_eq!(v.changes.len(), 2);
        assert_eq!(v.rbar(0), 8_000_000);
        assert_eq!(v.rbar(v.d - 1), 8_000_000);
        assert_eq!(v.rbar(v.d), 2_000_000);
        assert_eq!(v.cap(), 8_000_000 * v.d);
        // one unit before D has passed the entry is still there; at D it is not yet dropped
        // (it ended exactly D ago), one unit later it is
        v.advance(v.ticks(9));
        assert_eq!(v.changes.len(), 2);
        v.advance(v.ticks(10));
        assert_eq!(v.ticks(10), v.d);
        assert_eq!(v.changes.len(), 2);
        v.advance(v.ticks(11));
        assert_eq!(
            v.changes,
            [RateChange {
                t: Some(0),
                rate: 2_000_000
            }]
        );
    }

    #[test]
    fn set_rate_overwrites_or_appends() {
        let mut v = Vbv::new(1, 1, 2, 1_000_000, 500_000, 1_000_000);
        let (one, half) = (v.ticks(2), v.ticks(1));
        // (a session with its first picture)
        v.add(1000);
        v.set_rate(one, 1_000_000);
        assert_eq!(v.changes.len(), 1);
        v.set_rate(one, 2_000_000);
        assert_eq!(v.changes.len(), 2);
        v.set_rate(one, 3_000_000);
        assert_eq!(
            v.changes[1],
            RateChange {
                t: Some(one),
                rate: 3_000_000
            }
        );
        v.set_rate(half, 4_000_000);
        assert_eq!(v.changes.len(), 2);
        assert_eq!(v.changes[1].t, Some(one));
        assert_eq!(v.rate(), 4_000_000);
    }

    #[test]
    fn delivered_backwards_is_one_piece() {
        let mut v = Vbv::new(20, 1, 1, 8_000_000, 4_000_000, 8_000_000);
        v.add(1);
        v.set_rate(v.ticks(4), 1_000_000);
        v.set_rate(v.ticks(30), 3_000_000);
        // the middle of [0, 60 units] is unit 30: the rates in force over the D before it are
        // 1e6 and (from this tick on) 3e6
        let (a, b) = (v.ticks(60), 0);
        assert_eq!(v.delivered(a, b), 3_000_000 * (a - b));
        // one tick less and the middle falls half a tick before the change: the tick below
        let a = a - 1;
        assert_eq!(v.delivered(a, b), 1_000_000 * (a - b));
        // and going back takes from the queue like going on
        v.add(1_000_000);
        v.advance(v.ticks(60));
        let q = v.queue;
        v.add(4_000_000);
        v.advance(v.ticks(59));
        assert_eq!(v.t, v.ticks(59));
        assert_eq!(v.queue, q + 4_000_000 * v.per_second - 3_000_000 * v.unit);
    }

    #[test]
    fn saturation() {
        // Far outside the bounds: nothing wraps or panics.
        let mut v = Vbv::new(u32::MAX, u32::MAX, 255, u64::MAX, u64::MAX, u64::MAX);
        v.add(u64::MAX);
        assert_eq!(v.queue, u128::MAX);
        let mut v = Vbv {
            unit: u128::MAX,
            per_second: u128::MAX,
            d: u128::MAX,
            queue: 0,
            t: 0,
            changes: vec![RateChange {
                t: None,
                rate: u64::MAX,
            }],
        };
        v.add(u64::MAX);
        assert_eq!(v.queue, u128::MAX);
        assert_eq!(v.cap(), u128::MAX);
        assert_eq!(v.room(), 0);
        v.set_rate(v.ticks(u64::MAX), 1);
        assert_eq!(v.advance(v.ticks(u64::MAX)), 0);
        // a delivery too large to count empties the queue, as the true one would
        let mut v = Vbv::new(60000, 1001, 2, 1 << 40, 1 << 33, 1 << 40);
        v.add(1 << 40);
        assert_eq!(v.delivered(0, u128::MAX), u128::MAX);
        assert_eq!(v.advance(u128::MAX), 0);
    }

    #[test]
    fn delivered_equals_sorted_breakpoints() {
        walks(|v, rng, t| {
            if rng.next().is_multiple_of(5) {
                v.set_rate(t, rng.rate());
            }
            let two = 2 * v.per_second;
            let a = t.saturating_sub(rng.below(two));
            let b = t + rng.below(two);
            assert_eq!(v.delivered(a, b), gint_sorted(v, a, b));
            assert_eq!(v.cap(), gint_sorted(v, v.t, v.t + v.d));
            v.advance(t);
        });
    }

    /// On the pieces `delivered` sums, the rate at the middle is the rate over the piece.
    #[test]
    fn a_piece_has_one_rate() {
        walks(|v, rng, t| {
            if rng.next().is_multiple_of(3) {
                v.set_rate(t, rng.rate());
            }
            v.advance(t);
            let two = 2 * v.per_second;
            let a = t.saturating_sub(rng.below(two));
            let b = t + rng.below(two);
            let mut bp = vec![a, b];
            for c in v.changes.iter().filter_map(|c| c.t) {
                bp.extend([c, c + v.d].into_iter().filter(|x| *x > a && *x < b));
            }
            bp.sort_unstable();
            let mut sum = 0;
            for w in bp.windows(2).filter(|w| w[0] < w[1]) {
                let r = rbar_over(v, w[0], w[1]);
                assert_eq!(v.rbar_mid(w[0], w[1]), r);
                // every tick strictly inside, and the first (a change takes effect at its tick)
                assert_eq!(v.rbar(w[0]), r);
                assert_eq!(v.rbar(w[1] - 1), r);
                assert_eq!(v.rbar(w[0] + rng.below(w[1] - w[0])), r);
                sum += u128::from(r) * (w[1] - w[0]);
            }
            assert_eq!(v.delivered(a, b), sum);
        });
    }

    #[test]
    fn rbar_is_max_of_last_d() {
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        for _ in 0..64 {
            let max = 10_100_000;
            let vbv_bits = max / 10 + rng.next() % max;
            // a frame period from 0.02 to 0.22 s
            let fps_d = 20 + u32::try_from(rng.next() % 200).unwrap_or(0);
            let mut v = Vbv::new(1000, fps_d, 1, max, vbv_bits, rng.rate());
            // The whole history, never pruned.
            let mut log = v.changes.clone();
            for n in 0..300 {
                let t = v.ticks(n);
                v.advance(t);
                if rng.next().is_multiple_of(4) {
                    let r = rng.rate();
                    v.set_rate(t, r);
                    if n == 0 {
                        // before the first picture: the opening rate itself
                        log[0].rate = r;
                    } else if log.last().is_some_and(|l| l.rate == r) {
                    } else if let Some(last) = log.last_mut().filter(|l| l.t >= Some(t)) {
                        last.rate = r;
                    } else {
                        log.push(RateChange {
                            t: Some(t),
                            rate: r,
                        });
                    }
                }
                assert!(v.changes.iter().all(|c| log.contains(c)));
                let x = t + rng.below(v.d);
                // The rates in force somewhere in (x - D, x].
                let mut want = 0;
                for (i, c) in log.iter().enumerate() {
                    let began = c.t.is_none_or(|ct| ct <= x);
                    let reaches = log
                        .get(i + 1)
                        .is_none_or(|n| n.t.is_some_and(|end| end + v.d > x));
                    if began && reaches {
                        want = want.max(c.rate);
                    }
                }
                assert_eq!(v.rbar(x), want);
            }
        }
    }

    #[test]
    fn delivered_is_additive() {
        walks(|v, rng, t| {
            if rng.next().is_multiple_of(4) {
                v.set_rate(t, rng.rate());
            }
            v.advance(t);
            let two = 2 * v.per_second;
            let a = t.saturating_sub(rng.below(two / 2));
            let m = a + rng.below(two);
            let b = m + rng.below(two);
            assert_eq!(v.delivered(a, b), v.delivered(a, m) + v.delivered(m, b));
        });
    }

    #[test]
    fn queue_never_negative() {
        walks(|v, rng, t| {
            if rng.next().is_multiple_of(6) {
                v.set_rate(t, rng.rate());
            }
            let before = v.advance(t);
            assert_eq!(before, v.queue);
            // up to 1.2 times the room, in whole bits
            let room = u128::try_from(v.room().max(0)).unwrap_or(0) / v.per_second;
            let bits = u64::try_from((room * 6 / 5 * rng.below(1 << 20)) >> 20).unwrap_or(0);
            let q = v.queue;
            v.add(bits);
            assert_eq!(v.queue, q + u128::from(bits) * v.per_second);
        });
    }
}
