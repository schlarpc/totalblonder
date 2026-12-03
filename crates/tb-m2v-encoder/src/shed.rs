//! The deadline-miss policy (the C++ spike's `Encoder::plan`).
//!
//! Before a tick's work is queued, the macroblocks that fit into the time left are estimated
//! from the throughput of the last three ticks that coded something (the best of them). If the
//! tick's pictures do not fit, sessions give up theirs: lower priority first; among equals B
//! pictures, then P, key frames last; in rotation. A tick that starts after its deadline gives
//! up everything; while there is time, one picture is always coded so that the next tick has a
//! measurement.
//!
//! **Effort before pictures.** A tick whose pictures do not fit is first coded at reduced
//! effort ([`Effort::Reduced`]): without the second pass of the motion search
//! (`k_mvsmooth`, [`crate::SessionConfig::smooth`]), for every batch of the tick. Its
//! pictures are all coded, a little worse; pictures are given up only for what that does not
//! cover. The policy counts in *work*: a macroblock is one unit, and the second pass on it
//! [`ShedState::pass_cost`] more. That cost is learned as the throughput is, from measured
//! ticks: a tick at full effort and one at reduced effort close together, of about the same
//! size, say what the pass took ([`ShedState::observe`]). Until the first such pair the cost
//! is taken as nothing, so the first tick that does not fit drops the pass and gives up
//! what the policy gave up before there was an effort to shed; never more than that
//! (`tests/shed.rs`, `effort_never_gives_up_more`).
//!
//! One step for the whole tick, not a step per batch or per priority: the policy has one
//! throughput for the tick and learns one cost; priorities keep deciding whose picture is
//! given up, which is the loss a viewer sees.

/// Initial state of the test hook's generator (the C++ `Encoder::rng`).
pub const RNG_INIT: u64 = 0x9E37_79B9_7F4A_7C15;
/// Multiplier of the seed added to [`RNG_INIT`] (the C++ driver).
pub const RNG_SEED_MUL: u64 = 0x2545_F491_4F6C_DD1D;
/// Modulus of the rotation value.
pub const ROT_MOD: u64 = 1_000_003;
/// Ticks without shedding at the start (the throughput history is not yet meaningful).
pub const WARMUP_TICKS: u64 = 16;
/// Shortest tick duration the history uses, seconds.
const MIN_TICK_S: f64 = 1e-6;
/// Samples of the second pass's cost the policy keeps; it plans with their median.
pub const PASS_SAMPLES: usize = 5;
/// The most a sample of the pass's cost may say, in units of a macroblock's other work. (Four
/// neighbors cost 0.12 to 0.18 on the cards measured; a sample above this is a stalled tick.)
pub const PASS_COST_MAX: f64 = 0.5;
/// A tick at full effort and one at reduced effort are compared when they are at most this
/// many ticks apart,
const PAIR_STEPS: u64 = 8;
/// their macroblocks differ by at most this share of the larger (a tick has a fixed part: a
/// small tick and a large one differ in throughput without any pass),
const PAIR_SIZE: f64 = 0.125;
/// and the pass ran on at least this share of the full tick's macroblocks (the sample's
/// error is the ticks' own over this share).
const PAIR_PASS: f64 = 0.25;

/// How a tick's pictures are coded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Effort {
    /// Everything the sessions are configured for.
    #[default]
    Full,
    /// Without the second pass of the motion search, for every batch of the tick.
    Reduced,
}

/// A session with a picture due in this tick that the policy may give up.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Candidate {
    /// Caller's index of the session.
    pub session: u32,
    /// The session's priority.
    pub priority: i32,
    /// 0 = B picture, 1 = P picture, 2 = key frame.
    pub class: u8,
    /// Macroblocks the picture costs.
    pub mbs: f64,
    /// Macroblocks of it the second pass of the motion search runs on at full effort: all of
    /// a P or B picture of a session configured with the pass, none otherwise.
    pub pass: f64,
    /// The session has no reference picture yet (`!have_ref` in the C++): its key frame is the
    /// first picture of a stream and cannot be a repeat.
    pub first: bool,
}

impl Candidate {
    /// A key frame of a session without reference: never given up.
    fn protected(&self) -> bool {
        self.class == 2 && self.first
    }
}

/// The budget a tick was planned with (the C++ `shed_budget` record).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Budget {
    /// Seconds left to the deadline, less the margin.
    pub budget: f64,
    /// Work per second, the best of the last three ticks.
    pub rate: f64,
    /// Work that fits.
    pub allowed: f64,
    /// Macroblocks of all candidates: their work at reduced effort.
    pub mbs: f64,
    /// Macroblocks of them the second pass would run on.
    pub pass: f64,
    /// The cost of the pass the tick was planned with ([`ShedState::pass_cost`]): the
    /// candidates' work at full effort is `mbs + pass_cost * pass`.
    pub pass_cost: f64,
    /// The effort the tick is to be coded at.
    pub effort: Effort,
}

