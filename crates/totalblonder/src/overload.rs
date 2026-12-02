//! When to step programs to other formats (SPEC §12.1, "CPU overload, encoders late"): the
//! video hub's deadline policy gives up pictures when a tick would miss its deadline, lower
//! priority first; that answers a short burst. Sustained, it shows as programs stuttering,
//! and this governor answers it by moving programs down their ladders (smaller formats, less
//! work on the device), and back up once the device has had room for long enough.
//!
//! The governor only decides; the hub carries the switches out (`video.rs`), one at a time.
//! It sees, once a second, each program's counters of pictures given up and pictures made,
//! and what each rung of each program's ladder costs and shows ([`Candidate`]):
//!
//! - **down** when, over the last `window`, at least `threshold` of all pictures were given
//!   up. It estimates the work that did not fit ([`Governor::deficit`]), adds headroom, and
//!   chooses the steps that shed at least that much work for the least picture lost
//!   ([`choose`]): the lowest priority first, and within a priority the set of steps with the
//!   least loss of the inputs' own detail, then the fewest switches, then the least work
//!   shed. A step that still shows all the input has (a 480-line input in a 720p program)
//!   loses nothing and so goes first. The steps are issued back to back, each when the one
//!   before has been carried out; then a whole window is measured before the next decision.
//! - **up** when no picture was given up for `recover`, and nothing moved for as long: in
//!   the highest priority with a program below its top rung, the step that gives the most
//!   picture back for the work it adds moves one rung up (ties: the earlier program). A
//!   decision to step down within two windows of a step up doubles `recover` (at most an
//!   hour), so a program that does not fit is not switched back and forth.

use std::collections::{BTreeMap, VecDeque};

use crate::config::OverloadPlan;
use crate::ids::ProgramId;
use crate::time::HZ;

/// One rung of a program's ladder as the governor sees it: in the frame (raster and display
/// aspect) the program would code there now (SPEC §9.4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rung {
    /// The work of a session there: macroblocks per second.
    pub mbs: u64,
    /// The picture it shows of the program's input: samples per picture, no more than the
    /// input has ([`detail`]).
    pub detail: u64,
}

/// The detail a `w` × `h` frame shows of an input: the samples of the input's picture that
/// survive, `min(w, source w) × min(h, source h)`, where the frame's `w` and `h` are the part
/// of it the picture is fitted into (SPEC §9.4.3). `wide`: the frame is 16:9 (else 4:3);
/// `source` is the input's picture size and whether it is 16:9. A 16:9 picture in a 4:3 frame
/// is letterboxed into three quarters of its lines, a 4:3 picture in a 16:9 frame pillarboxed
/// into three quarters of its columns; in a frame of its own aspect it has the whole frame.
/// An input larger than that loses what does not fit; a smaller one is all there, and a
/// larger frame adds nothing to it. With no input known (a slate, a file not yet read) the
/// frame's own samples: the input is taken to be at least as good as any rung.
pub fn detail((w, h): (u32, u32), wide: bool, source: Option<((u32, u32), bool)>) -> u64 {
    let Some(((sw, sh), source_wide)) = source else {
        return u64::from(w) * u64::from(h);
    };
    let (w, h) = match (source_wide, wide) {
        (true, false) => (w, h * 3 / 4),
        (false, true) => (w * 3 / 4, h),
        _ => (w, h),
    };
    u64::from(w.min(sw)) * u64::from(h.min(sh))
}

/// What the governor knows of one program at a decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The program.
    pub id: ProgramId,
    /// Its deadline-miss priority (lower gives up pictures first, and steps first).
    pub priority: i32,
    /// Its rung now (0: its configured format).
    pub rung: usize,
    /// Its ladder, best first.
    pub ladder: Vec<Rung>,
    /// Macroblocks of one picture of its session now (what a picture given up weighs).
    pub mb_per_picture: u64,
    /// It is encoded (a program passing its input through costs the device nothing: it is
    /// neither stepped nor counted).
    pub encoding: bool,
    /// A switch of it is in progress: nothing is decided or issued until it has ended.
    pub switching: bool,
    /// It can be switched now (a film-mode program switches where its pictures end on a
    /// frame): a step of it waits for this.
    pub ready: bool,
}

impl Candidate {
    /// The work of its session now, macroblocks per second.
    fn work(&self) -> u64 {
        self.ladder.get(self.rung).map_or(0, |r| r.mbs)
    }
}

