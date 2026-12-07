//! The output's field rate, and cue times ([`Millis`]) converted to its field periods.
//!
//! Cue times come from `tb_subtitles` in milliseconds on the channel's caption clock; the
//! scheduler counts field periods. The conversion is exact integer arithmetic.

use tb_subtitles::Millis;

/// The field rate of the output: field periods per second as `num / den`. Every output format
/// of the encoder is of the 59.94 Hz family (29.97 Hz frames of two fields, 59.94 Hz frames,
/// film pictures of two and three fields); the caption bandwidth of CTA-708-E §4.3.6 is fixed
/// per field period (10 constructs).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FieldRate {
    num: u32,
    den: u32,
}

impl FieldRate {
    /// 60000/1001: the rate of 29.97 Hz and 59.94 Hz video.
    pub const NTSC: Self = Self {
        num: 60000,
        den: 1001,
    };
    /// Exactly 60 (30 Hz and 60 Hz video).
    pub const INTEGER: Self = Self { num: 60, den: 1 };

    /// Field periods of this rate from time 0 to `t`, rounded to nearest (ties up). Exact:
    /// `ms x num / (1000 x den)` in 128-bit integers.
    pub fn field_periods(self, t: Millis) -> i64 {
        let n = i128::from(t.0) * i128::from(self.num);
        let d = 1000 * i128::from(self.den);
        let q = (2 * n + d).div_euclid(2 * d);
        i64::try_from(q).unwrap_or(if q < 0 { i64::MIN } else { i64::MAX })
    }

    /// The time of the start of field period `p` of this rate, rounded to nearest.
    pub fn time_of_field_period(self, p: i64) -> Millis {
        let n = i128::from(p) * 1000 * i128::from(self.den);
        let d = i128::from(self.num);
        let q = (2 * n + d).div_euclid(2 * d);
        Millis(i64::try_from(q).unwrap_or(if q < 0 { i64::MIN } else { i64::MAX }))
    }

    /// Field periods per second, as a rational.
    pub fn as_rational(self) -> (u32, u32) {
        (self.num, self.den)
    }

    /// The field rate of an MPEG-2 `frame_rate_code` (H.262 Table 6-4) whose pictures carry 10
    /// caption constructs per field period: codes 4 and 7 (29.97 and 59.94 Hz) and 5 and 8 (30
    /// and 60 Hz). Others (23.976, 24, 25, 50 Hz) are not output formats of the encoder.
    pub fn of_frame_rate_code(code: u8) -> Option<Self> {
        match code {
            4 | 7 => Some(Self::NTSC),
            5 | 8 => Some(Self::INTEGER),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_periods_are_exact() {
        let r = FieldRate::NTSC;
        assert_eq!(r.field_periods(Millis(0)), 0);
        // 1001 ms is exactly 60 field periods
        assert_eq!(r.field_periods(Millis(1001)), 60);
        assert_eq!(r.field_periods(Millis(1001 * 3600)), 60 * 3600);
        // 8.34 ms is half a field period: ties go up
        assert_eq!(r.field_periods(Millis(8)), 0);
        assert_eq!(r.field_periods(Millis(9)), 1);
        assert_eq!(r.field_periods(Millis(-9)), -1);
        assert_eq!(r.time_of_field_period(60), Millis(1001));
        assert_eq!(r.time_of_field_period(1), Millis(17));
        for ms in [0i64, 1, 17, 500, 33_367, 3_600_000] {
            let p = r.field_periods(Millis(ms));
            let back = r.time_of_field_period(p).0;
            assert!((back - ms).abs() <= 9, "{ms} -> {p} -> {back}");
        }
        assert_eq!(FieldRate::INTEGER.field_periods(Millis(1000)), 60);
        assert_eq!(FieldRate::of_frame_rate_code(4), Some(FieldRate::NTSC));
        assert_eq!(FieldRate::of_frame_rate_code(1), None);
    }
}
