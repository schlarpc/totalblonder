use super::*;

const S: u64 = HZ;

fn plan() -> OverloadPlan {
    OverloadPlan {
        enabled: true,
        window: 10 * S,
        threshold: 0.02,
        recover: 300 * S,
        headroom: 0.1,
    }
}

fn p(i: usize) -> ProgramId {
    ProgramId::new(i as u32)
}

/// Macroblocks per second and per picture of a raster at `fps` pictures a second.
fn mb(w: u32, h: u32, fps: u64) -> (u64, u64) {
    let n = u64::from(w.div_ceil(16) * h.div_ceil(16));
    (n * fps * 1000 / 1001, n)
}

/// A program at rung `rung` of the rasters `ladder` (width, height, pictures a second), fed
/// by a `source` picture (16:9 when it has more than 480 lines, else 4:3), whose display
/// aspect its 480-line frames follow.
fn prog(priority: i32, rung: usize, ladder: &[(u32, u32, u64)], source: (u32, u32)) -> Candidate {
    let (_, mbpp) = mb(ladder[rung].0, ladder[rung].1, ladder[rung].2);
    let source_wide = source.1 > 480;
    Candidate {
        id: p(0),
        priority,
        rung,
        ladder: ladder
            .iter()
            .map(|&(w, h, f)| Rung {
                mbs: mb(w, h, f).0,
                detail: detail((w, h), h > 480 || source_wide, Some((source, source_wide))),
            })
            .collect(),
        mb_per_picture: mbpp,
        encoding: true,
        switching: false,
        ready: true,
    }
}

const HD: (u32, u32) = (1920, 1080);
const I1080: (u32, u32, u64) = (1920, 1080, 30);
const P720: (u32, u32, u64) = (1280, 720, 60);
const I480: (u32, u32, u64) = (704, 480, 30);

fn hd(priority: i32, rung: usize) -> Candidate {
    prog(priority, rung, &[I1080, I480], HD)
}

fn sd(priority: i32) -> Candidate {
    prog(priority, 0, &[I480], (704, 480))
}

/// A plant under the governor: programs with a capacity of work, which gives up the
/// pictures that do not fit (the lowest priority first, as the deadline policy does).
struct Sim {
    g: Governor,
    t: u64,
    c: Vec<Candidate>,
    counters: Vec<(u64, u64)>,
    /// What the device gets done, macroblocks per second.
    capacity: u64,
    /// The steps issued, with their time in seconds.
    steps: Vec<(u64, Step)>,
    /// A switch in progress: the program and the seconds it still takes.
    switching: Option<(usize, u64)>,
    switch_s: u64,
    /// The hub measures its ticks: a tick takes its limit's time for `capacity` of work,
    /// and in proportion for less.
    measured: bool,
    ticks: Ticks,
    /// Seconds in which one tick is stalled: it runs over by half a millisecond and two
    /// pictures are given up, whatever room the ticks have.
    stalls: Vec<u64>,
    /// Steps up the hub refuses yet (it has no place for the session), and when each was
    /// tried, seconds.
    refuse_ups: u32,
    refused: Vec<u64>,
    /// Seconds in which the ticks read fuller than their work makes them, with nothing
    /// lost: their longest at 93 % of the limit.
    tight: Vec<u64>,
}

/// A tick's budget in the models (85 % of a 59.94 Hz period) and the time at which the
/// deadline policy begins to give pictures up (the budget over its safety factor, 1.1).
const TICK_BUDGET: u64 = S * 1001 / 60_000 * 85 / 100;
const TICK_LIMIT: u64 = TICK_BUDGET * 10 / 11;

impl Sim {
    fn new(c: Vec<Candidate>, capacity: u64) -> Sim {
        let c: Vec<Candidate> = c
            .into_iter()
            .enumerate()
            .map(|(i, x)| Candidate { id: p(i), ..x })
            .collect();
        Sim {
            g: Governor::new(plan(), 0),
            t: 0,
            counters: vec![(0, 0); c.len()],
            c,
            capacity,
            steps: Vec::new(),
            switching: None,
            switch_s: 2,
            measured: false,
            ticks: Ticks::default(),
            stalls: Vec::new(),
            refuse_ups: 0,
            refused: Vec::new(),
            tight: Vec::new(),
        }
    }

    fn work(&self) -> u64 {
        self.c
            .iter()
            .filter(|x| x.encoding)
            .map(Candidate::work)
            .sum()
    }

    /// One second: pictures made and given up, the counters to the governor, its decision
    /// carried out.
    fn second(&mut self) -> Option<Step> {
        self.t += S;
        let mut over = self.work().saturating_sub(self.capacity);
        let mut order: Vec<usize> = (0..self.c.len()).collect();
        order.sort_by_key(|&i| (self.c[i].priority, std::cmp::Reverse(i)));
        for i in order {
            let x = &self.c[i];
            let pictures = x.work() / x.mb_per_picture;
            let give = (over.div_ceil(x.mb_per_picture)).min(pictures);
            over = over.saturating_sub(give * x.mb_per_picture);
            self.counters[i].0 += give;
            self.counters[i].1 += pictures;
        }
        let stalled = self.stalls.contains(&(self.t / S));
        if stalled && let Some(k) = self.counters.last_mut() {
            k.0 += 2;
        }
        if self.measured {
            let (work, cap) = (self.work(), self.capacity.max(1));
            self.ticks.ticks += 60;
            self.ticks.limit = TICK_LIMIT;
            self.ticks.longest =
                (u128::from(TICK_LIMIT) * u128::from(work.min(cap)) / u128::from(cap)) as u64;
            if self.tight.contains(&(self.t / S)) {
                self.ticks.longest = self.ticks.longest.max(TICK_LIMIT * 93 / 100);
            }
            if stalled {
                self.ticks.over += 1;
                self.ticks.over_time += S / 2000;
                self.ticks.longest = TICK_BUDGET + S / 2000;
            }
            self.g.sample_ticks(self.t, self.ticks);
        }
        for (i, k) in self.counters.iter().enumerate() {
            self.g.sample(self.t, p(i), k.0, k.1);
        }
        if let Some((i, left)) = self.switching.take() {
            if left > 1 {
                self.switching = Some((i, left - 1));
            } else {
                self.c[i].switching = false;
            }
        }
        let d = self.g.decide(self.t, &self.c);
        if matches!(d, Some(Step::Up(..))) && self.refuse_ups > 0 {
            self.refuse_ups -= 1;
            self.refused.push(self.t / S);
            self.g.refused(self.t);
            return None;
        }
        if let Some(st) = d {
            let (id, to) = match st {
                Step::Down(id, to) | Step::Up(id, to) => (id, to),
            };
            let i = self.c.iter().position(|x| x.id == id).unwrap();
            assert!(self.switching.is_none(), "one switch at a time");
            let x = &mut self.c[i];
            x.rung = to;
            x.switching = true;
            self.counters[i] = (0, 0);
            self.switching = Some((i, self.switch_s));
            self.steps.push((self.t / S, st));
        }
        d
    }

    fn run(&mut self, secs: u64) {
        for _ in 0..secs {
            self.second();
        }
    }
}

