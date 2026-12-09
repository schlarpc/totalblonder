//! Frame-rate conversion as a cadence of display units (docs/SPEC.md §5.4, "Frame-rate
//! conversion"): how many display units of a program each picture of a source at another
//! rate is shown for, from the exact rates.
//!
//! # The form
//!
//! A program shows *display units*: the fields of an interlaced program (59.94 a second at
//! 480i and 1080i), the frames of a progressive one (59.94 at 720p, 29.97 at 1080p). A source
//! gives *source units*: its frames, or the fields of an interlaced source taken one by one.
//! With `R = (display units a second) / (source units a second)`, an exact rational `a / b`,
//! source unit `k` is shown for
//!
//! ```text
//! units(k) = ⌊((k + 1)·a + p) / b⌋ − ⌊(k·a + p) / b⌋
//! ```
//!
//! display units, from display unit `start + ⌊(k·a + p) / b⌋ − ⌊p / b⌋`, where `p / b` is the
//! phase φ. [`Dda`] computes it as a Bresenham accumulator in whole numbers: no unit is lost
//! or gained however long it runs (the sum over `n` source units is exactly
//! `⌊(n·a + p) / b⌋ − ⌊p / b⌋`), and every source unit is shown for `⌊R⌋` or `⌈R⌉` units.
//! On an interlaced program a picture that starts on an even unit of the program's grid starts
//! with the program's first field (the top field), and a picture of an odd number of fields
//! makes the next one start with the other field.
//!
//! | Source | Program | R | Shown for |
//! |---|---|---|---|
//! | 23.976p | 480i, 1080i (fields) | 5/2 | 2, 3, 2, 3: 3:2 pulldown |
//! | 24p | 480i, 1080i | 2500/1001 = 2.4975 | 2 and 3, a 3:2 that shifts every 20 s |
//! | 25p | 480i, 1080i | 2400/1001 = 2.3976 | 2 and 3: 398 threes in 1001 pictures (2,3,2,3,2 has 400) |
//! | 29.97p | 480i, 1080i | 2 | 2 |
//! | 30p | 480i, 1080i | 2000/1001 = 1.998 | 2, and 1 twice every 1001 pictures (every 16.7 s) |
//! | 50i, fields | 480i, 1080i | 1200/1001 = 1.1988 | 1 and 2 |
//! | 59.94p | 480i, 1080i | 1 | 1 (each field another instant) |
//! | 23.976p | 720p (frames) | 5/2 | 2, 3 |
//! | 25p | 720p | 2400/1001 | 2 and 3 |
//! | 50p, or 50i bobbed | 720p | 1200/1001 | 1 and 2 |
//! | 60p | 720p | 1000/1001 | 1, and 0 (a picture left out) once every 1001 |
//! | 25p | 1080p29.97 | 1200/1001 | 1 and 2 (a frame period is the unit) |
//!
//! # How a cadence is expressed ([`plan`])
//!
//! - **Soft**: every coded picture is one source picture, and says how long it is shown
//!   (MPEG-2 progressive_frame 1 with repeat_first_field and top_field_first, H.262 §6.3.10
//!   and §7.12; H.264 pic_struct, Table D-1). Possible when the source unit is a
//!   progressive frame, the program's sequence may repeat a field or a frame (H.262 Table 8-7;
//!   the program's `film` switch), and every source unit is shown for what one picture can
//!   say: 2 or 3 fields of an interlaced program, 1, 2 or 3 frames of a progressive one.
//! - **Hard**: the program's frames are made from the cadence: each frame of an interlaced
//!   program takes each of its fields from the source unit the cadence shows there (a frame of
//!   one instant, or fields of two instants woven), and a frame shown again is coded again.
//!   That is what remains when a source unit is shown for a single field (`R < 2`: 30p, 50p,
//!   59.94p into 480i), for an interlaced source, and when the program does not use the flags.
//!
//! An interlaced source is taken field by field ([`SourceUnit::Field`]) unless it is at the
//! program's own frame rate on an interlaced program: then its frames go through whole (R = 2
//! fields a frame), and its fields stay on their own parity. A field shown on the field of the
//! other parity is resampled to the other lattice (the converter's polyphase filter at half a
//! field line's offset: `tb_convert`, the row lattices `Rows::Top` and `Rows::Bottom`).
//!
//! # Locked to the input ([`Track`])
//!
//! The rates are the nominal ones, but the source's pictures come at the times the timeline's
//! map gives them, which follow the producer's clock (`[input] clock = "follow"`) or the
//! output's (`"lock"`), and which jump at a discontinuity. A [`Track`] keeps the cadence's
//! phase on those times:
//!
//! - the first picture anchors it: it is shown from the display unit nearest to its time, so
//!   that pictures are within half a unit of their sound, as the map placed both (on an
//!   interlaced program, for an even R such as 29.97p, from the first field of the frame
//!   nearer), and the others follow the cadence exactly from there;
//! - the drift between where the cadence puts the pictures and their mapped times is filtered
//!   (jitter of a few milliseconds is ignored) and kept within three quarters of a slip: when
//!   it is more, the phase moves by one display unit (one picture shown for one unit more or
//!   less; a whole picture, R units, when R is a whole number, so that the fields keep their
//!   parity). With `clock = "lock"` the map has the output's rate and this never happens
//!   between the map's own moves; with `"follow"` it happens as often as the producer's clock
//!   is off by a unit (100 ppm: every 167 s);
//! - pictures missing from a run (the decoder or the source dropped them) are skipped in the
//!   cadence: the picture before is shown for their units, and the phase is kept;
//! - anything else that does not fit (a discontinuity, the loop of a file input, a new session
//!   of the map, a change of rate) anchors the cadence anew where the next picture is.
//!
//! The source's rate is the one its bitstream gives, unless the pictures come at another
//! (a soft-telecined stream says 29.97 and gives 23.976): after eight intervals the measured
//! interval decides, snapped to the nearest standard rate within 1 % ([`STANDARD_RATES`]), and a
//! source at no standard rate, or with no rate at all, is not regularized ([`Placed::Raw`]).
//!
//! Arithmetic: whole numbers only (`u64`, `i128` intermediates); times are 27 MHz ticks.

