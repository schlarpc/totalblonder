//! The pool of encoder session memory (SPEC §12.1, §13.4): where regions lie in an arena
//! sized once, and who holds each slot. Sans-io: no device, no clock, no allocation from a
//! driver; the encoder drives it (`tb_m2v_encoder::pool`) and tests and proofs exercise it
//! directly.
//!
//! Two parts:
//!
//! - [`place`] lays regions of given lengths out one after another. Proven: no two overlap,
//!   each lies below the end it returns, each starts on the alignment. The end is the size the
//!   arena needs, so sizing and placement are one function.
//! - [`Class`] is the ledger of one class of equal slots (the slots of one batch of a format,
//!   or regions of one size). A slot is free or held by one owner. An owner may be *entitled*
//!   in the class: one slot is then its *home*, which nobody else can hold. Proven for every
//!   sequence of calls: a slot has at most one holder; an entitled owner that holds no slot of
//!   the class gets one when it asks ([`Class::take`], [`lemma_owed_slot_is_free`]); an
//!   entitlement lasts until [`Class::disentitle`]; a request is refused only when every slot
//!   that is nobody's home is held.
//!
//! There is no fragmentation to bound: a class's slots are equal and fixed at start, so any
//! free slot serves any request of the class, and classes never trade memory.
//!
//! The specifications (`requires`, `ensures`, `invariant`, `proof`) are Verus's. The flake
//! check `tb-pool-verus` verifies this file; the workspace's compiler builds the same file
//! with the specifications erased by Verus's macro. Nothing here is assumed: no `assume`, no
//! `admit`, no `external_body`.

use vstd::prelude::*;

