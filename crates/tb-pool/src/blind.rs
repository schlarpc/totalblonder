//! Contracts for the accounting of the card's memory, written from the specification alone.
//!
//! Phase 1 of an experiment: these were written from SPEC §10.7, §12.1 and §13.4 and from the
//! doc comments, type definitions and `fn` signature lines of `tb-pool` and of the server's
//! `admit.rs` (`blind/extract_api.py`), without the function bodies, the existing Verus
//! specifications, the tests or the callers. Each predicate cites the sentence it transcribes.
//! They are written as a **ledger**: who holds what, that the holdings sum to the account,
//! that a promise is settled once by its holder; and both directions of every check and
//! choice.
//!
//! The predicates are over *views* (`BudgetV`, `EstimateV`, `PoolV`, `DecodersV`): ghost
//! records in `nat`/`int` with units as types. A real function is tied to its contract by
//! `ensures post_f(old(self).view(), args.., self.view(), r)`; the contract each real
//! signature gets is listed under "On the real signatures" in each section.
//!
//! "VAGUE n" marks a place where SPEC does not decide; the list is at the end.

#![allow(
    missing_docs,
    reason = "a contract file: each item cites the sentence it transcribes"
)]

use vstd::prelude::*;

verus! {

// ------------------------------------------------------------------------------------------
// A. Units
// ------------------------------------------------------------------------------------------
//
// The real API passes bytes, 27 MHz ticks, counts, kind keys and input indices as bare `u64`,
// `u32` and `usize` (`Decoders::start(in_use_not_ours, free, n, region, now)`: four `u64` and
// a `usize` in a row). The contracts take them as distinct types, so a contract that puts a
// time where bytes belong does not type-check.

/// Bytes of the card's memory.
pub struct Bytes(pub nat);

/// Time, 27 MHz ticks.
pub struct Ticks(pub nat);

/// An input's kind key (`admit::kind_key`); `Kind::unknown()` is `admit::UNKNOWN`.
pub struct Kind(pub nat);

/// A session of the encoder.
pub struct Sess(pub nat);

/// A kind of session (the sessions that may share a batch).
pub struct Fmt(pub nat);

pub open spec fn sub0(a: nat, b: nat) -> nat {
    if a >= b { (a - b) as nat } else { 0 }
}

pub open spec fn max(a: nat, b: nat) -> nat {
    if a >= b { a } else { b }
}

pub open spec fn min(a: nat, b: nat) -> nat {
    if a <= b { a } else { b }
}

// ------------------------------------------------------------------------------------------
// B. The budget (`budget::Budget`)
// ------------------------------------------------------------------------------------------

pub struct BudgetV {
    /// "the floor (512 MiB: what stays free for the driver)".
    pub floor: Bytes,
    /// "everything promised to decoders that are still starting".
    pub promised: Bytes,
}

/// §13.4 Decoders: "An input's decoder is let onto the card (`Budget::grant`) when the free
/// memory read holds its estimate and margin, its picture region if it gets one, everything
/// promised to decoders that are still starting, and the floor". Objective 7: "the budget
/// grants only what the free memory read holds beside every promise and the floor".
///
/// In `nat`: a sum that does not fit in 64 bits is larger than any `free`, so it is refused.
pub open spec fn holds(b: BudgetV, free: Bytes, want: Bytes) -> bool {
    free.0 >= want.0 + b.promised.0 + b.floor.0
}

/// `Budget::grant`, both directions: granted **exactly** when `holds` ("when", and objective
/// 7's "only"); "With `promise`, the bytes are a decoder's, taken later: they are added to
/// what is promised"; without, the promises stay; "a refusal changes nothing"; the floor
/// never changes.
pub open spec fn post_grant(
    pre: BudgetV,
    free: Bytes,
    want: Bytes,
    promise: bool,
    post: BudgetV,
    r: bool,
) -> bool {
    &&& r == holds(pre, free, want)
    &&& post.floor == pre.floor
    &&& post.promised.0 == if r && promise { pre.promised.0 + want.0 } else { pre.promised.0 }
}

/// Ledger: only a holder settles, and only what it holds. `Budget::settle(bytes)` "ends a
/// promise": the bytes are a promise that was made and is not settled, so they are at most
/// what is promised. (Both directions: a `settle` of more is a holder settling what it does
/// not hold; saturating at zero would hide it.)
pub open spec fn pre_settle(pre: BudgetV, bytes: Bytes) -> bool {
    bytes.0 <= pre.promised.0
}

pub open spec fn post_settle(pre: BudgetV, bytes: Bytes, post: BudgetV) -> bool {
    &&& post.floor == pre.floor
    &&& post.promised.0 + bytes.0 == pre.promised.0
}

pub open spec fn post_budget_new(floor: Bytes, r: BudgetV) -> bool {
    r.floor == floor && r.promised.0 == 0
}

// On the real signatures:
//   Budget::new(floor) -> r            ensures post_budget_new(Bytes(floor), r.view())
//   Budget::grant(&mut self, free, want, promise) -> r
//                                      ensures post_grant(old.view(), .., self.view(), r)
//   Budget::settle(&mut self, bytes)   requires pre_settle(old.view(), bytes)
//                                      ensures post_settle(old.view(), bytes, self.view())

// ------------------------------------------------------------------------------------------
// C. The estimate (`budget::Estimate`)
// ------------------------------------------------------------------------------------------

pub struct EstimateV {
    /// "the prior, then the most ever measured".
    pub bytes: Bytes,
    /// "the most a measurement ever exceeded the estimate made before it".
    pub surprise: Bytes,
    /// Measurements taken.
    pub seen: nat,
}

pub open spec fn post_estimate_new(prior: Bytes, r: EstimateV) -> bool {
    r.bytes == prior && r.surprise.0 == 0 && r.seen == 0
}

/// §13.4: "A kind ... has an **estimate**: the first measurement, then the most ever
/// measured; and a **margin**: the most a measurement ever exceeded the estimate made before
/// it. Before any measurement the estimate is the prior". Exactly, not "at least": "Nothing
/// in it is a guess after the first measurement" (budget.rs).
///
/// Changed 2026-12-02 with SPEC (VAGUE 3 settled: "ever" is "in this run"; what the last
/// run kept is a prior, with the margin it was kept with). The first measurement takes the
/// place of the prior's margin as it takes the place of its estimate: as written first
/// (`max(e.surprise, ..)` for the first too) a margin once kept never fell, in any run. For
/// a prior with no margin, which is all this file's `estimate_of` starts from, the two are
/// the same.
pub open spec fn observe(e: EstimateV, m: Bytes) -> EstimateV {
    EstimateV {
        bytes: Bytes(if e.seen == 0 { m.0 } else { max(e.bytes.0, m.0) }),
        surprise: Bytes(
            if e.seen == 0 { sub0(m.0, e.bytes.0) } else { max(e.surprise.0, sub0(m.0, e.bytes.0)) },
        ),
        seen: e.seen + 1,
    }
}

/// The estimate after a trace of measurements, from a prior.
pub open spec fn estimate_of(prior: Bytes, ms: Seq<Bytes>) -> EstimateV
    decreases ms.len(),
{
    if ms.len() == 0 {
        EstimateV { bytes: prior, surprise: Bytes(0), seen: 0 }
    } else {
        observe(estimate_of(prior, ms.drop_last()), ms.last())
    }
}

/// The most of a non-empty trace.
pub open spec fn most(ms: Seq<Bytes>) -> nat
    decreases ms.len(),
{
    if ms.len() == 0 { 0 } else { max(most(ms.drop_last()), ms.last().0) }
}

/// The trace statement, proven here of the transcription: after `n ≥ 1` measurements the
/// estimate is the most measured (the prior is gone); the margin covers every measurement
/// against the estimate it met; the estimate and margin together cover every measurement.
pub proof fn lemma_estimate_trace(prior: Bytes, ms: Seq<Bytes>)
    ensures
        estimate_of(prior, ms).seen == ms.len(),
        ms.len() >= 1 ==> estimate_of(prior, ms).bytes.0 == most(ms),
        forall|i: int|
            #![trigger ms[i]]
            0 <= i < ms.len() ==> ms[i].0 <= estimate_of(prior, ms).bytes.0 + estimate_of(
                prior,
                ms,
            ).surprise.0,
        forall|i: int|
            #![trigger ms[i]]
            1 <= i < ms.len() ==> ms[i].0 <= estimate_of(prior, ms).bytes.0,
    decreases ms.len(),
{
    if ms.len() > 0 {
        let h = ms.drop_last();
        lemma_estimate_trace(prior, h);
        assert forall|i: int| #![trigger ms[i]] 0 <= i < ms.len() implies ms[i].0 <= estimate_of(prior, ms).bytes.0
            + estimate_of(prior, ms).surprise.0 by {
            if i < h.len() {
                assert(h[i] == ms[i]);
            }
        }
        assert forall|i: int| #![trigger ms[i]] 1 <= i < ms.len() implies ms[i].0 <= estimate_of(
            prior,
            ms,
        ).bytes.0 by {
            if i < h.len() {
                assert(h[i] == ms[i]);
            }
        }
    }
}

