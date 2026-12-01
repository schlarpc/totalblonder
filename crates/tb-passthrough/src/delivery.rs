//! The multiplexer's delivery model, the rate a held group needs, and rate claims.
//!
//! The multiplexer (tb-mux, SPEC §6.3) lets a video access unit start at `DTS − D` (and not
//! before the stream's `not_before`, at a switch), never earlier, and sends it through a token
//! bucket at the program's transport rate. When an access unit reaches the head of its queue,
//! the multiplexer gives it up as late if `⌈(bytes + 19) / 176⌉ + 1` packets (every packet
//! with a PCR's adaptation field, and one more) cannot be sent by its DTS; then it sends the
//! packets the unit has, 184 bytes of payload each but for an adaptation field in a key
//! frame's first packet and one in a packet every PCR interval. This module does the same:
//!
//! ```text
//! start(n) = max(end(n − 1), DTS(n) − D)
//! late     if start(n) + ticks for ⌈(bytes(n) + 19) / 176⌉ + 1 packets at the rate > DTS(n)
//! end(n)   = start(n) + ticks for ⌈(bytes(n) + 19 + 8) / 184⌉ packets at the rate less the PCRs'
//! ```
//!
//! and runs it over a held group to find the rate it needs. So an access unit the model
//! delivers in time is one the multiplexer does not give up: the model makes the
//! multiplexer's own test at the same moment. (Until 2026-11-30 the model also ended each unit
//! after the test's count of packets; the 4.5 % it adds then grew from unit to unit, and a
//! DVD stream coded to its own 6 Mbit/s at its buffer's limit needed 6.5 to 7.6 Mbit/s.) The
//! formulas are copied from tb-mux (`Mux` and `ts_rate_for`), which this crate does not depend
//! on; a test there and here pins the same numbers.
//!
//! **The rate of each group** ([`paced_rate`]). A stream coded for a buffer model fills the
//! decoder's buffer ahead in its light stretches for its heavy ones (an IDR picture). A group
//! delivered at the least rate that gets it in time ends as late as it can, and the next one
//! starts from there with less in the buffer: over a few groups the rate needed climbs far
//! above what the stream needs at any constant rate (measured: a 480i H.264 stream that a
//! constant 3.73 Mbit/s delivers with D = 1 s needed 13.5 Mbit/s group by group). So each
//! group gets the least rate that keeps its delivery within a frame period of a reference: the
//! whole run delivered as early as possible at the ceiling. The delivery then never falls more
//! than that behind the ceiling's, and a stream the ceiling carries passes, while a light
//! group still claims little.
//!
//! Why delivery at a rate `r ≤ B ÷ D` never overflows the decoder's buffer `B`: an access unit
//! in the buffer at time `t` has its DTS after `t`, so it started after `t − D`; everything in
//! the buffer was delivered within the last `D`, at most `r · D ≤ B` bits.

use std::collections::VecDeque;

use tb_timeline::Ticks27;

use crate::config::HZ;

/// Bits in a transport packet.
pub const PACKET_BITS: u64 = 1504;

/// How long before the largest DTS already sent on its PID a video PES is to begin, 27 MHz
/// ticks: tb-mux's `VIDEO_DRY_MARGIN` (66.7 ms; SPEC §6.6, §10.5; the server's tests pin the
/// same number). The plant's modulator drops the carrier when a PES begins after that DTS
/// (by a slack of about 0 for a stream at its cap). The multiplexer keeps the margin with
/// repeats when nothing may start; a PES that follows the one before back to back is late
/// only if that one ended late, so the gate plans every access unit of a passed stream to
/// begin by then where its ceiling allows ([`crate::VideoGate`]).
pub const DRY_MARGIN: i64 = 2 * 900_900;

/// Transport packets for an access unit of `bytes` (PES header of 19 bytes, 184 bytes of
/// payload per packet), as the multiplexer counts them.
pub fn packets(bytes: usize) -> u64 {
    (bytes as u64).saturating_add(19).div_ceil(184)
}

/// Transport packets the multiplexer sends for an access unit of `bytes` (tb-mux
/// `Mux::video`): a PES header of 19 bytes, an adaptation field of 8 bytes in the first packet
/// of a key frame (random_access_indicator with a PCR), 184 bytes of payload per packet. The
/// PCR packets of the PCR interval are a loss of rate instead ([`pcr_loss`]).
pub fn packets_sent(bytes: usize) -> u64 {
    (bytes as u64).saturating_add(19 + 8).div_ceil(184)
}

