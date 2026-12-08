//! Where each live input's video is decoded, by what is measured while it runs.
//!
//! The first place of an input comes from a table ([`crate::decode`]: the card's decoder
//! while its measured capacity holds). A table cannot know a mix of fifty inputs, or what else
//! the card and the cores are doing, and an input that was put on the card stayed there
//! however late its pictures came. So the places are corrected by the one thing that matters:
//! whether pictures come out of the decoders in time. Every input says how many of its
//! pictures were decoded and how many of those were late ([`Governor::report`]), and one
//! [`Governor`] for the server moves inputs between three places:
//!
//! 1. **the card's decoder**;
//! 2. **software** in the input's worker, while the machine has cores to spare
//!    ([`Policy::spare_cores`]: measured, the idle time of all cores over the last second;
//!    the table's cost of a kind was several times what inputs took on nixark, so it only
//!    orders the candidates);
//! 3. **key frames only**: the input's other packets are not given to its decoder at all. It
//!    then shows a picture or two a second, with its sound whole, and costs next to nothing.
//!    An input is never taken off the air (the server's rule), and this is the least a
//!    program can show that is still its input.
//!
//! When the inputs on the card are late, one goes to software: the one that takes the most
//! off the card among those a software decoder holds. When the machine has no cores to
//! spare, the input of the lowest priority goes to key frames instead; and a software input
//! that is late by itself goes to key frames, since its decoder is not enough for it. One
//! move at a time, then a wait to see what it did. After a minute without late pictures one
//! input goes back up a place; one that had to come down again soon after is held down for
//! twice as long the next time, up to half an hour, so that a plant at its limit settles
//! instead of trying for ever.
//!
//! No place is one an input cannot leave. Whatever brought an input down, it goes up again
//! when its hold is over, no place is behind and there is room above it (cores for software,
//! the card's decoder for the card): also an input that was late in software by itself,
//! which is tried there again, at its doubling hold. What was measured once may have been
//! the moment's doing (the server's start, a busy minute), and an input left at key frames
//! for good has been refused in all but name. (Seen on nixark: of 16 inputs of one kind in
//! software, one was found late two seconds after the server's start and showed a picture
//! every two seconds for the twenty minutes the run lasted.) And an input's first pictures
//! are not counted, as those after a move are not ([`Policy::grace`]): its decoder has just
//! been opened, as have those of every other input when the server starts.
//!
//! Going up is a trial of the place, not of the input: the one that comes down when the trial
//! fails is the one that frees the most, seldom the one that went up. So the wait before the
//! next input goes up is the governor's own, and it doubles (to the same half hour) each time
//! a place falls behind after an input went up. An input that leaves makes room: the wait
//! starts again from a minute. (Seen on nixark, 50 inputs with the card's decoder at its
//! limit: an input went up every minute, the third one was too much, three came down, and so
//! on for ever, each round with late pictures and three programs on their slates.)
//!
//! Better than a trial is a card that says how busy its decoder is
//! ([`Governor::set_card_use`]: NVIDIA's does): an input then goes up to it only while it has
//! room ([`Policy::card_room`]), and a full card is not tried at all.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Where an input's video is decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// Key frames only.
    KeyFrames,
    /// In software, every picture.
    Software,
    /// On the card's decoder, every picture.
    Card,
}

impl Level {
    /// For logs and metrics.
    pub fn name(self) -> &'static str {
        match self {
            Self::Card => "card",
            Self::Software => "software",
            Self::KeyFrames => "key_frames",
        }
    }
}

/// The governor's settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Policy {
    /// Cores the machine keeps idle: an input goes to software only while more than this many
    /// are idle (and half a core more, for the input).
    pub spare_cores: f64,
    /// Cores one software decoder has (its threads): an input the table costs more is not
    /// expected to keep up in software.
    pub software_cores: f64,
    /// The share of late pictures, among the inputs of one place, that means the place is
    /// behind.
    pub late_share: f64,
    /// Over how long pictures are counted.
    pub window: Duration,
    /// How long after a move nothing else is moved: what the move did is seen first.
    pub settle: Duration,
    /// How long no place may be behind before an input goes back up, and the least an input
    /// that came down stays down.
    pub clean: Duration,
    /// The longest an input is held down.
    pub hold_max: Duration,
    /// How long after its move, and after it came, an input's pictures are not counted. A
    /// move makes the worker open the decoder anew in the other place: pictures stop until
    /// the next key frame, and the first ones after it may be late. Those are the move's
    /// doing, not the new place's.
    /// (Seen on nixark: every input moved to software while the card was overloaded was
    /// found "late in software" at the very next step, four seconds later, and sent on to key
    /// frames, though each of them decodes in software at five times real time or more.)
    pub grace: Duration,
    /// An input goes up to the card only while the card's decoder, where it says how busy it
    /// is ([`Governor::set_card_use`]), was at work for less than this share of the last
    /// [`Policy::clean`], in percent. (On nixark an input of the test mix takes 2 to 3 % of
    /// the decoder. At 88 to 90 % it kept up for an hour in one run and fell behind twice,
    /// eight minutes after an input went up, in another: under 80 % there is room for one
    /// more and for what the inputs' key frames ask at once.)
    pub card_room: f64,
    /// A card whose decoder was at work for this share of the last [`Policy::clean`] or more
    /// gives an input to software though no picture is late yet (while the machine has
    /// cores to spare): what is left when the first late pictures have moved inputs off an
    /// overloaded card is a card at its limit, which is behind again some minutes later.
    /// One input's share under this, the card is neither full nor has it room.
    pub card_full: f64,
}