use crate::HZ;

/// An exact rate: `num / den` per second.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Rate {
    /// Numerator.
    pub num: u32,
    /// Denominator.
    pub den: u32,
}

impl Rate {
    /// `num / den` per second.
    pub const fn new(num: u32, den: u32) -> Self {
        Self { num, den }
    }

    /// Twice the rate (the fields of an interlaced source).
    pub fn doubled(self) -> Self {
        if self.den.is_multiple_of(2) {
            Self::new(self.num, self.den / 2)
        } else {
            Self::new(self.num.saturating_mul(2), self.den)
        }
    }

    /// The period in 27 MHz ticks as a fraction in lowest terms `(num, den)`; `None` for a
    /// zero rate.
    pub fn period27(self) -> Option<(u64, u64)> {
        if self.num == 0 || self.den == 0 {
            return None;
        }
        let n = HZ as u64 * u64::from(self.den);
        let d = u64::from(self.num);
        let g = gcd(n, d);
        Some((n / g, d / g))
    }

    /// The same rate as `other` (as numbers, whatever the terms).
    pub fn same(self, other: Rate) -> bool {
        u64::from(self.num) * u64::from(other.den) == u64::from(other.num) * u64::from(self.den)
    }
}

/// The rates a measured source rate snaps to (frames a second): film, PAL, NTSC and their
/// doubles.
pub const STANDARD_RATES: [Rate; 8] = [
    Rate::new(24_000, 1001),
    Rate::new(24, 1),
    Rate::new(25, 1),
    Rate::new(30_000, 1001),
    Rate::new(30, 1),
    Rate::new(50, 1),
    Rate::new(60_000, 1001),
    Rate::new(60, 1),
];

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a.max(1)
}

/// `R`: display units per source unit, `a / b` in lowest terms (`a`, `b` ≥ 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Ratio {
    /// Numerator.
    pub a: u64,
    /// Denominator.
    pub b: u64,
}

impl Ratio {
    /// Display units per source unit when display units come at `units` a second and source
    /// units at `src`; `None` for a zero rate.
    pub fn of(units: Rate, src: Rate) -> Option<Ratio> {
        let a = u64::from(units.num) * u64::from(src.den);
        let b = u64::from(units.den) * u64::from(src.num);
        if a == 0 || b == 0 {
            return None;
        }
        let g = gcd(a, b);
        Some(Ratio { a: a / g, b: b / g })
    }

    /// `⌊R⌋`: the fewest units a source unit is shown for.
    pub const fn floor(self) -> u64 {
        self.a / self.b
    }

    /// `⌈R⌉`: the most.
    pub const fn ceil(self) -> u64 {
        self.a.div_ceil(self.b)
    }

    /// R is a whole number: every source unit is shown for R units.
    pub const fn whole(self) -> bool {
        self.b == 1
    }
}

/// Where a source unit is shown: from display unit `start`, for `units` units.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Span {
    /// The source unit's index since the cadence began.
    pub k: u64,
    /// The first display unit it is shown at, on the program's grid.
    pub start: i64,
    /// How many units it is shown for (0: never: left out).
    pub units: u64,
}

impl Span {
    /// Interlaced program: the span starts with the program's first field (unit `start` is
    /// even).
    pub const fn first_field_first(&self) -> bool {
        self.start.rem_euclid(2) == 0
    }
}

/// The cadence as a digital differential analyzer (Bresenham): see the module documentation,
/// "The form".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dda {
    r: Ratio,
    /// `(k·a + p) mod b` for the next source unit `k`.
    acc: u64,
    /// The display unit the next source unit starts at.
    next: i64,
    /// The next source unit's index.
    k: u64,
}

impl Dda {
    /// A cadence of ratio `r` whose source unit 0 starts at display unit `start`, with phase
    /// `phase / r.b` (`phase` is taken modulo `r.b`).
    pub fn new(r: Ratio, start: i64, phase: u64) -> Self {
        let r = Ratio {
            a: r.a.max(1),
            b: r.b.max(1),
        };
        Self {
            r,
            acc: phase % r.b,
            next: start,
            k: 0,
        }
    }

    /// The ratio.
    pub const fn ratio(&self) -> Ratio {
        self.r
    }

    /// The phase numerator now: `(k·a + p) mod b` for the next source unit.
    pub const fn phase(&self) -> u64 {
        self.acc
    }

    /// The display unit the next source unit starts at.
    pub const fn next_start(&self) -> i64 {
        self.next
    }

    /// Source units placed so far.
    pub const fn count(&self) -> u64 {
        self.k
    }