/// The transport rate, bit/s, that the PCR packets of a video PID (the PCR PID) take from
/// its payload at one PCR every `pcr_ms`: 8 bytes of adaptation field, of a packet's 184.
pub fn pcr_loss(pcr_ms: u64) -> u64 {
    (8 * PACKET_BITS * 1000).div_ceil(184 * pcr_ms.max(1))
}

/// Transport packets the multiplexer's lateness test counts for an access unit of `bytes`
/// (tb-mux `Mux::video`): as if every packet carried a PCR (8 bytes of adaptation field, 176
/// bytes of payload), and one more.
pub fn packets_bound(bytes: usize) -> u64 {
    (bytes as u64)
        .saturating_add(19)
        .div_ceil(176)
        .saturating_add(1)
}

/// Ticks to send `packets` at `bps`, rounded up (tb-mux `SlotClock::ticks_for`).
pub fn ticks_for(packets: u64, bps: u64) -> i64 {
    if bps == 0 {
        return i64::MAX;
    }
    let t = (u128::from(packets) * u128::from(PACKET_BITS) * HZ as u128).div_ceil(u128::from(bps));
    i64::try_from(t).unwrap_or(i64::MAX)
}

/// The transport rate the multiplexer is given for an elementary rate (tb-mux
/// `ts_rate_for`): payload at 188/184, a PES header and up to a packet of stuffing per access
/// unit, and a PCR adaptation field every `pcr_ms`.
pub fn ts_rate_for(es_bps: u64, au_num: u64, au_den: u64, pcr_ms: u64) -> u64 {
    let payload = (u128::from(es_bps) * 188).div_ceil(184);
    let per_au = u128::from(au_num) * (19 + 184) * 8 * 188 / 184;
    let per_au = per_au.div_ceil(u128::from(au_den.max(1)));
    let pcr = (8u128 * 8 * 1000).div_ceil(u128::from(pcr_ms.max(1)));
    u64::try_from(payload + per_au + pcr).unwrap_or(u64::MAX)
}

/// The least elementary rate whose transport rate ([`ts_rate_for`]) is at least `ts_bps`.
pub fn es_rate_for(ts_bps: u64, au_num: u64, au_den: u64, pcr_ms: u64) -> u64 {
    let (mut lo, mut hi) = (0u64, ts_bps);
    if ts_rate_for(0, au_num, au_den, pcr_ms) >= ts_bps {
        return 0;
    }
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        if ts_rate_for(mid, au_num, au_den, pcr_ms) >= ts_bps {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    hi
}

/// One access unit as the delivery model sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unit {
    /// Its size, bytes (an end of sequence after it included).
    pub bytes: usize,
    /// Its decoding time, 27 MHz ticks on the program's timeline.
    pub dts: i64,
}

/// The model's account of a delivery: where it ended, and by when the multiplexer's test
/// counted on the last unit being sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Delivered {
    /// The end of the last unit's packets (where the next unit may start).
    pub(crate) end: i64,
    /// The last unit's start plus the test's count of packets: the latest it may end in the
    /// multiplexer without being given up (a claim must last until then).
    pub(crate) by: i64,
}

/// Runs the model at `rate` from `carry` (the end of the previous access unit), with a PCR
/// every `pcr_ms`. Returns the delivery, or the index of the first unit the multiplexer's test
/// would give up and by how much it would be late.
pub(crate) fn run_full(
    carry: Option<i64>,
    units: &[Unit],
    d: i64,
    rate: u64,
    pcr_ms: u64,
) -> Result<Delivered, (usize, i64)> {
    walk(carry, units, (d, pcr_ms), rate, |_, _| {})
}