/// `Estimate::observe(measured)`: exactly `observe`, as long as the count fits.
pub open spec fn post_observe(pre: EstimateV, m: Bytes, post: EstimateV) -> bool {
    &&& post.bytes == observe(pre, m).bytes
    &&& post.surprise == observe(pre, m).surprise
    &&& (post.seen == pre.seen + 1 || (post.seen == pre.seen && pre.seen >= 0xffff_ffff_ffff_ffff))
    &&& post.seen >= 1
}

/// `Estimate::promise`: "What to promise a decoder of the kind: the estimate and the margin.
/// `None`: it does not fit in 64 bits." Both directions.
pub open spec fn post_promise(e: EstimateV, r: Option<Bytes>) -> bool {
    match r {
        Some(p) => p.0 == e.bytes.0 + e.surprise.0,
        None => e.bytes.0 + e.surprise.0 > 0xffff_ffff_ffff_ffff,
    }
}

// On the real signatures:
//   Estimate::new(prior) -> r     ensures post_estimate_new(..)
//   Estimate::observe(&mut self, measured)
//                                 ensures post_observe(old.view(), measured, self.view())
//   Estimate::promise(&self) -> r ensures post_promise(self.view(), r)

// ------------------------------------------------------------------------------------------
// D. Who gives (`select::sound`)
// ------------------------------------------------------------------------------------------

pub struct CandV {
    /// "Its importance: a lower one gives first."
    pub prio: int,
    /// "The most it can give by one step (0: nothing)."
    pub most: nat,
}

pub struct PickV {
    pub cand: int,
    pub gain: nat,
}

/// What the picks give, together.
pub open spec fn gains(k: Seq<PickV>) -> nat
    decreases k.len(),
{
    if k.len() == 0 { 0 } else { gains(k.drop_last()) + k.last().gain }
}

/// What candidates of importance below `p` can give, each its most.
pub open spec fn most_below(c: Seq<CandV>, p: int) -> nat
    decreases c.len(),
{
    if c.len() == 0 {
        0
    } else {
        most_below(c.drop_last(), p) + if c.last().prio < p { c.last().most } else { 0 }
    }
}

/// What candidate `i` gives in selection `k` (0 when not picked; picks are distinct).
pub open spec fn gain_of(k: Seq<PickV>, i: int) -> nat
    decreases k.len(),
{
    if k.len() == 0 {
        0
    } else {
        gain_of(k.drop_last(), i) + if k.last().cand == i { k.last().gain } else { 0 }
    }
}

/// Objective 6: "picks each at most once and for a real step".
pub open spec fn real_steps(c: Seq<CandV>, k: Seq<PickV>) -> bool {
    &&& forall|j: int|
        0 <= j < k.len() ==> 0 <= #[trigger] k[j].cand < c.len() && 0 < k[j].gain
            <= c[k[j].cand].most
    &&& forall|a: int, b: int| 0 <= a < b < k.len() ==> #[trigger] k[a].cand != #[trigger] k[b].cand
}

