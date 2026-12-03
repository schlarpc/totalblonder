//! Work package E3: the deadline policy against the `shed` golden case (test hook) and the
//! C++ text of `Encoder::plan` (deadline path).

use tb_m2v_encoder::shed::{Budget, Candidate, Effort, PASS_COST_MAX, ShedState};

/// Case `shed`: per tick, the candidates of the `shed_cand` records and the generator state of
/// the `tick` record give the `shed` record.
#[test]
fn golden_hook() {
    let recs = tb_golden::case("shed").unwrap();
    let args = recs[0].text("args").unwrap().to_owned();
    let spec = args
        .split_whitespace()
        .skip_while(|a| *a != "--force-shed")
        .nth(1)
        .unwrap();
    let (p, seed) = spec.split_once(':').unwrap();
    let p: f64 = p.parse().unwrap();
    let seed: u64 = seed.parse().unwrap();

    let mut st = ShedState::seeded(seed);
    let mut cands: Vec<Candidate> = Vec::new();
    let mut ticks = 0;
    let mut with_shed = 0;
    for r in &recs {
        match r.kind() {
            "tick" => {
                let tick = r.int("tick").unwrap() as u64;
                if tick == 0 {
                    assert_eq!(st.rng, r.u64_le("rng").unwrap(), "seed");
                }
                assert_eq!(r.num("force_shed").unwrap(), p);
                assert!(!r.flag("deadline").unwrap());
                st.steps = tick;
                st.rng = r.u64_le("rng").unwrap();
                cands.clear();
            }
            "shed_cand" => {
                let tick = r.int("tick").unwrap() as u64;
                assert_eq!(tick, st.steps);
                let k = cands.len() as u64;
                assert_eq!(
                    ShedState::rotation(tick, k),
                    r.int("rot").unwrap() as u64,
                    "rot"
                );
                cands.push(Candidate {
                    session: r.int("s").unwrap() as u32,
                    priority: r.int("priority").unwrap() as i32,
                    class: r.int("class").unwrap() as u8,
                    mbs: r.num("mbs").unwrap(),
                    pass: pass_of(r),
                    first: !r.flag("have_ref").unwrap(),
                });
            }
            "shed" => {
                let tick = r.int("tick").unwrap() as u64;
                assert_eq!(tick, st.steps);
                assert_eq!(r.int("candidates").unwrap() as usize, cands.len());
                let mut shed = vec![false; cands.len()];
                let n = st.plan(&cands, None, 1.10, Some(p), &mut shed);
                let got: Vec<i64> = cands
                    .iter()
                    .zip(&shed)
                    .filter(|(_, s)| **s)
                    .map(|(c, _)| i64::from(c.session))
                    .collect();
                assert_eq!(got, r.ints("shed").unwrap(), "shed list, tick {tick}");
                assert_eq!(i64::from(n), r.int("shed_count").unwrap(), "tick {tick}");
                assert_eq!(st.rng, r.u64_le("rng").unwrap(), "rng after, tick {tick}");
                ticks += 1;
                with_shed += usize::from(n > 0);
            }
            _ => {}
        }
    }
    assert_eq!(ticks, 32);
    assert!(with_shed > 0);
}

/// The macroblocks of a recorded candidate that the second motion pass runs on: all of a P
/// or B picture (the cases' sessions are configured with the pass).
fn pass_of(r: &tb_golden::Record) -> f64 {
    match (r.int("class"), r.num("mbs")) {
        (Ok(2), _) => 0.0,
        (Ok(_), Ok(mbs)) => mbs,
        _ => panic!("a candidate without class or macroblocks: {r:?}"),
    }
}