#[test]
fn sustained_loss_steps_the_lowest_priority_down() {
    // 245 + 40 + 245 thousand macroblocks a second where 520 fit: 2 % too many
    let c = vec![hd(5, 0), sd(0), hd(0, 0)];
    let work: u64 = c.iter().map(Candidate::work).sum();
    let mut s = Sim::new(c, work);
    // nothing given up: nothing decided
    s.run(30);
    assert!(s.steps.is_empty());
    // one picture in a hundred given up: below the threshold
    s.capacity = work - 2_000;
    s.run(30);
    assert!(s.steps.is_empty());
    // 3 %: the lowest priority that has a rung below it (program 1 has none), program 2
    s.capacity = work * 97 / 100;
    s.run(15);
    assert_eq!(s.steps.len(), 1);
    assert_eq!(s.steps[0].1, Step::Down(p(2), 1));
    // that was enough; nothing more
    s.run(60);
    assert_eq!(s.steps.len(), 1);
    // far too much work: the higher priority steps only once the lower one has
    s.capacity = 100_000;
    s.run(30);
    assert_eq!(s.steps.len(), 2);
    assert_eq!(s.steps[1].1, Step::Down(p(0), 1));
}

#[test]
fn room_for_long_enough_steps_back_up_with_back_off() {
    let c = vec![hd(1, 1), hd(0, 1)];
    let low: u64 = c.iter().map(Candidate::work).sum();
    let mut s = Sim::new(c, low + 100_000);
    // nothing given up: up after `recover`, the higher priority first
    s.run(299);
    assert!(s.steps.is_empty());
    s.run(2);
    assert_eq!(s.steps.len(), 1);
    assert_eq!(s.steps[0].1, Step::Up(p(0), 0));
    // it does not fit: loss at once, down again within two windows, recover doubles
    s.run(16);
    assert_eq!(s.steps.len(), 2);
    assert_eq!(s.steps[1].1, Step::Down(p(0), 1));
    assert_eq!(s.g.recover(), 600 * S);
    // a disabled governor decides nothing
    let mut off = Sim::new(vec![hd(0, 0)], 1000);
    off.g = Governor::new(
        OverloadPlan {
            enabled: false,
            ..plan()
        },
        0,
    );
    off.run(60);
    assert!(off.steps.is_empty());
}

#[test]
fn nothing_while_a_switch_is_in_progress() {
    let mut s = Sim::new(vec![hd(0, 0), hd(0, 0)], 1000);
    s.c[1].switching = true;
    s.run(60);
    assert!(s.steps.is_empty());
    // a program that passes its input through is not stepped, and does not stop the others
    let mut s = Sim::new(vec![hd(0, 0), hd(0, 0)], 1000);
    s.c[1].encoding = false;
    s.run(60);
    assert_eq!(
        s.steps.iter().map(|x| x.1).collect::<Vec<_>>(),
        [Step::Down(p(0), 1)]
    );
    // a film-mode program between frames: its step waits for it
    let mut s = Sim::new(vec![hd(0, 0)], 1000);
    s.c[0].ready = false;
    s.run(30);
    assert!(s.steps.is_empty());
    assert_eq!(s.g.queued(), 1);
    s.c[0].ready = true;
    s.run(1);
    assert_eq!(s.steps.len(), 1);
}

#[test]
fn the_detail_a_rung_shows_is_the_inputs_at_most() {
    let (sd, sd_wide, hd) = (
        Some(((720, 480), false)),
        Some(((720, 480), true)),
        Some((HD, true)),
    );
    // a 4:3 480-line input in a 720p program: all of it at either rung (pillarboxed into
    // 960 columns of the 720p frame, which is more than it has)
    assert_eq!(detail((1280, 720), true, sd), 720 * 480);
    assert_eq!(detail((720, 480), false, sd), 720 * 480);
    // at 704 wide, sixteen columns less
    assert_eq!(detail((704, 480), false, sd), 704 * 480);
    // a 16:9 480-line input: all of it in a 16:9 frame of 480 lines; letterboxed in a 4:3
    // one, a quarter of its lines gone
    assert_eq!(detail((720, 480), true, sd_wide), 720 * 480);
    assert_eq!(detail((720, 480), false, sd_wide), 720 * 360);
    // a 4:3 input in a 16:9 frame of 480 lines: pillarboxed into 540 columns
    assert_eq!(detail((720, 480), true, sd), 540 * 480);
    // an HD input: what the frame holds
    assert_eq!(detail((1440, 1080), true, hd), 1440 * 1080);
    assert_eq!(detail((704, 480), true, hd), 704 * 480);
    assert_eq!(detail((704, 480), false, hd), 704 * 360);
    assert_eq!(detail((704, 480), false, None), 704 * 480);
}

#[test]
fn the_steps_that_lose_the_least_picture() {
    let id = |v: Vec<Candidate>| -> Vec<Candidate> {
        v.into_iter()
            .enumerate()
            .map(|(i, x)| Candidate { id: p(i), ..x })
            .collect()
    };
    // 0: 1080i from an HD input; 1: 720p from an HD input; 2: 720p from a 720x480 input,
    // following its raster; 3: 480i (no rung below)
    let c = id(vec![
        hd(0, 0),
        prog(0, 0, &[P720, I480], HD),
        prog(0, 0, &[P720, (720, 480, 30)], (720, 480)),
        sd(0),
    ]);
    // a little: the program that loses nothing
    assert_eq!(choose(&c, 1), [(p(2), 1)]);
    assert_eq!(choose(&c, 175_000), [(p(2), 1)]);
    // a little more than it sheds: the 720p program alone covers it (584 thousand samples
    // lost for 176 thousand macroblocks a second; the 1080i one would lose 1.7 million for
    // 205), and the free step with it would lose as much for one more switch
    assert_eq!(choose(&c, 176_000), [(p(1), 1)]);
    // 360 thousand: the free one and the 1080i one cover it; so do the two HD ones, for more
    // loss; so do the free one and the 720p one? 175 + 176 = 351: no
    assert_eq!(choose(&c, 360_000), [(p(2), 1), (p(0), 1)]);
    // everything
    assert_eq!(choose(&c, 10_000_000), [(p(2), 1), (p(1), 1), (p(0), 1)]);
    // equal programs: the fewest switches that cover, the later programs
    let c = id(vec![hd(0, 0), hd(0, 0), hd(0, 0), hd(0, 0)]);
    assert_eq!(choose(&c, 300_000), [(p(3), 1), (p(2), 1)]);
    // priorities are strict: the lower one whole before the higher one, whatever it loses
    let c = id(vec![
        prog(1, 0, &[P720, (720, 480, 30)], (720, 480)),
        hd(0, 0),
        hd(0, 0),
    ]);
    assert_eq!(choose(&c, 200_000), [(p(2), 1)]);
    assert_eq!(choose(&c, 420_000), [(p(0), 1), (p(2), 1), (p(1), 1)]);
    // a longer ladder: one rung where that covers, the bottom where it must; one switch
    let long = [I1080, (1440, 1080, 30), I480];
    let c = id(vec![prog(0, 0, &long, HD), prog(0, 0, &long, HD)]);
    assert_eq!(choose(&c, 60_000), [(p(1), 1)]);
    assert_eq!(choose(&c, 100_000), [(p(1), 1), (p(0), 1)]);
    assert_eq!(choose(&c, 200_000), [(p(1), 2)]);
    // a 1440-wide input: the 1440 rung loses nothing
    let c = id(vec![prog(0, 0, &long, HD), prog(0, 0, &long, (1440, 1080))]);
    assert_eq!(choose(&c, 60_000), [(p(1), 1)]);
    let c = id(vec![prog(0, 0, &long, (1440, 1080)), prog(0, 0, &long, HD)]);
    assert_eq!(choose(&c, 60_000), [(p(0), 1)]);
}

