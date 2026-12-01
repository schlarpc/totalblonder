//! Counters shared between threads and the control API (SPEC §11.3). Rendering as Prometheus
//! text is in [`crate::control`].

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// A monotonically increasing counter.
#[derive(Debug, Clone, Default)]
pub struct Counter(Arc<AtomicU64>);

impl Counter {
    /// The same counter (not an equal one).
    pub fn same(&self, other: &Counter) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Adds one.
    pub fn inc(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
    /// Adds `n`.
    pub fn add(&self, n: u64) {
        self.0.fetch_add(n, Ordering::Relaxed);
    }
    /// The value.
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// A value that can go up and down.
#[derive(Debug, Clone, Default)]
pub struct Gauge(Arc<AtomicU64>);

impl Gauge {
    /// The same gauge (not an equal one).
    pub fn same(&self, other: &Gauge) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Sets it.
    pub fn set(&self, v: u64) {
        self.0.store(v, Ordering::Relaxed);
    }
    /// The value.
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// A measured value that may not exist: a margin over a window with nothing in it, a
/// reading not yet taken. "Nothing measured" is `None`, never a number, and a series whose
/// reading is `None` is not exported (`/api/metrics`, `/api/state`, OpenTelemetry, the
/// summaries), so it cannot read as a measured 0. A [`Gauge`] is for values that always
/// exist (a count, a commanded rate, a flag).
#[derive(Debug, Clone)]
pub struct Reading(Arc<AtomicU64>);

impl Reading {
    /// The stored word that means "no value". [`Reading::set`] never stores it.
    const NONE: u64 = u64::MAX;

    /// The same reading (not an equal one).
    pub fn same(&self, other: &Reading) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Sets a measured value (`u64::MAX` is taken as `u64::MAX − 1`).
    pub fn set(&self, v: u64) {
        self.0.store(v.min(Self::NONE - 1), Ordering::Relaxed);
    }

    /// Sets it, or clears it when nothing was measured.
    pub fn set_opt(&self, v: Option<u64>) {
        match v {
            Some(v) => self.set(v),
            None => self.clear(),
        }
    }

    /// Nothing measured: the series is not exported until the next [`Reading::set`].
    pub fn clear(&self) {
        self.0.store(Self::NONE, Ordering::Relaxed);
    }

    /// The value, or `None` when nothing was measured.
    pub fn get(&self) -> Option<u64> {
        let v = self.0.load(Ordering::Relaxed);
        (v != Self::NONE).then_some(v)
    }
}

impl Default for Reading {
    /// Nothing measured yet.
    fn default() -> Self {
        Reading(Arc::new(AtomicU64::new(Self::NONE)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reading_starts_empty_and_clears() {
        let r = Reading::default();
        assert_eq!(r.get(), None);
        r.set(0);
        assert_eq!(r.get(), Some(0));
        r.set(u64::MAX);
        assert_eq!(r.get(), Some(u64::MAX - 1));
        r.set_opt(None);
        assert_eq!(r.get(), None);
        r.set_opt(Some(7));
        assert_eq!(r.get(), Some(7));
        r.clear();
        assert_eq!(r.get(), None);
    }
}
