//! The picture regions of one card on air (SPEC §13.4, "Picture regions on air"): who holds
//! which region, in which state, and what they sum to. The server's hub drives it once a
//! second (`admit`), the memory thread makes and frees what it decides.
//!
//! The public surface (types, doc comments, signatures) was committed before any body or
//! specification, and the contract in `blind_regions` was written from it and from SPEC by
//! a reader who saw nothing else. Every function here carries that contract's postcondition
//! (`blind_regions::post_*`) and Verus checks the body against it.
//!
//! The table's fields are private and its being a ledger (`blind_regions::wf`: every name
//! given once, an input at most one promised and one held region, the two sums exact and
//! within 64 bits, no region of zero bytes) is the type's invariant: no function has a
//! precondition, and no caller can break it. (The surface as first committed had public
//! fields; the contract's reader asked for this.)

#![allow(
    unused_imports,
    unused_variables,
    clippy::match_like_matches_macro,
    clippy::question_mark,
    reason = "what the proofs name is erased from the compiled code; the bodies are written as Verus reads them"
)]

use crate::blind_regions as B;
use crate::budget::Budget;
use crate::ledger::Ticks;
use vstd::prelude::*;

verus! {

/// Bytes of the card's memory. A type of its own where the regions are called: a region's
/// steps take bytes beside indices, identifiers and times.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bytes(pub u64);

/// An input, by its index in the decoders' ledger (`ledger::Ledger::inputs`): a region's
/// holder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Holder(pub usize);

/// A region's name, given once and to no other region of this table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegionId(pub u32);

/// A region's state (SPEC §13.4, "Picture regions on air", 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Granted: a promise in the card's account. The memory thread is making it, or has made
    /// it and no read of the free memory taken after that is in yet.
    Promised,
    /// The server's, and its holder's decoder may write pictures into it.
    Held,
    /// The server's still; it goes back to the driver when no picture in it is held.
    Leaving,
}

/// One region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    /// Its name.
    pub id: RegionId,
    /// The input that holds it.
    pub holder: Holder,
    /// Its size.
    pub len: Bytes,
    /// Its state.
    pub state: State,
}

/// A megabyte (2^20 bytes): regions asked for on air are whole ones.
pub const MIB: u64 = 0x10_0000;

/// For how long an input's need must have been at most half of its region before it asks
/// for a smaller one: 60 s, in 27 MHz ticks.
pub const REGION_LESS: u64 = 1_620_000_000;

/// The regions of one card.
#[derive(Debug)]
pub struct Regions {
    /// Every region that is promised, held or leaving, in the order they were granted.
    rows: Vec<Region>,
    /// What the promised regions sum to, bytes: the regions' part of the account's promises.
    promised: u64,
    /// What the held and the leaving regions sum to, bytes: what the server counts as its
    /// regions.
    held: u64,
    /// The next name.
    next: u32,
}

impl Bytes {
    /// The contract's view.
    pub open spec fn v(self) -> B::Bytes {
        B::Bytes(self.0 as nat)
    }
}

impl Holder {
    /// The contract's view.
    pub open spec fn v(self) -> B::HolderV {
        B::HolderV(self.0 as nat)
    }
}

impl RegionId {
    /// The contract's view.
    pub open spec fn v(self) -> B::NameV {
        B::NameV(self.0 as nat)
    }
}

impl State {
    /// The contract's view.
    pub open spec fn v(self) -> B::StateV {
        match self {
            State::Promised => B::StateV::Promised,
            State::Held => B::StateV::Held,
            State::Leaving => B::StateV::Leaving,
        }
    }
}

impl Region {
    /// The contract's view.
    pub open spec fn v(self) -> B::RegionV {
        B::RegionV { id: self.id.v(), holder: self.holder.v(), len: self.len.v(), state: self.state.v() }
    }
}

/// A name, if any, as the contract sees it.
pub open spec fn opt_name(r: Option<RegionId>) -> Option<B::NameV> {
    match r {
        Some(x) => Some(x.v()),
        None => None,
    }
}

/// A region, if any, as the contract sees it.
pub open spec fn opt_region(r: Option<Region>) -> Option<B::RegionV> {
    match r {
        Some(x) => Some(x.v()),
        None => None,
    }
}

/// The budget as the regions' contract sees it: the floor, and what is promised to decoders.
pub open spec fn account(b: Budget) -> B::AccountV {
    B::AccountV { floor: B::Bytes(b.floor as nat), promised: B::Bytes(b.promised as nat) }
}

