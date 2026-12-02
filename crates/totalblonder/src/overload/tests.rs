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
}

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
        }
    }

    /// One second with `late` ticks running over and `shed` pictures given up; a step the
    /// governor issues is made at once.
    fn second(&mut self, late: u64, shed: u64) {
        self.t += S;
        self.ticks.0 += 60;
        self.ticks.1 += late;
        self.ticks.2 += late * 2 * (S / 1000);
        self.g
            .sample_ticks(self.t, self.ticks.0, self.ticks.1, self.ticks.2);
        let who = (self.t / S) as usize % self.c.len();
        for (i, k) in self.counters.iter_mut().enumerate() {
            k.1 += 30;
            if i == who {
                k.0 += shed;
            }
            self.g.sample(self.t, p(i), k.0, k.1);
        }
        if let Some(st) = self.g.decide(self.t, &self.c) {
            let Step::Down(id, to) = st else {
                panic!("a step up while ticks run over: {st:?}");
            };
            let x = self.c.iter_mut().find(|x| x.id == id).unwrap();
            assert!(to > x.rung);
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
    // it goes on while ticks run over, also with no picture given up and far fewer ticks
    // than the threshold (one in ten seconds), until nothing is left to step for free
    for k in 0..3000 {
        s.second(u64::from(k % 10 == 0), 0);
    }
    assert_eq!(s.at_top(), 0, "{} steps", s.steps.len());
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