/// [`run_full`], telling `start` where each unit begins.
fn walk(
    carry: Option<i64>,
    units: &[Unit],
    (d, pcr_ms): (i64, u64),
    rate: u64,
    mut start: impl FnMut(usize, i64),
) -> Result<Delivered, (usize, i64)> {
    let payload = rate.saturating_sub(pcr_loss(pcr_ms)).max(1);
    let mut end = carry.unwrap_or(i64::MIN);
    let mut by = end;
    for (i, u) in units.iter().enumerate() {
        let from = end.max(u.dts.saturating_sub(d));
        start(i, from);
        by = from.saturating_add(ticks_for(packets_bound(u.bytes), rate));
        if by > u.dts {
            return Err((i, by - u.dts));
        }
        end = from.saturating_add(ticks_for(packets_sent(u.bytes), payload));
    }
    Ok(Delivered { end, by })
}

/// Where each unit's delivery begins at `rate` from `carry` (`None`: a unit is late).
pub(crate) fn starts(
    carry: Option<i64>,
    units: &[Unit],
    d: i64,
    rate: u64,
    pcr_ms: u64,
) -> Option<Vec<i64>> {
    let mut out = Vec::with_capacity(units.len());
    walk(carry, units, (d, pcr_ms), rate, |_, s| out.push(s)).ok()?;
    Some(out)
}

/// The latest each unit is to begin, `due` (`None`: no bound), made possible: no earlier than
/// where it begins when delivered from `carry` at `limit`, the most the multiplexer can do.
fn feasible(
    due: &[Option<i64>],
    carry: Option<i64>,
    units: &[Unit],
    (d, pcr_ms): (i64, u64),
    limit: u64,
) -> Vec<i64> {
    let at_limit = starts(carry, units, d, limit, pcr_ms);
    (0..units.len())
        .map(|k| match (due.get(k).copied().flatten(), &at_limit) {
            (Some(x), Some(c)) => x.max(c.get(k).copied().unwrap_or(x)),
            (Some(x), None) => x,
            (None, _) => i64::MAX,
        })
        .collect()
}

/// Whether the delivery at `rate` from `carry` is in time, begins no unit after its `due`,
/// and ends by `allowed`.
fn meets(
    carry: Option<i64>,
    units: &[Unit],
    link: (i64, u64),
    rate: u64,
    due: &[i64],
    allowed: i64,
) -> bool {
    let mut early = true;
    let r = walk(carry, units, link, rate, |k, s| {
        early &= due.get(k).is_none_or(|&x| s <= x);
    });
    early && r.is_ok_and(|x| x.end <= allowed)
}

/// [`run_full`]'s end of delivery.
pub(crate) fn run(
    carry: Option<i64>,
    units: &[Unit],
    d: i64,
    rate: u64,
    pcr_ms: u64,
) -> Result<i64, (usize, i64)> {
    run_full(carry, units, d, rate, pcr_ms).map(|x| x.end)
}

/// The least transport rate (bit/s, at most `limit`) at which no unit is late, with the end
/// of the last unit; `Err` with the least rate up to 4 Gbit/s, or `None` beyond.
pub(crate) fn least_rate(
    carry: Option<i64>,
    units: &[Unit],
    d: i64,
    limit: u64,
    pcr_ms: u64,
) -> Result<(u64, i64), Option<u64>> {
    const CEILING: u64 = 4_000_000_000;
    let search = |hi: u64| -> Option<u64> {
        run(carry, units, d, hi, pcr_ms).ok()?;
        let (mut lo, mut hi) = (0u64, hi);
        while lo + 1 < hi {
            let mid = lo + (hi - lo) / 2;
            if run(carry, units, d, mid, pcr_ms).is_ok() {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        Some(hi)
    };
    match search(limit.max(1)) {
        Some(r) => {
            let end = run(carry, units, d, r, pcr_ms).unwrap_or(i64::MAX);
            Ok((r, end))
        }
        None => Err(search(CEILING)),
    }
}

/// The parameters of a passed-through video stream that the multiplexer applies at its first
/// access unit (tb-mux `VideoReconfig`), and the rate it starts at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MuxParams {
    /// The buffer delay D: an access unit may enter the decoder's buffer from `DTS − D`.
    pub buffer_delay: Ticks27,
    /// The transport buffer's drain rate Rx, bit/s.
    pub rx_bps: u64,
    /// The delivery rate the first group needs at transport level, bit/s.
    pub ts_bps: u64,
    /// The same as an elementary rate (what the statmux divides), bit/s.
    pub es_bps: u64,
    /// No byte of the stream is delivered before this (tb-mux `VideoReconfig::not_before`):
    /// the latest start at which its first group still fits the ceiling
    /// ([`latest_start`]). The stream before it ends with a DTS at or before this time.
    pub not_before: Ticks27,
    /// MPEG-2: what the stream's sequence header says of its buffers, from which the mux
    /// models MBn and EBn (H.222.0 §2.4.2.3: MBS and Rbx from the profile and level, EBn
    /// the vbv_buffer_size). `None` for H.264 (the program's level model).
    pub mpeg2: Option<Mpeg2Buffers>,
}

/// An MPEG-2 stream's buffers as its sequence header gives them ([`MuxParams::mpeg2`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mpeg2Buffers {
    /// profile_and_level_indication (H.262 §6.3.5, Table 8-1).
    pub profile_and_level: u8,
    /// vbv_buffer_size × 16,384, bits.
    pub vbv_bits: u64,
    /// bit_rate, bit/s.
    pub bit_rate: u64,
}