/// Objective 6: "picks nobody while the less important together could have covered the
/// need"; §13.4 "no input while less important ones together could have covered the need".
pub open spec fn strict_could(c: Seq<CandV>, need: nat, k: Seq<PickV>) -> bool {
    forall|j: int| 0 <= j < k.len() ==> most_below(c, c[#[trigger] k[j].cand].prio) < need
}

/// §12.1, "exactly": "priorities are strict (a program steps only when every program of a
/// lower `priority` **is on the rung of its ladder that sheds the most work**, and that was
/// not enough)". Stronger than `strict_could`: the less important are not only unable to
/// cover the need, each of them gives its most in this selection. §13.4 for memory: "the
/// least important first".
pub open spec fn strict_is(c: Seq<CandV>, need: nat, k: Seq<PickV>) -> bool {
    &&& strict_could(c, need, k)
    &&& forall|j: int, i: int|
        0 <= j < k.len() && 0 <= i < c.len() && c[i].prio < c[#[trigger] k[j].cand].prio
            ==> #[trigger] gain_of(k, i) == c[i].most
}

/// Objective 6: "covers the need or takes everything".
pub open spec fn covers(c: Seq<CandV>, need: nat, k: Seq<PickV>) -> bool {
    gains(k) >= need || forall|i: int| 0 <= i < c.len() ==> #[trigger] gain_of(k, i) == c[i].most
}

/// "Only as many as needed". §12.1's test of the governor: "no step of the set can be taken
/// back"; §13.4: decoders are taken off the card "for the bytes an extent needs". No pick
/// can be left out with the need still covered; and with nothing needed nobody gives.
pub open spec fn minimal(need: nat, k: Seq<PickV>) -> bool {
    forall|j: int| 0 <= j < k.len() ==> gains(k) - (#[trigger] k[j]).gain < need
}

/// The rule as `select.rs` worded it when this was written (its four bullets). Since
/// 2026-12-02 `select::ok` has `strict_is` (the finding
/// `a_selection_that_spares_the_less_important_is_not_sound`); `minimal` it has not: the
/// overload governor's choice is minimal by its search and its tests, and the decoders
/// leave one after another in the order of importance until the need is covered, so the
/// last one taken is always needed (`ledger`).
pub open spec fn ok_api(c: Seq<CandV>, need: nat, k: Seq<PickV>) -> bool {
    real_steps(c, k) && strict_could(c, need, k) && covers(c, need, k)
}

/// The rule as SPEC words it.
pub open spec fn ok_spec(c: Seq<CandV>, need: nat, k: Seq<PickV>) -> bool {
    real_steps(c, k) && strict_is(c, need, k) && covers(c, need, k) && minimal(need, k)
}

/// The sums `sound` forms: "`false` also when a sum does not fit in 64 bits".
pub open spec fn sums_fit(c: Seq<CandV>, k: Seq<PickV>) -> bool {
    gains(k) <= 0xffff_ffff_ffff_ffff && most_below(c, 0x8000_0000) <= 0xffff_ffff_ffff_ffff
}

/// `select::sound`, both directions: what it passes keeps the rule, and what keeps the rule
/// it passes (a check that refuses sound selections stops every decision; §12.1: "until
/// 2026-12-02 one passing program stopped every decision").
pub open spec fn post_sound(c: Seq<CandV>, need: nat, k: Seq<PickV>, r: bool) -> bool {
    &&& r ==> ok_api(c, need, k)
    &&& ok_api(c, need, k) && sums_fit(c, k) ==> r
}

// On the real signatures:
//   select::sound(c, need, k) -> r   ensures post_sound(view(c), need, view(k), r)
//   Stronger, to try: r ==> ok_spec (expected to fail: the doc words the weaker rule).
//   The choosers (`overload::choose`, `Decoders::evict`): ensures ok_spec of what they return.

// ------------------------------------------------------------------------------------------
// E. Extents (`extents::Pool`)
// ------------------------------------------------------------------------------------------

pub struct SlotV {
    /// "The session in it, or NONE: free."
    pub sess: Option<Sess>,
    /// "The session is arriving".
    pub arriving: bool,
}

pub struct ExtentV {
    pub mapped: bool,
    pub kind: Option<Fmt>,
    pub slots: Seq<SlotV>,
}

pub struct PlaceV {
    pub ext: int,
    pub slot: int,
}

pub struct MovingV {
    pub from: PlaceV,
    pub to: PlaceV,
    pub sess: Sess,
    pub copied: bool,
}

pub struct PoolV {
    pub ext: Seq<ExtentV>,
    pub moving: Option<MovingV>,
    pub mem: Map<(int, int), int>,
}

pub open spec fn valid(p: PoolV, at: PlaceV) -> bool {
    0 <= at.ext < p.ext.len() && 0 <= at.slot < p.ext[at.ext].slots.len()
}

pub open spec fn slot(p: PoolV, at: PlaceV) -> SlotV {
    p.ext[at.ext].slots[at.slot]
}

/// A session is *held* in a slot: it is in it and not arriving.
pub open spec fn held(p: PoolV, at: PlaceV, s: Sess) -> bool {
    valid(p, at) && slot(p, at).sess == Some(s) && !slot(p, at).arriving
}

pub open spec fn free_slot(s: SlotV) -> bool {
    s.sess.is_none()
}

/// "An extent whose last session has closed holds nothing". An arriving slot is somebody's
/// ("the destination is nobody else's", objective 2): an extent with one does not hold
/// nothing.
pub open spec fn holds_nothing(e: ExtentV) -> bool {
    forall|s: int| 0 <= s < e.slots.len() ==> free_slot(#[trigger] e.slots[s])
}

pub open spec fn has_free(e: ExtentV) -> bool {
    exists|s: int| 0 <= s < e.slots.len() && free_slot(#[trigger] e.slots[s])
}

pub open spec fn used(e: ExtentV) -> nat {
    e.slots.filter(|s: SlotV| !free_slot(s)).len()
}

pub open spec fn placed(p: PoolV, s: Sess) -> bool {
    exists|at: PlaceV| valid(p, at) && #[trigger] slot(p, at).sess == Some(s)
}

/// The quantum of a kind, if an extent of it exists (all extents of a kind have it).
pub open spec fn quantum(p: PoolV, kind: Fmt) -> Option<nat> {
    if exists|e: int| 0 <= e < p.ext.len() && #[trigger] p.ext[e].kind == Some(kind) {
        let e = choose|e: int| 0 <= e < p.ext.len() && #[trigger] p.ext[e].kind == Some(kind);
        Some(p.ext[e].slots.len())
    } else {
        None
    }
}

/// The ledger of the extents (objective 1: "a session is held in one slot, a slot holds one
/// session"; extents.rs "One place"; the type's doc comments).
pub open spec fn pool_wf(p: PoolV) -> bool {
    // an extent that is not mapped is formatted for nothing; one without a kind has no slots
    &&& forall|e: int|
        0 <= e < p.ext.len() ==> {
            &&& !(#[trigger] p.ext[e]).mapped ==> p.ext[e].kind.is_none()
            &&& p.ext[e].kind.is_none() <==> p.ext[e].slots.len() == 0
        }
    // "A mapped extent is formatted for one kind (... `q` equal slots, `q` the kind's quantum)"
    &&& forall|a: int, b: int|
        0 <= a < p.ext.len() && 0 <= b < p.ext.len() && (#[trigger] p.ext[a]).kind == (
        #[trigger] p.ext[b]).kind ==> p.ext[a].slots.len() == p.ext[b].slots.len()
    // "A session is held in one slot at most"
    &&& forall|a: PlaceV, b: PlaceV, s: Sess| held(p, a, s) && held(p, b, s) ==> a == b
    // "and besides that in at most the one arriving slot of the move in flight"
    &&& forall|at: PlaceV|
        valid(p, at) && (#[trigger] slot(p, at)).arriving ==> p.moving.is_some()
            && p.moving.unwrap().to == at && slot(p, at).sess == Some(p.moving.unwrap().sess)
    &&& p.moving.is_some() ==> {
        let m = p.moving.unwrap();
        &&& held(p, m.from, m.sess)
        &&& valid(p, m.to) && slot(p, m.to).sess == Some(m.sess) && slot(p, m.to).arriving
        &&& m.from.ext != m.to.ext
        &&& p.ext[m.from.ext].kind == p.ext[m.to.ext].kind
        // "commit ... only if it contains what the source contains"
        &&& m.copied ==> p.mem[(m.to.ext, m.to.slot)] == p.mem[(m.from.ext, m.from.slot)]
    }
}

/// Every slot that held a session before holds it after, with the same contents, but those
/// at `but` (extents.rs: "leaves every occupied slot as it was"). The number of extents and
/// which are mapped is the caller's to say.
pub open spec fn kept(pre: PoolV, post: PoolV, but: Set<PlaceV>) -> bool {
    &&& post.ext.len() == pre.ext.len()
    &&& forall|at: PlaceV, s: Sess|
        #![trigger held(pre, at, s)]
        held(pre, at, s) && !but.contains(at) ==> held(post, at, s) && post.mem[(at.ext, at.slot)]
            == pre.mem[(at.ext, at.slot)]
    // and nobody appears anywhere else
    &&& forall|at: PlaceV|
        #![trigger valid(post, at)]
        valid(post, at) && !free_slot(slot(post, at)) && !but.contains(at) ==> valid(pre, at)
            && slot(pre, at) == slot(post, at)
}

/// Objective 3: "`take` is refused only when no extent of the kind has a free slot and no
/// mapped extent holds nothing".
pub open spec fn has_room(p: PoolV, kind: Fmt) -> bool {
    ||| exists|e: int|
        0 <= e < p.ext.len() && (#[trigger] p.ext[e]).mapped && p.ext[e].kind == Some(kind)
            && has_free(p.ext[e])
    ||| exists|e: int| 0 <= e < p.ext.len() && (#[trigger] p.ext[e]).mapped && holds_nothing(p.ext[e])
}

/// A mapped extent of the kind with a free slot.
pub open spec fn of_kind(p: PoolV, kind: Fmt, e: int) -> bool {
    0 <= e < p.ext.len() && p.ext[e].mapped && p.ext[e].kind == Some(kind) && has_free(p.ext[e])
}

/// A mapped extent that holds nothing.
pub open spec fn spare(p: PoolV, e: int) -> bool {
    0 <= e < p.ext.len() && p.ext[e].mapped && holds_nothing(p.ext[e])
}

pub open spec fn post_pool_new(cap: nat, r: PoolV) -> bool {
    &&& pool_wf(r)
    &&& r.ext.len() == cap
    &&& r.moving.is_none()
    &&& forall|e: int| 0 <= e < cap ==> !(#[trigger] r.ext[e]).mapped
}

/// `map(i)`: "`false`: no such extent, or it was mapped." Both directions.
pub open spec fn post_map(pre: PoolV, i: int, post: PoolV, r: bool) -> bool {
    &&& pool_wf(post)
    &&& r == (0 <= i < pre.ext.len() && !pre.ext[i].mapped)
    &&& !r ==> post == pre
    &&& r ==> post.ext[i].mapped && holds_nothing(post.ext[i]) && kept(pre, post, Set::empty())
        && post.moving == pre.moving && forall|e: int|
        0 <= e < pre.ext.len() && e != i ==> #[trigger] post.ext[e] == pre.ext[e]
}

/// `unmap(i)`: "only an extent that holds nothing"; "`false`: it holds a session, or is not
/// mapped; nothing changes." Both directions; an arriving slot is held.
pub open spec fn post_unmap(pre: PoolV, i: int, post: PoolV, r: bool) -> bool {
    &&& pool_wf(post)
    &&& r == (0 <= i < pre.ext.len() && pre.ext[i].mapped && holds_nothing(pre.ext[i]))
    &&& !r ==> post == pre
    &&& r ==> !post.ext[i].mapped && kept(pre, post, Set::empty()) && post.moving == pre.moving
        && forall|e: int| 0 <= e < pre.ext.len() && e != i ==> #[trigger] post.ext[e] == pre.ext[e]
}

pub open spec fn post_is_spare(p: PoolV, i: int, r: bool) -> bool {
    r == (0 <= i < p.ext.len() && p.ext[i].mapped && holds_nothing(p.ext[i]))
}

pub open spec fn post_has(p: PoolV, s: Sess, r: bool) -> bool {
    r == placed(p, s)
}

/// `can_take(kind)`: "says beforehand exactly what `take` will do" (objective 3; objective
/// 7: "admission asks `can_take`"). The signature takes no session, no quantum and says
/// nothing of a move in flight, so this is all it can say.
pub open spec fn post_can_take(p: PoolV, kind: Fmt, r: bool) -> bool {
    r == has_room(p, kind)
}

/// `take(kind, q, sess)`.
///
/// Granted exactly when there is room, for a session that is not placed and a quantum
/// (objective 3 with extents.rs: "granted exactly when the arguments are sound, no move is in
/// flight, the session is not placed and there is room"). SPEC's objective 3 does not have
/// "no move is in flight": see `pre_take_spec` below.
///
/// The choice: "the first free slot of an extent of the kind, else the first mapped extent
/// that holds nothing becomes an extent of the kind (with the kind's quantum, which is `q`
/// when no extent of the kind exists)". Minimality: no extent is formatted while the kind
/// has a free slot.
///
/// Objective 5: "A `take` for the new session of a switch changes no occupied slot".
pub open spec fn post_take(
    pre: PoolV,
    kind: Fmt,
    q: nat,
    s: Sess,
    post: PoolV,
    r: Option<PlaceV>,
) -> bool {
    &&& pool_wf(post)
    &&& r.is_some() == (q > 0 && pre.moving.is_none() && !placed(pre, s) && has_room(pre, kind)
        && (quantum(pre, kind).is_some() ==> quantum(pre, kind) == Some(q)))
    &&& r.is_none() ==> post == pre
    &&& r.is_some() ==> {
        let at = r.unwrap();
        &&& held(post, at, s)
        &&& kept(pre, post, set![at])
        &&& post.moving.is_none()
        &&& forall|e: int|
            0 <= e < pre.ext.len() ==> (#[trigger] post.ext[e]).mapped == pre.ext[e].mapped
        &&& forall|e: int| 0 <= e < pre.ext.len() && e != at.ext ==> #[trigger] post.ext[e] == pre.ext[e]
        &&& post.ext[at.ext].kind == Some(kind)
        &&& if exists|e: int| #[trigger] of_kind(pre, kind, e) {
            // the first free slot of the first extent of the kind that has one
            &&& of_kind(pre, kind, at.ext)
            &&& forall|e: int| #[trigger] of_kind(pre, kind, e) ==> at.ext <= e
            &&& free_slot(pre.ext[at.ext].slots[at.slot])
            &&& forall|j: int| 0 <= j < at.slot ==> !free_slot(#[trigger] pre.ext[at.ext].slots[j])
            &&& post.ext[at.ext].slots.len() == pre.ext[at.ext].slots.len()
        } else {
            // the first mapped extent that holds nothing, with the kind's quantum
            &&& spare(pre, at.ext)
            &&& forall|e: int| #[trigger] spare(pre, e) ==> at.ext <= e
            &&& post.ext[at.ext].slots.len() == q
            &&& at.slot == 0
        }
    }
}

/// What SPEC's objective 3 needs of the callers, since `take` (by its doc comment) refuses
/// with a move in flight: nobody asks for a slot while a move is in flight. Objective 5 has
/// the encoder end "every move it begins within the tick: by construction (one function)".
pub open spec fn pre_take_spec(pre: PoolV) -> bool {
    pre.moving.is_none()
}

/// `give(p, sess)`: "`false`: it does not hold that slot, or the slot is the source of the
/// move in flight (abort the move first); nothing changes." "only that slot changes, and it
/// is free afterwards." Objective 5: "giving it back changes only it".
pub open spec fn post_give(pre: PoolV, at: PlaceV, s: Sess, post: PoolV, r: bool) -> bool {
    &&& pool_wf(post)
    &&& r == (held(pre, at, s) && !(pre.moving.is_some() && pre.moving.unwrap().from == at))
    &&& !r ==> post == pre
    &&& r ==> {
        &&& free_slot(slot(post, at))
        &&& kept(pre, post, set![at])
        &&& post.moving == pre.moving
        &&& forall|e: int|
            0 <= e < pre.ext.len() ==> (#[trigger] post.ext[e]).mapped == pre.ext[e].mapped
        &&& forall|e: int| 0 <= e < pre.ext.len() && e != at.ext ==> #[trigger] post.ext[e] == pre.ext[e]
    }
}

/// Is extent `e` an occupied extent of `kind`.
pub open spec fn occupied(p: PoolV, kind: Fmt, e: int) -> bool {
    0 <= e < p.ext.len() && p.ext[e].mapped && p.ext[e].kind == Some(kind) && used(p.ext[e]) > 0
}

/// "the free slots of the kind's occupied extents", summed over extents below `n`.
pub open spec fn slack_to(p: PoolV, kind: Fmt, n: int) -> nat
    decreases n,
{
    if n <= 0 {
        0
    } else {
        slack_to(p, kind, n - 1) + if occupied(p, kind, n - 1) {
            (p.ext[n - 1].slots.len() - used(p.ext[n - 1])) as nat
        } else {
            0
        }
    }
}

pub open spec fn slack(p: PoolV, kind: Fmt) -> nat {
    slack_to(p, kind, p.ext.len() as int)
}

pub enum MovePlanV {
    Busy,
    Tidy,
    Move(PlaceV, PlaceV),
}

/// A pair `begin_move` accepts: "the session held at `from` to the free slot `to` of another
/// extent of the same kind"; "`false`: not such a pair, or a move is in flight".
pub open spec fn movable(p: PoolV, from: PlaceV, to: PlaceV) -> bool {
    &&& p.moving.is_none()
    &&& valid(p, from) && !free_slot(slot(p, from)) && !slot(p, from).arriving
    &&& valid(p, to) && free_slot(slot(p, to))
    &&& from.ext != to.ext
    &&& p.ext[from.ext].mapped && p.ext[to.ext].mapped
    &&& p.ext[from.ext].kind == p.ext[to.ext].kind
}

/// `plan_move(kind)`, both directions.
///
/// Objective 4: "When `plan_move` has nothing to move for a kind, the free slots of its
/// occupied extents are fewer than its quantum ... Otherwise it gives a move that is
/// accepted". Moves: "when a kind's free slots in its occupied extents add up to an extent,
/// sessions are moved out of its emptiest extent ... until that extent holds nothing".
///
/// The other direction is minimality: a move is given **only** when the free slots add up to
/// an extent ("A move is never worth a picture"; a move with nothing to gain copies a
/// session for no extent).
pub open spec fn post_plan_move(p: PoolV, kind: Fmt, r: MovePlanV) -> bool {
    let q = quantum(p, kind);
    &&& (r is Busy) == p.moving.is_some()
    &&& (r is Tidy) ==> q.is_none() || slack(p, kind) < q.unwrap()
    &&& match r {
        MovePlanV::Move(from, to) => {
            &&& q.is_some() && slack(p, kind) >= q.unwrap()
            &&& movable(p, from, to)
            &&& occupied(p, kind, from.ext)
            &&& occupied(p, kind, to.ext)
            // "its emptiest extent": the fewest sessions among the kind's occupied extents
            &&& forall|e: int|
                occupied(p, kind, e) ==> used(p.ext[from.ext]) <= used(#[trigger] p.ext[e])
        },
        _ => true,
    }
}

/// `begin_move(from, to)`: "`false`: not such a pair, or a move is in flight; nothing
/// changes." "only `to` changes; the session stays held at `from`."
pub open spec fn post_begin_move(pre: PoolV, from: PlaceV, to: PlaceV, post: PoolV, r: bool) -> bool {
    &&& pool_wf(post)
    &&& r == movable(pre, from, to)
    &&& !r ==> post == pre
    &&& r ==> {
        let s = slot(pre, from).sess.unwrap();
        &&& post.moving == Some(MovingV { from, to, sess: s, copied: false })
        &&& kept(pre, post, set![to])
        &&& post.mem == pre.mem
    }
}

/// `note_copied()`: "The device has copied the source slot's contents to the destination.
/// `false`: no move in flight."
pub open spec fn post_note_copied(pre: PoolV, post: PoolV, r: bool) -> bool {
    &&& pool_wf(post)
    &&& r == pre.moving.is_some()
    &&& !r ==> post == pre
    &&& r ==> {
        let m = pre.moving.unwrap();
        &&& post.ext == pre.ext
        &&& post.moving == Some(MovingV { copied: true, ..m })
        &&& post.mem == pre.mem.insert((m.to.ext, m.to.slot), pre.mem[(m.from.ext, m.from.slot)])
    }
}

/// (`Pool::wrote` was deleted 2026-12-02: nothing called it, in the server or in a test.
/// The contract stays as what the step would have to keep if the encoder ever let a tick
/// code between a move's copy and its commit.)
///
/// `wrote(p, c)`: "The contents of the slot at `p` changed to `c` ... A copy of it made for
/// the move in flight is stale". Both ends of the move: a write of the destination makes the
/// copy as stale as a write of the source does (objective 2: "`commit` makes the destination
/// the session's slot only if it contains what the source contains").
pub open spec fn post_wrote(pre: PoolV, at: PlaceV, c: int, post: PoolV) -> bool {
    &&& pool_wf(post)
    &&& post.ext == pre.ext
    &&& post.mem == pre.mem.insert((at.ext, at.slot), c)
    &&& match pre.moving {
        Some(m) => post.moving == Some(
            MovingV { copied: m.copied && at != m.from && at != m.to, ..m },
        ),
        None => post.moving.is_none(),
    }
}

/// `commit()`: "`None`: no move in flight, or its copy is missing or stale; nothing
/// changes." Objective 5: "`commit` succeeds after a copy". "the destination contains what
/// the source contained; only the two slots change."
pub open spec fn post_commit(pre: PoolV, post: PoolV, r: Option<MovingV>) -> bool {
    &&& pool_wf(post)
    &&& r.is_some() == (pre.moving.is_some() && pre.moving.unwrap().copied)
    &&& r.is_none() ==> post == pre
    &&& r.is_some() ==> {
        let m = pre.moving.unwrap();
        &&& r == Some(m)
        &&& post.moving.is_none()
        &&& held(post, m.to, m.sess)
        &&& free_slot(slot(post, m.from))
        &&& post.mem[(m.to.ext, m.to.slot)] == pre.mem[(m.from.ext, m.from.slot)]
        &&& kept(pre, post, set![m.from, m.to])
    }
}

/// `abort()`: "the destination is free, the session stays held at the source. `false`: no
/// move in flight." "Only the destination slot changes."
pub open spec fn post_abort(pre: PoolV, post: PoolV, r: bool) -> bool {
    &&& pool_wf(post)
    &&& r == pre.moving.is_some()
    &&& !r ==> post == pre
    &&& r ==> {
        let m = pre.moving.unwrap();
        &&& post.moving.is_none()
        &&& free_slot(slot(post, m.to))
        &&& held(post, m.from, m.sess)
        &&& kept(pre, post, set![m.to])
        &&& post.mem == pre.mem
    }
}

/// `extent_range(ext0, len, k)`: "extents of `len` bytes lie one after another from `ext0`.
/// `None`: the range does not fit in 64 bits." Both directions. (VAGUE 9: whether the pair
/// is start and end, or start and length; taken as start and end.)
pub open spec fn post_extent_range(ext0: nat, len: nat, k: nat, r: Option<(nat, nat)>) -> bool {
    match r {
        Some((a, b)) => a == ext0 + len * k && b == a + len,
        None => ext0 + len * (k + 1) > 0xffff_ffff_ffff_ffff,
    }
}

/// (`round_up` and `place` were deleted 2026-12-02: no code called them. Their contracts
/// stay as written.)
///
/// `round_up(x, align)`: the least multiple of `align` at or above `x`.
pub open spec fn rounded(x: nat, align: nat) -> nat
    recommends
        align > 0,
{
    ((x + align - 1) / align as int) as nat * align
}

/// Both directions: `None` exactly when the multiple does not fit in 64 bits. (An `align` of
/// 0 has no multiple at or above an `x` over 0: nothing is said of it.)
pub open spec fn post_round_up(x: nat, align: nat, r: Option<nat>) -> bool {
    align > 0 ==> match r {
        Some(y) => y == rounded(x, align),
        None => rounded(x, align) > 0xffff_ffff_ffff_ffff,
    }
}

/// `place(base, lens, align)`: "Lays regions ... out from `base` up, each at a multiple of
/// `align`: their offsets and the end of the last, which is the size an arena needs for
/// them." "One after another" and "the size an arena needs" are the minimality: each region
/// starts at the first aligned offset at or after the end of the one before.
pub open spec fn post_place(base: nat, lens: Seq<nat>, align: nat, offs: Seq<nat>, end: nat) -> bool {
    &&& offs.len() == lens.len()
    &&& forall|i: int|
        0 <= i < lens.len() ==> {
            let before = if i == 0 { base } else { offs[i - 1] + lens[i - 1] };
            (#[trigger] offs[i]) >= before && offs[i] % align == 0 && offs[i] < before + align
        }
    &&& end == if lens.len() == 0 { base } else { offs[lens.len() - 1] + lens[lens.len() - 1] }
}

// On the real signatures (`v` = the view):
//   Pool::new(cap) -> r                      ensures post_pool_new(cap, r.v())
//   every &mut step                          requires pool_wf(old.v())
//   Pool::map / unmap / is_spare / has / can_take / take / give / plan_move / begin_move /
//   note_copied / wrote / commit / abort     ensures post_<name>(old.v(), args, self.v(), r)
//   callers of take                          pre_take_spec (no move in flight)
//   extent_range, round_up, place            ensures post_<name>

// ------------------------------------------------------------------------------------------
// F. The card's account and the decoders' ledger (`admit::Decoders`, `memory`)
// ------------------------------------------------------------------------------------------

/// The card, as the table "The memory, by who allocates it" has it. Every byte of the card
/// has one holder.
pub struct CardV {
    pub total: Bytes,
    /// "The base arena | the server".
    pub arena: Bytes,
    /// "Extents: blocks of `extent_mib`, each a driver allocation of its own": the mapped ones.
    pub extents: Seq<Bytes>,
    /// "Picture regions: one per input decoded on the card".
    pub regions: Seq<Bytes>,
    /// "What else is in use is other processes' (read once, before any decoder starts)".
    pub other: Bytes,
    /// "The decoders' own memory | the driver, inside the worker processes": by input.
    pub decoders: Seq<Bytes>,
    /// What the driver says is free.
    pub free: Bytes,
}

pub open spec fn sum(s: Seq<Bytes>) -> nat
    decreases s.len(),
{
    if s.len() == 0 { 0 } else { sum(s.drop_last()) + s.last().0 }
}

/// What the server holds itself: "its arena, its extents, the picture regions it exported".
pub open spec fn ours(c: CardV) -> nat {
    c.arena.0 + sum(c.extents) + sum(c.regions)
}

/// The holdings sum to the account.
pub open spec fn card_account(c: CardV) -> bool {
    c.total.0 == ours(c) + c.other.0 + sum(c.decoders) + c.free.0
}

/// "That remainder ... is the decoders'": `in use − ours − other`. With the account it is
/// exactly what the decoders hold. (The estimator's assumption, SPEC "to check on the
/// plant".)
pub open spec fn remainder(in_use_not_ours: Bytes, other: Bytes) -> nat {
    sub0(in_use_not_ours.0, other.0)
}

/// One input in the ledger (`admit::Input`).
pub struct InputV {
    pub kind: Kind,
    /// "Its decoder runs on the card now (the decoder thread's report)."
    pub on_card: bool,
    /// "It may: the budget granted it."
    pub allowed: bool,
    /// "What is promised to it and not yet settled, and since when."
    pub promised: Bytes,
    pub since: Ticks,
    pub need: Bytes,
    pub prio: int,
    /// "It was told to leave the card and its thread has not reported that it has."
    pub leaving: bool,
}

pub struct DecodersV {
    pub budget: BudgetV,
    pub prior: Bytes,
    /// Each kind's estimate, where one was made.
    pub est: Map<Kind, EstimateV>,
    pub inputs: Seq<InputV>,
    pub other: Bytes,
    pub region: Bytes,
    pub kept_region: Bytes,
    pub dirty: bool,
    pub hold: Bytes,
}

pub open spec fn promises(inputs: Seq<InputV>) -> nat
    decreases inputs.len(),
{
    if inputs.len() == 0 { 0 } else { promises(inputs.drop_last()) + inputs.last().promised.0 }
}

/// **The promise ledger.** The budget's `promised` is the sum of what the inputs hold: no
/// promise without a holder, no holder whose promise the budget does not count. A promise is
/// held only by an input that was let on. (Objective 7, "One account": "the budget grants
/// only what the free memory read holds beside **every** promise".)
pub open spec fn ledger(d: DecodersV) -> bool {
    &&& d.budget.promised.0 == promises(d.inputs)
    &&& forall|i: int| 0 <= i < d.inputs.len() ==> ((#[trigger] d.inputs[i]).promised.0 > 0 ==> d.inputs[i].allowed)
    // told to leave: not allowed back while its decoder is still on the card
    &&& forall|i: int| 0 <= i < d.inputs.len() ==> ((#[trigger] d.inputs[i]).leaving ==> !d.inputs[i].allowed)
}

/// **Every promise made is settled exactly once by its holder.** Of one step of the ledger
/// (any `&mut` method), for each input: its promise stays, or is made (from nothing, at
/// `now`), or is settled (to nothing). It is never changed in amount while it stands, never
/// passed to another input, and (with `ledger` before and after) the budget moves by exactly
/// what was made and settled. Inputs are never taken off the list.
pub open spec fn promise_step(pre: DecodersV, post: DecodersV) -> bool {
    &&& post.inputs.len() >= pre.inputs.len()
    &&& post.budget.floor == pre.budget.floor
    &&& forall|i: int|
        0 <= i < pre.inputs.len() ==> {
            let a = (#[trigger] pre.inputs[i]).promised.0;
            let b = post.inputs[i].promised.0;
            b == a || a == 0 || b == 0
        }
}

/// The largest estimate made ("a kind never measured is taken as the largest that was").
pub open spec fn largest(d: DecodersV, p: Bytes) -> bool {
    &&& exists|k: Kind| d.est.dom().contains(k) && #[trigger] promise_of(d.est[k]) == p.0
    &&& forall|k: Kind| d.est.dom().contains(k) ==> #[trigger] promise_of(d.est[k]) <= p.0
}

pub open spec fn promise_of(e: EstimateV) -> nat {
    e.bytes.0 + e.surprise.0
}

/// `Decoders::promise(kind)`: "What is promised to a decoder of `kind`: its estimate and
/// margin." "Before any measurement the estimate is the prior ..., and a kind never measured
/// is taken as the largest that was." (VAGUE 3: the largest *what*; taken as the largest
/// estimate and margin. VAGUE 4: a sum beyond 64 bits; taken as `u64::MAX`, which no free
/// memory holds.)
pub open spec fn promise_for(d: DecodersV, kind: Kind) -> nat {
    if d.est.dom().contains(kind) {
        promise_of(d.est[kind])
    } else if exists|p: Bytes| largest(d, p) {
        (choose|p: Bytes| largest(d, p)).0
    } else {
        d.prior.0
    }
}

pub open spec fn post_decoders_promise(d: DecodersV, kind: Kind, r: Bytes) -> bool {
    r.0 == min(promise_for(d, kind), 0xffff_ffff_ffff_ffff)
}

/// `Decoders::new(floor, prior, saved)`: "keeps `floor` bytes of the card free, takes a
/// decoder of a kind never measured to need `prior` bytes, and starts from what the last run
/// left". Nothing is promised and nobody is listed.
pub open spec fn post_decoders_new(
    floor: Bytes,
    prior: Bytes,
    saved_kinds: Seq<(Kind, Bytes, Bytes)>,
    saved_region: Bytes,
    r: DecodersV,
) -> bool {
    &&& ledger(r)
    &&& r.budget.floor == floor && r.budget.promised.0 == 0
    &&& r.prior == prior
    &&& r.inputs.len() == 0
    &&& r.hold.0 == 0
    &&& r.kept_region == saved_region
    &&& !r.dirty
    // "Each kind's estimate and margin" as kept: what was kept is what is promised
    &&& forall|j: int|
        0 <= j < saved_kinds.len() ==> r.est.dom().contains((#[trigger] saved_kinds[j]).0)
    &&& forall|k: Kind|
        r.est.dom().contains(k) ==> exists|j: int|
            0 <= j < saved_kinds.len() && (#[trigger] saved_kinds[j]).0 == k && r.est[k].bytes
                == saved_kinds[j].1 && r.est[k].surprise == saved_kinds[j].2
}

/// `admit::REGION_LEAST`: "at least 16 MiB".
pub open spec fn region_least() -> nat {
    16 * 1024 * 1024
}

/// "at start a decoder is promised no more than the prior, whatever was kept."
pub open spec fn start_promise(d: DecodersV) -> nat {
    min(promise_for(d, Kind::unknown()), d.prior.0)
}

impl Kind {
    pub uninterp spec fn unknown() -> Kind;
}

/// "Decoders come before regions ...: a region is at most each input's share of the free
/// memory less its decoder's promise (and at least 16 MiB)." The share is of what is free
/// above the floor (the plant's numbers: (11,630 − 512) / 64 − 144 = 29 MiB).
pub open spec fn start_region(d: DecodersV, free: Bytes, n: nat, region: Bytes) -> nat
    recommends
        n > 0,
{
    max(region_least(), min(region.0, sub0(sub0(free.0, d.budget.floor.0) / n, start_promise(d))))
}

/// "At start the inputs are granted in their order as far as that goes and the rest are
/// decoded in software": how many. Each granted input takes its decoder's promise and its
/// region from the one free memory read; the floor stays.
pub open spec fn start_count(d: DecodersV, free: Bytes, n: nat, region: Bytes) -> nat
    recommends
        n > 0,
{
    min(n, sub0(free.0, d.budget.floor.0) / (start_promise(d) + start_region(d, free, n, region)))
}

/// `Decoders::start(in_use_not_ours, free, n, region, now)`.
///
/// Requires a ledger nobody is listed in ("At start, before any decoder runs"). VAGUE 1:
/// `n == 0` (no input has a share); taken as: nobody, and the region is not said.
///
/// Ensures: `n` answers; the granted are the first `start_count` ("in their order as far as
/// that goes": both directions, none granted that does not fit, none refused that does);
/// each granted input holds a promise of `start_promise` made `now` and the budget holds
/// their sum (VAGUE 2: the regions are the server's, allocated "right after", and are not
/// promises); `other` is what was in use ("read once, before any decoder starts"); "never
/// refused": the rest are listed, not allowed.
pub open spec fn post_start(
    pre: DecodersV,
    in_use_not_ours: Bytes,
    free: Bytes,
    n: nat,
    region: Bytes,
    now: Ticks,
    post: DecodersV,
    on: Seq<bool>,
    region_out: Bytes,
) -> bool {
    let k = if n == 0 { 0 } else { start_count(pre, free, n, region) };
    &&& ledger(post)
    &&& on.len() == n
    &&& post.inputs.len() == n
    &&& forall|i: int| 0 <= i < n ==> (#[trigger] on[i]) == (i < k)
    &&& forall|i: int|
        0 <= i < n ==> {
            &&& (#[trigger] post.inputs[i]).allowed == on[i]
            &&& post.inputs[i].promised.0 == if on[i] { start_promise(pre) } else { 0 }
            &&& on[i] ==> post.inputs[i].since == now
            &&& !post.inputs[i].leaving
        }
    &&& post.budget.promised.0 == k * start_promise(pre)
    &&& n > 0 ==> region_out.0 == start_region(pre, free, n, region)
    &&& post.other == in_use_not_ours
    &&& post.est == pre.est
    &&& post.prior == pre.prior
    &&& post.hold == pre.hold
    // the one account: what was granted is what the free memory read holds beside the floor
    &&& free.0 >= k * (start_promise(pre) + region_out.0) + pre.budget.floor.0 || k == 0
}

pub open spec fn pre_start(pre: DecodersV) -> bool {
    ledger(pre) && pre.inputs.len() == 0 && pre.budget.promised.0 == 0
}

/// "**what a run keeps never lets fewer inputs onto the card at the next start than a start
/// with nothing kept would**": `kept` is a ledger with whatever was kept, `bare` one with the
/// same floor and prior and nothing kept; any region is asked for with what was kept, and
/// one no smaller than the least without. Proven here of the transcription, so a `start`
/// that keeps `post_start` has it.
pub proof fn lemma_kept_never_admits_fewer(
    kept: DecodersV,
    bare: DecodersV,
    free: Bytes,
    n: nat,
    region_kept: Bytes,
    region_bare: Bytes,
)
    requires
        n > 0,
        kept.budget.floor == bare.budget.floor,
        kept.prior == bare.prior,
        start_promise(bare) == bare.prior.0,
    ensures
        start_count(kept, free, n, region_kept) >= start_count(bare, free, n, region_bare),
{
    let a = sub0(free.0, kept.budget.floor.0);
    let share = a / n;
    let pk = start_promise(kept);
    let pb = start_promise(bare);
    let rk = start_region(kept, free, n, region_kept);
    let rb = start_region(bare, free, n, region_bare);
    assert(pk <= pb);
    assert(rb >= region_least());
    vstd::arithmetic::div_mod::lemma_fundamental_div_mod(a as int, n as int);
    vstd::arithmetic::div_mod::lemma_mod_bound(a as int, n as int);
    assert(share * n <= a) by (nonlinear_arith)
        requires
            a == n * share + a % n,
            a % n >= 0,
    ;
    if sub0(share, pk) >= region_least() {
        // with what was kept every decoder fits beside its region: all n
        assert(pk + rk <= share);
        if pk + rk == 0 {
        } else {
            assert(n * (pk + rk) <= a) by (nonlinear_arith)
                requires
                    pk + rk <= share,
                    share * n <= a,
            ;
            vstd::arithmetic::div_mod::lemma_div_is_ordered(
                (n * (pk + rk)) as int,
                a as int,
                (pk + rk) as int,
            );
            vstd::arithmetic::div_mod::lemma_div_multiples_vanish(n as int, (pk + rk) as int);
        }
    } else {
        // the least region either way; the kept promise is no larger
        assert(rk == region_least());
        assert(sub0(share, pb) < region_least());
        assert(rb == region_least());
        vstd::arithmetic::div_mod::lemma_div_is_ordered_by_denominator(
            a as int,
            (pk + rk) as int,
            (pb + rb) as int,
        );
    }
}

/// `Decoders::report(index, kind, on_card, need, prio)`: "What decoder thread `index`
/// reports". A report makes and settles no promise but one: of an input that was told to
/// leave or is not allowed, whose "decoder is gone" (`Budget::settle`). The largest need is
/// kept ("the largest need of the run's inputs"). An input that reports it has left is no
/// longer leaving. VAGUE 5: an `index` nobody was listed at.
pub open spec fn post_report(
    pre: DecodersV,
    index: int,
    kind: Kind,
    on_card: bool,
    need: Bytes,
    prio: int,
    post: DecodersV,
) -> bool {
    &&& ledger(post)
    &&& promise_step(pre, post)
    &&& post.est == pre.est
    &&& post.hold == pre.hold
    &&& post.other == pre.other
    &&& forall|i: int|
        0 <= i < pre.inputs.len() && i != index ==> (#[trigger] post.inputs[i]) == pre.inputs[i]
    &&& 0 <= index < pre.inputs.len() ==> {
        let a = pre.inputs[index];
        let b = post.inputs[index];
        &&& post.inputs.len() == pre.inputs.len()
        &&& b.on_card == on_card
        &&& b.need == need
        &&& b.prio == prio
        &&& (kind != Kind::unknown() ==> b.kind == kind)
        &&& b.allowed == a.allowed
        &&& b.leaving == (a.leaving && on_card)
        // an allowed input's promise stands until it is old enough
        &&& a.allowed ==> b.promised == a.promised && b.since == a.since
        &&& post.region.0 == max(pre.region.0, need.0)
    }
}

/// `admit::SETTLE`: "every promise is 20 s old", 27 MHz ticks.
pub open spec fn settle_ticks() -> nat {
    20 * 27_000_000
}

/// The promises that stand after `sample` settled "the promises that are old enough".
pub open spec fn after_settle(pre: DecodersV, now: Ticks, i: int) -> nat {
    if pre.inputs[i].promised.0 > 0 && now.0 >= pre.inputs[i].since.0 + settle_ticks() {
        0
    } else {
        pre.inputs[i].promised.0
    }
}

/// "taken when no decoder is still starting (every promise is 20 s old)".
pub open spec fn none_starting(pre: DecodersV, now: Ticks) -> bool {
    forall|i: int| 0 <= i < pre.inputs.len() ==> #[trigger] after_settle(pre, now, i) == 0
}

/// The estimates of the inputs that decode on the card, summed: the measurement is divided
/// "in proportion to their kinds' estimates".
pub open spec fn weights(d: DecodersV, upto: int) -> nat
    decreases upto,
{
    if upto <= 0 {
        0
    } else {
        weights(d, upto - 1) + if d.inputs[upto - 1].on_card {
            estimate_bytes(d, d.inputs[upto - 1].kind)
        } else {
            0
        }
    }
}

/// A kind's estimate (without the margin).
pub open spec fn estimate_bytes(d: DecodersV, kind: Kind) -> nat {
    if d.est.dom().contains(kind) { d.est[kind].bytes.0 } else { d.prior.0 }
}

/// A kind decodes on the card.
pub open spec fn kind_on_card(d: DecodersV, kind: Kind) -> bool {
    exists|i: int| 0 <= i < d.inputs.len() && (#[trigger] d.inputs[i]).on_card && d.inputs[i].kind == kind
}

/// "That remainder ..., divided among the inputs that decode on the card ... in proportion
/// to their kinds' estimates, is the **measurement** of each kind: with one kind on the
/// card, as on the plant, its mean". For kind `k` with estimate `e` and the on-card
/// estimates summing to `w`: `remainder × e / w` a decoder (rounded down: the measurements
/// of all the decoders on the card sum to the remainder or less, by under a byte each).
pub open spec fn measurement(d: DecodersV, in_use_not_ours: Bytes, kind: Kind) -> nat {
    let w = weights(d, d.inputs.len() as int);
    if w == 0 { 0 } else { remainder(in_use_not_ours, d.other) * estimate_bytes(d, kind) / w }
}

/// `Decoders::sample(now, in_use_not_ours, free)`.
///
/// 1. "Settles the promises that are old enough": exactly those of age `SETTLE` or more
///    (both directions), each once, the budget lowered by exactly them. VAGUE 6: SPEC ends a
///    promise "when the memory has shown up in the free memory read, or the decoder is gone"
///    (budget.rs) and by age alone (§13.4, admit.rs); an input let on after the start is
///    moved up by the placement governor (§10.7: "one move every 4 s; after a minute ...
///    one input goes back up"), so by age alone a promise can end before its decoder has
///    taken a byte. The contract has both readings: `settle_by_age` (the words of §13.4)
///    and `settled_means_taken` (the ledger's: a settled promise is of a decoder that is on
///    the card, or of an input no longer let on).
/// 2. "measures the decoders when none is still starting": exactly then, and with a decoder
///    on the card, each kind on the card observes its `measurement`; no other estimate
///    changes.
/// 3. "lets the inputs that wait onto the card as far as the budget grants: their indices".
///    Sound: each returned input waited (not allowed, not told to leave and still on the
///    card), is allowed now, and holds a promise of its kind's estimate and margin made
///    `now`; together with the promises standing, the floor and what is held for the server
///    (`set_hold`: "no input is let on with them") the free memory read holds them. As far
///    as the budget goes: an input still waiting would not have been granted on top
///    (VAGUE 7: the order the waiting are asked in; this form needs none). §13.4 "Built":
///    "while the extent is waited for nobody is let on".
pub open spec fn post_sample(
    pre: DecodersV,
    now: Ticks,
    in_use_not_ours: Bytes,
    free: Bytes,
    post: DecodersV,
    r: Seq<int>,
) -> bool {
    let measured = none_starting(pre, now) && weights(pre, pre.inputs.len() as int) > 0;
    &&& ledger(post)
    &&& promise_step(pre, post)
    &&& post.inputs.len() == pre.inputs.len()
    &&& post.hold == pre.hold
    &&& post.other == pre.other
    // 1
    &&& forall|i: int|
        0 <= i < pre.inputs.len() && !r.contains(i) ==> (#[trigger] post.inputs[i]).promised.0
            == after_settle(pre, now, i)
    // 2
    &&& forall|k: Kind|
        #![trigger post.est[k]]
        if measured && kind_on_card(pre, k) {
            post.est.dom().contains(k) && post_observe(
                if pre.est.dom().contains(k) {
                    pre.est[k]
                } else {
                    EstimateV { bytes: pre.prior, surprise: Bytes(0), seen: 0 }
                },
                Bytes(measurement(pre, in_use_not_ours, k)),
                post.est[k],
            )
        } else {
            post.est.dom().contains(k) == pre.est.dom().contains(k) && (pre.est.dom().contains(k)
                ==> post.est[k] == pre.est[k])
        }
    // 3, sound
    &&& forall|j: int, l: int| 0 <= j < l < r.len() ==> r[j] != r[l]
    &&& forall|j: int|
        0 <= j < r.len() ==> {
            let i = #[trigger] r[j];
            &&& 0 <= i < pre.inputs.len()
            &&& !pre.inputs[i].allowed && !pre.inputs[i].leaving
            &&& post.inputs[i].allowed
            &&& post.inputs[i].promised.0 == promise_for(post, post.inputs[i].kind)
            &&& post.inputs[i].promised.0 > 0
            &&& post.inputs[i].since == now
        }
    &&& forall|i: int|
        0 <= i < pre.inputs.len() && !r.contains(i) ==> (#[trigger] post.inputs[i]).allowed
            == pre.inputs[i].allowed
    &&& r.len() > 0 ==> free.0 >= post.budget.promised.0 + post.budget.floor.0 + post.hold.0
    // "nobody is let on" while the server waits for an extent
    &&& pre.hold.0 > 0 ==> r.len() == 0
    // 3, as far as the budget goes
    &&& pre.hold.0 == 0 ==> forall|i: int|
        0 <= i < post.inputs.len() && !(#[trigger] post.inputs[i]).allowed && !post.inputs[i].leaving
            ==> free.0 < promise_for(post, post.inputs[i].kind) + post.budget.promised.0
            + post.budget.floor.0
}

/// VAGUE 6, the ledger's reading: a promise that `sample` settled was of a decoder that is
/// on the card (its "memory has shown up in the free memory read") or of an input that is
/// not let on ("the decoder is gone").
pub open spec fn settled_means_taken(pre: DecodersV, post: DecodersV) -> bool {
    forall|i: int|
        0 <= i < pre.inputs.len() && (#[trigger] pre.inputs[i]).promised.0 > 0
            && post.inputs[i].promised.0 == 0 ==> pre.inputs[i].on_card || !post.inputs[i].allowed
}

/// What follows from `settled_means_taken` and is the point of the promises (objective 7):
/// whoever is let on and not yet on the card is still counted. Without it the budget can
/// grant the same free bytes again.
pub open spec fn let_on_is_counted(d: DecodersV) -> bool {
    forall|i: int|
        0 <= i < d.inputs.len() && (#[trigger] d.inputs[i]).allowed && !d.inputs[i].on_card
            ==> d.inputs[i].promised.0 > 0
}

/// `set_hold(bytes)`: changes the hold and nothing else.
pub open spec fn post_set_hold(pre: DecodersV, bytes: Bytes, post: DecodersV) -> bool {
    post == DecodersV { hold: bytes, ..pre }
}

/// "what decoders already told to leave will give", "each giving its kind's estimate".
pub open spec fn leaving_gives(d: DecodersV, upto: int) -> nat
    decreases upto,
{
    if upto <= 0 {
        0
    } else {
        leaving_gives(d, upto - 1) + if d.inputs[upto - 1].leaving {
            estimate_bytes(d, d.inputs[upto - 1].kind)
        } else {
            0
        }
    }
}

/// What is still to be taken out of the free memory read: the promises of inputs whose
/// decoders are not on the card.
pub open spec fn reserved(d: DecodersV, upto: int) -> nat
    decreases upto,
{
    if upto <= 0 {
        0
    } else {
        reserved(d, upto - 1) + if d.inputs[upto - 1].on_card { 0 } else { d.inputs[upto - 1].promised.0 }
    }
}

/// As first written, from SPEC as it was: "What must come free is the extent, the floor and
/// what is promised, less what is free and what decoders already told to leave will give",
/// with all of `d.budget.promised`. That sentence was wrong (VAGUE 2 and 6; the server's test
/// `an_eviction_while_decoders_start_takes_what_is_short`): a promise whose holder's decoder
/// has started is of memory the free memory read has already lost. SPEC, corrected
/// 2026-12-02: "the extent and the floor, and what is still to be taken out of the free
/// memory read (the promises of inputs whose decoders are not on the card yet), less what
/// is free and what the decoders already told to leave will give".
pub open spec fn evict_need(d: DecodersV, want: Bytes, free: Bytes) -> nat {
    sub0(
        want.0 + d.budget.floor.0 + reserved(d, d.inputs.len() as int),
        free.0 + leaving_gives(d, d.inputs.len() as int),
    )
}

/// Who can give: an input let on and not yet told to leave. VAGUE 8, settled with SPEC
/// 2026-12-02: one whose decoder is on the card gives its kind's estimate; one whose decoder
/// is not on the card yet gives the promise it holds (and one that holds none gives
/// nothing).
pub open spec fn can_give(d: DecodersV, i: int) -> bool {
    0 <= i < d.inputs.len() && d.inputs[i].allowed && !d.inputs[i].leaving
}

/// What input `i` gives when it leaves.
pub open spec fn gives(d: DecodersV, i: int) -> nat {
    if d.inputs[i].on_card { estimate_bytes(d, d.inputs[i].kind) } else { d.inputs[i].promised.0 }
}

/// The candidates of an eviction, as `select` sees them: one per input, giving what it
/// gives if it can give, nothing otherwise.
pub open spec fn evict_cands(d: DecodersV) -> Seq<CandV> {
    Seq::new(
        d.inputs.len(),
        |i: int| CandV { prio: d.inputs[i].prio, most: if can_give(d, i) { gives(d, i) } else { 0 } },
    )
}

pub open spec fn evict_picks(d: DecodersV, r: Seq<int>) -> Seq<PickV> {
    Seq::new(r.len(), |j: int| PickV { cand: r[j], gain: gives(d, r[j]) })
}

/// `Decoders::evict(want, free)`.
///
/// The selection keeps the rule as SPEC words it (`ok_spec`): each who leaves could give
/// and leaves once; "the least important first" (everybody less important than one who
/// leaves, leaves); "no input while less important ones together could have covered the
/// need"; the need is covered or everybody leaves; and nobody leaves who is not needed
/// ("for the bytes an extent needs"). With nothing needed nobody leaves.
///
/// The ledger: one who leaves is not allowed any more and is leaving until its thread
/// reports; a promise it held is settled, once ("the decoder is gone"), so the budget still
/// sums the inputs' promises; nothing else changes.
pub open spec fn post_evict(pre: DecodersV, want: Bytes, free: Bytes, post: DecodersV, r: Seq<int>) -> bool {
    let need = evict_need(pre, want, free);
    &&& ledger(post)
    &&& promise_step(pre, post)
    &&& post.inputs.len() == pre.inputs.len()
    &&& post.est == pre.est
    &&& post.hold == pre.hold
    &&& post.other == pre.other
    &&& forall|j: int| 0 <= j < r.len() ==> can_give(pre, #[trigger] r[j])
    &&& ok_spec(evict_cands(pre), need, evict_picks(pre, r))
    &&& forall|i: int|
        0 <= i < pre.inputs.len() ==> if r.contains(i) {
            &&& !(#[trigger] post.inputs[i]).allowed
            &&& post.inputs[i].leaving == pre.inputs[i].on_card
            &&& post.inputs[i].promised.0 == 0
        } else {
            post.inputs[i] == pre.inputs[i]
        }
}

/// `counts()`: "Inputs let onto the card, and inputs in all."
pub open spec fn allowed_count(inputs: Seq<InputV>) -> nat
    decreases inputs.len(),
{
    if inputs.len() == 0 {
        0
    } else {
        allowed_count(inputs.drop_last()) + if inputs.last().allowed { 1nat } else { 0 }
    }
}

pub open spec fn post_counts(d: DecodersV, r: (nat, nat)) -> bool {
    r.0 == allowed_count(d.inputs) && r.1 == d.inputs.len()
}

/// `take_saved()`: "What to keep for the next start, if it changed since this was last
/// asked." Kept: "Each kind's estimate and margin"; "what is kept is this run's inputs'
/// need, so a kept value that is wrong is replaced by the next run". VAGUE 10: a run that
/// decoded no picture (`region` 0): whether what the run before kept stays.
pub open spec fn post_take_saved(
    pre: DecodersV,
    post: DecodersV,
    r: Option<(Seq<(Kind, Bytes, Bytes)>, Bytes)>,
) -> bool {
    &&& post == DecodersV { dirty: false, ..pre }
    &&& r.is_some() == pre.dirty
    &&& r.is_some() ==> {
        let (kinds, region) = r.unwrap();
        &&& region == pre.region
        &&& forall|k: Kind|
            pre.est.dom().contains(k) ==> exists|j: int|
                0 <= j < kinds.len() && (#[trigger] kinds[j]) == (k, pre.est[k].bytes, pre.est[k].surprise)
        &&& forall|j: int| 0 <= j < kinds.len() ==> pre.est.dom().contains((#[trigger] kinds[j]).0)
    }
}

/// **One account for the card** (objective 7; "Memory is ... granted from what the driver
/// says is free"). Whoever takes bytes of the card from the driver — an extent (`memory`), a
/// picture region, a decoder's promise — asks one budget: the same floor, the same promises.
/// Of a taking of `want` bytes for the server with `free` just read: it is made only if the
/// one budget grants it, the decoders' promises counted.
pub open spec fn one_account(d: DecodersV, free: Bytes, want: Bytes, taken: bool) -> bool {
    taken ==> holds(d.budget, free, want)
}

/// "A step **up** ... is granted when, and only when, the session of the new format can be
/// placed now (`Pool::can_take`: a free slot of its kind, or an extent that holds nothing,
/// mapped or grantable by the budget without taking a decoder off the card) with
/// `spare_extents` left over."
pub open spec fn step_up_granted(
    p: PoolV,
    d: DecodersV,
    kind: Fmt,
    free: Bytes,
    extent: Bytes,
    spare_extents: nat,
    spare_now: nat,
    r: bool,
) -> bool {
    r == (exists|e: int|
        0 <= e < p.ext.len() && (#[trigger] p.ext[e]).mapped && p.ext[e].kind == Some(kind)
            && has_free(p.ext[e]) || spare_now > spare_extents || (spare_now == spare_extents
        && holds(d.budget, free, extent)))
}

// On the real signatures (`v` = the view, units wrapped):
//   Decoders::new       ensures post_decoders_new
//   Decoders::promise   ensures post_decoders_promise
//   Decoders::start     requires pre_start; ensures post_start (and so the lemma above)
//   Decoders::report    requires ledger; ensures post_report
//   Decoders::sample    requires ledger; ensures post_sample; to try: settled_means_taken,
//                       let_on_is_counted kept
//   Decoders::set_hold  ensures post_set_hold
//   Decoders::evict     requires ledger; ensures post_evict
//   Decoders::counts    ensures post_counts
//   Decoders::take_saved ensures post_take_saved
//   every &mut method   requires ledger(old.v()); ensures ledger(self.v()), promise_step
//   memory.rs, video.rs (the callers): one_account for every extent and region taken;
//                       step_up_granted; pre_take_spec

// ------------------------------------------------------------------------------------------
// G. Where SPEC is too vague to transcribe
// ------------------------------------------------------------------------------------------
//
//  1. `start` with no inputs: "each input's share of the free memory" has no value.
//  2. Whether a picture region granted at start is a promise. The grant counts it ("its
//     picture region if it gets one"); nothing says who settles it or when. The server
//     allocates it "right after", so the next free memory read has it: taken as not a
//     promise. If it is counted as one, it is counted twice from the next read until it is
//     20 s old.
//  3. "a kind never measured is taken as the largest that was": the largest estimate, or the
//     largest estimate and margin; and whether "never measured" means never in this run or
//     never in any (the state file keeps estimate and margin, not the count of measurements:
//     if a kept estimate counts as no measurement, the first measurement of the next run
//     takes its place and "the most ever measured" falls; if it counts as one, "the first
//     measurement takes the prior's place" never happens again for a kind kept wrongly).
//  4. `Decoders::promise` returns `u64` where `Estimate::promise` returns an `Option`: what
//     it says of a sum beyond 64 bits.
//  5. A report from an index nobody was listed at (more decoder threads than `start`'s `n`,
//     or a report before `start`).
//  6. When a promise ends: by its age (20 s), or when the memory was taken or the decoder is
//     gone. See `post_sample`. Also: whether a promise made at start by the prior for an
//     input that then never gets onto the card (its worker fails, the placement governor
//     keeps it in software) is ever more than a 20 s reservation: after it the input is
//     "allowed" with nothing held for it.
//  7. The order in which waiting inputs are let on ("as far as the budget goes"): by index,
//     by importance, or the first that does not fit ends the round. §13.4's "Who gives"
//     takes the least important off first; nothing says the most important come back first.
//  8. Whether a decoder that was let on and has not opened yet can be told to leave, and
//     what it gives (its promise, which is in the need, or its estimate, which is not in
//     the free memory); and whether a decoder told to leave gives its estimate or its
//     estimate and margin ("each giving its kind's estimate").
//  9. `extent_range`'s pair.
// 10. What a run that decoded no picture keeps of the region kept before it.
// 11. "the inputs that decode on the card" for the measurement: by the threads' reports
//     (which lag by up to a second, and by the placement governor's moves), while the
//     remainder is read now. A decoder that has left and whose report is not in yet, or one
//     that has opened and not reported, makes the mean wrong; the estimate keeps the most
//     ever measured and never falls, so one bad second is kept for good (and in the state
//     file).
// 12. `set_hold`: "until then no input is let on with them" (admit.rs: the bytes are kept
//     out of the budget) against "while the extent is waited for nobody is let on" (§13.4).
//     `post_sample` has the second.
// 13. Objective 3 ("`take` is refused only when no extent of the kind has a free slot and no
//     mapped extent holds nothing") against extents.rs ("no move is in flight"): a `take`
//     with a move in flight and room is refused. SPEC does not state the precondition.
// 14. Objective 6 says of memory "nothing selects yet" while "What is built" has
//     `Decoders::evict` selecting. And the selection rule is worded twice: "could have
//     covered" (objective 6, §13.4) and "is on the rung ... that sheds the most" (§12.1).
// 15. Whether an extent the server takes (`memory`) is granted by the same budget as the
//     decoders, with their promises: "grantable by the budget" says so for a step up;
//     for a step down, a start and the spare extent kept ready nothing is said (they "may
//     take decoders off the card", which is after a refusal by the driver, not by the
//     budget).
// 16. Units: `Saved.kinds` is `(u32, u64, u64)` and `start` takes four `u64` in a row; SPEC
//     gives sizes in MiB and the settle time in seconds, the API in bytes and 27 MHz ticks.
} // verus!