verus! {

/// No owner: a slot that is nobody's home, or that nobody holds.
pub const NONE: u32 = u32::MAX;

/// One slot of a class.
pub struct Slot {
    /// The owner whose home this slot is, or [`NONE`]: a shared slot.
    pub home: u32,
    /// The owner that holds it, or [`NONE`]: free.
    pub held: u32,
}

/// The ledger of one class of equal slots.
pub struct Class {
    /// The slots, by index.
    pub slots: Vec<Slot>,
}

/// What every call keeps true of a class's slots.
pub open spec fn wf(s: Seq<Slot>) -> bool {
    // a home is held by its owner or by nobody
    &&& forall|i: int|
        0 <= i < s.len() && (#[trigger] s[i]).home != NONE && s[i].held != NONE ==> s[i].held
            == s[i].home
    // an owner has one home at most
    &&& forall|i: int, j: int|
        0 <= i < s.len() && 0 <= j < s.len() && i != j && (#[trigger] s[i]).home != NONE
            ==> s[i].home != (#[trigger] s[j]).home
    // an owner that holds a shared slot holds its home, if it has one
    &&& forall|i: int, j: int|
        0 <= i < s.len() && 0 <= j < s.len() && (#[trigger] s[i]).held != NONE && s[i].home
            == NONE && (#[trigger] s[j]).home == s[i].held ==> s[j].held == s[i].held
}

/// Owner `o` is entitled: some slot is its home.
pub open spec fn entitled(s: Seq<Slot>, o: u32) -> bool {
    exists|j: int| 0 <= j < s.len() && (#[trigger] s[j]).home == o
}

/// Owner `o` holds no slot.
pub open spec fn holds_none(s: Seq<Slot>, o: u32) -> bool {
    forall|k: int| 0 <= k < s.len() ==> (#[trigger] s[k]).held != o
}

/// The home of an owner that holds no slot of the class is free: nobody else can have taken
/// it. With the first guarantee of [`Class::take`], such an owner's request is granted.
pub proof fn lemma_owed_slot_is_free(s: Seq<Slot>, o: u32, j: int)
    requires
        wf(s),
        o != NONE,
        0 <= j < s.len(),
        s[j].home == o,
        holds_none(s, o),
    ensures
        s[j].held == NONE,
{
}

impl Class {
    /// A class of `cap` slots, all shared and free.
    pub fn new(cap: usize) -> (r: Class)
        ensures
            wf(r.slots@),
            r.slots@.len() == cap,
            forall|i: int| 0 <= i < cap ==> (#[trigger] r.slots@[i]).home == NONE && r.slots@[i].held == NONE,
    {
        let mut slots: Vec<Slot> = Vec::new();
        let mut i: usize = 0;
        while i < cap
            invariant
                i <= cap,
                slots@.len() == i,
                forall|k: int| 0 <= k < i ==> (#[trigger] slots@[k]).home == NONE && slots@[k].held == NONE,
            decreases cap - i,
        {
            slots.push(Slot { home: NONE, held: NONE });
            i += 1;
        }
        Class { slots }
    }

    /// How many slots the class has.
    pub fn len(&self) -> (r: usize)
        ensures
            r == self.slots@.len(),
    {
        self.slots.len()
    }

    /// The class has no slot.
    pub fn is_empty(&self) -> (r: bool)
        ensures
            r == (self.slots@.len() == 0),
    {
        self.slots.len() == 0
    }

    /// The owner that holds slot `i` ([`NONE`]: free, or no such slot).
    pub fn holder(&self, i: usize) -> (r: u32)
        ensures
            i < self.slots@.len() ==> r == self.slots@[i as int].held,
            i >= self.slots@.len() ==> r == NONE,
    {
        if i < self.slots.len() {
            self.slots[i].held
        } else {
            NONE
        }
    }

    /// The home of owner `o`, if it is entitled.
    pub fn home_of(&self, o: u32) -> (r: Option<usize>)
        requires
            o != NONE,
        ensures
            match r {
                Some(j) => j < self.slots@.len() && self.slots@[j as int].home == o,
                None => !entitled(self.slots@, o),
            },
    {
        let n = self.slots.len();
        let mut j: usize = 0;
        while j < n
            invariant
                j <= n,
                n == self.slots@.len(),
                forall|k: int| 0 <= k < j ==> (#[trigger] self.slots@[k]).home != o,
            decreases n - j,
        {
            if self.slots[j].home == o {
                return Some(j);
            }
            j += 1;
        }
        None
    }

    /// A slot that `o` holds and that is nobody's home, if there is one.
    fn shared_held_by(&self, o: u32) -> (r: Option<usize>)
        requires
            o != NONE,
        ensures
            match r {
                Some(k) => k < self.slots@.len() && self.slots@[k as int].held == o
                    && self.slots@[k as int].home == NONE,
                None => forall|k: int|
                    0 <= k < self.slots@.len() ==> !((#[trigger] self.slots@[k]).held == o
                        && self.slots@[k].home == NONE),
            },
    {
        let n = self.slots.len();
        let mut k: usize = 0;
        while k < n
            invariant
                k <= n,
                n == self.slots@.len(),
                forall|m: int|
                    0 <= m < k ==> !((#[trigger] self.slots@[m]).held == o && self.slots@[m].home
                        == NONE),
            decreases n - k,
        {
            if self.slots[k].held == o && self.slots[k].home == NONE {
                return Some(k);
            }
            k += 1;
        }
        None
    }

    /// The first slot that is free and nobody's home, if there is one.
    fn shared_free(&self) -> (r: Option<usize>)
        ensures
            match r {
                Some(k) => k < self.slots@.len() && self.slots@[k as int].held == NONE
                    && self.slots@[k as int].home == NONE,
                None => forall|k: int|
                    0 <= k < self.slots@.len() ==> !((#[trigger] self.slots@[k]).held == NONE
                        && self.slots@[k].home == NONE),
            },
    {
        let n = self.slots.len();
        let mut k: usize = 0;
        while k < n
            invariant
                k <= n,
                n == self.slots@.len(),
                forall|m: int|
                    0 <= m < k ==> !((#[trigger] self.slots@[m]).held == NONE
                        && self.slots@[m].home == NONE),
            decreases n - k,
        {
            if self.slots[k].held == NONE && self.slots[k].home == NONE {
                return Some(k);
            }
            k += 1;
        }
        None
    }

    /// A slot for owner `o`: its home when that is free, else the first free shared slot.
    /// `None`: refused, nothing changes.
    ///
    /// Proven: the slot granted was free, and only it changes; an entitled owner whose home
    /// is free gets its home (so, by [`lemma_owed_slot_is_free`], an entitled owner that
    /// holds nothing is never refused); a refusal means every shared slot is held.
    pub fn take(&mut self, o: u32) -> (r: Option<usize>)
        requires
            wf(old(self).slots@),
            o != NONE,
        ensures
            wf(final(self).slots@),
            final(self).slots@.len() == old(self).slots@.len(),
            match r {
                Some(i) => {
                    &&& i < final(self).slots@.len()
                    &&& old(self).slots@[i as int].held == NONE
                    &&& (old(self).slots@[i as int].home == o || old(self).slots@[i as int].home
                        == NONE)
                    &&& final(self).slots@ == old(self).slots@.update(
                        i as int,
                        Slot { home: old(self).slots@[i as int].home, held: o },
                    )
                },
                None => {
                    &&& final(self).slots@ == old(self).slots@
                    &&& forall|k: int|
                        0 <= k < final(self).slots@.len() ==> !((#[trigger] final(self).slots@[k]).held == NONE
                            && final(self).slots@[k].home == NONE)
                },
            },
            // the guarantee: a free home is granted
            forall|j: int|
                0 <= j < old(self).slots@.len() && (#[trigger] old(self).slots@[j]).home == o
                    && old(self).slots@[j].held == NONE ==> r == Some(j as usize),
    {
        let home = self.home_of(o);
        let n = self.slots.len();
        let j = match home {
            Some(j) => j,
            None => n,
        };
        if j < n && self.slots[j].held == NONE {
            self.slots.set(j, Slot { home: o, held: o });
            return Some(j);
        }
        // (here `o` has no home, or holds it)
        let free = self.shared_free();
        match free {
            Some(i) => {
                self.slots.set(i, Slot { home: NONE, held: o });
                Some(i)
            },
            None => None,
        }
    }

    /// Owner `o` gives slot `i` back. When it was `o`'s home and `o` holds a shared slot as
    /// well (the end of a switch within the class), that slot becomes its home and `i` a
    /// shared slot: the class keeps as many shared slots as it had.
    ///
    /// Proven: slot `i` is free afterwards; no other slot's holder changes; whoever was
    /// entitled still is, and nobody else became so.
    pub fn give(&mut self, o: u32, i: usize)
        requires
            wf(old(self).slots@),
            o != NONE,
            i < old(self).slots@.len(),
            old(self).slots@[i as int].held == o,
        ensures
            wf(final(self).slots@),
            final(self).slots@.len() == old(self).slots@.len(),
            final(self).slots@[i as int].held == NONE,
            forall|k: int|
                0 <= k < final(self).slots@.len() && k != i ==> (#[trigger] final(self).slots@[k]).held == old(
                    self,
                ).slots@[k].held,
            forall|p: u32| p != NONE ==> (entitled(old(self).slots@, p) <==> entitled(final(self).slots@, p)),
    {
        let ghost s0 = self.slots@;
        if self.slots[i].home == o {
            let other = self.shared_held_by(o);
            match other {
                Some(k) => {
                    self.slots.set(k, Slot { home: o, held: o });
                    self.slots.set(i, Slot { home: NONE, held: NONE });
                    proof {
                        let s1 = self.slots@;
                        assert forall|p: u32| p != NONE implies (entitled(s0, p) <==> entitled(
                            s1,
                            p,
                        )) by {
                            if entitled(s0, p) {
                                let j = choose|j: int| 0 <= j < s0.len() && (#[trigger] s0[j]).home == p;
                                if p == o {
                                    assert(s1[k as int].home == p);
                                } else {
                                    assert(s1[j].home == p);
                                }
                            }
                            if entitled(s1, p) {
                                let j = choose|j: int| 0 <= j < s1.len() && (#[trigger] s1[j]).home == p;
                                if j == k as int {
                                    assert(s0[i as int].home == p);
                                } else {
                                    assert(s0[j].home == p);
                                }
                            }
                        }
                    }
                },
                None => {
                    self.slots.set(i, Slot { home: o, held: NONE });
                    proof {
                        let s1 = self.slots@;
                        assert forall|p: u32| p != NONE implies (entitled(s0, p) <==> entitled(
                            s1,
                            p,
                        )) by {
                            if entitled(s0, p) {
                                let j = choose|j: int| 0 <= j < s0.len() && (#[trigger] s0[j]).home == p;
                                assert(s1[j].home == p);
                            }
                            if entitled(s1, p) {
                                let j = choose|j: int| 0 <= j < s1.len() && (#[trigger] s1[j]).home == p;
                                assert(s0[j].home == p);
                            }
                        }
                    }
                },
            }
        } else {
            // (by the first clause of `wf`, a slot `o` holds is its home or shared)
            self.slots.set(i, Slot { home: NONE, held: NONE });
            proof {
                let s1 = self.slots@;
                assert forall|p: u32| p != NONE implies (entitled(s0, p) <==> entitled(s1, p)) by {
                    if entitled(s0, p) {
                        let j = choose|j: int| 0 <= j < s0.len() && (#[trigger] s0[j]).home == p;
                        assert(s1[j].home == p);
                    }
                    if entitled(s1, p) {
                        let j = choose|j: int| 0 <= j < s1.len() && (#[trigger] s1[j]).home == p;
                        assert(s0[j].home == p);
                    }
                }
            }
        }
    }

    /// Owner `o` becomes entitled: a shared slot it holds, else the first free shared slot,
    /// becomes its home. `false`: there is none, nothing changes. An owner that is entitled
    /// stays as it is.
    ///
    /// Proven: no slot's holder changes; `true` means `o` is entitled; nobody else's
    /// entitlement changes.
    pub fn entitle(&mut self, o: u32) -> (r: bool)
        requires
            wf(old(self).slots@),
            o != NONE,
        ensures
            wf(final(self).slots@),
            final(self).slots@.len() == old(self).slots@.len(),
            r ==> entitled(final(self).slots@, o),
            !r ==> final(self).slots@ == old(self).slots@,
            forall|k: int|
                0 <= k < final(self).slots@.len() ==> (#[trigger] final(self).slots@[k]).held == old(
                    self,
                ).slots@[k].held,
            forall|p: u32|
                p != NONE && p != o ==> (entitled(old(self).slots@, p) <==> entitled(
                    final(self).slots@,
                    p,
                )),
    {
        let ghost s0 = self.slots@;
        let home = self.home_of(o);
        if home.is_some() {
            return true;
        }
        let mine = self.shared_held_by(o);
        let pick = match mine {
            Some(k) => Some(k),
            None => self.shared_free(),
        };
        match pick {
            Some(k) => {
                let h = self.slots[k].held;
                self.slots.set(k, Slot { home: o, held: h });
                proof {
                    let s1 = self.slots@;
                    assert(s1[k as int].home == o);
                    assert forall|p: u32| p != NONE && p != o implies (entitled(s0, p) <==> entitled(
                        s1,
                        p,
                    )) by {
                        if entitled(s0, p) {
                            let j = choose|j: int| 0 <= j < s0.len() && (#[trigger] s0[j]).home == p;
                            assert(s1[j].home == p);
                        }
                        if entitled(s1, p) {
                            let j = choose|j: int| 0 <= j < s1.len() && (#[trigger] s1[j]).home == p;
                            assert(s0[j].home == p);
                        }
                    }
                }
                true
            },
            None => false,
        }
    }

    /// Owner `o` is no longer entitled: its home becomes a shared slot. `false`: it holds its
    /// home, nothing changes (give the slot back first).
    ///
    /// Proven: no slot's holder changes; `true` means `o` is not entitled; nobody else's
    /// entitlement changes.
    pub fn disentitle(&mut self, o: u32) -> (r: bool)
        requires
            wf(old(self).slots@),
            o != NONE,
        ensures
            wf(final(self).slots@),
            final(self).slots@.len() == old(self).slots@.len(),
            r ==> !entitled(final(self).slots@, o),
            !r ==> final(self).slots@ == old(self).slots@,
            forall|k: int|
                0 <= k < final(self).slots@.len() ==> (#[trigger] final(self).slots@[k]).held == old(
                    self,
                ).slots@[k].held,
            forall|p: u32|
                p != NONE && p != o ==> (entitled(old(self).slots@, p) <==> entitled(
                    final(self).slots@,
                    p,
                )),
    {
        let ghost s0 = self.slots@;
        let home = self.home_of(o);
        match home {
            None => true,
            Some(j) => {
                if self.slots[j].held != NONE {
                    return false;
                }
                self.slots.set(j, Slot { home: NONE, held: NONE });
                proof {
                    let s1 = self.slots@;
                    assert forall|k: int| 0 <= k < s1.len() implies (#[trigger] s1[k]).home != o by {
                        if k != j as int {
                            assert(s0[k].home != s0[j as int].home);
                        }
                    }
                    assert forall|p: u32| p != NONE && p != o implies (entitled(s0, p) <==> entitled(
                        s1,
                        p,
                    )) by {
                        if entitled(s0, p) {
                            let m = choose|m: int| 0 <= m < s0.len() && (#[trigger] s0[m]).home == p;
                            assert(s1[m].home == p);
                        }
                        if entitled(s1, p) {
                            let m = choose|m: int| 0 <= m < s1.len() && (#[trigger] s1[m]).home == p;
                            assert(s0[m].home == p);
                        }
                    }
                }
                true
            },
        }
    }
}

/// `x` rounded up to a multiple of `align`. `None`: it does not fit in 64 bits.
pub fn round_up(x: u64, align: u64) -> (r: Option<u64>)
    requires
        align > 0,
    ensures
        match r {
            Some(y) => y >= x && y - x < align && y % align == 0,
            None => true,
        },
{
    let rem = x % align;
    if rem == 0 {
        return Some(x);
    }
    let add = align - rem;
    if x > u64::MAX - add {
        return None;
    }
    let y = x + add;
    proof {
        let (xi, a) = (x as int, align as int);
        vstd::arithmetic::div_mod::lemma_fundamental_div_mod(xi, a);
        // y = a * (x / a) + (x % a) + (a - x % a) = a * (x / a + 1)
        vstd::arithmetic::mul::lemma_mul_is_distributive_add(a, xi / a, 1);
        assert(y as int == a * (xi / a + 1));
        vstd::arithmetic::div_mod::lemma_mod_multiples_basic(xi / a + 1, a);
        vstd::arithmetic::mul::lemma_mul_is_commutative(a, xi / a + 1);
    }
    Some(y)
}

/// Regions `i` of `lens[i]` bytes placed at `at[i]`, below `end`.
pub open spec fn placed(lens: Seq<u64>, align: u64, at: Seq<u64>, end: u64) -> bool {
    &&& at.len() == lens.len()
    &&& forall|i: int| 0 <= i < at.len() ==> (#[trigger] at[i]) + lens[i] <= end
    &&& forall|i: int| 0 <= i < at.len() ==> (#[trigger] at[i]) % align == 0
    &&& forall|i: int, j: int|
        0 <= i < j < at.len() ==> (#[trigger] at[i]) + lens[i] <= (#[trigger] at[j])
}

/// Lays regions of `lens` bytes out from `base` up, each at a multiple of `align`: their
/// offsets and the end of the last, which is the size an arena needs for them. `None`: the
/// sizes do not fit in 64 bits.
///
/// Proven ([`placed`]): no two regions overlap, each ends at or below the end returned and
/// starts on the alignment, none starts below `base`.
pub fn place(base: u64, lens: &[u64], align: u64) -> (r: Option<(Vec<u64>, u64)>)
    requires
        align > 0,
    ensures
        match r {
            Some((at, end)) => {
                &&& placed(lens@, align, at@, end)
                &&& end >= base
                &&& forall|i: int| 0 <= i < at@.len() ==> (#[trigger] at@[i]) >= base
            },
            None => true,
        },
{
    let mut at: Vec<u64> = Vec::new();
    let mut pos = match round_up(base, align) {
        Some(p) => p,
        None => {
            return None;
        },
    };
    let n = lens.len();
    let mut i: usize = 0;
    while i < n
        invariant
            i <= n,
            n == lens@.len(),
            at@.len() == i,
            align > 0,
            pos >= base,
            pos % align == 0,
            forall|k: int| 0 <= k < i ==> (#[trigger] at@[k]) + lens@[k] <= pos,
            forall|k: int| 0 <= k < i ==> (#[trigger] at@[k]) % align == 0,
            forall|k: int| 0 <= k < i ==> (#[trigger] at@[k]) >= base,
            forall|k: int, l: int| 0 <= k < l < i ==> (#[trigger] at@[k]) + lens@[k] <= (#[trigger] at@[l]),
        decreases n - i,
    {
        let len = lens[i];
        if pos > u64::MAX - len {
            return None;
        }
        let next = match round_up(pos + len, align) {
            Some(p) => p,
            None => {
                return None;
            },
        };
        at.push(pos);
        pos = next;
        i += 1;
    }
    Some((at, pos))
}

} // verus!
#[cfg(test)]
mod tests;