    /// The next source unit's span.
    pub fn step(&mut self) -> Span {
        let start = self.next;
        let s = u128::from(self.acc) + u128::from(self.r.a);
        let b = u128::from(self.r.b);
        let units = u64::try_from(s / b).unwrap_or(u64::MAX);
        self.acc = u64::try_from(s % b).unwrap_or(0);
        self.next = self
            .next
            .saturating_add(i64::try_from(units).unwrap_or(i64::MAX));
        let k = self.k;
        self.k = self.k.saturating_add(1);
        Span { k, start, units }
    }

    /// Moves every later source unit by `d` display units (a slip: the source unit placed
    /// last is shown for `d` units more).
    pub fn shift(&mut self, d: i64) {
        self.next = self.next.saturating_add(d);
    }
}

/// `units(k)` in closed form (module documentation, "The form").
pub fn units_of(r: Ratio, phase: u64, k: u64) -> u64 {
    let (a, b, p) = (u128::from(r.a), u128::from(r.b.max(1)), u128::from(phase));
    let k = u128::from(k);
    let hi = ((k + 1) * a + p) / b;
    let lo = (k * a + p) / b;
    u64::try_from(hi - lo).unwrap_or(u64::MAX)
}

/// Where source unit `k` starts in closed form, for a cadence that starts at `start`.
pub fn start_of(r: Ratio, phase: u64, start: i64, k: u64) -> i64 {
    let (a, b, p) = (u128::from(r.a), u128::from(r.b.max(1)), u128::from(phase));
    let off = (u128::from(k) * a + p) / b - p / b;
    start.saturating_add(i64::try_from(off).unwrap_or(i64::MAX))
}

/// A program's display as the cadence sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Output {
    /// The frame rate.
    pub rate: Rate,
    /// Interlaced: two fields a frame, which are the display units.
    pub interlaced: bool,
    /// The stream may say that a picture is shown for other than one frame period (H.262
    /// Table 8-7 allows it for the format, and the program uses it: `video.film`).
    pub repeats: bool,
}

impl Output {
    /// Display units a second.
    pub fn unit_rate(self) -> Rate {
        if self.interlaced {
            self.rate.doubled()
        } else {
            self.rate
        }
    }
}

/// A source as the cadence sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Source {
    /// Its frame rate.
    pub rate: Rate,
    /// Its frames are of two instants (interlaced).
    pub interlaced: bool,
}

/// What a source unit is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SourceUnit {
    /// A whole frame.
    Frame,
    /// One field of an interlaced frame, in the frame's own field order.
    Field,
}

/// How the cadence is coded (module documentation, "How a cadence is expressed").
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Expression {
    /// Each source picture is coded once and says how long it is shown.
    Soft,
    /// The program's frames are made from the cadence and coded as they are.
    Hard,
}

/// The cadence of one source on one program.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Plan {
    /// What a source unit is.
    pub unit: SourceUnit,
    /// Display units per source unit.
    pub ratio: Ratio,
    /// How it is coded.
    pub expression: Expression,
    /// Display units a slip moves the phase by: 1, or R when R is a whole number.
    pub slip: u64,
    /// Interlaced program and an even whole R: the source units start on the first field.
    pub even: bool,
}

/// How a picture of rate `src` is shown on `out` (module documentation, "How a cadence is
/// expressed"); `None` for a zero rate.
pub fn plan(out: Output, src: Source) -> Option<Plan> {
    // an interlaced source at the program's frame rate (within 2 %) keeps its frames whole
    let near = |x: Rate, y: Rate| {
        let (x, y) = (
            u128::from(x.num) * u128::from(y.den),
            u128::from(y.num) * u128::from(x.den),
        );
        x.abs_diff(y) * 50 <= y
    };
    let unit = if src.interlaced && !(out.interlaced && near(src.rate, out.rate)) {
        SourceUnit::Field
    } else {
        SourceUnit::Frame
    };
    let src_units = match unit {
        SourceUnit::Frame => src.rate,
        SourceUnit::Field => src.rate.doubled(),
    };
    let ratio = Ratio::of(out.unit_rate(), src_units)?;
    let fits = if out.interlaced {
        ratio.floor() >= 2 && ratio.ceil() <= 3
    } else {
        ratio.ceil() <= 3
    };
    let expression = if out.repeats && unit == SourceUnit::Frame && !src.interlaced && fits {
        Expression::Soft
    } else {
        Expression::Hard
    };
    let slip = if ratio.whole() { ratio.a } else { 1 };
    Some(Plan {
        unit,
        ratio,
        expression,
        slip,
        even: out.interlaced && ratio.whole() && ratio.a.is_multiple_of(2),
    })
}

/// The program's grid of display units: unit `n` is at `origin + n·unit` ticks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Grid {
    /// The time of unit 0, 27 MHz ticks.
    pub origin: i64,
    /// Ticks of one display unit.
    pub unit: u64,
}

/// What [`Track::push`] did besides placing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Event {
    /// The cadence went on.
    None,
    /// The cadence began here (the first picture, or after a reset).
    Anchor,
    /// The phase moved by this many display units (positive: later).
    Slip(i64),
    /// This many source units were missing; the cadence went on past them.
    Skip(u64),
    /// The picture did not fit the cadence (a discontinuity, another rate): it began anew.
    Resync,
}

/// Where a picture is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Placed {
    /// Not regularized (no rate, or not a standard one): show it by its own time.
    Raw,
    /// A frame, shown from this display unit.
    Frame(i64),
    /// An interlaced frame taken field by field: its first and its second field (in its own
    /// field order), each from this display unit.
    Fields(i64, i64),
}

