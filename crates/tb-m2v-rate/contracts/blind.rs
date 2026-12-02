//! Blind contracts for `tb-m2v-rate` (phase 1 of the experiment).
//!
//! Written from ITU-T H.262 Annex C (C.1 to C.12), H.222.0 2.4.2.3 / 2.4.2.6 and ATSC A/53
//! Part 4 6.1, and from the PUBLIC surface of this crate only (doc comments, type definitions,
//! signatures). No function body, private item, test, SPEC/STATUS, git history or caller was
//! read before this file was committed.
//!
//! Layout:
//!   1. Annex C as a ghost model (decoder side, real arithmetic scaled to integers).
//!   2. The crate's queue model as ghost functions (the dual, mux side).
//!   3. What the mux actually delivers, and the obligations that makes for the callers.
//!   4. Contracts on the public signatures of `vbv.rs`.
//!   5. Contracts on the integer decisions of `RateControl`.
//!   6. What the standards demand that this API cannot express.
//!
//! Units as the crate's documentation defines them: time in ticks of
//! `1 / (fps_n * upf * max_bitrate)` s, data in bit-ticks (bits times ticks per second), so
//! that `rate [bit/s] * interval [ticks]` is a whole number of bit-ticks. Annex C demands real
//! arithmetic "so that no rounding errors can propagate"; in these units every quantity of the
//! model is an integer, so `int` is exact.
//!
//! The exec stubs at the end (`external_body`) only carry the `requires` / `ensures`; in phase 2
//! the same clauses go onto the real functions.

use vstd::prelude::*;

