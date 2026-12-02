//! The exact buffer model against the `f64` model it replaced (`vbv_f64`, the old source
//! unchanged): random sequences of operations on both, every value compared after every
//! operation.
//!
//! Two families of sessions:
//!
//! - **dyadic**: frame rates, ceilings and buffers for which every value the old model computes
//!   is a binary fraction that fits a `f64`, so the old model does not round at all. The two
//!   must then agree exactly, in every value and in the rate history, including where a change
//!   time plus D falls exactly on a picture time or the middle of an interval exactly on a
//!   change.
//! - **real**: 30000/1001, 60000/1001, 24000/1001, 25, 30, 50 and 60 frames a second, fields
//!   and frames, any ceiling and buffer. The old model rounds its times (`units / upf / fps`)
//!   and everything made of them, so the two agree within a tolerance ([`TOL`]) that follows
//!   from that rounding. Where the old model's result hung on the rounding itself (an exact
//!   tie decided by the last bit of a `f64`), the sequence says so and the case is counted:
//!   see `Ties`.
//!
//! `TB_VBV_DIFF_SEQS=n` sets the number of sequences per family (default 20000; the change
//! that introduced the exact model ran 3 000 000 of each).
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::float_cmp,
    reason = "a test of f64 arithmetic against integers"
)]

mod vbv_f64;

use tb_m2v_rate::approx;
use tb_m2v_rate::vbv::{Ticks, Vbv};
use vbv_f64::Vbv as Old;

/// Allowed difference between a value of the old model and the exact one, in units of the
/// rounding of one step of the old model, per operation made so far. See [`Pair::unit`].
const TOL: f64 = 4.0;

/// splitmix64.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    /// A value in `0..n`.
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    /// A value in `lo..=hi`.
    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.below(hi - lo + 1)
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
    fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.below(of.len() as u64) as usize]
    }
}

/// A session's constants.
#[derive(Clone, Copy, Debug)]
struct Cfg {
    fps_n: u32,
    fps_d: u32,
    upf: u8,
    max: u64,
    vbv_bits: u64,
    /// Every value of the old model is exact: compare with `==`.
    exact: bool,
    /// Query points are multiples of this many ticks.
    grain: Ticks,
    /// Longest idle gap, display units.
    gap: u64,
}

/// What hung on the old model's rounding, and how often.
#[derive(Debug, Default)]
struct Ties {
    /// A change time plus D within the rounding of the time advanced to: the old model
    /// dropped the entry before it, or kept it, by the last bit of a sum. The entry is of no
    /// consequence from that time on; the two histories differ by it until the next advance.
    prune: u64,
    /// ... and a step back in time while the histories differed, which would bring the entry
    /// back into play: not made.
    back_after_prune_tie: u64,
    /// `delivered(a, b)` with `a > b` and the middle of `[b, a]` within the rounding of a
    /// change time or of a change time plus D: the old model took the rate on one side or the
    /// other by the last bit of `0.5 * (b + a)`. Queries: counted, and how many the old model
    /// answered as the exact one does.
    middle: u64,
    middle_same: u64,
    /// The same for a step back in time by `advance`: not made.
    back_on_middle: u64,
    /// `rbar(x)` with `x` within the rounding of such a point: counted, and how many the old
    /// model answered as the exact one does.
    rbar_near: u64,
    rbar_near_same: u64,
}

/// Largest differences seen, in units of [`Pair::unit`].
#[derive(Debug, Default)]
struct Seen {
    queue: f64,
    cap: f64,
    room: f64,
    delivered: f64,
    /// Largest difference of a time, in units of the last place of a time.
    t: f64,
    /// Largest difference of any amount, bits (it grows with the rate and with the time: see
    /// [`Pair::unit`]).
    bits: f64,
    checks: u64,
    ops: u64,
}

struct Pair {
    cfg: Cfg,
    old: Old,
    new: Vbv,
    fps: f64,
    /// Largest rate, time (seconds) and amount (bits) the sequence has seen: what the old
    /// model's rounding scales with.
    rmax: f64,
    tmax: f64,
    vmax: f64,
    /// State-changing operations so far.
    ops: f64,
    /// The histories differ by an entry that tied.
    desync: bool,
}

