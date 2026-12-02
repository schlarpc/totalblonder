//! The exact buffer model's values as `f64`, for the rate-control heuristics, the access
//! unit's report and the golden records: bits and seconds.
//!
//! The model ([`crate::vbv`]) counts in ticks and bit-ticks and never rounds. Each function here
//! rounds one exact value once, as accurately as a `f64` allows; nothing computed here goes
//! back into the model.

use crate::vbv::{BitTicks, Ticks, Vbv};

/// Integers up to here are exact as `f64`.
const EXACT: u128 = 1 << 53;

fn gcd(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        // (most of the way both fit 64 bits, where the remainder is one instruction)
        if let (Ok(mut x), Ok(mut y)) = (u64::try_from(a), u64::try_from(b)) {
            while y != 0 {
                (x, y) = (y, x % y);
            }
            return u128::from(x);
        }
        (a, b) = (b, a % b);
    }
    a
}

/// `num / den` as `f64`.
///
/// In lowest terms, when both fit a `f64` exactly, the quotient is one correctly rounded
/// division (so `vbv_bits * k / (max_bitrate * k)` is the `f64` the C++ computed as
/// `vbv_bits / max_bitrate`). Otherwise it is the integer part plus the remainder over the
/// denominator, which is within one unit in the last place of the true value while the integer
/// part is below 2^53. A zero denominator gives what `f64` division gives.
#[allow(
    clippy::cast_precision_loss,
    reason = "the one place where exact values are rounded"
)]
pub fn ratio(num: u128, den: u128) -> f64 {
    let g = gcd(num, den).max(1);
    let (n, d) = (num / g, den / g);
    if d == 0 || (n <= EXACT && d <= EXACT) {
        return n as f64 / d as f64;
    }
    (n / d) as f64 + (n % d) as f64 / d as f64
}

/// An amount of data in bits.
pub fn bits(v: &Vbv, x: BitTicks) -> f64 {
    ratio(x, v.per_second)
}

/// A time or an interval in seconds.
pub fn seconds(v: &Vbv, x: Ticks) -> f64 {
    ratio(x, v.per_second)
}

/// The buffer delay D in seconds: `vbv_bits / max_bitrate`.
pub fn d_seconds(v: &Vbv) -> f64 {
    seconds(v, v.d)
}

/// The time of the last picture in seconds.
pub fn t_seconds(v: &Vbv) -> f64 {
    seconds(v, v.t)
}

/// The queue in bits.
pub fn queue_bits(v: &Vbv) -> f64 {
    bits(v, v.queue)
}

/// [`Vbv::cap`] in bits.
pub fn cap_bits(v: &Vbv) -> f64 {
    bits(v, v.cap())
}

/// [`Vbv::room`] in bits.
pub fn room_bits(v: &Vbv) -> f64 {
    let room = v.room();
    let x = bits(v, room.unsigned_abs());
    if room < 0 { -x } else { x }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::cast_precision_loss, reason = "small integers")]
    fn ratio_is_the_division_when_both_are_exact() {
        // D of the golden cases and of the plant: the same f64 as vbv_bits / max_bitrate.
        for (vbv, max) in [
            (294_912u64, 600_000u64),
            (16_384, 135_000),
            (1_835_008, 15_000_000),
            (7_995_392, 38_800_000),
            (3, 2),
        ] {
            for k in [1u128, 2, 60_000, 120_000 * 1001, (1 << 40) + 7] {
                assert_eq!(
                    ratio(u128::from(vbv) * k, u128::from(max) * k).to_bits(),
                    (vbv as f64 / max as f64).to_bits(),
                    "{vbv} {max} {k}"
                );
            }
        }
        assert_eq!(ratio(0, 5), 0.0);
        assert_eq!(ratio(7, 1), 7.0);
    }

    #[test]
    fn ratio_of_large_values() {
        // Past 2^53: integer part plus remainder.
        let den = (1u128 << 60) + 1;
        assert_eq!(ratio(den * 3, den), 3.0);
        let x = ratio(den * 196_608 + den / 3, den);
        assert!(
            (x - (196_608.0 + 1.0 / 3.0)).abs() <= 196_608.0 * f64::EPSILON,
            "{x}"
        );
        // nothing divides by zero
        assert!(ratio(1, 0).is_infinite());
        assert!(ratio(0, 0).is_nan());
    }

    #[test]
    fn views() {
        let mut v = Vbv::new(30000, 1001, 2, 600_000, 294_912, 400_000);
        assert_eq!(d_seconds(&v), 294_912.0 / 600_000.0);
        assert_eq!(cap_bits(&v), 196_608.0);
        v.advance(v.ticks(2));
        assert_eq!(t_seconds(&v), 1001.0 / 30000.0);
        v.add(74_296);
        assert_eq!(queue_bits(&v), 74_296.0);
        assert_eq!(room_bits(&v), 122_312.0);
        v.add(200_000);
        assert_eq!(room_bits(&v), -77_688.0);
    }
}
