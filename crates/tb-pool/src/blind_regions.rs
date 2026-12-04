//! Contracts for the picture regions of one card on air (`tb_pool::regions`) and for
//! `Ledger::join`, written from the specification alone.
//!
//! Written from SPEC §13.4 (the part up to and with "Picture regions on air", items 1 to 7)
//! and from the doc comments, type definitions and `fn` signature lines of `regions`, `budget`
//! and `ledger`, without any function body, existing specification, test or caller. Each
//! predicate cites the sentence it transcribes ("RULE n" is item n of "Picture regions on
//! air"). They are written as a ledger: each region has a holder and a state, the holdings sum
//! to the account, a promise ends once, a region is given back once; and both directions of
//! every decision.
//!
//! The predicates are over views (`RegionsV`, `AccountV`, `LedgerV`): ghost records in `nat`
//! with units as types. A real function is tied to its contract by
//! `ensures post_f(old(self).view(), args.., self.view(), r)`; see "On the real signatures".
//!
//! "VAGUE n" marks a place where SPEC does not decide; the list is at the end.

#![allow(
    missing_docs,
    reason = "a contract file: each item cites the sentence it transcribes"
)]

use vstd::prelude::*;

verus! {

// ------------------------------------------------------------------------------------------
// A. Units and views
// ------------------------------------------------------------------------------------------
//
// The real API passes bytes (`u64`), ticks (`u64`), an input's index (`usize`) and a region's
// name (`u32`). The contracts take them as distinct types.

/// Bytes of the card's memory (view of `regions::Bytes`, and of a bare `u64` field of bytes).
pub struct Bytes(pub nat);

/// Time, 27 MHz ticks (view of `ledger::Ticks`).
pub struct Ticks(pub nat);

/// An input, by its index in the decoders' ledger (view of `regions::Holder`).
pub struct HolderV(pub nat);

/// A region's name (view of `regions::RegionId`).
pub struct NameV(pub nat);

/// An input's kind key (view of `Input::kind`).
pub struct Kind(pub nat);

/// RULE 6: "is in one of three states: promised, held, leaving."
pub enum StateV {
    Promised,
    Held,
    Leaving,
}

/// View of `regions::Region`, field by field.
pub struct RegionV {
    pub id: NameV,
    pub holder: HolderV,
    pub len: Bytes,
    pub state: StateV,
}

/// View of `regions::Regions`: `rows` is `self.rows` mapped row by row in the same order,
/// `promised` and `held` the two `u64` counters, `next` the `u32` "next name".
pub struct RegionsV {
    pub rows: Seq<RegionV>,
    pub promised: Bytes,
    pub held: Bytes,
    pub next: NameV,
}

/// View of `budget::Budget` as `grant` is given it: "its floor, and what is promised to
/// decoders" (doc of `Regions::grant`).
pub struct AccountV {
    pub floor: Bytes,
    pub promised: Bytes,
}

pub open spec fn u64_max() -> nat {
    0xffff_ffff_ffff_ffff
}

/// The names a `u32` "next name" can still give: see VAGUE 6.
pub open spec fn name_limit() -> nat {
    0xffff_ffff
}

/// "A megabyte (2^20 bytes): regions are whole ones." (doc of `regions::MIB`)
pub open spec fn mib() -> nat {
    0x10_0000
}

/// RULE 5: "for 60 s without a break (`admit::REGION_LESS`)", in 27 MHz ticks.
pub open spec fn region_less() -> nat {
    60 * 27_000_000
}

pub open spec fn sub0(a: nat, b: nat) -> nat {
    if a >= b { (a - b) as nat } else { 0 }
}

pub open spec fn min(a: nat, b: nat) -> nat {
    if a <= b { a } else { b }
}

/// RULE 1: "in whole MiB (rounded up)".
pub open spec fn whole_mib_up(n: nat) -> nat {
    if n % mib() == 0 { n } else { (n - n % mib() + mib()) as nat }
}

// ------------------------------------------------------------------------------------------
// B. The ledger: who holds which bytes, and what they sum to
// ------------------------------------------------------------------------------------------

/// The bytes of the rows that are promised (`promised == true`) or the server's (held or
/// leaving, `promised == false`).
pub open spec fn sum_where(rows: Seq<RegionV>, promised: bool) -> nat
    decreases rows.len(),
{
    if rows.len() == 0 {
        0
    } else {
        sum_where(rows.drop_last(), promised) + (if (rows.last().state == StateV::Promised)
            == promised { rows.last().len.0 } else { 0 })
    }
}

/// `h` has a region in state `s`.
pub open spec fn holds(t: RegionsV, h: HolderV, s: StateV) -> bool {
    exists|i: int| #![trigger t.rows[i]]
        0 <= i < t.rows.len() && t.rows[i].holder == h && t.rows[i].state == s
}

/// `id` names a region in state `s`.
pub open spec fn names(t: RegionsV, id: NameV, s: StateV) -> bool {
    exists|i: int| #![trigger t.rows[i]]
        0 <= i < t.rows.len() && t.rows[i].id == id && t.rows[i].state == s
}

/// "A region's name, given once and to no other region of this table" (doc of `RegionId`):
/// no two rows share a name, and every name in the table was given before `next`.
pub open spec fn named_once(t: RegionsV) -> bool {
    &&& forall|i: int| #![trigger t.rows[i]] 0 <= i < t.rows.len() ==> t.rows[i].id.0 < t.next.0
    &&& forall|i: int, j: int| #![trigger t.rows[i], t.rows[j]]
        0 <= i < t.rows.len() && 0 <= j < t.rows.len() && t.rows[i].id == t.rows[j].id ==> i == j
}

/// RULE 6: "An input holds at most one promised region and at most one held one." (Any
/// number of leaving ones.)
pub open spec fn one_each(t: RegionsV) -> bool {
    forall|i: int, j: int| #![trigger t.rows[i], t.rows[j]]
        0 <= i < t.rows.len() && 0 <= j < t.rows.len() && t.rows[i].holder == t.rows[j].holder
            && t.rows[i].state == t.rows[j].state && t.rows[i].state != StateV::Leaving ==> i
            == j
}

/// RULE 6: "The promised regions sum to the regions' part of the account's promises; the
/// held and the leaving ones sum to what the server counts as its regions."
pub open spec fn sums(t: RegionsV) -> bool {
    &&& t.promised.0 == sum_where(t.rows, true)
    &&& t.held.0 == sum_where(t.rows, false)
}

/// What the real counters can hold, for any number of regions (VAGUE 5): the table counts
/// every region exactly, so the whole of what it counts fits 64 bits and a promise can always
/// become held (`settle` moves bytes from one counter to the other and cannot fail on it).
pub open spec fn fits(t: RegionsV) -> bool {
    &&& t.promised.0 + t.held.0 <= u64_max()
    &&& t.next.0 <= name_limit()
}

/// A region is some bytes (VAGUE 3): zero bytes are "none" (doc of `ask`: "zero: none").
pub open spec fn no_empty(t: RegionsV) -> bool {
    forall|i: int| #![trigger t.rows[i]] 0 <= i < t.rows.len() ==> t.rows[i].len.0 > 0
}

/// The table is a ledger (RULE 6, all of it that is a state and not a step).
pub open spec fn wf(t: RegionsV) -> bool {
    &&& named_once(t)
    &&& one_each(t)
    &&& sums(t)
    &&& fits(t)
    &&& no_empty(t)
}

/// What the plant has promised on the card's one account. RULE 3: "The granted bytes are the
/// input's from the grant on, in the same account as the decoders' promises"; RULE 2:
/// "everything promised on the card's account (to decoders and to regions)". `acct.promised`
/// is the decoders' part (doc of `grant`), `t.promised` the regions' (VAGUE 1).
pub open spec fn account_promised(acct: AccountV, t: RegionsV) -> nat {
    acct.promised.0 + t.promised.0
}

/// What the server counts as its regions (RULE 3: "counted with what it holds: its arena, its
/// extents, its regions"; RULE 5: a leaving region "counts as the server's until a read of
/// the free memory taken after that is in").
pub open spec fn servers_regions(t: RegionsV) -> nat {
    t.held.0
}

// ------------------------------------------------------------------------------------------
// C. `ask`: who asks, and for what (RULE 1 and RULE 5)
// ------------------------------------------------------------------------------------------

/// RULE 1: "asks for a region of its need: `admit::region_need` of the pictures it has
/// decoded, in whole MiB (rounded up), at most `[tuning.decode] decode_pool_mib`."
/// At most `most`, so it fits whatever `need` is (no rounding near 2^64 may wrap).
pub open spec fn target(need: Bytes, most: Bytes) -> nat {
    min(whole_mib_up(need.0), most.0)
}

/// The size asked for, zero for none. Both directions:
/// - RULE 1: "An input that is not let onto the card asks for none, and one that has decoded
///   no picture yet has no need." (VAGUE 9: also when it holds a region.)
/// - RULE 1: "It asks when it holds no region, and when the one it holds is smaller than its
///   need."
/// - RULE 5: "an input whose need has been at most half of its region for 60 s without a
///   break (`admit::REGION_LESS`) asks for a region of its need".
/// - Otherwise it asks for none (RULE 1 and 5 name no other reason).
/// - VAGUE 8: an ask for a region no larger (growing) or no smaller (shrinking) than the one
///   held is no ask.
pub open spec fn ask_spec(allowed: bool, need: Bytes, most: Bytes, holding: Bytes, less_for: Ticks) -> nat {
    let t = target(need, most);
    if !allowed || need.0 == 0 {
        0
    } else if holding.0 == 0 {
        t
    } else if holding.0 < need.0 {
        if t > holding.0 { t } else { 0 }
    } else if 2 * need.0 <= holding.0 && less_for.0 >= region_less() {
        if t < holding.0 { t } else { 0 }
    } else {
        0
    }
}

pub open spec fn post_ask(allowed: bool, need: Bytes, most: Bytes, holding: Bytes, less_for: Ticks, r: Bytes) -> bool {
    r.0 == ask_spec(allowed, need, most, holding, less_for)
}

/// A consequence: an ask is never above the configuration's most (so it is a `u64`), and one
/// that is made differs from what the input has.
pub proof fn lemma_ask_bounded(allowed: bool, need: Bytes, most: Bytes, holding: Bytes, less_for: Ticks)
    ensures
        ask_spec(allowed, need, most, holding, less_for) <= most.0,
        ask_spec(allowed, need, most, holding, less_for) > 0 ==> allowed && need.0 > 0 && ask_spec(
            allowed,
            need,
            most,
            holding,
            less_for,
        ) != holding.0,
{
}

// ------------------------------------------------------------------------------------------
// D. `Regions::new`, `adopt`: the start (RULE 7)
// ------------------------------------------------------------------------------------------

/// "No region." Nothing promised, nothing the server's, every name still to give (VAGUE 6).
pub open spec fn post_new(r: RegionsV) -> bool {
    &&& r.rows.len() == 0
    &&& r.promised.0 == 0
    &&& r.held.0 == 0
    &&& r.next.0 == 0
}

pub proof fn lemma_new_wf(r: RegionsV)
    requires
        post_new(r),
    ensures
        wf(r),
        forall|h: HolderV, s: StateV| !holds(r, h, s),
{
}

/// The row at `i` with state `s`.
pub open spec fn with_state(x: RegionV, s: StateV) -> RegionV {
    RegionV { id: x.id, holder: x.holder, len: x.len, state: s }
}

/// RULE 4: "The region the input had is leaving from that moment": every row of `rows` kept
/// in its place, the held one of `h` now leaving, nothing else touched.
pub open spec fn held_leaves(rows: Seq<RegionV>, h: HolderV) -> Seq<RegionV> {
    Seq::new(
        rows.len(),
        |k: int|
            if rows[k].holder == h && rows[k].state == StateV::Held {
                with_state(rows[k], StateV::Leaving)
            } else {
                rows[k]
            },
    )
}

/// Whether the table can name and count one more region of `len` bytes ("`None`: the table
/// cannot name or count it", doc of `adopt`; VAGUE 5, VAGUE 6).
pub open spec fn can_take(t: RegionsV, len: Bytes) -> bool {
    &&& t.next.0 < name_limit()
    &&& t.promised.0 + t.held.0 + len.0 <= u64_max()
}

/// RULE 7: "At start the regions are granted as before ..., and are held by their inputs from
/// the first tick; rules 1 to 6 hold for them from then."
/// Adopted exactly when it is a region (VAGUE 3) that the table can name and count; then it
/// is held by `holder`, last in the table, the server's regions grow by `len` and the
/// promises do not move. A region `holder` held before is leaving (RULE 6 "at most one held
/// one", RULE 4; VAGUE 4). Not adopted: nothing changed.
pub open spec fn post_adopt(pre: RegionsV, holder: HolderV, len: Bytes, post: RegionsV, r: Option<NameV>) -> bool {
    if len.0 > 0 && can_take(pre, len) {
        &&& r == Some(pre.next)
        &&& post.rows == held_leaves(pre.rows, holder).push(
            RegionV { id: pre.next, holder, len, state: StateV::Held },
        )
        &&& post.promised == pre.promised
        &&& post.held.0 == pre.held.0 + len.0
        &&& post.next.0 == pre.next.0 + 1
        &&& wf(pre) ==> wf(post)
    } else {
        r == None::<NameV> && post == pre
    }
}

// ------------------------------------------------------------------------------------------
// E. `grant`: when an ask is granted (RULE 2), and what a grant is (RULE 3)
// ------------------------------------------------------------------------------------------

/// RULE 2: "An ask is granted when the free memory just read holds the region beside
/// everything promised on the card's account (to decoders and to regions), what a session's
/// extent waits for, and the floor: `free >= region + promised + waited + floor`."
/// In `nat`: a sum above 2^64 is not held by any `free` (the real check must not wrap).
pub open spec fn room(pre: RegionsV, acct: AccountV, waited: Bytes, free: Bytes, want: Bytes) -> bool {
    free.0 >= want.0 + account_promised(acct, pre) + waited.0 + acct.floor.0
}

/// Both directions of the decision. Granted exactly when:
/// - it is an ask (doc of `ask`: "zero bytes when it asks for none"; VAGUE 3);
/// - RULE 2: "An input has one ask at a time", RULE 6: "An input holds at most one promised
///   region": nothing is promised to `holder` already;
/// - there is room (RULE 2);
/// - the table can name and count it (VAGUE 5, VAGUE 6).
pub open spec fn grant_ok(pre: RegionsV, acct: AccountV, waited: Bytes, free: Bytes, holder: HolderV, want: Bytes) -> bool {
    &&& want.0 > 0
    &&& !holds(pre, holder, StateV::Promised)
    &&& room(pre, acct, waited, free, want)
    &&& can_take(pre, want)
}

/// RULE 3: "A grant is a promise. The granted bytes are the input's from the grant on": one
/// more row, promised to `holder`, last ("in the order they were granted", doc of `rows`);
/// the regions' part of the promises grows by exactly `want`; what the server counts as its
/// regions does not move (nothing is made yet); no other row changes.
pub open spec fn granted(pre: RegionsV, holder: HolderV, want: Bytes) -> RegionsV {
    RegionsV {
        rows: pre.rows.push(RegionV { id: pre.next, holder, len: want, state: StateV::Promised }),
        promised: Bytes(pre.promised.0 + want.0),
        held: pre.held,
        next: NameV(pre.next.0 + 1),
    }
}

/// RULE 2: "Otherwise it is not granted, nothing changes, and it is asked again a second
/// later." (`account` is `&Budget`: the decoders' part cannot change either way.)
pub open spec fn post_grant(
    pre: RegionsV,
    acct: AccountV,
    waited: Bytes,
    free: Bytes,
    holder: HolderV,
    want: Bytes,
    post: RegionsV,
    r: Option<NameV>,
) -> bool {
    if grant_ok(pre, acct, waited, free, holder, want) {
        r == Some(pre.next) && post == granted(pre, holder, want)
    } else {
        r == None::<NameV> && post == pre
    }
}

pub proof fn lemma_sum_push(s: Seq<RegionV>, x: RegionV, p: bool)
    ensures
        sum_where(s.push(x), p) == sum_where(s, p) + (if (x.state == StateV::Promised) == p {
            x.len.0
        } else {
            0
        }),
{
    assert(s.push(x).drop_last() =~= s);
    assert(s.push(x).last() == x);
}

/// The grant keeps the ledger, and the plant's sentence: after it the free memory read still
/// holds every promise of the account, the granted one among them, what is waited for, and
/// the floor (RULE 2: "holds the region beside everything promised").
pub proof fn lemma_grant(pre: RegionsV, acct: AccountV, waited: Bytes, free: Bytes, holder: HolderV, want: Bytes)
    requires
        wf(pre),
        grant_ok(pre, acct, waited, free, holder, want),
    ensures
        wf(granted(pre, holder, want)),
        free.0 >= account_promised(acct, granted(pre, holder, want)) + waited.0 + acct.floor.0,
        account_promised(acct, granted(pre, holder, want)) == account_promised(acct, pre) + want.0,
        servers_regions(granted(pre, holder, want)) == servers_regions(pre),
        holds(granted(pre, holder, want), holder, StateV::Promised),
{
    let x = RegionV { id: pre.next, holder, len: want, state: StateV::Promised };
    let post = granted(pre, holder, want);
    lemma_sum_push(pre.rows, x, true);
    lemma_sum_push(pre.rows, x, false);
    assert(forall|i: int| #![trigger post.rows[i]] 0 <= i < pre.rows.len() ==> post.rows[i] == pre.rows[i]);
    assert(post.rows[pre.rows.len() as int] == x);
    assert(named_once(post));
    assert(one_each(post)) by {
        assert forall|i: int, j: int| #![trigger post.rows[i], post.rows[j]]
            0 <= i < post.rows.len() && 0 <= j < post.rows.len() && post.rows[i].holder
                == post.rows[j].holder && post.rows[i].state == post.rows[j].state
                && post.rows[i].state != StateV::Leaving implies i == j by {
            if i < pre.rows.len() && j < pre.rows.len() {
                assert(pre.rows[i].holder == pre.rows[j].holder);
            } else if i < pre.rows.len() {
                assert(pre.rows[i].holder == holder && pre.rows[i].state == StateV::Promised);
            } else if j < pre.rows.len() {
                assert(pre.rows[j].holder == holder && pre.rows[j].state == StateV::Promised);
            }
        }
    }
    assert(no_empty(post));
}

// ------------------------------------------------------------------------------------------
// F. `settle`, `refuse`: a promise ends once (RULE 3), and the move (RULE 4)
// ------------------------------------------------------------------------------------------

/// The index of the row named `id` in state `s`, when there is one (unique under `wf`).
pub open spec fn at(t: RegionsV, id: NameV, s: StateV, i: int) -> bool {
    0 <= i < t.rows.len() && t.rows[i].id == id && t.rows[i].state == s
}

/// RULE 3: "The promise ends once: when the memory thread has made the region and a read of
/// the free memory taken after that is in (from then the region is the server's, counted
/// with what it holds ...)". RULE 4: "A region whose promise has ended as made is held ...
/// The region the input had is leaving from that moment."
///
/// `id` promised: the promises fall by its size and the server's regions grow by the same
/// (the bytes change sides once; the sum of both does not move); the row is held, in its
/// place; the row its holder held is leaving and is returned; no other row changes, no row
/// comes or goes. RULE 6 "Each promise ends once": `id` is not promised afterwards.
/// `id` not promised (never given, held, leaving, refused or given back): `(false, None)`,
/// nothing changed.
pub open spec fn post_settle(pre: RegionsV, id: NameV, post: RegionsV, r: (bool, Option<NameV>)) -> bool {
    if names(pre, id, StateV::Promised) {
        exists|i: int| #![trigger pre.rows[i]]
            at(pre, id, StateV::Promised, i) && {
                let h = pre.rows[i].holder;
                let len = pre.rows[i].len.0;
                &&& r.0
                &&& post.rows == held_leaves(pre.rows, h).update(i, with_state(pre.rows[i], StateV::Held))
                &&& post.promised.0 == sub0(pre.promised.0, len)
                &&& post.held.0 == pre.held.0 + len
                &&& post.next == pre.next
                &&& (r.1.is_none() <==> !holds(pre, h, StateV::Held))
                &&& r.1.is_some() ==> exists|j: int| #![trigger pre.rows[j]]
                    at(pre, r.1.unwrap(), StateV::Held, j) && pre.rows[j].holder == h
                &&& wf(pre) ==> wf(post) && !names(post, id, StateV::Promised)
            }
    } else {
        !r.0 && r.1.is_none() && post == pre
    }
}

/// RULE 3: "or when the driver refuses to make it (nothing is held; the input asks again)."
/// `id` promised: its row is gone, the promises fall by its size, the server's regions do
/// not move, every other row is as it was and in its order; its holder has no promised
/// region afterwards (so `asking` is false and `grant` may grant it again). The region the
/// holder holds stays held (RULE 2: "stays as it is").
/// `id` not promised: `false`, nothing changed.
pub open spec fn post_refuse(pre: RegionsV, id: NameV, post: RegionsV, r: bool) -> bool {
    if names(pre, id, StateV::Promised) {
        exists|i: int| #![trigger pre.rows[i]]
            at(pre, id, StateV::Promised, i) && {
                &&& r
                &&& post.rows == pre.rows.remove(i)
                &&& post.promised.0 == sub0(pre.promised.0, pre.rows[i].len.0)
                &&& post.held == pre.held
                &&& post.next == pre.next
                &&& wf(pre) ==> wf(post) && !holds(post, pre.rows[i].holder, StateV::Promised)
            }
    } else {
        !r && post == pre
    }
}

// ------------------------------------------------------------------------------------------
// G. `leave`, `give_back`: when a region is given back (RULE 5)
// ------------------------------------------------------------------------------------------

/// RULE 5: "A region is leaving ... when its input is gone (a reload) or is told to leave
/// the card". The region `holder` holds is leaving and is returned; it "counts as the
/// server's" still, so neither sum moves; "A region promised to it stays promised until it
/// is settled or refused" (doc; VAGUE 7); no row comes or goes; no name is given.
/// `holder` holds none: `None`, nothing changed.
pub open spec fn post_leave(pre: RegionsV, holder: HolderV, post: RegionsV, r: Option<NameV>) -> bool {
    if holds(pre, holder, StateV::Held) {
        &&& r.is_some()
        &&& exists|j: int| #![trigger pre.rows[j]]
            at(pre, r.unwrap(), StateV::Held, j) && pre.rows[j].holder == holder
        &&& post.rows == held_leaves(pre.rows, holder)
        &&& post.promised == pre.promised
        &&& post.held == pre.held
        &&& post.next == pre.next
        &&& !holds(post, holder, StateV::Held)
        &&& wf(pre) ==> wf(post)
    } else {
        r.is_none() && post == pre
    }
}

/// RULE 5: "A leaving region goes back to the driver ... when no picture in it is held any
/// more, and counts as the server's until a read of the free memory taken after that is in."
/// RULE 6: "each region is given back once, and a region is given back only from leaving."
/// `id` leaving: its row is gone (so it cannot be given back again: its name is given to no
/// other), the server's regions fall by its size, the promises do not move, every other row
/// is as it was and in its order.
/// `id` not leaving (promised, held, never given, given back before): `false`, nothing
/// changed.
pub open spec fn post_give_back(pre: RegionsV, id: NameV, post: RegionsV, r: bool) -> bool {
    if names(pre, id, StateV::Leaving) {
        exists|i: int| #![trigger pre.rows[i]]
            at(pre, id, StateV::Leaving, i) && {
                &&& r
                &&& post.rows == pre.rows.remove(i)
                &&& post.held.0 == sub0(pre.held.0, pre.rows[i].len.0)
                &&& post.promised == pre.promised
                &&& post.next == pre.next
                &&& wf(pre) ==> wf(post)
            }
    } else {
        !r && post == pre
    }
}

// ------------------------------------------------------------------------------------------
// H. `of`, `asking`: the questions
// ------------------------------------------------------------------------------------------

/// "The region `holder` holds (not one promised to it, not one that is leaving)." Some row
/// exactly when it holds one, and then that row (the only one under `wf`, RULE 6).
pub open spec fn post_of(t: RegionsV, holder: HolderV, r: Option<RegionV>) -> bool {
    &&& r.is_some() <==> holds(t, holder, StateV::Held)
    &&& r.is_some() ==> r.unwrap().holder == holder && r.unwrap().state == StateV::Held
        && exists|i: int| #![trigger t.rows[i]] 0 <= i < t.rows.len() && t.rows[i] == r.unwrap()
}

/// "Whether a region is promised to `holder`." RULE 2: "An input has one ask at a time."
pub open spec fn post_asking(t: RegionsV, holder: HolderV, r: bool) -> bool {
    r <==> holds(t, holder, StateV::Promised)
}

// ------------------------------------------------------------------------------------------
// I. `Ledger::join`: an input a reload adds (RULE 7)
// ------------------------------------------------------------------------------------------

/// View of `ledger::Input`, field by field.
pub struct InputV {
    pub kind: Kind,
    pub on_card: bool,
    pub allowed: bool,
    pub promised: Bytes,
    pub since: Ticks,
    pub need: Bytes,
    pub prio: int,
    pub leaving: bool,
}

/// View of `ledger::Ledger`: `inputs` field by field in order, `budget` as `AccountV`, and
/// `rest` every other field (`prior`, `est`, `other`, `hold`, `moved`, `quiet`, `low`) as the
/// sequence of their values: `join` may not touch any of them.
pub struct LedgerV {
    pub budget: AccountV,
    pub inputs: Seq<InputV>,
    pub rest: Seq<int>,
}

/// What the inputs hold of the account ("the budget's promises are exactly what the inputs
/// hold", SPEC on the decoders' promise).
pub open spec fn inputs_hold(s: Seq<InputV>) -> nat
    decreases s.len(),
{
    if s.len() == 0 { 0 } else { inputs_hold(s.drop_last()) + s.last().promised.0 }
}

/// RULE 7: "An input a reload adds is an input like any other: it is let onto the card by
/// the decoders' ledger when its promise fits, and then asks."
/// So after `join`: one more input, last, its index returned; it is not let on, holds no
/// promise, is not on the card and not leaving; its kind is `unknown` and its need none
/// (RULE 1: "one that has decoded no picture yet has no need"); every other input, the
/// budget and everything else are as they were. `since` and `prio` of the new input:
/// VAGUE 10. `unknown` is the view of `ledger::UNKNOWN`.
pub open spec fn post_join(pre: LedgerV, unknown: Kind, post: LedgerV, r: nat) -> bool {
    &&& r == pre.inputs.len()
    &&& post.inputs.len() == pre.inputs.len() + 1
    &&& post.inputs.drop_last() == pre.inputs
    &&& !post.inputs.last().allowed
    &&& post.inputs.last().promised.0 == 0
    &&& !post.inputs.last().on_card
    &&& !post.inputs.last().leaving
    &&& post.inputs.last().kind == unknown
    &&& post.inputs.last().need.0 == 0
    &&& post.budget == pre.budget
    &&& post.rest == pre.rest
}

/// The account is as it was: what the inputs hold does not move, so a ledger whose budget
/// is what its inputs hold stays so, and the new input asks for no region (`ask`: not let
/// on).
pub proof fn lemma_join(pre: LedgerV, unknown: Kind, post: LedgerV, r: nat)
    requires
        post_join(pre, unknown, post, r),
    ensures
        inputs_hold(post.inputs) == inputs_hold(pre.inputs),
        forall|most: Bytes, holding: Bytes, less_for: Ticks|
            ask_spec(post.inputs.last().allowed, post.inputs.last().need, most, holding, less_for) == 0,
{
}

// ------------------------------------------------------------------------------------------
// On the real signatures
// ------------------------------------------------------------------------------------------
//
// Views assumed: `Bytes(b).view() == blind::Bytes(b as nat)`; `Ticks`, `Holder`, `RegionId`
// alike; `State` to `StateV` by name; `Region::view()` field by field; `Regions::view()` =
// `RegionsV { rows: self.rows@.map_values(|x: Region| x.view()), promised: Bytes(self.promised
// as nat), held: Bytes(self.held as nat), next: NameV(self.next as nat) }`; `Budget::view()` =
// `AccountV { floor, promised }`; `Ledger::view()` as at `LedgerV`.
//
// `wf` as a precondition: the steps that subtract (`settle`, `refuse`, `give_back`) and the
// ones that keep RULE 6 need the table to be a ledger. The contracts above are total without
// it (a failed step changes nothing whatever `pre` is; the counters use `sub0`), so the
// `requires` is only what lets `wf(pre) ==> wf(post)` be used. It is discharged by induction
// if `new` and these steps are the only writers. The fields of `Regions` are `pub`: an
// unverified caller can write them. Preferred: make the fields private and `wf` a
// `#[verifier::type_invariant]`, and then every `requires` below is none.
//
//   pub fn ask(allowed: bool, need: Bytes, most: Bytes, holding: Bytes, less_for: Ticks) -> (r: Bytes)
//       ensures post_ask(allowed, need@, most@, has@, less_for@, r@)            // no requires
//   pub fn new() -> (r: Regions)
//       ensures post_new(r@), wf(r@)                                            // no requires
//   pub fn adopt(&mut self, holder: Holder, len: Bytes) -> (r: Option<RegionId>)
//       requires wf(old(self)@)
//       ensures post_adopt(old(self)@, holder@, len@, self@, view_opt(r)), wf(self@)
//   pub fn grant(&mut self, account: &Budget, waited: Bytes, free: Bytes, holder: Holder,
//                want: Bytes) -> (r: Option<RegionId>)
//       requires wf(old(self)@)
//       ensures post_grant(old(self)@, account@, waited@, free@, holder@, want@, self@,
//                          view_opt(r)), wf(self@)
//   pub fn settle(&mut self, id: RegionId) -> (r: (bool, Option<RegionId>))
//       requires wf(old(self)@)
//       ensures post_settle(old(self)@, id@, self@, (r.0, view_opt(r.1))), wf(self@)
//   pub fn refuse(&mut self, id: RegionId) -> (r: bool)
//       requires wf(old(self)@)
//       ensures post_refuse(old(self)@, id@, self@, r), wf(self@)
//   pub fn leave(&mut self, holder: Holder) -> (r: Option<RegionId>)
//       requires wf(old(self)@)
//       ensures post_leave(old(self)@, holder@, self@, view_opt(r)), wf(self@)
//   pub fn give_back(&mut self, id: RegionId) -> (r: bool)
//       requires wf(old(self)@)
//       ensures post_give_back(old(self)@, id@, self@, r), wf(self@)
//   pub fn of(&self, holder: Holder) -> (r: Option<Region>)
//       ensures post_of(self@, holder@, view_opt(r))                            // no requires
//   pub fn asking(&self, holder: Holder) -> (r: bool)
//       ensures post_asking(self@, holder@, r)                                  // no requires
//   impl Default for Regions: `default()` ensures what `new` ensures.
//   pub fn join(&mut self) -> (r: usize)
//       ensures post_join(old(self)@, Kind(UNKNOWN as nat), self@, r as nat)    // no requires
//
// At the numeric limits (the functions are total):
// - `ask`: `whole_mib_up(need)` may be above 2^64 - 1; the result is `min` with `most`, which
//   fits. The real body must not round first in `u64`.
// - `grant`: `want + promised(decoders) + promised(regions) + waited + floor` may be above
//   2^64 - 1; then no `free` holds it and the ask is not granted. No wrap, no saturation that
//   turns a sum too large into one that fits.
// - `grant`, `adopt`: a table that has given 2^32 - 1 names, or that would count more than
//   2^64 - 1 bytes in all, takes no more: `None`, nothing changed.
// - `join`: `r == old.inputs.len()`; a `Vec` of `usize::MAX` inputs cannot exist (an `Input`
//   is more than one byte), so there is no case in which it cannot list one more.
//
// ------------------------------------------------------------------------------------------
// VAGUE
// ------------------------------------------------------------------------------------------
//
// VAGUE 1. "everything promised on the card's account (to decoders and to regions)" and "in
//   the same account as the decoders' promises" (RULE 2, 3), but `grant` takes `&Budget` and
//   `Regions` has a `promised` of its own. Options: (a) the regions' promises are inside
//   `Budget::promised`; (b) the account is `Budget::promised + Regions::promised`. Taken: (b),
//   by the doc of `grant` ("what is promised to decoders") and since `&Budget` cannot be
//   written. Then the callers must add the two wherever "every promise" is meant (the
//   decoders' grant, the extent's grant, `Memory::set_promised`): not stated by these
//   signatures.
// VAGUE 2. Whether `waited` and the ledger's `hold` are the same bytes, and whether `free` is
//   to be lessened by anything before the call. Taken: `free` is the read, `waited` is given,
//   the formula is RULE 2's as written.
// VAGUE 3. A region of zero bytes. `ask` says zero is "none". Options for `grant(want = 0)`
//   and `adopt(len = 0)`: a row of no bytes, or no row. Taken: no row, `None`, nothing changed
//   (the doc of `adopt` names only "cannot name or count" as its `None`: a disagreement of
//   the reading with the doc, see the report). Also: whether a region is whole MiB. RULE 1
//   rounds the need; at start a region is "each input's share of the free memory less its
//   decoder's promise", not whole. Taken: the table does not judge it; `ask` returns whole
//   MiB or `most`. And "at least 16 MiB" (`REGION_LEAST`) is said of the start only: not
//   applied on air.
// VAGUE 4. `adopt` for a holder that holds a region already. Options: refuse; a second held
//   one (against RULE 6); the one it had leaves. Taken: the one it had leaves (RULE 4's
//   sentence), since a region the server has made must be counted as the server's.
// VAGUE 5. What the table does when its sums pass 64 bits. SPEC says of the decoders' ledger
//   "counted up to what 64 bits hold" (saturating), which loses the ledger's exactness.
//   Taken: the table never counts wrongly; `grant` and `adopt` take no region that would
//   bring promised + held above 2^64 - 1 (so `settle` always can). For `grant` this is a
//   refusal RULE 2 does not name; no card reaches it.
// VAGUE 6. Names. "given once": what when 2^32 names were given (one grant a second: 136
//   years; but a refused ask each second uses one too). Options: wrap (breaks "once"), refuse.
//   Taken: refuse, the first name 0, the name 2^32 - 1 never given.
// VAGUE 7. A promise whose holder is gone or told to leave before it is settled. RULE 5 says
//   the held region leaves; nothing says what the promised one does. The doc says it stays
//   promised. When it is settled it is held by an input that is gone: the caller must call
//   `leave` again, or it is never given back. Taken: the doc's reading for `leave`; the
//   second `leave` is a duty of the caller (not expressible here).
// VAGUE 8. An ask no better than what is held: need above `most` with a region of `most`
//   (growing), or a need that rounds up to the region's size (shrinking). Taken: no ask (it
//   would be granted, moved and given back each time for nothing).
// VAGUE 9. An input not let on, or with no need, that holds a region: asks for none (RULE 1).
//   Whether the region then leaves is the caller's `leave` ("told to leave the card"); an
//   input with a region and no need keeps it (not "needed less for long enough": it has
//   decoded nothing). Also `less_for` at least 60 s while the need is above half: taken as no
//   ask (both must hold).
// VAGUE 10. `Ledger::join`: the new input's `since` and `prio`. Not decided; not constrained.
//   Its `need` is taken as 0 and its kind as `UNKNOWN` (nothing reported yet).
// VAGUE 11. "the asks are taken in the inputs' order", "after the decoders", "once a second",
//   "a read of the free memory taken after that is in", "no picture in it is held": the
//   callers' (hub, memory thread). `grant`, `settle` and `give_back` are told, they cannot
//   check.

} // verus!
