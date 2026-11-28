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
//!
//! The integers are treated the same way. A media sequence number is a [`Msn`] and a byte
//! range to request is a [`ByteSpan`]; both keep their values far enough from `u64::MAX`
//! that the sums made from them (the next segment, the last byte of a range) cannot
//! overflow, and the arithmetic is theirs alone.

use std::fmt;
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

/// A media sequence number (RFC 8216bis §4.4.3.2): `0 ..= `[`Msn::MAX`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Msn(u64);

impl Msn {
    /// The largest number: 2⁶². A playlist that numbers a segment beyond it is refused, so
    /// counting on from any number a playlist gave cannot overflow.
    pub const MAX: u64 = 1 << 62;

    /// The last number.
    pub const LAST: Msn = Msn(Self::MAX);

    /// Number `n`; `None` beyond [`Msn::MAX`].
    pub fn new(n: u64) -> Option<Self> {
        (n <= Self::MAX).then_some(Msn(n))
    }

    /// The number.
    pub fn get(self) -> u64 {
        self.0
    }

    /// The number `n` segments later; `None` beyond [`Msn::MAX`].
    pub fn plus(self, n: usize) -> Option<Self> {
        Self::new(self.0.checked_add(u64::try_from(n).ok()?)?)
    }

    /// The number of the next segment. The last number is its own successor.
    pub fn next(self) -> Self {
        self.plus(1).unwrap_or(self)
    }

    /// Whether this is the segment right after `prev`.
    pub fn follows(self, prev: Msn) -> bool {
        prev.0.checked_add(1) == Some(self.0)
    }

    /// How many segments after `first` this one is; `None` when it is before `first`.
    pub fn index_from(self, first: Msn) -> Option<usize> {
        usize::try_from(self.0.checked_sub(first.0)?).ok()
    }
}

impl fmt::Display for Msn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// The bytes of a resource to request: from `start`, for `len` bytes or to the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteSpan {
    start: u64,
    len: Option<std::num::NonZeroU64>,
}

impl ByteSpan {
    /// The largest start and the largest length: 2⁶². Their sum fits a `u64`.
    pub const LIMIT: u64 = 1 << 62;

    /// `len` bytes from `start`; to the end of the resource when `len` is `None` or zero.
    /// A start or a length beyond [`ByteSpan::LIMIT`] is cut to it.
    pub fn new(start: u64, len: Option<u64>) -> Self {
        ByteSpan {
            start: start.min(Self::LIMIT),
            len: len.and_then(|n| std::num::NonZeroU64::new(n.min(Self::LIMIT))),
        }
    }

    /// The first byte.
    pub fn start(self) -> u64 {
        self.start
    }

    /// The length; `None` to the end of the resource.
    pub fn length(self) -> Option<u64> {
        self.len.map(std::num::NonZeroU64::get)
    }

    /// Whether the span runs to the end of the resource (it is never empty).
    pub fn is_open(self) -> bool {
        self.len.is_none()
    }

    /// The last byte; `None` to the end of the resource.
    pub fn last(self) -> Option<u64> {
        // start ≤ 2⁶² and 1 ≤ len ≤ 2⁶²: no overflow, no underflow
        self.len.map(|n| self.start + (n.get() - 1))
    }

    /// The byte after `received` bytes from the start, where a range without an offset
    /// continues (RFC 8216bis §4.4.4.2).
    pub fn end_after(self, received: u64) -> u64 {
        self.start.saturating_add(received).min(Self::LIMIT)
    }

    /// The value of the `Range` request header (RFC 9110 §14.1.2).
    pub fn header(self) -> String {
        match self.last() {
            Some(last) => format!("bytes={}-{last}", self.start),
            None => format!("bytes={}-", self.start),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_sequence_numbers_do_not_overflow() {
        assert_eq!(Msn::new(u64::MAX), None);
        assert_eq!(Msn::new(Msn::MAX + 1), None);
        let last = Msn::new(Msn::MAX).unwrap();
        assert_eq!(last.plus(1), None);
        assert_eq!(last.next(), last);
        assert_eq!(last.plus(usize::MAX), None);
        let a = Msn::new(7).unwrap();
        assert_eq!(a.next().get(), 8);
        assert!(a.next().follows(a) && !a.follows(a) && !a.follows(a.next()));
        assert!(!Msn::default().follows(last));
        assert_eq!(a.plus(3).unwrap().index_from(a), Some(3));
        assert_eq!(a.index_from(a.next()), None);
        assert_eq!(a.to_string(), "7");
    }

    #[test]
    fn byte_spans_do_not_overflow() {
        let s = ByteSpan::new(100, Some(50));
        assert_eq!(
            (s.start(), s.length(), s.last()),
            (100, Some(50), Some(149))
        );
        assert_eq!(s.header(), "bytes=100-149");
        assert_eq!(s.end_after(50), 150);
        assert_eq!(ByteSpan::new(4600, None).header(), "bytes=4600-");
        assert!(
            ByteSpan::new(0, Some(0)).is_open(),
            "no bytes means to the end"
        );
        // `start + n - 1` overflowed here
        let s = ByteSpan::new(u64::MAX, Some(u64::MAX));
        assert_eq!(s.start(), ByteSpan::LIMIT);
        assert_eq!(s.last(), Some(2 * ByteSpan::LIMIT - 1));
        assert_eq!(s.header(), "bytes=4611686018427387904-9223372036854775807");
        assert_eq!(s.end_after(u64::MAX), ByteSpan::LIMIT);
        assert_eq!(
            ByteSpan::new(u64::MAX, Some(2)).last(),
            Some(ByteSpan::LIMIT + 1)
        );
    }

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
