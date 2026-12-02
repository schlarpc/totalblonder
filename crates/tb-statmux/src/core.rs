//! The controller's state and its steps, in whole numbers only: what the mux is promised, what
//! each encoder was told, and the order the two change in.
//!
//! Nothing here computes with floating point (the module denies it). Where a step needs a
//! judgment the allocation makes with it (how far a rate may move in one tick, whether a
//! change is worth making, what each program should have), it asks a [`Policy`] or is given
//! the targets as bit/s, and holds its own bounds around whatever comes back: a floor, a
//! ceiling, what is free of the pool. So what this module guarantees does not depend on the
//! policy's arithmetic.
//!
//! The specifications (`requires`, `ensures`, `invariant`, `proof`) are Verus's, on the
//! bodies that run: the contracts of `contracts/blind.rs`, written from SPEC §8.4 to §8.6
//! before the bodies were read, with each place where the body does not meet the blind
//! contract marked `BLIND` and classified there. Nothing is assumed: no `assume`, no `admit`,
//! no `external_body`.
#![deny(clippy::float_arithmetic, clippy::float_cmp)]

use crate::{Command, ConfigError, ProgramKey};
use vstd::prelude::*;

verus! {

// The crate's public types, defined in lib.rs outside Verus's macro, as Verus is to see them
// (the structs only name them for Verus: nothing constructs one).
#[verifier::external_type_specification]
#[allow(dead_code)]
pub struct ExProgramKey(ProgramKey);

#[verifier::external_type_specification]
#[allow(dead_code)]
pub struct ExCommand(Command);

#[verifier::external_type_specification]
#[allow(dead_code)]
pub struct ExConfigError(ConfigError);

/// A program's floor and ceiling, bit/s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    pub(crate) min_bps: u64,
    pub(crate) max_bps: u64,
}

impl Limits {
    /// A positive floor at most the ceiling.
    pub(crate) fn valid(&self) -> (r: bool)
        ensures
            r == limits_valid(*self),
    {
        self.min_bps > 0 && self.min_bps <= self.max_bps
    }
}

/// The allocation's judgments the steps ask for.
///
/// No method has a postcondition: the steps are proven for whatever these return.
pub(crate) trait Policy {
    /// The lowest rate one step down from `cur` may reach.
    fn step_down(&self, cur: u64) -> u64;

    /// The highest rate one step up from `cur` may reach.
    fn step_up(&self, cur: u64) -> u64;

    /// Whether a change of `change` from `cur` is worth making.
    fn worth(&self, cur: u64, change: u64) -> bool;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pending {
    /// Lowering to `to`: waiting for the ticket, then for its picture, then for `D`.
    Lowering { to: u64, ticket: Option<u32>, release_at: Option<u64> },
    /// The mux goes down to `to` at `at`: the access units that need the rate it has now
    /// leave the mux by then (a fallen need, or a passed-through stream ending).
    Release { to: u64, at: u64 },
}

/// Whether a program has an encoder the controller commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Elastic,
    /// No encoder: the program needs `need` bit/s.
    Inelastic { need: u64 },
}

#[derive(Debug, Clone)]
pub(crate) struct Prog {
    pub(crate) key: ProgramKey,
    pub(crate) limits: Limits,
    pub(crate) mode: Mode,
    /// What the encoder was last told.
    pub(crate) encoder: u64,
    /// What the mux delivers.
    pub(crate) mux: u64,
    pub(crate) pending: Option<Pending>,
    /// Removed ([`Core::remove_program`]): it holds its mux rate until its release, takes no
    /// part in anything else, and is gone after the release.
    pub(crate) gone: bool,
}

// ------------------------------------------------------------------------------------------
// The state's specification (contracts/blind.rs (2), as the bodies meet it).
// ------------------------------------------------------------------------------------------
pub(crate) open spec fn limits_valid(l: Limits) -> bool {
    0 < l.min_bps <= l.max_bps
}

/// An encoder the controller commands is running for this program.
pub(crate) open spec fn live(p: Prog) -> bool {
    !p.gone && p.mode is Elastic
}

/// BLIND (c): the blind `floor_of` gave a removed program 0 by saying so; the body gives it
/// the need 0 (`remove_program`), which `prog_inv` records. The same number.
pub(crate) open spec fn floor_of(p: Prog) -> int {
    match p.mode {
        Mode::Elastic => p.limits.min_bps as int,
        Mode::Inelastic { need } => need as int,
    }
}

/// BLIND (c): the blind `deficit_of` let an elastic program below its floor wait whatever it
/// had pending. The body's waits only once nothing is pending for it (a release to the
/// encoder's rate comes first). The body's is the one that keeps `prog_inv`.
pub(crate) open spec fn deficit_of(p: Prog) -> int {
    match p.mode {
        Mode::Elastic => if p.pending is None && p.limits.min_bps > p.mux {
            p.limits.min_bps - p.mux
        } else {
            0
        },
        Mode::Inelastic { need } => if need > p.mux {
            need - p.mux
        } else {
            0
        },
    }
}

pub(crate) open spec fn isum(s: Seq<int>) -> int
    decreases s.len(),
{
    if s.len() == 0 {
        0
    } else {
        isum(s.drop_last()) + s.last()
    }
}

pub(crate) open spec fn mux_seq(s: Seq<Prog>) -> Seq<int> {
    Seq::new(s.len(), |i: int| s[i].mux as int)
}

pub(crate) open spec fn floor_seq(s: Seq<Prog>) -> Seq<int> {
    Seq::new(s.len(), |i: int| floor_of(s[i]))
}

pub(crate) open spec fn deficit_seq(s: Seq<Prog>) -> Seq<int> {
    Seq::new(s.len(), |i: int| deficit_of(s[i]))
}

pub(crate) open spec fn sum_mux(s: Seq<Prog>) -> int {
    isum(mux_seq(s))
}

pub(crate) open spec fn sum_floor(s: Seq<Prog>) -> int {
    isum(floor_seq(s))
}

pub(crate) open spec fn sum_deficit(s: Seq<Prog>) -> int {
    isum(deficit_seq(s))
}

pub(crate) open spec fn target(c: Core) -> int {
    match c.pending_pool {
        Some(p) => p as int,
        None => c.pool_bps as int,
    }
}

/// What is free under the pool the allocation divides.
pub(crate) open spec fn free_of(c: Core) -> int {
    if target(c) > sum_mux(c.progs@) {
        target(c) - sum_mux(c.progs@)
    } else {
        0
    }
}

