//! The multiplexer's delivery model, the rate a held group needs, and rate claims.
//!
//! The multiplexer (tb-mux, SPEC §6.3) lets a video access unit start at `DTS − D`, never
//! earlier, and sends it through a token bucket at the program's transport rate. It models
//! the end of each access unit as
//!
//! ```text
//! end(n) = max(end(n − 1), DTS(n) − D) + ticks for ⌈(bytes(n) + 19) / 184⌉ packets at the rate
//! ```
//!
//! and counts an access unit whose `end` is after its DTS as late. This module runs the same
//! model over a held group to find the least rate at which nothing is late. The formulas are
//! copied from tb-mux (`Mux` and `ts_rate_for`), which this crate does not depend on; a test
//! there and here pins the same numbers.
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
        end = from.saturating_add(ticks_for(packets(u.bytes), rate));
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
