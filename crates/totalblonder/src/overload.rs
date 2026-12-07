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
//! - **down** when the loss of the last `window` is steady ([`Governor::steady`]: in at
//!   least half of its seconds), and, for a step the viewer sees, at least `threshold` of all
//!   pictures were given up (or ticks ran over). It estimates the work that did not fit ([`Governor::deficit`]), adds headroom, and
//!   chooses the steps that shed at least that much work for the least picture lost
//!   ([`choose`]): the lowest priority first, and within a priority the set of steps with the
//!   least loss of the inputs' own detail, then the fewest switches, then the least work
//!   shed. A step that still shows all the input has (a 480-line input in a 720p program)
//!   loses nothing and so goes first. The steps are issued back to back, each when the one
//!   before has been carried out; then a whole window is measured before the next decision.
//!   Under the threshold, steps that lose nothing are still made. One tick stalled, or a
//!   burst of a second or two, is not lack of room, whatever share of the window it is.
//! - **reduced effort** is a loss too, a smaller one. The deadline policy codes a tick that
//!   would not fit without the second motion pass before it gives a picture up
//!   (`tb_m2v_encoder::shed`): the pictures are all there, a little worse. It is no work
//!   that did not fit and never calls for a step a viewer sees. But an encoder that codes
//!   most of its ticks so is resting at reduced effort ([`Governor::eased`]): then the
//!   steps that lose nothing are made, as for a steady loss, and no program steps up.
//! - **up** when no picture was given up for `recover`, and nothing moved for as long: in
//!   the highest priority with a program below its top rung, the step that gives the most
//!   picture back for the work it adds moves one rung up (ties: the earlier program), if
//!   the room the ticks show has held the work it adds for as long ([`Governor::room`]). A
//!   decision to step
//!   down within two windows of a step up doubles `recover` (at most an hour), so a program
//!   that does not fit is not switched back and forth.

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

/// The hub's ticks as it counts them, for [`Governor::sample_ticks`]. Times in 27 MHz ticks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Ticks {
    /// Ticks run since the hub's start.
    pub ticks: u64,
    /// Those that took longer than their budget from the moment the thread woke (work that
    /// did not fit; a tick that ended late because the thread was woken late did not run
    /// over).
    pub over: u64,
    /// The time by which they did, summed.
    pub over_time: u64,
    /// The longest tick since the sample before, from the thread's wake to the tick's end
    /// (0: none ran, or not measured).
    pub longest: u64,
    /// The time of a tick at which the deadline policy begins to give pictures up: the
    /// tick's budget over the policy's safety factor (0: not known).
    pub limit: u64,
    /// Ticks the deadline policy had coded at reduced effort (without the second motion
    /// pass), since the hub's start.
    pub reduced: u64,
    /// The device's throughput in the last three ticks that coded something, newest first:
    /// macroblocks a second of the tick's coding, less the time the thread waited for a CPU
    /// in it ([`Tick::coding`]).
    pub rates: [u64; 3],
}

/// One tick as the hub measured it, for [`Ticks::count`]. Times in 27 MHz ticks.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Tick {
    /// Its budget: [`BUDGET`] of the time to the next tick at which a program is due.
    pub budget: u64,
    /// From the thread's wake to the tick's end.
    pub took: u64,
    /// How late the thread woke: from the time the tick was due to begin to the thread's
    /// wake (the clock woke it late, or the tick before ran into this one's time).
    pub late: u64,
    /// Of `took`, the time the thread was ready to run and waited for a CPU (0: not
    /// measured).
    pub waited: u64,
    /// The deadline policy's safety factor: it plans a tick to use `1 / safety` of the time
    /// left.
    pub safety: f64,
    /// What the deadline policy planned the tick with, where it planned it: the time left,
    /// the throughput and the work of the tick's pictures (`None`: it did not, the tick
    /// had no deadline, no candidate or no measured throughput yet).
    pub plan: Option<tb_m2v_encoder::shed::Budget>,
    /// The macroblocks the device coded in the tick.
    pub coded: f64,
    /// The time the tick's coding took (from the conversions' submit to their end, the
    /// encoder's tick between), less the time the thread waited for a CPU in it.
    pub coding: u64,
    /// Of `waited`, the part before the coding began (the hub's preparation of the tick:
    /// the time left to the deadline when the policy planned is less by it).
    pub waited_before: u64,
}

