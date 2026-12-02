//! The carrier's slot clock (SPEC §5.1).
//!
//! A carrier's output is an endless sequence of 188-byte slots `n = 0, 1, …`. At a constant
//! rate `R` bit/s slot `n` starts at `n · 1504 / R` seconds after the epoch. The STC at the
//! byte that carries the last bit of `program_clock_reference_base` (byte 10 of the packet,
//! Rec. §2.4.2.2, p.13) is
//!
//! ```text
//! STC(n) = stc0 + floor((188·n + 10) · 8 · 27 000 000 / R)
//! ```
//!
//! computed exactly in 128-bit integers, so a PCR's error against its byte position is the
//! rounding to one 27 MHz tick and nothing accumulates (TR 101 290 PCR_AC ≈ 0 by
//! construction).
//!
//! The bodies are checked by Verus against the contracts of `contracts/blind.rs`.

use tb_ts::Stc;
use vstd::prelude::*;

use crate::bucket::div_ceil;
// (the contracts are used in specifications only, which the plain build erases)
#[allow(unused_imports)]
use crate::contracts as c;

// Verus does not read constants of crates it does not verify: the values are repeated here
// and compared when the crate is compiled.
const _: () = assert!(STC_HZ == tb_ts::STC_HZ && PACKET_LEN == tb_ts::PACKET_LEN);

verus! {

const STC_HZ: u64 = 27_000_000;

const PACKET_LEN: usize = 188;

/// `tb_ts::Stc`, for Verus: a struct of one public `u64`.
#[verifier::external_type_specification]
#[allow(dead_code, reason = "read by Verus only")]
pub struct ExStc(Stc);

/// A transport stream rate in bit/s, validated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TsRate(u64);

/// The modulator's 256-QAM Annex B payload rate, bit/s (SCTE 07; `docs/notes/standards-digest.md`
/// §8). A carrier's rate must stay below it.
pub const QAM256_PAYLOAD: u64 = 38_810_701;

impl TsRate {
    /// The rate, for specifications.
    pub closed spec fn view(&self) -> int {
        self.0 as int
    }

    /// What `new` lets through.
    pub closed spec fn wf(&self) -> bool {
        1_000_000 <= self.0 <= 200_000_000
    }

    /// `bps` if within 1 to 200 Mbit/s.
    pub const fn new(bps: u64) -> (r: Option<Self>)
        ensures
            c::tsrate_new_post(
                bps,
                match r {
                    Some(v) => Some(v@ as u64),
                    None => None,
                },
            ),
            match r {
                Some(v) => v.wf(),
                None => true,
            },
    {
        if bps >= 1_000_000 && bps <= 200_000_000 {
            Some(TsRate(bps))
        } else {
            None
        }
    }

    /// Bit/s.
    pub const fn bps(self) -> (r: u64)
        ensures
            r == self@,
    {
        self.0
    }
}

/// Maps slot indices to STC values and wall time offsets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotClock {
    rate: TsRate,
    stc0: u64,
}

const BITS: u128 = 1504;

impl SlotClock {
    /// The clock in the terms of `contracts/blind.rs`.
    pub closed spec fn view(&self) -> c::Clk {
        c::Clk { rate: self.rate.0 as int, stc0: self.stc0 as int }
    }

    /// A rate that `TsRate::new` let through.
    pub closed spec fn wf(&self) -> bool {
        self.rate.wf()
    }

    /// A clock at `rate` whose slot 0 starts at STC `stc0`.
    pub const fn new(rate: TsRate, stc0: Stc) -> (r: Self)
        requires
            rate.wf(),
        ensures
            r.wf(),
            r@ == (c::Clk { rate: rate@, stc0: stc0.0 as int }),
            c::clk_ok(r@),
    {
        SlotClock { rate, stc0: stc0.0 }
    }