/// Case `deadline` (a real deadline on the reference adapter's step clock): per tick, the
/// throughput history and the samples of the pass's cost of `shed_hist`, the candidates of
/// `shed_cand` and the budget of `shed_budget` give the `shed` record and the budget itself,
/// with the effort the tick was coded at; without a `shed_budget` record the policy stops
/// before it computes one (the warm-up). And the `tick_end` records give the next tick's
/// `shed_hist`: what the policy learned from each tick.
#[test]
fn golden_deadline() {
    let recs = tb_golden::case("deadline").unwrap();
    let mut st = ShedState::seeded(1);
    // (the same policy fed by the ticks' ends alone)
    let mut learned = ShedState::seeded(1);
    let mut cands: Vec<Candidate> = Vec::new();
    let mut budget = None;
    let (mut ticks, mut planned, mut with_shed, mut reduced) = (0, 0, 0, 0);
    let mut effort = Effort::Full;
    for r in &recs {
        match r.kind() {
            "tick" => {
                assert!(r.flag("deadline").unwrap());
                st.steps = r.int("tick").unwrap() as u64;
                st.rng = r.u64_le("rng").unwrap();
                cands.clear();
                budget = None;
            }
            "shed_hist" => {
                let h = r.nums("rate_hist").unwrap();
                st.rate_hist = [h[0], h[1], h[2]];
                let p = r.nums("pass_hist").unwrap_or_default();
                st.pass_n = p.len();
                st.pass_hist = [0.0; 5];
                st.pass_hist[..p.len()].copy_from_slice(&p);
                assert_eq!(learned.rate_hist, st.rate_hist, "tick {}", st.steps);
                assert_eq!(learned.pass_hist, st.pass_hist, "tick {}", st.steps);
                assert_eq!(learned.pass_n, st.pass_n, "tick {}", st.steps);
                learned.steps = st.steps;
                effort = Effort::Full;
            }
            "tick_end" => {
                // (`pass` is recorded once effort was shed; before, nothing compares it)
                let pass = r.num("pass").unwrap_or(0.0);
                assert_eq!(
                    r.flag("reduced").unwrap_or(false),
                    effort == Effort::Reduced
                );
                learned.observe(
                    r.num("mbs").unwrap(),
                    pass,
                    r.num("seconds").unwrap(),
                    effort,
                );
            }
            "shed_cand" => cands.push(Candidate {
                session: r.int("s").unwrap() as u32,
                priority: r.int("priority").unwrap() as i32,
                class: r.int("class").unwrap() as u8,
                mbs: r.num("mbs").unwrap(),
                pass: pass_of(r),
                first: !r.flag("have_ref").unwrap(),
            }),
            "shed_budget" => budget = Some(r.clone()),
            "shed" => {
                let mut shed = vec![false; cands.len()];
                let left = budget.as_ref().map_or(1.0, |b| b.num("budget").unwrap());
                let (n, got) = st.plan_with_budget(&cands, Some(left), 1.10, None, &mut shed);
                match (&budget, got) {
                    (Some(b), Some(g)) => {
                        assert_eq!(g.rate, b.num("rate").unwrap(), "tick {}", st.steps);
                        assert_eq!(g.allowed, b.num("allowed").unwrap());
                        assert_eq!(g.mbs, b.num("mbs").unwrap());
                        assert_eq!(g.pass, b.num("pass").unwrap());
                        assert_eq!(g.pass_cost, b.num("pass_cost").unwrap());
                        assert_eq!(g.effort == Effort::Reduced, b.flag("reduced").unwrap());
                        effort = g.effort;
                        reduced += usize::from(g.effort == Effort::Reduced);
                        // a picture is given up only in a tick at reduced effort, if the
                        // pass runs on any of its candidates
                        assert!(n == 0 || g.pass == 0.0 || g.effort == Effort::Reduced);
                        planned += 1;
                    }
                    (None, None) => {}
                    (b, g) => panic!("tick {}: budget {b:?} recorded, {g:?} planned", st.steps),
                }
                let ids: Vec<i64> = cands
                    .iter()
                    .zip(&shed)
                    .filter(|(_, s)| **s)
                    .map(|(c, _)| i64::from(c.session))
                    .collect();
                assert_eq!(ids, r.ints("shed").unwrap(), "tick {}", st.steps);
                assert_eq!(i64::from(n), r.int("shed_count").unwrap());
                ticks += 1;
                with_shed += usize::from(n > 0);
            }
            _ => {}
        }
    }
    assert!(
        ticks > 30 && planned > 10 && with_shed > 10 && reduced > 10,
        "{ticks} {planned} {with_shed} {reduced}"
    );
}

