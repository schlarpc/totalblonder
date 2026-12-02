//! The buffer model (the C++ `Vbv`), in exact integer arithmetic.
//!
//! - coded picture n enters the mux queue at `e_n = n * T` (T = frame period) and is removed by
//!   the decoder at `e_n + D`, `D = vbv_bits / max_bitrate`;
//! - `rho(t)` is the session's rate, piecewise constant, changed at a picture time;
//! - the mux drains the queue at a rate `a(t) >= rhobar(t) = max{rho(s) : t - D <= s <= t}`
//!   while data is queued;
//! - guarantee: every picture has completely left the queue by `e_n + D` (no decoder
//!   underflow), and the decoder never holds more than `max_bitrate * D = vbv_bits`.
//!
//! # Units
//!
//! A session has a constant frame rate `fps_n / fps_d`, `upf` display units per frame period
//! (2: fields of an interlaced sequence; 1: frames of a progressive one), a ceiling
//! `max_bitrate` and a buffer of `vbv_bits`. A picture's time is a whole number of display
//! units, `fps_d / (upf * fps_n)` seconds each, and D is `vbv_bits / max_bitrate` seconds. Both
//! are whole numbers of the model's time unit, the tick:
//!
//! - one tick is `1 / (fps_n * upf * max_bitrate)` seconds ([`Vbv::per_second`] ticks a second);
//! - a display unit is `fps_d * max_bitrate` ticks ([`Vbv::unit`]);
//! - D is `vbv_bits * fps_n * upf` ticks ([`Vbv::d`]).
//!
//! Amounts of data are kept in bit-ticks, bits times [`Vbv::per_second`]: a rate in bit/s times
//! an interval in ticks is a whole number of them. The model therefore never rounds; the values
//! in bits and seconds that the rate-control heuristics and the records want are conversions
//! made outside it ([`crate::approx`]). This module has no floating-point arithmetic.
//!
//! # Bounds
//!
//! Everything is a `u128`. With `fps_n`, `fps_d < 2^32` (their type), `upf <= 2`, `max_bitrate`
//! and every rate `<= 2^40` (H.262's bit_rate with its extension is 30 bits of 400 bit/s, under
//! 2^39) and `vbv_bits <= 2^33` (vbv_buffer_size with its extension is 18 bits of 16384 bits):
//!
//! - a display unit is under 2^72 ticks, a second under 2^73, D under 2^66;
//! - a time fits while it is under 2^54 display units (at 120 a second: four million years),
//!   and so does that time plus D;
//! - what is delivered over D ([`Vbv::cap`]) is under 2^106 bit-ticks;
//! - a picture of under 2^48 bits is under 2^121 bit-ticks.
//!
//! For the sessions of this project (60000/1001, two fields, 2^27 bit/s) a display unit is under
//! 2^37 ticks, a second under 2^45, and a century under 2^76. Outside the bounds the
//! operations saturate instead of wrapping (each says how), and nothing panics. One saturation
//! is exact: a delivery too large for a `u128` is larger than any queue, and
//! [`Vbv::advance`] only takes the smaller of the two.
#![deny(clippy::float_arithmetic, clippy::float_cmp)]

/// A time or an interval in ticks of `1 / (fps_n * upf * max_bitrate)` seconds.
pub type Ticks = u128;

/// An amount of data in bit-ticks: bits times the ticks of a second, which is what a rate in
/// bit/s delivers in one tick.
pub type BitTicks = u128;

/// A rate that applies from a time on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateChange {
    /// On the session's picture clock. `None`: since forever (the C++ `-1e18`), which is
    /// before every time; the entry [`Vbv::new`] makes.
    pub t: Option<Ticks>,
    /// Bit/s.
    pub rate: u64,
}

/// State of the buffer model of one session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Vbv {
    /// Ticks of one display unit: `fps_d * max_bitrate`.
    pub unit: Ticks,
    /// Ticks of one second: `fps_n * upf * max_bitrate`.
    pub per_second: Ticks,
    /// The buffer delay D: `vbv_bits * fps_n * upf` ticks.
    pub d: Ticks,
    /// The queue at time `t`, just after the last picture was added.
    pub queue: BitTicks,
    /// Time of the last picture.
    pub t: Ticks,
    /// Rate history, ascending in time. Never empty after [`Vbv::new`]. The last entry runs
    /// until forever (the C++ `1e18`).
    pub changes: Vec<RateChange>,
}