/// Counters of a [`Track`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrackStats {
    /// Pictures placed by the cadence.
    pub placed: u64,
    /// Pictures shown by their own times.
    pub raw: u64,
    /// Cadences begun: at the start, after a reset or a resync.
    pub anchors: u64,
    /// Phase moves.
    pub slips: u64,
    /// Source units skipped (missing in a run).
    pub skipped: u64,
    /// Cadences begun anew because a picture did not fit.
    pub resyncs: u64,
}

/// Gain of the drift filter, as a divisor.
const DRIFT_GAIN: i128 = 8;
/// Intervals measured before the measured rate may overrule the bitstream's.
const MEASURE_AFTER: u32 = 8;
/// Intervals the measured mean is over at most (then halved): about ten seconds at 25 a
/// second.
const MEASURE_WINDOW: u32 = 256;
/// Most source units a gap may skip before the cadence begins anew instead.
const MAX_SKIP: u64 = 8;

/// The cadence of one input on one program, locked to the input's mapped times (module
/// documentation, "Locked to the input").
#[derive(Clone, Debug)]
pub struct Track {
    out: Output,
    grid: Grid,
    /// The source as the bitstream says, and the rate used (after measuring).
    src: Option<(Source, Rate)>,
    plan: Option<Plan>,
    /// Source unit period in ticks: `pn / pd`.
    pn: u64,
    pd: u64,
    dda: Option<Dda>,
    /// The regular time of the next source unit, ticks × `pd`.
    reg: i128,
    /// The filtered drift: regular time less mapped time, ticks × `pd`.
    drift: i128,
    /// Display units the phase was moved by since the anchor.
    bias: i64,
    /// The span of the source unit placed last.
    last: Option<Span>,
    last_at: Option<i64>,
    /// The sum of the intervals measured between pictures' mapped times, ticks, and how many.
    interval_sum: i128,
    measured: u32,
    /// The counters.
    pub stats: TrackStats,
}

impl Track {
    /// A track for a program whose display is `out`, on `grid`.
    pub fn new(out: Output, grid: Grid) -> Self {
        Self {
            out,
            grid,
            src: None,
            plan: None,
            pn: 1,
            pd: 1,
            dda: None,
            reg: 0,
            drift: 0,
            bias: 0,
            last: None,
            last_at: None,
            interval_sum: 0,
            measured: 0,
            stats: TrackStats::default(),
        }
    }

    /// The program's display.
    pub fn output(&self) -> Output {
        self.out
    }

    /// The cadence in use, if any.
    pub fn plan(&self) -> Option<Plan> {
        self.plan
    }

    /// The source rate in use (the bitstream's, or the measured one).
    pub fn rate(&self) -> Option<Rate> {
        self.src.map(|(_, r)| r)
    }

    /// Forget the cadence and the measurements: the next picture anchors a new one.
    pub fn reset(&mut self) {
        *self = Self {
            stats: self.stats,
            ..Self::new(self.out, self.grid)
        };
    }

    /// The rate the pictures come at, if it is not the bitstream's: the standard rate nearest
    /// to the measured interval, within 1 %.
    fn measured_rate(&self, said: Option<Rate>) -> Option<Option<Rate>> {
        if self.measured < MEASURE_AFTER || self.interval_sum <= 0 {
            return None;
        }
        // |sum / count − n / d| ≤ 1 % of n / d
        let (sum, count) = (self.interval_sum, i128::from(self.measured));
        let near = |r: Rate| {
            r.period27().is_some_and(|(n, d)| {
                let (n, d) = (i128::from(n), i128::from(d));
                (sum * d - n * count).abs() * 100 <= n * count
            })
        };
        if said.is_some_and(near) {
            return None;
        }
        Some(STANDARD_RATES.into_iter().find(|&r| near(r)))
    }

    /// A picture whose (first field's) mapped time is `at` ticks, of a source that says it is
    /// `said` (`None`: no rate). Returns where it is shown and what happened.
    pub fn push(&mut self, at: i64, said: Option<Source>) -> (Placed, Event) {
        // the interval between pictures: the mean of those within half of it either way (a
        // gap, a jump is not one)
        if let Some(l) = self.last_at {
            let d = i128::from(at.saturating_sub(l));
            let mean = (self.measured > 0).then(|| self.interval_sum / i128::from(self.measured));
            if d > 0 && mean.is_none_or(|m| 2 * d >= m && 2 * d <= 3 * m) {
                self.interval_sum += d;
                self.measured = self.measured.saturating_add(1);
                if self.measured >= MEASURE_WINDOW {
                    // (halved, so that a change of rate shows within a window)
                    self.interval_sum /= 2;
                    self.measured /= 2;
                }
            }
        }
        self.last_at = Some(at);
        // the rate used: the bitstream's, unless the pictures come at another
        let want = said.and_then(|s| match self.measured_rate(Some(s.rate)) {
            None => Some((s, s.rate)),
            Some(Some(r)) => Some((s, r)),
            Some(None) => None,
        });
        if want != self.src {
            self.src = want;
            self.dda = None;
            self.last = None;
            self.plan = None;
            if let Some((s, r)) = want
                && let Some(p) = plan(
                    self.out,
                    Source {
                        rate: r,
                        interlaced: s.interlaced,
                    },
                )
            {
                let units = match p.unit {
                    SourceUnit::Frame => r,
                    SourceUnit::Field => r.doubled(),
                };
                if let Some((n, d)) = units.period27() {
                    (self.pn, self.pd) = (n, d);
                    self.plan = Some(p);
                }
            }
        }
        let Some(plan) = self.plan else {
            self.stats.raw += 1;
            return (Placed::Raw, Event::None);
        };
        self.stats.placed += 1;
        let t0 = i128::from(at) * i128::from(self.pd);
        match plan.unit {
            SourceUnit::Frame => {
                let (u, e) = self.place(t0, plan);
                (Placed::Frame(u), e)
            }
            SourceUnit::Field => {
                let (u0, e0) = self.place(t0, plan);
                let (u1, e1) = self.place(t0 + i128::from(self.pn), plan);
                (
                    Placed::Fields(u0, u1),
                    if e0 == Event::None { e1 } else { e0 },
                )
            }
        }
    }