/// A candidate the second motion pass does not run on (an I picture, a session without the
/// pass, the policy's effort step off): what every candidate was before there was an effort
/// to shed.
fn cand(session: u32, priority: i32, class: u8, mbs: f64, first: bool) -> Candidate {
    Candidate {
        session,
        priority,
        class,
        mbs,
        pass: 0.0,
        first,
    }
}

/// A candidate of a session configured with the second motion pass: it runs on all of a P or
/// B picture.
fn pcand(session: u32, priority: i32, class: u8, mbs: f64) -> Candidate {
    Candidate {
        pass: if class == 2 { 0.0 } else { mbs },
        ..cand(session, priority, class, mbs, false)
    }
}

/// A state past the warm-up with a throughput of 1000 macroblocks per second.
fn warm(steps: u64) -> ShedState {
    ShedState {
        rate_hist: [500.0, 1000.0, 0.0],
        steps,
        ..ShedState::default()
    }
}

/// [`warm`] with the second pass measured to cost a tenth of a macroblock's other work.
fn warm_pass(steps: u64) -> ShedState {
    let mut st = warm(steps);
    st.pass_hist[0] = 0.1;
    st.pass_n = 1;
    st
}

fn effort(st: &mut ShedState, cands: &[Candidate], left_s: f64) -> (Vec<u32>, Budget) {
    let mut shed = vec![true; cands.len()];
    let (n, b) = st.plan_with_budget(cands, Some(left_s), 1.0, None, &mut shed);
    let ids: Vec<u32> = cands
        .iter()
        .zip(&shed)
        .filter(|(_, s)| **s)
        .map(|(c, _)| c.session)
        .collect();
    assert_eq!(n as usize, ids.len());
    let Some(b) = b else {
        panic!("no budget was planned");
    };
    (ids, b)
}

/// Effort before pictures. Two P pictures of 100 macroblocks at 1000 work a second, the pass
/// at a tenth: 220 at full effort, 200 at reduced.
#[test]
fn effort_is_shed_before_pictures() {
    let two = [pcand(0, 0, 1, 100.0), pcand(1, 0, 1, 100.0)];
    // time to spare, and the full tick fitting exactly: nothing changes
    for left in [1.0, 0.22] {
        let mut st = warm_pass(20);
        let (shed, b) = effort(&mut st, &two, left);
        assert_eq!((shed, b.effort), (vec![], Effort::Full), "{left}");
        assert_eq!((b.mbs, b.pass, b.pass_cost), (200.0, 200.0, 0.1));
    }
    // the full tick misses by less than the pass costs (220 against 219, 210 and 200 that
    // fit): the pass is dropped, no picture is given up
    for left in [0.219, 0.21, 0.2] {
        let mut st = warm_pass(20);
        let (shed, b) = effort(&mut st, &two, left);
        assert_eq!((shed, b.effort), (vec![], Effort::Reduced), "{left}");
    }
    // by more: the pass is dropped and only the remainder is given up (one picture where
    // 199 or 100 fit, not both)
    for left in [0.199, 0.15, 0.1] {
        let mut st = warm_pass(20);
        let (shed, b) = effort(&mut st, &two, left);
        assert_eq!((shed, b.effort), (vec![0], Effort::Reduced), "{left}");
    }
    // what the policy gave up of these before it had an effort to shed: a picture wherever
    // 200 did not fit, and none where they did
    for (left, want) in [(0.21, vec![]), (0.2, vec![]), (0.199, vec![0])] {
        let before = [cand(0, 0, 1, 100.0, false), cand(1, 0, 1, 100.0, false)];
        let (shed, b) = effort(&mut warm_pass(20), &before, left);
        assert_eq!((shed, b.effort), (want, Effort::Full), "{left}");
    }
    // the decision changes nothing of the state
    let mut st = warm_pass(20);
    effort(&mut st, &two, 0.15);
    assert_eq!(st, warm_pass(20));
}