impl Ticks {
    /// Count tick `t` (SPEC §12.1, "Work that did not fit", "A late start", "Nor is a wait
    /// for a CPU"): a tick that took longer than
    /// its budget from the thread's wake, less the time the thread waited for a CPU in it,
    /// ran over by the difference (a tick that ended late because the thread was woken late
    /// or not run did not run over: no step of a program cures that); and the longest tick
    /// since the governor's last sample, so measured, against the time at which the
    /// deadline policy begins to give pictures up. Whether the pictures the
    /// deadline policy gave up in the tick are work that did not fit.
    pub fn count(&mut self, t: &Tick) -> bool {
        // The time the thread waited for a CPU in the tick is no time of the device's: a
        // step of a program does not give it back.
        let took = t.took.saturating_sub(t.waited);
        self.ticks += 1;
        if took > t.budget {
            self.over += 1;
            self.over_time += took - t.budget;
        }
        self.longest = self.longest.max(took);
        self.limit = (t.budget as f64 / t.safety.max(1.0)) as u64;
        // A tick that began late has that much less time: the policy gives up pictures for
        // it that it would have coded on time. And the policy plans with its throughput in
        // wall time, the thread's waits for a CPU in it: under CPU contention it gives up
        // pictures the device had time for. Neither is work that did not fit (a step of a
        // program gives neither back). Whether the pictures would have fitted: the policy's
        // own test, its work (at reduced effort, its macroblocks) against what the device
        // does in the time the tick would have had on time, at the better of the throughput
        // the policy planned with and the device's own in the last three ticks.
        let device = self.rates.iter().copied().max().unwrap_or(0) as f64;
        // (the time it would have had: what was left when the policy planned, and what the
        // late wake and the thread's waits for a CPU before the coding took of it)
        let fitted = t.plan.is_some_and(|p| {
            let lost = t.late + t.waited_before.min(t.waited);
            let left = p.budget + lost as f64 / HZ as f64;
            let rate = p.rate.max(device);
            rate > 0.0 && left > 0.0 && p.mbs <= rate * left / t.safety.max(1.0)
        });
        if t.coded > 0.0 && t.coding > 0 {
            let r = (t.coded * HZ as f64 / t.coding as f64) as u64;
            self.rates = [r, self.rates[0], self.rates[1]];
        }
        !fitted
    }
}