    /// One source unit of mapped time `t / pd`.
    fn place(&mut self, t: i128, plan: Plan) -> (i64, Event) {
        let a = i128::from(self.pn);
        let unit_pd = i128::from(self.grid.unit) * i128::from(self.pd);
        let mut event = Event::None;
        if self.dda.is_some() {
            let d = self.reg - t;
            let jump = d - self.drift;
            let tol = a / 3;
            if jump.abs() > tol.max(unit_pd / 3) {
                // pictures missing: a whole number of source units late, and few
                let m = (-jump + a / 2).div_euclid(a);
                if jump < 0 && m >= 1 && (-jump - m * a).abs() <= tol && m as u64 <= MAX_SKIP {
                    if let Some(dda) = self.dda.as_mut() {
                        for _ in 0..m {
                            dda.step();
                        }
                    }
                    self.reg += m * a;
                    self.stats.skipped += m as u64;
                    event = Event::Skip(m as u64);
                } else {
                    self.dda = None;
                    self.stats.resyncs += 1;
                    event = Event::Resync;
                }
            } else {
                self.drift += (d - self.drift) / DRIFT_GAIN;
            }
        }
        if self.dda.is_none() {
            self.last = None;
            self.anchor(t, plan);
            if event == Event::None {
                event = Event::Anchor;
            }
        } else {
            // the phase follows the drift, a slip at a time
            let e = self.drift + i128::from(self.bias) * unit_pd;
            let band = i128::from(plan.slip) * unit_pd * 3 / 4;
            let s = i64::try_from(plan.slip).unwrap_or(1);
            // (where R is not whole, the picture before takes the slip only if it stays
            // within ⌊R⌋ and ⌈R⌉: a picture of three fields becomes two, of two three)
            let units = self.last.map_or(0, |l| l.units);
            let fits = |to: u64| {
                plan.ratio.whole() || (plan.ratio.floor()..=plan.ratio.ceil()).contains(&to)
            };
            let mv = if e > band && units >= plan.slip && fits(units - plan.slip) {
                -s
            } else if e < -band && fits(units + plan.slip) {
                s
            } else {
                0
            };
            if mv != 0 {
                self.bias += mv;
                if let Some(dda) = self.dda.as_mut() {
                    dda.shift(mv);
                }
                self.stats.slips += 1;
                if event == Event::None {
                    event = Event::Slip(mv);
                }
            }
        }
        self.reg += a;
        let span = self.dda.as_mut().map(Dda::step);
        // (the span's units are known when the next unit is placed: until then, the
        // accumulator's)
        self.last = span;
        (span.map_or(0, |s| s.start), event)
    }