/// Until the pass's cost is measured it counts for nothing: the first tick that does not fit
/// drops the pass and gives up what the policy gave up before.
#[test]
fn effort_with_the_cost_unknown() {
    let two = [pcand(0, 0, 1, 100.0), pcand(1, 0, 1, 100.0)];
    let (shed, b) = effort(&mut warm(20), &two, 0.2);
    assert_eq!((shed, b.effort, b.pass_cost), (vec![], Effort::Full, 0.0));
    let (shed, b) = effort(&mut warm(20), &two, 0.15);
    assert_eq!((shed, b.effort), (vec![0], Effort::Reduced));
}

/// Only where there is a pass to drop: key frames have none (and a session configured
/// without it, or the effort step turned off, gives candidates without).
#[test]
fn effort_needs_a_pass_to_drop() {
    let keys = [pcand(0, 0, 2, 100.0), pcand(1, 0, 2, 100.0)];
    let (shed, b) = effort(&mut warm_pass(20), &keys, 0.15);
    assert_eq!((shed, b.effort, b.pass), (vec![0], Effort::Full, 0.0));
    // one P picture among key frames: its pass is all there is to gain (10 of 310)
    let mixed = [
        pcand(0, 0, 2, 100.0),
        pcand(1, 0, 2, 100.0),
        pcand(2, 0, 1, 100.0),
    ];
    let (shed, b) = effort(&mut warm_pass(20), &mixed, 0.305);
    assert_eq!((shed, b.effort), (vec![], Effort::Reduced));
    let (shed, b) = effort(&mut warm_pass(20), &mixed, 0.295);
    assert_eq!((shed, b.effort), (vec![2], Effort::Reduced));
}

/// The pass's cost is learned from a tick at each effort: 1000 macroblocks with the pass in
/// 1.06 s and without it in 1 s say 0.06; the throughput is then counted in work, the same
/// at both efforts.
#[test]
fn observe_learns_the_pass() {
    let mut st = ShedState::default();
    st.observe(1000.0, 1000.0, 1.06, Effort::Full);
    assert_eq!(st.pass_cost(), 0.0);
    assert_eq!(st.rate_hist[0], 1000.0 / 1.06);
    st.steps += 1;
    st.observe(1000.0, 1000.0, 1.0, Effort::Reduced);
    assert!((st.pass_cost() - 0.06).abs() < 1e-12, "{}", st.pass_cost());
    assert_eq!(st.rate_hist[0], 1000.0);
    st.steps += 1;
    // a second reduced tick has no full tick left to compare with
    st.observe(1000.0, 1000.0, 1.0, Effort::Reduced);
    assert_eq!(st.pass_n, 1);
    st.steps += 1;
    // back at full effort: the other direction is a sample too (0.08 here; the smaller of
    // two is planned with), and the tick's work is its macroblocks and the pass
    st.observe(1000.0, 1000.0, 1.08, Effort::Full);
    assert_eq!(st.pass_n, 2);
    assert!((st.pass_cost() - 0.06).abs() < 1e-12);
    assert!((st.rate_hist[0] - 1060.0 / 1.08).abs() < 1e-9);
}