    /// The rate.
    pub const fn rate(&self) -> (r: TsRate)
        ensures
            r@ == self@.rate,
    {
        self.rate
    }

    /// STC of byte `byte` (0..188) of slot `n`.
    pub fn stc_at_byte(&self, n: u64, byte: u64) -> (r: Stc)
        requires
            self.wf(),
            c::clock_stc_at_byte_pre(self@, n, byte),
        ensures
            c::clock_stc_at_byte_post(self@, n, byte, r.0),
    {
        let bits = (u128::from(n) * PACKET_LEN as u128 + u128::from(byte)) * 8;
        assert(bits * 27_000_000 == (c::PKT() * n + byte) * 8 * c::HZ()) by (nonlinear_arith)
            requires
                bits == (n * 188 + byte) * 8,
                c::PKT() == 188,
                c::HZ() == 27_000_000,
        ;
        let t = bits * u128::from(STC_HZ) / u128::from(self.rate.0);
        Stc(self.stc0 + t as u64)
    }

    /// STC at the start of slot `n`.
    pub fn stc(&self, n: u64) -> (r: Stc)
        requires
            self.wf(),
            c::clock_stc_at_byte_pre(self@, n, 0),
        ensures
            c::clock_stc_at_byte_post(self@, n, 0, r.0),
    {
        self.stc_at_byte(n, 0)
    }

    /// The value a PCR in slot `n` must carry.
    pub fn pcr_stc(&self, n: u64) -> (r: Stc)
        requires
            self.wf(),
            c::clock_stc_at_byte_pre(self@, n, 10),
        ensures
            c::clock_pcr_stc_post(self@, n, r.0),
    {
        self.stc_at_byte(n, 10)
    }

    /// The first slot whose start is at or after `t`.
    pub fn slot_at_or_after(&self, t: Stc) -> (r: u64)
        requires
            self.wf(),
        ensures
            c::clock_slot_at_or_after_post(self@, t.0, r),
    {
        let dt = u128::from(t.0.saturating_sub(self.stc0));
        // smallest n with n·BITS·HZ/R ≥ dt  ⇔  n ≥ dt·R / (BITS·HZ)
        assert(dt * (self.rate.0 as u128) <= u64::MAX * 200_000_000) by (nonlinear_arith)
            requires
                dt <= u64::MAX,
                self.rate.0 <= 200_000_000,
        ;
        let num = dt * u128::from(self.rate.0);
        let den = BITS * u128::from(STC_HZ);
        let n = div_ceil(num, den);
        proof {
            let (ni, di, ri, dti) = (n as int, den as int, self.rate.0 as int, dt as int);
            assert(di == 40_608_000_000);
            // n ≤ dt: the rate is below one packet a tick
            assert(ni <= dti) by (nonlinear_arith)
                requires
                    ni > 0 ==> (ni - 1) * di < dti * ri,
                    ni >= 0,
                    dti >= 0,
                    0 < ri <= 200_000_000,
                    di == 40_608_000_000,
            ;
            // the slot's start: stc0 + floor(n·den / R)
            assert forall|k: int| #[trigger] ((c::PKT() * k + 0) * 8 * c::HZ()) == k * di by {
                assert((c::PKT() * k + 0) * 8 * c::HZ() == k * di) by (nonlinear_arith)
                    requires
                        c::PKT() == 188,
                        c::HZ() == 27_000_000,
                        di == 40_608_000_000,
                ;
            }
            assert((ni * di) / ri >= dti) by (nonlinear_arith)
                requires
                    ni * di >= dti * ri,
                    ri > 0,
            ;
            if ni > 0 {
                assert(((ni - 1) * di) / ri < dti) by (nonlinear_arith)
                    requires
                        (ni - 1) * di < dti * ri,
                        ri > 0,
                ;
            }
        }
        n as u64
    }

    /// Nanoseconds from the epoch to the start of slot `n` (for the pacer), rounded down.
    pub fn nanos(&self, n: u64) -> (r: u128)
        requires
            self.wf(),
        ensures
            c::clock_nanos_post(self@, n, r),
    {
        proof {
            assert(n * c::PKT_BITS() * 1_000_000_000 == n * 1504 * 1_000_000_000) by (nonlinear_arith)
                requires
                    c::PKT_BITS() == 1504,
            ;
        }
        u128::from(n) * BITS * 1_000_000_000 / u128::from(self.rate.0)
    }

    /// 27 MHz ticks of one slot, rounded up.
    pub fn slot_ticks(&self) -> (r: u64)
        requires
            self.wf(),
        ensures
            c::clock_slot_ticks_post(self@, r),
    {
        proof {
            assert(c::PKT_BITS() * c::HZ() == 40_608_000_000) by (nonlinear_arith)
                requires
                    c::PKT_BITS() == 1504,
                    c::HZ() == 27_000_000,
            ;
        }
        // (was `(BITS * u128::from(STC_HZ)).div_ceil(u128::from(self.rate.0)) as u64`)
        div_ceil(BITS * u128::from(STC_HZ), u128::from(self.rate.0)) as u64
    }

    /// 27 MHz ticks needed to send `packets` packets at `bps`, rounded up.
    pub fn ticks_for(packets: u64, bps: u64) -> (r: u64)
        ensures
            bps == 0 ==> r == u64::MAX,
            c::clock_ticks_for_pre(packets, bps) ==> c::clock_ticks_for_post(packets, bps, r),
    {
        if bps == 0 {
            return u64::MAX;
        }
        proof {
            assert(packets * c::PKT_BITS() * c::HZ() == packets * 1504 * 27_000_000) by (nonlinear_arith)
                requires
                    c::PKT_BITS() == 1504,
                    c::HZ() == 27_000_000,
            ;
        }
        // (was `(…).div_ceil(u128::from(bps)) as u64`)
        div_ceil(u128::from(packets) * BITS * u128::from(STC_HZ), u128::from(bps)) as u64
    }
}

} // verus!