/// The rate for a group (`units`) delivered from `carry` (the model's end of the group before):
/// the least, at most `limit`, at which every access unit is in time and the group ends no
/// more than `slack` after it would at `limit` from `reference` (the same end for a delivery
/// as early as possible at `limit` since the run began; `None` for a run's first group:
/// from its first access unit's `DTS − D`), or after the next group may start anyway
/// ([`next_free`]). Returns the rate, the group's end at it, and the
/// reference's new end. `Err`: not in time even at `limit` from `carry` (or the
/// reference itself is late), with the rate that would be needed from `carry` (up to 4
/// Gbit/s).
///
/// `due` (per unit, or empty) is the latest each unit is to begin ([`VideoGate`]'s goals:
/// the stream's own schedule, the modulator's margin, and the delivery without them): the
/// rate is also the least at which every unit begins by its due, where `limit` makes that
/// possible from `carry` (else by when `limit` begins it). A due never makes the group fail.
///
/// [`VideoGate`]: crate::VideoGate
pub(crate) fn paced_rate(
    carry: Option<i64>,
    reference: Option<i64>,
    units: &[Unit],
    (d, pcr_ms): (i64, u64),
    limit: u64,
    slack: i64,
    due: &[Option<i64>],
) -> Result<(u64, i64, i64), Option<u64>> {
    let need = || least_rate(carry, units, d, limit, pcr_ms).err().flatten();
    let Ok(ref_end) = run(reference, units, d, limit, pcr_ms) else {
        return Err(need());
    };
    let allowed = ref_end.max(next_free(units, d)).saturating_add(slack);
    let due = feasible(due, carry, units, (d, pcr_ms), limit);
    let ok = |r: u64| meets(carry, units, (d, pcr_ms), r, &due, allowed);
    if !ok(limit) {
        return Err(need());
    }
    let (mut lo, mut hi) = (0u64, limit);
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        if ok(mid) {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    let end = run(carry, units, d, hi, pcr_ms).unwrap_or(ref_end);
    Ok((hi, end, ref_end))
}

/// A run's delivery as the gate plans it, group by group ([`Planner::plan`]): where the
/// planned delivery ended, where the delivery planned before 2026-12-01 ended (no access unit
/// is planned to begin after it does there), the run delivered as early as possible at the
/// ceiling (the reference of `paced_rate`), and the largest DTS on the PID so far.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Planner {
    carry: Option<i64>,
    today: Option<i64>,
    reference: Option<i64>,
    last_dts: Option<i64>,
}

/// One group's planned delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Planned {
    /// Its transport rate, bit/s.
    pub ts: u64,
    /// Where it ends (the next group's carry).
    pub end: i64,
    /// Until when its claim lasts: the multiplexer's test of its last unit, or its end.
    pub until: i64,
    /// Where each unit begins.
    pub starts: Vec<i64>,
    /// Where each unit begins in the delivery planned before 2026-12-01 (`None`: that
    /// delivery could not carry the group).
    pub today: Option<Vec<i64>>,
    /// That delivery's rate for the group, bit/s.
    pub today_ts: Option<u64>,
    /// The planner after the group.
    next: Planner,
}