/// Which ticks are compared: close together, of about one size, the pass on a good part of
/// the full one; each tick once. A stalled tick is one sample, which the median leaves out.
#[test]
fn observe_compares_like_ticks() {
    let full = |st: &mut ShedState, mbs: f64, pass: f64, s: f64| {
        st.observe(mbs, pass, s, Effort::Full);
        st.steps += 1;
    };
    let reduced = |st: &mut ShedState, mbs: f64, s: f64| {
        st.observe(mbs, mbs, s, Effort::Reduced);
        st.steps += 1;
    };
    // sizes more than an eighth apart: no sample
    let mut st = ShedState::default();
    full(&mut st, 1000.0, 1000.0, 1.06);
    reduced(&mut st, 800.0, 0.8);
    assert_eq!(st.pass_n, 0);
    // a small tick in between (every second tick of a line-up of two frame rates): the
    // large ones are compared
    full(&mut st, 300.0, 300.0, 0.4);
    reduced(&mut st, 1000.0, 1.0);
    assert_eq!(st.pass_n, 1);
    assert!((st.pass_cost() - 0.06).abs() < 1e-12);
    // more than eight ticks apart: no sample
    let mut st = ShedState::default();
    full(&mut st, 1000.0, 1000.0, 1.06);
    st.steps += 8;
    reduced(&mut st, 1000.0, 1.0);
    assert_eq!(st.pass_n, 0);
    // the pass on less than a quarter of the full tick (key frames mostly): no sample
    let mut st = ShedState::default();
    full(&mut st, 1000.0, 200.0, 1.01);
    reduced(&mut st, 1000.0, 1.0);
    assert_eq!(st.pass_n, 0);
    // a reduced tick slower than the full one says the pass costs nothing, not less
    let mut st = ShedState::default();
    full(&mut st, 1000.0, 1000.0, 1.0);
    reduced(&mut st, 1000.0, 1.1);
    assert_eq!((st.pass_n, st.pass_cost()), (1, 0.0));
    // a stalled full tick says the most a sample may; among good samples it does not count
    let mut st = ShedState::default();
    for stall in [false, false, true, false, false] {
        full(&mut st, 1000.0, 1000.0, if stall { 5.0 } else { 1.06 });
        reduced(&mut st, 1000.0, 1.0);
    }
    assert_eq!(st.pass_n, 5);
    assert!(st.pass_hist.contains(&PASS_COST_MAX));
    assert!((st.pass_cost() - 0.06).abs() < 1e-12);
}

/// The policy as it was before it had an effort to shed (f030c84), for
/// [`effort_never_gives_up_more`]: macroblocks per second, the best of three; pictures given
/// up in order until the rest fits.
#[derive(Default)]
struct Before {
    rate_hist: [f64; 3],
}

impl Before {
    fn plan(&self, steps: u64, cands: &[Candidate], budget: f64, safety: f64) -> Vec<bool> {
        let mut shed = vec![false; cands.len()];
        let mb: f64 = cands.iter().map(|c| c.mbs).sum();
        let rate = self.rate_hist.iter().copied().fold(0.0, f64::max);
        if cands.is_empty() || rate <= 0.0 || steps < 16 {
            return shed;
        }
        let allowed = if budget > 0.0 {
            rate * budget / safety
        } else {
            0.0
        };
        if mb <= allowed {
            return shed;
        }
        let mut order: Vec<usize> = (0..cands.len()).collect();
        order.sort_by_key(|&k| {
            (
                cands[k].priority,
                cands[k].class,
                ShedState::rotation(steps, k as u64),
            )
        });
        let (mut left, mut last) = (mb, None);
        for i in order {
            if left <= allowed {
                break;
            }
            if cands[i].class == 2 && cands[i].first {
                continue;
            }
            shed[i] = true;
            left -= cands[i].mbs;
            last = Some(i);
        }
        if let Some(i) = last
            && budget > 0.0
            && left <= 0.0
        {
            shed[i] = false;
        }
        shed
    }