impl Pair {
    fn new(cfg: Cfg, rate: u64) -> Self {
        let fps = f64::from(cfg.fps_n) / f64::from(cfg.fps_d);
        let old = Old::new(cfg.vbv_bits as f64 / cfg.max as f64, rate as f64);
        let new = Vbv::new(cfg.fps_n, cfg.fps_d, cfg.upf, cfg.max, cfg.vbv_bits, rate);
        // D is the same f64 (approx::ratio is the division while both terms are exact)
        assert_eq!(
            old.d.to_bits(),
            approx::d_seconds(&new).to_bits(),
            "{cfg:?}"
        );
        Self {
            cfg,
            fps,
            rmax: rate as f64,
            tmax: old.d,
            vmax: 0.0,
            ops: 0.0,
            desync: false,
            old,
            new,
        }
    }

    /// A picture time as the encoder computed it for the old model (`Session::t`).
    fn secs_of_units(&self, units: u64) -> f64 {
        units as f64 / f64::from(self.cfg.upf) / self.fps
    }

    /// The rounding of one step of the old model, in bits: a time is off by a few units in its
    /// last place (the frame rate is a rounded quotient, the time a rounded quotient of that,
    /// a time plus D a rounded sum), which moves what is delivered by the rate times that; and
    /// each product and sum rounds to the last place of an amount.
    fn unit(&self) -> f64 {
        f64::EPSILON * (self.rmax * (self.tmax + self.old.d) + self.vmax)
    }

    /// Ticks that the old model's rounding of a time can span.
    fn guard(&self) -> Ticks {
        if self.cfg.exact {
            return 0;
        }
        let secs = 16.0 * f64::EPSILON * (self.tmax + self.old.d);
        (secs * self.new.per_second as f64).ceil() as Ticks + 1
    }

    fn note(&mut self, rate: f64, t: f64, v: f64) {
        self.rmax = self.rmax.max(rate);
        self.tmax = self.tmax.max(t);
        self.vmax = self.vmax.max(v.abs());
    }

    /// A time or a time plus D of the history within the guard of `x` (`twice`: of `x / 2`).
    fn near_breakpoint(&self, x: Ticks, twice: bool) -> bool {
        let g = self.guard() * if twice { 2 } else { 1 };
        self.new.changes.iter().filter_map(|c| c.t).any(|t| {
            let (a, b) = if twice {
                (2 * t, 2 * (t + self.new.d))
            } else {
                (t, t + self.new.d)
            };
            a.abs_diff(x) <= g || b.abs_diff(x) <= g
        })
    }

    fn close(&self, what: &str, old: f64, new: f64, worst: &mut (f64, f64), at: &str) {
        if self.cfg.exact {
            assert_eq!(old.to_bits(), new.to_bits(), "{what} {at}");
            return;
        }
        let e = (old - new).abs() / self.unit();
        worst.0 = worst.0.max(e / (self.ops + 1.0));
        worst.1 = worst.1.max((old - new).abs());
        assert!(
            e <= TOL * (self.ops + 1.0),
            "{what}: old {old:?} new {new:?}: {e} units after {} operations; {at}",
            self.ops
        );
    }

