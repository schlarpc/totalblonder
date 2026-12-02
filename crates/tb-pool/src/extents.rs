//! The extents of the encoder's device memory and who holds each slot of them (SPEC §13.4).
//!
//! The memory is a row of **extents** of one size, each a driver allocation of its own that
//! is *mapped* (it exists) or not. A mapped extent is formatted for one **kind** (the batch of
//! one format: `q` equal slots, `q` the kind's quantum) or for none. A **session** holds one
//! slot. Nothing here knows a byte: where an extent lies is [`extent_range`], what a slot of
//! a kind is made of is the encoder's layout.
//!
//! The steps of the machine, each a function below:
//!
//! | Step | What it does |
//! |---|---|
//! | [`Pool::map`], [`Pool::unmap`] | an extent's memory was obtained from the driver, or is about to be given back (only an extent that holds nothing) |
//! | [`Pool::take`] | a session gets a slot: a free one of an extent of its kind, else an extent that holds nothing becomes one of its kind |
//! | [`Pool::give`] | a session's slot is free again |
//! | [`Pool::plan_move`] | the next move that empties an extent of a kind, if the kind's free slots are worth an extent |
//! | [`Pool::begin_move`] | the destination slot is reserved (*arriving*): nobody else gets it, nobody reads it |
//! | [`Pool::note_copied`] | the device copied the source slot's contents to the destination |
//! | [`Pool::wrote`] | a session's contents changed where it is held (a tick coded a picture): a copy made before is stale |
//! | [`Pool::commit`] | the session is held at the destination, the source is free; only after a copy that is not stale |
//! | [`Pool::abort`] | the destination is free again, the session stays where it was |
//!
//! Proven, for every sequence of steps from [`Pool::new`] ([`wf`] holds throughout):
//!
//! - **One place.** A session is held in one slot at most, and besides that in at most the
//!   one arriving slot of the move in flight. A slot holds one session at most. Every step
//!   but `give`, `commit` and `abort` leaves every occupied slot as it was ([`kept`]).
//! - **Contents.** The ghost map `mem` is what each slot contains. Only `wrote` changes what
//!   a held slot contains; `commit` makes the destination the session's slot only when it
//!   contains what the source contains, so a session's contents are the same before and after
//!   a move, and a reader of held slots never reads a slot that is being filled.
//! - **No refusal with room** ([`has_room`]). `take` is refused only when no extent of the
//!   kind has a free slot and no mapped extent holds nothing; [`Pool::can_take`] says the
//!   same beforehand, so what admission is told and what `take` does are one statement.
//! - **No loss by scattering** ([`slack`]). When `plan_move` has no move for a kind
//!   ([`MovePlan::Tidy`]), the free slots in the kind's occupied extents are fewer than its
//!   quantum: less than one extent's worth is tied up per kind. Otherwise it gives a move
//!   that `begin_move` accepts, out of an occupied extent with the fewest sessions of the
//!   kind into another occupied one.
//! - **A move ends.** With a move in flight, `abort` always succeeds and `commit` succeeds
//!   after `note_copied` with no `wrote` of the source in between; either leaves no move in
//!   flight and the session held in exactly one slot.
//!
//! - **An extent is emptied in fewer moves than the quantum** ([`lemma_source_again`]): the
//!   source `plan_move` takes holds fewer sessions than the quantum, a committed move
//!   leaves it one fewer, and until it holds none it is the source `plan_move` takes again.
//!   (The induction over the moves is the reader's: the lemma is its step. The test
//!   `consolidation_empties_an_extent_in_fewer_moves_than_the_quantum` runs it.)

#![allow(
    clippy::ptr_arg,
    clippy::collapsible_if,
    clippy::single_match,
    clippy::manual_map,
    reason = "the forms the verifier takes: vectors with their views, plain conditions and matches"
)]

use vstd::prelude::*;

use crate::NONE;

verus! {

/// One slot of an extent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    /// The session in it, or [`NONE`]: free.
    pub sess: u32,
    /// The session is arriving: the slot is the destination of the move in flight and does
    /// not hold the session's contents yet.
    pub arriving: bool,
}

/// One extent.
#[derive(Debug)]
pub struct Extent {
    /// The driver allocation exists.
    pub mapped: bool,
    /// The kind it is formatted for, or [`NONE`].
    pub kind: u32,
    /// Its slots: the kind's quantum of them, none without a kind.
    pub slots: Vec<Slot>,
}

/// A slot's place: the extent and the slot in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    /// The extent.
    pub ext: usize,
    /// The slot in it.
    pub slot: usize,
}

/// The move in flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Moving {
    /// Where the session is held.
    pub from: Place,
    /// Its arriving slot.
    pub to: Place,
    /// The session.
    pub sess: u32,
    /// The destination contains what the source contains.
    pub copied: bool,
}

/// What [`Pool::plan_move`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MovePlan {
    /// A move is in flight: finish it first.
    Busy,
    /// Nothing to gain: the kind's free slots are fewer than its quantum.
    Tidy,
    /// Move the session in the first place to the second.
    Move(Place, Place),
}

/// The extents and the move in flight.
pub struct Pool {
    /// The extents, by index.
    pub ext: Vec<Extent>,
    /// The move in flight.
    pub moving: Option<Moving>,
    /// What each slot contains (extent, slot): the model's picture of the device, for the
    /// proofs only.
    pub mem: Ghost<Map<(int, int), int>>,
}

/// `(i, a)` names a slot.
pub open spec fn inb(e: Seq<Extent>, i: int, a: int) -> bool {
    0 <= i < e.len() && 0 <= a < e[i].slots@.len()
}

