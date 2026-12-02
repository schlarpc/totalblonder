//! The card's memory, sans-io (SPEC §12.1, §13.4): state machines the server drives, with
//! their objectives as Verus specifications in the source. No device, no clock, no driver.
//!
//! - [`extents`]: the encoder's device memory as extents of one size, each formatted for one
//!   kind of session, and who holds each slot; taking and giving slots, and moving a session
//!   between extents as steps (reserve, copy, commit).
//! - [`select`]: the rule of every selection made under a shortage (importance is strict),
//!   as a check run on the selection.
//! - [`budget`]: what may still be taken from the driver, what is promised to decoders, and
//!   the estimate of what a decoder takes.
//! - [`ledger`]: the decoders on the card: who is let on, what is promised to each, who was
//!   told to leave (the server's `admit::Decoders` calls it).
//! - [`blind`]: the contracts written from SPEC alone, as predicates over ghost views.
//! - [`place`] lays regions out one after another: none overlap, the end is the size.
//!
//! The specifications (`requires`, `ensures`, `invariant`, `proof`) are Verus's. The flake
//! check `proofs/x86_64-unknown-linux-gnu/variant-verus/check` verifies this crate; the workspace's compiler builds the same files
//! with the specifications erased by Verus's macro. Nothing is assumed: no `assume`, no
//! `admit`, no `external_body`.

use vstd::prelude::*;

pub mod blind;
pub mod budget;
pub mod extents;
pub mod ledger;
pub mod select;

verus! {

/// None: no session in a slot, no kind of an extent.
pub const NONE: u32 = u32::MAX;

/// `x` rounded up to a multiple of `align`.
pub open spec fn up(x: u64, align: u64) -> int {
    if x % align == 0 {
        x as int
    } else {
        x + (align - x % align)
    }
}

/// `x` rounded up to a multiple of `align`. `None`: it does not fit in 64 bits.
pub fn round_up(x: u64, align: u64) -> (r: Option<u64>)
    requires
        align > 0,
    ensures
        match r {
            Some(y) => y >= x && y - x < align && y % align == 0 && y == up(x, align),
            // (blind contract, `blind::post_round_up`: the other direction)
            None => up(x, align) > u64::MAX,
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
                // (blind contract, `blind::post_place`: one after another, nothing between
                // but the alignment; the end is that of the last, rounded up)
                &&& at@.len() > 0 ==> at@[0] == up(base, align)
                &&& forall|i: int|
                    0 < i < at@.len() ==> (#[trigger] at@[i]) == up((at@[i - 1] + lens@[i - 1]) as u64, align)
                &&& end == if at@.len() == 0 {
                    up(base, align)
                } else {
                    up((at@[at@.len() - 1] + lens@[at@.len() - 1]) as u64, align)
                }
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
            i > 0 ==> at@[0] == up(base, align),
            forall|k: int| 0 < k < i ==> (#[trigger] at@[k]) == up((at@[k - 1] + lens@[k - 1]) as u64, align),
            pos == if i == 0 {
                up(base, align)
            } else {
                up((at@[i - 1] + lens@[i - 1]) as u64, align)
            },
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
mod tests_dyn;