    /// Every value of the two states.
    fn compare(&mut self, seen: &mut Seen, ties: &mut Ties, advanced: bool, at: &str) {
        let (old, new) = (&self.old, &self.new);
        seen.checks += 1;
        let (q, cap, room) = (
            approx::queue_bits(new),
            approx::cap_bits(new),
            approx::room_bits(new),
        );
        let t = approx::t_seconds(new);
        if self.cfg.exact {
            assert_eq!(old.t.to_bits(), t.to_bits(), "t {at}");
        } else {
            let e = (old.t - t).abs() / (f64::EPSILON * t.abs().max(f64::MIN_POSITIVE));
            seen.t = seen.t.max(e);
            assert!(e <= 2.0, "t: old {:?} new {t:?} {at}", old.t);
        }
        let mut w = (seen.queue, seen.bits);
        self.close("queue", old.queue, q, &mut w, at);
        seen.queue = w.0;
        w.0 = seen.cap;
        self.close("cap", old.cap(), cap, &mut w, at);
        seen.cap = w.0;
        w.0 = seen.room;
        self.close("room", old.room(), room, &mut w, at);
        (seen.room, seen.bits) = w;
        assert_eq!(old.rate(), new.rate() as f64, "rate {at}");

        // The histories: the same entries from the newest back.
        let (ho, hn) = (&old.changes, &new.changes);
        let n = ho.len().min(hn.len());
        for i in 1..=n {
            let (o, e) = (ho[ho.len() - i], hn[hn.len() - i]);
            assert_eq!(o.rate, e.rate as f64, "history rate {at}");
            match e.t {
                None => assert_eq!(o.t, -1e18, "history start {at}"),
                Some(ticks) => {
                    let s = approx::seconds(new, ticks);
                    if self.cfg.exact {
                        assert_eq!(o.t.to_bits(), s.to_bits(), "history time {at}");
                    } else {
                        assert!(
                            (o.t - s).abs() <= 2.0 * f64::EPSILON * s,
                            "history time {at}"
                        );
                    }
                }
            }
        }
        if ho.len() == hn.len() {
            self.desync = false;
            return;
        }
        // One has an entry more at the old end. The old model is exact in the dyadic family.
        assert!(!self.cfg.exact, "history length {at}: {ho:?} {hn:?}");
        assert_eq!(
            ho.len().abs_diff(hn.len()),
            1,
            "history {at}: {ho:?} {hn:?}"
        );
        // The entry after it (the oldest both have) began D before now, to the rounding: the
        // old model's `c.t + d < t` and the exact one disagree on a tie.
        let next = hn[hn.len() - n].t.unwrap_or(0);
        let tie = (next + new.d).abs_diff(new.t) <= self.guard();
        if advanced && tie && !self.desync {
            ties.prune += 1;
        }
        assert!(
            tie || (self.desync && !advanced),
            "history {at}: {ho:?} {hn:?} guard {}",
            self.guard()
        );
        self.desync = true;
    }

    fn advance(&mut self, units: u64, seen: &mut Seen, ties: &mut Ties, at: &str) -> bool {
        let to = self.new.ticks(units);
        if to < self.new.t && !self.cfg.exact {
            if self.desync {
                ties.back_after_prune_tie += 1;
                return false;
            }
            if self.near_breakpoint(to + self.new.t, true) {
                ties.back_on_middle += 1;
                return false;
            }
        }
        let t = self.secs_of_units(units);
        self.note(0.0, t, 0.0);
        let eo = self.old.advance(t);
        let en = self.new.advance(to);
        self.ops += 1.0;
        seen.ops += 1;
        let mut w = (0.0, 0.0);
        self.close("advance", eo, approx::bits(&self.new, en), &mut w, at);
        self.compare(seen, ties, true, at);
        true
    }

    fn set_rate(&mut self, units: u64, rate: u64, seen: &mut Seen, ties: &mut Ties, at: &str) {
        let t = self.secs_of_units(units);
        self.note(rate as f64, t, 0.0);
        self.old.set_rate(t, rate as f64);
        self.new.set_rate(self.new.ticks(units), rate);
        self.ops += 1.0;
        seen.ops += 1;
        self.compare(seen, ties, false, at);
    }

    fn add(&mut self, bits: u64, seen: &mut Seen, ties: &mut Ties, at: &str) {
        self.note(0.0, 0.0, bits as f64);
        self.old.add(bits as f64);
        self.new.add(bits);
        self.ops += 1.0;
        seen.ops += 1;
        self.compare(seen, ties, false, at);
    }

