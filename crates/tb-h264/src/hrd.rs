//! The coded picture buffer of the hypothetical reference decoder (H.264 Annex C.1, C.3):
//! a leaky bucket fed at a bit rate and emptied at the caller's decoding times.
//!
//! All arithmetic is exact. Times are 27 MHz ticks; inside the model a time t is kept as
//! t × BitRate (a "rate tick"), so that the arrival of b bits lasts exactly b × 27 000 000
//! rate ticks and every comparison is between integers.

use std::collections::VecDeque;

use crate::sei::InitialDelay;

/// Ticks of the caller's clock per second: the 27 MHz system clock of H.222.0.
pub const TICKS_PER_SECOND: i64 = 27_000_000;

/// One delivery schedule to test the stream against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HrdModelParams {
    /// BitRate in bit/s (greater than 0).
    pub bit_rate: u64,
    /// CpbSize in bits.
    pub cpb_size: u64,
    /// Constant bit rate delivery (cbr_flag).
    pub cbr: bool,
}

/// A violation found by the CPB model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpbEvent {
    /// Just before the removal of access unit `removal_of`, the CPB holds more than its size;
    /// the arrival of the access unit being fed caused it.
    Overflow {
        /// The access unit whose removal time it is.
        removal_of: u64,
        /// Bits in the CPB at that time (rounded up).
        bits: u64,
    },
    /// The access unit being fed has not fully arrived at its removal time.
    Underflow {
        /// How late its last bit is, in ticks (rounded up).
        late_ticks: i64,
    },
    /// C.3 item 1: initial_cpb_removal_delay of a later buffering period is out of range.
    InitialDelay {
        /// The value in the buffering period.
        delay: u32,
        /// Floor(tg,90).
        floor: i64,
        /// Ceil(tg,90).
        ceil: i64,
    },
    /// The model's window of pending removals is full; older ones are dropped unchecked.
    WindowFull,
}

#[derive(Debug, Clone, Copy)]
struct Pending {
    au: u64,
    tr: i128,
    /// Bits in the CPB just before this removal, times 27 000 000.
    fullness: i128,
    reported: bool,
}

/// Pending removals kept: the access units that are in the CPB at once. At 60 pictures per
/// second this covers 68 seconds of CPB delay.
const MAX_PENDING: usize = 4096;

/// The CPB model for one schedule.
#[derive(Debug, Clone)]
pub(crate) struct Cpb {
    p: HrdModelParams,
    started: bool,
    dts0: i64,
    tr0: i128,
    last_taf: i128,
    /// (initial_cpb_removal_delay + offset) of the current buffering period, in rate ticks.
    earliest_offset: i128,
    pending: VecDeque<Pending>,
}

impl Cpb {
    pub(crate) fn new(p: HrdModelParams) -> Self {
        Self {
            p,
            started: false,
            dts0: 0,
            tr0: 0,
            last_taf: 0,
            earliest_offset: 0,
            pending: VecDeque::new(),
        }
    }

    pub(crate) fn params(&self) -> HrdModelParams {
        self.p
    }

    fn rate(&self) -> i128 {
        i128::from(self.p.bit_rate.max(1))
    }

    /// The default initial delay in 90 kHz units when no buffering period gives one: the
    /// time to fill the whole CPB at the bit rate.
    pub(crate) fn default_initial_delay(&self) -> u32 {
        let d = i128::from(self.p.cpb_size) * 90_000 / self.rate();
        u32::try_from(d).unwrap_or(u32::MAX)
    }

