//! The table carousel (SPEC §7.2, §7.6): every table has a period and a next due time; due
//! tables queue on their PID; each slot the carousel offers the packet of the most overdue
//! PID whose buffer models admit it.
//!
//! Buffer models (`docs/notes/standards-digest.md` §1.6, §2.3):
//! - PAT and PMT: the system transport buffer TBsys of each program, 512 bytes at Rxsys =
//!   1 Mbit/s, and its system buffer Bsys, 1,536 bytes at 80 kbit/s. Both are one per
//!   program, fed by the PAT and that program's PMT together (H.222.0 §2.4.2.3): a PAT
//!   packet needs room in every program's, a PMT packet in its program's;
//! - every table PID: a transport buffer of its own, 512 bytes at 1 Mbit/s (what bounds a
//!   PSIP PID; for the PAT and a PMT the program's TBsys is the stricter);
//! - PSIP PIDs (0x1FFB, EIT, ETT): the smoothing buffer, 1,024 bytes at 250 kbit/s (SCTE 54
//!   Table 2; A/65 §7.1), which takes whole packets (188 bytes each, H.222.0 §2.6.30) and so
//!   also caps each PID at 250 kbit/s of transport packets.
//!
//! The budget of all tables together ([`TABLE_BUDGET_BPS`]): the carrier's plan gives the
//! tables a share and the rest to audio and video, and the mux sends a table packet ahead of
//! both. So the carousel never sends more than its budget in any one second, whatever the
//! guide holds: a token bucket over every table PID. The base tables (PAT, PMT, and the PSIP
//! base PID with MGT, CVCT, STT and RRT) are sent first and may spend any credit; the guide
//! (EIT and ETT PIDs) is sent only when the bucket is full, so it takes what the base tables
//! leave and never the burst they need to keep their periods. A guide larger than its share
//! repeats more slowly; [`Carousel::deferred`] counts the instances that cost.
//!
//! The budget follows the base tables ([`budget_for`], [`Carousel::budget_bps`]): their
//! intervals are the standards' (A/53-3 §5.4.1, SCTE 54 §7.5, A/65 Table 7.1), so what they
//! need at their periods ([`Carousel::base_demand_bps`]) is not the carousel's to refuse.
//! While they need no more than the plan's share has room for, the budget is the plan's
//! (every carrier the configuration loader accepts: it refuses one whose tables need more);
//! beyond it the budget is a quarter more than they need, and the guide takes the quarter.
//!
//! Sections on one PID are sent whole and in order; a new table set replaces the old one for
//! everything not yet started, so a section in flight finishes with the content it began with.
//!
//! A PMT switch ([`Carousel::switch`]) is a program's new PMT that must be valid at a given
//! access unit (SPEC §7.8): it is sent at once, ahead of every other table and outside the
//! budget, and the carousel says when it is valid ([`Carousel::switch_valid_at`]): when its
//! last byte has left the program's Bsys (H.222.0 §2.4.4, p.46).

use std::collections::VecDeque;

use tb_psip::build::{Table, TableKind, TableSet};
use tb_psip::gps::{DstRule, GpsSeconds, LeapSeconds};
use tb_ts::section::{Cursor, Section};
use tb_ts::{Cc, Packet, Pid, STC_HZ};

use vstd::prelude::*;

use crate::bucket::{Leaky, Tokens};
// (the contracts are used in specifications only, which the plain build erases)
#[allow(unused_imports)]
use crate::contracts as c;

const MS: u64 = STC_HZ / 1000;

/// What the tables of one carrier may take of it, bit/s of transport packets: the figure the
/// carrier's plan sets aside (SPEC §6.5: PAT 17, PMTs 30, PSIP base 25 and the guide up to 200
/// kbit/s, rounded up). In any one second the carousel sends at most this, while the base
/// tables need no more than it has room for ([`budget_for`]).
pub const TABLE_BUDGET_BPS: u64 = 300_000;

/// Table packets that may go back to back from a full bucket: more than the base tables of a
/// six-program carrier need when all fall due together (PAT 1, PMTs 6, MGT 2, CVCT 3, STT 1).
const BURST: u64 = 16;

/// The budget of all tables of a carrier whose base tables (PAT, PMTs, MGT, CVCT, STT, RRT)
/// need `base_demand_bps` at their periods, bit/s of transport packets: the plan's
/// [`TABLE_BUDGET_BPS`] while that has room for them, else a quarter more than they need
/// and the burst. In any one second the carousel sends at most this.
///
/// A/53-3 §5.4.1 and SCTE 54 §7.5 bound the PAT's and each PMT's interval, A/65 Table 7.1
/// the MGT's and the CVCT's, for any number of programs; a fixed budget kept them up to 35
/// programs of one-packet PMTs (36: an MGT over 150 ms; 38: a PMT over 400 ms).
pub const fn budget_for(base_demand_bps: u64) -> u64 {
    let need = base_demand_bps
        .saturating_add(base_demand_bps / 4)
        .saturating_add(BURST * 188 * 8);
    if need > TABLE_BUDGET_BPS {
        need
    } else {
        TABLE_BUDGET_BPS
    }
}

/// The rate credit accrues at for a budget of `budget_bps`. A second can take a full bucket
/// and a second's credit, so the burst is taken off the budget: [`BURST`] packets and this
/// rate for one second are the budget.
const fn fill_bps(budget_bps: u64) -> u64 {
    budget_bps.saturating_sub(BURST * 188 * 8)
}