/// The rows as the contract sees them.
pub open spec fn rows_v(s: Seq<Region>) -> Seq<B::RegionV> {
    Seq::new(s.len(), |i: int| s[i].v())
}

/// The view of a table of these parts (what `Regions::view` gives once it is made).
pub open spec fn mk(rows: Seq<Region>, promised: nat, held: nat, next: nat) -> B::RegionsV {
    B::RegionsV { rows: rows_v(rows), promised: B::Bytes(promised), held: B::Bytes(held), next: B::NameV(next) }
}

/// Whether two states are the same one.
fn same(a: State, b: State) -> (r: bool)
    ensures
        r == (a == b),
        r == (a.v() == b.v()),
{
    match (a, b) {
        (State::Promised, State::Promised) | (State::Held, State::Held) | (State::Leaving, State::Leaving) => true,
        _ => false,
    }
}

/// What a row counts in the sum of the promised (`p`) or of the server's (`!p`).
pub open spec fn part(x: B::RegionV, p: bool) -> nat {
    if (x.state == B::StateV::Promised) == p { x.len.0 } else { 0 }
}

proof fn lemma_sum_remove(s: Seq<B::RegionV>, i: int, p: bool)
    requires
        0 <= i < s.len(),
    ensures
        B::sum_where(s, p) == B::sum_where(s.remove(i), p) + part(s[i], p),
    decreases s.len(),
{
    if i == s.len() - 1 {
        assert(s.remove(i) =~= s.drop_last());
    } else {
        lemma_sum_remove(s.drop_last(), i, p);
        assert(s.remove(i).drop_last() =~= s.drop_last().remove(i));
        assert(s.remove(i).last() == s.last());
    }
}

proof fn lemma_sum_update(s: Seq<B::RegionV>, i: int, x: B::RegionV, p: bool)
    requires
        0 <= i < s.len(),
    ensures
        B::sum_where(s.update(i, x), p) + part(s[i], p) == B::sum_where(s, p) + part(x, p),
    decreases s.len(),
{
    if i == s.len() - 1 {
        assert(s.update(i, x).drop_last() =~= s.drop_last());
    } else {
        lemma_sum_update(s.drop_last(), i, x, p);
        assert(s.update(i, x).drop_last() =~= s.drop_last().update(i, x));
        assert(s.update(i, x).last() == s.last());
    }
}

/// A region that is held and one that is leaving count alike: the move changes no sum.
proof fn lemma_sum_leaves(s: Seq<B::RegionV>, h: B::HolderV, p: bool)
    ensures
        B::sum_where(B::held_leaves(s, h), p) == B::sum_where(s, p),
    decreases s.len(),
{
    if s.len() > 0 {
        lemma_sum_leaves(s.drop_last(), h, p);
        assert(B::held_leaves(s, h).drop_last() =~= B::held_leaves(s.drop_last(), h));
    }
}

/// No row counts more than the sum it is in.
proof fn lemma_sum_holds(s: Seq<B::RegionV>, i: int, p: bool)
    requires
        0 <= i < s.len(),
    ensures
        part(s[i], p) <= B::sum_where(s, p),
{
    lemma_sum_remove(s, i, p);
}

/// What an input asks for (SPEC §13.4, "Picture regions on air", 1 and 5): the size of the
/// region it asks for, or zero bytes when it asks for none.
///
/// `allowed`: the input is let onto the card. `need`: what its decoded pictures need
/// (`admit::region_need`; zero while it has decoded none). `most`: the largest region the
/// configuration allows (`[tuning.decode] decode_pool_mib`). `has`: the region it holds
/// (zero: none). `less_for`: for how long, without a break, its need has been at most half
/// of the region it holds.
pub fn ask(allowed: bool, need: Bytes, most: Bytes, has: Bytes, less_for: Ticks) -> (r: Bytes)
    ensures
        B::post_ask(allowed, need.v(), most.v(), has.v(), B::Ticks(less_for.0 as nat), r.v()),
{
    if !allowed || need.0 == 0 {
        return Bytes(0);
    }
    // the need in whole MiB, at most `most` (a need whose round-up passes 64 bits: `most`)
    let over = need.0 % MIB;
    let t = if over == 0 {
        if need.0 <= most.0 { need.0 } else { most.0 }
    } else {
        let base = need.0 - over;
        if base > u64::MAX - MIB {
            most.0
        } else if base + MIB <= most.0 {
            base + MIB
        } else {
            most.0
        }
    };
    assert(t as nat == B::target(need.v(), most.v()));
    if has.0 == 0 {
        Bytes(t)
    } else if has.0 < need.0 {
        if t > has.0 { Bytes(t) } else { Bytes(0) }
    } else if need.0 <= has.0 / 2 && less_for.0 >= REGION_LESS {
        if t < has.0 { Bytes(t) } else { Bytes(0) }
    } else {
        Bytes(0)
    }
}