impl Planner {
    /// The group `units` planned on from here: its rate is `paced_rate`'s with no slack (the
    /// group ends no later than the run at the ceiling does, where the delivery planned before
    /// 2026-12-01 kept within a frame period of it: a frame period's lag at a group's end left
    /// the heavy pictures of later groups less margin than the ceiling allows, 49.6 ms where it
    /// allows 83 in the synthetic replay of `tests/delivery.rs`), and each unit due by the
    /// earliest of
    ///
    /// - `own[k]`, its own schedule (the gate's; `None`: none, or an empty slice);
    /// - [`DRY_MARGIN`] before the largest DTS before it on the PID;
    /// - where it begins in the delivery planned before 2026-12-01 (the same rate rule, no
    ///   dues: it is carried alongside);
    ///
    /// each where `limit` allows it from here (a due never fails a group). Since a due is
    /// never later than today's start, no unit begins later than it did before; since every
    /// start is at or after `DTS − D` at no more than `limit`, the buffer argument of the module
    /// documentation holds. `Err` as `paced_rate`'s.
    pub fn plan(
        &self,
        units: &[Unit],
        own: &[Option<i64>],
        link: (i64, u64),
        limit: u64,
        slack: i64,
    ) -> Result<Planned, Option<u64>> {
        let (d, pcr_ms) = link;
        let today = paced_rate(self.today, self.reference, units, link, limit, slack, &[]).ok();
        let today_starts = today.and_then(|(ts, _, _)| starts(self.today, units, d, ts, pcr_ms));
        let due = self.due(units, own, today_starts.as_deref());
        let (ts, end, reference) =
            paced_rate(self.carry, self.reference, units, link, limit, 0, &due).or_else(|_| {
                paced_rate(self.carry, self.reference, units, link, limit, slack, &due)
            })?;
        let x = run_full(self.carry, units, d, ts, pcr_ms).map_err(|_| None)?;
        let starts = starts(self.carry, units, d, ts, pcr_ms).ok_or(None)?;
        Ok(Planned {
            ts,
            end,
            until: x.by.max(x.end),
            starts,
            today: today_starts,
            today_ts: today.map(|t| t.0),
            next: Planner {
                carry: Some(end),
                today: Some(today.map_or(end, |t| t.1)),
                reference: Some(reference),
                last_dts: self.last_dts(units),
            },
        })
    }

    /// The first group of a stream that takes over the PID (a switch into passthrough): the
    /// latest start `latest_start` gives, with the dues of [`Planner::plan`] (the DTS before
    /// it on the PID is the other stream's, which the multiplexer's repeats keep the margin
    /// for), and its delivery from there. Returns the start and the plan; `None` if the group
    /// does not fit `limit`.
    pub fn enter(
        units: &[Unit],
        own: &[Option<i64>],
        link: (i64, u64),
        limit: u64,
        slack: i64,
    ) -> Option<(i64, Planned)> {
        let (d, pcr_ms) = link;
        let today_at = latest_start(units, link, limit, slack, &[])?;
        let today = paced_rate(Some(today_at), None, units, link, limit, slack, &[]).ok();
        let today_starts =
            today.and_then(|(ts, _, _)| starts(Some(today_at), units, d, ts, pcr_ms));
        let first = Planner::default();
        let due = first.due(units, own, today_starts.as_deref());
        let at = latest_start(units, link, limit, 0, &due)
            .or_else(|| latest_start(units, link, limit, slack, &due))?;
        let (ts, end, reference) = paced_rate(Some(at), None, units, link, limit, 0, &due)
            .or_else(|_| paced_rate(Some(at), None, units, link, limit, slack, &due))
            .ok()?;
        let x = run_full(Some(at), units, d, ts, pcr_ms).ok()?;
        let planned = Planned {
            ts,
            end,
            until: x.by.max(x.end),
            starts: starts(Some(at), units, d, ts, pcr_ms)?,
            today: today_starts,
            today_ts: today.map(|t| t.0),
            next: Planner {
                carry: Some(end),
                today: Some(today.map_or(end, |t| t.1)),
                reference: Some(reference),
                last_dts: first.last_dts(units),
            },
        };
        Some((at, planned))
    }

    /// Takes the group planned as the run's last.
    pub fn commit(&mut self, p: &Planned) {
        *self = p.next;
    }

    fn last_dts(&self, units: &[Unit]) -> Option<i64> {
        units.iter().map(|u| u.dts).max().max(self.last_dts)
    }