impl Policy {
    /// The defaults, with `spare_cores` kept idle.
    pub fn new(spare_cores: f64) -> Self {
        Self {
            spare_cores,
            software_cores: 2.0,
            late_share: 0.05,
            window: Duration::from_secs(3),
            settle: Duration::from_secs(4),
            clean: Duration::from_secs(60),
            hold_max: Duration::from_secs(1800),
            grace: Duration::from_secs(10),
            // TODO: 80 and 88 are from one card (RTX 2000 Ada) and one mix of test clips, and
            // so are the ten minutes of `card_use_high`. The numbers that matter are how much
            // one input takes of the decoder and how far its work swings with the pictures,
            // and both can be measured as inputs come and go. Late ticks rose from 5 to 55 an
            // hour over one evening with 10 to 12 inputs in software, and whether the cores
            // kept idle (`spare_cores`) are enough for the hub's thread was not looked at.
            card_room: 80.0,
            card_full: 88.0,
        }
    }
}

#[derive(Debug)]
struct Entry {
    name: String,
    /// The program's priority: a lower one comes down first.
    priority: i32,
    /// The highest place the input may have (the card, or software for an input the card
    /// has no memory for).
    top: Level,
    /// Cores it takes in software.
    cost: f64,
    level: Level,
    /// (when, pictures, late) of each report inside the window.
    seen: VecDeque<(Instant, u32, u32)>,
    /// When it last went up a place.
    raised: Option<Instant>,
    /// Not raised before this.
    hold_until: Instant,
    /// How long it is held the next time it comes down.
    hold: Duration,
    /// It was late in software by itself, and has not kept up there since: the card gives
    /// it to software last, and it goes there from key frames at its hold like any other
    /// (it is never left at key frames for good).
    too_much_for_software: bool,
    /// Its pictures are not counted before this ([`Policy::grace`]).
    counted_from: Instant,
    /// It goes up to the card only while the card's decoder is under this, percent:
    /// [`Policy::card_room`], and five less each time it came down again after going up. An
    /// input takes what its pictures take (a 1080-line one several times a 480-line one's
    /// share), and one that filled the card from 79 % to 88 % would go up and come down for
    /// ever at one threshold for all.
    raise_below: f64,
}

/// A move the governor made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Move {
    /// The input.
    pub input: String,
    /// From.
    pub from: Level,
    /// To.
    pub to: Level,
    /// Why, for the log.
    pub why: &'static str,
}

/// The places of the server's live inputs.
#[derive(Debug)]
pub struct Governor {
    policy: Policy,
    inputs: Vec<Option<Entry>>,
    next_move: Instant,
    clean_since: Instant,
    /// How long no place may be behind before an input goes up: [`Policy::clean`], doubled
    /// each time going up was followed by a place behind.
    wait: Duration,
    /// When an input last went up, until a place is found behind.
    tried: Option<Instant>,
    /// How busy the card's decoder was, in percent, at each reading of the last
    /// [`Policy::clean`].
    card_use: VecDeque<(Instant, f64)>,
    /// The mean of those readings as it was at each reading of the last ten times
    /// [`Policy::clean`]: an input goes up only when none of them was at the limit. The
    /// decoder's work rises and falls with what the inputs show (five points and more with
    /// the test clips), and a minute's mean under the limit is often a quiet minute, not
    /// room: an input went up on one and came down four minutes later, six times an hour.
    card_means: VecDeque<(Instant, f64)>,
    moves: Vec<Move>,
    /// Cores idle over the last second, as last told ([`Governor::set_idle`]).
    idle_cores: f64,
}

impl Governor {
    /// A governor without inputs.
    pub fn new(policy: Policy, now: Instant) -> Self {
        Self {
            inputs: Vec::new(),
            next_move: now,
            clean_since: now,
            wait: policy.clean,
            tried: None,
            card_use: VecDeque::new(),
            card_means: VecDeque::new(),
            moves: Vec::new(),
            idle_cores: f64::INFINITY,
            policy,
        }
    }