/// A decision: one switch for the hub to carry out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Program `.0` down to rung `.1` of its ladder.
    Down(ProgramId, usize),
    /// Program `.0` up to rung `.1` of its ladder.
    Up(ProgramId, usize),
}

/// The governor of one hub.
#[derive(Debug, Clone)]
pub struct Governor {
    plan: OverloadPlan,
    /// Per program: (time, pictures given up, pictures made), the counters as sampled.
    samples: BTreeMap<ProgramId, VecDeque<(u64, u64, u64)>>,
    /// No decision before this time.
    quiet_until: u64,
    /// Time of the last sample in which a picture was given up (or of the start).
    last_shed: u64,
    last_up: Option<u64>,
    last_move: u64,
    recover: u64,
    /// Steps down decided and not yet issued, in order.
    queue: VecDeque<(ProgramId, usize)>,
    /// A step was issued and its window has not started: it starts when the switch has ended.
    settling: bool,
    /// The hub's ticks as sampled: (time, ticks, ticks that ran over, time they ran over by).
    ticks: VecDeque<(u64, u64, u64, u64)>,
}

/// The share of a tick's period that is its budget: a tick is due 85 % of a period after its
/// wake (`video::run`).
pub const BUDGET: (u64, u64) = (85, 100);

/// The longest `recover` the back-off reaches.
const RECOVER_MAX: u64 = 3600 * HZ;

/// The most entries of the table [`choose`] searches per program (work is counted in units
/// no smaller than the priority's whole work over this).
const UNITS_MAX: u64 = 20_000;

/// A step a program could make: to rung `to`, shedding `shed` macroblocks per second and
/// losing `loss` samples of its input's picture.
#[derive(Debug, Clone, Copy)]
struct Option_ {
    to: usize,
    shed: u64,
    loss: u64,
}

#[cfg(test)]
fn options(c: &Candidate) -> Vec<Option_> {
    options_of(c, false)
}

/// The steps a program could make; `free`: only those that lose nothing of its input's
/// picture (the input is no larger than the rung it would step to).
fn options_of(c: &Candidate, free: bool) -> Vec<Option_> {
    let Some(now) = c.ladder.get(c.rung) else {
        return Vec::new();
    };
    c.ladder
        .iter()
        .enumerate()
        .skip(c.rung + 1)
        .filter(|(_, r)| r.mbs < now.mbs)
        .map(|(to, r)| Option_ {
            to,
            shed: now.mbs - r.mbs,
            loss: now.detail.saturating_sub(r.detail),
        })
        .filter(|o| !free || o.loss == 0)
        .collect()
}

/// Whether `steps` among `c` for `need` keep the rule of every selection the server makes
/// under a shortage (`tb_pool::select::ok`, SPEC §13.4): each a real step down of its
/// program, one a program, no program stepping while those of lower priority, each at the
/// rung that sheds its most, could have covered the need, and the need covered or every
/// program at its most. The check is proven to imply the rule (Verus, `tb-pool`); the
/// governor runs it on every selection [`choose`] makes and carries out none that fails it.
/// (That the selection is also the one of least picture lost is `choose`'s, and tested.)
pub fn sound(c: &[Candidate], need: u64, steps: &[(ProgramId, usize)]) -> bool {
    sound_of(c, need, steps, false)
}