impl Vbv {
    /// The model of a session at `fps_n / fps_d` frames a second with `upf` display units per
    /// frame period, a buffer of `vbv_bits / max_bitrate` seconds and the initial rate `rate`:
    /// empty queue, at time 0, the rate in force since forever (`Vbv::init`; the C++ put the
    /// first history entry at -1e18).
    ///
    /// The products saturate (see the module's bounds). `fps_n`, `fps_d`, `upf` and
    /// `max_bitrate` are at least 1 in every session that can be opened; the model itself does
    /// not divide.
    pub fn new(
        fps_n: u32,
        fps_d: u32,
        upf: u8,
        max_bitrate: u64,
        vbv_bits: u64,
        rate: u64,
    ) -> Self {
        // frame periods a second times units a frame: display units a second, as fps_n_upf / fps_d
        let fps_n_upf = u128::from(fps_n) * u128::from(upf);
        Self {
            unit: u128::from(fps_d) * u128::from(max_bitrate),
            per_second: fps_n_upf.saturating_mul(u128::from(max_bitrate)),
            d: u128::from(vbv_bits).saturating_mul(fps_n_upf),
            queue: 0,
            t: 0,
            changes: vec![RateChange { t: None, rate }],
        }
    }

    /// The time of a picture `units` display units after the session's first picture
    /// (saturates).
    pub fn ticks(&self, units: u64) -> Ticks {
        u128::from(units).saturating_mul(self.unit)
    }

    /// The current rate.
    pub fn rate(&self) -> u64 {
        self.changes.last().map_or(0, |c| c.rate)
    }

    /// Change the rate at time `at` (no entry when the rate is unchanged; an entry at or after
    /// `at` is overwritten).
    pub fn set_rate(&mut self, at: Ticks, rate: u64) {
        match self.changes.last_mut() {
            Some(last) if rate != last.rate => {
                // (`None`, since forever, is before every `at`)
                if last.t >= Some(at) {
                    last.rate = rate;
                } else {
                    self.changes.push(RateChange { t: Some(at), rate });
                }
            }
            Some(_) => {}
            None => self.changes.push(RateChange { t: Some(at), rate }),
        }
    }

    /// `rhobar` at time `x`, from the history known now: the largest rate of the entries that
    /// began at or before `x` and whose successor began after `x - D` (the last entry has
    /// none: it runs until forever).
    pub fn rbar(&self, x: Ticks) -> u64 {
        let mut m = 0;
        for (i, c) in self.changes.iter().enumerate() {
            let began = c.t.is_none_or(|t| t <= x);
            let reaches = match self.changes.get(i + 1) {
                // until forever
                None => true,
                Some(n) => n.t.is_some_and(|end| end.saturating_add(self.d) > x),
            };
            // std::max(m, r): r only when m < r.
            if began && reaches && m < c.rate {
                m = c.rate;
            }
        }
        m
    }

    /// `rhobar` at the middle of `[lo, hi]` (`lo <= hi`).
    ///
    /// The C++ evaluated `rbar(0.5 * (lo + hi))`. The middle may fall between two ticks, but
    /// [`Vbv::rbar`] compares its argument only with whole numbers of ticks `y` (a change time,
    /// a change time plus D), and for those `y <= (lo + hi) / 2` exactly when
    /// `y <= floor((lo + hi) / 2)`, and `y > (lo + hi) / 2` exactly when
    /// `y > floor((lo + hi) / 2)`: the value at the middle is the value at the tick at or below
    /// it.
    ///
    /// When no change time and no change time plus D lies strictly inside `(lo, hi)`, as for
    /// the pieces [`Vbv::delivered`] sums, neither comparison changes anywhere inside: an entry
    /// counts at the middle exactly when it began at or before `lo` and its successor began at
    /// or after `hi - D`. The value is then `rhobar` on the whole open interval, the maximum of
    /// the rates in force over it.
    fn rbar_mid(&self, lo: Ticks, hi: Ticks) -> u64 {
        self.rbar(lo + hi.saturating_sub(lo) / 2)
    }