/// No slot of the extent is occupied.
pub open spec fn empty_slots(s: Seq<Slot>) -> bool {
    forall|a: int| 0 <= a < s.len() ==> (#[trigger] s[a]).sess == NONE
}

/// Session `sess` is in some slot (held or arriving).
pub open spec fn present(e: Seq<Extent>, sess: u32) -> bool {
    exists|i: int, a: int| inb(e, i, a) && (#[trigger] e[i].slots@[a]).sess == sess
}

/// A session of `kind` can be placed: a free slot of an extent of the kind, or a mapped
/// extent that holds nothing.
pub open spec fn has_room(e: Seq<Extent>, kind: u32) -> bool {
    ||| exists|i: int, a: int|
        inb(e, i, a) && e[i].kind == kind && (#[trigger] e[i].slots@[a]).sess == NONE
    ||| exists|i: int| 0 <= i < e.len() && (#[trigger] e[i]).mapped && empty_slots(e[i].slots@)
}

/// An extent of `kind` has a free slot.
pub open spec fn has_slot(e: Seq<Extent>, kind: u32) -> bool {
    exists|i: int, a: int| inb(e, i, a) && e[i].kind == kind && (#[trigger] e[i].slots@[a]).sess == NONE
}

/// Every occupied slot of `e0` is the same slot in `e1`, in an extent of the same kind.
pub open spec fn kept(e0: Seq<Extent>, e1: Seq<Extent>) -> bool {
    forall|i: int, a: int|
        inb(e0, i, a) && (#[trigger] e0[i].slots@[a]).sess != NONE ==> inb(e1, i, a)
            && e1[i].slots@[a] == e0[i].slots@[a] && e1[i].kind == e0[i].kind
}

/// The session held at `from` can move to `to`: a free slot of another extent of the kind.
pub open spec fn movable(e: Seq<Extent>, from: Place, to: Place) -> bool {
    &&& inb(e, from.ext as int, from.slot as int)
    &&& inb(e, to.ext as int, to.slot as int)
    &&& from.ext != to.ext
    &&& e[from.ext as int].kind == e[to.ext as int].kind
    &&& e[from.ext as int].slots@[from.slot as int].sess != NONE
    &&& !e[from.ext as int].slots@[from.slot as int].arriving
    &&& e[to.ext as int].slots@[to.slot as int].sess == NONE
}

/// The key of a place in the map of contents.
pub open spec fn key(p: Place) -> (int, int) {
    (p.ext as int, p.slot as int)
}

/// What holds of the move in flight.
pub open spec fn move_wf(e: Seq<Extent>, m: Moving, mem: Map<(int, int), int>) -> bool {
    &&& inb(e, m.from.ext as int, m.from.slot as int)
    &&& inb(e, m.to.ext as int, m.to.slot as int)
    &&& m.from.ext != m.to.ext
    &&& m.sess != NONE
    &&& e[m.from.ext as int].slots@[m.from.slot as int] == (Slot { sess: m.sess, arriving: false })
    &&& e[m.to.ext as int].slots@[m.to.slot as int] == (Slot { sess: m.sess, arriving: true })
    &&& e[m.from.ext as int].kind == e[m.to.ext as int].kind
    &&& (m.copied ==> mem[key(m.to)] == mem[key(m.from)])
}

/// What every step keeps true.
pub open spec fn wf(p: Pool) -> bool {
    let e = p.ext@;
    // an extent without a kind has no slots; one with a kind is mapped and has slots
    &&& forall|i: int| 0 <= i < e.len() && (#[trigger] e[i]).kind == NONE ==> e[i].slots@.len() == 0
    &&& forall|i: int|
        0 <= i < e.len() && (#[trigger] e[i]).kind != NONE ==> e[i].mapped && e[i].slots@.len() > 0
    // a kind has one quantum
    &&& forall|i: int, j: int|
        0 <= i < e.len() && 0 <= j < e.len() && (#[trigger] e[i]).kind == (#[trigger] e[j]).kind
            ==> e[i].slots@.len() == e[j].slots@.len()
    // the only arriving slot is the destination of the move in flight
    &&& forall|i: int, a: int|
        inb(e, i, a) && (#[trigger] e[i].slots@[a]).arriving ==> p.moving is Some
            && p.moving->0.to.ext == i && p.moving->0.to.slot == a
    // a session is in two slots only as held and arriving
    &&& forall|i: int, a: int, j: int, b: int|
        inb(e, i, a) && inb(e, j, b) && (i != j || a != b) && e[i].slots@[a].sess != NONE
            && (#[trigger] e[i].slots@[a]).sess == (#[trigger] e[j].slots@[b]).sess
            ==> e[i].slots@[a].arriving != e[j].slots@[b].arriving
    &&& (p.moving matches Some(m) ==> move_wf(e, m, p.mem@))
}

/// How many slots are occupied.
pub open spec fn used(s: Seq<Slot>) -> nat
    decreases s.len(),
{
    if s.len() == 0 {
        0
    } else {
        used(s.drop_last()) + if s.last().sess != NONE {
            1nat
        } else {
            0nat
        }
    }
}

/// The free slots of the first `n` extents that are of `kind` and occupied: what moving
/// sessions together could free.
pub open spec fn slack(e: Seq<Extent>, kind: u32, n: nat) -> int
    decreases n,
{
    if n == 0 {
        0
    } else {
        let x = e[n - 1];
        slack(e, kind, (n - 1) as nat) + if x.kind == kind && used(x.slots@) > 0 {
            x.slots@.len() - used(x.slots@)
        } else {
            0
        }
    }
}

pub proof fn lemma_used_le(s: Seq<Slot>)
    ensures
        used(s) <= s.len(),
    decreases s.len(),
{
    if s.len() > 0 {
        lemma_used_le(s.drop_last());
    }
}

/// No free slot: every slot is used.
pub proof fn lemma_used_full(s: Seq<Slot>)
    requires
        forall|a: int| 0 <= a < s.len() ==> (#[trigger] s[a]).sess != NONE,
    ensures
        used(s) == s.len(),
    decreases s.len(),
{
    if s.len() > 0 {
        let t = s.drop_last();
        assert forall|a: int| 0 <= a < t.len() implies (#[trigger] t[a]).sess != NONE by {
            assert(t[a] == s[a]);
        }
        lemma_used_full(t);
    }
}

/// No occupied slot: none is used.
pub proof fn lemma_used_none(s: Seq<Slot>)
    requires
        empty_slots(s),
    ensures
        used(s) == 0,
    decreases s.len(),
{
    if s.len() > 0 {
        let t = s.drop_last();
        assert forall|a: int| 0 <= a < t.len() implies (#[trigger] t[a]).sess == NONE by {
            assert(t[a] == s[a]);
        }
        lemma_used_none(t);
    }
}

/// When no occupied extent of the kind other than `src` has a free slot, the slack is what
/// `src` has free.
pub proof fn lemma_slack_only(e: Seq<Extent>, kind: u32, src: int, n: nat)
    requires
        n <= e.len(),
        forall|j: int|
            0 <= j < n && j != src && (#[trigger] e[j]).kind == kind && used(e[j].slots@) > 0
                ==> used(e[j].slots@) == e[j].slots@.len(),
    ensures
        slack(e, kind, n) == if 0 <= src < n && e[src].kind == kind && used(e[src].slots@) > 0 {
            e[src].slots@.len() - used(e[src].slots@)
        } else {
            0
        },
    decreases n,
{
    if n > 0 {
        lemma_slack_only(e, kind, src, (n - 1) as nat);
    }
}

/// The slack is never negative.
pub proof fn lemma_slack_nonneg(e: Seq<Extent>, kind: u32, n: nat)
    requires
        n <= e.len(),
    ensures
        slack(e, kind, n) >= 0,
    decreases n,
{
    if n > 0 {
        lemma_slack_nonneg(e, kind, (n - 1) as nat);
        lemma_used_le(e[n - 1].slots@);
    }
}

/// What changing one slot does to the count of occupied slots.
pub proof fn lemma_used_update(s: Seq<Slot>, a: int, v: Slot)
    requires
        0 <= a < s.len(),
    ensures
        used(s.update(a, v)) == used(s) - (if s[a].sess != NONE {
            1int
        } else {
            0int
        }) + (if v.sess != NONE {
            1int
        } else {
            0int
        }),
    decreases s.len(),
{
    if a == s.len() - 1 {
        assert(s.update(a, v).drop_last() =~= s.drop_last());
    } else {
        lemma_used_update(s.drop_last(), a, v);
        assert(s.update(a, v).drop_last() =~= s.drop_last().update(a, v));
    }
}

/// **An extent is emptied in fewer moves than the quantum.** `e0` is a state in which
/// [`Pool::plan_move`] gave the move of the session at `from` to `to` (what its
/// postcondition says of them is required here), and `e1` the state when that move has
/// been committed. Then the source extent holds one session fewer, and as long as it holds
/// any, it is again the one `plan_move` takes from: any occupied extent `x` of the kind
/// with the fewest sessions in `e1` (which is what `plan_move` promises of its source) is
/// that extent. So the moves `plan_move` gives go on out of one extent until it holds
/// nothing, one session each: as many moves as it held, and it held fewer than the quantum
/// (`plan_move`'s postcondition: its source has a free slot).
pub proof fn lemma_source_again(
    e0: Seq<Extent>,
    e1: Seq<Extent>,
    kind: u32,
    from: Place,
    to: Place,
    sess: u32,
    x: int,
)
    requires
        inb(e0, from.ext as int, from.slot as int),
        inb(e0, to.ext as int, to.slot as int),
        from.ext != to.ext,
        e0[from.ext as int].kind == kind,
        e0[to.ext as int].kind == kind,
        e0[from.ext as int].slots@[from.slot as int].sess != NONE,
        e0[to.ext as int].slots@[to.slot as int].sess == NONE,
        used(e0[to.ext as int].slots@) > 0,
        forall|j: int|
            0 <= j < e0.len() && (#[trigger] e0[j]).kind == kind && used(e0[j].slots@) > 0 ==> used(
                e0[from.ext as int].slots@,
            ) <= used(e0[j].slots@),
        // the move, committed
        sess != NONE,
        e1.len() == e0.len(),
        forall|j: int| 0 <= j < e1.len() ==> (#[trigger] e1[j]).kind == e0[j].kind,
        e1[from.ext as int].slots@ == e0[from.ext as int].slots@.update(
            from.slot as int,
            Slot { sess: NONE, arriving: false },
        ),
        e1[to.ext as int].slots@ == e0[to.ext as int].slots@.update(
            to.slot as int,
            Slot { sess, arriving: false },
        ),
        forall|j: int|
            0 <= j < e1.len() && j != from.ext && j != to.ext ==> (#[trigger] e1[j]).slots@
                == e0[j].slots@,
        // the source still holds a session, and `x` is a source `plan_move` could take now
        used(e1[from.ext as int].slots@) > 0,
        0 <= x < e1.len(),
        e1[x].kind == kind,
        used(e1[x].slots@) > 0,
        forall|j: int|
            0 <= j < e1.len() && (#[trigger] e1[j]).kind == kind && used(e1[j].slots@) > 0 ==> used(
                e1[x].slots@,
            ) <= used(e1[j].slots@),
    ensures
        used(e1[from.ext as int].slots@) == used(e0[from.ext as int].slots@) - 1,
        x == from.ext,
{
    lemma_used_update(
        e0[from.ext as int].slots@,
        from.slot as int,
        Slot { sess: NONE, arriving: false },
    );
    lemma_used_update(e0[to.ext as int].slots@, to.slot as int, Slot { sess, arriving: false });
    let u = used(e0[from.ext as int].slots@);
    assert(used(e1[from.ext as int].slots@) == u - 1);
    assert(used(e1[to.ext as int].slots@) == used(e0[to.ext as int].slots@) + 1);
    // `x` has no more than the source has now
    assert(e1[from.ext as int].kind == kind);
    assert(used(e1[x].slots@) <= u - 1);
    if x != from.ext {
        if x == to.ext {
            assert(e0[to.ext as int].kind == kind);
            assert(used(e0[to.ext as int].slots@) >= u);
        } else {
            assert(e1[x].slots@ == e0[x].slots@);
            assert(e0[x].kind == kind);
            assert(used(e0[x].slots@) >= u);
        }
        assert(false);
    }
}

/// A session held (not arriving) in two places is in one place.
pub proof fn lemma_one_place(p: Pool, i: int, a: int, j: int, b: int)
    requires
        wf(p),
        inb(p.ext@, i, a),
        inb(p.ext@, j, b),
        p.ext@[i].slots@[a].sess != NONE,
        p.ext@[i].slots@[a].sess == p.ext@[j].slots@[b].sess,
        !p.ext@[i].slots@[a].arriving,
        !p.ext@[j].slots@[b].arriving,
    ensures
        i == j && a == b,
{
}

/// The first free slot.
fn first_free(s: &Vec<Slot>) -> (r: Option<usize>)
    ensures
        match r {
            Some(a) => a < s@.len() && s@[a as int].sess == NONE && forall|b: int|
                0 <= b < a ==> (#[trigger] s@[b]).sess != NONE,
            None => forall|a: int| 0 <= a < s@.len() ==> (#[trigger] s@[a]).sess != NONE,
        },
{
    let n = s.len();
    let mut a: usize = 0;
    while a < n
        invariant
            a <= n,
            n == s@.len(),
            forall|k: int| 0 <= k < a ==> (#[trigger] s@[k]).sess != NONE,
        decreases n - a,
    {
        if s[a].sess == NONE {
            return Some(a);
        }
        a += 1;
    }
    None
}

/// The first occupied slot.
fn first_used(s: &Vec<Slot>) -> (r: Option<usize>)
    ensures
        match r {
            Some(a) => a < s@.len() && s@[a as int].sess != NONE,
            None => empty_slots(s@),
        },
{
    let n = s.len();
    let mut a: usize = 0;
    while a < n
        invariant
            a <= n,
            n == s@.len(),
            forall|k: int| 0 <= k < a ==> (#[trigger] s@[k]).sess == NONE,
        decreases n - a,
    {
        if s[a].sess != NONE {
            return Some(a);
        }
        a += 1;
    }
    None
}

/// How many slots are occupied.
fn count_used(s: &Vec<Slot>) -> (r: usize)
    ensures
        r == used(s@),
        r <= s@.len(),
{
    let n = s.len();
    let mut c: usize = 0;
    let mut a: usize = 0;
    while a < n
        invariant
            a <= n,
            n == s@.len(),
            c == used(s@.take(a as int)),
            c <= a,
        decreases n - a,
    {
        proof {
            assert(s@.take(a + 1).drop_last() =~= s@.take(a as int));
            assert(s@.take(a + 1).last() == s@[a as int]);
        }
        if s[a].sess != NONE {
            c += 1;
        }
        a += 1;
    }
    proof {
        assert(s@.take(n as int) =~= s@);
    }
    c
}

/// `q` free slots.
fn free_slots(q: usize) -> (r: Vec<Slot>)
    ensures
        r@.len() == q,
        forall|a: int| 0 <= a < q ==> (#[trigger] r@[a]) == (Slot { sess: NONE, arriving: false }),
{
    let mut v: Vec<Slot> = Vec::new();
    let mut a: usize = 0;
    while a < q
        invariant
            a <= q,
            v@.len() == a,
            forall|k: int| 0 <= k < a ==> (#[trigger] v@[k]) == (Slot { sess: NONE, arriving: false }),
        decreases q - a,
    {
        v.push(Slot { sess: NONE, arriving: false });
        a += 1;
    }
    v
}

impl Pool {
    /// `cap` extents, none mapped.
    pub fn new(cap: usize) -> (r: Pool)
        ensures
            wf(r),
            r.ext@.len() == cap,
            r.moving is None,
            forall|i: int| 0 <= i < cap ==> !(#[trigger] r.ext@[i]).mapped,
    {
        let mut ext: Vec<Extent> = Vec::new();
        let mut i: usize = 0;
        while i < cap
            invariant
                i <= cap,
                ext@.len() == i,
                forall|k: int|
                    0 <= k < i ==> !(#[trigger] ext@[k]).mapped && ext@[k].kind == NONE
                        && ext@[k].slots@.len() == 0,
            decreases cap - i,
        {
            ext.push(Extent { mapped: false, kind: NONE, slots: Vec::new() });
            i += 1;
        }
        Pool { ext, moving: None, mem: Ghost(Map::empty()) }
    }

    /// How many extents there are, mapped or not.
    pub fn cap(&self) -> (r: usize)
        ensures
            r == self.ext@.len(),
    {
        self.ext.len()
    }

    /// Extent `i` has its memory now. `false`: no such extent, or it was mapped.
    pub fn map(&mut self, i: usize) -> (r: bool)
        requires
            wf(*old(self)),
        ensures
            wf(*final(self)),
            final(self).mem@ == old(self).mem@,
            final(self).moving == old(self).moving,
            final(self).ext@.len() == old(self).ext@.len(),
            kept(old(self).ext@, final(self).ext@),
            r <==> i < old(self).ext@.len() && !old(self).ext@[i as int].mapped,
            r ==> final(self).ext@[i as int].mapped,
            !r ==> final(self).ext@ == old(self).ext@,
            forall|j: int|
                0 <= j < final(self).ext@.len() && j != i ==> final(self).ext@[j] == old(self).ext@[j],
    {
        if i >= self.ext.len() || self.ext[i].mapped {
            return false;
        }
        self.ext[i].mapped = true;
        true
    }

    /// Extent `i` is given up: its memory may go back to the driver. `false`: it holds a
    /// session, or is not mapped; nothing changes.
    pub fn unmap(&mut self, i: usize) -> (r: bool)
        requires
            wf(*old(self)),
        ensures
            wf(*final(self)),
            final(self).mem@ == old(self).mem@,
            final(self).moving == old(self).moving,
            final(self).ext@.len() == old(self).ext@.len(),
            kept(old(self).ext@, final(self).ext@),
            r <==> i < old(self).ext@.len() && old(self).ext@[i as int].mapped && empty_slots(
                old(self).ext@[i as int].slots@,
            ),
            r ==> !final(self).ext@[i as int].mapped,
            !r ==> final(self).ext@ == old(self).ext@,
            forall|j: int|
                0 <= j < final(self).ext@.len() && j != i ==> final(self).ext@[j] == old(self).ext@[j],
    {
        if i >= self.ext.len() || !self.ext[i].mapped {
            return false;
        }
        if first_used(&self.ext[i].slots).is_some() {
            return false;
        }
        self.ext[i] = Extent { mapped: false, kind: NONE, slots: Vec::new() };
        true
    }

    /// Whether extent `i` is mapped and holds nothing (it can be unmapped, or taken by any
    /// kind).
    pub fn is_spare(&self, i: usize) -> (r: bool)
        ensures
            r <==> i < self.ext@.len() && self.ext@[i as int].mapped && empty_slots(
                self.ext@[i as int].slots@,
            ),
    {
        i < self.ext.len() && self.ext[i].mapped && first_used(&self.ext[i].slots).is_none()
    }

    /// Whether session `sess` is in a slot.
    pub fn has(&self, sess: u32) -> (r: bool)
        ensures
            r == present(self.ext@, sess),
    {
        let n = self.ext.len();
        let mut i: usize = 0;
        while i < n
            invariant
                i <= n,
                n == self.ext@.len(),
                forall|k: int, a: int|
                    0 <= k < i && 0 <= a < self.ext@[k].slots@.len() ==> (#[trigger] self.ext@[k].slots@[a]).sess
                        != sess,
            decreases n - i,
        {
            let m = self.ext[i].slots.len();
            let mut a: usize = 0;
            while a < m
                invariant
                    a <= m,
                    i < n,
                    n == self.ext@.len(),
                    m == self.ext@[i as int].slots@.len(),
                    forall|b: int| 0 <= b < a ==> (#[trigger] self.ext@[i as int].slots@[b]).sess != sess,
                decreases m - a,
            {
                if self.ext[i].slots[a].sess == sess {
                    assert(inb(self.ext@, i as int, a as int));
                    return true;
                }
                a += 1;
            }
            i += 1;
        }
        false
    }

    /// The quantum of `kind`, if an extent of it exists.
    fn kind_len(&self, kind: u32) -> (r: Option<usize>)
        ensures
            match r {
                Some(l) => exists|j: int|
                    0 <= j < self.ext@.len() && (#[trigger] self.ext@[j]).kind == kind
                        && self.ext@[j].slots@.len() == l,
                None => forall|j: int| 0 <= j < self.ext@.len() ==> (#[trigger] self.ext@[j]).kind != kind,
            },
    {
        let n = self.ext.len();
        let mut j: usize = 0;
        while j < n
            invariant
                j <= n,
                n == self.ext@.len(),
                forall|k: int| 0 <= k < j ==> (#[trigger] self.ext@[k]).kind != kind,
            decreases n - j,
        {
            if self.ext[j].kind == kind {
                return Some(self.ext[j].slots.len());
            }
            j += 1;
        }
        None
    }

    /// Whether [`Pool::take`] would place a session of `kind` now (given a session that is
    /// not placed, a quantum, and no move in flight).
    pub fn can_take(&self, kind: u32) -> (r: bool)
        ensures
            r == has_room(self.ext@, kind),
    {
        let n = self.ext.len();
        let mut i: usize = 0;
        while i < n
            invariant
                i <= n,
                n == self.ext@.len(),
                forall|k: int, a: int|
                    0 <= k < i && 0 <= a < self.ext@[k].slots@.len() && self.ext@[k].kind == kind
                        ==> (#[trigger] self.ext@[k].slots@[a]).sess != NONE,
                forall|k: int| 0 <= k < i ==> !((#[trigger] self.ext@[k]).mapped && empty_slots(self.ext@[k].slots@)),
            decreases n - i,
        {
            if self.ext[i].kind == kind {
                let f = first_free(&self.ext[i].slots);
                if f.is_some() {
                    assert(inb(self.ext@, i as int, f.unwrap() as int));
                    return true;
                }
            }
            if self.ext[i].mapped && first_used(&self.ext[i].slots).is_none() {
                return true;
            }
            i += 1;
        }
        false
    }

    /// A slot for session `sess` of `kind`: the first free slot of an extent of the kind,
    /// else the first mapped extent that holds nothing becomes an extent of the kind (with
    /// the kind's quantum, which is `q` when no extent of the kind exists).
    ///
    /// Proven: granted exactly when the arguments are sound, no move is in flight, the
    /// session is not placed and there is room ([`has_room`]); every occupied slot stays as
    /// it was; nothing changes on a refusal.
    #[verifier::loop_isolation(false)]
    pub fn take(&mut self, kind: u32, q: usize, sess: u32) -> (r: Option<Place>)
        requires
            wf(*old(self)),
        ensures
            wf(*final(self)),
            final(self).mem@ == old(self).mem@,
            final(self).moving == old(self).moving,
            final(self).ext@.len() == old(self).ext@.len(),
            kept(old(self).ext@, final(self).ext@),
            r is Some <==> kind != NONE && sess != NONE && q > 0 && old(self).moving is None
                && !present(old(self).ext@, sess) && has_room(old(self).ext@, kind),
            match r {
                Some(p) => {
                    &&& inb(final(self).ext@, p.ext as int, p.slot as int)
                    &&& final(self).ext@[p.ext as int].slots@[p.slot as int] == (Slot {
                        sess,
                        arriving: false,
                    })
                    &&& final(self).ext@[p.ext as int].kind == kind
                    &&& forall|j: int|
                        0 <= j < final(self).ext@.len() && j != p.ext ==> final(self).ext@[j] == old(self).ext@[j]
                },
                None => final(self).ext@ == old(self).ext@,
            },
            // (blind contract, `blind::post_take`: which slot. "the first free slot of an
            // extent of the kind, else the first mapped extent that holds nothing": no
            // extent is formatted while the kind has a free slot)
            r matches Some(p) ==> {
                let e0 = old(self).ext@;
                let (x, s) = (p.ext as int, p.slot as int);
                if has_slot(e0, kind) {
                    &&& inb(e0, x, s) && e0[x].kind == kind && e0[x].slots@[s].sess == NONE
                    &&& final(self).ext@[x].slots@ == e0[x].slots@.update(s, Slot { sess, arriving: false })
                    &&& forall|i: int, a: int|
                        inb(e0, i, a) && i < x && e0[i].kind == kind ==> (#[trigger] e0[i].slots@[a]).sess != NONE
                    &&& forall|a: int| 0 <= a < s ==> (#[trigger] e0[x].slots@[a]).sess != NONE
                } else {
                    &&& e0[x].mapped && empty_slots(e0[x].slots@)
                    &&& forall|i: int| 0 <= i < x ==> !((#[trigger] e0[i]).mapped && empty_slots(e0[i].slots@))
                    &&& s == 0
                    &&& forall|j: int|
                        0 <= j < e0.len() && (#[trigger] e0[j]).kind == kind ==> final(self).ext@[x].slots@.len()
                            == e0[j].slots@.len()
                    &&& (forall|j: int| 0 <= j < e0.len() ==> (#[trigger] e0[j]).kind != kind)
                        ==> final(self).ext@[x].slots@.len() == q
                }
            },
    {
        if kind == NONE || sess == NONE || q == 0 || self.moving.is_some() {
            return None;
        }
        if self.has(sess) {
            return None;
        }
        let ghost e0 = self.ext@;
        let n = self.ext.len();
        let mut i: usize = 0;
        while i < n
            invariant
                i <= n,
                n == self.ext@.len(),
                self.ext@ == e0,
                forall|k: int, a: int|
                    0 <= k < i && 0 <= a < e0[k].slots@.len() && e0[k].kind == kind ==> (#[trigger] e0[k].slots@[a]).sess
                        != NONE,
            decreases n - i,
        {
            if self.ext[i].kind == kind {
                if let Some(a) = first_free(&self.ext[i].slots) {
                    self.ext[i].slots[a] = Slot { sess, arriving: false };
                    proof {
                        let e1 = self.ext@;
                        assert(inb(e0, i as int, a as int));
                        assert(e1[i as int].slots@ == e0[i as int].slots@.update(
                            a as int,
                            Slot { sess, arriving: false },
                        ));
                        assert forall|x: int, c: int, y: int, d: int|
                            inb(e1, x, c) && inb(e1, y, d) && (x != y || c != d) && e1[x].slots@[c].sess
                                != NONE && (#[trigger] e1[x].slots@[c]).sess == (#[trigger] e1[y].slots@[d]).sess implies e1[x].slots@[c].arriving
                            != e1[y].slots@[d].arriving by {
                            if x == i && c == a {
                                assert(inb(e0, y, d));
                                assert(e0[y].slots@[d].sess == sess);
                            } else if y == i && d == a {
                                assert(inb(e0, x, c));
                                assert(e0[x].slots@[c].sess == sess);
                            } else {
                                assert(e1[x].slots@[c] == e0[x].slots@[c]);
                                assert(e1[y].slots@[d] == e0[y].slots@[d]);
                            }
                        }
                    }
                    return Some(Place { ext: i, slot: a });
                }
            }
            i += 1;
        }
        // every extent of the kind is full: an extent that holds nothing
        let ql = match self.kind_len(kind) {
            Some(l) => l,
            None => q,
        };
        let mut i: usize = 0;
        while i < n
            invariant
                i <= n,
                n == self.ext@.len(),
                self.ext@ == e0,
                ql > 0,
                forall|k: int, a: int|
                    0 <= k < n && 0 <= a < e0[k].slots@.len() && e0[k].kind == kind ==> (#[trigger] e0[k].slots@[a]).sess
                        != NONE,
                forall|k: int| 0 <= k < n && (#[trigger] e0[k]).kind == kind ==> e0[k].slots@.len() == ql,
                forall|k: int| 0 <= k < i ==> !((#[trigger] e0[k]).mapped && empty_slots(e0[k].slots@)),
            decreases n - i,
        {
            if self.ext[i].mapped && first_used(&self.ext[i].slots).is_none() {
                let mut s = free_slots(ql);
                s[0] = Slot { sess, arriving: false };
                self.ext[i] = Extent { mapped: true, kind, slots: s };
                proof {
                    let e1 = self.ext@;
                    assert forall|x: int, c: int, y: int, d: int|
                        inb(e1, x, c) && inb(e1, y, d) && (x != y || c != d) && e1[x].slots@[c].sess != NONE
                            && (#[trigger] e1[x].slots@[c]).sess == (#[trigger] e1[y].slots@[d]).sess implies e1[x].slots@[c].arriving
                        != e1[y].slots@[d].arriving by {
                        if x == i && y == i {
                        } else if x == i {
                            assert(inb(e0, y, d));
                            assert(e0[y].slots@[d].sess == sess);
                        } else if y == i {
                            assert(inb(e0, x, c));
                            assert(e0[x].slots@[c].sess == sess);
                        } else {
                            assert(e1[x] == e0[x]);
                            assert(e1[y] == e0[y]);
                        }
                    }
                    assert forall|x: int, c: int| inb(e1, x, c) && (#[trigger] e1[x].slots@[c]).arriving implies false by {
                        if x != i {
                            assert(e1[x] == e0[x]);
                            assert(inb(e0, x, c));
                        }
                    }
                    assert forall|x: int, y: int|
                        0 <= x < e1.len() && 0 <= y < e1.len() && (#[trigger] e1[x]).kind == (#[trigger] e1[y]).kind implies e1[x].slots@.len()
                        == e1[y].slots@.len() by {
                        if x != i {
                            assert(e1[x] == e0[x]);
                        }
                        if y != i {
                            assert(e1[y] == e0[y]);
                        }
                    }
                    assert(kept(e0, e1)) by {
                        assert forall|x: int, c: int|
                            inb(e0, x, c) && (#[trigger] e0[x].slots@[c]).sess != NONE implies inb(e1, x, c)
                            && e1[x].slots@[c] == e0[x].slots@[c] && e1[x].kind == e0[x].kind by {
                            if x != i {
                                assert(e1[x] == e0[x]);
                            }
                        }
                    }
                    assert(e0[i as int].mapped && empty_slots(e0[i as int].slots@));
                }
                return Some(Place { ext: i, slot: 0 });
            }
            i += 1;
        }
        None
    }

    /// Session `sess` gives the slot at `p` back. `false`: it does not hold that slot, or
    /// the slot is the source of the move in flight (abort the move first); nothing changes.
    ///
    /// Proven: only that slot changes, and it is free afterwards.
    pub fn give(&mut self, p: Place, sess: u32) -> (r: bool)
        requires
            wf(*old(self)),
        ensures
            wf(*final(self)),
            final(self).mem@ == old(self).mem@,
            final(self).moving == old(self).moving,
            final(self).ext@.len() == old(self).ext@.len(),
            r <==> sess != NONE && inb(old(self).ext@, p.ext as int, p.slot as int) && old(self).ext@[p.ext as int].slots@[p.slot as int]
                == (Slot { sess, arriving: false }) && !(old(self).moving matches Some(m) && m.from.ext
                == p.ext && m.from.slot == p.slot),
            r ==> final(self).ext@[p.ext as int].slots@ == old(self).ext@[p.ext as int].slots@.update(
                p.slot as int,
                Slot { sess: NONE, arriving: false },
            ) && final(self).ext@[p.ext as int].kind == old(self).ext@[p.ext as int].kind && final(self).ext@[p.ext as int].mapped,
            !r ==> final(self).ext@ == old(self).ext@,
            forall|j: int|
                0 <= j < final(self).ext@.len() && j != p.ext ==> final(self).ext@[j] == old(self).ext@[j],
    {
        if sess == NONE || p.ext >= self.ext.len() || p.slot >= self.ext[p.ext].slots.len() {
            return false;
        }
        let s = self.ext[p.ext].slots[p.slot];
        if s.sess != sess || s.arriving {
            return false;
        }
        if let Some(m) = self.moving {
            if m.from.ext == p.ext && m.from.slot == p.slot {
                return false;
            }
        }
        let ghost e0 = self.ext@;
        self.ext[p.ext].slots[p.slot] = Slot { sess: NONE, arriving: false };
        proof {
            let e1 = self.ext@;
            assert forall|x: int, c: int, y: int, d: int|
                inb(e1, x, c) && inb(e1, y, d) && (x != y || c != d) && e1[x].slots@[c].sess != NONE
                    && (#[trigger] e1[x].slots@[c]).sess == (#[trigger] e1[y].slots@[d]).sess implies e1[x].slots@[c].arriving
                != e1[y].slots@[d].arriving by {
                assert(e1[x].slots@[c] == e0[x].slots@[c]);
                assert(e1[y].slots@[d] == e0[y].slots@[d]);
            }
            if let Some(m) = self.moving {
                // the session of the move is `sess` only at its source, which this is not
                if m.to.ext == p.ext && m.to.slot == p.slot {
                    assert(false);
                }
            }
        }
        true
    }

    /// The next move that helps empty an extent of `kind`.
    ///
    /// Proven: [`MovePlan::Tidy`] means the free slots of the kind's occupied extents are
    /// fewer than its quantum ([`slack`]); [`MovePlan::Move`] is a move [`Pool::begin_move`]
    /// accepts, from an occupied extent of the kind with the fewest sessions into another
    /// occupied extent of the kind.
    #[verifier::loop_isolation(false)]
    pub fn plan_move(&self, kind: u32) -> (r: MovePlan)
        requires
            wf(*self),
        ensures
            match r {
                MovePlan::Busy => self.moving is Some,
                MovePlan::Tidy => self.moving is None && forall|i: int|
                    0 <= i < self.ext@.len() && kind != NONE && (#[trigger] self.ext@[i]).kind == kind ==> slack(
                        self.ext@,
                        kind,
                        self.ext@.len() as nat,
                    ) < self.ext@[i].slots@.len(),
                MovePlan::Move(from, to) => {
                    let e = self.ext@;
                    // (blind contract, `blind::post_plan_move`: the other direction. A
                    // move is given only when the free slots add up to an extent)
                    &&& slack(e, kind, e.len() as nat) >= e[from.ext as int].slots@.len()
                    &&& self.moving is None
                    &&& kind != NONE
                    &&& inb(e, from.ext as int, from.slot as int)
                    &&& inb(e, to.ext as int, to.slot as int)
                    &&& from.ext != to.ext
                    &&& e[from.ext as int].kind == kind
                    &&& e[to.ext as int].kind == kind
                    &&& e[from.ext as int].slots@[from.slot as int].sess != NONE
                    &&& !e[from.ext as int].slots@[from.slot as int].arriving
                    &&& e[to.ext as int].slots@[to.slot as int].sess == NONE
                    &&& used(e[to.ext as int].slots@) > 0
                    &&& used(e[from.ext as int].slots@) < e[from.ext as int].slots@.len()
                    &&& forall|j: int|
                        0 <= j < e.len() && (#[trigger] e[j]).kind == kind && used(e[j].slots@) > 0 ==> used(
                            e[from.ext as int].slots@,
                        ) <= used(e[j].slots@)
                },
            },
    {
        if self.moving.is_some() {
            return MovePlan::Busy;
        }
        let ghost e = self.ext@;
        let n = self.ext.len();
        let ql = match self.kind_len(kind) {
            Some(l) => l,
            None => {
                return MovePlan::Tidy;
            },
        };
        // the occupied extent of the kind with the fewest sessions, and the kind's free
        // slots in occupied extents, counted up to the quantum
        let mut src: usize = n;
        let mut src_used: usize = 0;
        let mut total: usize = 0;
        let mut i: usize = 0;
        while i < n
            invariant
                i <= n,
                n == e.len(),
                e == self.ext@,
                wf(*self),
                forall|k: int| 0 <= k < n && (#[trigger] e[k]).kind == kind ==> e[k].slots@.len() == ql,
                total <= ql,
                slack(e, kind, i as nat) >= ql ==> total == ql,
                slack(e, kind, i as nat) < ql ==> total == slack(e, kind, i as nat),
                src <= n,
                src == n ==> forall|k: int|
                    0 <= k < i && (#[trigger] e[k]).kind == kind ==> used(e[k].slots@) == 0,
                src < n ==> src < i && e[src as int].kind == kind && src_used == used(e[src as int].slots@)
                    && src_used > 0,
                src < n ==> forall|k: int|
                    0 <= k < i && (#[trigger] e[k]).kind == kind && used(e[k].slots@) > 0 ==> src_used <= used(
                        e[k].slots@,
                    ),
            decreases n - i,
        {
            proof {
                lemma_slack_nonneg(e, kind, i as nat);
                lemma_used_le(e[i as int].slots@);
            }
            if self.ext[i].kind == kind {
                let u = count_used(&self.ext[i].slots);
                if u > 0 {
                    let free = ql - u;
                    total = if free >= ql - total {
                        ql
                    } else {
                        total + free
                    };
                    if src == n || u < src_used {
                        src = i;
                        src_used = u;
                    }
                }
            }
            i += 1;
        }
        if kind == NONE {
            return MovePlan::Tidy;
        }
        if src == n || total < ql {
            proof {
                if src == n {
                    // no occupied extent of the kind
                    lemma_slack_only(e, kind, -1, n as nat);
                }
            }
            return MovePlan::Tidy;
        }
        // a free slot of another occupied extent of the kind
        let mut j: usize = 0;
        while j < n
            invariant
                j <= n,
                n == e.len(),
                e == self.ext@,
                src < n,
                forall|k: int|
                    0 <= k < j && k != src && (#[trigger] e[k]).kind == kind && used(e[k].slots@) > 0 ==> used(
                        e[k].slots@,
                    ) == e[k].slots@.len(),
            decreases n - j,
        {
            if j != src && self.ext[j].kind == kind {
                let u = count_used(&self.ext[j].slots);
                if u > 0 {
                    match first_free(&self.ext[j].slots) {
                        Some(b) => {
                            match first_used(&self.ext[src].slots) {
                                Some(a) => {
                                    proof {
                                        // no move in flight: no slot is arriving
                                        assert(inb(e, src as int, a as int));
                                        assert(!e[src as int].slots@[a as int].arriving);
                                        // the source is not full: if it were, every occupied
                                        // extent of the kind would be, and the slack nothing
                                        if src_used == ql {
                                            assert forall|k: int|
                                                0 <= k < n && k != -1 && (#[trigger] e[k]).kind == kind
                                                    && used(e[k].slots@) > 0 implies used(e[k].slots@)
                                                == e[k].slots@.len() by {
                                                lemma_used_le(e[k].slots@);
                                            }
                                            lemma_slack_only(e, kind, -1, n as nat);
                                            assert(false);
                                        }
                                    }
                                    return MovePlan::Move(
                                        Place { ext: src, slot: a },
                                        Place { ext: j, slot: b },
                                    );
                                },
                                None => {
                                    proof {
                                        lemma_used_none(e[src as int].slots@);
                                    }
                                    return MovePlan::Tidy;
                                },
                            }
                        },
                        None => {
                            proof {
                                lemma_used_full(e[j as int].slots@);
                            }
                        },
                    }
                }
            }
            j += 1;
        }
        proof {
            // no other occupied extent has a free slot: the slack is the source's own free
            // slots, fewer than the quantum, against `total == ql`
            lemma_slack_only(e, kind, src as int, n as nat);
            assert(false);
        }
        MovePlan::Tidy
    }

    /// Starts the move of the session held at `from` to the free slot `to` of another extent
    /// of the same kind: `to` is the session's arriving slot. `false`: not such a pair, or a
    /// move is in flight; nothing changes.
    ///
    /// Proven: only `to` changes; the session stays held at `from`.
    pub fn begin_move(&mut self, from: Place, to: Place) -> (r: bool)
        requires
            wf(*old(self)),
        ensures
            wf(*final(self)),
            final(self).mem@ == old(self).mem@,
            final(self).ext@.len() == old(self).ext@.len(),
            kept(old(self).ext@, final(self).ext@),
            r <==> old(self).moving is None && movable(old(self).ext@, from, to),
            r ==> final(self).moving == Some(
                Moving {
                    from,
                    to,
                    sess: old(self).ext@[from.ext as int].slots@[from.slot as int].sess,
                    copied: false,
                },
            ),
            !r ==> final(self).ext@ == old(self).ext@ && final(self).moving == old(self).moving,
    {
        if self.moving.is_some() || from.ext >= self.ext.len() || to.ext >= self.ext.len()
            || from.ext == to.ext || from.slot >= self.ext[from.ext].slots.len() || to.slot
            >= self.ext[to.ext].slots.len() {
            return false;
        }
        let s = self.ext[from.ext].slots[from.slot];
        if self.ext[from.ext].kind != self.ext[to.ext].kind || s.sess == NONE || s.arriving
            || self.ext[to.ext].slots[to.slot].sess != NONE {
            return false;
        }
        let ghost e0 = self.ext@;
        self.ext[to.ext].slots[to.slot] = Slot { sess: s.sess, arriving: true };
        self.moving = Some(Moving { from, to, sess: s.sess, copied: false });
        proof {
            let e1 = self.ext@;
            assert(e1[to.ext as int].slots@ == e0[to.ext as int].slots@.update(
                to.slot as int,
                Slot { sess: s.sess, arriving: true },
            ));
            assert forall|x: int, c: int| inb(e1, x, c) && (#[trigger] e1[x].slots@[c]).arriving implies x
                == to.ext && c == to.slot by {
                if !(x == to.ext && c == to.slot) {
                    assert(e1[x].slots@[c] == e0[x].slots@[c]);
                    assert(inb(e0, x, c));
                }
            }
            assert forall|x: int, c: int, y: int, d: int|
                inb(e1, x, c) && inb(e1, y, d) && (x != y || c != d) && e1[x].slots@[c].sess != NONE
                    && (#[trigger] e1[x].slots@[c]).sess == (#[trigger] e1[y].slots@[d]).sess implies e1[x].slots@[c].arriving
                != e1[y].slots@[d].arriving by {
                if x == to.ext && c == to.slot {
                    // the other slot holds the session: it is the source
                    assert(e1[y].slots@[d] == e0[y].slots@[d]);
                    assert(inb(e0, y, d));
                    assert(inb(e0, from.ext as int, from.slot as int));
                    assert(!e0[y].slots@[d].arriving);
                } else if y == to.ext && d == to.slot {
                    assert(e1[x].slots@[c] == e0[x].slots@[c]);
                    assert(inb(e0, x, c));
                    assert(!e0[x].slots@[c].arriving);
                } else {
                    assert(e1[x].slots@[c] == e0[x].slots@[c]);
                    assert(e1[y].slots@[d] == e0[y].slots@[d]);
                }
            }
        }
        true
    }

    /// The device has copied the source slot's contents to the destination. `false`: no move
    /// in flight.
    pub fn note_copied(&mut self) -> (r: bool)
        requires
            wf(*old(self)),
        ensures
            wf(*final(self)),
            final(self).ext@ == old(self).ext@,
            r <==> old(self).moving is Some,
            match old(self).moving {
                Some(m) => final(self).moving == Some(Moving { copied: true, ..m }) && final(self).mem@
                    == old(self).mem@.insert(key(m.to), old(self).mem@[key(m.from)]),
                None => final(self).moving is None && final(self).mem@ == old(self).mem@,
            },
    {
        match self.moving {
            Some(m) => {
                self.moving = Some(Moving { copied: true, ..m });
                proof {
                    self.mem@ = self.mem@.insert(key(m.to), self.mem@[key(m.from)]);
                }
                true
            },
            None => false,
        }
    }

    /// The contents of the slot at `p` changed to `c` (the session held there coded a
    /// picture). A copy of it made for the move in flight is stale: it must be made again
    /// before [`Pool::commit`].
    ///
    /// A step of the model. The server never calls it between `note_copied` and `commit`:
    /// the copy is queued and the move committed in one call, between two ticks.
    pub fn wrote(&mut self, p: Place, Ghost(c): Ghost<int>)
        requires
            wf(*old(self)),
            inb(old(self).ext@, p.ext as int, p.slot as int),
            old(self).ext@[p.ext as int].slots@[p.slot as int].sess != NONE,
            !old(self).ext@[p.ext as int].slots@[p.slot as int].arriving,
        ensures
            wf(*final(self)),
            final(self).ext@ == old(self).ext@,
            final(self).mem@ == old(self).mem@.insert(key(p), c),
            match old(self).moving {
                Some(m) => final(self).moving == Some(
                    Moving { copied: m.copied && !(m.from.ext == p.ext && m.from.slot == p.slot), ..m },
                ),
                None => final(self).moving is None,
            },
    {
        if let Some(m) = self.moving {
            if m.from.ext == p.ext && m.from.slot == p.slot {
                self.moving = Some(Moving { copied: false, ..m });
            }
        }
        proof {
            self.mem@ = self.mem@.insert(key(p), c);
        }
    }

    /// Ends the move in flight: the session is held at the destination, the source is free.
    /// `None`: no move in flight, or its copy is missing or stale; nothing changes.
    ///
    /// Proven: the destination contains what the source contained; only the two slots
    /// change.
    pub fn commit(&mut self) -> (r: Option<Moving>)
        requires
            wf(*old(self)),
        ensures
            wf(*final(self)),
            final(self).mem@ == old(self).mem@,
            final(self).ext@.len() == old(self).ext@.len(),
            r is Some <==> (old(self).moving matches Some(m) && m.copied),
            match r {
                Some(m) => {
                    let (e0, e1) = (old(self).ext@, final(self).ext@);
                    &&& old(self).moving == Some(m)
                    &&& final(self).moving is None
                    &&& e1[m.to.ext as int].slots@ == e0[m.to.ext as int].slots@.update(
                        m.to.slot as int,
                        Slot { sess: m.sess, arriving: false },
                    )
                    &&& e1[m.from.ext as int].slots@ == e0[m.from.ext as int].slots@.update(
                        m.from.slot as int,
                        Slot { sess: NONE, arriving: false },
                    )
                    &&& final(self).mem@[key(m.to)] == old(self).mem@[key(m.from)]
                    &&& forall|j: int|
                        0 <= j < e1.len() ==> (#[trigger] e1[j]).kind == e0[j].kind && e1[j].mapped
                            == e0[j].mapped
                    &&& forall|j: int|
                        0 <= j < e1.len() && j != m.from.ext && j != m.to.ext ==> (#[trigger] e1[j]) == e0[j]
                },
                None => final(self).ext@ == old(self).ext@ && final(self).moving == old(self).moving,
            },
    {
        let m = match self.moving {
            Some(m) => m,
            None => {
                return None;
            },
        };
        if !m.copied {
            return None;
        }
        let ghost e0 = self.ext@;
        self.ext[m.to.ext].slots[m.to.slot] = Slot { sess: m.sess, arriving: false };
        self.ext[m.from.ext].slots[m.from.slot] = Slot { sess: NONE, arriving: false };
        self.moving = None;
        proof {
            let e1 = self.ext@;
            let (fx, fs, tx, ts) = (m.from.ext as int, m.from.slot as int, m.to.ext as int, m.to.slot as int);
            assert forall|x: int, c: int| inb(e1, x, c) && (#[trigger] e1[x].slots@[c]).arriving implies false by {
                if !(x == tx && c == ts) && !(x == fx && c == fs) {
                    assert(e1[x].slots@[c] == e0[x].slots@[c]);
                    assert(inb(e0, x, c));
                }
            }
            assert forall|x: int, c: int, y: int, d: int|
                inb(e1, x, c) && inb(e1, y, d) && (x != y || c != d) && e1[x].slots@[c].sess != NONE
                    && (#[trigger] e1[x].slots@[c]).sess == (#[trigger] e1[y].slots@[d]).sess implies e1[x].slots@[c].arriving
                != e1[y].slots@[d].arriving by {
                assert(inb(e0, x, c) && inb(e0, y, d));
                assert(inb(e0, fx, fs) && inb(e0, tx, ts));
                if x == tx && c == ts {
                    // another slot with the session: in `e0` it was the source, now free
                    if !(y == fx && d == fs) {
                        assert(e1[y].slots@[d] == e0[y].slots@[d]);
                        assert(e0[y].slots@[d].sess == e0[fx].slots@[fs].sess);
                        assert(e0[y].slots@[d].arriving != e0[fx].slots@[fs].arriving);
                        assert(false);
                    }
                } else if y == tx && d == ts {
                    if !(x == fx && c == fs) {
                        assert(e1[x].slots@[c] == e0[x].slots@[c]);
                        assert(e0[x].slots@[c].sess == e0[fx].slots@[fs].sess);
                        assert(e0[x].slots@[c].arriving != e0[fx].slots@[fs].arriving);
                        assert(false);
                    }
                } else {
                    assert(e1[x].slots@[c] == e0[x].slots@[c]);
                    assert(e1[y].slots@[d] == e0[y].slots@[d]);
                }
            }
        }
        Some(m)
    }

    /// Gives the move in flight up: the destination is free, the session stays held at the
    /// source. `false`: no move in flight.
    ///
    /// Proven: only the destination slot changes.
    pub fn abort(&mut self) -> (r: bool)
        requires
            wf(*old(self)),
        ensures
            wf(*final(self)),
            final(self).mem@ == old(self).mem@,
            final(self).ext@.len() == old(self).ext@.len(),
            final(self).moving is None,
            r <==> old(self).moving is Some,
            match old(self).moving {
                Some(m) => {
                    let (e0, e1) = (old(self).ext@, final(self).ext@);
                    &&& e1[m.to.ext as int].slots@ == e0[m.to.ext as int].slots@.update(
                        m.to.slot as int,
                        Slot { sess: NONE, arriving: false },
                    )
                    &&& e1[m.from.ext as int] == e0[m.from.ext as int]
                    &&& forall|j: int| 0 <= j < e1.len() && j != m.to.ext ==> (#[trigger] e1[j]) == e0[j]
                    &&& e1[m.to.ext as int].kind == e0[m.to.ext as int].kind
                },
                None => final(self).ext@ == old(self).ext@,
            },
    {
        let m = match self.moving {
            Some(m) => m,
            None => {
                return false;
            },
        };
        let ghost e0 = self.ext@;
        self.ext[m.to.ext].slots[m.to.slot] = Slot { sess: NONE, arriving: false };
        self.moving = None;
        proof {
            let e1 = self.ext@;
            let (tx, ts) = (m.to.ext as int, m.to.slot as int);
            assert forall|x: int, c: int| inb(e1, x, c) && (#[trigger] e1[x].slots@[c]).arriving implies false by {
                if !(x == tx && c == ts) {
                    assert(e1[x].slots@[c] == e0[x].slots@[c]);
                    assert(inb(e0, x, c));
                }
            }
            assert forall|x: int, c: int, y: int, d: int|
                inb(e1, x, c) && inb(e1, y, d) && (x != y || c != d) && e1[x].slots@[c].sess != NONE
                    && (#[trigger] e1[x].slots@[c]).sess == (#[trigger] e1[y].slots@[d]).sess implies e1[x].slots@[c].arriving
                != e1[y].slots@[d].arriving by {
                assert(e1[x].slots@[c] == e0[x].slots@[c]);
                assert(e1[y].slots@[d] == e0[y].slots@[d]);
            }
        }
        true
    }
}

/// The bytes of extent `k`: extents of `len` bytes lie one after another from `ext0`.
/// `None`: the range does not fit in 64 bits.
///
/// Proven ([`lemma_extents_apart`]): two extents share no byte.
pub fn extent_range(ext0: u64, len: u64, k: u64) -> (r: Option<(u64, u64)>)
    ensures
        match r {
            Some((off, end)) => off == ext0 + k * len && end == off + len,
            None => ext0 + (k + 1) * len > u64::MAX,
        },
{
    proof {
        vstd::arithmetic::mul::lemma_mul_is_distributive_add_other_way(len as int, k as int, 1);
        vstd::arithmetic::mul::lemma_mul_nonnegative(k as int, len as int);
    }
    let at = match k.checked_mul(len) {
        Some(x) => x,
        None => {
            return None;
        },
    };
    let off = match ext0.checked_add(at) {
        Some(x) => x,
        None => {
            return None;
        },
    };
    match off.checked_add(len) {
        Some(end) => Some((off, end)),
        None => None,
    }
}

/// **Two slots of a batch share no byte of an array.** A batch's buffers are arrays over
/// its `n` slots: the element of plane `r` (a frame of the ring, a reference picture) of
/// slot `s` is `stride` bytes at `(r * n + s) * stride` (the kernels' indexing, and
/// `Batch::kept` of the encoder; per-slot arrays are the case `r = 0`). Two different
/// (plane, slot) pairs with slots below `n` are different elements, and the first ends at
/// or before the second starts.
///
/// What this does not say: that the encoder's layout gives each array `planes * n *
/// stride` bytes and puts the arrays apart (`BatchLayout`, whose buffers are laid one
/// after another by a cursor: its tests).
pub proof fn lemma_slots_apart(n: int, stride: int, r1: int, s1: int, r2: int, s2: int)
    requires
        0 <= s1 < n,
        0 <= s2 < n,
        0 <= r1,
        0 <= r2,
        stride >= 0,
        (r1, s1) != (r2, s2),
        r1 * n + s1 <= r2 * n + s2,
    ensures
        r1 * n + s1 < r2 * n + s2,
        (r1 * n + s1) * stride + stride <= (r2 * n + s2) * stride,
{
    if r1 == r2 {
    } else if r1 < r2 {
        vstd::arithmetic::mul::lemma_mul_inequality(r1 + 1, r2, n);
        vstd::arithmetic::mul::lemma_mul_is_distributive_add_other_way(n, r1, 1);
    } else {
        vstd::arithmetic::mul::lemma_mul_inequality(r2 + 1, r1, n);
        vstd::arithmetic::mul::lemma_mul_is_distributive_add_other_way(n, r2, 1);
    }
    let (i, j) = (r1 * n + s1, r2 * n + s2);
    vstd::arithmetic::mul::lemma_mul_inequality(i + 1, j, stride);
    vstd::arithmetic::mul::lemma_mul_is_distributive_add_other_way(stride, i, 1);
}

/// Extent `i` ends at or before the start of a later extent `j`.
pub proof fn lemma_extents_apart(ext0: int, len: int, i: int, j: int)
    requires
        0 <= i < j,
        len >= 0,
    ensures
        ext0 + i * len + len <= ext0 + j * len,
{
    vstd::arithmetic::mul::lemma_mul_is_distributive_add_other_way(len, i, 1);
    vstd::arithmetic::mul::lemma_mul_inequality(i + 1, j, len);
}

} // verus!

impl core::fmt::Debug for Pool {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Pool")
            .field("ext", &self.ext)
            .field("moving", &self.moving)
            .finish()
    }
}