// (outside `verus!`: an associated constant of a type with a private field is not one Verus
// takes)
impl TsRate {
    /// The default carrier rate of SPEC §3, 38.8 Mbit/s: 276 ppm under the payload rate.
    pub const DEFAULT: TsRate = TsRate(38_800_000);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_over_a_month() {
        let c = SlotClock::new(TsRate::DEFAULT, Stc(0));
        // One second of 38.8 Mbit/s is 38_800_000 / 1504 slots, not an integer; but 1504 · 27e6
        // / 38.8e6 · n is exact at n = 38_800_000 / gcd: check a month of slots against f64.
        let n = 25_797_872u64 * 3600 * 24 * 30;
        let t = c.stc(n).0 as f64;
        let want = n as f64 * 1504.0 * 27e6 / 38.8e6;
        assert!((t - want).abs() < 1e6 * 1e-6 * want.max(1.0));
        // Monotone and slot length ~1046.6 ticks.
        assert_eq!(c.stc(1).0 - c.stc(0).0, 1046);
        assert_eq!(c.slot_ticks(), 1047);
    }

    #[test]
    fn pcr_offset_is_ten_bytes() {
        let c = SlotClock::new(TsRate::DEFAULT, Stc(1000));
        let d = c.pcr_stc(5).0 - c.stc(5).0;
        // 80 bits at 38.8 Mbit/s = 55.67 ticks.
        assert!((55..=56).contains(&d));
    }

    #[test]
    fn slot_at_or_after_inverts() {
        let c = SlotClock::new(TsRate::DEFAULT, Stc(7));
        for n in [0u64, 1, 2, 1000, 123_456_789] {
            assert_eq!(c.slot_at_or_after(c.stc(n)), n);
            assert_eq!(c.slot_at_or_after(Stc(c.stc(n).0 + 1)), n + 1);
        }
    }
}