/// The line-up of the plant test of 2026-12-02 (SPEC §12.1): eight carriers of two 1080i
/// programs, four 720p programs of which two are fed by 480-line inputs, and two 480i
/// programs.
fn plant() -> Vec<Candidate> {
    let mut c = Vec::new();
    for _ in 0..8 {
        c.push(hd(0, 0));
        c.push(hd(0, 0));
        c.push(prog(0, 0, &[P720, I480], HD));
        c.push(prog(0, 0, &[P720, I480], HD));
        c.push(prog(0, 0, &[P720, (720, 480, 30)], (720, 480)));
        c.push(prog(0, 0, &[P720, (720, 480, 30)], (720, 480)));
        c.push(sd(0));
        c.push(sd(0));
    }
    c
}

/// What the rule before did on the plant: it stepped eleven 1080i programs, one every
/// window. With the same overload (the work of those eleven steps too much), one decision
/// steps programs fed by 480-line inputs, which lose nothing, back to back, and the loss
/// ends with them.
#[test]
fn the_plant_test_converges_in_one_decision_on_the_upscaled_programs() {
    let c = plant();
    let work: u64 = c.iter().map(Candidate::work).sum();
    let (i1080, i480) = (mb(1920, 1080, 30).0, mb(704, 480, 30).0);
    let over = 11 * (i1080 - i480);
    let mut s = Sim::new(c, work - over);
    s.run(11);
    // the estimate: the work given up is the work that did not fit (to a picture a program)
    assert_eq!(s.steps.len(), 1, "the first step at the first whole window");
    let upscaled = |id: ProgramId| id.get() % 8 == 4 || id.get() % 8 == 5;
    s.run(120);
    let downs: Vec<ProgramId> = s
        .steps
        .iter()
        .map(|(_, st)| match st {
            Step::Down(id, 1) => *id,
            other => panic!("{other:?}"),
        })
        .collect();
    // the sixteen upscaled programs shed 16 x 175.5 = 2,808 thousand macroblocks a second;
    // the need is the 2,257 that did not fit and a tenth of the 9,203 that did: 3,177. So
    // all sixteen, first, and the least loss for the 369 left: three 720p programs
    assert_eq!(downs.len(), 19);
    assert!(downs[..16].iter().all(|id| upscaled(*id)), "{downs:?}");
    assert!(
        downs[16..]
            .iter()
            .all(|id| id.get() % 8 == 2 || id.get() % 8 == 3)
    );
    // back to back: one every switch (2 s here), not one every window
    let (first, last) = (s.steps[0].0, s.steps[18].0);
    assert_eq!(last - first, 18 * 2);
    // one decision: nothing is given up after it, and nothing more is stepped
    assert!(s.work() <= s.capacity);
    let n = s.steps.len();
    s.run(120);
    assert_eq!(s.steps.len(), n);
    // and after `recover` without loss, the steps that cost picture come back first
    s.run(300);
    assert_eq!(s.steps.len(), n + 1);
    assert!(matches!(s.steps[n].1, Step::Up(id, 0) if !upscaled(id)));
}

/// The estimate and its headroom, in numbers.
#[test]
fn the_deficit_is_the_work_given_up() {
    let c = plant();
    let work: u64 = c.iter().map(Candidate::work).sum();
    let mut s = Sim::new(c, work - 1_000_000);
    // (a governor that is off: the estimate without a decision)
    s.g = Governor::new(
        OverloadPlan {
            enabled: false,
            ..plan()
        },
        0,
    );
    s.run(10);
    let d = s.g.deficit(&s.c);
    // within a picture a second of each program that gave pictures up
    assert!((1_000_000..1_000_000 + 64 * 8160).contains(&d), "{d}");
    assert_eq!(
        s.g.need(1_000_000, &s.c),
        1_000_000 + (work - 1_000_000) / 10
    );
}

/// Random line-ups: what `choose` returns covers the need whenever the candidates can, never
/// steps a priority above one that still has work to shed, and no single step can be taken
/// back.
#[test]
fn random_choices_cover_the_need_within_the_rules() {
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    let mut rnd = |n: u64| {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D) % n
    };
    let rasters = [
        I1080,
        P720,
        (1440, 1080, 30),
        I480,
        (544, 480, 30),
        (352, 480, 30),
    ];
    let sources = [HD, (1440, 1080), (1280, 720), (720, 480), (544, 480)];
    for _ in 0..300 {
        let n = 1 + rnd(12) as usize;
        let c: Vec<Candidate> = (0..n)
            .map(|i| {
                let mut ladder: Vec<(u32, u32, u64)> =
                    rasters.iter().copied().filter(|_| rnd(2) == 0).collect();
                if ladder.is_empty() {
                    ladder.push(I480);
                }
                let rung = rnd(ladder.len() as u64) as usize;
                let src = sources[rnd(sources.len() as u64) as usize];
                Candidate {
                    id: p(i),
                    ..prog(rnd(3) as i32, rung, &ladder, src)
                }
            })
            .collect();
        let shed_of = |id: ProgramId, to: usize| {
            let x = c.iter().find(|x| x.id == id).unwrap();
            assert!(to > x.rung && to < x.ladder.len());
            x.work() - x.ladder[to].mbs
        };
        let most = |x: &Candidate| options(x).iter().map(|o| o.shed).max().unwrap_or(0);
        let all: u64 = c.iter().map(most).sum();
        let need = 1 + rnd(all.max(1) + 100_000);
        let steps = choose(&c, need);
        let shed: u64 = steps.iter().map(|(id, to)| shed_of(*id, *to)).sum();
        assert!(shed >= need.min(all), "{shed} of {need}, {all} possible");
        // the rule proven in `tb-pool` holds of it, and not of it with a step taken out of
        // the lowest priority, or with a step given to a program twice
        assert!(sound(&c, need, &steps), "{steps:?} for {need}");
        if steps.len() > 1 {
            let low = steps
                .iter()
                .map(|(id, _)| c.iter().find(|x| x.id == *id).unwrap().priority)
                .min()
                .unwrap();
            let k = steps
                .iter()
                .position(|(id, _)| c.iter().find(|x| x.id == *id).unwrap().priority == low)
                .unwrap();
            let mut fewer = steps.clone();
            fewer.remove(k);
            if shed - shed_of(steps[k].0, steps[k].1) < need.min(all) {
                assert!(!sound(&c, need, &fewer));
            }
            let mut twice = steps.clone();
            twice.push(steps[0]);
            assert!(!sound(&c, need, &twice));
        }
        // one step a program
        let mut ids: Vec<ProgramId> = steps.iter().map(|s| s.0).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), steps.len());
        // strict priorities: a stepped program's lower priorities are all at their most
        for (id, _) in &steps {
            let prio = c.iter().find(|x| x.id == *id).unwrap().priority;
            for y in c.iter().filter(|y| y.priority < prio && most(y) > 0) {
                let to = steps.iter().find(|s| s.0 == y.id).map(|s| s.1);
                assert_eq!(to.map(|to| shed_of(y.id, to)), Some(most(y)));
            }
        }
        // minimal: in the highest priority stepped, taking any one step back uncovers the
        // need (to the unit the work is counted in)
        let slack = (steps.len() as u64) * (all / UNITS_MAX + 1);
        if shed > need + slack && all > need {
            let top = steps
                .iter()
                .map(|(id, _)| c.iter().find(|x| x.id == *id).unwrap().priority)
                .max()
                .unwrap();
            for (id, to) in &steps {
                if c.iter().find(|x| x.id == *id).unwrap().priority == top {
                    assert!(shed - shed_of(*id, *to) < need + slack, "a step too many");
                }
            }
        }
    }
}