/// [`sound`] among the steps [`choose_of`] chooses from (`free`: those that lose nothing).
pub fn sound_of(c: &[Candidate], need: u64, steps: &[(ProgramId, usize)], free: bool) -> bool {
    use tb_pool::select::{Cand, Pick};
    let options = |x: &Candidate| options_of(x, free);
    let most = |x: &Candidate| match x.encoding {
        true => options(x).iter().map(|o| o.shed).max().unwrap_or(0),
        false => 0,
    };
    let cands: Vec<Cand> = c
        .iter()
        .map(|x| Cand {
            prio: x.priority,
            most: most(x),
        })
        .collect();
    let mut picks = Vec::with_capacity(steps.len());
    for (id, to) in steps {
        let Some(k) = c.iter().position(|x| x.id == *id) else {
            return false;
        };
        let gain = options(&c[k])
            .iter()
            .find(|o| o.to == *to)
            .map_or(0, |o| o.shed);
        picks.push(Pick { cand: k, gain });
    }
    tb_pool::select::sound(&cands, need, &picks)
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// The steps down that shed at least `need` macroblocks per second, in the order to make
/// them (SPEC §12.1). The objective, exactly:
///
/// 1. Priorities are strict. The programs of the lowest priority are considered first; a
///    program of a higher priority steps only when every program below it in priority is on
///    the rung of its ladder that sheds the most, and that was not enough.
/// 2. Within the priority that can cover what is left of `need`, each program takes one
///    rung of its ladder at or below its own (staying is one of them), such that the work
///    shed is at least the need and, in this order: the sum of [`Rung::detail`] lost is the
///    least; then the number of programs that switch is the least; then the work shed is the
///    least. Of two such sets that are still equal, the one found last when the programs
///    are taken in the order of their ids (a later program steps rather than an earlier
///    one). This is an exact search (a covering knapsack with one choice per program), with
///    work counted in whole units of the greatest common divisor of the priority's steps,
///    or of one [`UNITS_MAX`]th of its work if that is larger; a step is then counted as
///    shedding no more than it does, so the need is always covered.
/// 3. If no priority can cover it, every program goes to the rung that sheds the most.
///
/// The steps are ordered by the picture they lose for the work they shed, least first
/// (ties: the larger step, then the later program), so that what costs nothing is done first.
pub fn choose(c: &[Candidate], need: u64) -> Vec<(ProgramId, usize)> {
    choose_of(c, need, false)
}

/// [`choose`]; with `free`, among the steps that lose nothing of their input's picture only
/// (what is decided while ticks run over and nothing yet calls for a step a viewer sees).
pub fn choose_of(c: &[Candidate], need: u64, free: bool) -> Vec<(ProgramId, usize)> {
    let options = |x: &Candidate| options_of(x, free);
    let mut left = need;
    let mut picked: Vec<(ProgramId, Option_)> = Vec::new();
    let mut prios: Vec<i32> = c.iter().map(|x| x.priority).collect();
    prios.sort_unstable();
    prios.dedup();
    for prio in prios {
        if left == 0 {
            break;
        }
        let mut class: Vec<(ProgramId, Vec<Option_>)> = c
            .iter()
            .filter(|x| x.priority == prio && x.encoding)
            .map(|x| (x.id, options(x)))
            .filter(|(_, o)| !o.is_empty())
            .collect();
        class.sort_by_key(|(id, _)| *id);
        // the most each program can shed (ties: the least loss)
        let most = |o: &[Option_]| {
            o.iter()
                .copied()
                .max_by_key(|x| (x.shed, std::cmp::Reverse(x.loss)))
        };
        let all: u64 = class
            .iter()
            .filter_map(|(_, o)| most(o))
            .map(|o| o.shed)
            .sum();
        let exact = if all > left {
            cover(&class, left, all)
        } else {
            None
        };
        match exact {
            Some(set) => {
                picked.extend(set);
                left = 0;
            }
            None => {
                picked.extend(class.iter().filter_map(|(id, o)| Some((*id, most(o)?))));
                left = left.saturating_sub(all);
            }
        }
    }
    // least loss for the work first: a.loss / a.shed < b.loss / b.shed
    picked.sort_by(|(ia, a), (ib, b)| {
        let l = u128::from(a.loss) * u128::from(b.shed);
        let r = u128::from(b.loss) * u128::from(a.shed);
        l.cmp(&r).then(b.shed.cmp(&a.shed)).then(ib.cmp(ia))
    });
    picked.into_iter().map(|(id, o)| (id, o.to)).collect()
}

/// The exact search of [`choose`] within one priority: `class` in the order of ids, of which
/// all together shed `all` > `need`. `None` if the units are too coarse to cover the need.
fn cover(
    class: &[(ProgramId, Vec<Option_>)],
    need: u64,
    all: u64,
) -> Option<Vec<(ProgramId, Option_)>> {
    let g = class
        .iter()
        .flat_map(|(_, o)| o.iter().map(|x| x.shed))
        .fold(0, gcd)
        .max(1);
    let unit = g.max(all.div_ceil(UNITS_MAX));
    let n = usize::try_from(need.div_ceil(unit)).ok()?;
    // best[w]: the least (loss, switches, work shed) that sheds at least w units
    type Cost = (u64, u32, u64);
    let mut best: Vec<Option<Cost>> = vec![None; n + 1];
    best[0] = Some((0, 0, 0));
    // took[k][w]: the option program k takes in best[w] after it was considered (0: stays)
    let mut took: Vec<Vec<u8>> = Vec::with_capacity(class.len());
    for (_, opts) in class {
        let mut next = best.clone();
        let mut t = vec![0u8; n + 1];
        for w in 0..=n {
            for (k, o) in opts.iter().enumerate().take(255) {
                let units = usize::try_from(o.shed / unit).unwrap_or(usize::MAX);
                if units == 0 {
                    continue;
                }
                let Some((l, s, d)) = best[w.saturating_sub(units)] else {
                    continue;
                };
                let cost = (l + o.loss, s + 1, d + o.shed);
                if next[w].is_none_or(|b| cost <= b) {
                    next[w] = Some(cost);
                    t[w] = k as u8 + 1;
                }
            }
        }
        best = next;
        took.push(t);
    }
    best[n]?;
    let mut set = Vec::new();
    let mut w = n;
    for ((id, opts), t) in class.iter().zip(&took).rev() {
        let k = usize::from(t[w]);
        if k > 0
            && let Some(o) = opts.get(k - 1)
        {
            set.push((*id, *o));
            w = w.saturating_sub(usize::try_from(o.shed / unit).unwrap_or(usize::MAX));
        }
    }
    Some(set)
}

impl Governor {
    /// A governor started at `now`.
    pub fn new(plan: OverloadPlan, now: u64) -> Self {
        Governor {
            plan,
            samples: BTreeMap::new(),
            quiet_until: now + plan.window,
            last_shed: now,
            last_up: None,
            last_move: now,
            recover: plan.recover,
            queue: VecDeque::new(),
            settling: false,
            ticks: VecDeque::new(),
        }
    }

    /// The hub's ticks at `now`, counted from its start: how many it ran, how many of them
    /// took longer than their budget from the moment the thread woke (work that did not
    /// fit; a tick that ended late because the thread was woken late did not run over), and
    /// the time by which they did, 27 MHz ticks.
    pub fn sample_ticks(&mut self, now: u64, ticks: u64, over: u64, over_time: u64) {
        if self.ticks.back().is_some_and(|&(_, _, o, _)| over > o) {
            // (no step up while ticks run over, as while pictures are given up)
            self.last_shed = now;
        }
        self.ticks.push_back((now, ticks, over, over_time));
        while self.ticks.len() > 2
            && self
                .ticks
                .get(1)
                .is_some_and(|&(t, ..)| t + self.plan.window <= now)
        {
            self.ticks.pop_front();
        }
    }

    /// The ticks of the window, where a whole window was seen: its length, the ticks, those
    /// that ran over, and the time they ran over by.
    fn ticks_seen(&self) -> Option<(u64, u64, u64, u64)> {
        let (&(t0, n0, o0, x0), &(t1, n1, o1, x1)) = (self.ticks.front()?, self.ticks.back()?);
        (t1 >= t0 + self.plan.window * 9 / 10).then(|| {
            (
                t1 - t0,
                n1.saturating_sub(n0),
                o1.saturating_sub(o0),
                x1.saturating_sub(x0),
            )
        })
    }

    /// The work the ticks' overruns stand for, macroblocks per second. The ticks of the
    /// window had `budget` of time between them (85 % of the window) and took `over` more:
    /// the device did in `budget + over` what it was given `budget` for, so of the work it
    /// was asked for, `over / (budget + over)` did not fit. (It takes the ticks that ran
    /// over to have carried as much work as the others. They carried more, so this reads
    /// low, by less than the headroom of [`Governor::need`] while ticks run over by less
    /// than a tenth of their budget; and a window later it is measured again.)
    pub fn overrun(&self, c: &[Candidate]) -> u64 {
        let Some((dt, _, _, over)) = self.ticks_seen() else {
            return 0;
        };
        let work: u128 = c
            .iter()
            .filter(|x| x.encoding)
            .map(|x| u128::from(x.work()))
            .sum();
        let budget = u128::from(dt) * u128::from(BUDGET.0) / u128::from(BUDGET.1);
        let over = u128::from(over);
        u64::try_from(work * over / (budget + over).max(1)).unwrap_or(u64::MAX)
    }

    /// The counters of program `id` at `now`: pictures given up and pictures made, since its
    /// session started.
    pub fn sample(&mut self, now: u64, id: ProgramId, shed: u64, made: u64) {
        let q = self.samples.entry(id).or_default();
        if q.back().is_some_and(|&(_, s, _)| shed > s) {
            self.last_shed = now;
        }
        q.push_back((now, shed, made));
        while q.len() > 2
            && q.get(1)
                .is_some_and(|&(t, _, _)| t + self.plan.window <= now)
        {
            q.pop_front();
        }
    }

    /// Program `id` starts a new session (its counters start again at zero).
    pub fn reset(&mut self, id: ProgramId) {
        if let Some(q) = self.samples.get_mut(&id) {
            q.clear();
        }
    }

    /// Program `id` is gone: what was sampled of it is forgotten.
    pub fn forget(&mut self, id: ProgramId) {
        self.samples.remove(&id);
        self.queue.retain(|(p, _)| *p != id);
    }

    /// The settings change (a reload of the configuration, SPEC §13.4): from the next
    /// decision on; the back-off of `recover` starts again from the new value. What was
    /// sampled stays; steps decided and not yet issued are dropped.
    pub fn set_plan(&mut self, plan: OverloadPlan) {
        self.plan = plan;
        self.recover = plan.recover;
        self.queue.clear();
    }

    /// What `recover` is now (after back-off).
    pub fn recover(&self) -> u64 {
        self.recover
    }

    /// How many steps are decided and not yet issued.
    pub fn queued(&self) -> usize {
        self.queue.len()
    }

    /// The work that did not fit over the window, macroblocks per second: each program's
    /// pictures given up per second, times the macroblocks of one of its pictures, and what
    /// the ticks that ran over stand for ([`Governor::overrun`]). The deadline policy gives
    /// a picture up when it expects its tick to end late; where it expected wrongly, or had
    /// nothing it could give up, the tick ran over instead: both are work the device was
    /// asked for and did not get done by its deadlines. (Counting the pictures alone read
    /// low on the plant, 2026-12-02: 0.25 % of pictures were given up, under the threshold,
    /// while 3.3 % of ticks ended late, and the governor stopped stepping.) Programs of
    /// which no whole window was seen do not count.
    pub fn deficit(&self, c: &[Candidate]) -> u64 {
        let mut sum = u128::from(self.overrun(c));
        for x in c.iter().filter(|x| x.encoding) {
            if let Some(q) = self.samples.get(&x.id)
                && let (Some(&(t0, s0, _)), Some(&(t1, s1, _))) = (q.front(), q.back())
                && t1 >= t0 + self.plan.window * 9 / 10
            {
                sum += u128::from(s1.saturating_sub(s0))
                    * u128::from(x.mb_per_picture)
                    * u128::from(HZ)
                    / u128::from(t1 - t0);
            }
        }
        u64::try_from(sum).unwrap_or(u64::MAX)
    }

    /// The work to shed for a deficit of `deficit` among `c`: the deficit, and `headroom` of
    /// the work the device did get done. The deadline policy gives up just enough for a tick
    /// to end at its deadline, so shedding the deficit alone would leave every tick ending
    /// there, and the next heavier picture would be given up again; the headroom is what the
    /// ticks then have to spare.
    pub fn need(&self, deficit: u64, c: &[Candidate]) -> u64 {
        let work: u64 = c.iter().filter(|x| x.encoding).map(Candidate::work).sum();
        let done = work.saturating_sub(deficit);
        deficit.saturating_add((done as f64 * self.plan.headroom) as u64)
    }

    /// The next of the steps decided, if it can be issued now.
    fn next_queued(&mut self, now: u64, c: &[Candidate]) -> Option<Step> {
        while let Some(&(id, to)) = self.queue.front() {
            match c.iter().find(|x| x.id == id) {
                Some(x) if x.encoding && x.rung < to && to < x.ladder.len() => {
                    if !x.ready {
                        return None;
                    }
                    self.queue.pop_front();
                    self.moved(now, id);
                    return Some(Step::Down(id, to));
                }
                // (gone, passing now, or there already)
                _ => {
                    self.queue.pop_front();
                }
            }
        }
        None
    }

    /// The decision at `now`, if any, among the programs `c`: one switch at most, and none
    /// while one is in progress.
    pub fn decide(&mut self, now: u64, c: &[Candidate]) -> Option<Step> {
        if !self.plan.enabled {
            self.queue.clear();
            return None;
        }
        if c.iter().any(|x| x.switching) {
            return None;
        }
        // the steps of the last decision, back to back
        if !self.queue.is_empty() {
            if let Some(s) = self.next_queued(now, c) {
                return Some(s);
            }
            if !self.queue.is_empty() {
                return None;
            }
        }
        // the last step's switch has ended: a whole window is measured from here
        if self.settling {
            self.settling = false;
            self.quiet_until = now + self.plan.window;
            for q in self.samples.values_mut() {
                q.clear();
            }
            self.ticks.clear();
        }
        if now < self.quiet_until {
            return None;
        }
        // pictures given up and made over the window, where a whole window was seen
        let (mut shed, mut made) = (0u64, 0u64);
        for q in self.samples.values() {
            if let (Some(&(t0, s0, m0)), Some(&(t1, s1, m1))) = (q.front(), q.back())
                && t1 >= t0 + self.plan.window * 9 / 10
            {
                shed += s1.saturating_sub(s0);
                made += m1.saturating_sub(m0);
            }
        }
        // A step a viewer sees is worth making when the share of pictures given up, or of
        // ticks that ran over, is the threshold's. A step that costs the viewer nothing (the
        // input is no larger than the rung below) is worth making while any tick runs over
        // or any picture is given up: there is nothing to weigh it against.
        let ticks = self.ticks_seen();
        let over =
            ticks.is_some_and(|(_, n, o, _)| n > 0 && o as f64 >= self.plan.threshold * n as f64);
        let any = shed > 0 || ticks.is_some_and(|(_, _, o, _)| o > 0);
        let costly = (made > 0 && shed as f64 >= self.plan.threshold * made as f64) || over;
        if costly || any {
            let need = self.need(self.deficit(c), c).max(1);
            let free = !costly;
            let steps = choose_of(c, need, free);
            if steps.is_empty() {
                return None;
            }
            // (what a decision was sized by, for the plant's log: the deficit in pictures
            // given up and in ticks that ran over, and the work the steps are to shed)
            tracing::info!(
                deficit = self.deficit(c),
                overrun = self.overrun(c),
                need,
                steps = steps.len(),
                free_only = free,
                "overload: steps decided"
            );
            if !sound_of(c, need, &steps, free) {
                // (never seen: the rule is what `choose` is written to; if it ever is, the
                // steps are not made, and the next window decides again)
                tracing::error!(
                    need,
                    steps = ?steps,
                    "overload: the steps chosen do not keep the rule of priorities; not made"
                );
                self.quiet_until = now + self.plan.window;
                return None;
            }
            if self.last_up.is_some_and(|u| now < u + 2 * self.plan.window) {
                self.recover = (self.recover * 2).min(RECOVER_MAX);
            }
            self.queue = steps.into();
            // (nothing else is decided until they are made and a window has passed)
            self.quiet_until = now + self.plan.window;
            return self.next_queued(now, c);
        }
        if now >= self.last_shed + self.recover && now >= self.last_move + self.recover {
            // the step up that gives the most picture back for the work it adds, in the
            // highest priority that has one
            let up = |x: &Candidate| {
                let (a, b) = (x.ladder.get(x.rung)?, x.ladder.get(x.rung.checked_sub(1)?)?);
                Some((
                    b.detail.saturating_sub(a.detail),
                    b.mbs.saturating_sub(a.mbs).max(1),
                ))
            };
            let pick = c
                .iter()
                .filter(|x| x.encoding)
                .filter_map(|x| Some((x, up(x)?)))
                .max_by(|(x, (ga, wa)), (y, (gb, wb))| {
                    let l = u128::from(*ga) * u128::from(*wb);
                    let r = u128::from(*gb) * u128::from(*wa);
                    x.priority
                        .cmp(&y.priority)
                        .then(l.cmp(&r))
                        .then(wb.cmp(wa))
                        .then(y.id.cmp(&x.id))
                })
                .map(|(x, _)| x)?;
            if !pick.ready {
                return None;
            }
            self.last_up = Some(now);
            self.moved(now, pick.id);
            return Some(Step::Up(pick.id, pick.rung - 1));
        }
        None
    }

    fn moved(&mut self, now: u64, id: ProgramId) {
        self.quiet_until = now + self.plan.window;
        self.last_move = now;
        self.settling = true;
        self.reset(id);
    }
}

#[cfg(test)]
mod tests;
