//! The numbers a playlist gives, validated once where they are read.
//!
//! Everything in a playlist comes from the origin, which may be hostile. A bare `f64` can be
//! NaN, negative, infinite or `1e300`, and each of those breaks some later step: NaN passes
//! through `clamp` and through every comparison, and `Duration::from_secs_f64` panics on all
//! four. So a time in seconds is one of two types, made only by constructors that refuse or
//! clamp such values, and whoever holds one needs no check of its own:
//!
//! - [`Seconds`]: finite, from zero to a day. Durations of segments and parts, waits.
//! - [`PositiveSeconds`]: finite, from a millisecond to an hour. Target durations and
//!   hold-backs, which are divided by, multiplied and waited for.

use std::time::Duration;

/// A time span in seconds: finite, `0 ..= `[`Seconds::MAX`].
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Default)]
pub struct Seconds(f64);

impl Seconds {
    /// No time.
    pub const ZERO: Seconds = Seconds(0.0);

    /// The longest span: a day. Longer ones are taken as this.
    pub const MAX: f64 = 86_400.0;

    /// `x` seconds; `None` for NaN, an infinity or a negative number. A span longer than
    /// [`Seconds::MAX`] is cut to it.
    pub fn new(x: f64) -> Option<Self> {
        (x.is_finite() && x >= 0.0).then(|| Seconds(x.min(Self::MAX)))
    }

    /// `x` seconds, where anything that is not a span (NaN, an infinity, a negative number)
    /// is no time at all. For waits computed from clocks, where "already past" means "now".
    pub fn clamped(x: f64) -> Self {
        Self::new(x).unwrap_or(Self::ZERO)
    }

    /// A decimal number of seconds, as playlists write them.
    pub fn parse(s: &str) -> Option<Self> {
        Self::new(s.trim().parse().ok()?)
    }

    /// The seconds.
    pub fn get(self) -> f64 {
        self.0
    }

    /// As a [`Duration`]. Cannot fail: the value is finite and within a day.
    pub fn to_duration(self) -> Duration {
        Duration::try_from_secs_f64(self.0).unwrap_or(Duration::ZERO)
    }
}

/// A time span in seconds that is more than nothing: finite,
/// [`PositiveSeconds::MIN`]` ..= `[`PositiveSeconds::MAX`].
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct PositiveSeconds(f64);

impl PositiveSeconds {
    /// The shortest span: a millisecond. Shorter positive ones are taken as this.
    pub const MIN: f64 = 0.001;

    /// The longest span: an hour. Longer ones are taken as this.
    pub const MAX: f64 = 3600.0;

    /// One second.
    pub const ONE: PositiveSeconds = PositiveSeconds(1.0);

    /// `x` seconds; `None` for NaN, an infinity, zero or a negative number. A span outside
    /// [`PositiveSeconds::MIN`]` ..= `[`PositiveSeconds::MAX`] is moved to the nearer end.
    pub fn new(x: f64) -> Option<Self> {
        (x.is_finite() && x > 0.0).then(|| PositiveSeconds(x.clamp(Self::MIN, Self::MAX)))
    }

    /// A decimal number of seconds, as playlists write them.
    pub fn parse(s: &str) -> Option<Self> {
        Self::new(s.trim().parse().ok()?)
    }

    /// The seconds.
    pub fn get(self) -> f64 {
        self.0
    }

    /// `k` times this span, within the same limits; this span itself when `k` is not a
    /// positive number.
    pub fn times(self, k: f64) -> Self {
        Self::new(self.0 * k).unwrap_or(self)
    }

    /// As a [`Duration`]. Cannot fail: the value is finite and within an hour.
    pub fn to_duration(self) -> Duration {
        Duration::try_from_secs_f64(self.0).unwrap_or(Duration::ZERO)
    }
}

impl From<PositiveSeconds> for Seconds {
    fn from(p: PositiveSeconds) -> Seconds {
        Seconds(p.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a hostile playlist writes where a number of seconds belongs.
    const HOSTILE: [&str; 9] = [
        "NaN", "nan", "inf", "-inf", "infinity", "-1", "-0.5", "-1e300", "abc",
    ];

    #[test]
    fn seconds_are_finite_and_within_a_day() {
        for s in HOSTILE {
            assert_eq!(Seconds::parse(s), None, "{s}");
        }
        assert_eq!(Seconds::parse("0").map(Seconds::get), Some(0.0));
        assert_eq!(Seconds::parse(" 4.00008 ").map(Seconds::get), Some(4.00008));
        for s in ["1e300", "1000000", "1.7976931348623157e308"] {
            let x = Seconds::parse(s).unwrap();
            assert_eq!(x.get(), Seconds::MAX, "{s}");
            assert_eq!(x.to_duration(), Duration::from_secs(86_400));
        }
        assert_eq!(Seconds::clamped(f64::NAN), Seconds::ZERO);
        assert_eq!(Seconds::clamped(-3.0), Seconds::ZERO);
        assert_eq!(Seconds::clamped(f64::INFINITY), Seconds::ZERO);
        assert_eq!(
            Seconds::clamped(2.5).to_duration(),
            Duration::from_millis(2500)
        );
    }

    #[test]
    fn positive_seconds_are_never_zero_and_within_an_hour() {
        for s in HOSTILE.iter().chain(&["0", "-0", "0.0"]) {
            assert_eq!(PositiveSeconds::parse(s), None, "{s}");
        }
        assert_eq!(
            PositiveSeconds::parse("1e-300").map(|x| x.get()),
            Some(0.001)
        );
        assert_eq!(
            PositiveSeconds::parse("1e300").map(|x| x.get()),
            Some(3600.0)
        );
        assert_eq!(
            PositiveSeconds::parse("1000000").map(|x| x.get()),
            Some(3600.0)
        );
        let t = PositiveSeconds::parse("6").unwrap();
        assert_eq!(t.times(3.0).get(), 18.0);
        assert_eq!(t.times(1e300).get(), 3600.0);
        assert_eq!(t.times(f64::NAN), t);
        assert_eq!(t.times(-1.0), t);
        assert_eq!(t.to_duration(), Duration::from_secs(6));
    }
}