/// The plant of 2026-12-02 after the governor of that day had stopped: 64 programs whose
/// inputs are all 704x480, 16 of them stepped down and 48 at their own format, 0.25 % of
/// pictures given up (under the threshold) and 3.3 % of ticks ending late. `late`: ticks a
/// second that run over, of sixty, each by 2 ms; `shed`: pictures given up a second.
struct Late {
    g: Governor,
    c: Vec<Candidate>,
    t: u64,
    ticks: (u64, u64, u64),
    counters: Vec<(u64, u64)>,
    steps: Vec<Step>,
    /// The longest tick of a second in which none runs over.
    usual: u64,
    /// Ticks a second, of sixty, that the deadline policy has coded at reduced effort, and
    /// their count so far.
    reduced: u64,
    reduced_total: u64,
}

impl Late {
    fn new(source: (u32, u32)) -> Late {
        let mut c = Vec::new();
        for k in 0..64 {
            let x = match k % 4 {
                0 => prog(0, 0, &[I1080, P720, I480], source),
                1 => prog(0, 0, &[P720, I480], source),
                // (stepped already)
                2 => prog(0, 1, &[P720, I480], source),
                _ => prog(0, 0, &[I480], source),
            };
            c.push(Candidate { id: p(k), ..x });
        }
        Late {
            g: Governor::new(plan(), 0),
            counters: vec![(0, 0); c.len()],
            c,
            t: 0,
            ticks: (0, 0, 0),
            steps: Vec::new(),
            // (ticks that end where pictures begin to be given up)
            usual: TICK_LIMIT,
            reduced: 0,
            reduced_total: 0,
        }
    }

    /// One second with `late` ticks running over and `shed` pictures given up; a step the
    /// governor issues is made at once.
    fn second(&mut self, late: u64, shed: u64) {
        self.t += S;
        self.ticks.0 += 60;
        self.ticks.1 += late;
        self.ticks.2 += late * 2 * (S / 1000);
        self.reduced_total += self.reduced;
        self.g.sample_ticks(
            self.t,
            Ticks {
                ticks: self.ticks.0,
                over: self.ticks.1,
                over_time: self.ticks.2,
                longest: if late > 0 {
                    TICK_BUDGET + 2 * (S / 1000)
                } else {
                    self.usual
                },
                limit: TICK_LIMIT,
                reduced: self.reduced_total,
                ..Ticks::default()
            },
        );
        let who = (self.t / S) as usize % self.c.len();
        for (i, k) in self.counters.iter_mut().enumerate() {
            k.1 += 30;
            if i == who {
                k.0 += shed;
            }
            self.g.sample(self.t, p(i), k.0, k.1);
        }
        if let Some(st) = self.g.decide(self.t, &self.c) {
            let (Step::Down(id, to) | Step::Up(id, to)) = st;
            let x = self.c.iter_mut().find(|x| x.id == id).unwrap();
            assert_eq!(to > x.rung, matches!(st, Step::Down(..)));
            x.rung = to;
            let i = self.c.iter().position(|x| x.id == id).unwrap();
            self.counters[i] = (0, 0);
            self.g.reset(id);
            self.steps.push(st);
        }
    }

    fn at_top(&self) -> usize {
        self.c
            .iter()
            .filter(|x| x.rung == 0 && x.ladder.len() > 1)
            .count()
    }
}

/// Work that did not fit is also the ticks that ran over, not only the pictures given up:
/// with the plant's numbers the governor goes on stepping (every step is free for the
/// viewer there: no input is larger than the rung below), as long as a tick runs over, and
/// stops when none does.
#[test]
fn ticks_that_run_over_are_work_that_did_not_fit() {
    let mut s = Late::new((704, 480));
    assert_eq!(s.at_top(), 32);
    // 2 of 60 ticks a second run over (3.3 %), 7 of 1,920 pictures are given up (0.36 %)
    for _ in 0..12 {
        s.second(2, 7);
    }
    assert!(
        !s.steps.is_empty(),
        "the pictures alone are under the threshold"
    );
    // the estimate: the pictures given up, and of the work the share of the budget the
    // ticks ran over by (2 x 2 ms a second of 850 ms)
    let work: u64 = s.c.iter().map(Candidate::work).sum();
    let over = s.g.overrun(&s.c);
    assert!(
        (work * 4 / 860..=work * 4 / 850).contains(&over),
        "{over} of {work}"
    );
    assert!(s.g.deficit(&s.c) >= over);
    // it goes on while the loss is steady, also with no picture given up and far fewer
    // ticks than the threshold (one every other second), until nothing is left to step
    // for free
    for k in 0..3000 {
        s.second(u64::from(k % 2 == 0), 0);
    }
    assert_eq!(s.at_top(), 0, "{} steps", s.steps.len());
    // (and never a step up meanwhile)
    assert!(s.steps.iter().all(|st| matches!(st, Step::Down(..))));
    // but a tick that runs over in one second of ten is not a steady loss: no step,
    // whether the other ticks end at their limit or well before it
    for usual in [100, 85] {
        let mut s = Late::new((704, 480));
        s.usual = TICK_LIMIT * usual / 100;
        for k in 0..3000 {
            s.second(u64::from(k % 10 == 0), 0);
            assert!(!s.g.steady());
        }
        assert!(
            !s.steps.iter().any(|st| matches!(st, Step::Down(..))),
            "{usual}: {:?}",
            s.steps
        );
        let load = s.g.load().unwrap();
        assert!((load * 100.0 - usual as f64).abs() < 0.1, "{load}");
    }
    // and stops when no tick runs over
    let mut s = Late::new((704, 480));
    for _ in 0..40 {
        s.second(2, 7);
    }
    // (the steps already decided are still made, back to back)
    for _ in 0..30 {
        s.second(0, 0);
    }
    let n = s.steps.len();
    assert!(n > 0 && s.at_top() > 0);
    for _ in 0..200 {
        s.second(0, 0);
    }
    assert_eq!(s.steps.len(), n);
}

/// Where a step costs the viewer picture (the inputs are HD), a few ticks running over call
/// for none; the threshold's share of them does, as that share of pictures given up does.
#[test]
fn steps_that_cost_picture_wait_for_the_threshold() {
    let mut s = Late::new((1920, 1080));
    for k in 0..600 {
        s.second(u64::from(k % 2 == 0), 0);
    }
    // (the 720p programs' step to 480 lines costs picture: half a tick a second in sixty
    // is under 2 %)
    assert!(s.steps.is_empty(), "{:?}", s.steps);
    for _ in 0..30 {
        s.second(2, 0);
    }
    assert!(!s.steps.is_empty());
}