    /// Integral of `rhobar` over `[a, b]`: what the mux is assumed to deliver (saturates).
    ///
    /// The C++ (`gint`) collects the breakpoints `a`, `b`, every change time and every change
    /// time plus D strictly inside `(a, b)`, sorts them and sums `rbar(midpoint) * width` from
    /// left to right. The change times ascend strictly and so do the times plus D, so both
    /// lists of interior points are already sorted and a merge yields the sorted sequence
    /// without allocating.
    ///
    /// With `a > b` the result is `rbar` at the middle of `[b, a]` times `a - b`, whatever
    /// changes lie in between (the C++ sorts `{b, a}` and looks for points strictly inside
    /// `(a, b)`, of which there are none).
    pub fn delivered(&self, a: Ticks, b: Ticks) -> BitTicks {
        if a > b {
            return u128::from(self.rbar_mid(b, a)).saturating_mul(a - b);
        }
        let d = self.d;
        let inside = move |x: &Ticks| *x > a && *x < b;
        let mut starts = self
            .changes
            .iter()
            .filter_map(|c| c.t)
            .filter(inside)
            .peekable();
        let mut ends = self
            .changes
            .iter()
            .filter_map(move |c| c.t.map(|t| t.saturating_add(d)))
            .filter(inside)
            .peekable();
        let interior = std::iter::from_fn(|| match (starts.peek(), ends.peek()) {
            (Some(s), Some(e)) if e < s => ends.next(),
            (Some(_), _) => starts.next(),
            (None, _) => ends.next(),
        });
        let mut s: BitTicks = 0;
        let mut lo = a;
        for hi in interior.chain(std::iter::once(b)) {
            // (the points ascend because the history does; were it made not to, a piece that
            // runs backwards counts as empty)
            let width = hi.saturating_sub(lo);
            let piece = u128::from(self.rbar_mid(lo, hi)).saturating_mul(width);
            s = s.saturating_add(piece);
            lo = hi;
        }
        s
    }

    /// Advance to the time of the next picture and drop history older than D. Returns the queue
    /// before the picture is added.
    pub fn advance(&mut self, t: Ticks) -> BitTicks {
        let delivered = self.delivered(self.t, t);
        // max(0, queue - delivered); a saturated `delivered` is larger than any queue
        self.queue = self.queue.saturating_sub(delivered);
        self.t = t;
        let d = self.d;
        // Keep the newest entry that started at or before t - D and everything after it.
        let old = self
            .changes
            .iter()
            .skip(1)
            .take_while(|c| c.t.is_none_or(|ct| ct.saturating_add(d) < t))
            .count();
        self.changes.drain(..old);
        self.queue
    }

    /// What can be delivered in the next D (saturates).
    pub fn cap(&self) -> BitTicks {
        self.delivered(self.t, self.t.saturating_add(self.d))
    }

    /// `cap() - queue`: how large the next picture may be. Negative when the queue holds more
    /// than can be delivered in D. (Each of the two saturates at `i128::MAX`.)
    pub fn room(&self) -> i128 {
        let signed = |x: u128| i128::try_from(x).unwrap_or(i128::MAX);
        signed(self.cap()) - signed(self.queue)
    }