    /// A new input at `level`, which may go as high as `top`; `cost` is what it takes in
    /// software, in cores. Returns its handle.
    pub fn enter(
        &mut self,
        name: &str,
        priority: i32,
        level: Level,
        top: Level,
        cost: f64,
        now: Instant,
    ) -> usize {
        let e = Entry {
            name: name.to_owned(),
            priority,
            top,
            cost,
            level: level.min(top),
            seen: VecDeque::new(),
            raised: None,
            hold_until: now,
            hold: self.policy.clean,
            too_much_for_software: false,
            // (its first pictures are the start's doing: its decoder is just open, and at
            // the server's start so is every other input's)
            counted_from: now + self.policy.grace,
            raise_below: self.policy.card_room,
        };
        match self.inputs.iter().position(Option::is_none) {
            Some(i) => {
                self.inputs[i] = Some(e);
                i
            }
            None => {
                self.inputs.push(Some(e));
                self.inputs.len() - 1
            }
        }
    }

    /// The cores kept idle from now on ([`Policy::spare_cores`]; a reload's `[tuning.decode]
    /// spare_cpu_cores`): the next decision compares the idle cores with it. No input is
    /// moved by the change itself.
    pub fn set_spare_cores(&mut self, cores: f64) {
        self.policy.spare_cores = cores;
    }

    /// How many cores of the machine were idle over the last second.
    pub fn set_idle(&mut self, cores: f64) {
        self.idle_cores = cores;
    }

    /// How busy the card's decoder is now, in percent, where the card says.
    pub fn set_card_use(&mut self, percent: f64, now: Instant) {
        self.card_use.push_back((now, percent));
        while self
            .card_use
            .front()
            .is_some_and(|(t, _)| now.duration_since(*t) > self.policy.clean)
        {
            self.card_use.pop_front();
        }
        if let Some(mean) = self.card_use() {
            self.card_means.push_back((now, mean));
        }
        while self
            .card_means
            .front()
            .is_some_and(|(t, _)| now.duration_since(*t) > self.policy.clean * 10)
        {
            self.card_means.pop_front();
        }
    }

    /// The highest the minute's mean of the card's decoder has been in the last ten
    /// minutes; `None` where the card does not say; all of it (100) while there are not yet
    /// five minutes of means.
    fn card_use_high(&self) -> Option<f64> {
        self.card_use()?;
        let (first, _) = self.card_means.front()?;
        let (last, _) = self.card_means.back()?;
        if last.duration_since(*first) < self.policy.clean * 5 {
            return Some(100.0);
        }
        Some(self.card_means.iter().map(|(_, m)| *m).fold(0.0, f64::max))
    }

    /// The card's decoder over the last [`Policy::clean`], in percent: `None` where the card
    /// does not say, or has not said for most of that time yet.
    pub fn card_use(&self) -> Option<f64> {
        let (first, _) = self.card_use.front()?;
        let (last, _) = self.card_use.back()?;
        (last.duration_since(*first) >= self.policy.clean / 2)
            .then(|| self.card_use.iter().map(|(_, p)| p).sum::<f64>() / self.card_use.len() as f64)
    }

    /// Whether the machine has the cores for one more input in software.
    fn room(&self) -> bool {
        self.idle_cores >= self.policy.spare_cores + 0.5
    }

    /// The input has gone.
    pub fn leave(&mut self, id: usize) {
        if let Some(e) = self.inputs.get_mut(id)
            && e.take().is_some()
        {
            // room that was not there when going up last failed
            self.wait = self.policy.clean;
        }
    }

    /// The input starts a session: the pictures of its first [`Policy::grace`] are not
    /// counted. They are late when the session before ended in trouble of the input's own
    /// (a source that fell behind, a connection that came back), which is no word on the
    /// place they are decoded in.
    pub fn session(&mut self, id: usize, now: Instant) {
        let grace = self.policy.grace;
        if let Some(Some(e)) = self.inputs.get_mut(id) {
            e.seen.clear();
            e.counted_from = now + grace;
        }
    }

    /// The best place the input may have changed: the card has memory for its decoder now
    /// (`crate::admit`), or has none any more. An input above its new top comes down to it at
    /// once; one below goes up as any input does, when its hold is over and the place has
    /// room.
    pub fn set_top(&mut self, id: usize, top: Level) {
        if let Some(Some(e)) = self.inputs.get_mut(id) {
            e.top = top;
            e.level = e.level.min(top);
        }
    }

    /// What the input takes in software, once its kind is known.
    pub fn set_cost(&mut self, id: usize, cost: f64) {
        if let Some(Some(e)) = self.inputs.get_mut(id) {
            e.cost = cost;
        }
    }

    /// The input's program's priority changed (a reload of the configuration): from the next
    /// decision on.
    pub fn set_priority(&mut self, id: usize, priority: i32) {
        if let Some(Some(e)) = self.inputs.get_mut(id) {
            e.priority = priority;
        }
    }

    /// The input's place.
    pub fn level(&self, id: usize) -> Option<Level> {
        self.inputs.get(id)?.as_ref().map(|e| e.level)
    }

    /// Inputs at each place (key frames, software, card) and the cores counted for software.
    pub fn counts(&self) -> ([u64; 3], f64) {
        let mut n = [0; 3];
        for e in self.inputs.iter().flatten() {
            n[e.level as usize] += 1;
        }
        (n, self.used())
    }