/// The governor of one hub.
#[derive(Debug, Clone)]
pub struct Governor {
    plan: OverloadPlan,
    /// Per program: (time, pictures given up, pictures made), the counters as sampled.
    samples: BTreeMap<ProgramId, VecDeque<(u64, u64, u64)>>,
    /// No decision before this time.
    quiet_until: u64,
    /// The last time work was found not to fit (a steady loss, or reduced effort
    /// as a rule) or no step up to fit the room measured; or the start.
    last_shed: u64,
    last_up: Option<u64>,
    last_move: u64,
    recover: u64,
    /// Steps down decided and not yet issued, in order.
    queue: VecDeque<(ProgramId, usize)>,
    /// A step was issued and its window has not started: it starts when the switch has ended.
    settling: bool,
    /// The hub's ticks as sampled, with the time of each sample.
    ticks: VecDeque<(u64, Ticks)>,
    /// A loss that was not steady is logged once a window: not before this time.
    noted_until: u64,
    /// Whether anything was lost (a picture given up, a tick that ran over) since the
    /// decision before, and the seconds of the window with whether anything was lost in
    /// each ([`Governor::steady`]).
    lost_now: bool,
    seconds: VecDeque<(u64, bool)>,
    /// A step up was issued and is not yet known to be made: what `last_move` and `last_up`
    /// were before it ([`Governor::refused`]).
    undo: Option<(u64, Option<u64>)>,
    /// How long after a step up that was refused the next is tried.
    retry: u64,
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
/// program, one a program, a program stepping only when every program of lower priority
/// steps to the rung that sheds its most and that does not cover the need, and the need
/// covered or every program at its most. The check is proven to imply the rule (Verus, `tb-pool`); the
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
            noted_until: 0,
            lost_now: false,
            seconds: VecDeque::new(),
            undo: None,
            retry: plan.window,
        }
    }

    /// The hub's ticks at `now` ([`Ticks`]).
    pub fn sample_ticks(&mut self, now: u64, t: Ticks) {
        if self.ticks.back().is_some_and(|(_, b)| t.over > b.over) {
            self.lost_now = true;
        }
        self.ticks.push_back((now, t));
        while self.ticks.len() > 2
            && self
                .ticks
                .get(1)
                .is_some_and(|&(at, _)| at + self.plan.window <= now)
        {
            self.ticks.pop_front();
        }
    }

    /// Whether the encoder rests at reduced effort: of a whole window seen, at least half of
    /// the ticks were coded without the second motion pass, so the usual tick is. Fewer are
    /// what the effort step is for (a burst, a heavy picture, a stalled tick), and cost
    /// about three hundredths of the bit rate on the pictures of those ticks. At half and
    /// more the viewer has the lesser picture as a rule, and the ticks are at their limit:
    /// a step that costs nothing is worth making ([`Governor::decide`]), one that costs
    /// picture is not (a format lost for a twentieth of the device's time), and a step up
    /// would add work to an encoder that already does less than it is configured for.
    pub fn eased(&self) -> bool {
        let (Some(&(t0, a)), Some(&(t1, b))) = (self.ticks.front(), self.ticks.back()) else {
            return false;
        };
        let (n, r) = (
            b.ticks.saturating_sub(a.ticks),
            b.reduced.saturating_sub(a.reduced),
        );
        t1 >= t0 + self.plan.window * 9 / 10 && n > 0 && 2 * r >= n
    }

    /// The ticks of the window, where a whole window was seen: its length, the ticks, those
    /// that ran over, and the time they ran over by.
    fn ticks_seen(&self) -> Option<(u64, u64, u64, u64)> {
        let (&(t0, a), &(t1, b)) = (self.ticks.front()?, self.ticks.back()?);
        (t1 >= t0 + self.plan.window * 9 / 10).then(|| {
            (
                t1 - t0,
                b.ticks.saturating_sub(a.ticks),
                b.over.saturating_sub(a.over),
                b.over_time.saturating_sub(a.over_time),
            )
        })
    }

    /// How full the window's ticks were: the usual longest tick of a second as a share of
    /// the time at which pictures begin to be given up ([`Ticks::limit`]), at most 1. "Usual":
    /// the median over the window's samples of each sample's longest tick, so that the few
    /// seconds of a window in which a tick was stalled (the thread not run, the device held
    /// by another process) do not count, and a second in which any tick reached the limit
    /// does when most seconds have one. `None` where no whole window was seen or the hub
    /// does not measure it. It is what a step up is weighed by ([`Governor::room`]), and
    /// logged with every decision; a step down is not sized by it: at the same rungs it
    /// moved between 0.83 and 0.93 on the plant (2026-12-02), as much as a decision's
    /// headroom.
    pub fn load(&self) -> Option<f64> {
        self.ticks_seen()?;
        // (the first sample is where the window starts: its longest tick was before it)
        let mut l: Vec<f64> = self
            .ticks
            .iter()
            .skip(1)
            .filter(|(_, t)| t.limit > 0 && t.longest > 0)
            .map(|(_, t)| t.longest.min(t.limit) as f64 / t.limit as f64)
            .collect();
        if l.is_empty() {
            return None;
        }
        l.sort_by(f64::total_cmp);
        // (of an even number, the larger of the middle two)
        Some(l[l.len() / 2])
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
            self.lost_now = true;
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

    /// The step up issued last was not made (the hub had no place for the new session yet:
    /// it has asked for one, SPEC §12.1 step 1). It is as if it had not been issued, and it
    /// is decided again a window later, then two, doubling up to `recover`: soon enough
    /// that the memory asked for is still there (the hub gives an extent nobody took back
    /// after half a minute; a governor that came back after `recover` found it gone, and
    /// the same step was refused every five minutes, the plant, 2026-12-02), and not every
    /// window for ever where there is none to have.
    pub fn refused(&mut self, now: u64) {
        if let Some((moved, up)) = self.undo.take() {
            (self.last_move, self.last_up) = (moved, up);
            self.settling = false;
            self.quiet_until = now + self.retry;
            self.retry = (self.retry * 2).min(self.plan.recover.max(self.plan.window));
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
    /// ticks then have to spare. That holds where the ticks are full, which is why a
    /// decision is made only for a steady loss ([`Governor::steady`]): until 2026-12-02 any loss in a window made one, and on the
    /// plant a single tick that ran over, in ten seconds of ticks that took two thirds of
    /// their time on average, stepped four programs (the headroom: a tenth of all the work,
    /// for a deficit of four hundredths of a percent of it), and the next such tick four
    /// more.
    pub fn need(&self, deficit: u64, c: &[Candidate]) -> u64 {
        let work: u64 = c.iter().filter(|x| x.encoding).map(Candidate::work).sum();
        let done = work.saturating_sub(deficit);
        deficit.saturating_add((done as f64 * self.plan.headroom) as u64)
    }

    /// Whether the window's loss is steady: something was lost (a picture given up, a tick
    /// that ran over) in at least half of its seconds, of a whole window seen. Then the
    /// ticks are at their limit as a rule, and a step that costs the viewer nothing is
    /// worth making whatever the share lost. A loss in one second or two of ten is a tick
    /// that was stalled (the thread not run, the device held): the ticks beside it had
    /// room, and no step is sized to cure it.
    pub fn steady(&self) -> bool {
        self.lost_seconds()
            .is_some_and(|(lost, all)| 2 * lost >= all)
    }

    /// The seconds of the window in which something was lost, and all its seconds; `None`
    /// until a whole window was seen.
    fn lost_seconds(&self) -> Option<(usize, usize)> {
        let (&(t0, _), &(t1, _)) = (self.seconds.front()?, self.seconds.back()?);
        // (the first entry is where the window starts: what it says was lost before it)
        (t1 >= t0 + self.plan.window * 9 / 10).then(|| {
            (
                self.seconds.iter().skip(1).filter(|(_, l)| *l).count(),
                self.seconds.len() - 1,
            )
        })
    }

    /// The work a step up may add, by the load measured ([`Governor::load`]): the work
    /// that fits with one and a half times the headroom of the ticks' time to spare, less
    /// the work asked for. The work done took `load` of the time at which pictures begin to
    /// be given up; in `1 - 1.5 * headroom` of that time the device does
    /// `done * (1 - 1.5 * headroom) / load`. (One and a half times: the load measured moves
    /// a few hundredths from window to window with nothing changed, and a step up is to
    /// leave the ticks clear of their limit by more than that.) `None` where the load is
    /// not measured.
    pub fn room(&self, deficit: u64, c: &[Candidate]) -> Option<u64> {
        let load = self.load()?;
        let headroom = self.plan.headroom * 1.5;
        let work: u64 = c.iter().filter(|x| x.encoding).map(Candidate::work).sum();
        let done = work.saturating_sub(deficit);
        let fits = match load > 0.0 {
            true => (done as f64 * (1.0 - headroom).max(0.0) / load) as u64,
            false => done,
        };
        Some(fits.saturating_sub(work))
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
                    self.undo = None;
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
        // (the seconds of the window, each with whether anything was lost in it)
        self.seconds
            .push_back((now, std::mem::take(&mut self.lost_now)));
        while self.seconds.len() > 2
            && self
                .seconds
                .get(1)
                .is_some_and(|&(t, _)| t + self.plan.window <= now)
        {
            self.seconds.pop_front();
        }
        if !self.plan.enabled {
            self.queue.clear();
            return None;
        }
        if c.iter().any(|x| x.switching) {
            // (a step up that is being made was not refused)
            if self.undo.take().is_some() {
                self.retry = self.plan.window;
            }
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
            self.seconds.clear();
            self.seconds.push_back((now, false));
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
        // A step is made for a loss that is steady (sustained overload): a tick stalled, or
        // a burst of a second or two, in a window is not lack of room, and is over by the
        // time a step is made. A step a viewer sees is worth making when the share of
        // pictures given up, or of ticks that ran over, is also the threshold's. A step that
        // costs the viewer nothing (the input is no larger than the rung below) is worth
        // making for less, there being nothing to weigh it against.
        let ticks = self.ticks_seen();
        let over =
            ticks.is_some_and(|(_, n, o, _)| n > 0 && o as f64 >= self.plan.threshold * n as f64);
        let any = shed > 0 || ticks.is_some_and(|(_, _, o, _)| o > 0);
        let costly = (made > 0 && shed as f64 >= self.plan.threshold * made as f64) || over;
        let steady = self.steady();
        // Reduced effort is not work that did not fit (it adds nothing to the deficit and
        // nothing to the share that makes a step costly); resting at it calls for the
        // steps that cost nothing, sized as for a steady loss: the deficit (none, if no
        // picture was given up and no tick ran over) and the headroom.
        let eased = self.eased();
        let deficit = self.deficit(c);
        if any && !steady && now >= self.noted_until {
            self.noted_until = now + self.plan.window;
            tracing::info!(
                deficit,
                overrun = self.overrun(c),
                pictures = shed,
                ticks_over = ticks.map_or(0, |t| t.2),
                seconds = self.lost_seconds().map_or(0, |s| s.0),
                load = self.load().map(|l| (l * 1000.0) as u64),
                threshold = costly,
                "overload: lost, not steadily; no step"
            );
        }
        if (any && steady) || eased {
            // (no step up while work does not fit, or fits only at reduced effort)
            self.last_shed = now;
            let need = self.need(deficit, c).max(1);
            let free = !(costly && steady);
            let steps = choose_of(c, need, free);
            if steps.is_empty() {
                return None;
            }
            // (what a decision was sized by, for the plant's log: the deficit in pictures
            // given up and in ticks that ran over, the seconds of the window in which
            // something was lost, how full the ticks were (thousandths of their limit),
            // and the work the steps are to shed)
            tracing::info!(
                deficit,
                overrun = self.overrun(c),
                seconds = self.lost_seconds().map_or(0, |s| s.0),
                load = self.load().map(|l| (l * 1000.0) as u64),
                need,
                steps = steps.len(),
                free_only = free,
                reduced_effort = eased,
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
        // The step up that gives the most picture back for the work it adds, in the highest
        // priority that has one: of those whose work the room measured holds (where the hub
        // does not measure its ticks, of all: the back-off of `recover` is then all there
        // is).
        let up = |x: &Candidate| {
            let (a, b) = (x.ladder.get(x.rung)?, x.ladder.get(x.rung.checked_sub(1)?)?);
            Some((
                b.detail.saturating_sub(a.detail),
                b.mbs.saturating_sub(a.mbs).max(1),
            ))
        };
        let room = self.room(deficit, c);
        let pick = c
            .iter()
            .filter(|x| x.encoding)
            .filter_map(|x| Some((x, up(x)?)))
            .filter(|(_, (_, w))| room.is_none_or(|r| *w <= r))
            .max_by(|(x, (ga, wa)), (y, (gb, wb))| {
                let l = u128::from(*ga) * u128::from(*wb);
                let r = u128::from(*gb) * u128::from(*wa);
                x.priority
                    .cmp(&y.priority)
                    .then(l.cmp(&r))
                    .then(wb.cmp(wa))
                    .then(y.id.cmp(&x.id))
            })
            .map(|(x, _)| x);
        let Some(pick) = pick else {
            // (no step fits now: the room is to be there for all of `recover`, not in one
            // window of it. The load measured moves with nothing changed; a step up made
            // in a window that happened to read low is stepped down again in one that
            // reads high, the plant, 2026-12-02.)
            if room.is_some() {
                self.last_shed = now;
            }
            return None;
        };
        if now >= self.last_shed + self.recover && now >= self.last_move + self.recover {
            if !pick.ready {
                return None;
            }
            self.undo = Some((self.last_move, self.last_up));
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