/// Who goes first inside the budget. PAT and PMT have the least margin to their limits (90 of
/// 100 ms; SPEC §7.2), the PAT the least.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Class {
    /// A PMT switch: one section, sent before anything else.
    Switch,
    /// The PAT.
    Pat,
    /// PMTs and the PSIP base PID: MGT, CVCT, STT, RRT.
    Base,
    /// EIT-0 while it keeps its period: an instance that has waited less than one period
    /// (450 ms, against A/65 §7.1's recommended 500 ms; SCTE 54 §7.8.1.2), within the guide's
    /// share. Until 2026-12-08 it was of the guide's class and waited behind every later EIT
    /// that fell due with it, up to 530 ms when EIT-4 and later came round. An EIT-0 that
    /// cannot keep its period (a guide larger than the share) is of the guide's class again,
    /// so it does not hold the rest of the guide. It spends what the base tables will not
    /// need before the bucket could fill again ([`Carousel::base_soon`]), the rest of the
    /// guide only from a full bucket.
    GuideNow,
    /// EIT and ETT PIDs.
    Guide,
}

impl Class {
    fn of(k: EntryKind) -> Class {
        match k {
            EntryKind::Table(TableKind::Pat) => Class::Pat,
            EntryKind::Table(TableKind::Eit(_) | TableKind::EventEtt(_)) => Class::Guide,
            EntryKind::Table(
                TableKind::Pmt(_) | TableKind::Mgt | TableKind::Cvct | TableKind::Rrt(_),
            )
            | EntryKind::Stt => Class::Base,
        }
    }
}

/// Repetition periods, 27 MHz ticks (defaults from SPEC §7.2). Nothing refuses a period: one
/// above its table's limit breaks the limit, and one of 0 sends the table as often as its
/// buffers and the budget allow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Periods {
    /// PAT (≤ 100 ms required).
    pub pat: u64,
    /// Each PMT (≤ 400 ms).
    pub pmt: u64,
    /// MGT (≤ 150 ms).
    pub mgt: u64,
    /// CVCT (≤ 400 ms).
    pub cvct: u64,
    /// STT (≤ 10 s on cable; 1 s is the terrestrial figure receivers are built around).
    pub stt: u64,
    /// EIT-0 (500 ms recommended).
    pub eit0: u64,
    /// EIT-1 to EIT-3.
    pub eit_near: u64,
    /// EIT-4 and later.
    pub eit_far: u64,
    /// Event ETT-0 to ETT-3.
    pub ett_near: u64,
    /// Later event ETTs.
    pub ett_far: u64,
    /// Each RRT (≤ 60 s, A/65 Table 7.1).
    pub rrt: u64,
}

impl Default for Periods {
    fn default() -> Self {
        Periods {
            pat: 90 * MS,
            pmt: 300 * MS,
            mgt: 100 * MS,
            cvct: 250 * MS,
            // A little inside the 1 s receivers are built around and the 500 ms A/65
            // recommends, so that scheduling jitter never takes a gap over them.
            stt: 900 * MS,
            eit0: 450 * MS,
            eit_near: 3000 * MS,
            eit_far: 30_000 * MS,
            ett_near: 10_000 * MS,
            ett_far: 60_000 * MS,
            rrt: 10_000 * MS,
        }
    }
}

impl Periods {
    fn of(&self, k: TableKind) -> u64 {
        match k {
            TableKind::Pat => self.pat,
            TableKind::Pmt(_) => self.pmt,
            TableKind::Mgt => self.mgt,
            TableKind::Cvct => self.cvct,
            TableKind::Eit(0) => self.eit0,
            TableKind::Eit(k) if k < 4 => self.eit_near,
            TableKind::Eit(_) => self.eit_far,
            TableKind::EventEtt(k) if k < 4 => self.ett_near,
            TableKind::EventEtt(_) => self.ett_far,
            TableKind::Rrt(_) => self.rrt,
        }
    }
}

/// How the STT is made: GPS time from the wall clock the mux is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SttConfig {
    /// GPS − UTC.
    pub leap: LeapSeconds,
    /// Daylight-saving rule.
    pub dst: DstRule,
}

/// The relation between the carrier's STC and UTC, sampled by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WallClock {
    /// An STC value.
    pub stc: u64,
    /// Unix time at that STC value, nanoseconds.
    pub unix_nanos: i128,
}