    /// The moves made since the last call.
    pub fn take_moves(&mut self) -> Vec<Move> {
        std::mem::take(&mut self.moves)
    }

    fn used(&self) -> f64 {
        self.inputs
            .iter()
            .flatten()
            .filter(|e| e.level == Level::Software)
            .map(|e| e.cost)
            .sum()
    }

    /// Whether the inputs at `level` are behind: enough of their pictures of the window late.
    fn behind(&self, level: Level) -> bool {
        let (mut all, mut late) = (0u64, 0u64);
        for e in self.inputs.iter().flatten().filter(|e| e.level == level) {
            for (_, n, l) in &e.seen {
                all += u64::from(*n);
                late += u64::from(*l);
            }
        }
        all >= 30 && late as f64 > all as f64 * self.policy.late_share
    }

    /// `pictures` of the input were decoded since its last report, `late` of them too late
    /// to be shown. Returns the input's place, which this or another input's report may
    /// have changed.
    pub fn report(&mut self, id: usize, pictures: u32, late: u32, now: Instant) -> Option<Level> {
        let window = self.policy.window;
        for e in self.inputs.iter_mut().flatten() {
            while e
                .seen
                .front()
                .is_some_and(|(t, ..)| now.duration_since(*t) > window)
            {
                e.seen.pop_front();
            }
        }
        let e = self.inputs.get_mut(id)?.as_mut()?;
        if now >= e.counted_from {
            e.seen.push_back((now, pictures, late));
        }
        self.step(now);
        self.level(id)
    }

    /// The software input that is latest by its own count, if one is late: a software decoder
    /// has its own cores, so one that is late is too much for them by itself (10-bit HEVC of
    /// 1080 lines, say), whatever the others do.
    fn late_in_software(&self) -> Option<usize> {
        self.inputs
            .iter()
            .enumerate()
            .filter_map(|(i, e)| {
                let e = e.as_ref().filter(|e| e.level == Level::Software)?;
                let (all, late) = e.seen.iter().fold((0u64, 0u64), |(a, l), (_, n, x)| {
                    (a + u64::from(*n), l + u64::from(*x))
                });
                (all >= 15 && late as f64 > all as f64 * self.policy.late_share)
                    .then(|| (late * 1000 / all, i))
            })
            .max()
            .map(|(_, i)| i)
    }

    fn step(&mut self, now: Instant) {
        if now < self.next_move {
            return;
        }
        let card_behind = self.behind(Level::Card);
        let soft_late = self.late_in_software();
        if card_behind || soft_late.is_some() {
            self.clean_since = now;
        }
        // The card behind soon after an input went up to it: it is full, and the next trial
        // waits twice as long. (A software input late by itself says nothing of the places:
        // its own hold doubles, and the others do not wait for it.)
        if card_behind
            && let Some(t) = self.tried.take()
            && now.duration_since(t) < self.wait * 2
        {
            self.wait = (self.wait * 2).min(self.policy.hold_max);
        }
        if let Some(i) = soft_late {
            if let Some(e) = self.inputs[i].as_mut() {
                e.too_much_for_software = true;
            }
            self.lower(i, Level::KeyFrames, now, "it is late in software");
        } else if card_behind {
            // To software, if the machine has cores to spare: the input that takes the most
            // off the card among those one software decoder holds (the table's cost up to
            // the decoder's threads), else the cheapest.
            let fits = self.policy.software_cores;
            let to_soft = self
                .room()
                .then(|| {
                    self.pick(Level::Card, |e| {
                        let c = ord(e.cost);
                        if e.too_much_for_software {
                            (2, c, e.priority)
                        } else if e.cost <= fits {
                            (0, u64::MAX - c, e.priority)
                        } else {
                            (1, c, e.priority)
                        }
                    })
                })
                .flatten()
                // (one that was late there by itself would be again)
                .filter(|&i| {
                    self.inputs[i]
                        .as_ref()
                        .is_some_and(|e| !e.too_much_for_software)
                });
            match to_soft {
                Some(i) => self.lower(i, Level::Software, now, "the card's decoder is behind"),
                None => {
                    // to key frames: the least important, then the one that frees the most
                    if let Some(i) = self.pick(Level::Card, |e| {
                        (e.priority, std::cmp::Reverse(ord(e.cost)))
                    }) {
                        self.lower(
                            i,
                            Level::KeyFrames,
                            now,
                            "the card's decoder is behind and the machine has no cores to spare",
                        );
                    }
                }
            }
        } else if self.card_use().is_some_and(|p| p >= self.policy.card_full)
            && self.room()
            && now.duration_since(self.clean_since) >= self.policy.clean
            && let Some(i) = self.pick(Level::Card, |e| {
                (
                    e.too_much_for_software || e.cost > self.policy.software_cores,
                    u64::MAX - ord(e.cost),
                    e.priority,
                )
            })
            && self.inputs[i]
                .as_ref()
                .is_some_and(|e| !e.too_much_for_software && e.cost <= self.policy.software_cores)
        {
            self.lower(i, Level::Software, now, "the card's decoder is nearly full");
            self.clean_since = now;
        } else if now.duration_since(self.clean_since) >= self.wait {
            self.raise(now);
        }
    }

