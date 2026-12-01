//! The distribution of a video PID's `dry` (SPEC §6.6, §10.5): how close to the modulator's
//! edge each PES began. `dry` is the slot of a PES's first packet less the largest DTS sent
//! before it on the PID; the box drops the carrier when it is above a slack of its own, which
//! is about 0 for a stream at its cap. Its *margin* is `−dry`.
//!
//! A histogram of the margin in bins of one millisecond, from 0 to 600 ms (a margin of 600 ms
//! or more falls in the last bin, one of 0 or less in the first), with the largest `dry`
//! exactly. It is small and merges, so a caller can keep a window of them.

use tb_ts::STC_HZ;

/// Ticks of one bin: a millisecond.
const BIN: u64 = STC_HZ / 1000;

/// Bins: margins of 0 to 599 ms, and 600 ms or more.
pub const DRY_BINS: usize = 601;

/// Margins of PES, by the millisecond ([module documentation](self)).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DryHistogram {
    counts: Vec<u32>,
    worst: Option<i64>,
    total: u64,
}

impl Default for DryHistogram {
    fn default() -> Self {
        DryHistogram {
            counts: vec![0; DRY_BINS],
            worst: None,
            total: 0,
        }
    }
}

impl DryHistogram {
    /// An empty histogram.
    pub fn new() -> Self {
        Self::default()
    }

    /// Counts a PES whose `dry` was `dry` ticks (negative: that much before the edge).
    pub fn record(&mut self, dry: i64) {
        let margin = u64::try_from(dry.saturating_neg()).unwrap_or(0);
        let k = usize::try_from(margin / BIN).map_or(DRY_BINS - 1, |k| k.min(DRY_BINS - 1));
        if let Some(c) = self.counts.get_mut(k) {
            *c = c.saturating_add(1);
        }
        self.worst = Some(self.worst.map_or(dry, |w| w.max(dry)));
        self.total += 1;
    }

    /// Adds the counts of `o`.
    pub fn merge(&mut self, o: &DryHistogram) {
        for (a, b) in self.counts.iter_mut().zip(&o.counts) {
            *a = a.saturating_add(*b);
        }
        self.worst = match (self.worst, o.worst) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        self.total += o.total;
    }

    /// PES counted.
    pub fn count(&self) -> u64 {
        self.total
    }

    /// The largest `dry`, ticks (`None`: none counted).
    pub fn worst(&self) -> Option<i64> {
        self.worst
    }

    /// The margin that the share `q` (0 to 1) of the PES with the least margin did not
    /// exceed, rounded down to its millisecond, ticks: `margin_quantile(0.01)` is the first
    /// percentile. `None`: none counted.
    pub fn margin_quantile(&self, q: f64) -> Option<u64> {
        if self.total == 0 {
            return None;
        }
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "a count of PES, far below 2^53"
        )]
        let need = ((self.total as f64 * q.clamp(0.0, 1.0)).ceil() as u64).max(1);
        let mut seen = 0u64;
        for (k, &c) in self.counts.iter().enumerate() {
            seen += u64::from(c);
            if seen >= need {
                return Some(k as u64 * BIN);
            }
        }
        Some((DRY_BINS as u64 - 1) * BIN)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantiles_and_merge() {
        let mut h = DryHistogram::new();
        assert_eq!(h.margin_quantile(0.01), None);
        // 99 PES 200 ms before the edge, one 10.5 ms before it
        for _ in 0..99 {
            h.record(-200 * BIN as i64);
        }
        h.record(-(10 * BIN as i64 + BIN as i64 / 2));
        assert_eq!(h.count(), 100);
        assert_eq!(h.worst(), Some(-(10 * BIN as i64 + BIN as i64 / 2)));
        assert_eq!(h.margin_quantile(0.01), Some(10 * BIN));
        assert_eq!(h.margin_quantile(0.02), Some(200 * BIN));
        // past the edge counts as no margin; far before it in the last bin
        let mut g = DryHistogram::new();
        g.record(5 * BIN as i64);
        g.record(-2_000 * BIN as i64);
        h.merge(&g);
        assert_eq!(h.count(), 102);
        assert_eq!(h.worst(), Some(5 * BIN as i64));
        assert_eq!(h.margin_quantile(0.0), Some(0));
        assert_eq!(h.margin_quantile(1.0), Some(600 * BIN));
    }
}