    fn observe(&mut self, mbs: f64, seconds: f64) {
        if mbs > 0.0 {
            self.rate_hist = [
                mbs / seconds.max(1e-6),
                self.rate_hist[0],
                self.rate_hist[1],
            ];
        }
    }
}

/// The property of the effort step: for the same ticks seen and the same candidates, the
/// policy never gives up a picture that the policy before it kept. Random line-ups on a
/// device model (a throughput that wanders, a pass of a random cost, stalled ticks), the new
/// policy deciding what is coded; the policy as it was sees every tick's macroblocks and
/// time and plans the same candidates. With the effort step off the two decide the same.
#[test]
fn effort_never_gives_up_more() {
    let mut rng = 0x1234_5678_9abc_def0u64;
    let mut next = move || {
        rng = rng
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (rng >> 11) as f64 / (1u64 << 53) as f64
    };
    let (mut fewer, mut reduced_ticks, mut gave_up) = (0u32, 0u32, 0u32);
    for run in 0..200 {
        let on = run % 4 != 0;
        let cost = 0.3 * next();
        let size = [99.0, 330.0, 1350.0, 3600.0, 8160.0];
        let n = 1 + (next() * 24.0) as usize;
        let sessions: Vec<(i32, f64, u32)> = (0..n)
            .map(|_| {
                (
                    (next() * 3.0) as i32,
                    size[(next() * 5.0) as usize],
                    (next() * 15.0) as u32,
                )
            })
            .collect();
        let all: f64 = sessions.iter().map(|s| s.1).sum();
        let base = all / (0.6 + 0.6 * next());
        let safety = 1.0 + 0.2 * next();
        let (mut st, mut before) = (ShedState::default(), Before::default());
        let mut have_ref = vec![false; n];
        for tick in 0..200u64 {
            let cands: Vec<Candidate> = sessions
                .iter()
                .enumerate()
                .filter(|_| next() < 0.9)
                .map(|(i, &(priority, mbs, phase))| {
                    let class = match (tick as u32 + phase) % 15 {
                        0 => 2,
                        k if k % 3 == 0 => 1,
                        _ => 0,
                    };
                    Candidate {
                        session: i as u32,
                        priority,
                        class,
                        mbs,
                        pass: if on && class != 2 { mbs } else { 0.0 },
                        first: !have_ref[i],
                    }
                })
                .collect();
            let budget = 1.3 * next() - 0.05;
            let mut shed = vec![false; cands.len()];
            let (count, b) = st.plan_with_budget(&cands, Some(budget), safety, None, &mut shed);
            let was = before.plan(tick, &cands, budget, safety);
            for (k, (new, old)) in shed.iter().zip(&was).enumerate() {
                assert!(!*new || *old, "run {run} tick {tick}: candidate {k}");
            }
            if !on {
                assert_eq!(shed, was, "run {run} tick {tick}: the effort step off");
            }
            let effort = b.map_or(Effort::Full, |b| b.effort);
            assert!(on || effort == Effort::Full);
            fewer += u32::from(shed != was);
            reduced_ticks += u32::from(effort == Effort::Reduced);
            gave_up += count;
            // the device: the tick's macroblocks, the pass on those it ran on, a throughput
            // within a tenth of the run's, one tick in fifty stalled
            let (mut mbs, mut pass) = (0.0, 0.0);
            for (c, _) in cands.iter().zip(&shed).filter(|(_, s)| !**s) {
                mbs += c.mbs;
                pass += c.pass;
                have_ref[c.session as usize] |= c.class != 0;
            }
            let work = match effort {
                Effort::Full => mbs + cost * pass,
                Effort::Reduced => mbs,
            };
            let stall = if next() < 0.02 { 3.0 } else { 1.0 };
            let seconds = stall * work / (base * (0.9 + 0.2 * next()));
            st.observe(mbs, pass, seconds, effort);
            before.observe(mbs, seconds);
            st.steps += 1;
        }
    }
    // (the runs do exercise it: ticks at reduced effort, pictures given up, and ticks where
    // the policy before gave up more)
    assert!(
        fewer > 200 && reduced_ticks > 2000 && gave_up > 2000,
        "{fewer} {reduced_ticks} {gave_up}"
    );
}