verus! {

// ======================================================================================
// 1. Annex C, decoder side
// ======================================================================================

/// One coded picture as Annex C sees it: its picture data (C.5: headers and user data before
/// it, stuffing after it) in bit-ticks, and the time t(n) it is removed (C.6: instantaneously).
pub struct CPic {
    pub bits: int,
    pub t: int,
}

/// Bits of pictures 0..n (exclusive).
pub open spec fn sum_bits(p: Seq<CPic>, n: int) -> int
    decreases n,
{
    if n <= 0 { 0 } else { sum_bits(p, n - 1) + p[n - 1].bits }
}

/// C.9 to C.12: t(n+1) - t(n) is a positive multiple of T (one frame period, or one field
/// period in an interlaced sequence): 1, 2 or 3 display units. `unit` is T in ticks.
pub open spec fn c9_c12_intervals(p: Seq<CPic>, unit: int) -> bool {
    forall|n: int| 0 <= n && n + 1 < p.len() ==> {
        let dt = #[trigger] p[n + 1].t - p[n].t;
        dt == unit || dt == 2 * unit || dt == 3 * unit
    }
}

/// `arr(t)`: bit-ticks that have entered the VBV buffer by time t (cumulative). C.3: "the VBV
/// buffer is initially empty"; C.3.1: data enters at R(n) <= Rmax; data that does not exist
/// yet (picture n is made at e(n)) cannot enter.
pub open spec fn c3_input(arr: spec_fn(int) -> int, start: int, rmax: int) -> bool {
    &&& forall|t: int| t <= start ==> #[trigger] arr(t) == 0
    &&& forall|t1: int, t2: int| t1 <= t2 ==> 0 <= #[trigger] arr(t2) - #[trigger] arr(t1) <= rmax * (t2 - t1)
}

/// C.5: at each examination, before removing picture n, the buffer holds between 0 and B.
pub open spec fn c5_holds(p: Seq<CPic>, arr: spec_fn(int) -> int, b: int, n: int) -> bool {
    0 <= arr(p[n].t) - sum_bits(p, n) <= b
}

/// C.6 (low_delay = 0): all of picture n is in the buffer at t(n). No underflow.
pub open spec fn c6_holds(p: Seq<CPic>, arr: spec_fn(int) -> int, n: int) -> bool {
    arr(p[n].t) >= sum_bits(p, n + 1)
}

pub open spec fn annex_c_conforms(p: Seq<CPic>, arr: spec_fn(int) -> int, b: int) -> bool {
    forall|n: int| 0 <= n < p.len() ==> c5_holds(p, arr, b, n) && c6_holds(p, arr, n)
}

// ======================================================================================
// 2. The crate's model, mux side (ghost)
// ======================================================================================

/// A history entry: `t = None` is "since forever".
pub struct GChange {
    pub t: Option<int>,
    pub rate: int,
}

pub open spec fn began_by(c: GChange, x: int) -> bool {
    match c.t { None => true, Some(t) => t <= x }
}

/// "Ascending in time. Never empty." Only the first entry can be "since forever".
pub open spec fn wf_history(h: Seq<GChange>) -> bool {
    &&& h.len() >= 1
    &&& forall|i: int| 0 <= i < h.len() ==> (#[trigger] h[i]).rate >= 0
    &&& forall|i: int| 1 <= i < h.len() ==> (#[trigger] h[i]).t is Some
    &&& forall|i: int, j: int| 0 <= i < j < h.len() && h[i].t is Some
            ==> (#[trigger] h[i]).t.unwrap() < (#[trigger] h[j]).t.unwrap()
}

/// rho(s): the rate in force at s; 0 before the first entry (no session, nothing delivered).
pub open spec fn rho(h: Seq<GChange>, s: int) -> int
    decreases h.len(),
{
    if h.len() == 0 { 0 }
    else if began_by(h.last(), s) { h.last().rate }
    else { rho(h.drop_last(), s) }
}

/// rhobar(x) = max{ rho(s) : x - D <= s <= x } (module documentation), as a predicate.
pub open spec fn is_rhobar(h: Seq<GChange>, d: int, x: int, r: int) -> bool {
    &&& exists|s: int| x - d <= s <= x && #[trigger] rho(h, s) == r
    &&& forall|s: int| x - d <= s <= x ==> #[trigger] rho(h, s) <= r
}

/// The same as a function ("the largest rate of the entries that began at or before x and
/// whose successor began after x - D"): entry i covers [t_i, t_{i+1}).
pub open spec fn entry_counts(h: Seq<GChange>, d: int, x: int, i: int) -> bool {
    &&& began_by(h[i], x)
    &&& (i + 1 == h.len() || !began_by(h[i + 1], x - d))
}

pub open spec fn rbar_upto(h: Seq<GChange>, d: int, x: int, n: int) -> int
    decreases n,
{
    if n <= 0 { 0 } else {
        let m = rbar_upto(h, d, x, n - 1);
        if entry_counts(h, d, x, n - 1) && h[n - 1].rate > m { h[n - 1].rate } else { m }
    }
}

pub open spec fn rbar_spec(h: Seq<GChange>, d: int, x: int) -> int {
    rbar_upto(h, d, x, h.len() as int)
}

/// Integral of rhobar over [a, b). With every breakpoint a whole tick, rhobar is constant on
/// each open tick (x, x + 1) and equal there to `rbar_spec(x)`, so the integral is this sum.
/// Empty for b <= a: nothing is delivered in no time, and time does not run backwards.
pub open spec fn delivered_spec(h: Seq<GChange>, d: int, a: int, b: int) -> int
    decreases b - a,
{
    if b <= a { 0 } else { delivered_spec(h, d, a, b - 1) + rbar_spec(h, d, b - 1) }
}

/// The ghost state of the model.
pub struct GVbv {
    pub unit: int,
    pub per_second: int,
    pub d: int,
    pub queue: int,
    pub t: int,
    pub h: Seq<GChange>,
}

pub open spec fn g_cap(v: GVbv) -> int { delivered_spec(v.h, v.d, v.t, v.t + v.d) }
pub open spec fn g_room(v: GVbv) -> int { g_cap(v) - v.queue }

/// A picture of `bits` bits fits at the model's present time: it and everything queued before
/// it leave the mux within D. This is THE acceptance condition (C.6 seen from the mux).
pub open spec fn g_fits(v: GVbv, bits: int) -> bool {
    v.queue + bits * v.per_second <= g_cap(v)
}

/// The queue after an interval in which the mux delivers at least rhobar while data is queued.
pub open spec fn g_drain(v: GVbv, to: int) -> int {
    let out = delivered_spec(v.h, v.d, v.t, to);
    if v.queue > out { v.queue - out } else { 0 }
}

/// The rate history after `set_rate(at, rate)`: entries at or after `at` go, then one entry at
/// `at` unless that leaves the rate in force equal to `rate`.
pub open spec fn g_truncate(h: Seq<GChange>, at: int) -> Seq<GChange>
    decreases h.len(),
{
    if h.len() == 0 { h }
    else if h.last().t is Some && h.last().t.unwrap() >= at { g_truncate(h.drop_last(), at) }
    else { h }
}

// ======================================================================================
// 3. What the mux actually delivers
// ======================================================================================
//
// The mux is a separate component. It is TOLD rates; "a mux that is told a rate at some
// instant delivers at that rate from then, not before". A session exists from the instant it
// is opened: before that the mux delivers nothing for it, whatever the model's history says
// about "since forever".

/// What the mux was told, ascending in time: (instant on the session's picture clock, rate).
pub struct Told {
    pub at: int,
    pub rate: int,
}

/// The rate the mux delivers at while data is queued: the last one it was told; 0 before the
/// first (the session did not exist).
pub open spec fn mux_rate(told: Seq<Told>, s: int) -> int
    decreases told.len(),
{
    if told.len() == 0 { 0 }
    else if told.last().at <= s { told.last().rate }
    else { mux_rate(told.drop_last(), s) }
}

/// SOUNDNESS of the model against the mux, from time `from` on: the model never assumes more
/// than the mux delivers. Every `cap()`, `room()` and `advance()` is only as good as this.
pub open spec fn model_sound(h: Seq<GChange>, d: int, told: Seq<Told>, from: int) -> bool {
    forall|x: int| x >= from ==> #[trigger] rbar_spec(h, d, x) <= mux_rate(told, x)
}

/// And the mux never delivers above the ceiling: otherwise the VBV overflows (C.5, C.3.1
/// "R(n) <= Rmax for all picture data").
pub open spec fn mux_bounded(told: Seq<Told>, max_bitrate: int) -> bool {
    forall|i: int| 0 <= i < told.len() ==> 0 <= (#[trigger] told[i]).rate <= max_bitrate
}

// Caller obligations that follow (to be traced through the encoder and the server in phase 2):
//
// O1 (open). `Vbv::new(.., rate)` puts `rate` in force "since forever" and `cap()` at time 0 is
//    `rate * D`. Sound only if the mux is told `rate` no later than the first picture's time
//    (time 0 of the session's clock) and no lower rate before D: told[0].at <= 0,
//    told[0].rate >= rate.
// O2 (raise). `set_rate(at, r)` with r above the rate in force: the model counts r from `at`
//    (rhobar(x) = r for x >= at). The mux must be told r at an instant <= at: "raise the mux
//    first".
// O3 (lower). `set_rate(at, r)` with r below: rhobar keeps the old rate until at + D. The mux
//    must not be told r before at + D: "lower the encoder first and the mux D later".
// O4 (lower before the first picture). A rate set after opening and before the first picture
//    (at = 0, nothing queued, nothing promised): the standard has no reason to hold the old
//    rate, the model does (rhobar(x) = max(old, new) for 0 <= x < D, the "since forever" entry
//    counts). So either the mux is held at the opening rate until D (O3 with at = 0), or the
//    model must forget the opening rate. With a mux that is simply told the new rate, the
//    model's cap() at the first picture is too large by (old - new) * D and the first picture
//    (an I picture, the largest) can underflow the decoder (C.6). CONTRACT: see
//    `set_rate_before_first_picture` below, which states the model-side version.
//    SETTLED (phase 2, finding 1): the standard is right and the model forgets. The server
//    opens every session at its ceiling and tells the mux the statmux's grant; `Vbv::set_rate`
//    before the first picture replaces the opening rate, and the clause is an `ensures` of the
//    real function (`src/vbv.rs`, `Vbv::unstarted`).
// O5 (ceiling). Every rate given to `Vbv::new` / `set_rate` / `begin_picture(new_rate)` is
//    <= max_bitrate: otherwise cap() > max_bitrate * D = vbv_bits and a picture larger than B,
//    or a delivery above Rmax, is accepted (C.5 overflow, C.3.1).
// O6 (floor). Every rate set is >= the floor `RateControl::new` enforces at opening
//    (max(min_rate, first_min) for the first picture, min_rate later): otherwise "every later
//    picture can end as an all-skipped picture" no longer holds and a violation is forced.
// O7 (time). Picture times do not go backwards and no two pictures share a time
//    (C.9 to C.12: every interval is at least T): advance(t) requires t >= self.t, and
//    t > self.t once a picture has been added at self.t.
// O8 (rate changes "at a picture time"): set_rate(at, _) with at >= self.t, and at a time for
//    which no delivery has been accounted yet (at >= the time of the last advance).
//
// SETTLED in phase 2 (2026-12-02; the clauses are on the real functions in `src/vbv.rs`, which
// says under "Guarantee" what is proven):
// O7  A precondition no caller could be held to (rate control is not verified): `advance` is
//     total, and an earlier time is now. The encoder's picture times only grow
//     (`Session::dec_units`).
// O8  An error of this contract: `at >= t` here and `wf` (the entry in force began at or
//     before now) in the postcondition leave only `at == t`. `set_rate` takes no time. The
//     body's answer for an earlier time (the last entry's rate replaced at its later time)
//     was wrong by the "past is not rewritten" clause below; `g_truncate` is gone with it.
//     A second change at one time is the entry's; one that lowers the first is the one case
//     that takes back what the model counted (`Vbv::lowers_again`), and rate control makes
//     one change per picture.
// `vbv_delivered` / `vbv_rbar`: private to the model, with `a >= t` checked at their two
//     callers; nothing is delivered over `b <= a`. `wf` gained "the history reaches back D
//     from now", so `is_rhobar` holds from now on without a hypothesis.
// `vbv_cap`'s `r >= rate * D`, the idle-gap clause of `vbv_advance` and "after an idle gap of
//     D only the rate in force counts" are proven. Of `guarantee`: the steps (a picture that
//     fits; what fits goes on fitting through `advance` and `set_rate`) are proven, the
//     induction over a session's calls and the mux's assumptions are not.

// ======================================================================================
// 4. Contracts on vbv.rs
// ======================================================================================

pub type Ticks = u128;
pub type BitTicks = u128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateChange {
    pub t: Option<Ticks>,
    pub rate: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Vbv {
    pub unit: Ticks,
    pub per_second: Ticks,
    pub d: Ticks,
    pub queue: BitTicks,
    pub t: Ticks,
    pub changes: Vec<RateChange>,
}

pub open spec fn g_change(c: RateChange) -> GChange {
    GChange { t: match c.t { None => None, Some(t) => Some(t as int) }, rate: c.rate as int }
}

impl Vbv {
    pub open spec fn hist(&self) -> Seq<GChange> {
        self.changes@.map_values(|c: RateChange| g_change(c))
    }

    pub open spec fn view(&self) -> GVbv {
        GVbv {
            unit: self.unit as int,
            per_second: self.per_second as int,
            d: self.d as int,
            queue: self.queue as int,
            t: self.t as int,
            h: self.hist(),
        }
    }

    /// The type invariant every public operation keeps (the fields are public, so it is a
    /// `requires` / `ensures` pair, not a private invariant).
    pub open spec fn wf(&self) -> bool {
        &&& wf_history(self.hist())
        // the entry in force began at or before now: no rate change lies in the future beyond
        // the present picture
        &&& began_by(self.hist().last(), self.t as int)
    }

    /// The module's "Bounds" section: inside them nothing saturates.
    pub open spec fn in_bounds(&self) -> bool {
        &&& self.unit < 0x1_0000_0000_0000_0000_00  // 2^72
        &&& self.per_second < 0x2_0000_0000_0000_0000_00  // 2^73
        &&& self.d < 0x4_0000_0000_0000_0000  // 2^66
        &&& (self.t as int) + (self.d as int) < 0x8000_0000_0000_0000_0000_0000_0000_0000  // 2^127
        &&& forall|i: int| 0 <= i < self.changes@.len() ==> (#[trigger] self.changes@[i]).rate <= 0x100_0000_0000  // 2^40
    }
}

/// `Vbv::new`.
///
/// Session start (C.3: "the VBV buffer is initially empty"): nothing is queued, the clock is
/// at the first picture's time, and the whole delivery of the first D is available to the
/// first picture: `cap() == rate * D` exactly, PROVIDED the mux delivers at `rate` from time 0
/// (O1). The model does not know of any time before the session.
#[verifier::external_body]
pub fn vbv_new(fps_n: u32, fps_d: u32, upf: u8, max_bitrate: u64, vbv_bits: u64, rate: u64) -> (v: Vbv)
    requires
        // "at least 1 in every session that can be opened"
        fps_n >= 1, fps_d >= 1, 1 <= upf <= 2, max_bitrate >= 1,
        // O5: C.3.1 R(n) <= Rmax
        rate <= max_bitrate,
        // H.262 6.3.3: bit_rate is 30 bits of 400 bit/s, vbv_buffer_size 18 bits of 16384
        max_bitrate <= 0x100_0000_0000, vbv_bits <= 0x2_0000_0000,
    ensures
        v.wf(), v.in_bounds(),
        v.unit == fps_d as int * max_bitrate as int,
        v.per_second == fps_n as int * upf as int * max_bitrate as int,
        v.d == vbv_bits as int * fps_n as int * upf as int,
        // D = vbv_bits / max_bitrate seconds, exactly
        v.d as int * max_bitrate as int == vbv_bits as int * v.per_second as int,
        v.queue == 0, v.t == 0,
        v.changes@.len() == 1, v.changes@[0].t is None, v.changes@[0].rate == rate,
        // what the first picture may be: exactly rate * D bit-ticks = rate * vbv_bits /
        // max_bitrate bits; never more than the VBV buffer B (C.5)
        g_cap(v@) == rate as int * v.d as int,
        g_cap(v@) <= vbv_bits as int * v.per_second as int,
{
    unimplemented!()
}

/// `Vbv::ticks`: the time of a picture `units` display units after the first (C.9 to C.12
/// count in these).
#[verifier::external_body]
pub fn vbv_ticks(v: &Vbv, units: u64) -> (r: Ticks)
    ensures
        // exact inside the bounds, saturated outside: never wrapped
        units as int * v.unit as int <= u128::MAX ==> r == units as int * v.unit as int,
        units as int * v.unit as int > u128::MAX ==> r == u128::MAX,
{
    unimplemented!()
}

/// `Vbv::rate`: rho now, the last entry.
#[verifier::external_body]
pub fn vbv_rate(v: &Vbv) -> (r: u64)
    requires v.wf(),
    ensures r == v.changes@.last().rate, r as int == rho(v.hist(), v.t as int),
{
    unimplemented!()
}

/// `Vbv::set_rate`.
///
/// A rate change "at a picture time": `at >= self.t` (O8). Afterwards the rate in force from
/// `at` on is `rate`; nothing before `at` changes, in particular rhobar keeps the old rate for
/// D after a decrease (which the mux must then really deliver: O3) and takes the new one at
/// once after an increase (O2).
#[verifier::external_body]
pub fn vbv_set_rate(v: &mut Vbv, at: Ticks, rate: u64)
    requires
        old(v).wf(), old(v).in_bounds(),
        at >= old(v).t,  // O8
        rate <= 0x100_0000_0000,
    ensures
        final(v).wf(),
        final(v).unit == old(v).unit, final(v).per_second == old(v).per_second, final(v).d == old(v).d,
        final(v).queue == old(v).queue, final(v).t == old(v).t,
        // the rate from `at` on
        forall|s: int| s >= at ==> #[trigger] rho(final(v).hist(), s) == rate,
        // the past is not rewritten
        forall|s: int| s < at ==> #[trigger] rho(final(v).hist(), s) == rho(old(v).hist(), s),
        // the history in the documented form: truncated at `at`, plus at most one entry
        ({
            let kept = g_truncate(old(v).hist(), at as int);
            if kept.len() > 0 && kept.last().rate == rate { final(v).hist() == kept }
            else { final(v).hist() == kept.push(GChange { t: Some(at as int), rate: rate as int }) }
        }),
{
    unimplemented!()
}

/// The model-side statement of O4. A rate set before any picture exists (`queue == 0`, at the
/// session's first picture time, only the opening entry in the history) replaces the opening
/// rate: nothing was promised at the old rate, and a mux told the new rate delivers the new
/// rate. If the code instead keeps max(old, new) for the first D (which the general rule of
/// `vbv_set_rate` gives), the callers owe O3 at session start.
pub open spec fn set_rate_before_first_picture(pre: Vbv, post: Vbv, rate: u64) -> bool {
    (pre.t == 0 && pre.queue == 0 && pre.changes@.len() == 1 && pre.changes@[0].t is None)
        ==> g_cap(post@) == rate as int * post.d as int
}

/// `Vbv::rbar`: rhobar at `x`, "from the history known now".
#[verifier::external_body]
pub fn vbv_rbar(v: &Vbv, x: Ticks) -> (r: u64)
    requires v.wf(),
    ensures
        r as int == rbar_spec(v.hist(), v.d as int, x as int),
        // it IS the maximum of rho over [x - D, x] wherever the history reaches back that far
        began_by(v.hist()[0], x as int - v.d as int) ==> is_rhobar(v.hist(), v.d as int, x as int, r as int),
        // and never below the rate in force at x
        r as int >= rho(v.hist(), x as int),
{
    unimplemented!()
}

/// `Vbv::delivered`: the integral of rhobar over [a, b].
///
/// The documentation says that with `a > b` the result is rbar(mid) * (a - b). Annex C has no
/// negative interval; a delivery over one is 0 or an error, never positive. The contract
/// REQUIRES a <= b; every caller must supply it (it follows from O7).
#[verifier::external_body]
pub fn vbv_delivered(v: &Vbv, a: Ticks, b: Ticks) -> (r: BitTicks)
    requires v.wf(), a <= b,
    ensures
        delivered_spec(v.hist(), v.d as int, a as int, b as int) <= u128::MAX
            ==> r == delivered_spec(v.hist(), v.d as int, a as int, b as int),
        delivered_spec(v.hist(), v.d as int, a as int, b as int) > u128::MAX ==> r == u128::MAX,
{
    unimplemented!()
}

/// `Vbv::advance`: to the time of the next picture.
///
/// - time does not go back (O7);
/// - the queue drains by exactly what the mux is assumed to deliver, not below empty (the mux
///   has nothing else to send: the buffer does not go negative, and an idle gap gives no
///   credit: after a gap of any length the queue is 0, not "negative", and cap() is one D of
///   delivery, no more);
/// - dropping history does not change rhobar at any time from `t` on, nor the rate in force;
/// - after an idle gap of at least D since the last rate change, only the rate in force is
///   left to count: cap() == rate() * D.
#[verifier::external_body]
pub fn vbv_advance(v: &mut Vbv, t: Ticks) -> (q: BitTicks)
    requires
        old(v).wf(), old(v).in_bounds(),
        t >= old(v).t,  // O7
        (t as int) + (old(v).d as int) < 0x8000_0000_0000_0000_0000_0000_0000_0000,
    ensures
        final(v).wf(), final(v).in_bounds(),
        final(v).unit == old(v).unit, final(v).per_second == old(v).per_second, final(v).d == old(v).d,
        final(v).t == t,
        q == final(v).queue,
        q as int == g_drain(old(v)@, t as int),
        // a repeated call at the same time changes nothing (no time, no delivery)
        t == old(v).t ==> q == old(v).queue,
        // what is kept of the history
        final(v).changes@.last() == old(v).changes@.last(),
        forall|x: int| x >= t ==> #[trigger] rbar_spec(final(v).hist(), final(v).d as int, x)
            == rbar_spec(old(v).hist(), final(v).d as int, x),
        // an idle gap: all of the queue is gone after D at any rate that fits it
        (old(v).queue as int <= g_cap(old(v)@) && t as int >= old(v).t + old(v).d) ==> q == 0,
{
    unimplemented!()
}

/// `Vbv::cap`: what can be delivered in the next D, at the rates known now. A rate lowered
/// after this was computed does not take any of it back (rhobar holds the old rate for D), so
/// a picture accepted against it stays deliverable.
#[verifier::external_body]
pub fn vbv_cap(v: &Vbv) -> (r: BitTicks)
    requires v.wf(), v.in_bounds(),
    ensures
        r as int == g_cap(v@),
        // at least D of the rate in force, at most D of the largest rate in the history
        r as int >= v.changes@.last().rate as int * v.d as int,
{
    unimplemented!()
}

/// `Vbv::room`: `cap() - queue`, signed.
#[verifier::external_body]
pub fn vbv_room(v: &Vbv) -> (r: i128)
    requires v.wf(), v.in_bounds(), v.queue <= i128::MAX,
    ensures r as int == g_room(v@),
{
    unimplemented!()
}

/// `Vbv::add`: a coded picture of `bits` enters the queue, all at once, at the present time.
/// The model itself accepts any picture (it only counts); whether it fits is `g_fits` BEFORE
/// the call, equivalently `room() >= 0` AFTER it.
#[verifier::external_body]
pub fn vbv_add(v: &mut Vbv, bits: u64)
    requires old(v).wf(),
    ensures
        final(v).wf(),
        final(v).unit == old(v).unit, final(v).per_second == old(v).per_second, final(v).d == old(v).d,
        final(v).t == old(v).t, final(v).changes@ == old(v).changes@,
        old(v).queue as int + bits as int * final(v).per_second as int <= u128::MAX
            ==> final(v).queue as int == old(v).queue as int + bits as int * final(v).per_second as int,
        old(v).queue as int + bits as int * final(v).per_second as int > u128::MAX ==> final(v).queue == u128::MAX,
        // both directions of the fit
        g_fits(old(v)@, bits as int) <==> g_room(final(v)@) >= 0,
{
    unimplemented!()
}

/// The theorem the module documentation claims ("guarantee"), stated against Annex C. Given
/// pictures added at times e(n) with `g_fits` true at each add, a mux that (a) delivers at
/// least rhobar while data is queued, (b) never above max_bitrate, (c) never data that has not
/// been made: with t(n) = e(n) + D, C.5 and C.6 hold for every picture, B = vbv_bits.
/// Stated, not proved here (the mux is another crate): this is what the obligations O1 to O8
/// are for.
pub open spec fn guarantee(p: Seq<CPic>, arr: spec_fn(int) -> int, vbv_bits_ticks: int) -> bool {
    annex_c_conforms(p, arr, vbv_bits_ticks)
}

// ======================================================================================
// 5. Contracts on control.rs (the integer decisions)
// ======================================================================================
//
// Symbols used: `rc.vbv` the model; `ticks(u) = rc.vbv.ticks(u)`; `fits(bits)` =
// `g_fits(rc.vbv@, bits)` evaluated after the picture's `advance` and rate change and before
// its `add`. They are written as prose-level `ensures` because the bodies mix them with f64
// state; each line is one obligation to place on the real function in phase 2.
//
// RateControl::new(bitrate, max_bitrate, vbv_bits, nmb, mbh, clock)
//   N1  vbv_bits < 16384                                   <==> Err(NoBuffer)          (both ways)
//   N2  else, with rate = (bitrate == 0 ? max_bitrate : bitrate):
//       rate > max_bitrate || rate < max(min_rate(mbh, fps), first_min(nmb, mbh, max_bitrate, vbv_bits))
//                                                          <==> Err(RateOutOfRange{rate,min,max})
//       A rate inside [min, max] is NOT refused; one outside is.
//   N3  Ok(rc) ==> rc.vbv == Vbv::new(clock.fps_n, clock.fps_d, clock.upf, max_bitrate, vbv_bits, rate),
//       rc.cbr == (bitrate != 0), rc.nmb == nmb, stats all zero.
//   N4  Ok(rc) ==> the first picture on rung 36 fits: g_fits(rc.vbv@, first_picture_bits(nmb, mbh) + 64).
//   N5  (standards, see section 6) Ok ==> max_bitrate >= 1, clock.fps_n, fps_d >= 1, upf in {1, 2}.
//
// first_picture_bits(nmb, mbh) == 125 * nmb + 45 * mbh + 8 * 185          (exact, from its doc)
// first_min(nmb, mbh, max_bitrate, vbv_bits) == the least r with
//       r * vbv_bits >= (first_picture_bits(nmb, mbh) + 64) * max_bitrate  (exact integers:
//       at r the picture fits, at r - 1 it does not; a float ceil that is one low breaks N4)
// keep_for_rung(rung) == 64 for rung < 32; RUNG_KEEP[rung - 32] for 32..=36; 0 for 37.
//       Never panics for any u8 (rungs above 37 do not exist; 0 for them).
// coarser(code) == the least c in (code, 31] with QSCALE[c] >= 2 * QSCALE[code], else 31;
//       for code in 1..=31 the result is in code..=31 and > code unless code == 31.
// RateControl::keep() == keep_for_rung(cur.rung).
//
// begin_picture(dec_units, new_rate, pic_type, fixed_q)
//   B1  requires ticks(dec_units) >= vbv.t, and > vbv.t if a picture was added at vbv.t (O7).
//   B2  requires new_rate, when Some(r): r <= max_bitrate (O5), r >= min_rate (O6).
//   B3  requires 1 <= pic_type <= 3.
//   B4  ensures vbv == old.vbv after advance(ticks(dec_units)) and then, if Some(r),
//       set_rate(ticks(dec_units), r): the change is AT the picture's time, after the drain of
//       the interval before it (which ran at the old rates).
//   B5  ensures cur.e_before == approx(queue after the advance), cur.cap == approx(vbv.cap()),
//       cur.tries == 0, cur.rung == 0.
//   B6  new_rate == None ==> vbv.rate() unchanged. A rate given is never dropped: after the
//       call vbv.rate() == r.
//
// after_pass(ctx, rows, pic, rowq) -> Pass       (bits = the access unit this pass would make)
//   A1  Accept ==> the pass names no big row (H.262 8.2 / Table 8-6).
//   A2  Accept ==> the slices fit the output buffer (ctx.cap_bytes): "nothing is ever cut".
//   A3  Accept ==> fits(bits), OR the picture is at the end of the ladder: rung == RUNG_SKIP,
//       or !ctx.have_ref && rung == 36 (the first picture of a stream, "can be neither skipped
//       nor replaced"). Outside those two cases a picture that does not fit is never accepted.
//   A4  the other direction, fixed quantizer (!cbr): fits(bits) && fits output && no big row
//       ==> Accept. "A session with a fixed quantizer keeps it unless the picture does not fit."
//   A5  the other direction, rate control: fits(bits) && fits output && no big row &&
//       cur.tries >= 1 on entry ==> Accept ("once toward the target", never twice).
//   A6  Again{keep, ..} ==> keep == keep_for_rung(cur.rung); all_skipped <==> cur.rung ==
//       RUNG_SKIP; i_becomes_p ==> the picture was I, ctx.have_ref, and now ctx.pic_type == P,
//       !ctx.key; all_skipped ==> ctx.have_ref.
//   A7  progress: Again ==> cur.tries == old + 1 and cur.rung >= old rung; the number of passes
//       of one picture is bounded (the caller's "repeat until Accept" ends).
//   A8  the decision "does not fit" is made on exact integers or errs to the safe side: the
//       f64 `limit` never exceeds the exact room in bits (rounding once, 64 bits kept free).
//
// finish_picture(ctx, pic, au_bits, rowq) -> PicResult
//   F1  vbv after == vbv before with add(au_bits); time and history untouched.
//   F2  stats.violations == old + 1  <==>  !fits(au_bits) before the add
//                                    (<==> vbv.room() < 0 after it)           (both ways:
//       a picture that fits the buffer is not a violation; one that does not is).
//   F3  stats.room_min == min(old, approx(room after)); result.queue_bits / cap_bits /
//       room_bits are approx of the model after the add; result.rung == cur.rung,
//       result.tries == cur.tries.
//   F4  stats.skip_pics, rung_pics count exactly the pictures that ended on RUNG_SKIP / on a
//       rung >= 32.
//
// repeat_picture(dec_units, bits, position_type) == repeat_advance; repeat_add
//   R1  repeat_advance: B1 and the advance of B4; NO rate change (documented). Hence a pending
//       rate change is not lost either: vbv.rate() unchanged and whoever holds the pending
//       change still holds it (caller obligation; check in phase 2 that a change pending over
//       a run of repeated pictures is told to the mux consistently with O2 / O3 - the model
//       still counts the OLD rate during the run).
//   R2  repeat_add: F1 with `bits`; F2 exactly (a repeated picture that fits is not a
//       violation; one that does not fit IS one - it cannot be made smaller, so the callers
//       must be able to show it always fits: bits(repeat picture) <= min_rate / fps / 2 by the
//       definition of min_rate, and the queue before it must leave room; with O6 unmet this
//       fails).
//   R3  does not touch models, last_qs, cur.rung, cur.tries, last_rung (documented).
//
// An idle gap (no pictures for a while; the session's clock jumps): B4's advance drains the
// queue to 0 and gives no more than one D of cap. Pictures are not "owed" the gap.

// ======================================================================================
// 6. What the standards demand and this API cannot express
// ======================================================================================
//
// S1  C.3.1 / 6.3.9 vbv_delay: the delay coded in each picture header must equal the time the
//     picture start code waits in the VBV (or be 0xFFFF in ALL pictures, then C.3.2: the
//     buffer fills at Rmax and decoding starts when it is FULL - a different model from
//     "remove at e_n + D"). Nothing in this crate returns or checks vbv_delay; PicResult has
//     no such field. Whoever writes the picture header must derive it from D and the queue.
// S2  C.3.1 R(n) <= Rmax and C.5 upper bound (overflow): depends on the mux never delivering
//     above max_bitrate and never delivering picture n before e(n). The model only bounds
//     cap() by rate * D; `set_rate` takes any u64 (O5 is not checkable inside `Vbv`, which
//     does not store max_bitrate on its own).
// S3  C.5 "picture data" includes the sequence/GOP headers, user data and stuffing before and
//     after the picture. `add(bits)` / `au_bits` must be all of it, including any stuffing the
//     MUX or packetizer adds to the elementary stream later (PES headers are not VBV data but
//     are T-STD data: H.222.0 2.4.2.3 MBn/TBn).
// S4  C.9 to C.12: which interval follows which picture (repeat_first_field, field pictures,
//     B versus reference pictures). The API takes `dec_units` on trust; it cannot check that
//     the intervals are 1, 2 or 3 units as the coded flags say.
// S5  C.6 underflow when low_delay = 0 is absolute; the API has a `violations` counter, i.e.
//     it can emit a stream that breaks C.6 and only count it. C.7 (big pictures) is not
//     available because A/53 streams have low_delay = 0.
// S6  H.222.0 2.4.2.6: delay through the T-STD buffers <= 1 s: D = vbv_bits / max_bitrate
//     plus the mux's own latency must be <= 1 s. A/53 Part 4 6.1.5: vbv_delay <= 45000
//     (0.5 s), so D <= 0.5 s when vbv_delay is coded. `RateControl::new` documents no such
//     refusal (only vbv_bits >= 16384); a session with vbv_bits / max_bitrate > 0.5 s is not
//     expressible as an error.
// S7  A/53 Part 4 Table 6.1/6.2: vbv_buffer_size_value <= 488 (7 995 392 bits), bit_rate_value
//     <= 48500 (19.4 Mbit/s) or 97000; H.262 6.3.3: B = 16384 * vbv_buffer_size, so vbv_bits
//     must be a multiple of 16384 and what the sequence header codes must be >= the vbv_bits
//     the model uses; bit_rate is coded in units of 400 bit/s rounded UP, so the coded ceiling
//     is >= max_bitrate. Not expressible here: the header is written elsewhere.
// S8  End of sequence (C.3.1 "ambiguity at the end"): no API for closing a session.
// S9  A rate change takes effect "at a picture time" for the model; for the mux it takes
//     effect when the mux is told. The API has no way to say WHEN the mux was told (O1 to O4
//     live entirely in the callers).

} // verus!

fn main() {}