pub(crate) open spec fn has_key(s: Seq<Prog>, key: ProgramKey) -> bool {
    exists|i: int| 0 <= i < s.len() && (#[trigger] s[i]).key == key
}

pub(crate) open spec fn unique(s: Seq<Prog>) -> bool {
    forall|i: int, j: int| 0 <= i < j < s.len() ==> (#[trigger] s[i]).key != (#[trigger] s[j]).key
}

/// The per-program invariant (blind I-D, I-F, I-P, I-N, unchanged but for the first line: a
/// removed program is recorded as needing nothing; and for a lowering's `mux <= max_bps`:
/// the mux rate it holds is the rate the encoder had before it, which [`Core::refused`]
/// gives back).
pub(crate) open spec fn prog_inv(p: Prog) -> bool {
    &&& p.gone ==> (p.pending matches Some(Pending::Release { to, at }) && to == 0) && p.mode
        == (Mode::Inelastic { need: 0 })
    &&& !p.gone ==> limits_valid(p.limits)
    &&& live(p) ==> {
        &&& p.encoder <= p.mux
        &&& p.encoder <= p.limits.max_bps
        &&& match p.pending {
            None => p.mux == p.encoder,
            Some(Pending::Lowering { to, ticket, release_at }) => {
                &&& to == p.encoder
                &&& to < p.mux
                &&& p.mux <= p.limits.max_bps
                &&& (release_at is Some ==> ticket is Some)
            },
            Some(Pending::Release { to, at }) => to == p.encoder && to < p.mux,
        }
    }
    &&& (!p.gone && p.mode is Inelastic) ==> match p.pending {
        None => p.mux <= floor_of(p),
        Some(Pending::Lowering { .. }) => false,
        Some(Pending::Release { to, at }) => to == floor_of(p) && to < p.mux,
    }
}

/// The carrier invariant (blind I-E, I-G, I-S, unchanged).
///
/// I-E  `Σ mux <= pool`: the pool is never promised twice (SPEC §8.4 "Invariant").
/// I-G  `Σ floors <= target pool`: every accepted floor and need can be funded once the
///      others are down to their floors, also under a smaller pool that is on its way.
///      Every step that takes a floor or a need checks it against that pool.
/// I-S  a smaller pool asked for is smaller.
pub(crate) open spec fn core_inv(c: Core) -> bool {
    &&& unique(c.progs@)
    &&& forall|i: int| 0 <= i < c.progs@.len() ==> prog_inv(#[trigger] c.progs@[i])
    &&& sum_mux(c.progs@) <= c.pool_bps
    &&& sum_floor(c.progs@) <= target(c)
    &&& (c.pending_pool matches Some(p) ==> p < c.pool_bps)
}

pub(crate) open spec fn same(a: Core, b: Core) -> bool {
    a.pool_bps == b.pool_bps && a.pending_pool == b.pending_pool && a.progs@ == b.progs@
}

/// Only program `i` may differ.
pub(crate) open spec fn only(pre: Core, post: Core, i: int) -> bool {
    &&& post.pool_bps == pre.pool_bps
    &&& post.pending_pool == pre.pending_pool
    &&& post.progs@.len() == pre.progs@.len()
    &&& forall|j: int|
        0 <= j < pre.progs@.len() && j != i ==> #[trigger] post.progs@[j] == pre.progs@[j]
}

/// `i` is where [`Core::index`] finds `key`: the first program with it that is not removed.
pub(crate) open spec fn is_pos(s: Seq<Prog>, key: ProgramKey, i: int) -> bool {
    &&& 0 <= i < s.len()
    &&& s[i].key == key
    &&& !s[i].gone
    &&& forall|j: int| 0 <= j < i ==> !((#[trigger] s[j]).key == key && !s[j].gone)
}

pub(crate) open spec fn no_pos(s: Seq<Prog>, key: ProgramKey) -> bool {
    forall|j: int| 0 <= j < s.len() ==> !((#[trigger] s[j]).key == key && !s[j].gone)
}

/// A program waiting for rate got all of it: mux to its floor (or need); a running encoder is
/// told the floor too (after the mux); nothing is pending.
pub(crate) open spec fn funded(p: Prog) -> Prog {
    Prog {
        mux: floor_of(p) as u64,
        encoder: if live(p) {
            floor_of(p) as u64
        } else {
            p.encoder
        },
        pending: None,
        ..p
    }
}

/// `q` is `p`, or `p` funded (only a program that waits can be funded; never a removed one).
pub(crate) open spec fn same_or_funded(p: Prog, q: Prog) -> bool {
    q == p || (deficit_of(p) > 0 && q == funded(p))
}

pub(crate) open spec fn due(p: Prog, now: u64) -> bool {
    match p.pending {
        Some(Pending::Lowering { to, ticket, release_at }) => release_at matches Some(at) && at
            <= now,
        Some(Pending::Release { to, at }) => at <= now,
        None => false,
    }
}

/// A program whose pending change is due has it: the mux at `to`, nothing pending. One that
/// is not due is untouched.
pub(crate) open spec fn completed(p: Prog, now: u64) -> Prog {
    if due(p, now) {
        match p.pending {
            Some(Pending::Lowering { to, ticket, release_at }) => Prog {
                mux: to,
                pending: None,
                ..p
            },
            Some(Pending::Release { to, at }) => Prog { mux: to, pending: None, ..p },
            None => p,
        }
    } else {
        p
    }
}

/// [`Core::decreases`] on one program (blind `decreased`, unchanged).
pub(crate) open spec fn decreased(p: Prog, q: Prog, want: u64) -> bool {
    if !live(p) || p.pending is Some {
        q == p
    } else {
        q == p || {
            &&& q == Prog {
                encoder: q.encoder,
                pending: Some(
                    Pending::Lowering { to: q.encoder, ticket: None, release_at: None },
                ),
                ..p
            }
            &&& q.encoder < p.encoder
            &&& q.encoder >= p.limits.min_bps
            &&& q.encoder >= want
        }
    }
}

/// [`Core::increases`] on one program (blind `increased`, unchanged).
pub(crate) open spec fn increased(p: Prog, q: Prog, want: u64) -> bool {
    if !live(p) || p.pending is Some {
        q == p
    } else {
        q == p || {
            &&& q == Prog { encoder: q.encoder, mux: q.encoder, ..p }
            &&& q.encoder > p.encoder
            &&& q.encoder <= p.limits.max_bps
            &&& q.encoder <= want
        }
    }
}

pub(crate) open spec fn mins(l: Seq<(ProgramKey, Limits)>) -> Seq<int> {
    Seq::new(l.len(), |i: int| l[i].1.min_bps as int)
}

pub(crate) open spec fn rates_int(r: Seq<u64>) -> Seq<int> {
    Seq::new(r.len(), |i: int| r[i] as int)
}

/// Starting rates [`Core::start`] takes as they are: each within its program's limits, and
/// the sum within the pool.
pub(crate) open spec fn rates_fine(s: Seq<Prog>, rates: Seq<u64>, pool: int) -> bool {
    &&& forall|i: int|
        0 <= i < s.len() ==> s[i].limits.min_bps <= #[trigger] rates[i] <= s[i].limits.max_bps
    &&& isum(rates_int(rates)) <= pool
}

// ------------------------------------------------------------------------------------------
// Sums.
// ------------------------------------------------------------------------------------------
proof fn isum_zero(s: Seq<int>)
    requires
        forall|i: int| 0 <= i < s.len() ==> s[i] == 0,
    ensures
        isum(s) == 0,
    decreases s.len(),
{
    if s.len() > 0 {
        isum_zero(s.drop_last());
    }
}

proof fn isum_push(s: Seq<int>, v: int)
    ensures
        isum(s.push(v)) == isum(s) + v,
{
    assert(s.push(v).drop_last() =~= s);
}

proof fn isum_take_step(s: Seq<int>, k: int)
    requires
        0 <= k < s.len(),
    ensures
        isum(s.take(k + 1)) == isum(s.take(k)) + s[k],
{
    assert(s.take(k + 1).drop_last() =~= s.take(k));
}

proof fn isum_update(s: Seq<int>, i: int, v: int)
    requires
        0 <= i < s.len(),
    ensures
        isum(s.update(i, v)) == isum(s) - s[i] + v,
    decreases s.len(),
{
    if i == s.len() - 1 {
        assert(s.update(i, v).drop_last() =~= s.drop_last());
    } else {
        isum_update(s.drop_last(), i, v);
        assert(s.update(i, v).drop_last() =~= s.drop_last().update(i, v));
    }
}

proof fn isum_remove(s: Seq<int>, i: int)
    requires
        0 <= i < s.len(),
    ensures
        isum(s.remove(i)) == isum(s) - s[i],
    decreases s.len(),
{
    if i == s.len() - 1 {
        assert(s.remove(i) =~= s.drop_last());
    } else {
        isum_remove(s.drop_last(), i);
        assert(s.remove(i).drop_last() =~= s.drop_last().remove(i));
    }
}

proof fn isum_nonneg(s: Seq<int>)
    requires
        forall|i: int| 0 <= i < s.len() ==> s[i] >= 0,
    ensures
        isum(s) >= 0,
    decreases s.len(),
{
    if s.len() > 0 {
        isum_nonneg(s.drop_last());
    }
}

/// A part of a sum of non-negative terms is at most the sum.
proof fn isum_take_le(s: Seq<int>, k: int)
    requires
        forall|i: int| 0 <= i < s.len() ==> s[i] >= 0,
        0 <= k <= s.len(),
    ensures
        0 <= isum(s.take(k)) <= isum(s),
    decreases s.len() - k,
{
    if k == s.len() {
        assert(s.take(k) =~= s);
        isum_nonneg(s);
    } else {
        isum_take_le(s, k + 1);
        isum_take_step(s, k);
        isum_nonneg(s.take(k));
    }
}

proof fn isum_elem_le(s: Seq<int>, i: int)
    requires
        forall|j: int| 0 <= j < s.len() ==> s[j] >= 0,
        0 <= i < s.len(),
    ensures
        s[i] <= isum(s),
{
    isum_update(s, i, 0);
    isum_nonneg(s.update(i, 0));
}

proof fn isum_le(a: Seq<int>, b: Seq<int>)
    requires
        a.len() == b.len(),
        forall|i: int| 0 <= i < a.len() ==> a[i] <= b[i],
    ensures
        isum(a) <= isum(b),
    decreases a.len(),
{
    if a.len() > 0 {
        isum_le(a.drop_last(), b.drop_last());
    }
}

/// Of two lists, one at most the other term by term: so are their sums from any place on.
proof fn isum_suffix_le(a: Seq<int>, b: Seq<int>, m: int)
    requires
        a.len() == b.len(),
        forall|i: int| 0 <= i < a.len() ==> a[i] <= b[i],
        0 <= m <= a.len(),
    ensures
        isum(a) - isum(a.take(m)) <= isum(b) - isum(b.take(m)),
    decreases a.len() - m,
{
    if m == a.len() {
        assert(a.take(m) =~= a);
        assert(b.take(m) =~= b);
    } else {
        isum_suffix_le(a, b, m + 1);
        isum_take_step(a, m);
        isum_take_step(b, m);
    }
}

/// One program replaced: what the three sums become.
proof fn sums_set(s: Seq<Prog>, i: int, p: Prog)
    requires
        0 <= i < s.len(),
    ensures
        sum_mux(s.update(i, p)) == sum_mux(s) - s[i].mux + p.mux,
        sum_floor(s.update(i, p)) == sum_floor(s) - floor_of(s[i]) + floor_of(p),
        sum_deficit(s.update(i, p)) == sum_deficit(s) - deficit_of(s[i]) + deficit_of(p),
{
    assert(mux_seq(s.update(i, p)) =~= mux_seq(s).update(i, p.mux as int));
    assert(floor_seq(s.update(i, p)) =~= floor_seq(s).update(i, floor_of(p)));
    assert(deficit_seq(s.update(i, p)) =~= deficit_seq(s).update(i, deficit_of(p)));
    isum_update(mux_seq(s), i, p.mux as int);
    isum_update(floor_seq(s), i, floor_of(p));
    isum_update(deficit_seq(s), i, deficit_of(p));
}

proof fn sums_push(s: Seq<Prog>, p: Prog)
    ensures
        sum_mux(s.push(p)) == sum_mux(s) + p.mux,
        sum_floor(s.push(p)) == sum_floor(s) + floor_of(p),
        sum_deficit(s.push(p)) == sum_deficit(s) + deficit_of(p),
{
    assert(mux_seq(s.push(p)) =~= mux_seq(s).push(p.mux as int));
    assert(floor_seq(s.push(p)) =~= floor_seq(s).push(floor_of(p)));
    assert(deficit_seq(s.push(p)) =~= deficit_seq(s).push(deficit_of(p)));
    isum_push(mux_seq(s), p.mux as int);
    isum_push(floor_seq(s), floor_of(p));
    isum_push(deficit_seq(s), deficit_of(p));
}

proof fn sums_remove(s: Seq<Prog>, i: int)
    requires
        0 <= i < s.len(),
    ensures
        sum_mux(s.remove(i)) == sum_mux(s) - s[i].mux,
        sum_floor(s.remove(i)) == sum_floor(s) - floor_of(s[i]),
{
    assert(mux_seq(s.remove(i)) =~= mux_seq(s).remove(i));
    assert(floor_seq(s.remove(i)) =~= floor_seq(s).remove(i));
    isum_remove(mux_seq(s), i);
    isum_remove(floor_seq(s), i);
}

/// The sums' terms are not negative; the deficits are at most the floors.
proof fn sums_bounds(s: Seq<Prog>)
    ensures
        forall|i: int| 0 <= i < s.len() ==> (#[trigger] mux_seq(s)[i]) >= 0,
        forall|i: int| 0 <= i < s.len() ==> (#[trigger] floor_seq(s)[i]) >= 0,
        forall|i: int| 0 <= i < s.len() ==> (#[trigger] deficit_seq(s)[i]) >= 0,
        0 <= sum_deficit(s) <= sum_floor(s),
        0 <= sum_mux(s),
{
    isum_le(deficit_seq(s), floor_seq(s));
    isum_nonneg(deficit_seq(s));
    isum_nonneg(mux_seq(s));
}

/// One program's mux rate is at most the sum.
proof fn mux_le_sum(s: Seq<Prog>, i: int)
    requires
        0 <= i < s.len(),
    ensures
        s[i].mux <= sum_mux(s),
        floor_of(s[i]) <= sum_floor(s),
{
    sums_bounds(s);
    isum_elem_le(mux_seq(s), i);
    isum_elem_le(floor_seq(s), i);
}

/// Two places [`Core::index`] could find a key at are one.
proof fn pos_one(s: Seq<Prog>, key: ProgramKey, i: int, j: int)
    requires
        is_pos(s, key, i),
        is_pos(s, key, j),
    ensures
        i == j,
{
    if i < j {
        assert(!(s[i].key == key && !s[i].gone));
    }
    if j < i {
        assert(!(s[j].key == key && !s[j].gone));
    }
}

// ------------------------------------------------------------------------------------------
// The plant (contracts/blind.rs (3)): what the caller's execution of the commands, one at a
// time and in the order returned, makes the mux deliver and the encoders produce.
// ------------------------------------------------------------------------------------------
/// One program in the plant; `enc` is 0 where no encoder of ours runs.
#[allow(dead_code)]
pub(crate) ghost struct Rate {
    pub key: ProgramKey,
    pub enc: int,
    pub mux: int,
}

pub(crate) open spec fn rate_of(p: Prog) -> Rate {
    Rate {
        key: p.key,
        enc: if live(p) {
            p.encoder as int
        } else {
            0
        },
        mux: p.mux as int,
    }
}

/// The plant as the state has it.
pub(crate) open spec fn plant(s: Seq<Prog>) -> Seq<Rate> {
    Seq::new(s.len(), |i: int| rate_of(s[i]))
}

pub(crate) open spec fn apply(c: Command, pl: Seq<Rate>) -> Seq<Rate> {
    Seq::new(
        pl.len(),
        |i: int|
            match c {
                Command::Encoder { program, bps } => if pl[i].key == program {
                    Rate { enc: bps as int, ..pl[i] }
                } else {
                    pl[i]
                },
                Command::Mux { program, bps } => if pl[i].key == program {
                    Rate { mux: bps as int, ..pl[i] }
                } else {
                    pl[i]
                },
            },
    )
}

pub(crate) open spec fn apply_all(cmds: Seq<Command>, pl: Seq<Rate>) -> Seq<Rate>
    decreases cmds.len(),
{
    if cmds.len() == 0 {
        pl
    } else {
        apply(cmds.last(), apply_all(cmds.drop_last(), pl))
    }
}

pub(crate) open spec fn plant_muxes(pl: Seq<Rate>) -> Seq<int> {
    Seq::new(pl.len(), |i: int| pl[i].mux)
}

/// The plant is within the pool, and no encoder produces above what the mux delivers for it.
pub(crate) open spec fn plant_ok(pl: Seq<Rate>, pool: int) -> bool {
    &&& isum(plant_muxes(pl)) <= pool
    &&& forall|i: int| 0 <= i < pl.len() ==> (#[trigger] pl[i]).enc <= pl[i].mux
}

/// The commands, executed one at a time in the order returned, keep the plant within the pool
/// and every encoder under its mux rate AFTER EACH COMMAND, not only at the end: a raise
/// listed before the lowering that pays for it, or an encoder raised before its mux, fails.
pub(crate) open spec fn run_ok(cmds: Seq<Command>, pl: Seq<Rate>, pool: int) -> bool {
    forall|k: int| 0 <= k <= cmds.len() ==> plant_ok(#[trigger] apply_all(cmds.take(k), pl), pool)
}

/// From the plant as `pre` has it, the commands run within the pool at every step and leave
/// the plant exactly as `post` has it: the state is what was commanded, no more and no less.
pub(crate) open spec fn ran(pre: Seq<Prog>, cmds: Seq<Command>, post: Seq<Prog>, pool: int) -> bool {
    &&& run_ok(cmds, plant(pre), pool)
    &&& apply_all(cmds, plant(pre)) == plant(post)
}

/// What the caller does with the rate [`Core::restart`] returned, as the commands it amounts
/// to (`restart` returns none): the new stream's encoder is given `rate`, after the mux is
/// given what the program has now if that is more than it `had` (the caller reads it with the
/// new stream's first access unit, SPEC §8.5 "A new stream").
pub(crate) open spec fn restart_cmds(key: ProgramKey, had: u64, has: u64, rate: u64) -> Seq<Command> {
    if has > had {
        Seq::<Command>::empty().push(Command::Mux { program: key, bps: has }).push(
            Command::Encoder { program: key, bps: rate },
        )
    } else {
        Seq::<Command>::empty().push(Command::Encoder { program: key, bps: rate })
    }
}

proof fn apply_all_push(c: Seq<Command>, x: Command, pl: Seq<Rate>)
    ensures
        apply_all(c.push(x), pl) == apply(x, apply_all(c, pl)),
{
    assert(c.push(x).drop_last() =~= c);
    assert(c.push(x).last() == x);
}

proof fn apply_all_append(a: Seq<Command>, b: Seq<Command>, pl: Seq<Rate>)
    ensures
        apply_all(a + b, pl) == apply_all(b, apply_all(a, pl)),
    decreases b.len(),
{
    if b.len() == 0 {
        assert(a + b =~= a);
    } else {
        apply_all_append(a, b.drop_last(), pl);
        assert((a + b).drop_last() =~= a + b.drop_last());
        assert((a + b).last() == b.last());
    }
}

proof fn run_push(c: Seq<Command>, x: Command, pl: Seq<Rate>, pool: int)
    requires
        run_ok(c, pl, pool),
        plant_ok(apply(x, apply_all(c, pl)), pool),
    ensures
        run_ok(c.push(x), pl, pool),
{
    apply_all_push(c, x, pl);
    assert forall|k: int| 0 <= k <= c.push(x).len() implies plant_ok(
        #[trigger] apply_all(c.push(x).take(k), pl),
        pool,
    ) by {
        if k <= c.len() {
            assert(c.push(x).take(k) =~= c.take(k));
        } else {
            assert(c.push(x).take(k) =~= c.push(x));
        }
    }
}

proof fn run_append(a: Seq<Command>, b: Seq<Command>, pl: Seq<Rate>, pool: int)
    requires
        run_ok(a, pl, pool),
        run_ok(b, apply_all(a, pl), pool),
    ensures
        run_ok(a + b, pl, pool),
{
    assert forall|k: int| 0 <= k <= (a + b).len() implies plant_ok(
        #[trigger] apply_all((a + b).take(k), pl),
        pool,
    ) by {
        if k <= a.len() {
            assert((a + b).take(k) =~= a.take(k));
        } else {
            let kk = k - a.len();
            assert((a + b).take(k) =~= a + b.take(kk));
            apply_all_append(a, b.take(kk), pl);
            assert(plant_ok(apply_all(b.take(kk), apply_all(a, pl)), pool));
        }
    }
}

/// No command: the plant is as the state has it, if that is within the pool.
proof fn ran_none(s: Seq<Prog>, pool: int)
    requires
        sum_mux(s) <= pool,
        forall|i: int| 0 <= i < s.len() && live(#[trigger] s[i]) ==> s[i].encoder <= s[i].mux,
    ensures
        ran(s, Seq::<Command>::empty(), s, pool),
        plant_ok(plant(s), pool),
{
    assert(plant_muxes(plant(s)) =~= mux_seq(s));
    let e = Seq::<Command>::empty();
    assert forall|k: int| 0 <= k <= e.len() implies plant_ok(
        #[trigger] apply_all(e.take(k), plant(s)),
        pool,
    ) by {
        assert(e.take(k) =~= e);
    }
}

/// Two runs, one after the other.
proof fn ran_then(a: Seq<Prog>, c1: Seq<Command>, b: Seq<Prog>, c2: Seq<Command>, c: Seq<Prog>, pool: int)
    requires
        ran(a, c1, b, pool),
        ran(b, c2, c, pool),
    ensures
        ran(a, c1 + c2, c, pool),
{
    run_append(c1, c2, plant(a), pool);
    apply_all_append(c1, c2, plant(a));
}

/// The state changed in a way the plant does not see (no rate, no encoder started or stopped).
proof fn ran_same(pre: Seq<Prog>, c: Seq<Command>, a: Seq<Prog>, b: Seq<Prog>, pool: int)
    requires
        ran(pre, c, a, pool),
        a.len() == b.len(),
        forall|i: int| 0 <= i < a.len() ==> rate_of(#[trigger] b[i]) == rate_of(a[i]),
    ensures
        ran(pre, c, b, pool),
{
    assert(plant(a) =~= plant(b));
}

/// One `Mux` command: program `i` of `before` becomes `q`, which differs for the plant in
/// its mux rate only, and the plant is within the pool after it.
proof fn ran_mux(pre: Seq<Prog>, c: Seq<Command>, before: Seq<Prog>, i: int, q: Prog, pool: int)
    requires
        ran(pre, c, before, pool),
        unique(before),
        0 <= i < before.len(),
        q.key == before[i].key,
        rate_of(q) == (Rate { mux: q.mux as int, ..rate_of(before[i]) }),
        rate_of(q).enc <= q.mux,
        sum_mux(before) - before[i].mux + q.mux <= pool,
    ensures
        ran(pre, c.push(Command::Mux { program: q.key, bps: q.mux }), before.update(i, q), pool),
{
    let x = Command::Mux { program: q.key, bps: q.mux };
    let after = before.update(i, q);
    assert(c.take(c.len() as int) =~= c);
    assert(plant_ok(apply_all(c.take(c.len() as int), plant(pre)), pool));
    assert(apply(x, plant(before)) =~= plant(after)) by {
        assert forall|j: int| 0 <= j < before.len() implies #[trigger] apply(x, plant(before))[j] == plant(
            after,
        )[j] by {
            if j != i {
                if j < i {
                    assert(before[j].key != before[i].key);
                } else {
                    assert(before[i].key != before[j].key);
                }
            }
        }
    }
    sums_set(before, i, q);
    assert(plant_muxes(plant(after)) =~= mux_seq(after));
    assert(plant_muxes(plant(before)) =~= mux_seq(before));
    assert forall|j: int| 0 <= j < after.len() implies (#[trigger] plant(after)[j]).enc <= plant(
        after,
    )[j].mux by {
        if j != i {
            assert(plant(before)[j].enc <= plant(before)[j].mux);
        }
    }
    apply_all_push(c, x, plant(pre));
    run_push(c, x, plant(pre), pool);
}

/// One `Encoder` command: program `i` of `before`, with a running encoder, becomes `q`,
/// which differs for the plant in its encoder's rate only, at most its mux rate.
proof fn ran_enc(pre: Seq<Prog>, c: Seq<Command>, before: Seq<Prog>, i: int, q: Prog, pool: int)
    requires
        ran(pre, c, before, pool),
        unique(before),
        0 <= i < before.len(),
        q.key == before[i].key,
        rate_of(q) == (Rate { enc: q.encoder as int, ..rate_of(before[i]) }),
        q.encoder <= q.mux,
    ensures
        ran(
            pre,
            c.push(Command::Encoder { program: q.key, bps: q.encoder }),
            before.update(i, q),
            pool,
        ),
{
    let x = Command::Encoder { program: q.key, bps: q.encoder };
    let after = before.update(i, q);
    assert(c.take(c.len() as int) =~= c);
    assert(plant_ok(apply_all(c.take(c.len() as int), plant(pre)), pool));
    assert(apply(x, plant(before)) =~= plant(after)) by {
        assert forall|j: int| 0 <= j < before.len() implies #[trigger] apply(x, plant(before))[j] == plant(
            after,
        )[j] by {
            if j != i {
                if j < i {
                    assert(before[j].key != before[i].key);
                } else {
                    assert(before[i].key != before[j].key);
                }
            }
        }
    }
    assert(plant_muxes(plant(after)) =~= plant_muxes(plant(before)));
    assert forall|j: int| 0 <= j < after.len() implies (#[trigger] plant(after)[j]).enc <= plant(
        after,
    )[j].mux by {
        if j != i {
            assert(plant(before)[j].enc <= plant(before)[j].mux);
        }
    }
    apply_all_push(c, x, plant(pre));
    run_push(c, x, plant(pre), pool);
}

/// Programs with the keys of a list without a key twice have no key twice.
proof fn unique_keys(a: Seq<Prog>, b: Seq<Prog>)
    requires
        unique(a),
        a.len() == b.len(),
        forall|i: int| 0 <= i < a.len() ==> (#[trigger] b[i]).key == a[i].key,
    ensures
        unique(b),
{
    assert forall|i: int, j: int| 0 <= i < j < b.len() implies (#[trigger] b[i]).key != (
    #[trigger] b[j]).key by {
        assert(a[i].key != a[j].key);
    }
}

impl Prog {
    pub(crate) fn elastic(&self) -> (r: bool)
        ensures
            r == (self.mode is Elastic),
    {
        // (was `self.mode == Mode::Elastic`: Verus gives a derived `==` no meaning)
        matches!(self.mode, Mode::Elastic)
    }

    /// What the program holds of the pool at the least: its floor, or its need.
    pub(crate) fn floor(&self) -> (r: u64)
        ensures
            r == floor_of(*self),
    {
        match self.mode {
            Mode::Elastic => self.limits.min_bps,
            Mode::Inelastic { need } => need,
        }
    }

    /// What the program waits for: an inelastic one its need, an elastic one its floor (one
    /// that came back from passthrough below it: [`Core::set_elastic`]), funded at once as an
    /// inelastic need is ([`Core::decreases`] without the step limit).
    fn deficit(&self) -> (r: u64)
        ensures
            r == deficit_of(*self),
    {
        match self.mode {
            Mode::Elastic if self.pending.is_none() => self.limits.min_bps.saturating_sub(self.mux),
            Mode::Elastic => 0,
            Mode::Inelastic { need } => need.saturating_sub(self.mux),
        }
    }
}

/// One carrier's rates.
#[derive(Debug, Clone)]
pub(crate) struct Core {
    /// The pool, bit/s (elementary).
    pub(crate) pool_bps: u64,
    pub(crate) progs: Vec<Prog>,
    /// A smaller pool asked for and not yet reached.
    pub(crate) pending_pool: Option<u64>,
}

impl Core {
    /// The programs of `limits` with no rate yet ([`Core::start`]). Refused when a key is
    /// given twice, limits are not valid, or the floors do not fit the pool.
    ///
    /// The blind contract, met, with no precondition (P2, fixed): floors that do not add up
    /// within 64 bits do not fit any pool, and are refused as such. The body added them up
    /// with a `+` that wrapped (`blind_contract_tests::floors_past_64_bits_are_refused`).
    pub(crate) fn new(pool_bps: u64, limits: &[(ProgramKey, Limits)]) -> (r: Result<
        Core,
        ConfigError,
    >)
        ensures
            r is Ok <==> {
                &&& forall|i: int, j: int|
                    0 <= i < j < limits@.len() ==> (#[trigger] limits@[i]).0 != (
                    #[trigger] limits@[j]).0
                &&& forall|i: int| 0 <= i < limits@.len() ==> limits_valid(#[trigger] limits@[i].1)
                &&& isum(mins(limits@)) <= pool_bps
            },
            r matches Err(e) ==> e is Key || e is Limits || e is Floors,
            r matches Ok(c) ==> {
                &&& core_inv(c)
                &&& c.pool_bps == pool_bps
                &&& c.pending_pool is None
                &&& c.progs@.len() == limits@.len()
                &&& forall|i: int|
                    0 <= i < limits@.len() ==> #[trigger] c.progs@[i] == (Prog {
                        key: limits@[i].0,
                        limits: limits@[i].1,
                        mode: Mode::Elastic,
                        encoder: 0,
                        mux: 0,
                        pending: None,
                        gone: false,
                    })
            },
    {
        let n = limits.len();
        // (was `for (k, (key, l)) in limits.iter().enumerate()` with
        // `limits[..k].iter().any(|(o, _)| o == key)`)
        let mut k: usize = 0;
        while k < n
            invariant
                k <= n,
                n == limits@.len(),
                forall|i: int| 0 <= i < k ==> limits_valid(#[trigger] limits@[i].1),
                forall|i: int, j: int|
                    0 <= i < j < k ==> (#[trigger] limits@[i]).0 != (#[trigger] limits@[j]).0,
            decreases n - k,
        {
            let (key, l) = limits[k];
            if !l.valid() {
                return Err(ConfigError::Limits(key));
            }
            let mut j: usize = 0;
            while j < k
                invariant
                    j <= k,
                    k < n,
                    n == limits@.len(),
                    key == limits@[k as int].0,
                    forall|i: int| 0 <= i < j ==> (#[trigger] limits@[i]).0 != key,
                decreases k - j,
            {
                if limits[j].0.0 == key.0 {
                    return Err(ConfigError::Key(key));
                }
                j += 1;
            }
            k += 1;
        }
        // (was `limits.iter().map(|(_, l)| l.min_bps).sum()`)
        let mut floors: u64 = 0;
        let mut k: usize = 0;
        while k < n
            invariant
                k <= n,
                n == limits@.len(),
                floors == isum(mins(limits@).take(k as int)),
            decreases n - k,
        {
            proof {
                isum_take_step(mins(limits@), k as int);
                isum_take_le(mins(limits@), k as int + 1);
            }
            let min = limits[k].1.min_bps;
            if min > u64::MAX - floors {
                // (more than any pool)
                return Err(ConfigError::Floors(u64::MAX, pool_bps));
            }
            floors += min;
            k += 1;
        }
        proof {
            assert(mins(limits@).take(n as int) =~= mins(limits@));
        }
        if floors > pool_bps {
            return Err(ConfigError::Floors(floors, pool_bps));
        }
        // (was `limits.iter().map(|&(key, limits)| Prog { .. }).collect()`)
        let mut progs: Vec<Prog> = Vec::new();
        let mut k: usize = 0;
        while k < n
            invariant
                k <= n,
                n == limits@.len(),
                progs@.len() == k,
                forall|i: int|
                    0 <= i < k ==> #[trigger] progs@[i] == (Prog {
                        key: limits@[i].0,
                        limits: limits@[i].1,
                        mode: Mode::Elastic,
                        encoder: 0,
                        mux: 0,
                        pending: None,
                        gone: false,
                    }),
                sum_mux(progs@) == 0,
                sum_floor(progs@) == isum(mins(limits@).take(k as int)),
            decreases n - k,
        {
            let (key, l) = limits[k];
            let p = Prog {
                key,
                limits: l,
                mode: Mode::Elastic,
                encoder: 0,
                mux: 0,
                pending: None,
                gone: false,
            };
            proof {
                sums_push(progs@, p);
                isum_take_step(mins(limits@), k as int);
            }
            progs.push(p);
            k += 1;
        }
        Ok(Core { pool_bps, progs, pending_pool: None })
    }

    /// The programs start at `rates` (one each, in order), each brought within its limits
    /// and the sum within the pool: the commands that set the encoders and the mux to them.
    ///
    /// The blind contract, met (P2, fixed): whatever `rates` holds (it comes from the
    /// allocation's floating point), every program starts within its limits and the sum is
    /// within the pool; rates that already are, are taken as given. The body took them as
    /// given whatever they were, and the two bounds were preconditions on
    /// `policy::allocate`, which does not keep the second above 2^53 bit/s
    /// (`blind_contract_tests::the_starting_rates_fit_any_pool`).
    ///
    /// How: a rate outside its program's limits is brought to the nearer one; then each
    /// program in order takes of what it has above its floor only what the pool still has
    /// above every floor (those of the programs after it are kept for them).
    pub(crate) fn start(&mut self, rates: Vec<u64>) -> (cmds: Vec<Command>)
        requires
            core_inv(*old(self)),
            rates@.len() == old(self).progs@.len(),
            forall|i: int|
                0 <= i < old(self).progs@.len() ==> {
                    let p = #[trigger] old(self).progs@[i];
                    live(p) && p.mux == 0 && p.encoder == 0 && p.pending is None
                },
        ensures
            core_inv(*final(self)),
            final(self).pool_bps == old(self).pool_bps,
            final(self).pending_pool == old(self).pending_pool,
            final(self).progs@.len() == old(self).progs@.len(),
            forall|i: int|
                0 <= i < old(self).progs@.len() ==> {
                    let p = old(self).progs@[i];
                    let q = #[trigger] final(self).progs@[i];
                    &&& q == Prog { mux: q.mux, encoder: q.mux, ..p }
                    &&& p.limits.min_bps <= q.mux <= p.limits.max_bps
                },
            rates_fine(old(self).progs@, rates@, old(self).pool_bps as int) ==> forall|i: int|
                0 <= i < old(self).progs@.len() ==> (#[trigger] final(self).progs@[i]).mux
                    == rates@[i],
            ran(old(self).progs@, cmds@, final(self).progs@, old(self).pool_bps as int),
    {
        let mut cmds = Vec::new();
        let ghost fl = floor_seq(self.progs@);
        let ghost ra = rates_int(rates@);
        let ghost fine = rates_fine(self.progs@, rates@, self.pool_bps as int);
        proof {
            assert forall|i: int|
                0 <= i < self.progs@.len() && live(#[trigger] self.progs@[i]) implies self.progs@[i].encoder
                <= self.progs@[i].mux by {
                assert(prog_inv(self.progs@[i]));
            }
            ran_none(self.progs@, self.pool_bps as int);
            sums_bounds(self.progs@);
            isum_zero(mux_seq(self.progs@));
            assert(ra.take(0) =~= Seq::<int>::empty());
            assert(fl.take(0) =~= Seq::<int>::empty());
        }
        // (was `for (p, r) in self.progs.iter_mut().zip(rates)`)
        let n = self.progs.len();
        // what the pool has above the floors of the programs still to start
        let mut left = self.pool_bps - self.floors_without(n);
        let mut k: usize = 0;
        while k < n && k < rates.len()
            invariant
                k <= n,
                n == self.progs@.len(),
                n == old(self).progs@.len(),
                n == rates@.len(),
                self.pool_bps == old(self).pool_bps,
                self.pending_pool == old(self).pending_pool,
                fl == floor_seq(old(self).progs@),
                ra == rates_int(rates@),
                fine == rates_fine(old(self).progs@, rates@, old(self).pool_bps as int),
                isum(fl) <= self.pool_bps,
                forall|i: int|
                    0 <= i < k ==> {
                        let p = old(self).progs@[i];
                        let q = #[trigger] self.progs@[i];
                        &&& q == Prog { mux: q.mux, encoder: q.mux, ..p }
                        &&& p.limits.min_bps <= q.mux <= p.limits.max_bps
                    },
                forall|i: int| k <= i < n ==> #[trigger] self.progs@[i] == old(self).progs@[i],
                sum_mux(self.progs@) + left == self.pool_bps - isum(fl) + isum(fl.take(k as int)),
                fine ==> forall|i: int| 0 <= i < k ==> (#[trigger] self.progs@[i]).mux == rates@[i],
                fine ==> left == self.pool_bps - isum(fl) - isum(ra.take(k as int)) + isum(
                    fl.take(k as int),
                ),
                forall|i: int| 0 <= i < n ==> (#[trigger] old(self).progs@[i]).mux == 0,
                forall|i: int| 0 <= i < n ==> live(#[trigger] old(self).progs@[i]) && old(self).progs@[i].encoder == 0,
                forall|i: int| 0 <= i < n ==> limits_valid((#[trigger] old(self).progs@[i]).limits),
                unique(old(self).progs@),
                ran(old(self).progs@, cmds@, self.progs@, self.pool_bps as int),
            decreases n - k,
        {
            let ghost before = self.progs@;
            let ghost out0 = cmds@;
            let ghost left0 = left;
            proof {
                assert(before[k as int] == old(self).progs@[k as int]);
                assert(limits_valid(old(self).progs@[k as int].limits));
                assert(fl[k as int] == before[k as int].limits.min_bps);
                isum_take_step(fl, k as int);
                isum_take_step(ra, k as int);
                assert(ra[k as int] == rates@[k as int]);
            }
            let lim = self.progs[k].limits;
            // within the limits
            let want = if rates[k] < lim.min_bps {
                lim.min_bps
            } else if rates[k] > lim.max_bps {
                lim.max_bps
            } else {
                rates[k]
            };
            // and within what the pool has above the floors
            let extra = if want - lim.min_bps > left {
                left
            } else {
                want - lim.min_bps
            };
            proof {
                if fine {
                    // the rates from here on are at least the floors from here on
                    assert forall|i: int| 0 <= i < fl.len() implies fl[i] <= ra[i] by {
                        assert(live(old(self).progs@[i]));
                        assert(ra[i] == rates@[i]);
                    }
                    isum_suffix_le(fl, ra, k as int + 1);
                    assert(extra == want - lim.min_bps);
                    assert(want == rates@[k as int]);
                }
            }
            let r = lim.min_bps + extra;
            left -= extra;
            self.progs[k].encoder = r;
            self.progs[k].mux = r;
            proof {
                assert(before[k as int].mux == 0);
                assert(self.progs@ =~= before.update(k as int, self.progs@[k as int]));
                sums_set(before, k as int, self.progs@[k as int]);
            }
            cmds.push(Command::Mux { program: self.progs[k].key, bps: r });
            cmds.push(Command::Encoder { program: self.progs[k].key, bps: r });
            proof {
                let pool = self.pool_bps as int;
                let q = self.progs@[k as int];
                let g1 = Prog { mux: r, ..before[k as int] };
                assert forall|i: int| 0 <= i < n implies (#[trigger] before[i]).key == old(self).progs@[i].key by {
                    if i < k {
                        assert(self.progs@[i] == before[i]);
                    }
                }
                unique_keys(old(self).progs@, before);
                assert forall|i: int| 0 <= i < fl.len() implies fl[i] >= 0 by {}
                isum_take_le(fl, k as int + 1);
                ran_mux(old(self).progs@, out0, before, k as int, g1, pool);
                unique_keys(before, before.update(k as int, g1));
                ran_enc(
                    old(self).progs@,
                    out0.push(Command::Mux { program: q.key, bps: r }),
                    before.update(k as int, g1),
                    k as int,
                    q,
                    pool,
                );
                assert(before.update(k as int, g1).update(k as int, q) =~= self.progs@);
            }
            k += 1;
        }
        proof {
            assert(fl.take(n as int) =~= fl);
            assert(floor_seq(self.progs@) =~= fl);
            assert forall|i: int| 0 <= i < n implies prog_inv(#[trigger] self.progs@[i]) by {
                assert(prog_inv(old(self).progs@[i]));
            }
            assert forall|i: int, j: int| 0 <= i < j < n implies (#[trigger] self.progs@[i]).key
                != (#[trigger] self.progs@[j]).key by {
                assert(old(self).progs@[i].key != old(self).progs@[j].key);
            }
        }
        cmds
    }

    /// BLIND (c): the blind contract had `index` find a removed program too ("its key stays
    /// taken"). It does not: a removed program takes no more changes; its key is kept taken
    /// by [`Core::add_program`], which looks at every program.
    pub(crate) fn index(&self, key: ProgramKey) -> (r: Option<usize>)
        ensures
            match r {
                Some(i) => is_pos(self.progs@, key, i as int),
                None => no_pos(self.progs@, key),
            },
    {
        // (a removed program waiting for its release takes no more changes)
        // (was `self.progs.iter().position(|p| p.key == key && !p.gone)`)
        let mut k: usize = 0;
        while k < self.progs.len()
            invariant
                k <= self.progs@.len(),
                forall|j: int| 0 <= j < k ==> !((#[trigger] self.progs@[j]).key == key
                    && !self.progs@[j].gone),
            decreases self.progs.len() - k,
        {
            if self.progs[k].key.0 == key.0 && !self.progs[k].gone {
                return Some(k);
            }
            k += 1;
        }
        None
    }

    pub(crate) fn prog(&self, key: ProgramKey) -> (r: Option<&Prog>)
        ensures
            match r {
                Some(p) => p.key == key && exists|i: int|
                    0 <= i < self.progs@.len() && #[trigger] self.progs@[i] == *p,
                None => !has_key(self.progs@, key),
            },
    {
        // (was `self.progs.iter().find(|p| p.key == key)`)
        let mut k: usize = 0;
        while k < self.progs.len()
            invariant
                k <= self.progs@.len(),
                forall|j: int| 0 <= j < k ==> (#[trigger] self.progs@[j]).key != key,
            decreases self.progs.len() - k,
        {
            if self.progs[k].key.0 == key.0 {
                return Some(&self.progs[k]);
            }
            k += 1;
        }
        None
    }

    fn prog_mut(&mut self, key: ProgramKey) -> (r: Option<&mut Prog>)
        ensures
            match r {
                Some(p) => exists|i: int|
                    0 <= i < old(self).progs@.len() && #[trigger] old(self).progs@[i] == *p
                        && p.key == key && final(self).progs@ == old(self).progs@.update(
                        i,
                        *final(p),
                    ) && final(self).pool_bps == old(self).pool_bps && final(self).pending_pool
                        == old(self).pending_pool,
                None => same(*final(self), *old(self)) && !has_key(old(self).progs@, key),
            },
    {
        // (was `self.progs.iter_mut().find(|p| p.key == key)`)
        let mut k: usize = 0;
        while k < self.progs.len()
            invariant
                same(*self, *old(self)),
                k <= self.progs@.len(),
                forall|j: int| 0 <= j < k ==> (#[trigger] self.progs@[j]).key != key,
            decreases self.progs.len() - k,
        {
            if self.progs[k].key.0 == key.0 {
                return Some(&mut self.progs[k]);
            }
            k += 1;
        }
        None
    }

    /// The floors of every program but `i`: an elastic program's floor, an inelastic one's need.
    fn floors_without(&self, i: usize) -> (r: u64)
        requires
            sum_floor(self.progs@) <= u64::MAX,
        ensures
            r == sum_floor(self.progs@) - (if i < self.progs@.len() {
                floor_of(self.progs@[i as int])
            } else {
                0
            }),
    {
        // (was `.iter().enumerate().filter(|&(k, _)| k != i).map(|(_, p)| p.floor()).sum()`)
        let mut sum: u64 = 0;
        let mut k: usize = 0;
        let n = self.progs.len();
        while k < n
            invariant
                k <= n,
                n == self.progs@.len(),
                sum_floor(self.progs@) <= u64::MAX,
                sum == isum(floor_seq(self.progs@).take(k as int)) - (if i < k {
                    floor_of(self.progs@[i as int])
                } else {
                    0
                }),
            decreases n - k,
        {
            proof {
                sums_bounds(self.progs@);
                isum_take_step(floor_seq(self.progs@), k as int);
                isum_take_le(floor_seq(self.progs@), k as int + 1);
                isum_take_le(floor_seq(self.progs@), k as int);
            }
            if k != i {
                sum += self.progs[k].floor();
            }
            k += 1;
        }
        proof {
            assert(floor_seq(self.progs@).take(n as int) =~= floor_seq(self.progs@));
        }
        sum
    }

    /// The floors of every program but `i` and one more floor or need `x`; `None` when they
    /// do not add up within 64 bits, which is more than any pool.
    fn floors_with(&self, i: usize, x: u64) -> (r: Option<u64>)
        requires
            sum_floor(self.progs@) <= u64::MAX,
        ensures
            match r {
                Some(v) => v == sum_floor(self.progs@) - (if i < self.progs@.len() {
                    floor_of(self.progs@[i as int])
                } else {
                    0
                }) + x,
                None => sum_floor(self.progs@) - (if i < self.progs@.len() {
                    floor_of(self.progs@[i as int])
                } else {
                    0
                }) + x > u64::MAX,
            },
    {
        let others = self.floors_without(i);
        if x > u64::MAX - others {
            None
        } else {
            Some(others + x)
        }
    }

    /// [`crate::Controller::restart`], the rates' part.
    ///
    /// The blind contract's `restart_holds` (`final.mux >= old.mux`: the call itself frees
    /// nothing), met since `release_at` is given (F1, fixed): the old stream is delivered at
    /// the rate the program has until its last access unit has left the mux, so a new rate
    /// below it is a pending release to that time, as in `set_inelastic` and `set_elastic`,
    /// not a mux rate counted down at once. The plant: the caller's use of the rate returned
    /// is [`restart_cmds`], and it runs within the pool, the mux before the encoder (`ran`).
    ///
    /// The blind contract's `restart_ok`, met (F2, fixed): the floors are checked against the
    /// pool the allocation divides, the smaller one if one is on its way, as `set_limits`,
    /// `set_inelastic`, `add_program` and `request_pool` check them. They were checked
    /// against `pool_bps`, and the body verified only under a precondition no caller kept
    /// (`floor_fits_or_not_at_all`, gone): a floor accepted that way kept the smaller pool
    /// from ever being reached
    /// (`blind_contract_tests::a_floor_accepted_while_the_pool_shrinks_fits_the_smaller_pool`).
    ///
    /// What the blind contract had and the body does not meet:
    ///
    /// - BLIND (c): "never more than it had" (taken as `rate <= old.mux`). The body raises a
    ///   program that is below its new floor toward it, from what is free of `pool_bps`
    ///   (the doc of `Controller::restart` says so now).
    /// - BLIND (c): a release is kept only while it still goes down (`r < mux`), and its
    ///   time is the later of the one it had and `release_at` (the blind contract, written
    ///   for a `restart` without a time, kept the one it had): two streams' access units
    ///   may still be queued, the passed-through one's and the encoder's that ends now.
    pub(crate) fn restart(&mut self, key: ProgramKey, limits: Limits, release_at: u64) -> (r: Result<
        u64,
        ConfigError,
    >)
        requires
            core_inv(*old(self)),
        ensures
            core_inv(*final(self)),
            r is Err ==> same(*final(self), *old(self)),
            no_pos(old(self).progs@, key) ==> r is Err,
            r matches Err(ConfigError::Key(k)) ==> no_pos(old(self).progs@, key),
            r matches Err(ConfigError::Limits(k)) ==> !limits_valid(limits),
            forall|i: int|
                is_pos(old(self).progs@, key, i) ==> {
                    let p = old(self).progs@[i];
                    let q = final(self).progs@[i];
                    &&& (r is Ok <==> {
                        &&& p.mode is Elastic
                        &&& limits_valid(limits)
                        &&& sum_floor(old(self).progs@) - floor_of(p) + limits.min_bps <= target(
                            *old(self),
                        )
                    })
                    &&& (r matches Ok(rate) ==> {
                        let capped = if p.mux < limits.max_bps {
                            p.mux
                        } else {
                            limits.max_bps
                        };
                        let room = old(self).pool_bps - (sum_mux(old(self).progs@) - p.mux);
                        &&& only(*old(self), *final(self), i)
                        &&& q.key == p.key && q.mode == p.mode && q.gone == p.gone
                        &&& q.limits == limits
                        &&& q.encoder == rate
                        &&& rate == (if capped >= limits.min_bps {
                            capped
                        } else if limits.min_bps <= room {
                            limits.min_bps
                        } else {
                            room as u64
                        })
                        // blind clauses that hold
                        &&& rate <= limits.max_bps
                        &&& (p.mux >= limits.min_bps ==> rate >= limits.min_bps && rate <= p.mux)
                        &&& (p.pending is None && limits.min_bps <= p.encoder <= limits.max_bps
                            ==> rate == p.encoder)
                        &&& !(q.pending matches Some(Pending::Lowering { .. }))
                        // `restart_holds`: the call frees nothing
                        &&& q.mux >= p.mux
                        // a lower rate is a release at the time given, or at a later one that
                        // was pending; nothing else is left pending
                        &&& if rate < p.mux {
                            &&& q.mux == p.mux
                            &&& q.pending == Some(
                                Pending::Release {
                                    to: rate,
                                    at: match p.pending {
                                        Some(Pending::Release { to, at }) if at > release_at => at,
                                        _ => release_at,
                                    },
                                },
                            )
                        } else {
                            q.pending is None && q.mux == rate
                        }
                        // the plant: the mux before the encoder, each within the pool
                        &&& ran(
                            old(self).progs@,
                            restart_cmds(key, p.mux, q.mux, rate),
                            final(self).progs@,
                            old(self).pool_bps as int,
                        )
                    })
                },
    {
        if !limits.valid() {
            return Err(ConfigError::Limits(key));
        }
        let i = self.index(key).ok_or(ConfigError::Key(key))?;
        proof {
            assert forall|j: int| is_pos(self.progs@, key, j) implies j == i by {
                pos_one(self.progs@, key, j, i as int);
            }
            sums_bounds(self.progs@);
            mux_le_sum(self.progs@, i as int);
        }
        let p = &self.progs[i];
        if !p.elastic() {
            return Err(ConfigError::Mode(key));
        }
        let Some(floors) = self.floors_with(i, limits.min_bps) else {
            return Err(ConfigError::Floors(u64::MAX, self.target_pool()));
        };
        if floors > self.target_pool() {
            return Err(ConfigError::Floors(floors, self.target_pool()));
        }
        // what the mux delivers for it is what the pool has committed to it
        let (had, mux) = (p.mux, p.mux);
        // what it had, capped by the new ceiling; the new floor only if the pool allows
        let mut r = had.min(limits.max_bps);
        if r < limits.min_bps {
            let others: u64 = self.committed() - mux;
            r = limits.min_bps.min(self.pool_bps.saturating_sub(others));
        }
        let ghost before = self.progs@;
        let p = &mut self.progs[i];
        p.limits = limits;
        p.encoder = r;
        if r < mux {
            // The old stream's last access units still need the rate the program has, and
            // so may a passed-through stream's before it (a release already pending): the
            // mux keeps it until both have left, then goes down to the new stream's rate.
            let at = match p.pending {
                Some(Pending::Release { at, .. }) if at > release_at => at,
                _ => release_at,
            };
            p.pending = Some(Pending::Release { to: r, at });
        } else {
            p.pending = None;
            p.mux = r;
        }
        proof {
            let pool = self.pool_bps as int;
            let q = self.progs@[i as int];
            let none = Seq::<Command>::empty();
            assert forall|j: int|
                0 <= j < before.len() && live(#[trigger] before[j]) implies before[j].encoder
                <= before[j].mux by {
                assert(prog_inv(before[j]));
            }
            ran_none(before, pool);
            if r > mux {
                let g1 = Prog { mux: r, ..before[i as int] };
                ran_mux(before, none, before, i as int, g1, pool);
                unique_keys(before, before.update(i as int, g1));
                ran_enc(
                    before,
                    none.push(Command::Mux { program: q.key, bps: r }),
                    before.update(i as int, g1),
                    i as int,
                    q,
                    pool,
                );
                assert(before.update(i as int, g1).update(i as int, q) =~= self.progs@);
            } else {
                ran_enc(before, none, before, i as int, q, pool);
                assert(before.update(i as int, q) =~= self.progs@);
            }
            assert(ran(before, restart_cmds(key, mux, q.mux, r), self.progs@, pool));
        }
        proof {
            assert(self.progs@ =~= before.update(i as int, self.progs@[i as int]));
            sums_set(before, i as int, self.progs@[i as int]);
            assert forall|a: int, b: int| 0 <= a < b < self.progs@.len() implies (
            #[trigger] self.progs@[a]).key != (#[trigger] self.progs@[b]).key by {
                assert(before[a].key != before[b].key);
            }
            assert forall|j: int| 0 <= j < self.progs@.len() implies prog_inv(
                #[trigger] self.progs@[j],
            ) by {
                assert(prog_inv(before[j]));
            }
        }
        Ok(r)
    }

    /// [`crate::Controller::set_limits`], the rates' part.
    ///
    /// The blind contract, met (the error for another ceiling is `Limits`).
    pub(crate) fn set_limits(&mut self, key: ProgramKey, limits: Limits) -> (r: Result<
        (),
        ConfigError,
    >)
        requires
            core_inv(*old(self)),
        ensures
            core_inv(*final(self)),
            r is Err ==> same(*final(self), *old(self)),
            no_pos(old(self).progs@, key) ==> r is Err,
            forall|i: int|
                is_pos(old(self).progs@, key, i) ==> {
                    let p = old(self).progs@[i];
                    &&& (r is Ok <==> {
                        &&& limits_valid(limits)
                        &&& limits.max_bps == p.limits.max_bps
                        &&& sum_floor(old(self).progs@) - floor_of(p) + (if p.mode is Elastic {
                            limits.min_bps as int
                        } else {
                            floor_of(p)
                        }) <= target(*old(self))
                    })
                    &&& (r is Ok ==> only(*old(self), *final(self), i) && final(self).progs@[i]
                        == Prog { limits: limits, ..p })
                },
    {
        if !limits.valid() {
            return Err(ConfigError::Limits(key));
        }
        let i = self.index(key).ok_or(ConfigError::Key(key))?;
        proof {
            assert forall|j: int| is_pos(self.progs@, key, j) implies j == i by {
                pos_one(self.progs@, key, j, i as int);
            }
            sums_bounds(self.progs@);
            mux_le_sum(self.progs@, i as int);
        }
        let p = &self.progs[i];
        if p.limits.max_bps != limits.max_bps {
            return Err(ConfigError::Limits(key));
        }
        let floor = match p.mode {
            Mode::Elastic => limits.min_bps,
            Mode::Inelastic { need } => need,
        };
        let pool = self.target_pool();
        let Some(floors) = self.floors_with(i, floor) else {
            return Err(ConfigError::Floors(u64::MAX, pool));
        };
        if floors > pool {
            return Err(ConfigError::Floors(floors, pool));
        }
        let ghost before = self.progs@;
        self.progs[i].limits = limits;
        proof {
            assert(self.progs@ =~= before.update(i as int, self.progs@[i as int]));
            sums_set(before, i as int, self.progs@[i as int]);
            assert forall|a: int, b: int| 0 <= a < b < self.progs@.len() implies (
            #[trigger] self.progs@[a]).key != (#[trigger] self.progs@[b]).key by {
                assert(before[a].key != before[b].key);
            }
            assert forall|j: int| 0 <= j < self.progs@.len() implies prog_inv(
                #[trigger] self.progs@[j],
            ) by {
                assert(prog_inv(before[j]));
            }
        }
        Ok(())
    }

    /// [`crate::Controller::set_inelastic`] up to the funding of the need: the program is
    /// inelastic from here, and what is free goes to those that wait. The caller then lowers
    /// the others while [`Core::funding`].
    ///
    /// The blind contract, met, but for BLIND (c): a need of 0 is refused (`Range`); the
    /// blind contract accepted it.
    pub(crate) fn set_inelastic(&mut self, key: ProgramKey, need_bps: u64, release_at: u64) -> (r:
        Result<Vec<Command>, ConfigError>)
        requires
            core_inv(*old(self)),
        ensures
            core_inv(*final(self)),
            r is Err ==> same(*final(self), *old(self)),
            no_pos(old(self).progs@, key) ==> r is Err,
            final(self).pool_bps == old(self).pool_bps,
            final(self).pending_pool == old(self).pending_pool,
            final(self).progs@.len() == old(self).progs@.len(),
            forall|i: int|
                is_pos(old(self).progs@, key, i) ==> {
                    let p = old(self).progs@[i];
                    let q = final(self).progs@[i];
                    let m = Prog {
                        mode: Mode::Inelastic { need: need_bps },
                        pending: if need_bps < p.mux {
                            Some(Pending::Release { to: need_bps, at: release_at })
                        } else {
                            None
                        },
                        ..p
                    };
                    &&& (r is Ok <==> need_bps > 0 && sum_floor(old(self).progs@) - floor_of(p)
                        + need_bps <= target(*old(self)))
                    &&& (r is Ok ==> {
                        &&& same_or_funded(m, q)
                        // the blind clauses, which follow
                        &&& q.mode == Mode::Inelastic { need: need_bps }
                        &&& q.encoder == p.encoder
                        &&& (need_bps > p.mux ==> (q.mux == p.mux || q.mux == need_bps)
                            && q.pending is None)
                        &&& (need_bps < p.mux ==> q.mux == p.mux && q.pending == Some(
                            Pending::Release { to: need_bps, at: release_at },
                        ))
                        &&& (need_bps == p.mux ==> q.mux == p.mux && q.pending is None)
                        &&& forall|j: int|
                            0 <= j < old(self).progs@.len() && j != i ==> same_or_funded(
                                old(self).progs@[j],
                                #[trigger] final(self).progs@[j],
                            )
                    })
                    // the plant, from the program inelastic (its encoder is the caller's to stop)
                    &&& (r matches Ok(cmds) ==> ran(
                        old(self).progs@.update(i, m),
                        cmds@,
                        final(self).progs@,
                        old(self).pool_bps as int,
                    ))
                },
    {
        let i = self.index(key).ok_or(ConfigError::Key(key))?;
        proof {
            assert forall|j: int| is_pos(self.progs@, key, j) implies j == i by {
                pos_one(self.progs@, key, j, i as int);
            }
            sums_bounds(self.progs@);
            mux_le_sum(self.progs@, i as int);
        }
        let p = &self.progs[i];
        if need_bps == 0 {
            return Err(ConfigError::Range("an inelastic need must be positive"));
        }
        let Some(floors) = self.floors_with(i, need_bps) else {
            return Err(ConfigError::Floors(u64::MAX, self.target_pool()));
        };
        if floors > self.target_pool() {
            return Err(ConfigError::Floors(floors, self.target_pool()));
        }
        let mux = p.mux;
        let ghost before = self.progs@;
        let p = &mut self.progs[i];
        p.mode = Mode::Inelastic { need: need_bps };
        // (was `(need_bps < mux).then_some(Pending::Release { .. })`)
        p.pending = if need_bps < mux {
            Some(Pending::Release { to: need_bps, at: release_at })
        } else {
            None
        };
        proof {
            assert(self.progs@ =~= before.update(i as int, self.progs@[i as int]));
            sums_set(before, i as int, self.progs@[i as int]);
            assert forall|a: int, b: int| 0 <= a < b < self.progs@.len() implies (
            #[trigger] self.progs@[a]).key != (#[trigger] self.progs@[b]).key by {
                assert(before[a].key != before[b].key);
            }
            assert forall|j: int| 0 <= j < self.progs@.len() implies prog_inv(
                #[trigger] self.progs@[j],
            ) by {
                assert(prog_inv(before[j]));
            }
        }
        Ok(self.fund())
    }

    /// [`crate::Controller::set_elastic`], the rates' part.
    ///
    /// The blind contract's `set_elastic_ok`, met (F2, fixed as in `restart`): the floors are
    /// checked against the pool the allocation divides
    /// (`blind_contract_tests::a_floor_accepted_by_set_elastic_while_the_pool_shrinks_is_reached`).
    ///
    /// What the blind contract had and the body does not meet:
    ///
    /// - BLIND (c): the blind start rate of a program below its new floor was the floor or
    ///   what it has, nothing between. The body starts it at whatever is free up to the
    ///   floor; the rest is a deficit [`Core::fund`] makes up.
    pub(crate) fn set_elastic(&mut self, key: ProgramKey, limits: Limits, release_at: u64) -> (r:
        Result<Vec<Command>, ConfigError>)
        requires
            core_inv(*old(self)),
        ensures
            core_inv(*final(self)),
            r is Err ==> same(*final(self), *old(self)),
            no_pos(old(self).progs@, key) ==> r is Err,
            final(self).pool_bps == old(self).pool_bps,
            final(self).pending_pool == old(self).pending_pool,
            final(self).progs@.len() == old(self).progs@.len(),
            forall|i: int|
                is_pos(old(self).progs@, key, i) ==> {
                    let p = old(self).progs@[i];
                    let q = final(self).progs@[i];
                    let capped = if p.mux < limits.max_bps {
                        p.mux
                    } else {
                        limits.max_bps
                    };
                    let room = target(*old(self)) - (sum_mux(old(self).progs@) - p.mux);
                    let rate = if capped >= limits.min_bps {
                        capped as int
                    } else if limits.min_bps <= room {
                        limits.min_bps as int
                    } else if room > p.mux {
                        room
                    } else {
                        p.mux as int
                    };
                    let m = Prog {
                        mode: Mode::Elastic,
                        limits: limits,
                        encoder: rate as u64,
                        mux: if rate > p.mux {
                            rate as u64
                        } else {
                            p.mux
                        },
                        pending: if rate < p.mux {
                            Some(Pending::Release { to: rate as u64, at: release_at })
                        } else {
                            None
                        },
                        ..p
                    };
                    &&& (r is Ok <==> {
                        &&& p.mode is Inelastic
                        &&& limits_valid(limits)
                        &&& sum_floor(old(self).progs@) - floor_of(p) + limits.min_bps <= target(
                            *old(self),
                        )
                    })
                    &&& (r matches Ok(cmds) ==> {
                        &&& same_or_funded(m, q)
                        &&& cmds@.len() >= 1
                        &&& forall|j: int|
                            0 <= j < old(self).progs@.len() && j != i ==> same_or_funded(
                                old(self).progs@[j],
                                #[trigger] final(self).progs@[j],
                            )
                    })
                },
            // the plant: the mux before the encoder, every command within the pool
            r matches Ok(cmds) ==> ran(
                old(self).progs@,
                cmds@,
                final(self).progs@,
                old(self).pool_bps as int,
            ),
    {
        if !limits.valid() {
            return Err(ConfigError::Limits(key));
        }
        let i = self.index(key).ok_or(ConfigError::Key(key))?;
        proof {
            assert forall|j: int| is_pos(self.progs@, key, j) implies j == i by {
                pos_one(self.progs@, key, j, i as int);
            }
            sums_bounds(self.progs@);
            mux_le_sum(self.progs@, i as int);
        }
        let p = &self.progs[i];
        if p.elastic() {
            return Err(ConfigError::Mode(key));
        }
        let Some(floors) = self.floors_with(i, limits.min_bps) else {
            return Err(ConfigError::Floors(u64::MAX, self.target_pool()));
        };
        if floors > self.target_pool() {
            return Err(ConfigError::Floors(floors, self.target_pool()));
        }
        let mux = p.mux;
        let others = self.committed() - mux;
        let mut r = mux.min(limits.max_bps);
        if r < limits.min_bps {
            r = limits.min_bps.min(self.target_pool().saturating_sub(others).max(mux));
        }
        let ghost before = self.progs@;
        let p = &mut self.progs[i];
        p.mode = Mode::Elastic;
        p.limits = limits;
        p.encoder = r;
        p.pending = None;
        let mut out = Vec::new();
        if r > mux {
            p.mux = r;
            out.push(Command::Mux { program: self.progs[i].key, bps: r });
        } else if r < mux {
            p.pending = Some(Pending::Release { to: r, at: release_at });
        }
        out.push(Command::Encoder { program: self.progs[i].key, bps: r });
        proof {
            let pool = self.pool_bps as int;
            let q = self.progs@[i as int];
            let none = Seq::<Command>::empty();
            assert forall|j: int|
                0 <= j < before.len() && live(#[trigger] before[j]) implies before[j].encoder
                <= before[j].mux by {
                assert(prog_inv(before[j]));
            }
            ran_none(before, pool);
            if r > mux {
                let g1 = Prog { mux: r, ..before[i as int] };
                ran_mux(before, none, before, i as int, g1, pool);
                unique_keys(before, before.update(i as int, g1));
                ran_enc(
                    before,
                    none.push(Command::Mux { program: q.key, bps: r }),
                    before.update(i as int, g1),
                    i as int,
                    q,
                    pool,
                );
                assert(before.update(i as int, g1).update(i as int, q) =~= self.progs@);
            } else {
                ran_enc(before, none, before, i as int, q, pool);
                assert(before.update(i as int, q) =~= self.progs@);
            }
            assert(ran(before, out@, self.progs@, pool));
        }
        proof {
            assert(self.progs@ =~= before.update(i as int, self.progs@[i as int]));
            sums_set(before, i as int, self.progs@[i as int]);
            assert forall|a: int, b: int| 0 <= a < b < self.progs@.len() implies (
            #[trigger] self.progs@[a]).key != (#[trigger] self.progs@[b]).key by {
                assert(before[a].key != before[b].key);
            }
            assert forall|j: int| 0 <= j < self.progs@.len() implies prog_inv(
                #[trigger] self.progs@[j],
            ) by {
                assert(prog_inv(before[j]));
            }
        }
        // what is now free goes first to any inelastic program still waiting
        // (was `out.extend(self.fund())`)
        let ghost own = out@;
        let ghost mid = self.progs@;
        let mut funded = self.fund();
        proof {
            ran_then(before, own, mid, funded@, self.progs@, self.pool_bps as int);
        }
        out.append(&mut funded);
        Ok(out)
    }

    /// [`crate::Controller::add_program`] up to the funding of the floor (as
    /// [`Core::set_inelastic`]).
    ///
    /// The blind contract, met.
    pub(crate) fn add_program(&mut self, key: ProgramKey, limits: Limits) -> (r: Result<
        Vec<Command>,
        ConfigError,
    >)
        requires
            core_inv(*old(self)),
        ensures
            core_inv(*final(self)),
            r is Err ==> same(*final(self), *old(self)),
            r is Ok <==> {
                &&& !has_key(old(self).progs@, key)
                &&& limits_valid(limits)
                &&& sum_floor(old(self).progs@) + limits.min_bps <= target(*old(self))
            },
            r matches Err(ConfigError::Key(k)) ==> has_key(old(self).progs@, key),
            r matches Err(ConfigError::Limits(k)) ==> !limits_valid(limits),
            r is Ok ==> {
                let n = old(self).progs@.len() as int;
                let fresh = Prog {
                    key,
                    limits,
                    mode: Mode::Elastic,
                    encoder: 0,
                    mux: 0,
                    pending: None,
                    gone: false,
                };
                &&& final(self).pool_bps == old(self).pool_bps
                &&& final(self).pending_pool == old(self).pending_pool
                &&& final(self).progs@.len() == n + 1
                &&& same_or_funded(fresh, final(self).progs@[n])
                &&& forall|j: int|
                    0 <= j < n ==> same_or_funded(
                        old(self).progs@[j],
                        #[trigger] final(self).progs@[j],
                    )
            },
            // the plant, from the program there with nothing
            r matches Ok(cmds) ==> ran(
                old(self).progs@.push(
                    Prog {
                        key,
                        limits,
                        mode: Mode::Elastic,
                        encoder: 0,
                        mux: 0,
                        pending: None,
                        gone: false,
                    },
                ),
                cmds@,
                final(self).progs@,
                old(self).pool_bps as int,
            ),
    {
        if !limits.valid() {
            return Err(ConfigError::Limits(key));
        }
        // (was `self.progs.iter().any(|p| p.key == key)`)
        let n = self.progs.len();
        let mut k: usize = 0;
        while k < n
            invariant
                k <= n,
                n == self.progs@.len(),
                core_inv(*self),
                same(*self, *old(self)),
                forall|j: int| 0 <= j < k ==> (#[trigger] self.progs@[j]).key != key,
            decreases n - k,
        {
            if self.progs[k].key.0 == key.0 {
                return Err(ConfigError::Key(key));
            }
            k += 1;
        }
        // (was `self.progs.iter().map(Prog::floor).sum::<u64>() + limits.min_bps`)
        let mut floors: u64 = 0;
        let mut k: usize = 0;
        while k < n
            invariant
                k <= n,
                n == self.progs@.len(),
                core_inv(*self),
                same(*self, *old(self)),
                !has_key(self.progs@, key),
                floors == isum(floor_seq(self.progs@).take(k as int)),
            decreases n - k,
        {
            proof {
                sums_bounds(self.progs@);
                isum_take_step(floor_seq(self.progs@), k as int);
                isum_take_le(floor_seq(self.progs@), k as int + 1);
            }
            floors += self.progs[k].floor();
            k += 1;
        }
        proof {
            assert(floor_seq(self.progs@).take(n as int) =~= floor_seq(self.progs@));
        }
        if limits.min_bps > u64::MAX - floors {
            // (more than any pool)
            return Err(ConfigError::Floors(u64::MAX, self.target_pool()));
        }
        let floors = floors + limits.min_bps;
        if floors > self.target_pool() {
            return Err(ConfigError::Floors(floors, self.target_pool()));
        }
        let p = Prog {
            key,
            limits,
            mode: Mode::Elastic,
            encoder: 0,
            mux: 0,
            pending: None,
            gone: false,
        };
        proof {
            sums_push(self.progs@, p);
        }
        self.progs.push(p);
        Ok(self.fund())
    }

    /// [`crate::Controller::remove_program`], the rates' part.
    ///
    /// The blind contract, met.
    pub(crate) fn remove_program(&mut self, key: ProgramKey, release_at: u64) -> (r: Result<
        (),
        ConfigError,
    >)
        requires
            core_inv(*old(self)),
        ensures
            core_inv(*final(self)),
            r is Err ==> same(*final(self), *old(self)),
            r is Ok <==> !no_pos(old(self).progs@, key),
            forall|i: int|
                #![trigger is_pos(old(self).progs@, key, i)]
                is_pos(old(self).progs@, key, i) ==> {
                    &&& only(*old(self), *final(self), i)
                    &&& final(self).progs@[i] == Prog {
                        gone: true,
                        mode: Mode::Inelastic { need: 0 },
                        pending: Some(Pending::Release { to: 0, at: release_at }),
                        ..old(self).progs@[i]
                    }
                },
    {
        let i = self.index(key).ok_or(ConfigError::Key(key))?;
        proof {
            assert forall|j: int| is_pos(self.progs@, key, j) implies j == i by {
                pos_one(self.progs@, key, j, i as int);
            }
            sums_bounds(self.progs@);
        }
        let ghost before = self.progs@;
        let p = &mut self.progs[i];
        p.gone = true;
        p.mode = Mode::Inelastic { need: 0 };
        p.pending = Some(Pending::Release { to: 0, at: release_at });
        proof {
            assert(self.progs@ =~= before.update(i as int, self.progs@[i as int]));
            sums_set(before, i as int, self.progs@[i as int]);
            assert forall|a: int, b: int| 0 <= a < b < self.progs@.len() implies (
            #[trigger] self.progs@[a]).key != (#[trigger] self.progs@[b]).key by {
                assert(before[a].key != before[b].key);
            }
            assert forall|j: int| 0 <= j < self.progs@.len() implies prog_inv(
                #[trigger] self.progs@[j],
            ) by {
                assert(prog_inv(before[j]));
            }
        }
        Ok(())
    }

    /// [`crate::Controller::request_pool`].
    ///
    /// The blind contract, met (a smaller pool the mux rates fit under is the pool at once).
    pub(crate) fn request_pool(&mut self, bps: u64) -> (r: Result<(), ConfigError>)
        requires
            core_inv(*old(self)),
        ensures
            core_inv(*final(self)),
            r is Ok <==> sum_floor(old(self).progs@) <= bps,
            r is Err ==> same(*final(self), *old(self)),
            r matches Err(e) ==> e is Floors,
            r is Ok ==> {
                &&& final(self).progs@ == old(self).progs@
                &&& (bps >= old(self).pool_bps || sum_mux(old(self).progs@) <= bps ==> final(self).pool_bps == bps && final(self).pending_pool is None)
                &&& (bps < old(self).pool_bps && sum_mux(old(self).progs@) > bps ==> final(self).pool_bps == old(self).pool_bps && final(self).pending_pool == Some(bps))
            },
    {
        // (was `self.progs.iter().map(Prog::floor).sum()`)
        let n = self.progs.len();
        let mut floors: u64 = 0;
        let mut k: usize = 0;
        while k < n
            invariant
                k <= n,
                n == self.progs@.len(),
                core_inv(*self),
                same(*self, *old(self)),
                floors == isum(floor_seq(self.progs@).take(k as int)),
            decreases n - k,
        {
            proof {
                sums_bounds(self.progs@);
                isum_take_step(floor_seq(self.progs@), k as int);
                isum_take_le(floor_seq(self.progs@), k as int + 1);
            }
            floors += self.progs[k].floor();
            k += 1;
        }
        proof {
            assert(floor_seq(self.progs@).take(n as int) =~= floor_seq(self.progs@));
        }
        if floors > bps {
            return Err(ConfigError::Floors(floors, bps));
        }
        if bps >= self.pool_bps {
            self.pool_bps = bps;
            self.pending_pool = None;
        } else {
            self.pending_pool = Some(bps);
            self.settle();
        }
        Ok(())
    }

    /// A smaller pool asked for becomes the pool once the mux rates fit under it.
    ///
    /// The blind contract, met.
    #[allow(clippy::collapsible_if)]
    fn settle(&mut self)
        requires
            core_inv(*old(self)),
        ensures
            core_inv(*final(self)),
            final(self).progs@ == old(self).progs@,
            match old(self).pending_pool {
                Some(p) if sum_mux(old(self).progs@) <= p => final(self).pool_bps == p && final(self).pending_pool is None,
                _ => final(self).pool_bps == old(self).pool_bps && final(self).pending_pool == old(self).pending_pool,
            },
    {
        // (was `if let Some(p) = self.pending_pool && self.committed() <= p`: Verus takes no
        // `let` in a chain of conditions)
        if let Some(p) = self.pending_pool {
            if self.committed() <= p {
                self.pool_bps = p;
                self.pending_pool = None;
            }
        }
    }

    /// The pool the allocation divides: a smaller one asked for, else the pool.
    pub(crate) fn target_pool(&self) -> (r: u64)
        ensures
            r == target(*self),
    {
        self.pending_pool.unwrap_or(self.pool_bps)
    }

    /// The sum of the mux rates now: never above the pool.
    pub(crate) fn committed(&self) -> (r: u64)
        requires
            sum_mux(self.progs@) <= u64::MAX,
        ensures
            r == sum_mux(self.progs@),
    {
        // (was `self.progs.iter().map(|p| p.mux).sum()`)
        let n = self.progs.len();
        let mut sum: u64 = 0;
        let mut k: usize = 0;
        while k < n
            invariant
                k <= n,
                n == self.progs@.len(),
                sum_mux(self.progs@) <= u64::MAX,
                sum == isum(mux_seq(self.progs@).take(k as int)),
            decreases n - k,
        {
            proof {
                sums_bounds(self.progs@);
                isum_take_step(mux_seq(self.progs@), k as int);
                isum_take_le(mux_seq(self.progs@), k as int + 1);
            }
            sum += self.progs[k].mux;
            k += 1;
        }
        proof {
            assert(mux_seq(self.progs@).take(n as int) =~= mux_seq(self.progs@));
        }
        sum
    }

    /// [`crate::Controller::ticket`]: the encoder of program `key` returned `ticket` when it
    /// was given the rate `bps`.
    ///
    /// The blind contract, met: a lowering that waits for its ticket has it; one that has a
    /// ticket keeps it; nothing else changes. And the blind contract's part for the callers
    /// ("the ticket is the one of the LAST `Command::Encoder` of the program"), which the
    /// server did not keep where a program joins (P1,
    /// `blind_contract_tests::a_program_joining_is_delivered_at_the_rate_its_encoder_was_given`),
    /// is checked here as far as the core can see it: the ticket is taken only when the rate
    /// the encoder was given is the lowering's. A ticket for any other rate changes nothing,
    /// since an access unit that carries it was not coded under the lowering.
    pub(crate) fn ticket(&mut self, key: ProgramKey, bps: u64, ticket: u32)
        requires
            core_inv(*old(self)),
        ensures
            core_inv(*final(self)),
            final(self).pool_bps == old(self).pool_bps,
            final(self).pending_pool == old(self).pending_pool,
            final(self).progs@.len() == old(self).progs@.len(),
            forall|i: int|
                0 <= i < old(self).progs@.len() ==> {
                    let p = old(self).progs@[i];
                    let q = #[trigger] final(self).progs@[i];
                    match p.pending {
                        Some(Pending::Lowering { to, ticket: None, release_at }) if p.key == key
                            && to == bps => q == Prog {
                            pending: Some(
                                Pending::Lowering { to, ticket: Some(ticket), release_at: None },
                            ),
                            ..p
                        },
                        _ => q == p,
                    }
                },
    {
        // (was `self.prog_mut(key).and_then(|p| p.pending.as_mut())` in one `if let`)
        let ghost before = self.progs@;
        if let Some(p) = self.prog_mut(key) {
            let ghost p0 = *p;
            match p.pending {
                Some(Pending::Lowering { to, ticket: None, .. }) if to == bps => {
                    p.pending = Some(
                        Pending::Lowering { to, ticket: Some(ticket), release_at: None },
                    );
                },
                _ => {},
            }
            proof {
                assert(prog_inv(p0) ==> prog_inv(*p));
                assert(floor_of(*p) == floor_of(p0) && p.mux == p0.mux && p.key == p0.key);
            }
        }
        proof {
            Self::one_changed(before, self.progs@, key);
        }
    }

    /// [`crate::Controller::refused`]: the last `Command::Encoder` of program `key` was not
    /// executed (its encoder refused the rate, or it has none yet).
    ///
    /// Not in the blind contract, which left the report of every ticket to the callers
    /// (`ticket_post`, "the caller's part"); no caller can keep that when the encoder
    /// refuses (P3, `blind_contract_tests::a_lowering_the_encoder_refuses_does_not_hold_`
    /// `the_program_for_good`). Written to T5 ("nothing stalls") and T3 ("a lowering
    /// completes only on evidence"), in both directions: a lowering that waits for its
    /// ticket is taken back, the encoder counted at the rate it had before the command (the
    /// mux rate, I-P) and nothing pending, so the mux rate does not move; a lowering that
    /// has its ticket stays (the encoder took that rate), and so does everything else.
    pub(crate) fn refused(&mut self, key: ProgramKey)
        requires
            core_inv(*old(self)),
        ensures
            core_inv(*final(self)),
            final(self).pool_bps == old(self).pool_bps,
            final(self).pending_pool == old(self).pending_pool,
            final(self).progs@.len() == old(self).progs@.len(),
            forall|i: int|
                0 <= i < old(self).progs@.len() ==> {
                    let p = old(self).progs@[i];
                    let q = #[trigger] final(self).progs@[i];
                    match p.pending {
                        Some(Pending::Lowering { to, ticket: None, release_at }) if p.key == key
                            => q == Prog { encoder: p.mux, pending: None, ..p },
                        _ => q == p,
                    }
                },
    {
        let ghost before = self.progs@;
        if let Some(p) = self.prog_mut(key) {
            let ghost p0 = *p;
            if let Some(Pending::Lowering { ticket: None, .. }) = p.pending {
                p.encoder = p.mux;
                p.pending = None;
            }
            proof {
                assert(prog_inv(p0) ==> prog_inv(*p));
                assert(floor_of(*p) == floor_of(p0) && p.mux == p0.mux && p.key == p0.key);
            }
        }
        proof {
            Self::one_changed(before, self.progs@, key);
        }
    }

    /// One program of `a` replaced by one with its key, mux rate and floor, and its invariant
    /// if it had it: what holds of `a` holds of `b`.
    proof fn one_changed(a: Seq<Prog>, b: Seq<Prog>, key: ProgramKey)
        requires
            a.len() == b.len(),
            unique(a),
            forall|i: int| 0 <= i < a.len() ==> prog_inv(#[trigger] a[i]),
            forall|i: int|
                0 <= i < a.len() ==> {
                    &&& (#[trigger] b[i]).key == a[i].key
                    &&& b[i].mux == a[i].mux
                    &&& floor_of(b[i]) == floor_of(a[i])
                    &&& prog_inv(b[i])
                    &&& (a[i].key != key ==> b[i] == a[i])
                },
        ensures
            unique(b),
            forall|i: int| 0 <= i < b.len() ==> prog_inv(#[trigger] b[i]),
            sum_mux(b) == sum_mux(a),
            sum_floor(b) == sum_floor(a),
    {
        assert(mux_seq(b) =~= mux_seq(a));
        assert(floor_seq(b) =~= floor_seq(a));
        assert forall|i: int, j: int| 0 <= i < j < b.len() implies (#[trigger] b[i]).key != (
        #[trigger] b[j]).key by {
            assert(a[i].key != a[j].key);
        }
    }

    /// An access unit of an elastic program `key`, decoded at `dts`, coded under the rate
    /// change of `ticket`: a lowering that waited for it has its release time.
    ///
    /// BLIND, an error in the contract (settled 2026-12-02): SPEC §8.6 said "the first access
    /// unit whose ticket is that one or newer", and the blind contract had `ticket >= t`.
    /// The body takes only the ticket itself, and that is right. The core knows of a ticket
    /// only what [`Core::ticket`] was told: that it is of the lowering's rate. A newer ticket
    /// is of a rate this core did not command (it commands none while the lowering is
    /// pending), which may be a higher one: it is no evidence that the encoder is under the
    /// lowering's rate (T3). "Or newer" is the encoder's wrapper's to resolve, which knows
    /// the order of its own tickets (`totalblonder::encode::x264`: the first access unit
    /// with the lowering's ticket or a newer one is reported with the lowering's; the
    /// MPEG-2 encoder gives each ticket to the first picture it applies to). SPEC §8.6 says
    /// so now. The rest of the blind contract is met: only a lowering that has its ticket
    /// and no release time gets one, and only once.
    #[allow(clippy::collapsible_if)]
    pub(crate) fn access_unit(&mut self, key: ProgramKey, dts: u64, ticket: u32)
        requires
            core_inv(*old(self)),
        ensures
            core_inv(*final(self)),
            final(self).pool_bps == old(self).pool_bps,
            final(self).pending_pool == old(self).pending_pool,
            final(self).progs@.len() == old(self).progs@.len(),
            forall|i: int|
                0 <= i < old(self).progs@.len() ==> {
                    let p = old(self).progs@[i];
                    let q = #[trigger] final(self).progs@[i];
                    match p.pending {
                        Some(Pending::Lowering { to, ticket: Some(t), release_at: None })
                            if p.key == key && ticket == t => q == Prog {
                            pending: Some(
                                Pending::Lowering { to, ticket: Some(t), release_at: Some(dts) },
                            ),
                            ..p
                        },
                        _ => q == p,
                    }
                },
    {
        let ghost before = self.progs@;
        let Some(p) = self.prog_mut(key) else {
            return ;
        };
        let ghost p0 = *p;
        // (was one `if let .. && ticket == *t`)
        if let Some(Pending::Lowering { ticket: Some(t), release_at: r @ None, .. }) =
            p.pending.as_mut() {
            if ticket == *t {
                // The picture entered the mux queue at dts − D under the new rate; the old rate is
                // owed for D after that (the encoder's model, `tb_m2v_rate::vbv`): until dts.
                *r = Some(dts);
            }
        }
        proof {
            assert(prog_inv(p0) ==> prog_inv(*p));
            assert(floor_of(*p) == floor_of(p0) && p.mux == p0.mux && p.key == p0.key);
            Self::one_changed(before, self.progs@, key);
        }
    }

    /// [`crate::Controller::poll`].
    ///
    /// The blind contract's state part, met: every due lowering and release is completed and
    /// only those (`completed`); exactly the removed programs whose release was due are
    /// dropped; a smaller pool becomes the pool if what is then committed fits; whoever
    /// waits and fits is funded; afterwards nothing is due and nobody waits whose deficit
    /// is free.
    ///
    /// BLIND (c), V11: the body commands `Mux { bps: 0 }` for a removed program at its
    /// release, which the blind `accounted` forbade (a command for a program no longer in
    /// the list). The caller drops it (no session).
    pub(crate) fn poll(&mut self, now: u64) -> (out: Vec<Command>)
        requires
            core_inv(*old(self)),
        ensures
            core_inv(*final(self)),
            final(self).progs@.len() <= old(self).progs@.len(),
            // every program left is one there was, with its due change made, and funded or not
            forall|j: int|
                0 <= j < final(self).progs@.len() ==> Self::came_from(
                    old(self).progs@,
                    now,
                    #[trigger] final(self).progs@[j],
                ),
            // every program whose removal was not due is left
            forall|i: int|
                0 <= i < old(self).progs@.len() && !(old(self).progs@[i].gone && due(
                    old(self).progs@[i],
                    now,
                )) ==> has_key(final(self).progs@, (#[trigger] old(self).progs@[i]).key),
            // the pool
            match old(self).pending_pool {
                Some(p) => (final(self).pool_bps == old(self).pool_bps && final(self).pending_pool
                    == old(self).pending_pool && sum_mux(final(self).progs@) > p) || (final(self).pool_bps == p && final(self).pending_pool is None),
                None => final(self).pool_bps == old(self).pool_bps && final(self).pending_pool
                    is None,
            },
            // progress
            forall|j: int|
                0 <= j < final(self).progs@.len() ==> !due(#[trigger] final(self).progs@[j], now),
            final(self).pending_pool == old(self).pending_pool ==> forall|j: int|
                0 <= j < final(self).progs@.len() && deficit_of(#[trigger] final(self).progs@[j])
                    > 0 ==> deficit_of(final(self).progs@[j]) > free_of(*final(self)),
            // the plant: the lowerings, then (the removed programs dropped) the raises
            Self::poll_ran(
                old(self).progs@,
                now,
                out@,
                final(self).progs@,
                old(self).pool_bps as int,
            ),
    {
        let mut out = Vec::new();
        proof {
            assert forall|i: int|
                0 <= i < self.progs@.len() && live(#[trigger] self.progs@[i]) implies self.progs@[i].encoder
                <= self.progs@[i].mux by {
                assert(prog_inv(self.progs@[i]));
            }
            ran_none(self.progs@, self.pool_bps as int);
        }
        // (was `for p in self.progs.iter_mut()` with `continue` for a program not due)
        let n = self.progs.len();
        let mut k: usize = 0;
        while k < n
            invariant
                k <= n,
                n == self.progs@.len(),
                n == old(self).progs@.len(),
                self.pool_bps == old(self).pool_bps,
                self.pending_pool == old(self).pending_pool,
                core_inv(*old(self)),
                forall|i: int|
                    0 <= i < k ==> #[trigger] self.progs@[i] == completed(old(self).progs@[i], now),
                forall|i: int| k <= i < n ==> #[trigger] self.progs@[i] == old(self).progs@[i],
                sum_mux(self.progs@) <= sum_mux(old(self).progs@),
                floor_seq(self.progs@) =~= floor_seq(old(self).progs@),
                ran(old(self).progs@, out@, self.progs@, self.pool_bps as int),
            decreases n - k,
        {
            let ghost before = self.progs@;
            let ghost out0 = out@;
            let p = &mut self.progs[k];
            let due = match p.pending {
                Some(Pending::Lowering { to, release_at: Some(at), .. }) if now >= at => Some(to),
                Some(Pending::Release { to, at }) if now >= at => Some(to),
                _ => None,
            };
            if let Some(to) = due {
                p.mux = to;
                p.pending = None;
                out.push(Command::Mux { program: p.key, bps: to });
                proof {
                    assert(before[k as int] == old(self).progs@[k as int]);
                    assert(prog_inv(before[k as int]));
                    assert(self.progs@ =~= before.update(k as int, self.progs@[k as int]));
                    sums_set(before, k as int, self.progs@[k as int]);
                    assert forall|i: int| 0 <= i < n implies (#[trigger] before[i]).key == old(
                        self,
                    ).progs@[i].key by {
                        assert(prog_inv(old(self).progs@[i]));
                    }
                    unique_keys(old(self).progs@, before);
                    ran_mux(
                        old(self).progs@,
                        out0,
                        before,
                        k as int,
                        self.progs@[k as int],
                        self.pool_bps as int,
                    );
                }
            } else {
                proof {
                    assert(self.progs@ =~= before);
                }
            }
            k += 1;
        }
        let ghost mid = self.progs@;
        proof {
            assert forall|i: int| 0 <= i < n implies Self::mid_inv(#[trigger] mid[i]) by {
                assert(prog_inv(old(self).progs@[i]));
            }
            assert forall|a: int, b: int| 0 <= a < b < n implies (#[trigger] mid[a]).key != (
            #[trigger] mid[b]).key by {
                assert(old(self).progs@[a].key != old(self).progs@[b].key);
            }
        }
        // (a removed program whose release has come is gone)
        // (was `self.progs.retain(|p| !(p.gone && p.pending.is_none()))`)
        let ghost mut idx: Seq<int> = Seq::new(n as nat, |j: int| j);
        let ghost mut pos: Seq<int> = Seq::new(n as nat, |i: int| i);
        let mut k: usize = 0;
        while k < self.progs.len()
            invariant
                k <= self.progs@.len(),
                self.progs@.len() <= n,
                n == mid.len(),
                self.pool_bps == old(self).pool_bps,
                self.pending_pool == old(self).pending_pool,
                unique(self.progs@),
                forall|j: int|
                    0 <= j < self.progs@.len() ==> Self::mid_inv(#[trigger] self.progs@[j]),
                forall|j: int| 0 <= j < k ==> !Self::removable(#[trigger] self.progs@[j]),
                Self::tracks(mid, self.progs@, idx, pos),
                sum_mux(self.progs@) == sum_mux(mid),
                sum_floor(self.progs@) == sum_floor(mid),
            decreases self.progs@.len() - k,
        {
            if self.progs[k].gone && self.progs[k].pending.is_none() {
                proof {
                    sums_remove(self.progs@, k as int);
                    assert(Self::mid_inv(self.progs@[k as int]));
                    let r = Self::drop_step(mid, self.progs@, idx, pos, k as int);
                    idx = r.0;
                    pos = r.1;
                }
                self.progs.remove(k);
            } else {
                k += 1;
            }
        }
        proof {
            assert forall|j: int| 0 <= j < self.progs@.len() implies prog_inv(
                #[trigger] self.progs@[j],
            ) by {
                assert(Self::mid_inv(self.progs@[j]));
                assert(!Self::removable(self.progs@[j]));
            }
        }
        let ghost kept = self.progs@;
        let ghost lows = out@;
        // (was `out.extend(self.fund())`)
        let mut funded = self.fund();
        let ghost raises = funded@;
        out.append(&mut funded);
        self.settle();
        proof {
            Self::poll_done(old(self).progs@, mid, kept, self.progs@, idx, pos, now);
            assert(mid =~= Self::mid_of(old(self).progs@, now));
            assert(out@.take(lows.len() as int) =~= lows);
            assert(out@.skip(lows.len() as int) =~= raises);
            assert(Self::poll_ran_at(
                old(self).progs@,
                now,
                out@,
                self.progs@,
                old(self).pool_bps as int,
                lows.len() as int,
                kept,
            ));
        }
        out
    }

    /// The programs with their due changes made.
    pub(crate) open spec fn mid_of(pre: Seq<Prog>, now: u64) -> Seq<Prog> {
        Seq::new(pre.len(), |i: int| completed(pre[i], now))
    }

    /// [`Core::poll`]'s commands in the plant: the first `k` make the due changes, each a
    /// lowering, each within the pool; then, with the removed programs whose release was made
    /// dropped (`kept`: they deliver nothing, so the sum is the same), the rest are the
    /// raises of the programs that waited, each within the pool.
    pub(crate) open spec fn poll_ran_at(
        pre: Seq<Prog>,
        now: u64,
        cmds: Seq<Command>,
        fin: Seq<Prog>,
        pool: int,
        k: int,
        kept: Seq<Prog>,
    ) -> bool {
        &&& 0 <= k <= cmds.len()
        &&& ran(pre, cmds.take(k), Self::mid_of(pre, now), pool)
        &&& sum_mux(kept) == sum_mux(Self::mid_of(pre, now))
        &&& ran(kept, cmds.skip(k), fin, pool)
    }

    pub(crate) open spec fn poll_ran(pre: Seq<Prog>, now: u64, cmds: Seq<Command>, fin: Seq<Prog>, pool: int) -> bool {
        exists|k: int, kept: Seq<Prog>| #[trigger] Self::poll_ran_at(pre, now, cmds, fin, pool, k, kept)
    }

    /// `q` is a program of `pre` whose removal was not due at `now`, with its due change
    /// made, and funded or not.
    pub(crate) open spec fn came_from(pre: Seq<Prog>, now: u64, q: Prog) -> bool {
        exists|i: int|
            0 <= i < pre.len() && !(pre[i].gone && due(pre[i], now)) && same_or_funded(
                completed(#[trigger] pre[i], now),
                q,
            )
    }

    /// What [`Core::poll`] drops: a removed program whose release was made.
    pub(crate) open spec fn removable(p: Prog) -> bool {
        p.gone && p.pending is None
    }

    /// `cur` is `mid` less some of its removable programs, in order: `idx` says where each
    /// program of `cur` was in `mid`, `pos` where each program of `mid` that is not
    /// removable is in `cur`.
    pub(crate) open spec fn tracks(mid: Seq<Prog>, cur: Seq<Prog>, idx: Seq<int>, pos: Seq<int>) -> bool {
        &&& idx.len() == cur.len()
        &&& pos.len() == mid.len()
        &&& forall|j: int|
            0 <= j < cur.len() ==> 0 <= #[trigger] idx[j] < mid.len() && cur[j] == mid[idx[j]]
        &&& forall|i: int|
            0 <= i < mid.len() && !Self::removable(mid[i]) ==> 0 <= #[trigger] pos[i] < cur.len()
                && idx[pos[i]] == i
    }

    /// One removable program dropped from `cur`.
    proof fn drop_step(mid: Seq<Prog>, cur: Seq<Prog>, idx: Seq<int>, pos: Seq<int>, k: int) -> (r: (
        Seq<int>,
        Seq<int>,
    ))
        requires
            Self::tracks(mid, cur, idx, pos),
            0 <= k < cur.len(),
            Self::removable(cur[k]),
            unique(cur),
            forall|j: int| 0 <= j < cur.len() ==> Self::mid_inv(#[trigger] cur[j]),
            forall|j: int| 0 <= j < k ==> !Self::removable(#[trigger] cur[j]),
        ensures
            Self::tracks(mid, cur.remove(k), r.0, r.1),
            unique(cur.remove(k)),
            forall|j: int|
                0 <= j < cur.remove(k).len() ==> Self::mid_inv(#[trigger] cur.remove(k)[j]),
            forall|j: int| 0 <= j < k ==> !Self::removable(#[trigger] cur.remove(k)[j]),
    {
        let after = cur.remove(k);
        let idx2 = idx.remove(k);
        let pos2 = Seq::new(
            pos.len(),
            |i: int|
                if pos[i] > k {
                    pos[i] - 1
                } else {
                    pos[i]
                },
        );
        assert forall|j: int| 0 <= j < after.len() implies 0 <= #[trigger] idx2[j] < mid.len()
            && after[j] == mid[idx2[j]] by {
            let jj = if j < k {
                j
            } else {
                j + 1
            };
            assert(idx2[j] == idx[jj]);
            assert(after[j] == cur[jj]);
        }
        assert forall|i: int| 0 <= i < mid.len() && !Self::removable(mid[i]) implies 0
            <= #[trigger] pos2[i] < after.len() && idx2[pos2[i]] == i by {
            let pj = pos[i];
            assert(idx[pj] == i);
            assert(cur[k] == mid[idx[k]]);
            assert(pj != k);
            if pj > k {
                assert(idx2[pj - 1] == idx[pj]);
            } else {
                assert(idx2[pj] == idx[pj]);
            }
        }
        assert forall|a: int, b: int| 0 <= a < b < after.len() implies (#[trigger] after[a]).key
            != (#[trigger] after[b]).key by {
            let aa = if a < k {
                a
            } else {
                a + 1
            };
            let bb = if b < k {
                b
            } else {
                b + 1
            };
            assert(cur[aa].key != cur[bb].key);
        }
        assert forall|j: int| 0 <= j < after.len() implies Self::mid_inv(#[trigger] after[j]) by {
            let jj = if j < k {
                j
            } else {
                j + 1
            };
            assert(Self::mid_inv(cur[jj]));
        }
        assert forall|j: int| 0 <= j < k implies !Self::removable(#[trigger] after[j]) by {
            assert(after[j] == cur[j]);
        }
        (idx2, pos2)
    }

    /// [`Core::poll`]'s membership and progress, from what its three parts did.
    proof fn poll_done(
        pre: Seq<Prog>,
        mid: Seq<Prog>,
        kept: Seq<Prog>,
        fin: Seq<Prog>,
        idx: Seq<int>,
        pos: Seq<int>,
        now: u64,
    )
        requires
            mid.len() == pre.len(),
            forall|i: int| 0 <= i < pre.len() ==> prog_inv(#[trigger] pre[i]),
            forall|i: int| 0 <= i < pre.len() ==> #[trigger] mid[i] == completed(pre[i], now),
            Self::tracks(mid, kept, idx, pos),
            forall|j: int| 0 <= j < kept.len() ==> !Self::removable(#[trigger] kept[j]),
            fin.len() == kept.len(),
            forall|j: int| 0 <= j < kept.len() ==> same_or_funded(kept[j], #[trigger] fin[j]),
        ensures
            forall|j: int| 0 <= j < fin.len() ==> Self::came_from(pre, now, #[trigger] fin[j]),
            forall|i: int|
                0 <= i < pre.len() && !(pre[i].gone && due(pre[i], now)) ==> has_key(
                    fin,
                    (#[trigger] pre[i]).key,
                ),
            forall|j: int| 0 <= j < fin.len() ==> !due(#[trigger] fin[j], now),
    {
        assert forall|j: int| 0 <= j < fin.len() implies Self::came_from(
            pre,
            now,
            #[trigger] fin[j],
        ) by {
            let i = idx[j];
            assert(kept[j] == mid[i]);
            assert(mid[i] == completed(pre[i], now));
            assert(prog_inv(pre[i]));
            assert(!Self::removable(kept[j]));
            assert(same_or_funded(kept[j], fin[j]));
            assert(same_or_funded(completed(pre[i], now), fin[j]));
        }
        assert forall|i: int|
            0 <= i < pre.len() && !(pre[i].gone && due(pre[i], now)) implies has_key(
            fin,
            (#[trigger] pre[i]).key,
        ) by {
            assert(prog_inv(pre[i]));
            assert(mid[i] == completed(pre[i], now));
            assert(!Self::removable(mid[i]));
            let j = pos[i];
            assert(idx[j] == i);
            assert(kept[j] == mid[i]);
            assert(same_or_funded(kept[j], fin[j]));
            assert(fin[j].key == pre[i].key);
        }
        assert forall|j: int| 0 <= j < fin.len() implies !due(#[trigger] fin[j], now) by {
            let i = idx[j];
            assert(kept[j] == mid[i]);
            assert(mid[i] == completed(pre[i], now));
            assert(same_or_funded(kept[j], fin[j]));
        }
    }

    /// Between `poll`'s completions and its drop of the removed programs: a removed program
    /// whose release was made has nothing left.
    pub(crate) open spec fn mid_inv(p: Prog) -> bool {
        prog_inv(p) || (p.gone && p.pending is None && p.mux == 0 && p.mode == (Mode::Inelastic {
            need: 0,
        }))
    }

    /// Raises every inelastic program whose whole deficit is free, in program order.
    ///
    /// The blind contract, met: all of a deficit or none of it, never a removed program,
    /// never beyond the pool the allocation divides; afterwards nobody waits whose deficit
    /// is free.
    pub(crate) fn fund(&mut self) -> (out: Vec<Command>)
        requires
            core_inv(*old(self)),
        ensures
            core_inv(*final(self)),
            final(self).pool_bps == old(self).pool_bps,
            final(self).pending_pool == old(self).pending_pool,
            final(self).progs@.len() == old(self).progs@.len(),
            forall|j: int|
                0 <= j < old(self).progs@.len() ==> same_or_funded(
                    old(self).progs@[j],
                    #[trigger] final(self).progs@[j],
                ),
            forall|j: int|
                0 <= j < final(self).progs@.len() && deficit_of(#[trigger] final(self).progs@[j])
                    > 0 ==> deficit_of(final(self).progs@[j]) > free_of(*final(self)),
            sum_mux(final(self).progs@) >= sum_mux(old(self).progs@),
            sum_mux(final(self).progs@) > sum_mux(old(self).progs@) ==> sum_mux(
                final(self).progs@,
            ) <= target(*old(self)),
            out@.len() == 0 ==> final(self).progs@ == old(self).progs@,
            // the plant: every command in its order within the pool, the state what was commanded
            ran(old(self).progs@, out@, final(self).progs@, old(self).pool_bps as int),
    {
        let mut out = Vec::new();
        proof {
            assert forall|i: int|
                0 <= i < self.progs@.len() && live(#[trigger] self.progs@[i]) implies self.progs@[i].encoder
                <= self.progs@[i].mux by {
                assert(prog_inv(self.progs@[i]));
            }
            ran_none(self.progs@, self.pool_bps as int);
        }
        let mut free = self.target_pool().saturating_sub(self.committed());
        // (was `for p in self.progs.iter_mut()`)
        let n = self.progs.len();
        let mut k: usize = 0;
        while k < n
            invariant
                k <= n,
                n == self.progs@.len(),
                n == old(self).progs@.len(),
                core_inv(*self),
                self.pool_bps == old(self).pool_bps,
                self.pending_pool == old(self).pending_pool,
                free == free_of(*self),
                sum_floor(self.progs@) == sum_floor(old(self).progs@),
                forall|j: int|
                    0 <= j < n ==> same_or_funded(old(self).progs@[j], #[trigger] self.progs@[j]),
                forall|j: int| k <= j < n ==> #[trigger] self.progs@[j] == old(self).progs@[j],
                forall|j: int|
                    0 <= j < k && deficit_of(#[trigger] self.progs@[j]) > 0 ==> deficit_of(
                        self.progs@[j],
                    ) > free,
                sum_mux(self.progs@) >= sum_mux(old(self).progs@),
                sum_mux(self.progs@) > sum_mux(old(self).progs@) ==> sum_mux(self.progs@) <= target(
                    *self,
                ),
                out@.len() == 0 ==> self.progs@ == old(self).progs@,
                ran(old(self).progs@, out@, self.progs@, self.pool_bps as int),
            decreases n - k,
        {
            let ghost before = self.progs@;
            let ghost out0 = out@;
            let p = &mut self.progs[k];
            let ghost p0 = *p;
            let d = p.deficit();
            if d > 0 && d <= free {
                proof {
                    assert(prog_inv(before[k as int]));
                    mux_le_sum(before, k as int);
                }
                free -= d;
                p.mux += d;
                out.push(Command::Mux { program: p.key, bps: p.mux });
                // an elastic program's encoder follows its mux up (raise after the mux)
                if p.elastic() && p.encoder < p.mux {
                    p.encoder = p.mux;
                    out.push(Command::Encoder { program: p.key, bps: p.encoder });
                }
                proof {
                    let q = self.progs@[k as int];
                    assert(self.progs@ =~= before.update(k as int, q));
                    sums_set(before, k as int, q);
                    assert(q == funded(p0));
                    assert(prog_inv(q));
                    assert forall|a: int, b: int| 0 <= a < b < n implies (
                    #[trigger] self.progs@[a]).key != (#[trigger] self.progs@[b]).key by {
                        assert(before[a].key != before[b].key);
                    }
                    assert forall|j: int| 0 <= j < n implies prog_inv(#[trigger] self.progs@[j]) by {
                        assert(prog_inv(before[j]));
                    }
                    // the plant: the mux first, then the encoder
                    let pool = self.pool_bps as int;
                    let g1 = Prog { mux: q.mux, ..p0 };
                    ran_mux(old(self).progs@, out0, before, k as int, g1, pool);
                    if p0.mode is Elastic && p0.encoder < q.mux {
                        unique_keys(before, before.update(k as int, g1));
                        ran_enc(
                            old(self).progs@,
                            out0.push(Command::Mux { program: q.key, bps: q.mux }),
                            before.update(k as int, g1),
                            k as int,
                            q,
                            pool,
                        );
                        assert(before.update(k as int, g1).update(k as int, q) =~= self.progs@);
                    } else {
                        assert(before.update(k as int, g1) =~= self.progs@);
                    }
                }
            } else {
                proof {
                    assert(self.progs@ =~= before);
                }
            }
            k += 1;
        }
        out
    }

    /// Some inelastic program waits for rate.
    ///
    /// The blind contract, met (a removed program needs nothing, so never waits).
    pub(crate) fn funding(&self) -> (r: bool)
        ensures
            r == exists|i: int| 0 <= i < self.progs@.len() && deficit_of(#[trigger] self.progs@[i])
                > 0,
    {
        // (was `self.progs.iter().any(|p| p.deficit() > 0)`)
        let mut k: usize = 0;
        while k < self.progs.len()
            invariant
                k <= self.progs@.len(),
                forall|i: int| 0 <= i < k ==> deficit_of(#[trigger] self.progs@[i]) <= 0,
            decreases self.progs.len() - k,
        {
            if self.progs[k].deficit() > 0 {
                return true;
            }
            k += 1;
        }
        false
    }

    /// Lowers every elastic program whose target `want` is below its encoder's, by at most a
    /// step of `policy` (unless `stepped` is false), when the change is worth making by it
    /// (any change is when `any` is true).
    ///
    /// An inelastic program's rising need is funded without the step limit: its access units
    /// need the rate by a time the stream sets, and lowerings of 15 % a tick, each waiting for
    /// its ticket and `D`, took four seconds to fund 2.1 Mbit/s from two encoders on a 10 Mbit/s
    /// pool (measured in the server, 2026-11-30), more than the passthrough's notice.
    ///
    /// The blind contract, met, for any `want` and any policy: no mux rate changes, no
    /// encoder goes up or below its floor, a program with a change in flight is left alone,
    /// a new lowering waits for its ticket. BLIND (b): one target per program at most (the
    /// body indexes the programs by the targets' places).
    pub(crate) fn decreases(&mut self, want: &[u64], policy: &dyn Policy, any: bool, stepped: bool) -> (out:
        Vec<Command>)
        requires
            core_inv(*old(self)),
            want@.len() <= old(self).progs@.len(),
        ensures
            core_inv(*final(self)),
            final(self).pool_bps == old(self).pool_bps,
            final(self).pending_pool == old(self).pending_pool,
            final(self).progs@.len() == old(self).progs@.len(),
            forall|i: int|
                0 <= i < want@.len() ==> decreased(
                    old(self).progs@[i],
                    #[trigger] final(self).progs@[i],
                    want@[i],
                ),
            forall|i: int|
                want@.len() <= i < old(self).progs@.len() ==> #[trigger] final(self).progs@[i]
                    == old(self).progs@[i],
            // must lower: not stepped, any change counts, nothing in flight, target below
            (any && !stepped) ==> forall|i: int|
                0 <= i < want@.len() ==> {
                    let p = #[trigger] old(self).progs@[i];
                    live(p) && p.pending is None && want@[i] < p.encoder && p.limits.min_bps
                        < p.encoder ==> final(self).progs@[i].encoder == (if want@[i]
                        > p.limits.min_bps {
                        want@[i]
                    } else {
                        p.limits.min_bps
                    })
                },
            forall|k: int| 0 <= k < out@.len() ==> (#[trigger] out@[k]) is Encoder,
            ran(old(self).progs@, out@, final(self).progs@, old(self).pool_bps as int),
    {
        let mut out = Vec::new();
        proof {
            assert forall|i: int|
                0 <= i < self.progs@.len() && live(#[trigger] self.progs@[i]) implies self.progs@[i].encoder
                <= self.progs@[i].mux by {
                assert(prog_inv(self.progs@[i]));
            }
            ran_none(self.progs@, self.pool_bps as int);
        }
        // (was `for (i, &w) in want.iter().enumerate()` with `continue`)
        let mut i: usize = 0;
        while i < want.len()
            invariant
                i <= want@.len(),
                want@.len() <= self.progs@.len(),
                self.progs@.len() == old(self).progs@.len(),
                core_inv(*old(self)),
                self.pool_bps == old(self).pool_bps,
                self.pending_pool == old(self).pending_pool,
                forall|j: int|
                    0 <= j < i ==> decreased(
                        old(self).progs@[j],
                        #[trigger] self.progs@[j],
                        want@[j],
                    ),
                forall|j: int|
                    i <= j < self.progs@.len() ==> #[trigger] self.progs@[j] == old(self).progs@[j],
                (any && !stepped) ==> forall|j: int|
                    0 <= j < i ==> {
                        let p = #[trigger] old(self).progs@[j];
                        live(p) && p.pending is None && want@[j] < p.encoder && p.limits.min_bps
                            < p.encoder ==> self.progs@[j].encoder == (if want@[j]
                            > p.limits.min_bps {
                            want@[j]
                        } else {
                            p.limits.min_bps
                        })
                    },
                forall|j: int|
                    0 <= j < self.progs@.len() ==> {
                        &&& (#[trigger] self.progs@[j]).key == old(self).progs@[j].key
                        &&& self.progs@[j].mux == old(self).progs@[j].mux
                        &&& floor_of(self.progs@[j]) == floor_of(old(self).progs@[j])
                        &&& prog_inv(self.progs@[j])
                    },
                forall|k: int| 0 <= k < out@.len() ==> (#[trigger] out@[k]) is Encoder,
                ran(old(self).progs@, out@, self.progs@, self.pool_bps as int),
            decreases want@.len() - i,
        {
            let w = want[i];
            let ghost before = self.progs@;
            let ghost out0 = out@;
            let ghost mut lowered = false;
            proof {
                assert(prog_inv(old(self).progs@[i as int]));
            }
            let p = &mut self.progs[i];
            if !(p.pending.is_some() || !p.elastic()) {
                let cur = p.encoder;
                let floor = if stepped {
                    policy.step_down(cur)
                } else {
                    0
                };
                let to = w.max(floor).max(p.limits.min_bps);
                if to < cur && (any || policy.worth(cur, cur - to)) {
                    p.encoder = to;
                    p.pending = Some(Pending::Lowering { to, ticket: None, release_at: None });
                    out.push(Command::Encoder { program: p.key, bps: to });
                    proof {
                        lowered = true;
                    }
                }
            }
            proof {
                if lowered {
                    let q = self.progs@[i as int];
                    unique_keys(old(self).progs@, before);
                    ran_enc(old(self).progs@, out0, before, i as int, q, self.pool_bps as int);
                    assert(before.update(i as int, q) =~= self.progs@);
                } else {
                    assert(self.progs@ =~= before);
                }
            }
            i += 1;
        }
        proof {
            assert(mux_seq(self.progs@) =~= mux_seq(old(self).progs@));
            assert(floor_seq(self.progs@) =~= floor_seq(old(self).progs@));
            assert forall|a: int, b: int| 0 <= a < b < self.progs@.len() implies (
            #[trigger] self.progs@[a]).key != (#[trigger] self.progs@[b]).key by {
                assert(old(self).progs@[a].key != old(self).progs@[b].key);
            }
        }
        out
    }

    /// Raises every elastic program whose target `want` is above its encoder's, by at most a
    /// step of `policy` and when the change is worth making by it, from what is free now
    /// (under the smaller pool, if one is on its way) less what the programs that wait for
    /// rate still need. The mux first, then the encoder.
    ///
    /// The blind contract, met, for any `want` and any policy: nothing goes down, no encoder
    /// above its ceiling or its mux rate, a program with a change in flight is left alone,
    /// and the raises leave what the waiting programs need free under the pool the
    /// allocation divides. BLIND (b): one target per program at most.
    pub(crate) fn increases(&mut self, want: &[u64], policy: &dyn Policy) -> (out: Vec<Command>)
        requires
            core_inv(*old(self)),
            want@.len() <= old(self).progs@.len(),
        ensures
            core_inv(*final(self)),
            final(self).pool_bps == old(self).pool_bps,
            final(self).pending_pool == old(self).pending_pool,
            final(self).progs@.len() == old(self).progs@.len(),
            forall|i: int|
                0 <= i < want@.len() ==> increased(
                    old(self).progs@[i],
                    #[trigger] final(self).progs@[i],
                    want@[i],
                ),
            forall|i: int|
                want@.len() <= i < old(self).progs@.len() ==> #[trigger] final(self).progs@[i]
                    == old(self).progs@[i],
            sum_mux(final(self).progs@) >= sum_mux(old(self).progs@),
            sum_mux(final(self).progs@) > sum_mux(old(self).progs@) ==> sum_mux(
                final(self).progs@,
            ) + sum_deficit(final(self).progs@) <= target(*old(self)),
            ran(old(self).progs@, out@, final(self).progs@, old(self).pool_bps as int),
    {
        let mut out = Vec::new();
        proof {
            assert forall|i: int|
                0 <= i < self.progs@.len() && live(#[trigger] self.progs@[i]) implies self.progs@[i].encoder
                <= self.progs@[i].mux by {
                assert(prog_inv(self.progs@[i]));
            }
            ran_none(self.progs@, self.pool_bps as int);
        }
        // (was `self.progs.iter().map(Prog::deficit).sum()`)
        let n = self.progs.len();
        let mut waiting: u64 = 0;
        let mut k: usize = 0;
        while k < n
            invariant
                k <= n,
                n == self.progs@.len(),
                core_inv(*self),
                same(*self, *old(self)),
                waiting == isum(deficit_seq(self.progs@).take(k as int)),
                out@.len() == 0,
            decreases n - k,
        {
            proof {
                sums_bounds(self.progs@);
                isum_take_step(deficit_seq(self.progs@), k as int);
                isum_take_le(deficit_seq(self.progs@), k as int + 1);
            }
            waiting += self.progs[k].deficit();
            k += 1;
        }
        proof {
            assert(deficit_seq(self.progs@).take(n as int) =~= deficit_seq(self.progs@));
        }
        let mut free = self.target_pool().saturating_sub(self.committed()).saturating_sub(waiting);
        // (was `for (i, &w) in want.iter().enumerate()` with `continue`)
        let mut i: usize = 0;
        while i < want.len()
            invariant
                i <= want@.len(),
                want@.len() <= self.progs@.len(),
                self.progs@.len() == old(self).progs@.len(),
                core_inv(*old(self)),
                core_inv(*self),
                self.pool_bps == old(self).pool_bps,
                self.pending_pool == old(self).pending_pool,
                sum_floor(self.progs@) == sum_floor(old(self).progs@),
                free == 0 || free + sum_mux(self.progs@) + sum_deficit(self.progs@) <= target(*self),
                forall|j: int|
                    0 <= j < i ==> increased(
                        old(self).progs@[j],
                        #[trigger] self.progs@[j],
                        want@[j],
                    ),
                forall|j: int|
                    i <= j < self.progs@.len() ==> #[trigger] self.progs@[j] == old(self).progs@[j],
                sum_mux(self.progs@) >= sum_mux(old(self).progs@),
                sum_mux(self.progs@) > sum_mux(old(self).progs@) ==> sum_mux(self.progs@)
                    + sum_deficit(self.progs@) <= target(*self),
                ran(old(self).progs@, out@, self.progs@, self.pool_bps as int),
            decreases want@.len() - i,
        {
            let w = want[i];
            let ghost before = self.progs@;
            let ghost out0 = out@;
            let ghost mut raised = false;
            proof {
                assert(prog_inv(before[i as int]));
                mux_le_sum(before, i as int);
                sums_bounds(before);
            }
            let p = &mut self.progs[i];
            if !(p.pending.is_some() || !p.elastic() || free == 0) {
                let cur = p.encoder;
                let ceil = policy.step_up(cur);
                let to = w.min(ceil).min(p.limits.max_bps).min(p.mux + free);
                if to > cur && policy.worth(cur, to - cur) {
                    free -= to - p.mux.min(to);
                    p.mux = p.mux.max(to);
                    p.encoder = to;
                    out.push(Command::Mux { program: p.key, bps: p.mux });
                    out.push(Command::Encoder { program: p.key, bps: to });
                    proof {
                        raised = true;
                        let q = self.progs@[i as int];
                        assert(self.progs@ =~= before.update(i as int, q));
                        sums_set(before, i as int, q);
                        assert(prog_inv(q));
                        // the plant: the mux first, then the encoder
                        let pool = self.pool_bps as int;
                        let g1 = Prog { mux: q.mux, ..before[i as int] };
                        ran_mux(old(self).progs@, out0, before, i as int, g1, pool);
                        unique_keys(before, before.update(i as int, g1));
                        ran_enc(
                            old(self).progs@,
                            out0.push(Command::Mux { program: q.key, bps: q.mux }),
                            before.update(i as int, g1),
                            i as int,
                            q,
                            pool,
                        );
                        assert(before.update(i as int, g1).update(i as int, q) =~= self.progs@);
                        assert forall|a: int, b: int|
                            0 <= a < b < self.progs@.len() implies (#[trigger] self.progs@[a]).key
                            != (#[trigger] self.progs@[b]).key by {
                            assert(before[a].key != before[b].key);
                        }
                        assert forall|j: int| 0 <= j < self.progs@.len() implies prog_inv(
                            #[trigger] self.progs@[j],
                        ) by {
                            assert(prog_inv(before[j]));
                        }
                    }
                }
            }
            proof {
                if !raised {
                    assert(self.progs@ =~= before);
                }
            }
            i += 1;
        }
        out
    }
}

} // verus!