impl Regions {
    /// The table as the contract sees it.
    pub closed spec fn view(&self) -> B::RegionsV {
        B::RegionsV {
            rows: rows_v(self.rows@),
            promised: B::Bytes(self.promised as nat),
            held: B::Bytes(self.held as nat),
            next: B::NameV(self.next as nat),
        }
    }

    /// The table is a ledger, always (`blind_regions::wf`).
    #[verifier::type_invariant]
    spec fn inv(self) -> bool {
        B::wf(self.view())
    }

    /// What every function may rely on and every function keeps.
    pub proof fn is_ledger(tracked &self)
        ensures
            B::wf(self.view()),
    {
        use_type_invariant(self);
    }

    /// No region.
    pub fn new() -> (r: Regions)
        ensures
            B::post_new(r.view()),
    {
        let r = Regions { rows: Vec::new(), promised: 0, held: 0, next: 0 };
        proof {
            assert(rows_v(r.rows@) =~= Seq::<B::RegionV>::empty());
            B::lemma_new_wf(r.view());
        }
        r
    }

    /// The row named `id` in state `state`, if there is one.
    fn find(&self, id: RegionId, state: State) -> (r: Option<usize>)
        ensures
            match r {
                Some(i) => B::at(self.view(), id.v(), state.v(), i as int),
                None => !B::names(self.view(), id.v(), state.v()),
            },
    {
        let mut i = 0;
        while i < self.rows.len()
            invariant
                i <= self.rows.len(),
                forall|k: int| #![trigger self.view().rows[k]] 0 <= k < i ==> !B::at(self.view(), id.v(), state.v(), k),
            decreases self.rows.len() - i,
        {
            let x = &self.rows[i];
            if x.id.0 == id.0 && same(x.state, state) {
                assert(self.view().rows[i as int] == self.rows@[i as int].v());
                return Some(i);
            }
            assert(self.view().rows[i as int] == self.rows@[i as int].v());
            i += 1;
        }
        None
    }

    /// The row of `holder` in state `state` (held or promised: at most one), if there is one.
    fn find_of(&self, holder: Holder, state: State) -> (r: Option<usize>)
        ensures
            match r {
                Some(i) => 0 <= i < self.rows@.len() && self.rows@[i as int].holder == holder
                    && self.rows@[i as int].state == state,
                None => !B::holds(self.view(), holder.v(), state.v()),
            },
    {
        let mut i = 0;
        while i < self.rows.len()
            invariant
                i <= self.rows.len(),
                forall|k: int| #![trigger self.view().rows[k]]
                    0 <= k < i ==> !(self.view().rows[k].holder == holder.v() && self.view().rows[k].state
                        == state.v()),
            decreases self.rows.len() - i,
        {
            let x = &self.rows[i];
            assert(self.view().rows[i as int] == self.rows@[i as int].v());
            if x.holder.0 == holder.0 && same(x.state, state) {
                return Some(i);
            }
            i += 1;
        }
        None
    }

    /// A region of `len` bytes that the server made before the first tick for `holder`
    /// (SPEC §13.4, "Picture regions on air", 7): held from now, and a region `holder` held
    /// is leaving. `None`: it is no region (zero bytes) or the table cannot name or count
    /// it, and nothing changed.
    pub fn adopt(&mut self, holder: Holder, len: Bytes) -> (r: Option<RegionId>)
        ensures
            B::post_adopt(old(self).view(), holder.v(), len.v(), final(self).view(), opt_name(r)),
    {
        proof {
            use_type_invariant(&*self);
        }
        if len.0 == 0 || self.next == u32::MAX || len.0 > u64::MAX - self.promised - self.held {
            return None;
        }
        let ghost pre = self.view();
        let mut rows = self.take_rows_leaving(holder);
        let id = RegionId(self.next);
        let x = Region { id, holder, len, state: State::Held };
        let ghost mid = rows_v(rows@);
        rows.push(x);
        let ghost post = mk(rows@, self.promised as nat, (self.held + len.0) as nat, (self.next + 1) as nat);
        proof {
            assert(post.rows =~= mid.push(x.v()));
            B::lemma_sum_push(mid, x.v(), true);
            B::lemma_sum_push(mid, x.v(), false);
            lemma_sum_leaves(pre.rows, holder.v(), true);
            lemma_sum_leaves(pre.rows, holder.v(), false);
            assert(B::named_once(post));
            assert(B::one_each(post)) by {
                assert forall|i: int, j: int| #![trigger post.rows[i], post.rows[j]]
                    0 <= i < post.rows.len() && 0 <= j < post.rows.len() && post.rows[i].holder
                        == post.rows[j].holder && post.rows[i].state == post.rows[j].state
                        && post.rows[i].state != B::StateV::Leaving implies i == j by {
                    if i < mid.len() && j < mid.len() {
                        assert(pre.rows[i].holder == pre.rows[j].holder);
                    }
                }
            }
            assert(B::no_empty(post));
            assert(B::wf(post));
        }
        *self = Regions { rows, promised: self.promised, held: self.held + len.0, next: self.next + 1 };
        Some(id)
    }