    /// Add a coded picture of `bits` (saturates).
    pub fn add(&mut self, bits: u64) {
        self.queue = self
            .queue
            .saturating_add(u128::from(bits).saturating_mul(self.per_second));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The C++ `gint` as written: a vector of breakpoints, sorted, summed left to right, the
    /// rate of each piece the one of the tick at or below its middle.
    fn gint_sorted(v: &Vbv, a: Ticks, b: Ticks) -> BitTicks {
        let mut bp = vec![a, b];
        for c in &v.changes {
            let Some(t) = c.t else { continue };
            if t > a && t < b {
                bp.push(t);
            }
            if t + v.d > a && t + v.d < b {
                bp.push(t + v.d);
            }
        }
        bp.sort_unstable();
        let mut s = 0;
        for w in bp.windows(2) {
            s += u128::from(v.rbar(w[0] + (w[1] - w[0]) / 2)) * (w[1] - w[0]);
        }
        s
    }

    /// `rhobar` over the open interval `(lo, hi)` when no breakpoint lies strictly inside: the
    /// largest rate of the entries that began at or before `lo` and whose successor began at or
    /// after `hi - D`.
    fn rbar_over(v: &Vbv, lo: Ticks, hi: Ticks) -> u64 {
        let mut m = 0;
        for (i, c) in v.changes.iter().enumerate() {
            let began = c.t.is_none_or(|t| t <= lo);
            let reaches = match v.changes.get(i + 1) {
                None => true,
                Some(n) => n.t.is_some_and(|end| end + v.d >= hi),
            };
            if began && reaches {
                m = m.max(c.rate);
            }
        }
        m
    }

    /// A fixed xorshift sequence.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        /// A value in `0..n`.
        fn below(&mut self, n: u128) -> u128 {
            u128::from(self.next() >> 11) % n.max(1)
        }
        /// A rate from 100 kbit/s to 10.1 Mbit/s.
        fn rate(&mut self) -> u64 {
            100_000 + self.next() % 10_000_000
        }
    }

    /// Random walks over the model: rate changes at picture times, pictures of random size.
    /// The callback gets the model, the generator and the next picture's time.
    fn walks(mut f: impl FnMut(&mut Vbv, &mut Rng, Ticks)) {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for walk in 0..64 {
            let (fps_n, fps_d, upf) =
                [(25, 1, 1), (30000, 1001, 2), (60000, 1001, 1), (5, 1, 1)][walk % 4];
            let max = 10_100_000;
            // D from 0.1 to 1.1 s
            let vbv_bits = max / 10 + rng.next() % max;
            let mut v = Vbv::new(fps_n, fps_d, upf, max, vbv_bits, rng.rate());
            for n in 0..300 {
                let t = v.ticks(n * u64::from(upf));
                f(&mut v, &mut rng, t);
            }
        }
    }

    #[test]
    fn units() {
        // 30000/1001 interlaced, 15 Mbit/s ceiling, the Main level buffer.
        let v = Vbv::new(30000, 1001, 2, 15_000_000, 1_835_008, 4_000_000);
        assert_eq!(v.unit, 1001 * 15_000_000);
        assert_eq!(v.per_second, 60000 * 15_000_000);
        assert_eq!(v.d, 1_835_008 * 60000);
        // 60000 fields are 1001 seconds
        assert_eq!(v.ticks(60000), 1001 * v.per_second);
        // D seconds times the ceiling is the buffer
        assert_eq!(u128::from(15_000_000u64) * v.d, 1_835_008 * v.per_second);
        assert_eq!(
            v.changes,
            [RateChange {
                t: None,
                rate: 4_000_000
            }]
        );
        assert_eq!((v.queue, v.t), (0, 0));
    }

    #[test]
    fn selftest_rate_decrease() {
        // D = 0.5 s; one display unit is 1/20 s.
        let mut v = Vbv::new(20, 1, 1, 8_000_000, 4_000_000, 8_000_000);
        let ps = v.per_second;
        let bits = |x: BitTicks| (x / ps, x % ps);
        v.advance(v.ticks(20));
        v.set_rate(v.ticks(20), 4_000_000);
        let c0 = bits(v.cap());
        v.advance(v.ticks(25));
        let c1 = bits(v.cap());
        v.advance(v.ticks(32));
        let c2 = bits(v.cap());
        // the old rate counts for D after the change: 8e6 * 0.5; 8e6 * 0.25 + 4e6 * 0.25; 4e6 * 0.5
        assert_eq!(c0, (4_000_000, 0));
        assert_eq!(c1, (3_000_000, 0));
        assert_eq!(c2, (2_000_000, 0));
    }