    /// The cadence begins with a source unit at `t / pd`: shown from the display unit nearest
    /// to it, so that pictures are shown within half a unit of their mapped times either way,
    /// as their sound is placed (for an even whole R, the first field of the frame nearer, up
    /// to a unit and a half away).
    fn anchor(&mut self, t: i128, plan: Plan) {
        let b = i128::from(self.grid.unit) * i128::from(self.pd);
        let n0 = t - i128::from(self.grid.origin) * i128::from(self.pd);
        // ⌊n0 / b + 1/2⌋ (the nearest unit) and the remainder of n0 + b / 2
        let x = n0 + b / 2;
        let mut start = i64::try_from(x.div_euclid(b)).unwrap_or(0);
        let rem = u64::try_from(x.rem_euclid(b)).unwrap_or(0);
        self.bias = 0;
        if plan.even && start.rem_euclid(2) == 1 {
            // (the source unit is before the nearest unit when the remainder is under half)
            let mv = if i128::from(rem) < b / 2 { -1 } else { 1 };
            start += mv;
            self.bias = mv;
        }
        let ratio = Ratio {
            a: self.pn,
            b: u64::try_from(b).unwrap_or(u64::MAX),
        };
        self.dda = Some(Dda::new(ratio, start, rem));
        self.reg = t;
        self.drift = 0;
        self.stats.anchors += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NTSC: Rate = Rate::new(30_000, 1001);
    const NTSC2: Rate = Rate::new(60_000, 1001);
    const FIELD: u64 = 450_450;

    fn r(units: Rate, src: Rate) -> Ratio {
        Ratio::of(units, src).unwrap()
    }

    fn cadence(r: Ratio, phase: u64, n: usize) -> Vec<u64> {
        let mut d = Dda::new(r, 0, phase);
        (0..n).map(|_| d.step().units).collect()
    }

    /// The cadence of each source rate in the module's table, on fields at 59.94 a second.
    #[test]
    fn the_cadence_of_each_rate() {
        // 23.976p: 3:2 (2,3 from phase 0)
        let film = r(NTSC2, Rate::new(24_000, 1001));
        assert_eq!(film, Ratio { a: 5, b: 2 });
        assert_eq!(cadence(film, 0, 6), [2, 3, 2, 3, 2, 3]);
        assert_eq!(cadence(film, 1, 6), [3, 2, 3, 2, 3, 2]);
        // 25p: 2 and 3, 2400 fields every 1001 pictures
        let pal = r(NTSC2, Rate::new(25, 1));
        assert_eq!(pal, Ratio { a: 2400, b: 1001 });
        let c = cadence(pal, 0, 1001);
        assert!(c.iter().all(|&u| u == 2 || u == 3));
        assert_eq!(c.iter().sum::<u64>(), 2400);
        assert_eq!(c[..10], [2, 2, 3, 2, 2, 3, 2, 3, 2, 2]);
        // against 2,3,2,3,2 (12 fields in 5): one 3 fewer every 401 pictures or so
        let threes = c.iter().filter(|&&u| u == 3).count();
        assert_eq!(threes, 398);
        // 29.97p: 2
        assert!(cadence(r(NTSC2, NTSC), 0, 100).iter().all(|&u| u == 2));
        // 30p: 2, and a single field twice every 1001 pictures
        let c = cadence(r(NTSC2, Rate::new(30, 1)), 0, 3003);
        assert_eq!(c.iter().filter(|&&u| u == 1).count(), 6);
        assert_eq!(c.iter().filter(|&&u| u == 2).count(), 2997);
        // 24p: 2 and 3, 498 threes in 1001
        let c = cadence(r(NTSC2, Rate::new(24, 1)), 0, 1001);
        assert_eq!(c.iter().filter(|&&u| u == 3).count(), 498);
        // 50i taken by fields: 1 and 2
        let c = cadence(r(NTSC2, Rate::new(25, 1).doubled()), 0, 1001);
        assert!(c.iter().all(|&u| u == 1 || u == 2));
        assert_eq!(c.iter().sum::<u64>(), 1200);
        // 59.94p: 1
        assert!(cadence(r(NTSC2, NTSC2), 0, 50).iter().all(|&u| u == 1));
        // 60p on 720p: 1, and 0 once every 1000
        let c = cadence(r(NTSC2, Rate::new(60, 1)), 0, 2000);
        assert_eq!(c.iter().filter(|&&u| u == 0).count(), 2);
        // 25p on 1080p29.97: 1 and 2
        let c = cadence(r(NTSC, Rate::new(25, 1)), 0, 1001);
        assert!(c.iter().all(|&u| u == 1 || u == 2));
        assert_eq!(c.iter().sum::<u64>(), 1200);
    }

    /// The accumulator is the closed form, for any ratio, phase and source unit; and a run of
    /// a billion source units covers exactly what the exact rational says (no drift).
    #[test]
    fn the_accumulator_is_the_closed_form_and_never_drifts() {
        let mut z: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = || {
            z ^= z << 13;
            z ^= z >> 7;
            z ^= z << 17;
            z
        };
        for _ in 0..300 {
            let a = 1 + next() % 100_000;
            let b = 1 + next() % 100_000;
            let g = gcd(a, b);
            let ratio = Ratio { a: a / g, b: b / g };
            let p = next() % ratio.b;
            let start = (next() % 1000) as i64 - 500;
            let mut d = Dda::new(ratio, start, p);
            for k in 0..500 {
                let s = d.step();
                assert_eq!(s.k, k);
                assert_eq!(s.units, units_of(ratio, p, k));
                assert_eq!(s.start, start_of(ratio, p, start, k));
                assert!(s.units == ratio.floor() || s.units == ratio.ceil());
            }
        }
        // a billion pictures of 25p into 59.94 fields: ⌊n·a/b⌋ exactly
        let pal = r(NTSC2, Rate::new(25, 1));
        let n: u64 = 1_000_000_000;
        assert_eq!(start_of(pal, 0, 0, n), (n * 2400 / 1001) as i64);
        let mut d = Dda::new(pal, 0, 0);
        let mut sum = 0;
        for _ in 0..1_000_000 {
            sum += d.step().units;
        }
        assert_eq!(sum, 1_000_000 * 2400 / 1001);
        assert_eq!(d.next_start(), sum as i64);
    }

    /// Field parity: a picture starts with the first field when it starts on an even unit, and
    /// a picture of three fields makes the next one start with the other field.
    #[test]
    fn a_picture_of_three_fields_turns_the_parity() {
        let mut d = Dda::new(r(NTSC2, Rate::new(25, 1)), 0, 0);
        let mut first = true;
        for _ in 0..5000 {
            let s = d.step();
            assert_eq!(s.first_field_first(), first);
            if s.units % 2 == 1 {
                first = !first;
            }
        }
    }

    /// The phase shifts the pattern and nothing else.
    #[test]
    fn the_phase_moves_the_pattern() {
        let pal = r(NTSC2, Rate::new(25, 1));
        for p in [0, 1, 500, 1000] {
            let c = cadence(pal, p, 1001);
            assert_eq!(c.iter().sum::<u64>(), 2400, "phase {p}");
        }
        assert_ne!(cadence(pal, 0, 20), cadence(pal, 600, 20));
    }

    fn out(rate: Rate, interlaced: bool, repeats: bool) -> Output {
        Output {
            rate,
            interlaced,
            repeats,
        }
    }
    fn prog(rate: Rate) -> Source {
        Source {
            rate,
            interlaced: false,
        }
    }
    fn il(rate: Rate) -> Source {
        Source {
            rate,
            interlaced: true,
        }
    }

    /// Soft where each picture is 2 or 3 fields (or 1 to 3 frames) of a progressive source
    /// and the program uses the flags; hard otherwise.
    #[test]
    fn soft_or_hard() {
        let i480 = out(NTSC, true, true);
        let p720 = out(NTSC2, false, true);
        let soft = |o, s| plan(o, s).unwrap().expression == Expression::Soft;
        assert!(soft(i480, prog(Rate::new(24_000, 1001))));
        assert!(soft(i480, prog(Rate::new(24, 1))));
        assert!(soft(i480, prog(Rate::new(25, 1))));
        assert!(soft(i480, prog(NTSC)));
        assert!(!soft(i480, prog(Rate::new(30, 1))), "a single field");
        assert!(!soft(i480, prog(Rate::new(50, 1))));
        assert!(!soft(i480, il(Rate::new(25, 1))), "an interlaced source");
        assert!(
            !soft(out(NTSC, true, false), prog(Rate::new(25, 1))),
            "no flags"
        );
        assert!(soft(p720, prog(Rate::new(25, 1))));
        assert!(soft(p720, prog(Rate::new(30, 1))));
        assert!(soft(p720, prog(Rate::new(60, 1))));
        assert!(!soft(p720, il(Rate::new(25, 1))), "bob");
        // an interlaced source at the program's rate keeps its frames; at another, fields
        assert_eq!(plan(i480, il(NTSC)).unwrap().unit, SourceUnit::Frame);
        assert_eq!(plan(i480, il(NTSC)).unwrap().ratio, Ratio { a: 2, b: 1 });
        assert_eq!(
            plan(i480, il(Rate::new(25, 1))).unwrap().unit,
            SourceUnit::Field
        );
        assert_eq!(plan(p720, il(NTSC)).unwrap().unit, SourceUnit::Field);
        // slips: a whole picture where R is whole, else a unit; even starts for even R
        let p = plan(i480, prog(NTSC)).unwrap();
        assert_eq!((p.slip, p.even), (2, true));
        let p = plan(i480, prog(Rate::new(25, 1))).unwrap();
        assert_eq!((p.slip, p.even), (1, false));
        let p = plan(i480, prog(NTSC2)).unwrap();
        assert_eq!((p.slip, p.even), (1, false));
    }

    const GRID: Grid = Grid {
        origin: 1_000_000,
        unit: FIELD,
    };

    /// Pushes `n` pictures at `at(k)` and returns the starts.
    fn run(t: &mut Track, src: Source, n: u64, at: impl Fn(u64) -> i64) -> Vec<i64> {
        (0..n)
            .map(|k| match t.push(at(k), Some(src)).0 {
                Placed::Frame(u) => u,
                p => panic!("{p:?}"),
            })
            .collect()
    }

    fn spans(starts: &[i64]) -> Vec<i64> {
        starts.windows(2).map(|w| w[1] - w[0]).collect()
    }

    /// Exact times: the cadence is the accumulator's, anchored at the unit nearest
    /// the first picture, with no slip.
    #[test]
    fn exact_times_give_the_exact_cadence() {
        let mut t = Track::new(out(NTSC, true, true), GRID);
        let src = prog(Rate::new(25, 1));
        let starts = run(&mut t, src, 3000, |k| 5_000_000 + k as i64 * 1_080_000);
        let first = (5_000_000 - 1_000_000_i64 + FIELD as i64 / 2).div_euclid(FIELD as i64);
        assert_eq!(starts[0], first);
        let s = spans(&starts);
        assert!(s.iter().all(|&u| u == 2 || u == 3));
        // 2999 intervals of 1080000 ticks over fields of 450450, from the anchor's phase
        let total = starts[2999] - starts[0];
        assert!((total - 2999 * 2400 / 1001).abs() <= 1);
        assert_eq!(t.stats.slips, 0);
        assert_eq!(t.stats.anchors, 1);
    }

    /// Jitter of a few milliseconds does not touch the cadence.
    #[test]
    fn jitter_is_ignored() {
        let mut a = Track::new(out(NTSC, true, true), GRID);
        let mut b = Track::new(out(NTSC, true, true), GRID);
        let src = prog(Rate::new(25, 1));
        let clean = run(&mut a, src, 2000, |k| 5_000_000 + k as i64 * 1_080_000);
        let noisy = run(&mut b, src, 2000, |k| {
            let j = ((k * 7919) % 109) as i64 - 54; // ±54 × 1000 ticks: ±2 ms
            5_000_000 + k as i64 * 1_080_000 + j * 1000
        });
        // (the anchor takes the first picture's time, jitter and all: the phase may differ by
        // that, and nothing else does)
        assert!(clean.iter().zip(&noisy).all(|(c, n)| (c - n).abs() <= 1));
        assert!(spans(&noisy).iter().all(|&u| u == 2 || u == 3));
        assert_eq!(b.stats.slips + b.stats.resyncs + b.stats.skipped, 0);
    }

    /// A producer whose clock runs 200 ppm fast: one slip of one field every 83 s at 25p,
    /// each on a picture of three fields (which becomes two), and the pictures stay within
    /// two units of their mapped times.
    #[test]
    fn a_drifting_producer_slips_a_unit_at_a_time() {
        let mut t = Track::new(out(NTSC, true, true), GRID);
        let src = prog(Rate::new(25, 1));
        // 200 ppm: pictures 1079784 ticks apart; 25 × 600 s
        let n = 25 * 600;
        let at = |k: u64| 5_000_000 + (k as i64 * 1_080_000 * 999_800 / 1_000_000);
        let starts = run(&mut t, src, n, at);
        let s = spans(&starts);
        assert!(
            s.iter().all(|&u| u == 2 || u == 3),
            "the slips land on pictures that stay 2 or 3 fields"
        );
        // 600 s × 200 ppm = 120 ms = 7.2 fields: 7 or 8 slips
        assert!((7..=8).contains(&t.stats.slips), "{:?}", t.stats);
        assert_eq!(t.stats.resyncs, 0);
        for (k, &u) in starts.iter().enumerate() {
            let shown = GRID.origin + u * FIELD as i64;
            let off = shown - at(k as u64);
            assert!(off.abs() <= 2 * FIELD as i64, "picture {k}: {off}");
        }
    }

    /// 29.97p on an interlaced program starts on the first field and slips by whole
    /// pictures (two fields), so every picture stays on its parity.
    #[test]
    fn a_whole_ratio_slips_by_whole_pictures() {
        let mut t = Track::new(out(NTSC, true, true), GRID);
        let src = prog(NTSC);
        let n = 30 * 600;
        // starts in the middle of a bottom field
        let at = |k: u64| {
            1_000_000 + 450_450 * 3 + 200_000 + (k as i64 * 900_900 * 1_000_300 / 1_000_000)
        };
        let starts = run(&mut t, src, n, at);
        assert!(starts.iter().all(|u| u % 2 == 0), "first fields only");
        assert!(t.stats.slips >= 3, "{:?}", t.stats);
        let s = spans(&starts);
        assert!(
            s.iter().all(|&u| u == 0 || u == 2 || u == 4),
            "{:?}",
            &s[..20]
        );
    }

    /// Missing pictures are skipped and the phase is kept; a jump begins anew.
    #[test]
    fn gaps_and_jumps() {
        let mut t = Track::new(out(NTSC, true, true), GRID);
        let src = prog(Rate::new(25, 1));
        let at = |k: u64| 5_000_000 + k as i64 * 1_080_000;
        let mut all = Vec::new();
        for k in (0..100).filter(|k| !(40..43).contains(k)) {
            match t.push(at(k), Some(src)) {
                (Placed::Frame(u), e) => {
                    if k == 43 {
                        assert_eq!(e, Event::Skip(3));
                    }
                    all.push((k, u));
                }
                p => panic!("{p:?}"),
            }
        }
        let mut clean = Track::new(out(NTSC, true, true), GRID);
        let want = run(&mut clean, src, 100, at);
        for (k, u) in all {
            assert_eq!(u, want[k as usize], "picture {k}");
        }
        // five seconds later: anew
        let (p, e) = t.push(at(100) + 5 * HZ, Some(src));
        assert_eq!(e, Event::Resync);
        let first = (at(100) + 5 * HZ - GRID.origin + FIELD as i64 / 2).div_euclid(FIELD as i64);
        assert_eq!(p, Placed::Frame(first));
    }

    /// A stream that says 29.97 but gives 23.976 pictures (soft telecine, 3:2 times) is
    /// placed at 23.976 after eight intervals; a source at no standard rate is raw.
    #[test]
    fn the_measured_rate_overrules_the_bitstream() {
        let mut t = Track::new(out(NTSC, true, true), GRID);
        let said = prog(NTSC);
        // 3:2 times: 1.5 and 1 frame periods of 29.97 in turn
        let at = |k: u64| {
            5_000_000 + (k as i64 / 2) * 2_252_250 + if k % 2 == 1 { 1_351_350 } else { 0 }
        };
        for k in 0..40 {
            t.push(at(k), Some(said));
        }
        assert_eq!(t.rate(), Some(Rate::new(24_000, 1001)));
        let mut starts = Vec::new();
        for k in 40..140 {
            if let (Placed::Frame(u), _) = t.push(at(k), Some(said)) {
                starts.push(u);
            }
        }
        let s = spans(&starts);
        assert!(s.iter().all(|&u| u == 2 || u == 3), "{s:?}");
        let mut odd = Track::new(out(NTSC, true, true), GRID);
        for k in 0..40 {
            odd.push(5_000_000 + k * 1_500_000, Some(said));
        }
        assert_eq!(
            odd.push(5_000_000 + 40 * 1_500_000, Some(said)).0,
            Placed::Raw
        );
    }

    /// An interlaced 25 Hz source on an interlaced program: each source field 1 or 2 fields
    /// of the program, the second field of a picture half a frame period after the first.
    #[test]
    fn fifty_fields_by_fields() {
        let mut t = Track::new(out(NTSC, true, false), GRID);
        let src = il(Rate::new(25, 1));
        let mut starts = Vec::new();
        for k in 0..1001 {
            match t.push(5_000_000 + k * 1_080_000, Some(src)).0 {
                Placed::Fields(a, b) => starts.extend([a, b]),
                p => panic!("{p:?}"),
            }
        }
        let s = spans(&starts);
        assert!(s.iter().all(|&u| u == 1 || u == 2), "{s:?}");
        assert!((starts[2001] - starts[0] - 2001 * 1200 / 1001).abs() <= 1);
    }
}