    /// The rows, with the one `holder` held now leaving (the table itself is not changed).
    fn take_rows_leaving(&self, holder: Holder) -> (rows: Vec<Region>)
        ensures
            rows_v(rows@) == B::held_leaves(self.view().rows, holder.v()),
            rows@.len() == self.rows@.len(),
    {
        let mut rows: Vec<Region> = Vec::new();
        let mut i = 0;
        while i < self.rows.len()
            invariant
                i <= self.rows.len(),
                rows@.len() == i,
                forall|k: int| #![trigger rows@[k]]
                    0 <= k < i ==> rows@[k].v() == B::held_leaves(self.view().rows, holder.v())[k],
            decreases self.rows.len() - i,
        {
            let x = self.rows[i];
            assert(self.view().rows[i as int] == self.rows@[i as int].v());
            if x.holder.0 == holder.0 && same(x.state, State::Held) {
                rows.push(Region { id: x.id, holder: x.holder, len: x.len, state: State::Leaving });
            } else {
                rows.push(x);
            }
            i += 1;
        }
        assert(rows_v(rows@) =~= B::held_leaves(self.view().rows, holder.v()));
        rows
    }

    /// `holder` asks for a region of `want` bytes, with `free` bytes just read as free,
    /// `account` the card's account as the decoders' ledger has it (its floor, and what is
    /// promised to decoders), and `waited` what a session's extent waits for (SPEC §13.4,
    /// "Picture regions on air", 2 and 3). Granted: the region's name, the region promised
    /// to `holder`. Not granted (no room, zero bytes, a region promised to `holder` already,
    /// or a table that cannot name or count one more): `None`, and nothing changed.
    pub fn grant(
        &mut self,
        account: &Budget,
        waited: Bytes,
        free: Bytes,
        holder: Holder,
        want: Bytes,
    ) -> (r: Option<RegionId>)
        ensures
            B::post_grant(
                old(self).view(),
                self::account(*account),
                waited.v(),
                free.v(),
                holder.v(),
                want.v(),
                final(self).view(),
                opt_name(r),
            ),
    {
        proof {
            use_type_invariant(&*self);
        }
        if want.0 == 0 || self.next == u32::MAX || want.0 > u64::MAX - self.promised - self.held {
            return None;
        }
        // (five 64-bit numbers: counted in 128 bits, so a sum too large is not one that fits)
        let beside = want.0 as u128 + account.promised as u128 + self.promised as u128 + waited.0 as u128
            + account.floor as u128;
        if (free.0 as u128) < beside {
            return None;
        }
        if self.find_of(holder, State::Promised).is_some() {
            proof {
                let i = self.find_of_witness(holder, State::Promised);
            }
            return None;
        }
        let ghost pre = self.view();
        let id = RegionId(self.next);
        let x = Region { id, holder, len: want, state: State::Promised };
        let mut rows = self.take_rows();
        rows.push(x);
        let ghost post = mk(rows@, (self.promised + want.0) as nat, self.held as nat, (self.next + 1) as nat);
        proof {
            assert(post.rows =~= pre.rows.push(x.v()));
            assert(post == B::granted(pre, holder.v(), want.v()));
            B::lemma_grant(pre, self::account(*account), waited.v(), free.v(), holder.v(), want.v());
        }
        *self = Regions { rows, promised: self.promised + want.0, held: self.held, next: self.next + 1 };
        Some(id)
    }