impl WallClock {
    /// Unix nanoseconds at STC `t`.
    pub fn unix_nanos_at(&self, t: u64) -> i128 {
        let dt = i128::from(t) - i128::from(self.stc);
        self.unix_nanos + dt * 1000 / 27
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum EntryKind {
    Table(TableKind),
    Stt,
}

#[derive(Debug, Clone)]
struct Entry {
    pid: Pid,
    kind: EntryKind,
    /// Not sent until it is switched to ([`Carousel::add_dormant`]): a program added while
    /// the mux runs has its PMT here before it is announced.
    dormant: bool,
    sections: Vec<Section>,
    period: u64,
    next_due: u64,
    queued: bool,
    /// STC when the last instance started, for statistics.
    last_start: Option<u64>,
    /// Longest start-to-start gap seen, ticks.
    pub max_gap: u64,
}

#[derive(Debug)]
struct Pending {
    due: u64,
    entry: usize,
    cursor: Cursor<Section>,
    started: bool,
    /// A PMT switch ([`Carousel::switch`]).
    switch: bool,
    /// The version of a table sent at once ([`Carousel::switch`], [`Carousel::send_now`]):
    /// a later instance of another version queues behind it rather than dropping it, so
    /// every version given airs (A/65 §6.2: a version steps by one per change).
    version: Option<u8>,
}

#[derive(Debug)]
struct PidQueue {
    pid: Pid,
    cc: Cc,
    tb: Leaky,
    smoothing: Option<Leaky>,
    /// Program indices whose Bsys this PID feeds (all for the PAT, one for a PMT).
    bsys: Vec<usize>,
    /// The first class of the tables on it.
    class: Class,
    /// Since its last packet, the budget refused a packet its buffers admitted.
    held: bool,
    pending: VecDeque<Pending>,
}

/// Statistics of one table, for metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableStat {
    /// Its PID.
    pub pid: Pid,
    /// Its configured period, ticks.
    pub period: u64,
    /// The longest start-to-start gap seen, ticks.
    pub max_gap: u64,
}

/// The carousel of one carrier.
#[derive(Debug)]
pub struct Carousel {
    periods: Periods,
    entries: Vec<Entry>,
    pids: Vec<PidQueue>,
    bsys: Vec<Leaky>,
    /// TBsys of each program (512 bytes at 1 Mbit/s, fed by the PAT and its PMT; H.222.0
    /// §2.4.2.3): a PAT or PMT packet goes only when the TBsys of every program it enters
    /// has room for it (`admitted`), and a PMT switch is valid once it has drained.
    tbsys: Vec<Leaky>,
    /// PMT switches in progress by PID: when the section is valid, once its last packet is out.
    switching: Vec<(Pid, Option<u64>)>,
    stt: Option<SttConfig>,
    /// The budget of every table PID together, at the rate the base tables' need gives it
    /// ([`budget_for`]).
    budget: Tokens,
    /// The STC of the last slot asked for, for a change of the budget's rate.
    at: u64,
    /// Instances skipped because the previous one had not started yet.
    pub overruns: u64,
    /// Of those, the instances on a PID that the budget was holding back: repetitions that
    /// the tables' share of the carrier had no room for.
    pub deferred: u64,
    /// STT instances skipped for want of a wall clock.
    pub stt_without_clock: u64,
}

verus! {

/// Every buffer of `v` is one `Leaky::new` made and its methods kept.
pub open spec fn all_wf(v: Seq<Leaky>) -> bool {
    forall|i: int| 0 <= i < v.len() ==> (#[trigger] v[i]).wf()
}

/// The system buffers of each program, in the terms of `contracts/blind.rs`.
pub open spec fn sys_of(bsys: Seq<Leaky>, tbsys: Seq<Leaky>) -> Seq<c::SysM> {
    Seq::new(bsys.len(), |i: int| c::SysM { tbsys: tbsys[i]@, bsys: bsys[i]@ })
}

/// The admission of one table packet of a PID at `now` (`Carousel::next_packet`): the PID's
/// own transport buffer, its smoothing buffer when it is a PSIP PID, and of every program it
/// feeds (`feeds`: every program for the PAT, its program for a PMT) the system transport
/// buffer TBsys and the system buffer Bsys, in this order, stopping at the first that refuses.
///
/// H.222.0 §2.4.2.3: the packets of PID 0 and of the selected program's program_map_PID
/// enter ONE TBsys of 512 bytes, whole; §2.4.2.6: "TBn and TBsys shall not overflow". So a
/// PAT packet needs 188 bytes of room in the TBsys of every program, and a PMT packet in its
/// program's, which the PAT's packets fill too (`c::sys_fits`, of `c::carousel_may_send`).
/// The PID's own buffer `tb` is what bounds a PID that feeds no program (a PSIP PID, as
/// "systems data" of §2.4.2.3); for a PAT or PMT PID the TBsys it feeds is the stricter.
///
/// A/65 §7.1 and SCTE 54 §7.8.1.2 give each PSIP PID a smoothing buffer of 1,024 bytes that
/// leaks at 250,000 bit/s; H.222.0 §2.6.30: "bytes of transport stream packets of the
/// associated program element(s) … are input to a buffer SBn", so a packet takes 188 bytes
/// of it, its header too (184 were counted before 2026-12-02).
///
/// The blind contract is `c::carousel_may_send`, whole: a packet goes only if every buffer
/// it enters has room.
///
/// `tbsys` and `bsys` are one entry per program (`Carousel::new`, `add_program` and
/// `remove_program` keep them so).
#[allow(clippy::ptr_arg, clippy::single_match, reason = "the form Verus takes")]
fn admitted(
    tb: &mut Leaky,
    smoothing: &mut Option<Leaky>,
    feeds: &Vec<usize>,
    bsys: &mut Vec<Leaky>,
    tbsys: &mut Vec<Leaky>,
    now: u64,
) -> (r: bool)
    requires
        old(tb).wf(),
        match *old(smoothing) {
            Some(s) => s.wf(),
            None => true,
        },
        all_wf(old(bsys)@),
        all_wf(old(tbsys)@),
        // (the smoothing buffer of a PSIP PID as `Carousel::pid_queue` makes it)
        match *old(smoothing) {
            Some(s) => s@.size == c::SB_BYTES() && s@.rate == c::SB_BPS(),
            None => true,
        },
    ensures
        final(tb).wf(),
        match *final(smoothing) {
            Some(s) => s.wf(),
            None => true,
        },
        final(smoothing).is_some() == old(smoothing).is_some(),
        all_wf(final(bsys)@),
        final(bsys)@.len() == old(bsys)@.len(),
        all_wf(final(tbsys)@),
        final(tbsys)@.len() == old(tbsys)@.len(),
        r ==> c::buf_fits(old(tb)@, now as int, 188),
        r ==> forall|k: int|
            0 <= k < feeds@.len() ==> (#[trigger] feeds@[k]) < old(bsys)@.len() && feeds@[k]
                < old(tbsys)@.len(),
        // H.222.0 §2.4.2.3, §2.4.2.6: TBsys and Bsys of every program the packet enters;
        // §2.6.30: the smoothing buffer of a PSIP PID
        r ==> c::carousel_may_send(
            sys_of(old(bsys)@, old(tbsys)@),
            |i: int| exists|k: int| 0 <= k < feeds@.len() && (#[trigger] feeds@[k]) as int == i,
            match *old(smoothing) {
                Some(s) => Some(s@),
                None => None,
            },
            now as int,
            184,
        ),
{
    if !tb.admits(now, 188) {
        return false;
    }
    match *smoothing {
        Some(mut sb) => {
            let ok = sb.admits(now, 188);
            *smoothing = Some(sb);
            if !ok {
                return false;
            }
        },
        None => {},
    }
    let mut k: usize = 0;
    while k < feeds.len()
        invariant
            tb.wf(),
            match *smoothing {
                Some(s) => s.wf(),
                None => true,
            },
            smoothing.is_some() == old(smoothing).is_some(),
            all_wf(bsys@),
            bsys@.len() == old(bsys)@.len(),
            all_wf(tbsys@),
            tbsys@.len() == old(tbsys)@.len(),
            k <= feeds@.len(),
            forall|j: int|
                0 <= j < k ==> (#[trigger] feeds@[j]) < old(bsys)@.len() && feeds@[j] < old(
                    tbsys,
                )@.len() && c::buf_fits(old(tbsys)@[feeds@[j] as int]@, now as int, 188)
                    && c::buf_fits(old(bsys)@[feeds@[j] as int]@, now as int, 184),
            // a buffer already asked is the same buffer later (`admits` only drains to `now`)
            forall|i: int|
                0 <= i < bsys@.len() ==> (#[trigger] bsys@[i])@ == old(bsys)@[i]@ || bsys@[i]@
                    == c::buf_at(old(bsys)@[i]@, now as int),
            forall|i: int|
                0 <= i < tbsys@.len() ==> (#[trigger] tbsys@[i])@ == old(tbsys)@[i]@
                    || tbsys@[i]@ == c::buf_at(old(tbsys)@[i]@, now as int),
        decreases feeds@.len() - k,
    {
        let b = feeds[k];
        if b >= bsys.len() || b >= tbsys.len() {
            return false;
        }
        // the whole packet in the program's TBsys
        let mut t = tbsys[b];
        let ok = t.admits(now, 188);
        tbsys.set(b, t);
        if !ok {
            return false;
        }
        let mut l = bsys[b];
        let ok = l.admits(now, 184);
        bsys.set(b, l);
        if !ok {
            return false;
        }
        k += 1;
    }
    true
}

} // verus!

/// The longest a base table may take from one occurrence to the next, ticks: PAT 100 ms and
/// PMT 400 ms (A/53-3 §5.4.1; SCTE 54 §7.5), MGT 150 ms, CVCT 400 ms and RRT 60 s (A/65
/// Table 7.1; SCTE 54 Table 1), STT 10 s on cable (SCTE 54 Table 1). `None` for the guide's
/// tables, which have no required interval on cable.
fn interval_limit(kind: EntryKind) -> Option<u64> {
    Some(match kind {
        EntryKind::Table(TableKind::Pat) => 100 * MS,
        EntryKind::Table(TableKind::Pmt(_)) => 400 * MS,
        EntryKind::Table(TableKind::Mgt) => 150 * MS,
        EntryKind::Table(TableKind::Cvct) => 400 * MS,
        EntryKind::Table(TableKind::Rrt(_)) => 60_000 * MS,
        EntryKind::Stt => 10_000 * MS,
        EntryKind::Table(TableKind::Eit(_) | TableKind::EventEtt(_)) => return None,
    })
}

/// A base table that does not keep its interval ([`check_tables`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlowTable {
    /// Its PID.
    pub pid: Pid,
    /// Which table (`None`: the STT).
    pub kind: Option<TableKind>,
    /// The longest it took from the start of one occurrence to the start of the next, ticks.
    pub gap: u64,
    /// The most the standards allow, ticks.
    pub limit: u64,
}

/// What [`check_tables`] found of a table set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableCheck {
    /// What the base tables need at their periods, bit/s ([`Carousel::base_demand_bps`]).
    pub base_demand_bps: u64,
    /// The budget the carousel runs them at ([`budget_for`]): more than
    /// [`TABLE_BUDGET_BPS`] when they need more than a carrier's plan sets aside.
    pub budget_bps: u64,
    /// The base tables that do not keep their intervals, however much the budget is.
    pub slow: Vec<SlowTable>,
}

/// Whether the carousel keeps the standards' intervals of the base tables of `set` (PAT,
/// PMTs, MGT, CVCT, STT, RRT) on a carrier at `rate`, and what they need of it: the carousel
/// itself, run alone over the table set for ten seconds of slots (the periods' phases come
/// round within nine).
///
/// The budget follows the tables, so what stops a table is its buffers: the tables of the
/// PSIP base PID share one smoothing buffer (250 kbit/s) and go whole and in order, so the
/// MGT waits behind a CVCT in flight. With the default periods that is within 150 ms up to
/// about fifty programs of one audio track on a carrier, and not with 64 (174 ms). A caller
/// that plans a carrier (the configuration loader) refuses a table set with a slow table,
/// and one that needs more than its plan sets aside.
pub fn check_tables(
    set: &TableSet,
    periods: Periods,
    stt: Option<SttConfig>,
    rate: crate::TsRate,
) -> TableCheck {
    let numbers: Vec<u16> = set
        .tables
        .iter()
        .filter_map(|t| match t.kind {
            TableKind::Pmt(n) => Some(n.get()),
            _ => None,
        })
        .collect();
    let clock = crate::SlotClock::new(rate, tb_ts::Stc(0));
    let mut car = Carousel::new(periods, numbers.len(), stt);
    car.set(set, 0, |n| numbers.iter().position(|&m| m == n));
    // (any time will do for the STT's content: 2023-11-14)
    let wall = WallClock {
        stc: 0,
        unix_nanos: 1_700_000_000 * 1_000_000_000,
    };
    let end = 10 * STC_HZ;
    let mut n = 0u64;
    loop {
        let now = clock.stc(n).0;
        if now >= end {
            break;
        }
        let sent = car.next_packet(now, Some(&wall)).is_some();
        // (nothing waits: on to the slot the next table is due in)
        n = match car.idle_until() {
            Some(t) if !sent && t > now => clock.slot_at_or_after(tb_ts::Stc(t)).max(n + 1),
            _ => n + 1,
        };
    }
    let slow = car
        .entries
        .iter()
        .filter_map(|e| {
            let limit = interval_limit(e.kind)?;
            // (one that never came a second time is as late as the run is long)
            let gap = match e.last_start {
                Some(l) => e.max_gap.max(end.saturating_sub(l + e.period)),
                None => end,
            };
            (gap > limit).then_some(SlowTable {
                pid: e.pid,
                kind: match e.kind {
                    EntryKind::Table(k) => Some(k),
                    EntryKind::Stt => None,
                },
                gap,
                limit,
            })
        })
        .collect();
    TableCheck {
        base_demand_bps: car.base_demand_bps(),
        budget_bps: car.budget_bps(),
        slow,
    }
}

fn is_psip(pid: Pid) -> bool {
    pid == Pid::PSIP_BASE || (0x1D00..=0x1E80).contains(&pid.get())
}

impl Carousel {
    /// The daylight-saving rule of the STTs made from now on (a reload's `[guide]
    /// daylight_saving`; none made without an STT).
    pub fn set_dst(&mut self, dst: DstRule) {
        if let Some(s) = &mut self.stt {
            s.dst = dst;
        }
    }

    /// An empty carousel for `programs` programs.
    pub fn new(periods: Periods, programs: usize, stt: Option<SttConfig>) -> Self {
        Carousel {
            periods,
            entries: Vec::new(),
            pids: Vec::new(),
            bsys: (0..programs).map(|_| Leaky::new(1536, 80_000, 0)).collect(),
            tbsys: (0..programs)
                .map(|_| Leaky::new(512, 1_000_000, 0))
                .collect(),
            switching: Vec::new(),
            stt,
            budget: Tokens::new(fill_bps(TABLE_BUDGET_BPS), BURST, 0),
            at: 0,
            overruns: 0,
            deferred: 0,
            stt_without_clock: 0,
        }
    }

    fn pid_queue(&mut self, pid: Pid, bsys: Vec<usize>, class: Class) -> usize {
        if let Some(i) = self.pids.iter().position(|q| q.pid == pid) {
            self.pids[i].class = self.pids[i].class.min(class);
            return i;
        }
        self.pids.push(PidQueue {
            pid,
            cc: Cc::new(0),
            tb: Leaky::new(512, 1_000_000, 0),
            smoothing: is_psip(pid).then(|| Leaky::new(1024, 250_000, 0)),
            bsys,
            class,
            held: false,
            pending: VecDeque::new(),
        });
        self.pids.len() - 1
    }

    /// Replaces the table set at STC `now`. `pmt_program` maps a PMT's program number to the
    /// mux's program index (for its Bsys). Tables that existed keep their schedule.
    pub fn set(&mut self, set: &TableSet, now: u64, pmt_program: impl Fn(u16) -> Option<usize>) {
        self.set_keeping(set, now, pmt_program, |_, _| false, |_| false);
    }

    /// [`Carousel::set`], except that a table on a PID for which `keep` is true keeps the
    /// content it has (when it has one): a program whose PMT is waiting for a switch keeps
    /// the PMT in force until the switch. A table the set does not have, of a kind for which
    /// `retain` is true, stays as it is (a program being taken off keeps its PMT until its
    /// last byte has gone; one not yet announced keeps its dormant PMT).
    pub fn set_keeping(
        &mut self,
        set: &TableSet,
        now: u64,
        pmt_program: impl Fn(u16) -> Option<usize>,
        keep: impl Fn(Pid, TableKind) -> bool,
        retain: impl Fn(TableKind) -> bool,
    ) {
        let mut entries = Vec::new();
        let all: Vec<usize> = (0..self.bsys.len()).collect();
        for (i, t) in set.tables.iter().enumerate() {
            let kind = EntryKind::Table(t.kind);
            let bsys = match t.kind {
                TableKind::Pat => all.clone(),
                TableKind::Pmt(p) => pmt_program(p.get()).into_iter().collect(),
                _ => Vec::new(),
            };
            self.pid_queue(t.pid, bsys, Class::of(kind));
            let period = self.periods.of(t.kind);
            let old = self
                .entries
                .iter()
                .find(|e| e.pid == t.pid && e.kind == kind);
            let sections = match old {
                Some(o) if keep(t.pid, t.kind) => o.sections.clone(),
                _ => t.sections.clone(),
            };
            // New tables are spread over their first period so a whole set does not fall due
            // in one slot. A table whose content changed is sent as soon as a new one would
            // be: the MGT that announces its new version goes at once (its own content
            // changed too), and the table must follow within the time A/65 §6.2's version
            // numbers are read in, not one period of a 30 s EIT later (`MGT-VERSION`).
            // (a period of 0, which nothing refuses, is taken as one tick: as often as the
            // buffers and the budget allow)
            let spread = now + (i as u64 * 7 * MS) % period.max(1);
            let next_due = match old {
                None => spread,
                Some(o) if o.sections != sections => o.next_due.min(spread),
                Some(o) => o.next_due,
            };
            entries.push(Entry {
                pid: t.pid,
                kind,
                dormant: old.is_some_and(|o| o.dormant),
                sections,
                period,
                next_due,
                queued: old.is_some_and(|o| o.queued),
                last_start: old.and_then(|o| o.last_start),
                max_gap: old.map_or(0, |o| o.max_gap),
            });
        }
        if self.stt.is_some() {
            self.pid_queue(Pid::PSIP_BASE, Vec::new(), Class::of(EntryKind::Stt));
            let old = self.entries.iter().find(|e| e.kind == EntryKind::Stt);
            entries.push(Entry {
                pid: Pid::PSIP_BASE,
                kind: EntryKind::Stt,
                dormant: false,
                sections: Vec::new(),
                period: self.periods.stt,
                next_due: old.map_or(now, |o| o.next_due),
                queued: old.is_some_and(|o| o.queued),
                last_start: old.and_then(|o| o.last_start),
                max_gap: old.map_or(0, |o| o.max_gap),
            });
        }
        for o in &self.entries {
            if let EntryKind::Table(k) = o.kind
                && retain(k)
                && !entries.iter().any(|n| n.pid == o.pid && n.kind == o.kind)
            {
                entries.push(o.clone());
            }
        }
        self.replace_entries(entries);
        self.at = self.at.max(now);
        self.rebudget();
    }

    /// What the base tables (every table but the guide's EITs and ETTs; a PMT not yet
    /// announced left out) need to keep their periods, bit/s of transport packets: each
    /// its packets once a period.
    pub fn base_demand_bps(&self) -> u64 {
        let ticks: u128 = self
            .entries
            .iter()
            .filter(|e| !e.dormant && Class::of(e.kind) != Class::Guide)
            .map(|e| {
                let packets = match e.kind {
                    EntryKind::Table(_) => e.sections.iter().map(Section::packets).sum(),
                    EntryKind::Stt => 1,
                };
                (packets as u128 * 1504 * u128::from(STC_HZ)).div_ceil(u128::from(e.period.max(1)))
            })
            .sum();
        u64::try_from(ticks).unwrap_or(u64::MAX)
    }

    /// The budget of all tables as the carousel runs it now ([`budget_for`] of
    /// [`Carousel::base_demand_bps`]), bit/s.
    pub fn budget_bps(&self) -> u64 {
        budget_for(self.base_demand_bps())
    }

    /// Sets the budget's rate by what the base tables need now.
    fn rebudget(&mut self) {
        let fill = fill_bps(self.budget_bps());
        if self.budget.rate() != fill {
            self.budget.set_rate(self.at, fill);
        }
    }

    /// Replaces the entries: pending instances refer to entries by index, so they are
    /// re-pointed, and those whose table is gone are dropped (unless already started: those
    /// finish).
    fn replace_entries(&mut self, entries: Vec<Entry>) {
        let remap: Vec<Option<usize>> = self
            .entries
            .iter()
            .map(|o| {
                entries
                    .iter()
                    .position(|n| n.pid == o.pid && n.kind == o.kind)
            })
            .collect();
        for q in &mut self.pids {
            q.pending
                .retain_mut(|p| match remap.get(p.entry).copied().flatten() {
                    Some(n) => {
                        p.entry = n;
                        true
                    }
                    None => {
                        p.entry = usize::MAX;
                        p.started
                    }
                });
        }
        self.entries = entries;
    }

    /// A program joins the carrier (`crate::Mux::add_program`): its Bsys and TBsys, fed by
    /// the PAT. Returns its index (the mux's index of the program: programs are added last).
    pub fn add_program(&mut self) -> usize {
        self.bsys.push(Leaky::new(1536, 80_000, 0));
        self.tbsys.push(Leaky::new(512, 1_000_000, 0));
        let i = self.bsys.len() - 1;
        if let Some(q) = self.pids.iter_mut().find(|q| q.pid == Pid::PAT) {
            q.bsys.push(i);
        }
        i
    }

    /// Puts `table` (a new program's PMT) in the carousel without sending it: it goes once it
    /// is switched to ([`Carousel::switch`]), and on its schedule from then. Its PID feeds
    /// the Bsys of program `program`.
    pub fn add_dormant(&mut self, table: &Table, now: u64, program: usize) {
        let kind = EntryKind::Table(table.kind);
        let q = self.pid_queue(table.pid, vec![program], Class::of(kind));
        if let Some(q) = self.pids.get_mut(q) {
            q.bsys = vec![program];
        }
        let period = self.periods.of(table.kind);
        self.entries
            .retain(|e| !(e.pid == table.pid && e.kind == kind));
        self.entries.push(Entry {
            pid: table.pid,
            kind,
            dormant: true,
            sections: table.sections.clone(),
            period,
            next_due: now,
            queued: false,
            last_start: None,
            max_gap: 0,
        });
        self.rebudget();
    }

    /// A program leaves the carrier (`crate::Mux::remove_program`): its PMT (program number
    /// `number`) is taken out, an instance not yet started with it, and its Bsys and TBsys
    /// (index `program`) go; the PIDs that fed it feed the others by their new indices. The
    /// PID's queue stays, with its continuity counter, for a program that takes it again.
    pub fn remove_program(&mut self, program: usize, number: u16) {
        let entries: Vec<Entry> = self
            .entries
            .iter()
            .filter(|e| !matches!(e.kind, EntryKind::Table(TableKind::Pmt(n)) if n.get() == number))
            .cloned()
            .collect();
        self.replace_entries(entries);
        if program < self.bsys.len() {
            self.bsys.remove(program);
        }
        if program < self.tbsys.len() {
            self.tbsys.remove(program);
        }
        for q in &mut self.pids {
            q.bsys.retain(|&b| b != program);
            for b in q.bsys.iter_mut() {
                if *b > program {
                    *b -= 1;
                }
            }
        }
        self.rebudget();
    }

    /// When no instance waits on any PID: the time the next table falls due. `None` while
    /// one waits (or there is no table).
    fn idle_until(&self) -> Option<u64> {
        if self.pids.iter().any(|q| !q.pending.is_empty()) {
            return None;
        }
        self.entries
            .iter()
            .filter(|e| !e.dormant)
            .map(|e| e.next_due)
            .min()
    }

    /// Lays the schedule out again from `now` (the output starts later than the tables were
    /// set): nothing has been sent, so every table starts within its first period, spread.
    pub fn restart(&mut self, now: u64) {
        for (i, e) in self.entries.iter_mut().enumerate() {
            e.next_due = now + (i as u64 * 7 * MS) % e.period.max(1);
        }
    }

    fn enqueue_due(&mut self, now: u64, wall: Option<&WallClock>) {
        for i in 0..self.entries.len() {
            let e = &mut self.entries[i];
            if e.next_due > now || e.dormant {
                continue;
            }
            let due = e.next_due;
            // Next instance one period after this one was due, never in the past by more than
            // a period (after a stall the schedule resumes instead of bursting).
            e.next_due = (due + e.period).max(now.saturating_sub(e.period / 2));
            if e.queued {
                self.overruns += 1;
                let pid = e.pid;
                if self.pids.iter().any(|q| q.pid == pid && q.held) {
                    self.deferred += 1;
                }
                continue;
            }
            let sections = match e.kind {
                EntryKind::Table(_) => e.sections.clone(),
                EntryKind::Stt => match (self.stt, wall) {
                    (Some(cfg), Some(w)) => {
                        let unix = w.unix_nanos_at(now).div_euclid(1_000_000_000) as i64;
                        let Some(g) = GpsSeconds::from_unix(unix, cfg.leap) else {
                            continue;
                        };
                        match tb_psip::tables::stt(g, cfg.leap.0, cfg.dst.at(unix)) {
                            Ok(s) => vec![s],
                            Err(_) => continue,
                        }
                    }
                    _ => {
                        self.stt_without_clock += 1;
                        continue;
                    }
                },
            };
            e.queued = true;
            let pid = e.pid;
            let Some(q) = self.pids.iter_mut().find(|q| q.pid == pid) else {
                continue;
            };
            let p = Pending {
                due,
                entry: i,
                cursor: Cursor::new(sections),
                started: false,
                switch: false,
                version: None,
            };
            // Keep due order behind a started head.
            let skip = usize::from(q.pending.front().is_some_and(|h| h.started));
            let at = q
                .pending
                .iter()
                .skip(skip)
                .position(|x| x.due > due)
                .map_or(q.pending.len(), |k| k + skip);
            q.pending.insert(at, p);
        }
    }

    /// The packets of the base tables (every class but the guide's) that wait to be sent or
    /// fall due by STC `until`: what EIT-0 leaves in the bucket for them (a table waiting
    /// counts whole, though part of it may have gone).
    fn base_soon(&self, until: u64) -> u64 {
        let mut n: u64 = 0;
        for e in &self.entries {
            if e.dormant || Class::of(e.kind) == Class::Guide || !(e.queued || e.next_due <= until)
            {
                continue;
            }
            let packets = match e.kind {
                EntryKind::Table(_) => e.sections.iter().map(Section::packets).sum::<usize>(),
                EntryKind::Stt => 1,
            };
            n = n.saturating_add(packets as u64);
        }
        n
    }

    /// The table packet for the slot at STC `now`, if one is due and admitted: of the PIDs
    /// whose buffers and the budget admit a packet, the first class, and in it the most overdue.
    pub fn next_packet(&mut self, now: u64, wall: Option<&WallClock>) -> Option<Packet> {
        self.at = self.at.max(now);
        self.enqueue_due(now, wall);
        let any = self.budget.ready(now);
        let full = self.budget.full(now);
        // EIT-0 while it keeps its period: what the base tables leave of the bucket, beyond
        // what they will need before it could fill again (the refill of a whole bucket at the
        // budget's rate). Until 2026-12-09 it spent only from a full bucket, as the rest of the
        // guide does, and waited for all of it to come back before each packet once another
        // table had spent from it: after a boundary of the guide's windows the ETTs and the
        // later EITs fall due together (every 30 s; every 90 s at one phase of EIT-0's), their
        // packets and the base tables' went between EIT-0's, and the last sections of an
        // instance came over 500 ms apart (nixark's carrier 2; a kilobyte RRT does the same).
        // The 500 ms are SCTE 54 §7.8.1.2's and A/65 §7.1's; the period, 450 ms, leaves 50.
        let mut now_room = full;
        let eit0_waits = || {
            self.pids.iter().any(|q| {
                q.pending.front().is_some_and(|h| {
                    !h.switch
                        && self.entries.get(h.entry).is_some_and(|e| {
                            e.kind == EntryKind::Table(TableKind::Eit(0))
                                && now.saturating_sub(h.due) < e.period
                        })
                })
            })
        };
        if !full && any && eit0_waits() {
            let rate = u128::from(self.budget.rate().max(1));
            let refill = u128::from(BURST) * 1504 * u128::from(STC_HZ) / rate;
            let until = now.saturating_add(u64::try_from(refill).unwrap_or(u64::MAX));
            let keep = self.base_soon(until).min(BURST - 1);
            let credit = self.budget.credit(now);
            now_room = credit >= u128::from(keep + 1) * 188 * 8 * u128::from(STC_HZ);
        }
        let mut best: Option<((Class, u64), usize)> = None;
        for (i, q) in self.pids.iter_mut().enumerate() {
            let Some(head) = q.pending.front() else {
                continue;
            };
            let class = if head.switch {
                Class::Switch
            } else if q.class == Class::Guide
                && self.entries.get(head.entry).is_some_and(|e| {
                    e.kind == EntryKind::Table(TableKind::Eit(0))
                        && now.saturating_sub(head.due) < e.period
                })
            {
                Class::GuideNow
            } else {
                q.class
            };
            let key = (class, head.due);
            if best.is_some_and(|(k, _)| k <= key) {
                continue;
            }
            // (the three checks that were here, in their order: `admitted`)
            if !admitted(
                &mut q.tb,
                &mut q.smoothing,
                &q.bsys,
                &mut self.bsys,
                &mut self.tbsys,
                now,
            ) {
                continue;
            }
            // The guide spends only what the base tables have left in a full bucket (EIT-0 while
            // it keeps its period, what they will not need soon); a switch goes whatever the
            // budget holds (one section, once per change of a stream).
            let allowed = match class {
                Class::Switch => true,
                Class::GuideNow => now_room,
                Class::Guide => full,
                _ => any,
            };
            if !allowed {
                q.held = true;
                continue;
            }
            best = Some((key, i));
        }
        let (_, i) = best?;
        let q = &mut self.pids[i];
        let head = q.pending.front_mut()?;
        if !head.started {
            head.started = true;
            if let Some(e) = self.entries.get_mut(head.entry) {
                if let Some(ls) = e.last_start {
                    e.max_gap = e.max_gap.max(now - ls);
                }
                e.last_start = Some(now);
            }
        }
        // (an instance with nothing to send, a table with no section: a carrier's EIT with no
        // channel, once its last program is gone, SPEC §13.4. It goes at once, or it would
        // stay at the head of its PID and hold every table behind it)
        let Some(pkt) = head.cursor.next_packet(q.pid, &mut q.cc) else {
            let entry = head.entry;
            q.pending.pop_front();
            if let Some(e) = self.entries.get_mut(entry) {
                e.queued = false;
            }
            return None;
        };
        self.budget.spend(now);
        q.held = false;
        q.tb.add(now, 188);
        if let Some(sb) = &mut q.smoothing {
            sb.add(now, 188);
        }
        for &b in &q.bsys {
            if let Some(l) = self.bsys.get_mut(b) {
                l.add(now, 184);
            }
            if let Some(l) = self.tbsys.get_mut(b) {
                l.add(now, 188);
            }
        }
        if head.cursor.done() {
            let entry = head.entry;
            if head.switch {
                // Valid when its last byte has left TBsys and then Bsys (H.222.0 §2.4.4,
                // p.46): at most the time each takes to empty from here, one after the other.
                // The bytes count from this slot's start; the caller adds the slot.
                let wait = q
                    .bsys
                    .iter()
                    .map(|&b| {
                        let tb = self.tbsys.get(b).map_or(0, Leaky::drain_ticks);
                        let bs = self.bsys.get(b).map_or(0, Leaky::drain_ticks);
                        tb.saturating_add(bs)
                    })
                    .max()
                    .unwrap_or(0);
                let pid = q.pid;
                if let Some(s) = self.switching.iter_mut().find(|s| s.0 == pid) {
                    s.1 = Some(now.saturating_add(wait));
                }
            }
            q.pending.pop_front();
            if let Some(e) = self.entries.get_mut(entry) {
                e.queued = false;
            }
        }
        Some(pkt)
    }

    /// Makes `table` (a program's PMT, already in the set) the content of its entry and sends
    /// it at once: ahead of every other table, behind only a section of its PID already in
    /// flight, and outside the budget. An instance of the old content not yet started is
    /// dropped. The next regular instance is one period from `now`. False when the carousel
    /// has no such table (no table set yet): nothing is sent.
    pub fn switch(&mut self, table: &Table, now: u64) -> bool {
        let kind = EntryKind::Table(table.kind);
        let Some(i) = self
            .entries
            .iter()
            .position(|e| e.pid == table.pid && e.kind == kind)
        else {
            return false;
        };
        let Some(q) = self.pids.iter_mut().find(|q| q.pid == table.pid) else {
            return false;
        };
        let e = &mut self.entries[i];
        e.sections = table.sections.clone();
        e.next_due = now + e.period;
        e.queued = true;
        e.dormant = false;
        q.pending.retain(|p| p.started || p.entry != i);
        let at = usize::from(q.pending.front().is_some_and(|h| h.started));
        q.pending.insert(
            at,
            Pending {
                due: now,
                entry: i,
                cursor: Cursor::new(table.sections.clone()),
                started: false,
                switch: true,
                version: Some(table.version.get()),
            },
        );
        self.switching.retain(|s| s.0 != table.pid);
        self.switching.push((table.pid, None));
        self.at = self.at.max(now);
        self.rebudget();
        true
    }

    /// Makes `table` (already in the set) the content of its entry and sends it at once, ahead
    /// of every other table of its PID not yet started (a PMT switch's companions, the MGT and
    /// CVCT that describe the program's new streams, [`crate::Mux::pmt_at_with`]). The next
    /// regular instance is one period from `now`. An instance of another version sent at once
    /// and not yet started stays ahead of it. False when the carousel has no such table.
    pub fn send_now(&mut self, table: &Table, now: u64) -> bool {
        let kind = EntryKind::Table(table.kind);
        let Some(i) = self
            .entries
            .iter()
            .position(|e| e.pid == table.pid && e.kind == kind)
        else {
            return false;
        };
        let Some(q) = self.pids.iter_mut().find(|q| q.pid == table.pid) else {
            return false;
        };
        let e = &mut self.entries[i];
        e.sections = table.sections.clone();
        e.next_due = now + e.period;
        e.queued = true;
        q.pending.retain(|p| {
            p.started || p.entry != i || p.version.is_some_and(|v| v != table.version.get())
        });
        let at = q
            .pending
            .iter()
            .take_while(|p| p.started || p.switch)
            .count();
        q.pending.insert(
            at,
            Pending {
                due: now,
                entry: i,
                cursor: Cursor::new(table.sections.clone()),
                started: false,
                switch: true,
                version: Some(table.version.get()),
            },
        );
        self.at = self.at.max(now);
        self.rebudget();
        true
    }

    /// When the switch on `pid` is valid: the STC of the start of the slot of its last packet
    /// plus the time its bytes take to leave TBsys and Bsys. `None` while it is being sent, or
    /// when there is none.
    pub fn switch_valid_at(&self, pid: Pid) -> Option<u64> {
        self.switching.iter().find(|s| s.0 == pid).and_then(|s| s.1)
    }

    /// Forgets the switch on `pid` (its access unit has gone).
    pub fn switch_end(&mut self, pid: Pid) {
        self.switching.retain(|s| s.0 != pid);
    }

    /// Makes `table` the content of its entry from its next instance on, as a table set would
    /// (a set's PMT that waited for a switch). False when the carousel has no such table.
    pub fn replace(&mut self, table: &Table) -> bool {
        let kind = EntryKind::Table(table.kind);
        match self
            .entries
            .iter_mut()
            .find(|e| e.pid == table.pid && e.kind == kind)
        {
            Some(e) => {
                e.sections = table.sections.clone();
                self.rebudget();
                true
            }
            None => false,
        }
    }

    /// Per-table statistics.
    pub fn stats(&self) -> Vec<TableStat> {
        self.entries
            .iter()
            .map(|e| TableStat {
                pid: e.pid,
                period: e.period,
                max_gap: e.max_gap,
            })
            .collect()
    }
}