    #[test]
    fn the_opening_rate_counts_for_the_first_d() {
        // A change with the first picture: the rate since forever still counts until D.
        let mut v = Vbv::new(20, 1, 1, 8_000_000, 4_000_000, 8_000_000);
        v.advance(0);
        v.set_rate(0, 2_000_000);
        assert_eq!(v.changes.len(), 2);
        assert_eq!(v.rbar(0), 8_000_000);
        assert_eq!(v.rbar(v.d - 1), 8_000_000);
        assert_eq!(v.rbar(v.d), 2_000_000);
        assert_eq!(v.cap(), 8_000_000 * v.d);
        // one unit before D has passed the entry is still there; at D it is not yet dropped
        // (it ended exactly D ago), one unit later it is
        v.advance(v.ticks(9));
        assert_eq!(v.changes.len(), 2);
        v.advance(v.ticks(10));
        assert_eq!(v.ticks(10), v.d);
        assert_eq!(v.changes.len(), 2);
        v.advance(v.ticks(11));
        assert_eq!(
            v.changes,
            [RateChange {
                t: Some(0),
                rate: 2_000_000
            }]
        );
    }

    #[test]
    fn set_rate_overwrites_or_appends() {
        let mut v = Vbv::new(1, 1, 2, 1_000_000, 500_000, 1_000_000);
        let (one, half) = (v.ticks(2), v.ticks(1));
        v.set_rate(one, 1_000_000);
        assert_eq!(v.changes.len(), 1);
        v.set_rate(one, 2_000_000);
        assert_eq!(v.changes.len(), 2);
        v.set_rate(one, 3_000_000);
        assert_eq!(
            v.changes[1],
            RateChange {
                t: Some(one),
                rate: 3_000_000
            }
        );
        v.set_rate(half, 4_000_000);
        assert_eq!(v.changes.len(), 2);
        assert_eq!(v.changes[1].t, Some(one));
        assert_eq!(v.rate(), 4_000_000);
    }

    #[test]
    fn delivered_backwards_is_one_piece() {
        let mut v = Vbv::new(20, 1, 1, 8_000_000, 4_000_000, 8_000_000);
        v.set_rate(v.ticks(4), 1_000_000);
        v.set_rate(v.ticks(30), 3_000_000);
        // the middle of [0, 60 units] is unit 30: the rates in force over the D before it are
        // 1e6 and (from this tick on) 3e6
        let (a, b) = (v.ticks(60), 0);
        assert_eq!(v.delivered(a, b), 3_000_000 * (a - b));
        // one tick less and the middle falls half a tick before the change: the tick below
        let a = a - 1;
        assert_eq!(v.delivered(a, b), 1_000_000 * (a - b));
        // and going back takes from the queue like going on
        v.add(1_000_000);
        v.advance(v.ticks(60));
        let q = v.queue;
        v.add(4_000_000);
        v.advance(v.ticks(59));
        assert_eq!(v.t, v.ticks(59));
        assert_eq!(v.queue, q + 4_000_000 * v.per_second - 3_000_000 * v.unit);
    }

    #[test]
    fn saturation() {
        // Far outside the bounds: nothing wraps or panics.
        let mut v = Vbv::new(u32::MAX, u32::MAX, 255, u64::MAX, u64::MAX, u64::MAX);
        v.add(u64::MAX);
        assert_eq!(v.queue, u128::MAX);
        let mut v = Vbv {
            unit: u128::MAX,
            per_second: u128::MAX,
            d: u128::MAX,
            queue: 0,
            t: 0,
            changes: vec![RateChange {
                t: None,
                rate: u64::MAX,
            }],
        };
        v.add(u64::MAX);
        assert_eq!(v.queue, u128::MAX);
        assert_eq!(v.cap(), u128::MAX);
        assert_eq!(v.room(), 0);
        v.set_rate(v.ticks(u64::MAX), 1);
        assert_eq!(v.advance(v.ticks(u64::MAX)), 0);
        // a delivery too large to count empties the queue, as the true one would
        let mut v = Vbv::new(60000, 1001, 2, 1 << 40, 1 << 33, 1 << 40);
        v.add(1 << 40);
        assert_eq!(v.delivered(0, u128::MAX), u128::MAX);
        assert_eq!(v.advance(u128::MAX), 0);
    }

    #[test]
    fn delivered_equals_sorted_breakpoints() {
        walks(|v, rng, t| {
            if rng.next().is_multiple_of(5) {
                v.set_rate(t, rng.rate());
            }
            let two = 2 * v.per_second;
            let a = t.saturating_sub(rng.below(two));
            let b = t + rng.below(two);
            assert_eq!(v.delivered(a, b), gint_sorted(v, a, b));
            assert_eq!(v.cap(), gint_sorted(v, v.t, v.t + v.d));
            v.advance(t);
        });
    }