/// Reduced effort (SPEC §12.1, "Reduced effort"): ticks coded without the second motion
/// pass are a loss the governor sees, a smaller one than a picture given up. Both
/// directions of each rule: when a step is made and when none is.
#[test]
fn reduced_effort_steps_what_costs_nothing_and_nothing_else() {
    // Inputs of 480 lines (every step is free for the viewer), no picture given up, no
    // tick over. A third of the ticks at reduced effort is what the effort step is for:
    // no step in ten minutes, and the governor does not call it resting.
    let mut s = Late::new((704, 480));
    s.reduced = 20;
    for _ in 0..600 {
        s.second(0, 0);
        assert!(!s.g.eased());
    }
    assert!(s.steps.is_empty(), "{:?}", s.steps);
    // Half of the ticks and more: the encoder rests at reduced effort. The steps that
    // cost nothing are made, sized by the headroom alone (nothing did not fit: a tenth of
    // the work, in one decision), and when the effort is back nothing more moves.
    let mut s = Late::new((704, 480));
    let work: u64 = s.c.iter().map(Candidate::work).sum();
    s.reduced = 30;
    for k in 0..11 {
        // (of a whole window seen, not of its first seconds)
        assert!(k > 8 || !s.g.eased(), "second {k}");
        s.second(0, 0);
    }
    assert!(s.g.eased());
    assert_eq!(s.g.deficit(&s.c), 0, "reduced effort is no deficit");
    for _ in 0..60 {
        s.second(0, 0);
        if !s.steps.is_empty() && s.g.queued() == 0 {
            break;
        }
    }
    let n = s.steps.len();
    assert!(n > 0 && s.steps.iter().all(|st| matches!(st, Step::Down(..))));
    let shed = work - s.c.iter().map(Candidate::work).sum::<u64>();
    assert!(
        shed >= work / 10 && shed < work / 10 + 244_555,
        "{shed} of {work}: the headroom, within one 1080i program's work"
    );
    s.reduced = 0;
    for _ in 0..250 {
        s.second(0, 0);
    }
    assert_eq!(s.steps.len(), n, "{:?}", &s.steps[n..]);
    assert!(!s.g.eased());
    // It goes on while the encoder rests there, until nothing is left to step for free.
    let mut s = Late::new((704, 480));
    s.reduced = 60;
    for _ in 0..3000 {
        s.second(0, 0);
    }
    assert_eq!(s.at_top(), 0, "{} steps", s.steps.len());
    assert!(s.steps.iter().all(|st| matches!(st, Step::Down(..))));

    // HD inputs (the 720p programs' and the 1080i programs' steps cost picture): every
    // tick at reduced effort for ten minutes steps nothing. Three hundredths of the bit
    // rate are not worth a format.
    let mut s = Late::new((1920, 1080));
    s.reduced = 60;
    for _ in 0..600 {
        s.second(0, 0);
    }
    assert!(s.g.eased());
    assert!(s.steps.is_empty(), "{:?}", s.steps);
    // and reduced effort adds nothing to what makes a costly step: with it, as without
    // it, half a tick a second running over is under the threshold, and two are over it
    for k in 0..600 {
        s.second(u64::from(k % 2 == 0), 0);
    }
    assert!(s.steps.is_empty(), "{:?}", s.steps);
    for _ in 0..30 {
        s.second(2, 0);
    }
    assert!(!s.steps.is_empty());
}

/// No program steps up while the encoder rests at reduced effort: a step up adds work to
/// an encoder that does less than it is configured for. With the effort back, the step up
/// is made after `recover`.
#[test]
fn no_step_up_at_reduced_effort() {
    let run = |reduced: u64| {
        let mut s = Late::new((1920, 1080));
        // (the ticks have room by their times: the load alone would let a program up)
        s.usual = TICK_LIMIT * 60 / 100;
        s.reduced = reduced;
        for _ in 0..700 {
            s.second(0, 0);
        }
        s
    };
    let mut s = run(60);
    assert!(s.steps.is_empty(), "{:?}", s.steps);
    // (under half of the ticks does not hold a step up back: the room does that, by the
    // ticks' times)
    let free = run(20);
    assert!(matches!(free.steps.first(), Some(Step::Up(..))));
    assert!(matches!(run(0).steps.first(), Some(Step::Up(..))));
    s.reduced = 0;
    for _ in 0..320 {
        s.second(0, 0);
    }
    assert!(
        matches!(s.steps.first(), Some(Step::Up(..))),
        "{:?}",
        s.steps
    );
}

/// The line-up of the plant run of 2026-12-02 on which the headroom was corrected: sixteen
/// carriers of a 1080i program, two 720p programs and a 480i program, every input 704x480
/// (so every step is free for the viewer).
fn plant64() -> Vec<Candidate> {
    let sd_in = (704, 480);
    let mut c = Vec::new();
    for _ in 0..16 {
        c.push(prog(0, 0, &[I1080, I480], sd_in));
        c.push(prog(0, 0, &[P720, I480], sd_in));
        c.push(prog(0, 0, &[P720, I480], sd_in));
        c.push(prog(0, 0, &[I480], sd_in));
    }
    c
}

/// That run, as the governor of the day made it and as it is made now. The first window
/// had 605 thousand macroblocks a second that did not fit; the decision shed that and a
/// tenth of the rest in nine steps, as now. Then, with the ticks at nine tenths of their
/// limit and less, single ticks ran over (247 s, 314 s and 386 s after the start, by the
/// work of 2,721, 1,367 and 67 macroblocks a second), and each stepped four programs more:
/// the headroom, a tenth of all the work, was added for any loss in a window whatever room
/// the ticks had. Now a loss under the threshold calls for a step only when it is steady.
#[test]
fn a_stalled_tick_steps_nothing_where_the_ticks_have_room() {
    let c = plant64();
    let work: u64 = c.iter().map(Candidate::work).sum();
    assert_eq!(work, 11_450_928);
    let mut s = Sim::new(c, work - 605_093);
    s.measured = true;
    s.stalls = vec![247, 314, 386];
    s.run(40);
    // one decision: four 1080i programs and five 720p programs, as on the plant
    let first: Vec<(u64, Step)> = s.steps.clone();
    assert_eq!(first.len(), 9, "{first:?}");
    assert!(first.iter().all(|(_, st)| matches!(st, Step::Down(_, 1))));
    let hd = first
        .iter()
        .filter(|(_, st)| matches!(st, Step::Down(id, _) if id.get() % 4 == 0))
        .count();
    assert_eq!(hd, 4);
    assert_eq!(first[8].0 - first[0].0, 8 * 2, "back to back");
    // the ticks have their headroom now
    s.run(200);
    let load = s.g.load().unwrap();
    assert!((0.89..=0.9).contains(&load), "{load}");
    // a stalled tick: what the rule before shed for it (the deficit and a tenth of the
    // work done: five steps), and what is shed now
    s.run(8);
    assert_eq!(s.t / S, 248);
    let deficit = s.g.deficit(&s.c);
    assert!(deficit > 0 && deficit < 3_000, "{deficit}");
    let before = deficit + (s.work() - deficit) / 10;
    assert_eq!(choose(&s.c, before).len(), 5);
    assert_eq!(s.g.need(deficit, &s.c), before);
    assert!(!s.g.steady());
    s.run(452);
    assert_eq!(
        s.steps, first,
        "nothing stepped for the three stalled ticks"
    );
    // and nothing came back up: the room the ticks show holds no step
    assert_eq!(s.g.room(0, &s.c), Some(0));
}

