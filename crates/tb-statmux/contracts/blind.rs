//! Blind contracts for `tb-statmux`'s integer core (`src/core.rs`).
//!
//! Written from SPEC §6.4, §6.5, §8.4 to §8.6, H.222.0 §2.4.2.3 / H.262 Annex C.3, and the doc
//! comments, type definitions and function signatures of `src/core.rs` and `src/lib.rs` ONLY.
//! No function body, test, caller, `policy.rs` body, STATUS.md or history was read before this
//! file was committed. The types below are copies of the definitions the API extract printed,
//! so that Verus can type-check the contracts on their own:
//!
//!     nix run .#verus -- --crate-type=lib --crate-name blind crates/tb-statmux/contracts/blind.rs
//!
//! Layout: (1) the types, (2) the state invariant, (3) the plant model (what the commands make
//! the mux deliver and the encoders produce), (4) one `*_post` predicate per function of
//! `core.rs` (`pre`, `post`, arguments, result), with the preconditions the callers must
//! supply named `*_pre`, (5) the trace-level objectives and what they follow from, (6) the
//! places where SPEC.md was too vague to formalize.
//!
//! Every check is stated in both directions: when the function must refuse AND when it must
//! accept; when a step must be taken AND when it must not.
#![allow(unused)]
use vstd::prelude::*;