    /// Each unit's due ([`Planner::plan`]), before `limit` is taken into account.
    fn due(&self, units: &[Unit], own: &[Option<i64>], today: Option<&[i64]>) -> Vec<Option<i64>> {
        let mut last = self.last_dts;
        units
            .iter()
            .enumerate()
            .map(|(k, u)| {
                let edge = last.map(|t| t - DRY_MARGIN);
                last = Some(last.map_or(u.dts, |t| t.max(u.dts)));
                [
                    own.get(k).copied().flatten(),
                    edge,
                    today.and_then(|t| t.get(k).copied()),
                ]
                .into_iter()
                .flatten()
                .min()
            })
            .collect()
    }
}

/// A time before which the next group's first access unit cannot start anyway: the last one's
/// `DTS − D` (the next one's DTS is later). A group that ends by then leaves the next one as
/// much as any delivery would.
fn next_free(units: &[Unit], d: i64) -> i64 {
    units.last().map_or(i64::MIN, |u| u.dts.saturating_sub(d))
}

/// The latest time the delivery of a stream's first group (`units`, buffer delay `d`) may
/// begin at a switch: every access unit still in time at `limit`, and the group's end no more
/// than `slack` after its end when delivered as early as possible (from the first access
/// unit's `DTS − D`) at `limit`, or after the next group may start anyway ([`next_free`]). A start later than that would leave the stream less in the
/// decoder's buffer than its coding counted on for the groups after this one, and they would
/// need more rate. `None` if the group does not fit `limit` even from `DTS − D`. A later start
/// never ends earlier, so the search is a bisection. `due` as in [`paced_rate`]: no unit
/// begins after it where a start at `DTS − D` makes that possible.
pub(crate) fn latest_start(
    units: &[Unit],
    (d, pcr_ms): (i64, u64),
    limit: u64,
    slack: i64,
    due: &[Option<i64>],
) -> Option<i64> {
    let first = units.first()?.dts;
    let asap = run(None, units, d, limit, pcr_ms).ok()?;
    let allowed = asap.max(next_free(units, d)).saturating_add(slack);
    let due = feasible(due, None, units, (d, pcr_ms), limit);
    let ok = |c: i64| meets(Some(c), units, (d, pcr_ms), limit, &due, allowed);
    let mut lo = first.saturating_sub(d);
    if !ok(lo) {
        return None;
    }
    // (from the first DTS itself nothing fits: an access unit takes time)
    let mut hi = first;
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        if ok(mid) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    Some(lo)
}

/// A program's delivery needs at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateClaim {
    /// Elementary rate, bit/s (what the statmux divides; at most the ceiling).
    pub es_bps: u64,
    /// Transport rate, bit/s (what the multiplexer's token bucket must run at).
    pub ts_bps: u64,
}

/// A rate that must be available from `from` to `until`: from the claim notice before the
/// first access unit of a group may enter the multiplexer to the end of the last one's
/// delivery in the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClaimInterval {
    /// When the claim rises.
    pub from: Ticks27,
    /// When it may fall.
    pub until: Ticks27,
    /// The rate.
    pub rate: RateClaim,
}

/// The claims of the released groups.
#[derive(Debug, Clone, Default)]
pub(crate) struct ClaimBook {
    intervals: VecDeque<ClaimInterval>,
}

/// More claims than this are merged (the oldest are dropped only after they ended).
const MAX_INTERVALS: usize = 4096;

impl ClaimBook {
    pub(crate) fn add(&mut self, c: ClaimInterval) {
        if self.intervals.len() >= MAX_INTERVALS
            && let Some(last) = self.intervals.back_mut()
        {
            // merge into the last one: never less than either
            last.until = Ticks27(last.until.0.max(c.until.0));
            last.from = Ticks27(last.from.0.min(c.from.0));
            last.rate.es_bps = last.rate.es_bps.max(c.rate.es_bps);
            last.rate.ts_bps = last.rate.ts_bps.max(c.rate.ts_bps);
            return;
        }
        self.intervals.push_back(c);
    }

    /// The claim at `t`: the largest of the intervals that hold it.
    pub(crate) fn at(&self, t: Ticks27) -> Option<RateClaim> {
        let mut best: Option<RateClaim> = None;
        for c in &self.intervals {
            if c.from.0 <= t.0 && t.0 < c.until.0 {
                best = Some(match best {
                    None => c.rate,
                    Some(b) => RateClaim {
                        es_bps: b.es_bps.max(c.rate.es_bps),
                        ts_bps: b.ts_bps.max(c.rate.ts_bps),
                    },
                });
            }
        }
        best
    }