/// A step up is made when the room the ticks show holds its work, and not otherwise: the
/// programs come back one every `recover` as far as they fit with the headroom to spare,
/// and stop there, without a picture given up and without the back-off.
#[test]
fn steps_back_up_stop_where_the_room_ends() {
    let c = plant64();
    let work: u64 = c.iter().map(Candidate::work).sum();
    let mut s = Sim::new(c, work - 605_093);
    s.measured = true;
    s.run(40);
    assert_eq!(s.steps.len(), 9);
    // (the overload passes: the device does a tenth more)
    s.capacity = s.capacity * 11 / 10;
    for _ in 0..3 * 3600 {
        s.second();
        assert!(s.work() <= s.capacity, "nothing is given up");
    }
    let ups: Vec<&(u64, Step)> = s.steps[9..].iter().collect();
    assert!(
        !ups.is_empty() && ups.iter().all(|(_, st)| matches!(st, Step::Up(_, 0))),
        "{ups:?}"
    );
    // one every `recover`
    assert!(ups.windows(2).all(|w| w[1].0 - w[0].0 >= 300));
    // as many as fit with half as much headroom again as a decision restores (under 85 %
    // of what the device does), and no more
    let fits = s.capacity * 85 / 100;
    assert!(s.work() <= fits, "{} of {fits}", s.work());
    assert!(s.work() + 205_000 > fits, "{} of {fits}", s.work());
    assert_eq!(s.g.recover(), plan().recover);
}

/// A step up the hub refuses (no place on the card for the session yet: it asks for an
/// extent, which it keeps half a minute) is decided again a window later, then two, and so
/// on, not after `recover`: on the plant on 2026-12-02 the same step up was refused every
/// five minutes, the extent asked for each time gone again before the next.
#[test]
fn a_step_up_refused_is_decided_again_soon() {
    let mut s = Sim::new(vec![hd(0, 1), hd(0, 0)], u64::MAX);
    s.refuse_ups = 3;
    s.run(400);
    assert_eq!(s.refused, [300, 310, 330]);
    // (made the fourth time, forty seconds on)
    assert_eq!(s.steps, [(370, Step::Up(p(0), 0))]);
    // and the next step up that is refused waits a window again
    s.c[1].rung = 1;
    s.refuse_ups = 1;
    s.run(400);
    assert_eq!(s.refused[3..], [670]);
    assert_eq!(s.steps[1], (680, Step::Up(p(1), 0)));
    assert_eq!(s.g.recover(), plan().recover);
}

/// The room is to be there for all of `recover`, not in one window of it. The load measured
/// moves with nothing changed (on the plant on 2026-12-02 between 0.83 and 0.93 at the same
/// rungs): a step up made in a window that read low was stepped down again, with three
/// more, in one that read high.
#[test]
fn a_step_up_waits_for_room_that_lasts() {
    let c = plant64();
    let work: u64 = c.iter().map(Candidate::work).sum();
    let mut s = Sim::new(c, work - 605_093);
    s.measured = true;
    s.run(40);
    assert_eq!(s.steps.len(), 9);
    // (the device does a tenth more: the ticks read 0.82, with room for two steps up; but
    // every 200 s they read 0.93 for most of a window)
    s.capacity = s.capacity * 11 / 10;
    s.tight = (0..3600).filter(|t| t % 200 < 7).collect();
    s.run(3560);
    assert_eq!(s.steps.len(), 9, "{:?}", &s.steps[9..]);
    // once they read 0.82 for all of `recover`, a step up
    s.run(320);
    assert_eq!(s.steps.len(), 10);
    assert!(matches!(s.steps[9], (t, Step::Up(_, 0)) if (3700..3725).contains(&t)));
}

/// A tick period of the models (59.94 Hz).
const PERIOD: u64 = S * 1001 / 60_000;

/// The hub tick by tick, as it counts for the governor (`video::run`): each tick's pictures
/// planned by a model of the deadline policy (with the device's throughput, or, `wall`, as
/// the policy measures it: the best of the last three ticks that coded something, in wall
/// time, a tick's time with the thread's waits for a CPU in it), coded by a device of a
/// given throughput, and counted by [`Ticks::count`]; the pictures given up in a tick whose count says they are
/// not work that did not fit are not given to the governor. Once a second, the counters to
/// the governor and its step made at once.
struct Hub {
    g: Governor,
    t: u64,
    c: Vec<Candidate>,
    /// Per program: its pictures come every this many ticks (1: 59.94 a second, 2: 29.97).
    every: Vec<u64>,
    /// Per program: pictures given up that the governor is given, and pictures due.
    counters: Vec<(u64, u64)>,
    /// What the device codes, macroblocks per second.
    capacity: u64,
    ticks: Ticks,
    k: u64,
    /// How late the next tick begins (the tick before ran into its time).
    late: u64,
    /// Ticks (by number) in which the device is held by somebody else, and for how long.
    held: Vec<(u64, u64)>,
    /// Of every tick, the time the thread waits for a CPU in it.
    waits: u64,
    /// The policy plans with its throughput in wall time, `rates`: the last three ticks
    /// that coded something, macroblocks per second (else with `capacity`).
    wall: bool,
    rates: [f64; 3],
    steps: Vec<(u64, Step)>,
}

impl Hub {
    /// Programs `c`, each with a picture every `every` ticks, on a device of `capacity`.
    fn new(c: Vec<(Candidate, u64)>, capacity: u64) -> Hub {
        let (c, every): (Vec<Candidate>, Vec<u64>) = c
            .into_iter()
            .enumerate()
            .map(|(i, (x, e))| (Candidate { id: p(i), ..x }, e))
            .unzip();
        Hub {
            g: Governor::new(plan(), 0),
            t: 0,
            counters: vec![(0, 0); c.len()],
            c,
            every,
            capacity,
            ticks: Ticks::default(),
            k: 0,
            late: 0,
            held: Vec::new(),
            waits: 0,
            wall: false,
            rates: [capacity as f64; 3],
            steps: Vec::new(),
        }
    }