    /// `rbar` and `delivered` at points around the current time.
    fn queries(&mut self, rng: &mut Rng, seen: &mut Seen, ties: &mut Ties, at: &str) {
        if self.desync {
            // (the entry that tied counts for the past in one model and not in the other)
            return;
        }
        let ps = self.new.per_second;
        let grain = self.cfg.grain;
        let span = (3 * self.new.d + 4 * self.new.unit) / grain + 1;
        let unit = self.new.unit;
        let point = |rng: &mut Rng, now: Ticks| {
            let off = u128::from(rng.below(u64::try_from(span).unwrap_or(u64::MAX))) * grain;
            let x = if rng.chance(40) {
                (now / grain * grain).saturating_sub(off)
            } else {
                now / grain * grain + off
            };
            // half of them at picture times, where the changes are
            if rng.chance(50) { x / unit * unit } else { x }
        };
        let secs = |x: Ticks| approx::ratio(x, ps);
        for _ in 0..2 {
            let x = point(rng, self.new.t);
            self.note(0.0, secs(x), 0.0);
            let (o, e) = (self.old.rbar(secs(x)), self.new.rbar(x) as f64);
            if self.near_breakpoint(x, false) && !self.cfg.exact {
                ties.rbar_near += 1;
                ties.rbar_near_same += u64::from(o == e);
            } else {
                assert_eq!(o, e, "rbar({x}) {at}");
            }
            let (a, b) = (point(rng, self.new.t), point(rng, self.new.t));
            self.note(0.0, secs(a).max(secs(b)), 0.0);
            let (o, e) = (
                self.old.delivered(secs(a), secs(b)),
                approx::bits(&self.new, self.new.delivered(a, b)),
            );
            self.note(0.0, 0.0, o.max(e));
            if a > b && !self.cfg.exact && self.near_breakpoint(a + b, true) {
                ties.middle += 1;
                ties.middle_same += u64::from((o - e).abs() <= TOL * self.unit());
                continue;
            }
            let mut w = (seen.delivered, seen.bits);
            self.close("delivered", o, e, &mut w, at);
            (seen.delivered, seen.bits) = w;
            seen.checks += 1;
        }
    }
}

fn dyadic(rng: &mut Rng) -> Cfg {
    // Times are multiples of 2^-7 s at most, D of 2^-14 s, rates below 2^21 and times below
    // 2^12 s: every product and sum of the old model has under 53 significant bits.
    let fps_n = rng.pick(&[16u32, 32, 64]);
    let upf = rng.pick(&[1u8, 2]);
    let max = 1u64 << 20;
    let vbv_bits = if rng.chance(50) {
        // D a whole number of display units: ties at picture times
        let unit_bits = max / u64::from(fps_n) / u64::from(upf);
        unit_bits * rng.range(1, 40)
    } else {
        64 * rng.range(1 << 8, 1 << 15)
    };
    let per_second = u128::from(fps_n) * u128::from(upf) * u128::from(max);
    Cfg {
        fps_n,
        fps_d: 1,
        upf,
        max,
        vbv_bits,
        exact: true,
        grain: per_second >> 14,
        gap: 1 << 10,
    }
}

fn real(rng: &mut Rng) -> Cfg {
    let (fps_n, fps_d) = rng.pick(&[
        (30000u32, 1001u32),
        (60000, 1001),
        (24000, 1001),
        (25, 1),
        (30, 1),
        (50, 1),
        (60, 1),
    ]);
    let upf = rng.pick(&[1u8, 2]);
    let max = match rng.below(4) {
        0 => rng.pick(&[4_000_000u64, 15_000_000, 19_400_000, 38_800_000, 80_000_000]),
        1 => 1000 * rng.range(100, 80_000),
        _ => rng.range(100_000, 80_000_000),
    };
    let vbv_bits = match rng.below(4) {
        // D a whole number of display units where the ceiling allows: ties at picture times
        0 => {
            let (num, den) = (
                u128::from(fps_d) * u128::from(max),
                u128::from(fps_n) * u128::from(upf),
            );
            let k = u128::from(rng.range(1, 60));
            if (k * num).is_multiple_of(den) {
                u64::try_from(k * num / den).unwrap_or(16384)
            } else {
                max / 2
            }
        }
        1 => max / 2,
        _ => 16384 * rng.range(1, 600),
    };
    Cfg {
        fps_n,
        fps_d,
        upf,
        max,
        vbv_bits: vbv_bits.max(1),
        exact: false,
        grain: 1,
        gap: 10_000_000,
    }
}