    /// Drops the intervals over before `t`.
    pub(crate) fn prune(&mut self, t: Ticks27) {
        self.intervals.retain(|c| c.until.0 > t.0);
    }

    pub(crate) fn list(&self) -> Vec<ClaimInterval> {
        self.intervals.iter().copied().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_numbers_as_the_mux() {
        // tb-mux: ticks_for(1, 38_800_000) is one slot of 1504 bits
        assert_eq!(ticks_for(1, 38_800_000), 1047);
        assert_eq!(packets(165), 1);
        assert_eq!(packets(166), 2);
        assert_eq!(packets_bound(157), 2);
        assert_eq!(packets_bound(158), 3);
        let ts = ts_rate_for(8_000_000, 30000, 1001, 30);
        assert!(ts > 8_000_000 * 188 / 184);
        let es = es_rate_for(ts, 30000, 1001, 30);
        assert_eq!(es, 8_000_000);
    }

    /// The test's count of packets decides lateness at each unit's start; the unit then takes
    /// the packets it has. A stream that uses 98 % of the rate for 20 s passes; with every
    /// unit ending after the test's count (the model before 2026-11-30) it fell behind by 4 %
    /// a picture and was late after about 9 s.
    #[test]
    fn the_test_decides_and_the_packets_sent_take_the_time() {
        let p = 900_900; // 29.97 Hz
        let d = HZ * 3 / 10;
        let units: Vec<Unit> = (0..600)
            .map(|k| Unit {
                bytes: 20_000,
                dts: 10 * HZ + k * p,
            })
            .collect();
        // 109 packets a unit (20,027 bytes over 184) and the PCRs: 4.915 Mbit/s
        assert_eq!(packets_sent(20_000), 109);
        let rate = 5_000_000;
        let x = run_full(None, &units, d, rate, 30).unwrap();
        assert!(x.end <= x.by && x.by <= units[599].dts);
        // the old account: 115 packets a unit at the same rate falls behind
        let mut end = i64::MIN;
        let late = units.iter().position(|u| {
            end = end.max(u.dts - d) + ticks_for(packets_bound(u.bytes), rate);
            end > u.dts
        });
        assert!(late.is_some_and(|k| (200..300).contains(&k)), "{late:?}");
        // one unit: ends after its packets at the rate less the PCRs', the test at the bound
        let one = [Unit {
            bytes: 20_000,
            dts: 10 * HZ,
        }];
        let x = run_full(None, &one, d, rate, 30).unwrap();
        assert_eq!(x.end, 10 * HZ - d + ticks_for(109, rate - pcr_loss(30)));
        assert_eq!(x.by, 10 * HZ - d + ticks_for(115, rate));
        // a unit whose bound does not fit is late even if its packets would
        let tight = rate * (d as u64) / HZ as u64 / 8 * 184 / 188 - 1_000;
        let big = [Unit {
            bytes: tight as usize,
            dts: 10 * HZ,
        }];
        assert!(ticks_for(packets_sent(big[0].bytes), rate - pcr_loss(30)) <= d);
        assert!(run(None, &big, d, rate, 30).is_err());
    }

    #[test]
    fn least_rate_is_least() {
        let p = 900_900; // 29.97 Hz
        let units: Vec<Unit> = (0..15)
            .map(|k| Unit {
                bytes: if k == 0 { 100_000 } else { 10_000 },
                dts: 10 * HZ + k * p,
            })
            .collect();
        let d = HZ / 2;
        let (r, end) = least_rate(None, &units, d, 100_000_000, 30).unwrap();
        assert!(run(None, &units, d, r, 30).is_ok());
        assert!(run(None, &units, d, r - 1, 30).is_err());
        assert!(end <= units[14].dts);
        // under the limit: the rate it would need
        let need = least_rate(None, &units, d, r - 1, 30).unwrap_err();
        assert_eq!(need, Some(r));
    }

    /// The latest start is the last tick from which the group still fits the limit; at the
    /// limit itself the first unit's own size decides it.
    #[test]
    fn latest_start_is_latest() {
        let p = 900_900;
        let d = HZ / 2;
        let limit = 8_000_000;
        // an IDR picture and light ones: it may start late, the light ones still end early
        let units: Vec<Unit> = (0..15)
            .map(|k| Unit {
                bytes: if k == 0 { 40_000 } else { 2_000 },
                dts: 10 * HZ + k * p,
            })
            .collect();
        let asap = run(None, &units, d, limit, 30).unwrap();
        let c = latest_start(&units, (d, 30), limit, p, &[]).unwrap();
        let end = run(Some(c), &units, d, limit, 30).unwrap();
        assert!(end <= asap + p);
        assert!(run(Some(c + 1), &units, d, limit, 30).is_ok_and(|e| e > asap + p));
        // the first unit alone needs its packets' time at the limit
        assert!(units[0].dts - c >= ticks_for(packets_bound(40_000), limit));
        assert!(units[0].dts - c < d / 2);
        // heavy pictures throughout: a later start would end later, so it starts at DTS − D
        let busy: Vec<Unit> = (0..15)
            .map(|k| Unit {
                bytes: if k == 0 { 40_000 } else { 30_000 },
                dts: 10 * HZ + k * p,
            })
            .collect();
        let c = latest_start(&busy, (d, 30), limit, p, &[]).unwrap();
        assert!(busy[0].dts - c > d - 2 * p, "{}", busy[0].dts - c);
        // a group too big for the limit from DTS − D does not fit at all
        assert!(latest_start(&units, (d, 30), 100_000, p, &[]).is_none());
    }

    /// A light group then a heavy one that the ceiling carries only with the light one
    /// delivered early: least rates group by group fail the heavy one, paced rates do not,
    /// and the light group still claims less than the ceiling.
    #[test]
    fn paced_rates_keep_up_with_the_ceiling() {
        let p = 900_900;
        let d = HZ;
        let limit = 4_000_000;
        // a light group, then one that opens with 400 kB (0.8 s at the limit)
        let light: Vec<Unit> = (0..15)
            .map(|k| Unit {
                bytes: 1_000,
                dts: 10 * HZ + k * p,
            })
            .collect();
        let heavy: Vec<Unit> = (15..30)
            .map(|k| Unit {
                bytes: if k == 15 { 400_000 } else { 1_000 },
                dts: 10 * HZ + k * p,
            })
            .collect();
        // least rate group by group: the light group ends as late as it can, the heavy one
        // then needs more than the limit
        let (_, end) = least_rate(None, &light, d, limit, 30).unwrap();
        assert!(least_rate(Some(end), &heavy, d, limit, 30).is_err());
        // paced: the heavy group fits
        let (r1, c1, ref1) = paced_rate(None, None, &light, (d, 30), limit, p, &[]).unwrap();
        assert!(r1 < limit / 2, "{r1}");
        assert!(c1 <= ref1 + p);
        let (r2, c2, ref2) =
            paced_rate(Some(c1), Some(ref1), &heavy, (d, 30), limit, p, &[]).unwrap();
        assert!(r2 <= limit && c2 <= ref2 + p);
        assert!(run(Some(c1), &heavy, d, r2, 30).is_ok());
        // and a group the limit cannot carry from the reference is refused with its need
        let huge: Vec<Unit> = vec![Unit {
            bytes: 900_000,
            dts: 10 * HZ + 30 * p,
        }];
        assert!(matches!(
            paced_rate(Some(c2), Some(ref2), &huge, (d, 30), limit, p, &[]),
            Err(Some(n)) if n > limit
        ));
    }

    #[test]
    fn claims_take_the_largest_and_prune() {
        let mut b = ClaimBook::default();
        let c = |f, u, r| ClaimInterval {
            from: Ticks27(f),
            until: Ticks27(u),
            rate: RateClaim {
                es_bps: r,
                ts_bps: r + 1,
            },
        };
        b.add(c(0, 10, 5));
        b.add(c(5, 20, 3));
        assert_eq!(b.at(Ticks27(7)).unwrap().es_bps, 5);
        assert_eq!(b.at(Ticks27(12)).unwrap().es_bps, 3);
        assert!(b.at(Ticks27(20)).is_none());
        b.prune(Ticks27(11));
        assert_eq!(b.list().len(), 1);
    }
}