verus! {

// ------------------------------------------------------------------------------------------
// (1) Types, as the API extract shows them.
// ------------------------------------------------------------------------------------------
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ProgramKey(pub u32);

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub min_bps: u64,
    pub max_bps: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Pending {
    Lowering { to: u64, ticket: Option<u32>, release_at: Option<u64> },
    Release { to: u64, at: u64 },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Elastic,
    Inelastic { need: u64 },
}

pub struct Prog {
    pub key: ProgramKey,
    pub limits: Limits,
    pub mode: Mode,
    pub encoder: u64,
    pub mux: u64,
    pub pending: Option<Pending>,
    pub gone: bool,
}

pub struct Core {
    pub pool_bps: u64,
    pub progs: Vec<Prog>,
    pub pending_pool: Option<u64>,
}

pub enum ConfigError {
    Floors(u64, u64),
    Limits(ProgramKey),
    Range(&'static str),
    Mode(ProgramKey),
    Key(ProgramKey),
    WorstCase(u64, u64),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Encoder { program: ProgramKey, bps: u64 },
    Mux { program: ProgramKey, bps: u64 },
}

// ------------------------------------------------------------------------------------------
// (2) State: per-program and whole-carrier invariants.
// ------------------------------------------------------------------------------------------
pub open spec fn limits_valid(l: Limits) -> bool {
    0 < l.min_bps <= l.max_bps
}

/// An encoder the controller commands is running for this program.
pub open spec fn live(p: Prog) -> bool {
    !p.gone && p.mode is Elastic
}

/// What the program must hold of the pool at the least. A removed program holds nothing
/// beyond what its release gives back ("takes no part in anything else").
pub open spec fn floor_of(p: Prog) -> int {
    if p.gone {
        0
    } else {
        match p.mode {
            Mode::Elastic => p.limits.min_bps as int,
            Mode::Inelastic { need } => need as int,
        }
    }
}

/// What the program waits for.
pub open spec fn deficit_of(p: Prog) -> int {
    if floor_of(p) > p.mux { floor_of(p) - p.mux } else { 0 }
}

pub open spec fn sum_mux(s: Seq<Prog>) -> int
    decreases s.len(),
{
    if s.len() == 0 { 0 } else { sum_mux(s.drop_last()) + s.last().mux }
}

pub open spec fn sum_floor(s: Seq<Prog>) -> int
    decreases s.len(),
{
    if s.len() == 0 { 0 } else { sum_floor(s.drop_last()) + floor_of(s.last()) }
}

pub open spec fn sum_deficit(s: Seq<Prog>) -> int
    decreases s.len(),
{
    if s.len() == 0 { 0 } else { sum_deficit(s.drop_last()) + deficit_of(s.last()) }
}

pub open spec fn target(c: Core) -> int {
    match c.pending_pool {
        Some(p) => p as int,
        None => c.pool_bps as int,
    }
}

/// What is free under the pool the allocation divides.
pub open spec fn free(c: Core) -> int {
    if target(c) > sum_mux(c.progs@) { target(c) - sum_mux(c.progs@) } else { 0 }
}

pub open spec fn has_key(s: Seq<Prog>, key: ProgramKey) -> bool {
    exists|i: int| 0 <= i < s.len() && s[i].key == key
}

pub open spec fn unique(s: Seq<Prog>) -> bool {
    forall|i: int, j: int| 0 <= i < j < s.len() ==> s[i].key != s[j].key
}

/// The per-program invariant.
///
/// I-D  `encoder <= mux` while an encoder runs: the mux delivers at least what the encoder was
///      last told, so the T-STD video buffer is fed at least as fast as the encoder's own VBV
///      model assumes (H.262 C.3.2, H.222.0 §2.4.2.3; SPEC §6.4 "Guaranteed by the encoder if
///      delivery is at r_p").
/// I-F  `encoder <= limits.max`: the cap never exceeds the sequence header's bit_rate
///      (H.262 §6.3.3: bit_rate is the upper bound; SPEC §8.6 correction).
/// I-P  what `pending` may be, and that it is CONSISTENT with the rates: a lowering in flight
///      is the lowering to the rate the encoder was last told; `release_at` only with a
///      ticket; a release goes down, and for a running encoder never below its cap, for an
///      inelastic program exactly to its need.
/// I-N  nothing in flight means nothing held: an elastic program's mux is exactly its
///      encoder's rate, an inelastic one's at most its need (less while it waits for funding).
///      Without this a rate could stay committed forever with nothing that will release it.
pub open spec fn prog_inv(p: Prog) -> bool {
    &&& p.gone ==> (p.pending matches Some(Pending::Release { to, at }) && to == 0)
    &&& !p.gone ==> limits_valid(p.limits)
    &&& live(p) ==> {
        &&& p.encoder <= p.mux
        &&& p.encoder <= p.limits.max_bps
        &&& match p.pending {
            None => p.mux == p.encoder,
            Some(Pending::Lowering { to, ticket, release_at }) => {
                &&& to == p.encoder
                &&& to < p.mux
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

/// The carrier invariant.
///
/// I-E  `Σ mux <= pool`: the pool is never promised twice (SPEC §8.4 "Invariant").
/// I-G  `Σ floors <= target pool`: every accepted floor and need can be funded once the
///      others are down to their floors, also under a smaller pool that is on its way.
/// I-S  a smaller pool asked for is smaller.
pub open spec fn core_inv(c: Core) -> bool {
    &&& unique(c.progs@)
    &&& forall|i: int| 0 <= i < c.progs@.len() ==> prog_inv(#[trigger] c.progs@[i])
    &&& sum_mux(c.progs@) <= c.pool_bps
    &&& sum_floor(c.progs@) <= target(c)
    &&& (c.pending_pool matches Some(p) ==> p < c.pool_bps)
}

// ------------------------------------------------------------------------------------------
// (3) The plant: what the caller's execution of the commands makes the mux deliver and the
// encoders produce. One entry per program; `enc` is 0 where no encoder of ours runs.
// ------------------------------------------------------------------------------------------
pub struct Rate {
    pub key: ProgramKey,
    pub enc: int,
    pub mux: int,
}

pub open spec fn rate_of(p: Prog) -> Rate {
    Rate { key: p.key, enc: if live(p) { p.encoder as int } else { 0 }, mux: p.mux as int }
}

pub open spec fn plant(s: Seq<Prog>) -> Seq<Rate> {
    Seq::new(s.len(), |i: int| rate_of(s[i]))
}

/// A removed program whose release time has come delivers nothing: the caller promised that
/// its last access unit has left the mux by then.
pub open spec fn plant_at(s: Seq<Prog>, now: u64) -> Seq<Rate> {
    Seq::new(
        s.len(),
        |i: int|
            if s[i].gone && (s[i].pending matches Some(Pending::Release { to, at }) && at <= now) {
                Rate { key: s[i].key, enc: 0, mux: 0 }
            } else {
                rate_of(s[i])
            },
    )
}

pub open spec fn apply(c: Command, pl: Seq<Rate>) -> Seq<Rate> {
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

pub open spec fn apply_all(cmds: Seq<Command>, pl: Seq<Rate>) -> Seq<Rate>
    decreases cmds.len(),
{
    if cmds.len() == 0 { pl } else { apply(cmds.last(), apply_all(cmds.drop_last(), pl)) }
}

pub open spec fn plant_sum(pl: Seq<Rate>) -> int
    decreases pl.len(),
{
    if pl.len() == 0 { 0 } else { plant_sum(pl.drop_last()) + pl.last().mux }
}

/// The plant is within the pool, and no encoder produces above what the mux delivers for it.
pub open spec fn plant_ok(pl: Seq<Rate>, pool: int) -> bool {
    &&& plant_sum(pl) <= pool
    &&& forall|i: int| 0 <= i < pl.len() ==> (#[trigger] pl[i]).enc <= pl[i].mux
}

/// The commands, executed one at a time in the order returned, keep the plant within the pool
/// and every encoder under its mux rate AFTER EACH COMMAND, not only at the end: a raise
/// listed before the lowering that pays for it, or an encoder raised before its mux, fails.
pub open spec fn run_ok(cmds: Seq<Command>, pl: Seq<Rate>, pool: int) -> bool {
    forall|k: int| 0 <= k <= cmds.len() ==> plant_ok(#[trigger] apply_all(cmds.take(k), pl), pool)
}

/// The last rate the commands give the mux of `key`, `init` if none does.
pub open spec fn cmd_mux(cmds: Seq<Command>, key: ProgramKey, init: int) -> int
    decreases cmds.len(),
{
    if cmds.len() == 0 {
        init
    } else {
        match cmds.last() {
            Command::Mux { program, bps } if program == key => bps as int,
            _ => cmd_mux(cmds.drop_last(), key, init),
        }
    }
}

pub open spec fn cmd_enc(cmds: Seq<Command>, key: ProgramKey, init: int) -> int
    decreases cmds.len(),
{
    if cmds.len() == 0 {
        init
    } else {
        match cmds.last() {
            Command::Encoder { program, bps } if program == key => bps as int,
            _ => cmd_enc(cmds.drop_last(), key, init),
        }
    }
}

pub open spec fn names(c: Command) -> ProgramKey {
    match c {
        Command::Encoder { program, bps } => program,
        Command::Mux { program, bps } => program,
    }
}

/// The controller believes exactly what it commanded: every program of `post` has the mux
/// rate the commands leave it (from what it had in `pre`, or 0 if it is new), a running
/// encoder the rate the commands leave it, and no command names a program that is not there
/// or sets the encoder of a program that has none.
pub open spec fn accounted(pre: Seq<Prog>, post: Seq<Prog>, cmds: Seq<Command>) -> bool {
    &&& forall|j: int|
        0 <= j < post.len() ==> {
            let q = #[trigger] post[j];
            &&& (forall|i: int|
                0 <= i < pre.len() && pre[i].key == q.key ==> {
                    &&& q.mux == cmd_mux(cmds, q.key, pre[i].mux as int)
                    &&& live(q) ==> q.encoder == cmd_enc(cmds, q.key, pre[i].encoder as int)
                })
            &&& (!has_key(pre, q.key) ==> {
                &&& q.mux == cmd_mux(cmds, q.key, 0)
                &&& live(q) ==> q.encoder == cmd_enc(cmds, q.key, 0)
            })
        }
    &&& forall|k: int|
        0 <= k < cmds.len() ==> {
            &&& has_key(post, names(#[trigger] cmds[k]))
            &&& (cmds[k] is Encoder ==> exists|j: int|
                0 <= j < post.len() && post[j].key == names(cmds[k]) && live(post[j]))
        }
}

// ------------------------------------------------------------------------------------------
// (4) The functions.
// ------------------------------------------------------------------------------------------
// ---- Limits::valid, Prog::elastic, Prog::floor, Prog::deficit -----------------------------
pub open spec fn valid_post(l: Limits, r: bool) -> bool {
    r == limits_valid(l)
}

pub open spec fn elastic_post(p: Prog, r: bool) -> bool {
    r == (p.mode is Elastic)
}

/// For a program that is not removed. (What a removed one's floor is, the docs do not say;
/// the carrier-level functions below must not count it: `floor_of`.)
pub open spec fn floor_post(p: Prog, r: u64) -> bool {
    !p.gone ==> r == floor_of(p)
}

pub open spec fn deficit_post(p: Prog, r: u64) -> bool {
    !p.gone ==> r == deficit_of(p)
}

// ---- Policy --------------------------------------------------------------------------------
// `step_down(cur)`, `step_up(cur)`, `worth(cur, change)`: NO postcondition is assumed. The
// core is given any u64 / bool back and must keep every invariant and objective here. The
// same holds for `want` (the targets) and for `start`'s `rates`: any values of the right
// length.
// ---- Core::new ---------------------------------------------------------------------------
pub open spec fn new_keys_unique(limits: Seq<(ProgramKey, Limits)>) -> bool {
    forall|i: int, j: int| 0 <= i < j < limits.len() ==> limits[i].0 != limits[j].0
}

pub open spec fn new_floors(limits: Seq<(ProgramKey, Limits)>) -> int
    decreases limits.len(),
{
    if limits.len() == 0 { 0 } else { new_floors(limits.drop_last()) + limits.last().1.min_bps }
}

/// No precondition: any pool and any limits (the sum of the floors may not wrap).
pub open spec fn new_post(
    pool_bps: u64,
    limits: Seq<(ProgramKey, Limits)>,
    r: Result<Core, ConfigError>,
) -> bool {
    let all_valid = forall|i: int| 0 <= i < limits.len() ==> limits_valid(#[trigger] limits[i].1);
    let ok = new_keys_unique(limits) && all_valid && new_floors(limits) <= pool_bps;
    &&& (r is Ok <==> ok)
    &&& (r matches Err(ConfigError::Key(k)) ==> !new_keys_unique(limits))
    &&& (r matches Err(ConfigError::Limits(k)) ==> !all_valid)
    &&& (r matches Err(ConfigError::Floors(a, b)) ==> new_floors(limits) > pool_bps)
    &&& (r matches Err(e) ==> e is Key || e is Limits || e is Floors)
    &&& (r matches Ok(c) ==> {
        &&& core_inv(c)
        &&& c.pool_bps == pool_bps
        &&& c.pending_pool is None
        &&& c.progs@.len() == limits.len()
        &&& forall|i: int|
            0 <= i < limits.len() ==> {
                let p = #[trigger] c.progs@[i];
                &&& p.key == limits[i].0
                &&& p.limits == limits[i].1
                &&& p.mode is Elastic
                &&& p.encoder == 0
                &&& p.mux == 0
                &&& p.pending is None
                &&& !p.gone
            }
    })
}

// ---- Core::start ---------------------------------------------------------------------------
/// The caller's part: a fresh core (nothing started), one rate per program.
pub open spec fn start_pre(pre: Core, rates: Seq<u64>) -> bool {
    &&& core_inv(pre)
    &&& rates.len() == pre.progs@.len()
    &&& forall|i: int|
        0 <= i < pre.progs@.len() ==> (#[trigger] pre.progs@[i]).mux == 0 && pre.progs@[i].encoder
            == 0 && pre.progs@[i].pending is None && live(pre.progs@[i])
}

/// Whatever `rates` holds (it comes from floating point): every program ends within its
/// limits and the sum within the pool. Rates that already are, are taken as given.
pub open spec fn start_post(pre: Core, post: Core, rates: Seq<u64>, cmds: Seq<Command>) -> bool {
    let n = pre.progs@.len();
    let rates_fine = (forall|i: int|
        0 <= i < n ==> pre.progs@[i].limits.min_bps <= #[trigger] rates[i]
            <= pre.progs@[i].limits.max_bps) && rates_sum(rates) <= pre.pool_bps;
    &&& core_inv(post)
    &&& post.pool_bps == pre.pool_bps
    &&& post.pending_pool == pre.pending_pool
    &&& post.progs@.len() == n
    &&& forall|i: int|
        0 <= i < n ==> {
            let p = pre.progs@[i];
            let q = #[trigger] post.progs@[i];
            &&& q == Prog { mux: q.mux, encoder: q.encoder, ..p }
            &&& q.mux == q.encoder
            &&& p.limits.min_bps <= q.mux <= p.limits.max_bps
            &&& (rates_fine ==> q.mux == rates[i])
        }
    &&& accounted(pre.progs@, post.progs@, cmds)
    &&& run_ok(cmds, plant(pre.progs@), pre.pool_bps as int)
}

pub open spec fn rates_sum(r: Seq<u64>) -> int
    decreases r.len(),
{
    if r.len() == 0 { 0 } else { rates_sum(r.drop_last()) + r.last() }
}

// ---- Core::index, prog, prog_mut ------------------------------------------------------------
/// Found by key, removed programs included (their key stays taken until the release).
pub open spec fn index_post(c: Core, key: ProgramKey, r: Option<usize>) -> bool {
    &&& (r matches Some(i) ==> i < c.progs@.len() && c.progs@[i as int].key == key)
    &&& (r is None ==> !has_key(c.progs@, key))
}

pub open spec fn prog_post(c: Core, key: ProgramKey, r: Option<Prog>) -> bool {
    &&& (r matches Some(p) ==> p.key == key && c.progs@.contains(p))
    &&& (r is None ==> !has_key(c.progs@, key))
}

// ---- Core::floors_without, target_pool, committed -----------------------------------------
pub open spec fn floors_without_post(c: Core, i: usize, r: u64) -> bool {
    core_inv(c) ==> r == sum_floor(c.progs@) - (if i < c.progs@.len() {
        floor_of(c.progs@[i as int])
    } else {
        0
    })
}

pub open spec fn target_pool_post(c: Core, r: u64) -> bool {
    r == target(c)
}

pub open spec fn committed_post(c: Core, r: u64) -> bool {
    core_inv(c) ==> r == sum_mux(c.progs@)
}

// ---- frame helpers -------------------------------------------------------------------------
/// Only program `i` may differ.
pub open spec fn only(pre: Core, post: Core, i: int) -> bool {
    &&& post.pool_bps == pre.pool_bps
    &&& post.pending_pool == pre.pending_pool
    &&& post.progs@.len() == pre.progs@.len()
    &&& forall|j: int| 0 <= j < pre.progs@.len() && j != i ==> post.progs@[j] == pre.progs@[j]
}

pub open spec fn find(s: Seq<Prog>, key: ProgramKey, i: int) -> bool {
    0 <= i < s.len() && s[i].key == key
}

/// A program waiting for rate got all of it: mux to its floor (or need); a running encoder is
/// told the floor too (after the mux); whatever was pending is void.
pub open spec fn funded(p: Prog) -> Prog {
    Prog {
        mux: floor_of(p) as u64,
        encoder: if live(p) { floor_of(p) as u64 } else { p.encoder },
        pending: None,
        ..p
    }
}

/// `q` is `p`, or `p` funded (only a program that waits can be funded; never a removed one).
pub open spec fn same_or_funded(p: Prog, q: Prog) -> bool {
    q == p || (deficit_of(p) > 0 && q == funded(p))
}

// ---- Core::restart -------------------------------------------------------------------------
pub open spec fn restart_ok(pre: Core, key: ProgramKey, limits: Limits, i: int) -> bool {
    &&& find(pre.progs@, key, i)
    &&& live(pre.progs@[i])
    &&& limits_valid(limits)
    &&& sum_floor(pre.progs@) - floor_of(pre.progs@[i]) + limits.min_bps <= target(pre)
}

/// Accepts exactly when the program exists, is elastic and not removed, the limits are valid
/// and the floors with the new one fit the pool the allocation divides. Refused: nothing
/// changed.
///
/// Accepted: the new stream's rate `r` is what the program had within the new limits, never
/// more than it had. A lowering in flight is forgotten; a release of a passed-through
/// stream's rate is kept.
///
/// (Settled 2026-12-02, F1: `restart` takes a third argument, `release_at`, the time the old
/// stream's last access unit has left the mux. `restart_holds` below verifies on the body; a
/// rate below what the program has is a release pending to that time, or to a later one that
/// was pending. The clause `at2 == at` below was written for a `restart` without a time.)
///
/// PLANT (objective T1 through a restart). The caller gives the mux `r` only "with the new
/// stream's first access unit", "a second or more after the switch was decided"; until then
/// the old stream is delivered at the old rate. So the difference `pre.mux - r` is NOT free
/// until then, and this function is given no time at which it is. `restart_holds` says the
/// only thing that is then safe: the controller's mux rate for the program does not go down
/// by this call (unless a release keeps it). See (6) V1: SPEC's text ("for the encoder and the
/// mux alike", "so the pool stays within its budget") reads as `mux := r` at once, which
/// frees the difference while the plant still uses it.
pub open spec fn restart_post(
    pre: Core,
    post: Core,
    key: ProgramKey,
    limits: Limits,
    r: Result<u64, ConfigError>,
) -> bool {
    &&& core_inv(pre) ==> core_inv(post)
    &&& (r is Ok <==> exists|i: int| restart_ok(pre, key, limits, i))
    &&& (r is Err ==> post == pre)
    &&& (r matches Err(ConfigError::Key(k)) ==> !exists|i: int|
        find(pre.progs@, key, i) && !pre.progs@[i].gone)
    &&& (r matches Err(ConfigError::Mode(k)) ==> exists|i: int|
        find(pre.progs@, key, i) && pre.progs@[i].mode is Inelastic)
    &&& (r matches Err(ConfigError::Limits(k)) ==> !limits_valid(limits))
    &&& (r matches Ok(rate) ==> exists|i: int| restart_done(pre, post, key, limits, rate, i))
}

pub open spec fn restart_done(pre: Core, post: Core, key: ProgramKey, limits: Limits, rate: u64, i: int) -> bool {
            let p = pre.progs@[i];
            let q = post.progs@[i];
            &&& restart_ok(pre, key, limits, i)
            &&& only(pre, post, i)
            &&& q.key == p.key && q.mode == p.mode && q.gone == p.gone
            &&& q.limits == limits
            &&& q.encoder == rate
            &&& rate <= p.mux
            &&& rate <= limits.max_bps
            &&& (p.mux >= limits.min_bps ==> rate >= limits.min_bps)
            &&& (p.limits.min_bps <= p.encoder <= limits.max_bps && limits.min_bps <= p.encoder
                && p.pending is None ==> rate == p.encoder)
            &&& match p.pending {
                Some(Pending::Release { to, at }) => q.pending matches Some(
                    Pending::Release { to: to2, at: at2 },
                ) && at2 == at,
                _ => !(q.pending matches Some(Pending::Lowering { .. })),
            }
            &&& restart_holds(p, q)
        }

/// T1 through a restart: the call itself frees nothing.
pub open spec fn restart_holds(p: Prog, q: Prog) -> bool {
    q.mux >= p.mux
}

// ---- Core::set_limits ----------------------------------------------------------------------
pub open spec fn set_limits_ok(pre: Core, key: ProgramKey, limits: Limits, i: int) -> bool {
    let p = pre.progs@[i];
    &&& find(pre.progs@, key, i)
    &&& !p.gone
    &&& limits_valid(limits)
    &&& limits.max_bps == p.limits.max_bps
    &&& (p.mode is Elastic ==> sum_floor(pre.progs@) - floor_of(p) + limits.min_bps <= target(
        pre,
    ))
}

/// Accepts exactly when: the program exists and is not removed, the limits are valid, the
/// ceiling is the one it has, and (for an elastic program, whose floor this is) the floors
/// still fit. Then only the limits change; no rate, nothing pending. Refused: nothing changed.
pub open spec fn set_limits_post(
    pre: Core,
    post: Core,
    key: ProgramKey,
    limits: Limits,
    r: Result<(), ConfigError>,
) -> bool {
    &&& core_inv(pre) ==> core_inv(post)
    &&& (r is Ok <==> exists|i: int| set_limits_ok(pre, key, limits, i))
    &&& (r is Err ==> post == pre)
    &&& (r is Ok ==> exists|i: int| set_limits_done(pre, post, key, limits, i))
}

pub open spec fn set_limits_done(pre: Core, post: Core, key: ProgramKey, limits: Limits, i: int) -> bool {
            &&& set_limits_ok(pre, key, limits, i)
            &&& only(pre, post, i)
            &&& post.progs@[i] == Prog { limits: limits, ..pre.progs@[i] }
        }

// ---- Core::set_inelastic -------------------------------------------------------------------
pub open spec fn set_inelastic_ok(pre: Core, key: ProgramKey, need: u64, i: int) -> bool {
    &&& find(pre.progs@, key, i)
    &&& !pre.progs@[i].gone
    &&& sum_floor(pre.progs@) - floor_of(pre.progs@[i]) + need <= target(pre)
}

/// The caller's part (SPEC §8.4): at `release_at` every access unit queued that needs more
/// than `need` has left the mux, including those of an encoder the program had until now.
/// (Not expressible over the core's state: checked at the callers.)
///
/// Accepts exactly when the program exists, is not removed and the need fits with the other
/// floors. Then the program is inelastic with this need and:
///  - need above its mux rate: raised to exactly the need by one `Mux` command if the whole
///    difference is free now, else not at all (it waits); nothing stays pending, in
///    particular NO earlier release to a lower need;
///  - need below: the mux keeps its rate, and is released to the need at `release_at`;
///  - equal: nothing pending.
/// The encoder gets no command and keeps its last rate on record. A lowering in flight is
/// forgotten (its mux rate stays). Other programs: unchanged, or funded if they waited.
pub open spec fn set_inelastic_post(
    pre: Core,
    post: Core,
    key: ProgramKey,
    need: u64,
    release_at: u64,
    r: Result<Vec<Command>, ConfigError>,
) -> bool {
    &&& core_inv(pre) ==> core_inv(post)
    &&& (r is Ok <==> exists|i: int| set_inelastic_ok(pre, key, need, i))
    &&& (r is Err ==> post == pre)
    &&& (r matches Ok(cmds) ==> exists|i: int| set_inelastic_done(pre, post, key, need, release_at, cmds@, i))
}

pub open spec fn set_inelastic_done(pre: Core, post: Core, key: ProgramKey, need: u64, release_at: u64, cmds: Seq<Command>, i: int) -> bool {
            let p = pre.progs@[i];
            let q = post.progs@[i];
            &&& set_inelastic_ok(pre, key, need, i)
            &&& post.pool_bps == pre.pool_bps && post.pending_pool == pre.pending_pool
            &&& post.progs@.len() == pre.progs@.len()
            &&& q.key == p.key && q.limits == p.limits && q.gone == p.gone && q.encoder
                == p.encoder
            &&& q.mode == Mode::Inelastic { need }
            &&& (need > p.mux && need - p.mux <= free(pre) ==> q.mux == need && q.pending is None)
            &&& (need > p.mux && need - p.mux > pre.pool_bps - sum_mux(pre.progs@) ==> q.mux
                == p.mux && q.pending is None)
            &&& (need > p.mux ==> (q.mux == p.mux || q.mux == need) && q.pending is None)
            &&& (need < p.mux ==> q.mux == p.mux && q.pending == Some(
                Pending::Release { to: need, at: release_at },
            ))
            &&& (need == p.mux ==> q.mux == p.mux && q.pending is None)
            &&& forall|j: int|
                0 <= j < pre.progs@.len() && j != i ==> same_or_funded(
                    pre.progs@[j],
                    #[trigger] post.progs@[j],
                )
            &&& accounted(pre.progs@, post.progs@, cmds)
            &&& run_ok(cmds, plant(pre.progs@), pre.pool_bps as int)
        }

// ---- Core::set_elastic ---------------------------------------------------------------------
pub open spec fn set_elastic_ok(pre: Core, key: ProgramKey, limits: Limits, i: int) -> bool {
    &&& find(pre.progs@, key, i)
    &&& !pre.progs@[i].gone
    &&& pre.progs@[i].mode is Inelastic
    &&& limits_valid(limits)
    &&& sum_floor(pre.progs@) - floor_of(pre.progs@[i]) + limits.min_bps <= target(pre)
}

/// The rate the new stream starts at: what the program has, within the new limits; the new
/// floor only if the whole way up to it is free.
pub open spec fn set_elastic_rate(pre: Core, p: Prog, limits: Limits, rate: int) -> bool {
    &&& (p.mux > limits.max_bps ==> rate == limits.max_bps)
    &&& (limits.min_bps <= p.mux <= limits.max_bps ==> rate == p.mux)
    &&& (p.mux < limits.min_bps ==> rate == limits.min_bps || rate == p.mux)
    &&& (p.mux < limits.min_bps && limits.min_bps - p.mux <= free(pre) ==> rate
        == limits.min_bps)
    &&& (p.mux < limits.min_bps && limits.min_bps - p.mux > pre.pool_bps - sum_mux(pre.progs@)
        ==> rate == p.mux)
}

/// The caller's part: at `release_at` the passed-through stream's last access units have
/// left the mux.
///
/// Accepts exactly when the program exists, is inelastic and not removed, the limits are
/// valid and the floors fit. Then: elastic with the new limits; one `Encoder` command at the
/// start rate; if that is above its mux rate, one `Mux` command to it BEFORE the encoder's;
/// if below, the mux keeps its rate until `release_at`; if equal, nothing pending.
pub open spec fn set_elastic_post(
    pre: Core,
    post: Core,
    key: ProgramKey,
    limits: Limits,
    release_at: u64,
    r: Result<Vec<Command>, ConfigError>,
) -> bool {
    &&& core_inv(pre) ==> core_inv(post)
    &&& (r is Ok <==> exists|i: int| set_elastic_ok(pre, key, limits, i))
    &&& (r is Err ==> post == pre)
    &&& (r matches Err(ConfigError::Mode(k)) ==> exists|i: int|
        find(pre.progs@, key, i) && pre.progs@[i].mode is Elastic)
    &&& (r matches Ok(cmds) ==> exists|i: int| set_elastic_done(pre, post, key, limits, release_at, cmds@, i))
}

pub open spec fn set_elastic_done(pre: Core, post: Core, key: ProgramKey, limits: Limits, release_at: u64, cmds: Seq<Command>, i: int) -> bool {
            let p = pre.progs@[i];
            let q = post.progs@[i];
            &&& set_elastic_ok(pre, key, limits, i)
            &&& post.pool_bps == pre.pool_bps && post.pending_pool == pre.pending_pool
            &&& post.progs@.len() == pre.progs@.len()
            &&& q.key == p.key && !q.gone && q.mode is Elastic && q.limits == limits
            &&& set_elastic_rate(pre, p, limits, q.encoder as int)
            &&& (q.encoder > p.mux ==> q.mux == q.encoder && q.pending is None)
            &&& (q.encoder == p.mux ==> q.mux == p.mux && q.pending is None)
            &&& (q.encoder < p.mux ==> q.mux == p.mux && q.pending == Some(
                Pending::Release { to: q.encoder, at: release_at },
            ))
            &&& exists|k: int|
                0 <= k < cmds.len() && cmds[k] == (Command::Encoder {
                    program: key,
                    bps: q.encoder,
                })
            &&& forall|j: int|
                0 <= j < pre.progs@.len() && j != i ==> same_or_funded(
                    pre.progs@[j],
                    #[trigger] post.progs@[j],
                )
            &&& accounted(pre.progs@, post.progs@, cmds)
            &&& run_ok(cmds, plant(pre.progs@), pre.pool_bps as int)
        }

// ---- Core::add_program ---------------------------------------------------------------------
pub open spec fn add_ok(pre: Core, key: ProgramKey, limits: Limits) -> bool {
    &&& !has_key(pre.progs@, key)
    &&& limits_valid(limits)
    &&& sum_floor(pre.progs@) + limits.min_bps <= target(pre)
}

pub open spec fn fresh(key: ProgramKey, limits: Limits) -> Prog {
    Prog { key, limits, mode: Mode::Elastic, encoder: 0, mux: 0, pending: None, gone: false }
}

/// Accepts exactly when the key is free (a removed program still releasing holds its key),
/// the limits are valid and the floors with it fit. Then the program is appended with
/// nothing, and funded at once (mux, then encoder, to exactly its floor) if its whole floor
/// is free; the programs before it are unchanged, or funded if they waited.
pub open spec fn add_program_post(
    pre: Core,
    post: Core,
    key: ProgramKey,
    limits: Limits,
    r: Result<Vec<Command>, ConfigError>,
) -> bool {
    &&& core_inv(pre) ==> core_inv(post)
    &&& (r is Ok <==> add_ok(pre, key, limits))
    &&& (r is Err ==> post == pre)
    &&& (r matches Err(ConfigError::Key(k)) ==> has_key(pre.progs@, key))
    &&& (r matches Err(ConfigError::Limits(k)) ==> !limits_valid(limits))
    &&& (r matches Ok(cmds) ==> {
        let n = pre.progs@.len() as int;
        &&& post.pool_bps == pre.pool_bps && post.pending_pool == pre.pending_pool
        &&& post.progs@.len() == n + 1
        &&& same_or_funded(fresh(key, limits), post.progs@[n])
        &&& (limits.min_bps <= free(pre) && sum_deficit(pre.progs@) == 0 ==> post.progs@[n]
            == funded(fresh(key, limits)))
        &&& forall|j: int| 0 <= j < n ==> same_or_funded(pre.progs@[j], #[trigger] post.progs@[j])
        &&& accounted(pre.progs@, post.progs@, cmds@)
        &&& run_ok(cmds@, plant(pre.progs@.push(fresh(key, limits))), pre.pool_bps as int)
    })
}

// ---- Core::remove_program ------------------------------------------------------------------
/// The caller's part: at `release_at` the program's last access unit has left the mux.
///
/// Accepts exactly when the program exists and is not already removed. Then it is `gone`,
/// keeps its mux rate, and waits for nothing but its release to 0 at `release_at`: whatever
/// was pending is replaced, it no longer counts as a floor and no longer waits for rate.
pub open spec fn remove_program_post(
    pre: Core,
    post: Core,
    key: ProgramKey,
    release_at: u64,
    r: Result<(), ConfigError>,
) -> bool {
    &&& core_inv(pre) ==> core_inv(post)
    &&& (r is Ok <==> exists|i: int| find(pre.progs@, key, i) && !pre.progs@[i].gone)
    &&& (r is Err ==> post == pre)
    &&& (r is Ok ==> exists|i: int| remove_done(pre, post, key, release_at, i))
}

pub open spec fn remove_done(pre: Core, post: Core, key: ProgramKey, release_at: u64, i: int) -> bool {
            &&& find(pre.progs@, key, i)
            &&& only(pre, post, i)
            &&& post.progs@[i].gone
            &&& post.progs@[i].key == key
            &&& post.progs@[i].mux == pre.progs@[i].mux
            &&& post.progs@[i].pending == Some(Pending::Release { to: 0, at: release_at })
        }

// ---- Core::request_pool, settle --------------------------------------------------------------
/// Accepts exactly when the floors (and needs) fit `bps`. More (or the same) is the pool at
/// once and voids a smaller one on its way. Less becomes the pool when the mux rates fit
/// under it (at once if they do now, or left to the next `settle`), and replaces an earlier
/// request. No rate changes here.
pub open spec fn request_pool_post(pre: Core, post: Core, bps: u64, r: Result<(), ConfigError>) -> bool {
    &&& core_inv(pre) ==> core_inv(post)
    &&& (r is Ok <==> sum_floor(pre.progs@) <= bps)
    &&& (r is Err ==> post == pre)
    &&& (r matches Err(e) ==> e is Floors)
    &&& (r is Ok ==> {
        &&& post.progs@ == pre.progs@
        &&& (bps >= pre.pool_bps ==> post.pool_bps == bps && post.pending_pool is None)
        &&& (bps < pre.pool_bps && sum_mux(pre.progs@) > bps ==> post.pool_bps == pre.pool_bps
            && post.pending_pool == Some(bps))
        &&& (bps < pre.pool_bps && sum_mux(pre.progs@) <= bps ==> (post.pool_bps == bps
            && post.pending_pool is None) || (post.pool_bps == pre.pool_bps && post.pending_pool
            == Some(bps)))
    })
}

/// The smaller pool becomes the pool exactly when the mux rates fit under it.
pub open spec fn settle_post(pre: Core, post: Core) -> bool {
    &&& core_inv(pre) ==> core_inv(post)
    &&& post.progs@ == pre.progs@
    &&& match pre.pending_pool {
        Some(p) if sum_mux(pre.progs@) <= p => post.pool_bps == p && post.pending_pool is None,
        _ => post.pool_bps == pre.pool_bps && post.pending_pool == pre.pending_pool,
    }
}

// ---- Core::ticket --------------------------------------------------------------------------
/// The caller's part: `ticket` is what the encoder returned for the LAST `Command::Encoder`
/// of this program, reported before the next one is executed, and a new stream's tickets
/// (after `restart`) cannot be mistaken for the old stream's.
///
/// (Settled 2026-12-02, P3: a caller cannot report a ticket the encoder did not give. T5
/// needs the other answer too: `Core::refused`, in `src/core.rs` with its contract, takes a
/// lowering that waits for its ticket back. It was written after the bodies were read, so
/// it is not a blind contract.)
pub open spec fn ticket_post(pre: Core, post: Core, key: ProgramKey, ticket: u32) -> bool {
    &&& core_inv(pre) ==> core_inv(post)
    &&& post.pool_bps == pre.pool_bps && post.pending_pool == pre.pending_pool
    &&& post.progs@.len() == pre.progs@.len()
    &&& forall|i: int|
        0 <= i < pre.progs@.len() ==> {
            let p = pre.progs@[i];
            let q = #[trigger] post.progs@[i];
            match p.pending {
                // a lowering that waits for its ticket has it now
                Some(Pending::Lowering { to, ticket: None, release_at }) if p.key == key && live(
                    p,
                ) => q == Prog {
                    pending: Some(Pending::Lowering { to, ticket: Some(ticket), release_at: None }),
                    ..p
                },
                // one that has a ticket: unchanged, or the ticket replaced and the evidence
                // (release_at) voided with it. Never a release time kept under a new ticket.
                Some(Pending::Lowering { to, ticket: Some(t), release_at }) if p.key == key
                    && live(p) => q == p || q == Prog {
                    pending: Some(Pending::Lowering { to, ticket: Some(ticket), release_at: None }),
                    ..p
                },
                // anything else: nothing
                _ => q == p,
            }
        }
}

// ---- Core::access_unit ---------------------------------------------------------------------
/// The caller's part: `dts` is on the timeline of `poll`'s `now`, and is at least one buffer
/// delay D after the access unit was coded (so "D has passed" at `dts`: the mux must drain at
/// the highest rate of the last D). `ticket` is the newest ticket at the unit's submission.
///
/// (Settled 2026-12-02, an error in this contract: `ticket >= t` below is SPEC §8.6's "that
/// one or newer" read as the controller's comparison. It is the encoder wrapper's; the
/// controller takes exactly the ticket, `ticket == t`, since a newer one is of a rate it did
/// not command and is no evidence for the lowering. SPEC §8.6 says so now. `Core::ticket`
/// takes the rate the ticket is of, and checks the callers' part above as far as it can.)
///
/// A lowering that has its ticket and no release time, on an access unit whose ticket is that
/// one or newer: release time = `dts`. In EVERY other case nothing changes: no ticket yet (no
/// evidence), an older ticket, a release time already set (the FIRST such unit counts: a
/// later one must not push the release out, or the lowering never completes while the encoder
/// keeps producing), an inelastic or removed program, an unknown key.
pub open spec fn access_unit_post(pre: Core, post: Core, key: ProgramKey, dts: u64, ticket: u32) -> bool {
    &&& core_inv(pre) ==> core_inv(post)
    &&& post.pool_bps == pre.pool_bps && post.pending_pool == pre.pending_pool
    &&& post.progs@.len() == pre.progs@.len()
    &&& forall|i: int|
        0 <= i < pre.progs@.len() ==> {
            let p = pre.progs@[i];
            let q = #[trigger] post.progs@[i];
            match p.pending {
                Some(Pending::Lowering { to, ticket: Some(t), release_at: None }) if p.key == key
                    && live(p) && ticket >= t => q == Prog {
                    pending: Some(
                        Pending::Lowering { to, ticket: Some(t), release_at: Some(dts) },
                    ),
                    ..p
                },
                _ => q == p,
            }
        }
}

// ---- Core::poll ----------------------------------------------------------------------------
pub open spec fn due(p: Prog, now: u64) -> bool {
    match p.pending {
        Some(Pending::Lowering { to, ticket, release_at }) => ticket is Some && (
        release_at matches Some(at) && at <= now),
        Some(Pending::Release { to, at }) => at <= now,
        None => false,
    }
}

/// A program whose pending change is due has it: the mux at `to`, nothing pending. One that
/// is not due is untouched: a lowering with no ticket, or no picture under it, or whose
/// release time has not come, keeps the mux at the old rate (T3).
pub open spec fn completed(p: Prog, now: u64) -> Prog {
    if due(p, now) {
        match p.pending {
            Some(Pending::Lowering { to, ticket, release_at }) => Prog { mux: to, pending: None, ..p },
            Some(Pending::Release { to, at }) => Prog { mux: to, pending: None, ..p },
            None => p,
        }
    } else {
        p
    }
}

pub open spec fn sum_completed(s: Seq<Prog>, now: u64) -> int
    decreases s.len(),
{
    if s.len() == 0 {
        0
    } else {
        sum_completed(s.drop_last(), now) + (if s.last().gone && due(s.last(), now) {
            0
        } else {
            completed(s.last(), now).mux as int
        })
    }
}

/// `poll(now)`:
///  1. every due lowering and release is completed, and only those; a removed program whose
///     release is due is dropped from the list, the others stay, in order;
///  2. a smaller pool on its way becomes the pool if what is then committed fits under it
///     (must), and only if it does (the invariant);
///  3. programs that wait and whose whole deficit is then free are raised (mux, then a
///     running encoder), the rest are untouched.
/// Commands: every `Mux` that lowers before any that raises (run_ok), each consistent with
/// the state (accounted).
/// Progress (T5): afterwards nothing due is left, and nobody waits whose deficit is free.
pub open spec fn poll_post(pre: Core, post: Core, now: u64, cmds: Seq<Command>) -> bool {
    &&& core_inv(pre) ==> core_inv(post)
    // membership: exactly the removed-and-due are dropped
    &&& forall|i: int|
        0 <= i < pre.progs@.len() ==> (has_key(post.progs@, (#[trigger] pre.progs@[i]).key) <==> !(
        pre.progs@[i].gone && due(pre.progs@[i], now)))
    &&& forall|j: int|
        0 <= j < post.progs@.len() ==> exists|i: int|
            0 <= i < pre.progs@.len() && same_or_funded(
                completed(pre.progs@[i], now),
                #[trigger] post.progs@[j],
            )
    &&& post.progs@.len() <= pre.progs@.len()
    // the pool
    &&& match pre.pending_pool {
        Some(p) if sum_completed(pre.progs@, now) <= p => post.pool_bps == p && post.pending_pool
            is None,
        Some(p) => (post.pool_bps == pre.pool_bps && post.pending_pool == pre.pending_pool) || (
        post.pool_bps == p && post.pending_pool is None),
        None => post.pool_bps == pre.pool_bps && post.pending_pool is None,
    }
    // progress
    &&& forall|j: int| 0 <= j < post.progs@.len() ==> !due(#[trigger] post.progs@[j], now)
    &&& forall|j: int|
        0 <= j < post.progs@.len() && deficit_of(#[trigger] post.progs@[j]) > 0 ==> deficit_of(
            post.progs@[j],
        ) > free(post)
    // commands
    &&& accounted(pre.progs@, post.progs@, cmds)
    &&& run_ok(cmds, plant_at(pre.progs@, now), pre.pool_bps as int)
}

// ---- Core::fund, funding -------------------------------------------------------------------
/// Raises, in program order, every program that waits and whose WHOLE deficit is free; never
/// part of one; never a removed program; never beyond the pool. Must fund: a program whose
/// deficit is free (under the pool the allocation divides) after the earlier ones were served
/// is not left waiting. Must not: one whose deficit is not free under the pool.
pub open spec fn fund_post(pre: Core, post: Core, cmds: Seq<Command>) -> bool {
    &&& core_inv(pre) ==> core_inv(post)
    &&& post.pool_bps == pre.pool_bps && post.pending_pool == pre.pending_pool
    &&& post.progs@.len() == pre.progs@.len()
    &&& forall|j: int|
        0 <= j < pre.progs@.len() ==> same_or_funded(pre.progs@[j], #[trigger] post.progs@[j])
    &&& forall|j: int|
        0 <= j < post.progs@.len() && deficit_of(#[trigger] post.progs@[j]) > 0 ==> deficit_of(
            post.progs@[j],
        ) > free(post)
    &&& accounted(pre.progs@, post.progs@, cmds)
    &&& run_ok(cmds, plant(pre.progs@), pre.pool_bps as int)
}

/// Exactly: some program that is not removed has less than its floor (or need).
pub open spec fn funding_post(c: Core, r: bool) -> bool {
    r == exists|i: int| 0 <= i < c.progs@.len() && deficit_of(#[trigger] c.progs@[i]) > 0
}

// ---- Core::decreases -----------------------------------------------------------------------
/// The caller's part: one target per program.
pub open spec fn decreases_pre(pre: Core, want: Seq<u64>) -> bool {
    core_inv(pre) && want.len() == pre.progs@.len()
}

/// Per program, for ANY `want`, `step` (what `policy.step_down(encoder)` returned) and
/// `worth` (what `policy.worth` returned for the change considered):
///  - never: a `Mux` command, a change of any mux rate, a raise of an encoder, an encoder
///    below its floor (unless it already is: then untouched), a command for an inelastic or
///    removed program;
///  - a program with something in flight is left alone: a second lowering on top of one in
///    flight would void its ticket and start the wait again (T5: a target that keeps moving
///    down would hold the mux rate, and whoever waits for it, as long as it moves), and a
///    lowering on top of a release would replace the caller's release time by the encoder's
///    evidence (T8). [my reading; see (6) V7]
///  - otherwise the encoder goes down to `max(want, floor, step if stepped)` if that is
///    below its rate and (`any` or the policy says it is worth it), by one `Encoder` command,
///    and the lowering waits for its ticket: `Lowering { to, ticket: None, release_at: None }`.
pub open spec fn decreased(p: Prog, q: Prog, want: u64, any: bool, stepped: bool) -> bool {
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

pub open spec fn decreases_post(
    pre: Core,
    post: Core,
    want: Seq<u64>,
    any: bool,
    stepped: bool,
    cmds: Seq<Command>,
) -> bool {
    &&& core_inv(post)
    &&& post.pool_bps == pre.pool_bps && post.pending_pool == pre.pending_pool
    &&& post.progs@.len() == pre.progs@.len()
    &&& forall|i: int|
        0 <= i < pre.progs@.len() ==> decreased(
            pre.progs@[i],
            #[trigger] post.progs@[i],
            want[i],
            any,
            stepped,
        )
    // must lower: not stepped, any change counts, nothing in flight, target below the rate
    &&& (any && !stepped ==> forall|i: int|
        0 <= i < pre.progs@.len() ==> {
            let p = #[trigger] pre.progs@[i];
            live(p) && p.pending is None && want[i] < p.encoder && p.limits.min_bps < p.encoder
                ==> post.progs@[i].encoder == (if want[i] > p.limits.min_bps {
                want[i]
            } else {
                p.limits.min_bps
            })
        })
    &&& forall|k: int| 0 <= k < cmds.len() ==> (#[trigger] cmds[k]) is Encoder
    &&& accounted(pre.progs@, post.progs@, cmds)
    &&& run_ok(cmds, plant(pre.progs@), pre.pool_bps as int)
}

// ---- Core::increases -----------------------------------------------------------------------
/// Per program, for ANY `want` and policy:
///  - never: a lowering of any rate, an encoder above its ceiling or above its mux rate, a
///    command for an inelastic or removed program, a raise of a program with something in
///    flight (its mux rate is held for access units still queued and its pending change
///    would complete to a rate below the raised encoder);
///  - a raise is `Mux` then `Encoder`, to the same rate, at most `want`.
/// Carrier: the raises together take at most what is free under the pool the allocation
/// divides, less what the programs that wait still need (T4: an allocation raise never eats
/// the rate a floor or a need is waiting for).
pub open spec fn increased(p: Prog, q: Prog, want: u64) -> bool {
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

pub open spec fn increases_post(pre: Core, post: Core, want: Seq<u64>, cmds: Seq<Command>) -> bool {
    &&& core_inv(post)
    &&& post.pool_bps == pre.pool_bps && post.pending_pool == pre.pending_pool
    &&& post.progs@.len() == pre.progs@.len()
    &&& forall|i: int|
        0 <= i < pre.progs@.len() ==> increased(pre.progs@[i], #[trigger] post.progs@[i], want[i])
    &&& (sum_mux(post.progs@) > sum_mux(pre.progs@) ==> sum_mux(post.progs@) + sum_deficit(
        post.progs@,
    ) <= target(pre))
    &&& accounted(pre.progs@, post.progs@, cmds)
    &&& run_ok(cmds, plant(pre.progs@), pre.pool_bps as int)
}

// ------------------------------------------------------------------------------------------
// (5) Trace-level objectives, over the plant, and what each follows from.
//
// A trace is any sequence of calls of the functions above (with `ticket`, `access_unit` and
// the times of `poll` as the plant reports them), each followed by the caller executing the
// returned commands in order. Plant mux rate of a program = the last `Mux` command (or the
// rate `restart` returned, from the new stream's first access unit on). Plant encoder cap =
// the last `Encoder` command (or the rate `restart` returned).
//
// T1  POOL. At every instant, also between two commands of one call, Σ plant mux <= the pool
//     the caller may count on (`pool_bps`), through a restart, a join, a removal, a mode
//     change and a pool change.
//       From: I-E in `core_inv` kept by every function; `accounted` (the state IS the plant);
//       `run_ok` (every prefix); `restart_holds` (the one place where the plant lags the
//       state); `plant_at` + the caller's promise for a removal; `request_pool_post` /
//       `settle_post` (the pool only shrinks under what is committed).
// T2  A RAISE AFTER ITS FUNDING. A `Mux` raise is in effect only after the `Mux` lowerings
//     that pay for it. From: `run_ok` with I-E (a raise fits under the pool given the mux
//     rates in effect before it).
// T3  A LOWERING COMPLETES ONLY ON EVIDENCE. A program's plant mux rate goes below a rate R
//     its encoder was told only after (a) the encoder was told the lower rate, (b) its ticket
//     for THAT command was reported, (c) an access unit carrying that ticket or a newer one
//     was reported, (d) `now >= ` that unit's DTS.
//       From: `completed`/`due` (poll lowers only then); `access_unit_post` (release time only
//       with a ticket and a unit that reaches it); `ticket_post` (a ticket never keeps an
//       older release time); I-P (`to == encoder`: every function that changes `encoder`
//       leaves either nothing pending or a lowering to the new rate with NO ticket and NO
//       release time: `decreased`, `increased`, `funded`, `restart_post`, `set_elastic_post`);
//       and the callers' part in `ticket_post`.
// T4  EVERY ACCEPTED FLOOR IS REACHED. A floor or need accepted (I-G) is granted in bounded
//     time, given: the caller polls, reports tickets and access units, the release times it
//     gave pass, and the targets it gives `decreases` while `funding()` leave room
//     (Σ max(want_i, floor_i) over elastic programs + Σ needs <= target pool).
//       From: I-G; `fund_post` (whoever fits is funded); `increases_post` (raises leave the
//       waiting programs' deficits free); `decreases_post` "must lower"; T5.
//       NOT from the core alone: the last condition is the policy's. The core cannot make
//       a floor reachable "whatever a policy returns"; see (6) V8.
// T5  NOTHING STALLS. Every pending change completes in bounded time under the same fairness:
//     a lowering after its ticket, the first access unit under it, and that unit's DTS; a
//     release at its time; a removed program is dropped at its time; a smaller pool becomes
//     the pool once the lowerings it needs complete.
//       From: `poll_post` progress clauses; `access_unit_post` (first unit, not last);
//       `decreased`/`increased` (nothing in flight is restarted); I-N (nothing held without
//       something pending that will release it).
// T6  DELIVERY COVERS PRODUCTION. At every instant a running encoder's cap <= its plant mux
//     rate, and the mux rate is at least every cap in effect during the last D.
//       From: I-D; `plant_ok`'s second clause on every prefix (mux before encoder on a raise);
//       T3.
// T7  THE CEILING. A running encoder is never told more than its ceiling. From: I-F.
// T8  A NEED IS HELD. An inelastic program's plant mux rate is at least its need from the
//     grant on, and goes below a rate it had only at a release time the caller gave for it.
//       From: I-P (inelastic: release exactly to the need); `set_inelastic_post` (a rise
//       voids an earlier release); `decreased` / `increased` (do not touch it).
// T9  A REMOVAL frees its rate at the time given and not before, and a removed program is
//     never raised, lowered, counted as waiting or as a floor.
//       From: `remove_program_post`, `floor_of`, `same_or_funded`, `poll_post`.
//
// ------------------------------------------------------------------------------------------
// (6) Where SPEC.md / the docs are too vague to formalize (each a choice made above).
//
// V1  restart and the pool. §8.5 says the new stream "takes the mux's rate with its first
//     access unit, a second or more after the switch was decided" and reads the controller's
//     mux rate THEN; the doc of `Controller::restart` says the returned rate is "for the
//     encoder and the mux alike ... never more than it had, so the pool stays within its
//     budget". Neither says what the controller counts for the program between the call and
//     the first access unit when the new rate is below the old (a lower ceiling; a lowering
//     forgotten). The old stream is still delivered at the old rate. Formalized as
//     `restart_holds`; no release time is passed to `restart`, so a correct release cannot
//     be scheduled by it.
//     SETTLED (2026-12-02): `restart` is given the release time; SPEC §8.5 "The old stream's
//     rate" says what the controller counts until then (what the program had).
// V2  "what the program had" in restart: its mux rate or its encoder's, when a lowering is
//     in flight? Formalized only as bounds (<= mux, within the new limits where possible).
// V3  restart / set_elastic of a program that has nothing yet (added, not funded): the
//     start rate is 0 and an `Encoder { bps: 0 }` would be commanded. Not excluded here.
// V4  Which pool "fits" means while a smaller pool is on its way: formalized as the target
//     pool everywhere a floor or need is accepted (else I-G breaks and the smaller pool may
//     never be reached). (Right all along: `restart` and `set_elastic` checked against
//     `pool_bps`, F2, fixed 2026-12-02; SPEC §8.5 says which pool now.) Which pool funding draws on: the docs say "under the smaller pool"
//     only for `increases`; for `fund` both are allowed here between the two bounds.
// V5  ticket: what a second ticket for the same lowering does; whether ticket 0 ("none")
//     can be reported; ticket order at u32 wrap; whether tickets continue across a restart
//     (a new encoder that counts from 1 again makes an old stream's late access unit look
//     newer). Left to the callers' part.
// V6  access_unit's release time: §8.5 says "one buffer delay D has passed"; lib.rs says "D
//     has passed since that picture's decoding time minus D", i.e. the DTS itself. The core
//     has no D; formalized as release time = `dts` as given.
// V7  Whether a program with a change in flight may be lowered or raised again. Formalized
//     as "left alone" (the only reading under which T5 has a bound that does not depend on
//     how the targets move).
// V8  §8.4's allocation and the docs' "lowered toward the allocation" do not say that the
//     targets given while a program waits leave room for it. Liveness of funding is
//     therefore conditional (T4).
// V9  The order of the commands of one call across programs (§8.5 orders the halves of one
//     change only). Formalized as `run_ok`.
// V10 Whether the caller reads `pool()` before or after executing the commands of the call
//     that shrank it. `run_ok` is stated against the pool before the call; I-E against the
//     pool after it.
// V11 A removed program at its release: whether a `Mux { bps: 0 }` is commanded (the program
//     is being torn down). `accounted` forbids commands for programs no longer in the list;
//     `plant_at` takes the caller's promise instead.
// V12 set_limits on an inelastic program ("keeps its need, and takes its limits back with
//     set_elastic"): whether the limits given are stored, and whether the ceiling check
//     applies. Formalized as: stored, checked.
// V13 Arithmetic: nothing bounds a rate. The contracts require no wrap for any u64 input;
//     where that fails the bound is a caller's precondition to be found in phase 2.
//     (Found: `Core::new`'s sum of the floors, `start`'s two bounds on the rates given, and
//     `pool + floor <= u64::MAX` in five steps. No caller kept any; all are checks in the
//     bodies since 2026-12-02, P2, and the core has no arithmetic precondition left.)
// V14 The error returned when several conditions fail, and which variant reports a changed
//     ceiling.
} // verus!