fn run(st: &mut ShedState, cands: &[Candidate], left_s: Option<f64>) -> (u32, Vec<u32>) {
    let mut shed = vec![true; cands.len()];
    let n = st.plan(cands, left_s, 1.0, None, &mut shed);
    let ids = cands
        .iter()
        .zip(&shed)
        .filter(|(_, s)| **s)
        .map(|(c, _)| c.session)
        .collect();
    (n, ids)
}

#[test]
fn deadline_table() {
    // name, steps, candidates, left_s, sessions shed (in candidate order)
    type Row = (&'static str, u64, Vec<Candidate>, Option<f64>, Vec<u32>);
    let two = || vec![cand(0, 0, 1, 100.0, false), cand(1, 0, 1, 100.0, false)];
    let rows: Vec<Row> = vec![
        // 200 mbs, 0.2 s * 1000 mb/s = 200 allowed: fits (mb <= allowed).
        ("fits exactly", 20, two(), Some(0.2), vec![]),
        ("fits", 20, two(), Some(1.0), vec![]),
        ("no deadline", 20, two(), None, vec![]),
        ("warm-up tick 15", 15, two(), Some(0.0), vec![]),
        ("no candidates", 20, vec![], Some(0.0), vec![]),
        // Priority first: the lower priority gives up, whatever its class.
        (
            "priority",
            20,
            vec![cand(0, 1, 0, 100.0, false), cand(1, 0, 2, 100.0, false)],
            Some(0.15),
            vec![1],
        ),
        // Class next: B before P before key.
        (
            "class B before P",
            20,
            vec![
                cand(0, 0, 2, 100.0, false),
                cand(1, 0, 1, 100.0, false),
                cand(2, 0, 0, 100.0, false),
            ],
            Some(0.25),
            vec![2],
        ),
        (
            "class P before key",
            20,
            vec![
                cand(0, 0, 2, 100.0, false),
                cand(1, 0, 1, 100.0, false),
                cand(2, 0, 0, 100.0, false),
            ],
            Some(0.15),
            vec![1, 2],
        ),
        // Rotation: at tick 20, rot = k + 140; the lowest k goes first.
        (
            "rotation",
            20,
            vec![
                cand(0, 0, 0, 100.0, false),
                cand(1, 0, 0, 100.0, false),
                cand(2, 0, 0, 100.0, false),
            ],
            Some(0.25),
            vec![0],
        ),
        // Rotation wraps: at steps 142857, rot = (k + 999999) % 1000003, so k = 4 gives 0.
        (
            "rotation wraps",
            142_857,
            vec![
                cand(0, 0, 0, 100.0, false),
                cand(1, 0, 0, 100.0, false),
                cand(2, 0, 0, 100.0, false),
                cand(3, 0, 0, 100.0, false),
                cand(4, 0, 0, 100.0, false),
            ],
            Some(0.45),
            vec![4],
        ),
        // A key frame without reference is never given up.
        (
            "first key kept",
            20,
            vec![cand(0, 0, 2, 100.0, true), cand(1, 0, 2, 100.0, false)],
            Some(0.05),
            vec![1],
        ),
        // Time left: everything would go, so the last one shed is coded after all.
        ("one coded while time left", 20, two(), Some(0.01), vec![0]),
        // Past the deadline: everything that may be given up is.
        ("late: all", 20, two(), Some(-0.5), vec![0, 1]),
        ("late at zero", 20, two(), Some(0.0), vec![0, 1]),
        (
            "late: first key kept",
            20,
            vec![
                cand(0, 0, 2, 100.0, true),
                cand(1, 0, 0, 100.0, false),
                cand(2, 0, 2, 100.0, false),
            ],
            Some(-1.0),
            vec![1, 2],
        ),
        // Time left but a protected key frame remains: left > 0, nothing is taken back.
        (
            "time left, protected remains",
            20,
            vec![cand(0, 0, 2, 100.0, true), cand(1, 0, 1, 100.0, false)],
            Some(0.01),
            vec![1],
        ),
    ];
    for (name, steps, cands, left, want) in rows {
        let mut st = warm(steps);
        let (n, got) = run(&mut st, &cands, left);
        assert_eq!(got, want, "{name}");
        assert_eq!(n as usize, want.len(), "{name}");
        assert_eq!(st, warm(steps), "{name}: state unchanged");
    }
}

#[test]
fn deadline_safety_and_best_rate() {
    // The best of the three rates counts: 1000 mb/s; safety 2 halves what fits.
    let cands = [cand(0, 0, 1, 100.0, false), cand(1, 0, 0, 100.0, false)];
    let mut st = warm(16);
    let mut shed = [false; 2];
    assert_eq!(st.plan(&cands, Some(0.2), 1.0, None, &mut shed), 0);
    assert_eq!(st.plan(&cands, Some(0.2), 2.0, None, &mut shed), 1);
    assert_eq!(shed, [false, true]);
}

#[test]
fn empty_history_never_sheds() {
    let cands = [cand(0, 0, 1, 100.0, false)];
    let mut st = ShedState {
        steps: 100,
        ..ShedState::default()
    };
    let mut shed = [true];
    assert_eq!(st.plan(&cands, Some(-1.0), 1.0, None, &mut shed), 0);
    assert_eq!(shed, [false]);
}

#[test]
fn hook_ignores_deadline_and_warmup() {
    // p = 1: every candidate but a first key frame is given up, at tick 0, without deadline.
    let cands = [
        cand(0, 0, 2, 99.0, true),
        cand(1, 0, 2, 99.0, false),
        cand(2, 0, 0, 99.0, false),
    ];
    let mut st = ShedState::seeded(1);
    let rng0 = st.rng;
    let mut shed = [false; 3];
    assert_eq!(st.plan(&cands, None, 1.1, Some(1.0), &mut shed), 2);
    assert_eq!(shed, [false, true, true]);
    // One draw per candidate, the protected one included.
    let mut r = rng0;
    for _ in 0..3 {
        r = r
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
    }
    assert_eq!(st.rng, r);
    // p <= 0 is no hook (C++: force_shed > 0).
    let mut st2 = warm(20);
    assert_eq!(st2.plan(&cands, None, 1.1, Some(0.0), &mut shed), 0);
    assert_eq!(st2.rng, 0);
}

#[test]
fn observe_shifts_history() {
    let mut st = ShedState::default();
    let full = Effort::Full;
    st.observe(100.0, 100.0, 0.5, full);
    assert_eq!(st.rate_hist, [200.0, 0.0, 0.0]);
    st.observe(300.0, 300.0, 1.0, full);
    assert_eq!(st.rate_hist, [300.0, 200.0, 0.0]);
    st.observe(0.0, 0.0, 1.0, full); // coded nothing: unchanged
    assert_eq!(st.rate_hist, [300.0, 200.0, 0.0]);
    st.observe(50.0, 50.0, 0.25, full);
    assert_eq!(st.rate_hist, [200.0, 300.0, 200.0]);
    st.observe(1.0, 1.0, 0.0, full); // at least a microsecond
    assert_eq!(st.rate_hist, [1.0 / 1e-6, 200.0, 300.0]);
    st.observe(1.0, 1.0, -3.0, full);
    assert_eq!(st.rate_hist[0], 1.0 / 1e-6);
    assert_eq!(st.steps, 0);
    // (ticks at full effort alone sample nothing)
    assert_eq!((st.pass_n, st.pass_cost()), (0, 0.0));
}