    /// The input at `level` with the least `key`.
    fn pick<K: Ord>(&self, level: Level, key: impl Fn(&Entry) -> K) -> Option<usize> {
        self.inputs
            .iter()
            .enumerate()
            .filter_map(|(i, e)| e.as_ref().filter(|e| e.level == level).map(|e| (key(e), i)))
            .min_by(|a, b| a.0.cmp(&b.0))
            .map(|(_, i)| i)
    }

    fn lower(&mut self, i: usize, to: Level, now: Instant, why: &'static str) {
        let (clean, hold_max) = (self.policy.clean, self.policy.hold_max);
        let Some(e) = self.inputs[i].as_mut() else {
            return;
        };
        // down again soon after it went up: it stays down twice as long this time
        e.hold = match e.raised {
            Some(t) if now.duration_since(t) < clean * 2 => (e.hold * 2).min(hold_max),
            _ => clean,
        };
        e.hold_until = now + e.hold;
        if e.raised.is_some() && e.level == Level::Card {
            e.raise_below = (e.raise_below - 5.0).max(40.0);
        }
        e.seen.clear();
        e.counted_from = now + self.policy.grace;
        self.moves.push(Move {
            input: e.name.clone(),
            from: e.level,
            to,
            why,
        });
        e.level = to;
        self.next_move = now + self.policy.settle;
    }

    /// One input a place up: the most important one that may.
    fn raise(&mut self, now: Instant) {
        let room = self.room();
        // A card that says how busy its decoder is takes another input only with room for
        // it; one that does not say is tried (the wait above).
        let card_use = self.card_use_high();
        let best = self
            .inputs
            .iter()
            .enumerate()
            .filter_map(|(i, e)| {
                let e = e.as_ref()?;
                if e.level >= e.top || now < e.hold_until {
                    return None;
                }
                let card = card_use.is_none_or(|p| p < e.raise_below);
                let to = match e.level {
                    // from key frames to where it may be: the card if it may, else software
                    Level::KeyFrames if e.top == Level::Card && card => Level::Card,
                    // (also one that was late there by itself: its hold, which doubles
                    // each time it comes down again, is what keeps the trials apart)
                    Level::KeyFrames if room => Level::Software,
                    Level::Software if card => Level::Card,
                    _ => return None,
                };
                Some(((std::cmp::Reverse(e.priority), e.level), i, to))
            })
            .min_by(|a, b| a.0.cmp(&b.0));
        if let Some((_, i, to)) = best
            && let Some(e) = self.inputs[i].as_mut()
        {
            self.moves.push(Move {
                input: e.name.clone(),
                from: e.level,
                to,
                why: "no place has been behind",
            });
            if e.level == Level::Software {
                // it kept up in software for as long as it was held there
                e.too_much_for_software = false;
            }
            e.level = to;
            e.raised = Some(now);
            if to == Level::Card {
                self.tried = Some(now);
            }
            e.seen.clear();
            e.counted_from = now + self.policy.grace;
            self.next_move = now + self.policy.settle;
            self.clean_since = now;
        }
    }
}