    /// On the pieces `delivered` sums, the rate at the middle is the rate over the piece.
    #[test]
    fn a_piece_has_one_rate() {
        walks(|v, rng, t| {
            if rng.next().is_multiple_of(3) {
                v.set_rate(t, rng.rate());
            }
            v.advance(t);
            let two = 2 * v.per_second;
            let a = t.saturating_sub(rng.below(two));
            let b = t + rng.below(two);
            let mut bp = vec![a, b];
            for c in v.changes.iter().filter_map(|c| c.t) {
                bp.extend([c, c + v.d].into_iter().filter(|x| *x > a && *x < b));
            }
            bp.sort_unstable();
            let mut sum = 0;
            for w in bp.windows(2).filter(|w| w[0] < w[1]) {
                let r = rbar_over(v, w[0], w[1]);
                assert_eq!(v.rbar_mid(w[0], w[1]), r);
                // every tick strictly inside, and the first (a change takes effect at its tick)
                assert_eq!(v.rbar(w[0]), r);
                assert_eq!(v.rbar(w[1] - 1), r);
                assert_eq!(v.rbar(w[0] + rng.below(w[1] - w[0])), r);
                sum += u128::from(r) * (w[1] - w[0]);
            }
            assert_eq!(v.delivered(a, b), sum);
        });
    }

    #[test]
    fn rbar_is_max_of_last_d() {
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        for _ in 0..64 {
            let max = 10_100_000;
            let vbv_bits = max / 10 + rng.next() % max;
            // a frame period from 0.02 to 0.22 s
            let fps_d = 20 + u32::try_from(rng.next() % 200).unwrap_or(0);
            let mut v = Vbv::new(1000, fps_d, 1, max, vbv_bits, rng.rate());
            // The whole history, never pruned.
            let mut log = v.changes.clone();
            for n in 0..300 {
                let t = v.ticks(n);
                if rng.next().is_multiple_of(4) {
                    let r = rng.rate();
                    v.set_rate(t, r);
                    if log.last().is_some_and(|l| l.rate == r) {
                    } else if let Some(last) = log.last_mut().filter(|l| l.t >= Some(t)) {
                        last.rate = r;
                    } else {
                        log.push(RateChange {
                            t: Some(t),
                            rate: r,
                        });
                    }
                }
                v.advance(t);
                assert!(v.changes.iter().all(|c| log.contains(c)));
                let x = t + rng.below(v.d);
                // The rates in force somewhere in (x - D, x].
                let mut want = 0;
                for (i, c) in log.iter().enumerate() {
                    let began = c.t.is_none_or(|ct| ct <= x);
                    let reaches = log
                        .get(i + 1)
                        .is_none_or(|n| n.t.is_some_and(|end| end + v.d > x));
                    if began && reaches {
                        want = want.max(c.rate);
                    }
                }
                assert_eq!(v.rbar(x), want);
            }
        }
    }

    #[test]
    fn delivered_is_additive() {
        walks(|v, rng, t| {
            if rng.next().is_multiple_of(4) {
                v.set_rate(t, rng.rate());
            }
            v.advance(t);
            let two = 2 * v.per_second;
            let a = t.saturating_sub(rng.below(two / 2));
            let m = a + rng.below(two);
            let b = m + rng.below(two);
            assert_eq!(v.delivered(a, b), v.delivered(a, m) + v.delivered(m, b));
        });
    }

    #[test]
    fn queue_never_negative() {
        walks(|v, rng, t| {
            if rng.next().is_multiple_of(6) {
                v.set_rate(t, rng.rate());
            }
            let before = v.advance(t);
            assert_eq!(before, v.queue);
            // up to 1.2 times the room, in whole bits
            let room = u128::try_from(v.room().max(0)).unwrap_or(0) / v.per_second;
            let bits = u64::try_from((room * 6 / 5 * rng.below(1 << 20)) >> 20).unwrap_or(0);
            let q = v.queue;
            v.add(bits);
            assert_eq!(v.queue, q + u128::from(bits) * v.per_second);
        });
    }
}