/// A tick the policy measured, kept to compare with one of the other effort.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Seen {
    /// The tick ([`ShedState::steps`]).
    pub step: u64,
    /// Macroblocks coded.
    pub mbs: f64,
    /// Macroblocks of them of pictures with the second pass configured.
    pub pass: f64,
    /// The tick's duration.
    pub seconds: f64,
    /// It has given a sample of the pass's cost: each tick gives one at most, so that one
    /// stalled tick is one sample of the five.
    pub used: bool,
}

/// State the policy keeps between ticks.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ShedState {
    /// Work per second of the last three ticks that coded something, newest first: the
    /// macroblocks coded, and for a tick at full effort [`ShedState::pass_cost`] for each
    /// macroblock the second pass ran on.
    pub rate_hist: [f64; 3],
    /// Ticks so far (no shedding during the first 16). The caller advances it at the end of
    /// every tick (`steps++` of `Encoder::step`); [`ShedState::plan`] only reads it.
    pub steps: u64,
    /// State of the test hook's generator.
    pub rng: u64,
    /// The last samples of the second pass's cost, newest first (`pass_n` of them are
    /// measured).
    pub pass_hist: [f64; PASS_SAMPLES],
    /// How many of `pass_hist` are measured.
    pub pass_n: usize,
    /// The last three ticks that coded something at full effort, newest first,
    pub seen_full: [Option<Seen>; 3],
    /// and at reduced effort.
    pub seen_reduced: [Option<Seen>; 3],
}

/// `std::max(a, b)` for doubles: `a` unless `a < b`.
fn cmax(a: f64, b: f64) -> f64 {
    if a < b { b } else { a }
}

impl ShedState {
    /// A fresh state with the test hook's generator seeded as the C++ driver does
    /// (`rng = 0x9E3779B97F4A7C15 + seed * 0x2545F4914F6CDD1D`, wrapping). The C++ seed is an
    /// `int` converted to `uint64_t`; a caller with a negative seed passes `seed as i64 as u64`.
    pub fn seeded(seed: u64) -> Self {
        Self {
            rng: RNG_INIT.wrapping_add(seed.wrapping_mul(RNG_SEED_MUL)),
            ..Self::default()
        }
    }

    /// The rotation value of candidate `k` (its index in collection order) at tick `steps`:
    /// `(k + steps * 7) % 1000003`. Among candidates of equal priority and class the lower
    /// value is given up first.
    pub fn rotation(steps: u64, k: u64) -> u64 {
        k.wrapping_add(steps.wrapping_mul(7)) % ROT_MOD
    }

    /// What the second pass of the motion search costs on a macroblock, in units of the
    /// macroblock's other work: the median of the last samples ([`ShedState::observe`]); 0
    /// while there is none (the pass is then dropped for a tick that does not fit, and the
    /// policy counts on nothing from it).
    pub fn pass_cost(&self) -> f64 {
        let n = self.pass_n.min(PASS_SAMPLES);
        if n == 0 {
            return 0.0;
        }
        let mut v = self.pass_hist;
        let v = &mut v[..n];
        v.sort_by(f64::total_cmp);
        // (of an even number, the smaller of the middle two: the estimate that gives up more)
        v[(n - 1) / 2]
    }

    /// Decide which candidates give up their picture. `left_s`: seconds from now to the
    /// deadline, already reduced by the margin (`None`: no deadline, or the policy is off).
    /// Sets `shed[i]` for candidate i (clearing it otherwise) and returns how many were shed.
    /// `force`: the test hook's probability (`Some(p)` with `p > 0` replaces the policy).
    ///
    /// Candidates must be in collection order (batch by batch, slot by slot): the order sets
    /// the rotation and the hook's draws. `shed` should have one entry per candidate; a
    /// candidate without an entry is never given up.
    pub fn plan(
        &mut self,
        cands: &[Candidate],
        left_s: Option<f64>,
        safety: f64,
        force: Option<f64>,
        shed: &mut [bool],
    ) -> u32 {
        self.plan_with_budget(cands, left_s, safety, force, shed).0
    }