/// A cost as something that orders (costs are finite and not negative).
fn ord(cost: f64) -> u64 {
    (cost.max(0.0) * 1e6) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(t0: Instant, s: f64) -> Instant {
        t0 + Duration::from_secs_f64(s)
    }

    /// Runs `seconds` of reports, one a second for each input: `late(id, level)` says whether
    /// an input at that place is late now.
    fn run(
        g: &mut Governor,
        ids: &[usize],
        t0: Instant,
        from: u32,
        seconds: u32,
        late: impl Fn(&Governor, usize) -> bool,
    ) {
        for s in from..from + seconds {
            for &id in ids {
                let l = if late(g, id) { 30 } else { 0 };
                g.report(id, 30, l, secs(t0, f64::from(s)));
            }
        }
    }

    #[test]
    fn a_card_that_is_behind_gives_inputs_to_the_cores() {
        let t0 = Instant::now();
        let mut g = Governor::new(Policy::new(2.0), t0);
        g.set_idle(8.0);
        // four inputs on the card: two of 1080 lines (0.9 cores each), two of 480 (0.2)
        let ids: Vec<usize> = [("hd0", 0.9), ("hd1", 0.9), ("sd0", 0.2), ("sd1", 0.2)]
            .iter()
            .map(|(n, c)| g.enter(n, 0, Level::Card, Level::Card, *c, t0))
            .collect();
        // the card keeps up with three inputs, not with four
        let on_card = |g: &Governor| g.counts().0[Level::Card as usize];
        run(&mut g, &ids, t0, 0, 30, |g, id| {
            g.level(id) == Some(Level::Card) && on_card(g) > 3
        });
        // one went to software, the one that takes the most off the card, and nothing else
        // moved
        assert_eq!(g.counts().0, [0, 1, 3]);
        let m = g.take_moves();
        assert_eq!(m.len(), 1, "{m:?}");
        assert!(m[0].input.starts_with("hd") && m[0].to == Level::Software);
    }

    /// The cores kept idle as a reload sets them while the governor runs: the next move
    /// follows the new count. With 8 cores idle, 2 kept idle leaves room in software for an
    /// input the card cannot keep; 8 kept idle leaves none, and the same input goes to key
    /// frames instead.
    #[test]
    fn the_spare_cores_a_reload_sets_decide_the_next_move() {
        for (spare, to) in [(2.0, Level::Software), (8.0, Level::KeyFrames)] {
            let t0 = Instant::now();
            let mut g = Governor::new(Policy::new(2.0), t0);
            g.set_idle(8.0);
            g.set_spare_cores(spare);
            let ids: Vec<usize> = [("hd0", 0.9), ("hd1", 0.9), ("sd0", 0.2), ("sd1", 0.2)]
                .iter()
                .map(|(n, c)| g.enter(n, 0, Level::Card, Level::Card, *c, t0))
                .collect();
            let on_card = |g: &Governor| g.counts().0[Level::Card as usize];
            run(&mut g, &ids, t0, 0, 30, |g, id| {
                g.level(id) == Some(Level::Card) && on_card(g) > 3
            });
            let m = g.take_moves();
            assert_eq!(m.len(), 1, "{spare} cores kept idle: {m:?}");
            assert_eq!(m[0].to, to, "{spare} cores kept idle: {m:?}");
        }
    }

    #[test]
    fn a_busy_machine_sends_the_least_important_inputs_to_key_frames() {
        let t0 = Instant::now();
        // no core to spare for software
        let mut g = Governor::new(Policy::new(2.0), t0);
        g.set_idle(2.0);
        let ids: Vec<usize> = [("a", 5, 0.9), ("b", 1, 0.9), ("c", 5, 0.2)]
            .iter()
            .map(|(n, p, c)| g.enter(n, *p, Level::Card, Level::Card, *c, t0))
            .collect();
        // the card keeps up with one input only
        let on_card = |g: &Governor| g.counts().0[Level::Card as usize];
        run(&mut g, &ids, t0, 0, 40, |g, id| {
            g.level(id) == Some(Level::Card) && on_card(g) > 1
        });
        // b is the least important: key frames first; then of a and c, as important as each
        // other, the one that frees the most
        assert_eq!(g.level(ids[1]), Some(Level::KeyFrames));
        assert_eq!(g.level(ids[0]), Some(Level::KeyFrames));
        assert_eq!(g.level(ids[2]), Some(Level::Card));
    }

    #[test]
    fn an_input_goes_back_up_and_one_that_falls_again_is_held_longer() {
        let t0 = Instant::now();
        let mut g = Governor::new(Policy::new(4.0), t0);
        let ids = [
            g.enter("a", 0, Level::Card, Level::Card, 0.5, t0),
            g.enter("b", 0, Level::Card, Level::Card, 0.6, t0),
        ];
        // the card never keeps up with two
        let late = |g: &Governor, id: usize| {
            g.level(id) == Some(Level::Card) && g.counts().0[Level::Card as usize] > 1
        };
        run(&mut g, &ids, t0, 0, 20, late);
        assert_eq!(g.counts().0, [0, 1, 1]);
        // a minute clean: it is tried on the card again, is late again, comes down again
        run(&mut g, &ids, t0, 20, 80, late);
        let m = g.take_moves();
        let ups = m.iter().filter(|m| m.to == Level::Card).count();
        assert_eq!(ups, 1, "{m:?}");
        assert_eq!(g.counts().0, [0, 1, 1]);
        // held for two minutes now, not one: no second try in the next 80 s (after one
        // minute it would have come at about 130 s)
        run(&mut g, &ids, t0, 100, 80, late);
        assert!(g.take_moves().iter().all(|m| m.to != Level::Card));
        // and tried again after that
        run(&mut g, &ids, t0, 180, 60, late);
        assert_eq!(
            g.take_moves()
                .iter()
                .filter(|m| m.to == Level::Card)
                .count(),
            1
        );
    }

    #[test]
    fn a_full_card_is_tried_less_and_less_often() {
        let t0 = Instant::now();
        let mut g = Governor::new(Policy::new(2.0), t0);
        g.set_idle(8.0);
        // three small inputs on the card, three in software; the card keeps up with five
        let mut ids: Vec<usize> = ["x", "y", "z"]
            .iter()
            .map(|n| g.enter(n, 0, Level::Card, Level::Card, 0.1, t0))
            .collect();
        for (n, p, c) in [("a", 9, 0.9), ("b", 8, 0.5), ("c", 7, 0.2)] {
            ids.push(g.enter(n, p, Level::Software, Level::Card, c, t0));
        }
        let late = |g: &Governor, id: usize| {
            g.level(id) == Some(Level::Card) && g.counts().0[Level::Card as usize] > 5
        };
        let ups = |g: &mut Governor| {
            let m = g.take_moves();
            m.iter().filter(|m| m.to == Level::Card).count()
        };
        // one goes up each minute; the third is one too many, and the largest comes down
        // (not the one that went up last)
        run(&mut g, &ids, t0, 0, 200, late);
        assert_eq!(ups(&mut g), 3);
        assert_eq!(g.counts().0, [0, 1, 5]);
        assert_eq!(g.level(ids[3]), Some(Level::Software));
        // the next one goes up after two minutes clean, not one
        run(&mut g, &ids, t0, 200, 100, late);
        assert_eq!(ups(&mut g), 0);
        run(&mut g, &ids, t0, 300, 30, late);
        assert_eq!(ups(&mut g), 1);
        // it comes down again: four minutes now
        run(&mut g, &ids, t0, 330, 200, late);
        assert_eq!(ups(&mut g), 0);
        run(&mut g, &ids, t0, 530, 60, late);
        assert_eq!(ups(&mut g), 1);
        // it comes down once more (eight minutes), then an input leaves: there may be room,
        // the wait is a minute again, and the one in software goes up when its own hold
        // (four minutes) is over
        run(&mut g, &ids, t0, 590, 20, late);
        g.leave(ids[0]);
        run(&mut g, &ids[1..], t0, 610, 210, late);
        assert_eq!(ups(&mut g), 1);
    }

    #[test]
    fn a_card_that_says_it_is_busy_is_not_tried() {
        let t0 = Instant::now();
        let mut g = Governor::new(Policy::new(2.0), t0);
        g.set_idle(8.0);
        let ids = [
            g.enter("a", 0, Level::Card, Level::Card, 0.5, t0),
            g.enter("b", 0, Level::Software, Level::Card, 0.5, t0),
        ];
        // nothing is ever late; the card's decoder is at 90 %
        for s in 0..300 {
            g.set_card_use(90.0, secs(t0, f64::from(s)));
            run(&mut g, &ids, t0, s, 1, |_, _| false);
        }
        // (90 % is nearly full: a goes to software as well, and that is all)
        let m = g.take_moves();
        assert_eq!(m.len(), 1, "{m:?}");
        assert_eq!((m[0].input.as_str(), m[0].to), ("a", Level::Software));
        assert_eq!(g.card_use(), Some(90.0));
        // at 84 % nothing moves: neither full nor room
        for s in 300..500 {
            g.set_card_use(84.0, secs(t0, f64::from(s)));
            run(&mut g, &ids, t0, s, 1, |_, _| false);
        }
        assert!(g.take_moves().is_empty());
        // at 70 % they go up, one a minute, once ten minutes' readings say so
        for s in 500..1200 {
            g.set_card_use(70.0, secs(t0, f64::from(s)));
            run(&mut g, &ids, t0, s, 1, |_, _| false);
            // (not while the ten minutes still hold a mean of 84 %)
            if s < 1050 {
                assert!(g.take_moves().is_empty(), "{s}");
            }
        }
        let m = g.take_moves();
        assert!(
            !m.is_empty() && m.iter().all(|m| m.to == Level::Card),
            "{m:?}"
        );
    }

    #[test]
    fn an_input_the_card_has_no_memory_for_stays_off_it() {
        let t0 = Instant::now();
        let mut g = Governor::new(Policy::new(4.0), t0);
        let id = g.enter("a", 0, Level::Card, Level::Software, 0.5, t0);
        assert_eq!(g.level(id), Some(Level::Software));
        run(&mut g, &[id], t0, 0, 200, |_, _| false);
        assert_eq!(g.level(id), Some(Level::Software));
        assert!(g.take_moves().is_empty());
        // the card has memory for it now (`admit`): it goes up as any input does
        g.set_top(id, Level::Card);
        run(&mut g, &[id], t0, 200, 200, |_, _| false);
        assert_eq!(g.level(id), Some(Level::Card));
        assert_eq!(g.take_moves().len(), 1);
        // and none any more: it comes down at once, and stays
        g.set_top(id, Level::Software);
        assert_eq!(g.level(id), Some(Level::Software));
        run(&mut g, &[id], t0, 400, 200, |_, _| false);
        assert_eq!(g.level(id), Some(Level::Software));
    }

    #[test]
    fn a_software_input_that_is_late_by_itself_goes_to_key_frames() {
        let t0 = Instant::now();
        let mut g = Governor::new(Policy::new(2.0), t0);
        g.set_idle(12.0);
        let a = g.enter("light", 0, Level::Software, Level::Software, 0.3, t0);
        let b = g.enter("heavy", 9, Level::Software, Level::Software, 3.0, t0);
        // the heavy one is late in software whatever else happens
        run(&mut g, &[a, b], t0, 0, 20, |g, id| {
            id == b && g.level(id) == Some(Level::Software)
        });
        assert_eq!(g.level(a), Some(Level::Software));
        assert_eq!(g.level(b), Some(Level::KeyFrames));
    }

    #[test]
    fn the_pictures_of_a_move_are_not_held_against_the_new_place() {
        let t0 = Instant::now();
        let mut g = Governor::new(Policy::new(2.0), t0);
        g.set_idle(12.0);
        let ids = [
            g.enter("a", 0, Level::Card, Level::Card, 0.5, t0),
            g.enter("b", 0, Level::Card, Level::Card, 0.6, t0),
        ];
        // the card keeps up with one; an input that has just moved is late for six seconds
        // (its decoder opened anew), then on time
        let moved_at = std::cell::Cell::new(None::<u32>);
        for s in 0..40u32 {
            for &id in &ids {
                let level = g.level(id);
                let on_card = g.counts().0[Level::Card as usize];
                if level == Some(Level::Software) && moved_at.get().is_none() {
                    moved_at.set(Some(s));
                }
                let late = match level {
                    Some(Level::Card) => on_card > 1,
                    Some(Level::Software) => moved_at.get().is_some_and(|m| s < m + 6),
                    _ => false,
                };
                g.report(id, 30, if late { 30 } else { 0 }, secs(t0, f64::from(s)));
            }
        }
        // it stays in software: nothing went to key frames
        assert_eq!(g.counts().0, [0, 1, 1], "{:?}", g.take_moves());
    }

    /// What an input's decoder does in its first seconds is the start's doing, at the
    /// server's start and for an input that comes later.
    #[test]
    fn the_first_pictures_of_an_input_are_not_counted() {
        let t0 = Instant::now();
        let mut g = Governor::new(Policy::new(2.0), t0);
        g.set_idle(12.0);
        let mut ids = vec![
            g.enter("soft", 0, Level::Software, Level::Software, 0.3, t0),
            g.enter("card", 0, Level::Card, Level::Card, 0.3, t0),
        ];
        // every picture of the first six seconds late, then none
        run(&mut g, &ids, t0, 0, 6, |_, _| true);
        run(&mut g, &ids, t0, 6, 94, |_, _| false);
        assert!(g.take_moves().is_empty());
        let c = g.enter(
            "later",
            0,
            Level::Software,
            Level::Software,
            0.3,
            secs(t0, 100.0),
        );
        ids.push(c);
        run(&mut g, &ids, t0, 100, 6, |_, id| id == c);
        run(&mut g, &ids, t0, 106, 94, |_, _| false);
        assert!(g.take_moves().is_empty());
        // (late after that is late)
        run(&mut g, &ids, t0, 200, 10, |_, id| id == c);
        assert_eq!(g.level(c), Some(Level::KeyFrames));
    }

    /// Whatever brought an input to key frames, it is back at the highest place it may
    /// have once nothing is late and there is room: no place is one it cannot leave.
    #[test]
    fn an_input_at_key_frames_goes_back_up_when_it_can() {
        for top in [Level::Software, Level::Card] {
            // late in software by itself
            let t0 = Instant::now();
            let mut g = Governor::new(Policy::new(2.0), t0);
            g.set_idle(12.0);
            let id = g.enter("a", 0, Level::Software, top, 0.3, t0);
            run(&mut g, &[id], t0, 0, 30, |_, _| true);
            assert_eq!(g.level(id), Some(Level::KeyFrames), "{top:?}");
            run(&mut g, &[id], t0, 30, 300, |_, _| false);
            assert_eq!(g.level(id), Some(top), "{:?}", g.take_moves());
        }
        // the card behind and no cores to spare; then cores
        let t0 = Instant::now();
        let mut g = Governor::new(Policy::new(2.0), t0);
        g.set_idle(0.0);
        let id = g.enter("a", 0, Level::Card, Level::Card, 0.3, t0);
        run(&mut g, &[id], t0, 0, 30, |_, _| true);
        assert_eq!(g.level(id), Some(Level::KeyFrames));
        run(&mut g, &[id], t0, 30, 300, |_, _| false);
        assert_eq!(g.level(id), Some(Level::Card));
    }

    /// An input that is too much for software every time is tried there again all the
    /// same, less and less often, and the other inputs do not wait for it.
    #[test]
    fn an_input_that_is_always_late_in_software_is_tried_at_its_doubling_hold() {
        let t0 = Instant::now();
        let mut g = Governor::new(Policy::new(2.0), t0);
        g.set_idle(12.0);
        let heavy = g.enter("heavy", 0, Level::Software, Level::Software, 3.0, t0);
        let light = g.enter("light", 0, Level::Software, Level::Software, 0.3, t0);
        let late = |g: &Governor, id: usize| id == heavy && g.level(id) == Some(Level::Software);
        run(&mut g, &[heavy, light], t0, 0, 3600, late);
        let m = g.take_moves();
        let ups: Vec<&Move> = m.iter().filter(|m| m.to == Level::Software).collect();
        // (held a minute, then 2, 4, 8, 16 and 30)
        assert!((4..=6).contains(&ups.len()), "{m:?}");
        assert!(m.iter().all(|m| m.input == "heavy"));
        assert_eq!(g.level(light), Some(Level::Software));
        // the governor's own wait is for a card that was tried
        assert_eq!(g.wait, g.policy.clean);
    }
}