fn rate(rng: &mut Rng, cfg: &Cfg) -> u64 {
    match rng.below(10) {
        0 => cfg.max,
        // (above the ceiling: the model takes any rate)
        1 => rng.range(cfg.max, 2 * cfg.max - 1),
        2 => rng.range(1, 1000),
        _ => rng.range(cfg.max / 50 + 1, cfg.max),
    }
}

fn sequence(seed: u64, family: fn(&mut Rng) -> Cfg, seen: &mut Seen, ties: &mut Ties) {
    let mut rng = Rng(seed);
    let cfg = family(&mut rng);
    let r0 = rate(&mut rng, &cfg);
    let mut p = Pair::new(cfg, r0);
    let mut units: u64 = 0;
    let steps = rng.range(8, 48);
    for step in 0..steps {
        let at = format!("seed {seed} step {step} {cfg:?}");
        match rng.below(100) {
            // a picture: advance, perhaps a rate change with it, the picture
            0..=69 => {
                let to = match rng.below(100) {
                    0..=4 => units,
                    5..=74 => units + u64::from(cfg.upf),
                    75..=86 => units + rng.range(1, 7),
                    87..=91 => units + rng.range(8, 400),
                    92..=94 => units + rng.range(400, cfg.gap),
                    // back in time (the `a > b` of `delivered`)
                    _ => units.saturating_sub(rng.range(1, 60)),
                };
                if !p.advance(to, seen, ties, &at) {
                    continue;
                }
                units = to;
                if rng.chance(25) {
                    let r = rate(&mut rng, &cfg);
                    p.set_rate(units, r, seen, ties, &at);
                }
                // a picture of a size around the room, sometimes far over
                let room = approx::room_bits(&p.new).max(0.0) as u64;
                let bits = match rng.below(10) {
                    0 => 0,
                    1 => room + rng.range(0, room / 4 + 1000),
                    2 => room,
                    _ => rng.range(0, room / 3 + 100),
                };
                p.add(bits, seen, ties, &at);
            }
            // a rate change at a time of its own: now, earlier, later
            70..=84 => {
                let when = match rng.below(4) {
                    0 | 1 => units,
                    2 => units.saturating_sub(rng.range(1, 30)),
                    _ => units + rng.range(1, 30),
                };
                let r = rate(&mut rng, &cfg);
                p.set_rate(when, r, seen, ties, &at);
            }
            _ => {}
        }
        p.queries(&mut rng, seen, ties, &at);
    }
}

fn sequences() -> u64 {
    std::env::var("TB_VBV_DIFF_SEQS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20_000)
}

/// The old model does not round: the exact model computes the same values, bit for bit, and
/// keeps the same history.
#[test]
fn dyadic_sessions_agree_exactly() {
    let (mut seen, mut ties) = (Seen::default(), Ties::default());
    for seed in 0..sequences() {
        sequence(seed, dyadic, &mut seen, &mut ties);
    }
    eprintln!("dyadic: {seen:?}");
    assert!(seen.checks > 10 * sequences());
    // nothing hung on rounding
    assert_eq!(
        (
            ties.prune,
            ties.back_after_prune_tie,
            ties.middle,
            ties.back_on_middle,
            ties.rbar_near
        ),
        (0, 0, 0, 0, 0)
    );
}

/// The old model rounds: the exact model's values are within that rounding.
#[test]
fn real_sessions_agree_within_rounding() {
    let (mut seen, mut ties) = (Seen::default(), Ties::default());
    for seed in 0..sequences() {
        sequence(seed ^ 0x5eed_0000_0000_0000, real, &mut seen, &mut ties);
    }
    eprintln!("real: {seen:?}\n{ties:?}");
    assert!(seen.checks > 10 * sequences());
}