    /// [`ShedState::plan`], and the budget it planned with when it got as far as computing one
    /// (a deadline, candidates, a measured rate, past the warm-up; the golden record
    /// `shed_budget`). The budget says at which effort the tick is to be coded; without a
    /// budget, at full effort.
    ///
    /// The candidates' work at full effort is their macroblocks and the pass's cost on those
    /// it runs on. If that fits, nothing changes. If not, and the pass runs on any of them,
    /// the tick is coded at reduced effort, where the work is the macroblocks alone, and
    /// pictures are given up until what is left of that fits.
    pub fn plan_with_budget(
        &mut self,
        cands: &[Candidate],
        left_s: Option<f64>,
        safety: f64,
        force: Option<f64>,
        shed: &mut [bool],
    ) -> (u32, Option<Budget>) {
        shed.iter_mut().for_each(|s| *s = false);
        let n = cands.len().min(shed.len());
        let cands = &cands[..n];
        let mut count: u32 = 0;

        if let Some(p) = force.filter(|p| *p > 0.0) {
            for (c, s) in cands.iter().zip(shed.iter_mut()) {
                self.rng = self
                    .rng
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                if (self.rng >> 40) as f64 / (1u64 << 24) as f64 >= p || c.protected() {
                    continue;
                }
                *s = true;
                count += 1;
            }
            return (count, None);
        }

        let (mut mb, mut pass) = (0.0, 0.0);
        for c in cands {
            mb += c.mbs;
            pass += c.pass;
        }
        let rate = cmax(
            self.rate_hist[0],
            cmax(self.rate_hist[1], self.rate_hist[2]),
        );
        let Some(budget) = left_s else {
            return (0, None);
        };
        if cands.is_empty() || rate <= 0.0 || self.steps < WARMUP_TICKS {
            return (0, None);
        }
        let allowed = if budget > 0.0 {
            rate * budget / safety
        } else {
            0.0
        };
        let pass_cost = self.pass_cost();
        let planned = |effort| {
            Some(Budget {
                budget,
                rate,
                allowed,
                mbs: mb,
                pass,
                pass_cost,
                effort,
            })
        };
        if mb + pass_cost * pass <= allowed {
            return (0, planned(Effort::Full));
        }
        // Effort before pictures: without the pass the work is the macroblocks alone.
        let planned = planned(if pass > 0.0 {
            Effort::Reduced
        } else {
            Effort::Full
        });
        if mb <= allowed {
            return (0, planned);
        }

        let mut order: Vec<(usize, u64)> = (0..n)
            .map(|k| (k, Self::rotation(self.steps, k as u64)))
            .collect();
        order.sort_by(|&(a, ra), &(b, rb)| {
            let (ca, cb) = (&cands[a], &cands[b]);
            ca.priority
                .cmp(&cb.priority)
                .then(ca.class.cmp(&cb.class))
                .then(ra.cmp(&rb))
        });

        let mut left = mb;
        let mut last = None;
        for &(i, _) in &order {
            if left <= allowed {
                break;
            }
            let c = &cands[i];
            if c.protected() {
                continue;
            }
            shed[i] = true;
            left -= c.mbs;
            count += 1;
            last = Some(i);
        }
        // Never give up everything while there is time left: one picture is coded, so that the
        // next tick has a fresh measurement to plan with.
        if let Some(i) = last
            && budget > 0.0
            && left <= 0.0
        {
            shed[i] = false;
            count -= 1;
        }
        (count, planned)
    }

    /// Record what a tick did: `mbs` macroblocks coded in `seconds` at `effort`, `pass` of
    /// them in pictures the second pass of the motion search is configured for (it ran on
    /// them if the effort was full). A tick that coded nothing leaves the history as it is;
    /// the duration is taken as at least a microsecond.
    ///
    /// The pass's cost is sampled here. This tick and the newest tick of the other effort
    /// that has given no sample yet, was at most eight ticks ago and coded about as many
    /// macroblocks are taken to have run at one throughput: the reduced one's macroblocks
    /// per second. What the full one took beyond its macroblocks at that throughput is the
    /// pass, spread over the macroblocks it ran on. The sample is kept within 0 and
    /// [`PASS_COST_MAX`].
    pub fn observe(&mut self, mbs: f64, pass: f64, seconds: f64, effort: Effort) {
        if mbs <= 0.0 {
            return;
        }
        let tick_s = cmax(MIN_TICK_S, seconds);
        let mut me = Seen {
            step: self.steps,
            mbs,
            pass,
            seconds: tick_s,
            used: false,
        };
        let (mine, other) = match effort {
            Effort::Full => (&mut self.seen_full, &mut self.seen_reduced),
            Effort::Reduced => (&mut self.seen_reduced, &mut self.seen_full),
        };
        let pair = other.iter_mut().flatten().find(|o| {
            !o.used
                && me.step.saturating_sub(o.step) <= PAIR_STEPS
                && (mbs - o.mbs).abs() <= PAIR_SIZE * cmax(mbs, o.mbs)
        });
        if let Some(o) = pair {
            let (full, reduced) = match effort {
                Effort::Full => (me, *o),
                Effort::Reduced => (*o, me),
            };
            if full.pass > 0.0 && full.pass >= PAIR_PASS * full.mbs {
                let at_reduced = reduced.mbs / reduced.seconds * full.seconds;
                let sample = ((at_reduced - full.mbs) / full.pass).clamp(0.0, PASS_COST_MAX);
                self.pass_hist.copy_within(0..PASS_SAMPLES - 1, 1);
                self.pass_hist[0] = sample;
                self.pass_n = (self.pass_n + 1).min(PASS_SAMPLES);
                o.used = true;
                me.used = true;
            }
        }
        mine.copy_within(0..2, 1);
        mine[0] = Some(me);
        let work = match effort {
            Effort::Full => mbs + self.pass_cost() * pass,
            Effort::Reduced => mbs,
        };
        self.rate_hist[2] = self.rate_hist[1];
        self.rate_hist[1] = self.rate_hist[0];
        self.rate_hist[0] = work / tick_s;
    }
}
