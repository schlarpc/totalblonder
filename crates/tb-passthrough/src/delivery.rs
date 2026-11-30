//! The multiplexer's delivery model, the rate a held group needs, and rate claims.
//!
//! The multiplexer (tb-mux, SPEC §6.3) lets a video access unit start at `DTS − D` (and not
//! before the stream's `not_before`, at a switch), never earlier, and sends it through a token
//! bucket at the program's transport rate. When an access unit reaches the head of its queue,
//! the multiplexer gives it up as late if `⌈(bytes + 19) / 176⌉ + 1` packets (every packet
//! with a PCR's adaptation field, and one more) cannot be sent by its DTS. This module models
//! the end of each access unit with that same count,
//!
//! ```text
//! end(n) = max(end(n − 1), DTS(n) − D) + ticks for ⌈(bytes(n) + 19) / 176⌉ + 1 packets at the rate
//! ```
//!
//! and runs it over a held group to find the rate it needs. So an access unit the model
//! delivers in time is one the multiplexer does not give up: the model is never more hopeful
//! than the multiplexer's test. The formulas are copied from tb-mux (`Mux` and
//! `ts_rate_for`), which this crate does not depend on; a test there and here pins the same
//! numbers.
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

/// Transport packets for an access unit of `bytes` (PES header of 19 bytes, 184 bytes of
/// payload per packet), as the multiplexer counts them.
pub fn packets(bytes: usize) -> u64 {
    (bytes as u64).saturating_add(19).div_ceil(184)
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
pub(crate) struct Unit {
    pub(crate) bytes: usize,
    pub(crate) dts: i64,
}

/// Runs the model at `rate` from `carry` (the end of the previous access unit). Returns the
/// end of the last one, or the index of the first late one and by how much.
pub(crate) fn run(
    carry: Option<i64>,
    units: &[Unit],
    d: i64,
    rate: u64,
) -> Result<i64, (usize, i64)> {
    let mut end = carry.unwrap_or(i64::MIN);
    for (i, u) in units.iter().enumerate() {
        let from = end.max(u.dts.saturating_sub(d));
        end = from.saturating_add(ticks_for(packets_bound(u.bytes), rate));
        if end > u.dts {
            return Err((i, end - u.dts));
        }
    }
    Ok(end)
}

/// The least transport rate (bit/s, at most `limit`) at which no unit is late, with the end
/// of the last unit; `Err` with the least rate up to 4 Gbit/s, or `None` beyond.
pub(crate) fn least_rate(
    carry: Option<i64>,
    units: &[Unit],
    d: i64,
    limit: u64,
) -> Result<(u64, i64), Option<u64>> {
    const CEILING: u64 = 4_000_000_000;
    let search = |hi: u64| -> Option<u64> {
        run(carry, units, d, hi).ok()?;
        let (mut lo, mut hi) = (0u64, hi);
        while lo + 1 < hi {
            let mid = lo + (hi - lo) / 2;
            if run(carry, units, d, mid).is_ok() {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        Some(hi)
    };
    match search(limit.max(1)) {
        Some(r) => {
            let end = run(carry, units, d, r).unwrap_or(i64::MAX);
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
pub(crate) fn paced_rate(
    carry: Option<i64>,
    reference: Option<i64>,
    units: &[Unit],
    d: i64,
    limit: u64,
    slack: i64,
) -> Result<(u64, i64, i64), Option<u64>> {
    let need = || least_rate(carry, units, d, limit).err().flatten();
    let Ok(ref_end) = run(reference, units, d, limit) else {
        return Err(need());
    };
    let allowed = ref_end.max(next_free(units, d)).saturating_add(slack);
    let ok = |r: u64| run(carry, units, d, r).is_ok_and(|e| e <= allowed);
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
    let end = run(carry, units, d, hi).unwrap_or(ref_end);
    Ok((hi, end, ref_end))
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
/// never ends earlier, so the search is a bisection.
pub(crate) fn latest_start(units: &[Unit], d: i64, limit: u64, slack: i64) -> Option<i64> {
    let first = units.first()?.dts;
    let asap = run(None, units, d, limit).ok()?;
    let allowed = asap.max(next_free(units, d)).saturating_add(slack);
    let ok = |c: i64| run(Some(c), units, d, limit).is_ok_and(|e| e <= allowed);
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
        let (r, end) = least_rate(None, &units, d, 100_000_000).unwrap();
        assert!(run(None, &units, d, r).is_ok());
        assert!(run(None, &units, d, r - 1).is_err());
        assert!(end <= units[14].dts);
        // under the limit: the rate it would need
        let need = least_rate(None, &units, d, r - 1).unwrap_err();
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
        let asap = run(None, &units, d, limit).unwrap();
        let c = latest_start(&units, d, limit, p).unwrap();
        let end = run(Some(c), &units, d, limit).unwrap();
        assert!(end <= asap + p);
        assert!(run(Some(c + 1), &units, d, limit).is_ok_and(|e| e > asap + p));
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
        let c = latest_start(&busy, d, limit, p).unwrap();
        assert!(busy[0].dts - c > d - 2 * p, "{}", busy[0].dts - c);
        // a group too big for the limit from DTS − D does not fit at all
        assert!(latest_start(&units, d, 100_000, p).is_none());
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
        let (_, end) = least_rate(None, &light, d, limit).unwrap();
        assert!(least_rate(Some(end), &heavy, d, limit).is_err());
        // paced: the heavy group fits
        let (r1, c1, ref1) = paced_rate(None, None, &light, d, limit, p).unwrap();
        assert!(r1 < limit / 2, "{r1}");
        assert!(c1 <= ref1 + p);
        let (r2, c2, ref2) = paced_rate(Some(c1), Some(ref1), &heavy, d, limit, p).unwrap();
        assert!(r2 <= limit && c2 <= ref2 + p);
        assert!(run(Some(c1), &heavy, d, r2).is_ok());
        // and a group the limit cannot carry from the reference is refused with its need
        let huge: Vec<Unit> = vec![Unit {
            bytes: 900_000,
            dts: 10 * HZ + 30 * p,
        }];
        assert!(matches!(
            paced_rate(Some(c2), Some(ref2), &huge, d, limit, p),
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