    /// A row of `holder` in `state` is a witness of `holds`.
    proof fn find_of_witness(&self, holder: Holder, state: State) -> (i: int)
        requires
            exists|k: int| 0 <= k < self.rows@.len() && self.rows@[k].holder == holder && self.rows@[k].state == state,
        ensures
            B::holds(self.view(), holder.v(), state.v()),
    {
        let k = choose|k: int| 0 <= k < self.rows@.len() && self.rows@[k].holder == holder && self.rows@[k].state == state;
        assert(self.view().rows[k] == self.rows@[k].v());
        k
    }

    /// The rows, copied.
    fn take_rows(&self) -> (rows: Vec<Region>)
        ensures
            rows@ == self.rows@,
    {
        let mut rows: Vec<Region> = Vec::new();
        let mut i = 0;
        while i < self.rows.len()
            invariant
                i <= self.rows.len(),
                rows@ == self.rows@.subrange(0, i as int),
            decreases self.rows.len() - i,
        {
            rows.push(self.rows[i]);
            assert(rows@ =~= self.rows@.subrange(0, i + 1));
            i += 1;
        }
        assert(self.rows@.subrange(0, self.rows@.len() as int) =~= self.rows@);
        rows
    }

    /// The memory thread has made the promised region `id`, and a read of the free memory
    /// taken after that is in: its promise ends, it is held, and the region its holder held
    /// until now is leaving (SPEC §13.4, "Picture regions on air", 3 and 4). Returns `true`
    /// and the region that is leaving by this, if any. `false` (and `None`): `id` is not a
    /// promised region, and nothing changed.
    pub fn settle(&mut self, id: RegionId) -> (r: (bool, Option<RegionId>))
        ensures
            B::post_settle(old(self).view(), id.v(), final(self).view(), (r.0, opt_name(r.1))),
    {
        proof {
            use_type_invariant(&*self);
        }
        let Some(i) = self.find(id, State::Promised) else {
            return (false, None);
        };
        let ghost pre = self.view();
        let x = self.rows[i];
        let holder = x.holder;
        let was = self.find_of(holder, State::Held);
        let left = match was {
            Some(j) => Some(self.rows[j].id),
            None => None,
        };
        let mut rows = self.take_rows_leaving(holder);
        let y = Region { id: x.id, holder, len: x.len, state: State::Held };
        let ghost mid = rows_v(rows@);
        rows.set(i, y);
        proof {
            assert(pre.rows[i as int] == x.v());
            lemma_sum_holds(pre.rows, i as int, true);
        }
        let ghost post = mk(
            rows@,
            (self.promised - x.len.0) as nat,
            (self.held + x.len.0) as nat,
            self.next as nat,
        );
        proof {
            let h = holder.v();
            assert(mid == B::held_leaves(pre.rows, h));
            assert(mid[i as int] == pre.rows[i as int]);
            assert(post.rows =~= mid.update(i as int, y.v()));
            assert(y.v() == B::with_state(pre.rows[i as int], B::StateV::Held));
            lemma_sum_leaves(pre.rows, h, true);
            lemma_sum_leaves(pre.rows, h, false);
            lemma_sum_update(mid, i as int, y.v(), true);
            lemma_sum_update(mid, i as int, y.v(), false);
            assert(B::sums(post));
            assert(B::named_once(post)) by {
                assert forall|a: int, b: int| #![trigger post.rows[a], post.rows[b]]
                    0 <= a < post.rows.len() && 0 <= b < post.rows.len() && post.rows[a].id
                        == post.rows[b].id implies a == b by {
                    assert(post.rows[a].id == pre.rows[a].id);
                    assert(post.rows[b].id == pre.rows[b].id);
                }
                assert forall|a: int| #![trigger post.rows[a]] 0 <= a < post.rows.len() implies post.rows[a].id.0
                    < post.next.0 by {
                    assert(post.rows[a].id == pre.rows[a].id);
                }
            }
            assert(B::one_each(post)) by {
                assert forall|a: int, b: int| #![trigger post.rows[a], post.rows[b]]
                    0 <= a < post.rows.len() && 0 <= b < post.rows.len() && post.rows[a].holder
                        == post.rows[b].holder && post.rows[a].state == post.rows[b].state
                        && post.rows[a].state != B::StateV::Leaving implies a == b by {
                    assert(post.rows[a].holder == pre.rows[a].holder);
                    assert(post.rows[b].holder == pre.rows[b].holder);
                    if a != i && b != i {
                        assert(pre.rows[a].state == pre.rows[b].state);
                    } else if a == i && b != i {
                        // (the holder's other rows are promised no more than this one, and
                        // the one it held is leaving)
                        assert(pre.rows[b].holder == h);
                    } else if b == i && a != i {
                        assert(pre.rows[a].holder == h);
                    }
                }
            }
            assert(B::no_empty(post)) by {
                assert forall|a: int| #![trigger post.rows[a]] 0 <= a < post.rows.len() implies post.rows[a].len.0
                    > 0 by {
                    assert(post.rows[a].len == pre.rows[a].len);
                }
            }
            assert(B::wf(post));
            assert(!B::names(post, id.v(), B::StateV::Promised)) by {
                assert forall|a: int| #![trigger post.rows[a]] 0 <= a < post.rows.len() implies !(post.rows[a].id
                    == id.v() && post.rows[a].state == B::StateV::Promised) by {
                    assert(post.rows[a].id == pre.rows[a].id);
                    if a != i && post.rows[a].id == id.v() {
                        assert(pre.rows[a].id == pre.rows[i as int].id);
                    }
                }
            }
            match was {
                Some(j) => {
                    assert(pre.rows[j as int] == self.rows@[j as int].v());
                    assert(B::at(pre, self.rows@[j as int].id.v(), B::StateV::Held, j as int));
                    assert(B::holds(pre, h, B::StateV::Held));
                },
                None => {},
            }
            assert(B::at(pre, id.v(), B::StateV::Promised, i as int));
        }
        *self = Regions { rows, promised: self.promised - x.len.0, held: self.held + x.len.0, next: self.next };
        (true, left)
    }

    /// The rows without row `i`.
    fn take_rows_without(&self, i: usize) -> (rows: Vec<Region>)
        requires
            i < self.rows@.len(),
        ensures
            rows@ == self.rows@.remove(i as int),
    {
        let mut rows: Vec<Region> = Vec::new();
        let mut k = 0;
        while k < self.rows.len()
            invariant
                k <= self.rows.len(),
                i < self.rows@.len(),
                k <= i ==> rows@ == self.rows@.subrange(0, k as int),
                k > i ==> rows@ == self.rows@.subrange(0, i as int) + self.rows@.subrange(i + 1, k as int),
            decreases self.rows.len() - k,
        {
            if k != i {
                rows.push(self.rows[k]);
            }
            proof {
                if k < i {
                    assert(rows@ =~= self.rows@.subrange(0, k + 1));
                } else if k == i {
                    assert(rows@ =~= self.rows@.subrange(0, i as int) + self.rows@.subrange(i + 1, k + 1));
                } else {
                    assert(rows@ =~= self.rows@.subrange(0, i as int) + self.rows@.subrange(i + 1, k + 1));
                }
            }
            k += 1;
        }
        assert(rows@ =~= self.rows@.remove(i as int));
        rows
    }

    /// The table without row `i`, which is in state `state`: what `refuse` and `give_back`
    /// leave. The sum the row was in falls by its size.
    fn without(&self, i: usize, promised: bool) -> (t: Regions)
        requires
            i < self.rows@.len(),
            (self.rows@[i as int].state == State::Promised) == promised,
        ensures
            t.view().rows == self.view().rows.remove(i as int),
            t.view().next == self.view().next,
            promised ==> t.view().promised.0 == B::sub0(self.view().promised.0, self.view().rows[i as int].len.0)
                && t.view().held == self.view().held,
            !promised ==> t.view().held.0 == B::sub0(self.view().held.0, self.view().rows[i as int].len.0)
                && t.view().promised == self.view().promised,
            B::wf(t.view()),
    {
        proof {
            use_type_invariant(self);
        }
        let ghost pre = self.view();
        let x = self.rows[i];
        proof {
            assert(pre.rows[i as int] == x.v());
            lemma_sum_holds(pre.rows, i as int, true);
            lemma_sum_holds(pre.rows, i as int, false);
            lemma_sum_remove(pre.rows, i as int, true);
            lemma_sum_remove(pre.rows, i as int, false);
        }
        let rows = self.take_rows_without(i);
        let (p2, h2) = if promised {
            (self.promised - x.len.0, self.held)
        } else {
            (self.promised, self.held - x.len.0)
        };
        let ghost post = mk(rows@, p2 as nat, h2 as nat, self.next as nat);
        proof {
            assert(post.rows =~= pre.rows.remove(i as int));
            assert forall|a: int| 0 <= a < post.rows.len() implies #[trigger] post.rows[a] == pre.rows[if a < i {
                a
            } else {
                a + 1
            }] by {}
            assert(B::named_once(post)) by {
                assert forall|a: int, b: int| #![trigger post.rows[a], post.rows[b]]
                    0 <= a < post.rows.len() && 0 <= b < post.rows.len() && post.rows[a].id
                        == post.rows[b].id implies a == b by {
                    let a2 = if a < i { a } else { a + 1 };
                    let b2 = if b < i { b } else { b + 1 };
                    assert(pre.rows[a2].id == pre.rows[b2].id);
                }
                assert forall|a: int| #![trigger post.rows[a]] 0 <= a < post.rows.len() implies post.rows[a].id.0
                    < post.next.0 by {
                    let a2 = if a < i { a } else { a + 1 };
                    assert(pre.rows[a2].id.0 < pre.next.0);
                }
            }
            assert(B::one_each(post)) by {
                assert forall|a: int, b: int| #![trigger post.rows[a], post.rows[b]]
                    0 <= a < post.rows.len() && 0 <= b < post.rows.len() && post.rows[a].holder
                        == post.rows[b].holder && post.rows[a].state == post.rows[b].state
                        && post.rows[a].state != B::StateV::Leaving implies a == b by {
                    let a2 = if a < i { a } else { a + 1 };
                    let b2 = if b < i { b } else { b + 1 };
                    assert(pre.rows[a2].holder == pre.rows[b2].holder);
                }
            }
            assert(B::no_empty(post)) by {
                assert forall|a: int| #![trigger post.rows[a]] 0 <= a < post.rows.len() implies post.rows[a].len.0
                    > 0 by {
                    let a2 = if a < i { a } else { a + 1 };
                    assert(pre.rows[a2].len.0 > 0);
                }
            }
            assert(B::wf(post));
        }
        Regions { rows, promised: p2, held: h2, next: self.next }
    }

    /// The driver refused to make the promised region `id`: its promise ends and nothing is
    /// held (SPEC §13.4, "Picture regions on air", 3). `false`: `id` is not a promised
    /// region, and nothing changed.
    pub fn refuse(&mut self, id: RegionId) -> (r: bool)
        ensures
            B::post_refuse(old(self).view(), id.v(), final(self).view(), r),
    {
        proof {
            use_type_invariant(&*self);
        }
        let Some(i) = self.find(id, State::Promised) else {
            return false;
        };
        let ghost pre = self.view();
        proof {
            assert(pre.rows[i as int] == self.rows@[i as int].v());
        }
        let t = self.without(i, true);
        proof {
            let post = t.view();
            let h = pre.rows[i as int].holder;
            assert(!B::holds(post, h, B::StateV::Promised)) by {
                assert forall|a: int| #![trigger post.rows[a]] 0 <= a < post.rows.len() implies !(post.rows[a].holder
                    == h && post.rows[a].state == B::StateV::Promised) by {
                    let a2 = if a < i { a } else { a + 1 };
                    assert(post.rows[a] == pre.rows[a2]);
                    if pre.rows[a2].holder == h && pre.rows[a2].state == B::StateV::Promised {
                        assert(pre.rows[a2].state == pre.rows[i as int].state);
                    }
                }
            }
        }
        *self = t;
        true
    }

    /// `holder` is gone or is told to leave the card: the region it holds is leaving (SPEC
    /// §13.4, "Picture regions on air", 5). Returns that region, if it held one. A region
    /// promised to it stays promised until it is settled or refused.
    pub fn leave(&mut self, holder: Holder) -> (r: Option<RegionId>)
        ensures
            B::post_leave(old(self).view(), holder.v(), final(self).view(), opt_name(r)),
    {
        proof {
            use_type_invariant(&*self);
        }
        let Some(j) = self.find_of(holder, State::Held) else {
            return None;
        };
        let ghost pre = self.view();
        let id = self.rows[j].id;
        let rows = self.take_rows_leaving(holder);
        let ghost post = mk(rows@, self.promised as nat, self.held as nat, self.next as nat);
        proof {
            let h = holder.v();
            assert(pre.rows[j as int] == self.rows@[j as int].v());
            assert(B::at(pre, id.v(), B::StateV::Held, j as int));
            assert(B::holds(pre, h, B::StateV::Held));
            assert(post.rows == B::held_leaves(pre.rows, h));
            lemma_sum_leaves(pre.rows, h, true);
            lemma_sum_leaves(pre.rows, h, false);
            assert(B::named_once(post));
            assert(B::one_each(post)) by {
                assert forall|a: int, b: int| #![trigger post.rows[a], post.rows[b]]
                    0 <= a < post.rows.len() && 0 <= b < post.rows.len() && post.rows[a].holder
                        == post.rows[b].holder && post.rows[a].state == post.rows[b].state
                        && post.rows[a].state != B::StateV::Leaving implies a == b by {
                    assert(pre.rows[a].holder == pre.rows[b].holder);
                }
            }
            assert(B::no_empty(post));
            assert(!B::holds(post, h, B::StateV::Held));
            assert(B::wf(post));
        }
        *self = Regions { rows, promised: self.promised, held: self.held, next: self.next };
        Some(id)
    }

    /// The leaving region `id` has gone back to the driver, no picture in it being held,
    /// and a read of the free memory taken after that is in: it is no longer the server's
    /// (SPEC §13.4, "Picture regions on air", 5). `false`: `id` is not a leaving region,
    /// and nothing changed.
    pub fn give_back(&mut self, id: RegionId) -> (r: bool)
        ensures
            B::post_give_back(old(self).view(), id.v(), final(self).view(), r),
    {
        proof {
            use_type_invariant(&*self);
        }
        let Some(i) = self.find(id, State::Leaving) else {
            return false;
        };
        proof {
            assert(self.view().rows[i as int] == self.rows@[i as int].v());
        }
        let t = self.without(i, false);
        *self = t;
        true
    }

    /// The region `holder` holds (not one promised to it, not one that is leaving).
    pub fn of(&self, holder: Holder) -> (r: Option<Region>)
        ensures
            B::post_of(self.view(), holder.v(), opt_region(r)),
    {
        match self.find_of(holder, State::Held) {
            Some(i) => {
                let x = self.rows[i];
                proof {
                    assert(self.view().rows[i as int] == x.v());
                }
                Some(x)
            },
            None => None,
        }
    }

    /// Whether a region is promised to `holder`.
    pub fn asking(&self, holder: Holder) -> (r: bool)
        ensures
            B::post_asking(self.view(), holder.v(), r),
    {
        match self.find_of(holder, State::Promised) {
            Some(i) => {
                proof {
                    assert(self.view().rows[i as int] == self.rows@[i as int].v());
                }
                true
            },
            None => false,
        }
    }

    /// What the promised regions sum to: the regions' part of the account's promises. A
    /// decoder and an extent are granted beside it (the caller adds it to what the
    /// decoders' ledger counts as promised and as waited for).
    pub fn promised(&self) -> (r: Bytes)
        ensures
            r.v() == self.view().promised,
    {
        Bytes(self.promised)
    }

    /// Everything promised on the card's account: to decoders (`decoders`, the budget of
    /// the decoders' ledger) and to regions (SPEC §13.4, "Picture regions on air", 2:
    /// "everything promised on the card's account (to decoders and to regions)";
    /// `blind_regions::account_promised`). What an extent the server takes is granted
    /// beside. A sum past 64 bits is the most 64 bits hold (no card has it; nothing is
    /// granted beside it).
    pub fn account_promised(&self, decoders: &Budget) -> (r: Bytes)
        ensures
            r.0 as nat == B::min(
                B::u64_max(),
                B::account_promised(account(*decoders), self.view()),
            ),
    {
        Bytes(decoders.promised.saturating_add(self.promised))
    }

    /// What decoders are held back by: what a session's extent waits for and what is
    /// promised to regions (SPEC §13.4, "Picture regions on air", 2 and 3: the granted
    /// bytes are the input's "in the same account as the decoders' promises (an extent and
    /// a decoder are granted beside them)"). A sum past 64 bits is the most 64 bits hold.
    pub fn held_back(&self, waited: Bytes) -> (r: Bytes)
        ensures
            r.0 as nat == B::min(B::u64_max(), waited.0 as nat + self.view().promised.0),
    {
        Bytes(waited.0.saturating_add(self.promised))
    }

    /// What the held and the leaving regions sum to: what the server counts as its regions.
    pub fn held(&self) -> (r: Bytes)
        ensures
            r.v() == self.view().held,
    {
        Bytes(self.held)
    }

    /// Every region, in the order they were granted.
    pub fn rows(&self) -> (r: &[Region])
        ensures
            rows_v(r@) == self.view().rows,
    {
        self.rows.as_slice()
    }
}

} // verus!

impl Default for Regions {
    fn default() -> Self {
        Self::new()
    }
}
