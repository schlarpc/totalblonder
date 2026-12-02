//! The allocation's arithmetic, in floating point: how hard each program is to code, what
//! each should have of the pool, how far a rate may move in a tick and which changes are
//! worth making. It proposes; [`crate::core`] holds the bounds.

use crate::Config;
use crate::core::{Core, Policy};

/// What the allocation keeps of a program beside its rates.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Soft {
    /// Weight `w`.
    pub(crate) weight: f64,
    /// Bits × mean quantizer accumulated this tick.
    pub(crate) acc: f64,
    /// Display time accumulated this tick, ticks.
    pub(crate) shown: u64,
    pub(crate) complexity: Option<f64>,
    pub(crate) slate: bool,
}

impl Soft {
    pub(crate) fn new(weight: f64) -> Self {
        Soft {
            weight,
            acc: 0.0,
            shown: 0,
            complexity: None,
            slate: false,
        }
    }

    /// The stream starts over: what was measured of the one before is forgotten.
    pub(crate) fn forget(&mut self) {
        self.complexity = None;
        self.acc = 0.0;
        self.shown = 0;
    }

    /// The end of a tick: the complexity per second of display time, smoothed.
    pub(crate) fn close_tick(&mut self, smoothing: f64) {
        if self.shown > 0 {
            let c = self.acc * 27e6 / self.shown as f64;
            self.complexity = Some(match self.complexity {
                Some(old) => old + smoothing * (c - old),
                None => c,
            });
        }
        self.acc = 0.0;
        self.shown = 0;
    }

    /// The allocation weight of an elastic program.
    pub(crate) fn share(&self, alpha: f64) -> f64 {
        if self.slate {
            0.0
        } else {
            self.weight * self.complexity.unwrap_or(1.0).max(1.0).powf(alpha)
        }
    }
}

impl Policy for Config {
    fn step_down(&self, cur: u64) -> u64 {
        (cur as f64 * (1.0 - self.max_step)) as u64
    }

    fn step_up(&self, cur: u64) -> u64 {
        (cur as f64 * (1.0 + self.max_step)) as u64
    }

    fn worth(&self, cur: u64, change: u64) -> bool {
        change as f64 > cur as f64 * self.hysteresis
    }
}

/// Water-filling of the pool by weight within the limits, for the elastic programs, after
/// the inelastic programs' needs. An inelastic program's entry is its need. `weights` has
/// one entry per program of `core`, in its order.
pub(crate) fn allocate(core: &Core, weights: &[f64]) -> Vec<u64> {
    let progs = &core.progs;
    let n = progs.len();
    let mut r: Vec<u64> = progs.iter().map(|p| p.floor()).collect();
    let mut open: Vec<bool> = (0..n)
        .map(|i| {
            let p = &progs[i];
            p.elastic() && p.limits.max_bps > p.limits.min_bps && weights[i] > 0.0
        })
        .collect();
    let mut left = core.target_pool().saturating_sub(r.iter().sum());
    for _ in 0..n {
        let total: f64 = (0..n).filter(|&i| open[i]).map(|i| weights[i]).sum();
        if left == 0 || total <= 0.0 {
            break;
        }
        let mut used = 0u64;
        let mut capped = false;
        for i in 0..n {
            if !open[i] {
                continue;
            }
            let share = (left as f64 * weights[i] / total) as u64;
            let room = progs[i].limits.max_bps - r[i];
            let add = share.min(room);
            if share >= room {
                open[i] = false;
                capped = true;
            }
            r[i] += add;
            // (ceilings of any size: what was handed out is never counted past 64 bits)
            used = used.saturating_add(add);
        }
        left -= used.min(left);
        if !capped {
            break;
        }
    }
    r
}