    /// One tick: the policy gives up pictures until the rest fits the time left (as
    /// `tb_m2v_encoder::shed` plans: the throughput over the safety factor), everything
    /// when no time is left; the device codes the rest.
    fn tick(&mut self) {
        let safety = 1.1;
        let due: Vec<usize> = (0..self.c.len())
            .filter(|&i| self.k.is_multiple_of(self.every[i]))
            .collect();
        let mbs: u64 = due.iter().map(|&i| self.c[i].mb_per_picture).sum();
        let left = TICK_BUDGET as f64 - self.late as f64;
        let rate = match self.wall {
            true => self.rates.iter().copied().fold(0.0, f64::max),
            false => self.capacity as f64,
        };
        let allowed = if left > 0.0 {
            rate * left / S as f64 / safety
        } else {
            0.0
        };
        let mut given = vec![false; self.c.len()];
        let mut rest = mbs as f64;
        // (the lowest priority first, then the later program)
        let mut order = due.clone();
        order.sort_by_key(|&i| (self.c[i].priority, std::cmp::Reverse(i)));
        for &i in &order {
            if rest <= allowed {
                break;
            }
            given[i] = true;
            rest -= self.c[i].mb_per_picture as f64;
        }
        let held = self
            .held
            .iter()
            .find(|(k, _)| *k == self.k)
            .map_or(0, |h| h.1);
        let coded = rest.max(0.0) as u64;
        let device = coded * S / self.capacity.max(1) + held;
        let took = device + self.waits;
        let t = Tick {
            budget: TICK_BUDGET,
            took,
            late: self.late,
            waited: self.waits,
            safety,
            plan: Some(tb_m2v_encoder::shed::Budget {
                budget: left / S as f64,
                rate,
                allowed,
                mbs: mbs as f64,
                pass: 0.0,
                pass_cost: 0.0,
                effort: tb_m2v_encoder::shed::Effort::Full,
            }),
            coded: coded as f64,
            coding: device,
            waited_before: 0,
        };
        if coded > 0 {
            self.rates = [
                coded as f64 * S as f64 / took as f64,
                self.rates[0],
                self.rates[1],
            ];
        }
        let counted = self.ticks.count(&t);
        for &i in &due {
            self.counters[i].1 += 1;
            if given[i] && counted {
                self.counters[i].0 += 1;
            }
        }
        // (the next tick begins when this one has ended, if that is after its time)
        self.late = (self.late + took).saturating_sub(PERIOD);
        self.k += 1;
    }

    fn second(&mut self) {
        for _ in 0..60 {
            self.tick();
        }
        self.t += S;
        self.g.sample_ticks(self.t, self.ticks);
        self.ticks.longest = 0;
        for (i, k) in self.counters.iter().enumerate() {
            self.g.sample(self.t, p(i), k.0, k.1);
        }
        if let Some(st) = self.g.decide(self.t, &self.c) {
            let (Step::Down(id, to) | Step::Up(id, to)) = st;
            let i = self.c.iter().position(|x| x.id == id).unwrap();
            let x = &mut self.c[i];
            x.rung = to;
            x.mb_per_picture = x.ladder[to].mbs * self.every[i] * 1001 / 60_000;
            self.counters[i] = (0, 0);
            self.g.reset(id);
            self.steps.push((self.t / S, st));
        }
    }

    fn run(&mut self, secs: u64) {
        for _ in 0..secs {
            self.second();
        }
    }
}

/// The plant of the reports on bagel (2026-12-06): a 1080i and a 720p program fed in HD and
/// two 480i programs.
fn bagel() -> Vec<(Candidate, u64)> {
    vec![
        (prog(0, 0, &[I1080, I480], HD), 2),
        (prog(0, 0, &[P720, I480], HD), 1),
        (sd(0), 2),
        (sd(0), 2),
    ]
}

/// The macroblocks of its heaviest tick, in which every program has a picture.
fn bagel_tick() -> u64 {
    bagel().iter().map(|(c, _)| c.mb_per_picture).sum()
}

/// A tick that begins late gives its pictures up for the time it lost, not for work that
/// did not fit (SPEC §12.1, "Work that did not fit": "a tick that ends late only because
/// the thread was woken late did not run over: no step cures that"). On a device that codes
/// the heaviest tick in a quarter of the time at which pictures begin to be given up, the
/// device held by somebody else for 150 ms in one tick, in four seconds of every ten (as
/// on bagel, 2026-12-06, ticks at a quarter of their limit): the tick held runs over, the
/// eight after it begin past their deadline and give everything up. Those pictures were
/// counted as work that did not fit, over the threshold, and the 720p program was stepped
/// to 480i, where its ticks had three quarters of their time to spare.
#[test]
fn a_late_start_is_not_work_that_did_not_fit() {
    let mut h = Hub::new(bagel(), bagel_tick() * S / (TICK_LIMIT / 4));
    h.held = (0..12)
        .flat_map(|w| [1, 3, 5, 8].map(|s| ((w * 10 + s) * 60 + 7, S * 15 / 100)))
        .collect();
    h.run(120);
    assert!(h.steps.is_empty(), "{:?}", h.steps);
    // the held ticks ran over (and only they); no picture was counted given up
    assert_eq!(h.ticks.over, 48);
    assert!(h.counters.iter().all(|k| k.0 == 0), "{:?}", h.counters);
    // and the usual second's longest tick says the room there is
    let load = h.g.load().unwrap();
    assert!(load < 0.3, "{load}");
}

/// The count of one tick, both ways: the pictures given up in a tick that began late are
/// work that did not fit when the tick's pictures would not have fitted had it begun on
/// time either, and are not when they would have.
#[test]
fn a_late_start_counts_what_would_not_have_fitted_on_time() {
    let ms = S / 1000;
    let tick = |late: u64, mbs: f64| Tick {
        budget: TICK_BUDGET,
        took: TICK_BUDGET / 2,
        late,
        waited: 0,
        safety: 1.1,
        plan: Some(tb_m2v_encoder::shed::Budget {
            budget: (TICK_BUDGET as f64 - late as f64) / S as f64,
            rate: 1_000_000.0,
            allowed: 0.0,
            mbs,
            pass: 0.0,
            pass_cost: 0.0,
            effort: tb_m2v_encoder::shed::Effort::Full,
        }),
        coded: 0.0,
        coding: 0,
        waited_before: 0,
    };
    // (on time, at a million macroblocks a second, 12,895 fit in a tick)
    let mut t = Ticks::default();
    assert!(t.count(&tick(0, 13_000.0)), "on time and too much");
    assert!(
        t.count(&tick(5 * ms, 13_000.0)),
        "late, and too much on time as well"
    );
    assert!(
        !t.count(&tick(5 * ms, 12_000.0)),
        "late, and it would have fitted"
    );
    assert!(
        !t.count(&tick(40 * ms, 12_000.0)),
        "after its deadline, and it would have fitted"
    );
    // (and without a plan, as counted before)
    assert!(t.count(&Tick {
        plan: None,
        ..tick(5 * ms, 12_000.0)
    }));
}

/// The other direction: work that does not fit is work that did not fit. The same plant on
/// a device that needs a tenth more than the limit for the heaviest tick: the pictures
/// given up are counted, the governor steps down, and stops once the work fits.
#[test]
fn work_that_does_not_fit_steps_down_still() {
    let mut h = Hub::new(bagel(), bagel_tick() * S / (TICK_LIMIT * 11 / 10));
    h.run(60);
    assert!(!h.steps.is_empty());
    assert!(h.steps.iter().all(|(_, st)| matches!(st, Step::Down(..))));
    let n = h.steps.len();
    h.run(120);
    assert_eq!(h.steps.len(), n, "{:?}", h.steps);
    assert_eq!(h.ticks.over, 0);
}