    /// Feeds access unit `au` of `bits` bits, removed at `dts` (ticks), with the initial
    /// delay of its buffering period if it has one.
    pub(crate) fn push(
        &mut self,
        au: u64,
        dts: i64,
        bits: u64,
        bp: Option<InitialDelay>,
        low_delay: bool,
        events: &mut Vec<CpbEvent>,
    ) {
        let r = self.rate();
        let t = i128::from(TICKS_PER_SECOND);
        let to_rate = |delay_90k: i128| delay_90k * 300 * r;
        let tai;
        let tr;
        if !self.started {
            let d = bp.map_or_else(|| self.default_initial_delay(), |b| b.delay);
            self.started = true;
            self.dts0 = dts;
            self.tr0 = to_rate(i128::from(d));
            tr = self.tr0;
            tai = 0;
            self.earliest_offset = to_rate(i128::from(
                bp.map_or(d, |b| b.delay.saturating_add(b.offset)),
            ));
        } else {
            tr = self.tr0 + i128::from(dts - self.dts0) * r;
            let earliest = match bp {
                Some(b) => {
                    // C.3 item 1: tg,90 = 90000 × (tr,n(n) − taf(n − 1)).
                    let num = tr - self.last_taf;
                    let den = 300 * r;
                    let floor = num.div_euclid(den);
                    let ceil = -((-num).div_euclid(den));
                    let delay = i128::from(b.delay);
                    let bad = if self.p.cbr {
                        delay < floor || delay > ceil
                    } else {
                        delay > ceil
                    };
                    if bad {
                        events.push(CpbEvent::InitialDelay {
                            delay: b.delay,
                            floor: i64::try_from(floor).unwrap_or(i64::MAX),
                            ceil: i64::try_from(ceil).unwrap_or(i64::MAX),
                        });
                    }
                    self.earliest_offset = to_rate(i128::from(b.delay) + i128::from(b.offset));
                    tr - to_rate(delay)
                }
                None => tr - self.earliest_offset,
            };
            tai = if self.p.cbr {
                self.last_taf
            } else {
                self.last_taf.max(earliest)
            };
        }
        let b = i128::from(bits) * t;
        let taf = tai + b;
        if taf > tr && !low_delay {
            let late = (taf - tr + r - 1) / r;
            events.push(CpbEvent::Underflow {
                late_ticks: i64::try_from(late).unwrap_or(i64::MAX),
            });
        }
        // Removals at or before the start of this arrival are final.
        while self.pending.front().is_some_and(|p| p.tr <= tai) {
            self.pending.pop_front();
        }
        let size = i128::from(self.p.cpb_size) * t;
        for p in self.pending.iter_mut() {
            p.fullness += b.min(p.tr - tai);
            if p.fullness > size && !p.reported {
                p.reported = true;
                events.push(CpbEvent::Overflow {
                    removal_of: p.au,
                    bits: u64::try_from((p.fullness + t - 1) / t).unwrap_or(u64::MAX),
                });
            }
        }
        let own = b.min((tr - tai).max(0));
        let mut me = Pending {
            au,
            tr,
            fullness: own,
            reported: false,
        };
        if own > size {
            me.reported = true;
            events.push(CpbEvent::Overflow {
                removal_of: au,
                bits: u64::try_from((own + t - 1) / t).unwrap_or(u64::MAX),
            });
        }
        if self.pending.len() >= MAX_PENDING {
            self.pending.pop_front();
            events.push(CpbEvent::WindowFull);
        }
        self.pending.push_back(me);
        self.last_taf = taf;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: i64 = 900_900; // 29.97 Hz

    #[test]
    fn steady_vbr_stream_conforms() {
        // 4 Mbit/s, 4 Mbit buffer, 133 kbit pictures (4 Mbit/s at 29.97 Hz is 133 467 bits)
        let mut c = Cpb::new(HrdModelParams {
            bit_rate: 4_000_000,
            cpb_size: 4_000_000,
            cbr: false,
        });
        let mut ev = Vec::new();
        for n in 0..300 {
            c.push(n, n as i64 * FRAME, 133_000, None, false, &mut ev);
        }
        assert!(ev.is_empty(), "{ev:?}");
    }

    #[test]
    fn big_picture_underflows() {
        let mut c = Cpb::new(HrdModelParams {
            bit_rate: 1_000_000,
            cpb_size: 1_000_000,
            cbr: false,
        });
        let mut ev = Vec::new();
        // initial delay 0.1 s; a 200 kbit first picture takes 0.2 s to arrive
        c.push(
            0,
            0,
            200_000,
            Some(InitialDelay {
                delay: 9_000,
                offset: 0,
            }),
            false,
            &mut ev,
        );
        assert_eq!(
            ev,
            vec![CpbEvent::Underflow {
                late_ticks: 2_700_000
            }]
        );
    }

    #[test]
    fn cbr_overflows_when_pictures_are_small() {
        // CBR delivery of 1 Mbit/s into a 100 kbit buffer with 1 kbit pictures: the buffer
        // fills up.
        let mut c = Cpb::new(HrdModelParams {
            bit_rate: 1_000_000,
            cpb_size: 100_000,
            cbr: true,
        });
        let mut ev = Vec::new();
        for n in 0..300 {
            c.push(n, n as i64 * FRAME, 1_000, None, false, &mut ev);
        }
        assert!(ev.iter().any(|e| matches!(e, CpbEvent::Overflow { .. })));
    }

    #[test]
    fn initial_delay_constraint() {
        let mut c = Cpb::new(HrdModelParams {
            bit_rate: 1_000_000,
            cpb_size: 1_000_000,
            cbr: false,
        });
        let mut ev = Vec::new();
        let bp = |d| {
            Some(InitialDelay {
                delay: d,
                offset: 0,
            })
        };
        c.push(0, 0, 10_000, bp(45_000), false, &mut ev);
        // AU 1 at 1/30 s: taf(0) = 0.01 s, tr(1) = 0.5 + 0.0333 s, tg,90 = 47 100.
        c.push(1, 900_000, 10_000, bp(47_100), false, &mut ev);
        assert!(ev.is_empty(), "{ev:?}");
        c.push(2, 1_800_000, 10_000, bp(90_000), false, &mut ev);
        assert!(matches!(
            ev[0],
            CpbEvent::InitialDelay { delay: 90_000, .. }
        ));
    }
}