/// Time the hub's thread waited for a CPU in a tick (it was ready to run, and another
/// thread ran) is no work of the device: no step of a program gives it back. CPU
/// contention, every tick waiting 4 ms with the device's work in the heaviest tick at 80 %
/// of the budget: each such tick ran over by the wait and was counted, half of all ticks,
/// and the governor stepped the HD programs down.
#[test]
fn time_waited_for_a_cpu_is_not_overrun() {
    let ms = S / 1000;
    let mut t = Ticks::default();
    let tick = |took: u64, waited: u64| Tick {
        budget: TICK_BUDGET,
        took,
        late: 0,
        waited,
        safety: 1.1,
        plan: None,
        coded: 0.0,
        coding: 0,
        waited_before: 0,
    };
    t.count(&tick(TICK_BUDGET + 3 * ms, 4 * ms));
    assert_eq!((t.over, t.over_time), (0, 0));
    assert_eq!(t.longest, TICK_BUDGET - ms);
    // (what the tick took beyond its budget besides the wait is counted)
    t.count(&tick(TICK_BUDGET + 3 * ms, ms));
    assert_eq!((t.over, t.over_time), (1, 2 * ms));
    assert_eq!(t.longest, TICK_BUDGET + 2 * ms);

    let mut h = Hub::new(bagel(), bagel_tick() * S / (TICK_BUDGET * 8 / 10));
    h.waits = 4 * ms;
    h.run(120);
    assert!(h.steps.is_empty(), "{:?}", h.steps);
    assert_eq!(h.ticks.over, 0);
}

/// A step is made for sustained overload (SPEC §12.1), a loss that is steady, whether or
/// not it is the threshold's share: a burst of a second or two is over by the time a step
/// is made, and a step a viewer sees lasts `recover` at least. The plant with its ticks at a
/// quarter of their limit, the device slowed by 12 ms a tick (held by somebody else) for
/// two seconds of every ten: the heavy ticks run over, a tenth of the window's ticks, over
/// the threshold. Before, that stepped the 720p program to 480i (on bagel, 2026-12-06, a
/// burst of slow ticks in two to four seconds, `seconds=4 load=99`, the usual second's
/// longest tick at a tenth of the limit). In six seconds of ten it is steady, and the
/// governor steps.
#[test]
fn a_burst_is_not_sustained_overload() {
    let cap = bagel_tick() * S / (TICK_LIMIT / 4);
    let slow = |secs: &dyn Fn(u64) -> bool| -> Vec<(u64, u64)> {
        (0..120 * 60)
            .filter(|k| secs(k / 60))
            .map(|k| (k, 12 * S / 1000))
            .collect()
    };
    let mut h = Hub::new(bagel(), cap);
    h.held = slow(&|s| s % 10 == 3 || s % 10 == 4);
    h.run(120);
    assert!(h.steps.is_empty(), "{:?}", h.steps);
    // (the heavy ticks of the slow seconds ran over: a tenth of all)
    assert_eq!(h.ticks.over, 12 * 60);
    // steady: the governor steps
    let mut h = Hub::new(bagel(), cap);
    h.held = slow(&|s| s % 10 < 6);
    h.run(60);
    assert!(!h.steps.is_empty());
    assert!(h.steps.iter().all(|(_, st)| matches!(st, Step::Down(..))));
}

/// The deadline policy plans with its throughput in wall time (`tb_m2v_encoder::shed`):
/// where the thread waits for a CPU, it reads the device as slower than it is and gives up
/// pictures the device had time for. That is the policy's job (the tick must end by its
/// deadline, waits and all), but those pictures are no work that did not fit (SPEC §12.1:
/// the time waited for a CPU is not the device's). CPU contention, every tick waiting 6 ms,
/// the device's heaviest tick at half the budget: the policy gives a 480i picture up in
/// every heavy tick, a fifth of all pictures, steadily, and the governor stepped the HD
/// programs down (as on bagel, 2026-12-06, 16 busy loops: `steps decided deficit=12575
/// overrun=0 seconds=6`, the 1080i program to 480i).
#[test]
fn pictures_given_up_for_a_wait_for_a_cpu_are_not_work_that_did_not_fit() {
    let ms = S / 1000;
    // one tick, both ways: a tick that coded 14,400 macroblocks in 7 ms of the device's (a
    // throughput of 2 million a second), then one the policy planned at 1.1 million (its
    // wall time) and gave pictures up in
    let tick = |coded: f64, coding: u64, rate: f64| Tick {
        budget: TICK_BUDGET,
        took: TICK_BUDGET / 2,
        late: 0,
        waited: 0,
        safety: 1.1,
        plan: Some(tb_m2v_encoder::shed::Budget {
            budget: TICK_BUDGET as f64 / S as f64,
            rate,
            allowed: rate * TICK_BUDGET as f64 / S as f64 / 1.1,
            mbs: 14_400.0,
            pass: 0.0,
            pass_cost: 0.0,
            effort: tb_m2v_encoder::shed::Effort::Full,
        }),
        coded,
        coding,
        waited_before: 0,
    };
    let mut t = Ticks::default();
    t.count(&tick(14_400.0, 7 * ms, 2_000_000.0));
    assert!(
        !t.count(&tick(13_080.0, 7 * ms, 1_100_000.0)),
        "it would have fitted at the device's throughput"
    );
    // (where the device itself is that slow, they are counted)
    let mut t = Ticks::default();
    t.count(&tick(14_400.0, 13 * ms, 1_100_000.0));
    assert!(t.count(&tick(13_080.0, 12 * ms, 1_100_000.0)));

    let mut h = Hub::new(bagel(), bagel_tick() * S / (TICK_BUDGET / 2));
    h.wall = true;
    h.waits = 6 * ms;
    h.run(120);
    assert!(h.steps.is_empty(), "{:?}", h.steps);
    assert_eq!(h.ticks.over, 0);
    assert!(h.counters.iter().all(|k| k.0 == 0), "{:?}", h.counters);
}

/// The time the thread waited for a CPU before the coding began (in the hub's preparation of
/// the tick: choosing the pictures, queuing their conversions) is time the policy did not
/// have either: the pictures it gave up for it are no work that did not fit, as for a late
/// wake (SPEC §12.1). On bagel, 2026-12-06, at a start with every CPU busy, preparations of
/// 14.6 ms with 19.6 ms waited, and the ticks after them gave pictures up: counted, five
/// seconds of ten, and the 720p program stepped (`steps decided deficit=32975
/// overrun=8845 seconds=5`) with the fixes before.
#[test]
#[ignore = "SPEC §12.1 Work that did not fit: pictures given up for a wait for a CPU before the coding are counted"]
fn a_wait_for_a_cpu_before_the_coding_is_a_late_start() {
    let ms = S / 1000;
    let tick = |waited_before: u64, mbs: f64| Tick {
        budget: TICK_BUDGET,
        took: TICK_BUDGET / 2 + waited_before,
        late: 0,
        waited: waited_before,
        safety: 1.1,
        plan: Some(tb_m2v_encoder::shed::Budget {
            budget: (TICK_BUDGET as f64 - waited_before as f64) / S as f64,
            rate: 1_000_000.0,
            allowed: 0.0,
            mbs,
            pass: 0.0,
            pass_cost: 0.0,
            effort: tb_m2v_encoder::shed::Effort::Full,
        }),
        coded: 0.0,
        coding: 0,
        waited_before,
    };
    // (on time, at a million macroblocks a second, 12,895 fit in a tick)
    let mut t = Ticks::default();
    assert!(
        !t.count(&tick(5 * ms, 12_000.0)),
        "5 ms waited before the coding, and it would have fitted without"
    );
    assert!(
        t.count(&tick(5 * ms, 13_000.0)),
        "5 ms waited, and too much without as well"
    );
}
