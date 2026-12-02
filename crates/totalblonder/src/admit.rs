//! Which inputs' decoders are on the card, by what decoders are measured to take (SPEC
//! §13.4). Sans-io: the hub feeds it the card's free memory as the memory thread reads it and
//! what the decoder threads report, and does what it answers.
//!
//! A decoder's memory is the driver's, inside a worker process: the server cannot place it,
//! only count it. What it can read is the card's free memory, and it knows what it holds
//! itself (its arena, its extents, the picture regions it exported). The rest of what is in
//! use is other processes' (`other`, read once before any decoder has started) and the
//! decoders'. So:
//!
//! - **The measurement** is `in use − ours − other`, taken when no decoder is still starting
//!   (every promise is at least [`SETTLE`] old), and divided among the kinds of the inputs
//!   that decode on the card in proportion to their estimates: with one kind on the card,
//!   as on the plant, it is that kind's mean, the workers' contexts included.
//! - **The estimate** of a kind (`tb_pool::budget::Estimate`) is the first measurement, then
//!   the most ever measured; its margin is the most a measurement ever exceeded the estimate
//!   made before it. Before any measurement it is the prior. Estimates are kept in the state
//!   file, so a start admits by what the last run measured.
//! - **Admission** is `tb_pool::budget::Budget::grant`: an input's decoder is let onto the
//!   card when the free memory read holds its estimate and margin (and, at start, its
//!   picture region), everything promised to decoders that are still starting, and the floor.
//!   An input not admitted is decoded in software, and is admitted later, when a
//!   measurement or a decoder that left has made room: the placement governor then moves it
//!   up as it moves any input (`placement::Governor::set_top`).
//!
//! What is not known here: that the free memory read is still free when a worker takes its
//! decoder's (another process may take it: the worker then fails over to software by itself),
//! and that `other` stays what it was (if it grows, the decoders are measured too large,
//! which errs toward software).

use tb_pool::budget::Estimate;
use tb_pool::ledger::Ledger;
use tb_timeline::admission::InputKind;

use crate::time::HZ;

/// How long a decoder that was let onto the card has to take its memory before the card is
/// measured again, 27 MHz ticks: workers start a few at a time, and each opens its decoder
/// at its input's first key frame.
pub const SETTLE: u64 = 20 * HZ;

/// The least picture region an input is given (the least `[tuning.decode] decode_pool_mib`).
pub const REGION_LEAST: u64 = tb_pool::ledger::REGION_LEAST;

/// The kind of an input whose pictures have not been seen.
pub const UNKNOWN: u32 = tb_pool::ledger::UNKNOWN;

/// The pictures of an input the pipeline holds on the card: a second of them (what the
/// mapper holds, `live::HOLD`, and those on their way), and sixteen for the decoder's own
/// reordering and the worker's hand-over; at most what a worker's pool has.
pub fn pictures_held(fps: f64) -> u64 {
    ((fps.clamp(1.0, 120.0).ceil() as u64) + 16).min(128)
}

/// The bytes of the picture region an input of `kind` needs: [`pictures_held`] pictures of
/// its size and depth, 4:2:0, rows as the worker lays them out (to 64 bytes).
pub fn region_need(kind: &InputKind) -> u64 {
    let depth = if kind.bits > 8 { 2 } else { 1 };
    let row = (u64::from(kind.w) * depth).div_ceil(64) * 64;
    let h = u64::from(kind.h);
    let picture = row * h + row * h.div_ceil(2);
    let slot = picture.div_ceil(4096) * 4096;
    (pictures_held(kind.fps) * slot).div_ceil(1 << 20) << 20
}

/// The key of a kind of input: its codec, its coded size in macroblocks, its depth. (Never
/// [`UNKNOWN`].)
pub fn kind_key(kind: &InputKind) -> u32 {
    let codec = kind.codec as u32 & 0xf;
    let (w, h) = (kind.w.div_ceil(16) & 0x3ff, kind.h.div_ceil(16) & 0x3ff);
    1 | codec << 1 | u32::from(kind.bits > 8) << 5 | w << 6 | h << 16
}

/// What a run leaves for the next start.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Saved {
    /// Each kind's estimate and margin, bytes.
    pub kinds: Vec<(u32, u64, u64)>,
    /// The largest picture region an input needed, bytes (0: none seen).
    pub region: u64,
}

impl Saved {
    /// As a member of the state file.
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "kinds": self.kinds.iter().map(|(k, b, s)| serde_json::json!([k, b, s])).collect::<Vec<_>>(),
            "region": self.region,
        })
    }

    /// From the state file's member (anything else: nothing saved).
    pub fn from_json(v: &serde_json::Value) -> Saved {
        let kinds = v["kinds"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|e| {
                        Some((
                            u32::try_from(e[0].as_u64()?).ok()?,
                            e[1].as_u64()?,
                            e[2].as_u64()?,
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Saved {
            kinds,
            region: v["region"].as_u64().unwrap_or(0),
        }
    }
}

/// The state file's member.
pub const MEMBER: &str = "decoders";

/// The ledger of the decoders on one card: `tb_pool::ledger::Ledger` (the inputs, what is
/// promised to each, who was told to leave: checked by Verus, SPEC §13.4), and what goes to
/// the state file.
#[derive(Debug)]
pub struct Decoders {
    ledger: Ledger,
    /// The largest picture region this run's inputs need, by their pictures as decoded.
    region: u64,
    /// What the last run kept of it.
    kept_region: u64,
    /// Something changed that the state file does not have.
    dirty: bool,
}

impl Decoders {
    /// A ledger that keeps `floor` bytes of the card free, takes a decoder of a kind never
    /// measured to need `prior` bytes, and starts from what the last run left.
    pub fn new(floor: u64, prior: u64, saved: &Saved) -> Decoders {
        let est = saved
            .kinds
            .iter()
            .map(|&(k, bytes, surprise)| {
                (
                    k,
                    Estimate {
                        bytes,
                        surprise,
                        seen: 1,
                    },
                )
            })
            .collect();
        Decoders {
            ledger: Ledger::new(floor, prior, est),
            region: 0,
            kept_region: saved.region,
            dirty: false,
        }
    }

    /// What is promised to a decoder of `kind`: its estimate and margin.
    pub fn promise(&self, kind: u32) -> u64 {
        self.ledger.promise(kind)
    }

    /// The picture region the last run's inputs needed (0: none kept).
    pub fn region_kept(&self) -> u64 {
        self.kept_region
    }

    /// At start, before any decoder runs: `in_use_not_ours` bytes of the card are in use
    /// that the server does not hold (other processes'), `free` are free. Which of `n`
    /// inputs get a decoder on the card, and the bytes of the picture region each of them
    /// gets (which the server allocates right after).
    ///
    /// Decoders come before regions: a decoder that does not fit sends its input to
    /// software, a region too small only sends pictures through host memory. So the
    /// region is `region` (what the inputs' pictures needed in the last run, or the
    /// fallback) only as far as every input's decoder still fits beside it: at most each
    /// input's share of the free memory less its decoder's promise, and at least
    /// [`REGION_LEAST`]. And a decoder is promised no more than the prior here, whatever
    /// was kept: **what a run keeps never lets fewer inputs onto the card at the next
    /// start than a start with nothing kept would** (test
    /// `what_is_kept_never_admits_fewer`); inputs a too-low promise lets on are measured
    /// within seconds, and a worker the card refuses decodes in software by itself.
    pub fn start(
        &mut self,
        in_use_not_ours: u64,
        free: u64,
        n: usize,
        region: u64,
        now: u64,
    ) -> (Vec<bool>, u64) {
        self.ledger.start(in_use_not_ours, free, n, region, now)
    }

    /// What decoder thread `index` reports: its input's kind (once its pictures are seen),
    /// whether its decoder runs on the card now, and the picture region it needs.
    pub fn report(&mut self, index: usize, kind: u32, on_card: bool, need: u64, prio: i32) {
        self.ledger.report(index, kind, on_card, need, prio);
        // (this run's inputs, as they are now: a need an input no longer has is forgotten)
        let most = self.ledger.inputs.iter().map(|i| i.need).max().unwrap_or(0);
        if most != self.region && most > 0 {
            self.region = most;
            self.dirty = true;
        }
    }

    /// Once a second: `in_use_not_ours` and `free` as just read. Settles the promises that
    /// are old enough, measures the decoders when none is still starting, and lets the
    /// inputs that wait onto the card as far as the budget grants: their indices.
    pub fn sample(&mut self, now: u64, in_use_not_ours: u64, free: u64) -> Vec<usize> {
        let (let_on, changed) = self.ledger.sample(now, in_use_not_ours, free, SETTLE);
        self.dirty |= changed;
        let_on
    }

    /// The server waits for `bytes` of the card for itself (0: no more): until then no
    /// input is let on with them.
    pub fn set_hold(&mut self, bytes: u64) {
        self.ledger.set_hold(bytes);
    }

    /// The driver has no room for the `want` bytes a session's extent needs, with `free`
    /// read: the inputs whose decoders leave the card for it, to software (SPEC §13.4).
    ///
    /// Sessions come first: a program on air is coded, and a decoder on the card is a saving
    /// of CPU time. What must come free is `want`, the floor and what is promised, less what
    /// is free and what the decoders already told to leave will give. The decoders of the
    /// least important programs leave first (among equals, the one let on last), each
    /// giving its kind's estimate. The selection is carried out only if it keeps the rule
    /// proven in `tb_pool::select`: nobody leaves while less important ones together could
    /// have covered the need. Inputs are degraded by this, never refused; they are let on
    /// again when the card has room (and nothing is held).
    pub fn evict(&mut self, want: u64, free: u64) -> Vec<usize> {
        self.ledger.evict(want, free)
    }

    /// Inputs let onto the card, and inputs in all.
    pub fn counts(&self) -> (usize, usize) {
        self.ledger.counts()
    }

    /// Everything the ledger holds, to compare.
    #[cfg(test)]
    fn dump(&self) -> String {
        let l = &self.ledger;
        format!(
            "{:?} {:?} {:?} {} {}",
            l.budget, l.est, l.inputs, l.other, l.hold
        )
    }

    /// What the budget counts as promised.
    #[cfg(test)]
    pub(crate) fn promised(&self) -> u64 {
        self.ledger.budget.promised
    }

    /// What to keep for the next start, if it changed since this was last asked.
    pub fn take_saved(&mut self) -> Option<Saved> {
        std::mem::take(&mut self.dirty).then(|| Saved {
            kinds: self
                .ledger
                .est
                .iter()
                .filter(|(k, _)| *k != UNKNOWN)
                .map(|(k, e)| (*k, e.bytes, e.surprise))
                .collect(),
            region: if self.region > 0 {
                self.region
            } else {
                self.kept_region
            },
        })
    }
}

/// The ledger as it was in this file until it moved to `tb_pool::ledger`, word for word:
/// what `the_ledger_does_what_admit_did` runs the moved code against.
#[cfg(test)]
#[allow(dead_code)]
mod reference {
    use tb_pool::budget::{Budget, Estimate};

    use super::{REGION_LEAST, SETTLE, Saved, UNKNOWN};

    #[derive(Debug, Clone, Copy, Default)]
    struct Input {
        kind: u32,
        /// Its decoder runs on the card now (the decoder thread's report).
        on_card: bool,
        /// It may: the budget granted it.
        allowed: bool,
        /// What is promised to it and not yet settled, and since when.
        promised: u64,
        since: u64,
        /// The picture region it needs, as reported.
        need: u64,
        /// Its program's importance, as reported.
        prio: i32,
        /// It was told to leave the card and its thread has not reported that it has.
        leaving: bool,
    }

    /// The ledger of the decoders on one card.
    #[derive(Debug)]
    pub struct Decoders {
        pub budget: Budget,
        prior: u64,
        est: Vec<(u32, Estimate)>,
        inputs: Vec<Input>,
        /// Bytes in use on the card that are neither the server's nor the decoders'.
        other: u64,
        /// The largest picture region this run's inputs need, by their pictures as decoded.
        region: u64,
        /// What the last run kept of it.
        kept_region: u64,
        /// Something changed that the state file does not have.
        dirty: bool,
        /// Bytes of the card the server waits to take for itself (an extent a session needs):
        /// no input is let on with them.
        hold: u64,
    }

    impl Decoders {
        /// A ledger that keeps `floor` bytes of the card free, takes a decoder of a kind never
        /// measured to need `prior` bytes, and starts from what the last run left.
        pub fn new(floor: u64, prior: u64, saved: &Saved) -> Decoders {
            let est = saved
                .kinds
                .iter()
                .map(|&(k, bytes, surprise)| {
                    (
                        k,
                        Estimate {
                            bytes,
                            surprise,
                            seen: 1,
                        },
                    )
                })
                .collect();
            Decoders {
                budget: Budget::new(floor),
                prior,
                est,
                inputs: Vec::new(),
                other: 0,
                region: 0,
                kept_region: saved.region,
                dirty: false,
                hold: 0,
            }
        }

        fn estimate(&self, kind: u32) -> Estimate {
            let of = |k| self.est.iter().find(|(x, _)| *x == k).map(|(_, e)| *e);
            // a kind never measured: as the kinds that were, at their largest; else the prior
            of(kind).unwrap_or_else(|| {
                self.est
                    .iter()
                    .map(|(_, e)| *e)
                    .max_by_key(|e| e.bytes.saturating_add(e.surprise))
                    .unwrap_or(Estimate::new(self.prior))
            })
        }

        /// What is promised to a decoder of `kind`: its estimate and margin.
        pub fn promise(&self, kind: u32) -> u64 {
            self.estimate(kind).promise().unwrap_or(u64::MAX)
        }

        /// The picture region the last run's inputs needed (0: none kept).
        pub fn region_kept(&self) -> u64 {
            self.kept_region
        }

        /// At start, before any decoder runs: `in_use_not_ours` bytes of the card are in use
        /// that the server does not hold (other processes'), `free` are free. Which of `n`
        /// inputs get a decoder on the card, and the bytes of the picture region each of them
        /// gets (which the server allocates right after).
        ///
        /// Decoders come before regions: a decoder that does not fit sends its input to
        /// software, a region too small only sends pictures through host memory. So the
        /// region is `region` (what the inputs' pictures needed in the last run, or the
        /// fallback) only as far as every input's decoder still fits beside it: at most each
        /// input's share of the free memory less its decoder's promise, and at least
        /// [`REGION_LEAST`]. And a decoder is promised no more than the prior here, whatever
        /// was kept: **what a run keeps never lets fewer inputs onto the card at the next
        /// start than a start with nothing kept would** (test
        /// `what_is_kept_never_admits_fewer`); inputs a too-low promise lets on are measured
        /// within seconds, and a worker the card refuses decodes in software by itself.
        pub fn start(
            &mut self,
            in_use_not_ours: u64,
            free: u64,
            n: usize,
            region: u64,
            now: u64,
        ) -> (Vec<bool>, u64) {
            self.other = in_use_not_ours;
            self.inputs = vec![Input::default(); n];
            let promise = self.promise(UNKNOWN).min(self.prior);
            let share = free.saturating_sub(self.budget.floor) / (n.max(1) as u64);
            let room = share.saturating_sub(promise) & !((1 << 20) - 1);
            let region = region.min(room.max(REGION_LEAST));
            let want = promise.saturating_add(region);
            let on = self
                .inputs
                .iter_mut()
                .map(|i| {
                    if self.budget.grant(free, want, true) {
                        (i.allowed, i.promised, i.since) = (true, want, now);
                    }
                    i.allowed
                })
                .collect();
            (on, region)
        }

        /// What decoder thread `index` reports: its input's kind (once its pictures are seen),
        /// whether its decoder runs on the card now, and the picture region it needs.
        pub fn report(&mut self, index: usize, kind: u32, on_card: bool, need: u64, prio: i32) {
            if let Some(i) = self.inputs.get_mut(index) {
                (i.kind, i.on_card, i.need, i.prio) = (kind, on_card, need, prio);
                i.leaving &= on_card;
            }
            // (this run's inputs, as they are now: a need an input no longer has is forgotten)
            let most = self.inputs.iter().map(|i| i.need).max().unwrap_or(0);
            if most != self.region && most > 0 {
                self.region = most;
                self.dirty = true;
            }
        }

        /// Once a second: `in_use_not_ours` and `free` as just read. Settles the promises that
        /// are old enough, measures the decoders when none is still starting, and lets the
        /// inputs that wait onto the card as far as the budget grants: their indices.
        pub fn sample(&mut self, now: u64, in_use_not_ours: u64, free: u64) -> Vec<usize> {
            for i in &mut self.inputs {
                if i.promised > 0 && now >= i.since.saturating_add(SETTLE) {
                    self.budget.settle(i.promised);
                    i.promised = 0;
                }
            }
            let starting = self.inputs.iter().any(|i| i.promised > 0);
            let on: Vec<u32> = self
                .inputs
                .iter()
                .filter(|i| i.on_card)
                .map(|i| i.kind)
                .collect();
            if !starting && !on.is_empty() {
                let decoders = in_use_not_ours.saturating_sub(self.other);
                let all: u128 = on
                    .iter()
                    .map(|k| u128::from(self.estimate(*k).bytes.max(1)))
                    .sum();
                let mut kinds = on.clone();
                kinds.sort_unstable();
                kinds.dedup();
                for k in kinds {
                    // the kind's share of what was measured, per decoder of the kind
                    let mine = u128::from(self.estimate(k).bytes.max(1));
                    let each = (u128::from(decoders) * mine / all.max(1)) as u64;
                    let before = self.estimate(k);
                    let e = match self.est.iter_mut().find(|(x, _)| *x == k) {
                        Some((_, e)) => e,
                        None => {
                            self.est.push((k, Estimate::new(before.bytes)));
                            let last = self.est.len() - 1;
                            &mut self.est[last].1
                        }
                    };
                    e.observe(each);
                    self.dirty |= (e.bytes, e.surprise) != (before.bytes, before.surprise);
                }
            }
            let mut let_on = Vec::new();
            for k in 0..self.inputs.len() {
                if self.inputs[k].allowed {
                    continue;
                }
                let want = self.promise(self.inputs[k].kind);
                if !self
                    .budget
                    .grant(free.saturating_sub(self.hold), want, true)
                {
                    break;
                }
                let i = &mut self.inputs[k];
                (i.allowed, i.promised, i.since) = (true, want, now);
                let_on.push(k);
            }
            let_on
        }

        /// The server waits for `bytes` of the card for itself (0: no more): until then no
        /// input is let on with them.
        pub fn set_hold(&mut self, bytes: u64) {
            self.hold = bytes;
        }

        /// The driver has no room for the `want` bytes a session's extent needs, with `free`
        /// read: the inputs whose decoders leave the card for it, to software (SPEC §13.4).
        ///
        /// Sessions come first: a program on air is coded, and a decoder on the card is a saving
        /// of CPU time. What must come free is `want`, the floor and what is promised, less what
        /// is free and what the decoders already told to leave will give. The decoders of the
        /// least important programs leave first (among equals, the one let on last), each
        /// giving its kind's estimate. The selection is carried out only if it keeps the rule
        /// proven in `tb_pool::select`: nobody leaves while less important ones together could
        /// have covered the need. Inputs are degraded by this, never refused; they are let on
        /// again when the card has room (and nothing is held).
        pub fn evict(&mut self, want: u64, free: u64) -> Vec<usize> {
            use tb_pool::select::{Cand, Pick, sound};
            let leaving: u64 = self
                .inputs
                .iter()
                .filter(|i| i.leaving)
                .map(|i| self.estimate(i.kind).bytes)
                .sum();
            let need = want
                .saturating_add(self.budget.floor)
                .saturating_add(self.budget.promised)
                .saturating_sub(free.saturating_add(leaving));
            if need == 0 {
                return Vec::new();
            }
            let cands: Vec<Cand> = self
                .inputs
                .iter()
                .map(|i| Cand {
                    prio: i.prio,
                    most: match i.on_card && i.allowed && !i.leaving {
                        true => self.estimate(i.kind).bytes,
                        false => 0,
                    },
                })
                .collect();
            let mut order: Vec<usize> = (0..cands.len()).filter(|&k| cands[k].most > 0).collect();
            order.sort_by_key(|&k| (cands[k].prio, std::cmp::Reverse(k)));
            let (mut picks, mut gain) = (Vec::new(), 0u64);
            for k in order {
                if gain >= need {
                    break;
                }
                gain = gain.saturating_add(cands[k].most);
                picks.push(Pick {
                    cand: k,
                    gain: cands[k].most,
                });
            }
            if !sound(&cands, need, &picks) {
                return Vec::new();
            }
            let out: Vec<usize> = picks.iter().map(|p| p.cand).collect();
            for &k in &out {
                (self.inputs[k].allowed, self.inputs[k].leaving) = (false, true);
            }
            out
        }

        /// Everything the ledger holds, to compare.
        pub fn dump(&self) -> String {
            format!(
                "{:?} {:?} {:?} {} {}",
                self.budget, self.est, self.inputs, self.other, self.hold
            )
        }

        /// Inputs let onto the card, and inputs in all.
        pub fn counts(&self) -> (usize, usize) {
            (
                self.inputs.iter().filter(|i| i.allowed).count(),
                self.inputs.len(),
            )
        }

        /// What to keep for the next start, if it changed since this was last asked.
        pub fn take_saved(&mut self) -> Option<Saved> {
            std::mem::take(&mut self.dirty).then(|| Saved {
                kinds: self
                    .est
                    .iter()
                    .filter(|(k, _)| *k != UNKNOWN)
                    .map(|(k, e)| (*k, e.bytes, e.surprise))
                    .collect(),
                region: if self.region > 0 {
                    self.region
                } else {
                    self.kept_region
                },
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use tb_timeline::admission::Codec;

    use super::*;

    const MIB: u64 = 1 << 20;

    fn sd() -> InputKind {
        InputKind::new(Codec::H264, 704, 480, 29.97)
    }

    /// The plant of 2026-12-02 (SPEC §13.4): a 16,380 MiB card, 64 inputs of 704x480 H.264
    /// whose decoders take 37 MiB each. The server holds 4,450 MiB before any decoder
    /// starts (its base arena and nine extents) and 300 MiB are the driver's.
    struct Plant {
        ours: u64,
        decoders: u64,
    }

    impl Plant {
        const TOTAL: u64 = 16_380 * MIB;
        const OTHER: u64 = 300 * MIB;
        fn not_ours(&self) -> u64 {
            Self::OTHER + self.decoders
        }
        fn free(&self) -> u64 {
            Self::TOTAL - self.ours - self.not_ours()
        }
    }

    #[test]
    fn the_region_is_the_input_s_pictures() {
        // 704x480 at 29.97 Hz: 46 pictures of half a megabyte
        assert_eq!(pictures_held(29.97), 46);
        assert_eq!(region_need(&sd()), 23 * MIB);
        // 1080i: 46 pictures of 3.1 MB; 720p at 59.94 Hz: 76 of 1.4 MB; 10 bits: twice
        let hd = InputKind::new(Codec::H264, 1920, 1080, 29.97);
        assert_eq!(region_need(&hd), 137 * MIB);
        assert_eq!(
            region_need(&InputKind::new(Codec::H264, 1280, 720, 59.94)),
            101 * MIB
        );
        assert_eq!(region_need(&InputKind { bits: 10, ..hd }), 273 * MIB);
        assert_ne!(kind_key(&sd()), kind_key(&hd));
        assert_ne!(kind_key(&sd()), UNKNOWN);
        assert_eq!(
            kind_key(&sd()),
            kind_key(&InputKind::new(Codec::H264, 704, 480, 59.94))
        );
    }

    /// The first start takes a decoder to need what was guessed (144 MiB) and gives each a
    /// region of 64 MiB: 53 of 64 inputs fit. Twenty seconds on the decoders are measured at
    /// 37 MiB, and the eleven that wait are let onto the card. The next start admits all 64
    /// with regions of their pictures' size, and 7,790 MiB stay free.
    #[test]
    fn the_plant_s_inputs_all_come_onto_the_card() {
        let floor = 512 * MIB;
        let mut d = Decoders::new(floor, 144 * MIB, &Saved::default());
        let mut p = Plant {
            ours: 4_450 * MIB,
            decoders: 0,
        };
        assert_eq!(d.region_kept(), 0);
        let (on, region) = d.start(p.not_ours(), p.free(), 64, 64 * MIB, 0);
        // (every decoder fits beside a region of 29 MiB, none more beside one of 64)
        assert_eq!(region, 29 * MIB);
        assert!(on.iter().all(|x| *x));
        // their regions are made, their workers start; no picture is decoded yet (what
        // the threads report then is no kind and no need: the plant's first build with
        // this reported what is assumed of an input that says nothing, 1080 lines at
        // 59.94 Hz, 226 MiB, and that was kept)
        p.ours += 64 * region;
        p.decoders = 64 * 37 * MIB;
        for i in 0..64 {
            d.report(i, UNKNOWN, true, 0, 0);
        }
        assert!(d.sample(HZ, p.not_ours(), p.free()).is_empty());
        assert!(d.take_saved().is_none());
        // their pictures are seen
        let key = kind_key(&sd());
        for i in 0..64 {
            d.report(i, key, true, region_need(&sd()), 0);
        }
        assert_eq!(d.promise(key), 144 * MIB);
        // settled: measured
        assert!(d.sample(SETTLE, p.not_ours(), p.free()).is_empty());
        assert_eq!(d.promise(key), 37 * MIB);
        assert_eq!(d.counts(), (64, 64));
        let saved = d.take_saved().unwrap();
        assert_eq!(
            saved,
            Saved {
                kinds: vec![(key, 37 * MIB, 0)],
                region: 23 * MIB
            }
        );
        assert_eq!(Saved::from_json(&saved.json()), saved);
        assert!(d.take_saved().is_none());

        // the next start
        let mut d = Decoders::new(floor, 144 * MIB, &saved);
        let mut p = Plant {
            ours: 4_450 * MIB,
            decoders: 0,
        };
        assert_eq!(d.region_kept(), 23 * MIB);
        let (on, region) = d.start(p.not_ours(), p.free(), 64, d.region_kept(), 0);
        assert_eq!(region, 23 * MIB);
        assert!(on.iter().all(|x| *x));
        p.ours += 64 * region;
        p.decoders = 64 * 37 * MIB;
        assert_eq!(p.free(), 7_790 * MIB);
    }

    /// A measurement above the estimate raises it and becomes the margin of every later
    /// promise; one below changes nothing. A card with no room lets nobody on, and lets
    /// them on when a decoder has left.
    #[test]
    fn the_margin_is_the_largest_surprise() {
        let key = kind_key(&sd());
        let saved = Saved {
            kinds: vec![(key, 37 * MIB, 0)],
            region: 24 * MIB,
        };
        let mut d = Decoders::new(512 * MIB, 144 * MIB, &saved);
        // 243 MiB beside the floor for five inputs: no room for five decoders of 37 MiB
        // beside any region, so the least region, and four fit
        let free = 755 * MIB;
        let (on, region) = d.start(0, free, 5, 24 * MIB, 0);
        assert_eq!(region, REGION_LEAST);
        assert_eq!(on, [true, true, true, true, false]);
        for (i, on) in on.iter().enumerate() {
            d.report(i, key, *on, 24 * MIB, 0);
        }
        // they take 45 MiB each: the estimate is 45, the margin 8
        let free = free - 4 * region - 4 * 45 * MIB;
        assert!(d.sample(SETTLE, 4 * 45 * MIB, free).is_empty());
        assert_eq!(d.promise(key), 53 * MIB);
        assert!(d.sample(2 * SETTLE, 4 * 40 * MIB, free).is_empty());
        assert_eq!(d.promise(key), 53 * MIB);
        // one leaves the card: not room enough; two: the one that waited is let on
        d.report(0, key, false, 24 * MIB, 0);
        assert!(
            d.sample(3 * SETTLE, 3 * 45 * MIB, free + 45 * MIB)
                .is_empty()
        );
        d.report(1, key, false, 24 * MIB, 0);
        let now = d.sample(4 * SETTLE, 2 * 45 * MIB, free + 90 * MIB);
        assert_eq!(now, [4]);
    }

    /// The driver has no room for an extent a session needs: decoders leave the card for
    /// it, the least important programs' first and no more than the need; while they are
    /// leaving nobody else is told to; while the extent is waited for nobody is let on;
    /// afterwards the ones that left come back as the card has room.
    #[test]
    fn decoders_leave_the_card_for_an_extent() {
        let key = kind_key(&sd());
        let saved = Saved {
            kinds: vec![(key, 40 * MIB, 0)],
            region: 24 * MIB,
        };
        let floor = 512 * MIB;
        let mut d = Decoders::new(floor, 144 * MIB, &saved);
        let free0 = floor + 8 * 64 * MIB + 100 * MIB;
        let (on, region) = d.start(0, free0, 8, 24 * MIB, 0);
        assert!(on.iter().all(|x| *x) && region == 24 * MIB);
        // importance: inputs 0..4 are 5, 4 and 5 are 1, 6 and 7 are 0
        let prio = |i: usize| [5, 5, 5, 5, 1, 1, 0, 0][i];
        let report = |d: &mut Decoders, off: &[usize]| {
            for i in 0..8 {
                d.report(i, key, !off.contains(&i), 24 * MIB, prio(i));
            }
        };
        report(&mut d, &[]);
        let free = free0 - 8 * 64 * MIB;
        assert!(d.sample(SETTLE, 8 * 40 * MIB, free).is_empty());
        // an extent of 256 MiB: 100 MiB are free beyond the floor, so 156 MiB must come
        // free: four decoders of 40 MiB, the two of importance 0 and the two of 1
        d.set_hold(256 * MIB);
        let out = d.evict(256 * MIB, free);
        assert_eq!(out, [7, 6, 5, 4]);
        // (asked again before they have left: nobody else)
        assert!(d.evict(256 * MIB, free).is_empty());
        report(&mut d, &[4, 5, 6, 7]);
        let free = free + 4 * 40 * MIB;
        assert!(d.evict(256 * MIB, free).is_empty());
        // held: none of them is let back on, though there is room for them
        assert!(d.sample(2 * SETTLE, 4 * 40 * MIB, free).is_empty());
        // the extent is taken: 4 MiB are free beyond the floor, nobody comes back
        d.set_hold(0);
        let free = free - 256 * MIB;
        assert!(d.sample(3 * SETTLE, 4 * 40 * MIB, free).is_empty());
        // and when the extent has gone back to the driver, they do
        let back = d.sample(4 * SETTLE, 4 * 40 * MIB, free + 256 * MIB);
        assert_eq!(back, [4, 5, 6, 7]);
        // a need that even every decoder cannot cover: all leave, the least important first
        report(&mut d, &[]);
        d.sample(6 * SETTLE, 8 * 40 * MIB, free);
        let out = d.evict(4096 * MIB, free);
        assert_eq!(out, [7, 6, 5, 4, 3, 2, 1, 0]);
    }

    /// The plant's second start of 2026-12-03, as it was: the state file held a region of
    /// 226 MiB (what is assumed of an input that says nothing, kept before any picture was
    /// decoded) and 49 of 64 inputs fitted, where the start before, with nothing kept, had
    /// 61. With that same file now: every decoder fits, beside regions cut to what is left.
    #[test]
    fn a_region_kept_too_large_costs_no_decoder() {
        let key = kind_key(&sd());
        let saved = Saved {
            kinds: vec![(key, 38_492_368, 3_145_903)],
            region: 236_978_176,
        };
        let mut d = Decoders::new(512 * MIB, 144 * MIB, &saved);
        let free = 14_000 * MIB;
        let (on, region) = d.start(300 * MIB, free, 64, d.region_kept().min(256 * MIB), 0);
        assert!(on.iter().all(|x| *x));
        assert!((64 * MIB..226 * MIB).contains(&region), "{region}");
        // and once their pictures are decoded, what is kept is their need
        for i in 0..64 {
            d.report(i, key, true, region_need(&sd()), 0);
        }
        assert_eq!(d.take_saved().unwrap().region, 23 * MIB);
    }

    /// Whatever a run kept (estimates too high or too low, a region of any size), the next
    /// start lets at least as many inputs onto the card as a start with nothing kept.
    #[test]
    fn what_is_kept_never_admits_fewer() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut rnd = |n: u64| {
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D) % n
        };
        for _ in 0..20_000 {
            let n = 1 + rnd(80) as usize;
            let free = rnd(16_000) * MIB;
            let saved = Saved {
                kinds: (0..rnd(3))
                    .map(|k| (3 + k as u32, rnd(600) * MIB, rnd(100) * MIB))
                    .collect(),
                region: rnd(400) * MIB,
            };
            let count = |saved: &Saved| {
                let mut d = Decoders::new(512 * MIB, 144 * MIB, saved);
                let want = match d.region_kept() {
                    0 => 64 * MIB,
                    r => r.min(256 * MIB),
                };
                let (on, region) = d.start(300 * MIB, free, n, want, 0);
                assert!(region <= want && (region >= REGION_LEAST || region == want));
                on.iter().filter(|v| **v).count()
            };
            let (kept, none) = (count(&saved), count(&Saved::default()));
            assert!(
                kept >= none,
                "{kept} < {none}: {n} inputs, {free} free, {saved:?}"
            );
        }
    }

    /// The ledger in `tb_pool::ledger` (checked by Verus) beside the code as it was in this
    /// file, through random sequences of calls: the same answers, the same state.
    #[test]
    fn the_ledger_does_what_admit_did() {
        let mut x = 0x0123_4567_89AB_CDEFu64;
        let mut rnd = |n: u64| {
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D) % n
        };
        let kinds = [UNKNOWN, 3, 5, 7, 9];
        for case in 0..4_000 {
            let saved = Saved {
                kinds: (0..rnd(4))
                    .map(|k| (3 + 2 * k as u32, rnd(300) * MIB / 2, rnd(60) * MIB))
                    .collect(),
                region: rnd(300) * MIB,
            };
            let floor = [512 * MIB, 0, 100 * MIB][rnd(3) as usize];
            let prior = [144 * MIB, 20 * MIB, 0][rnd(3) as usize];
            let mut a = Decoders::new(floor, prior, &saved);
            let mut b = reference::Decoders::new(floor, prior, &saved);
            let n = rnd(12) as usize;
            let (other, free, region) = (rnd(500) * MIB, rnd(3_000) * MIB, rnd(300) * MIB);
            assert_eq!(
                a.start(other, free, n, region, 0),
                b.start(other, free, n, region, 0),
                "case {case}"
            );
            let mut now = 0;
            for step in 0..80 {
                match rnd(8) {
                    0..=2 => {
                        let (i, kind) = (rnd(n as u64 + 2) as usize, kinds[rnd(5) as usize]);
                        let (on, need, prio) = (rnd(3) > 0, rnd(300) * MIB, rnd(4) as i32 - 1);
                        a.report(i, kind, on, need, prio);
                        b.report(i, kind, on, need, prio);
                    }
                    3..=5 => {
                        now += rnd(4) * SETTLE / 3;
                        let (used, free) = (rnd(2_000) * MIB / 4, rnd(3_000) * MIB / 2);
                        assert_eq!(
                            a.sample(now, used, free),
                            b.sample(now, used, free),
                            "case {case} step {step}"
                        );
                    }
                    6 => {
                        let hold = rnd(2) * 256 * MIB;
                        a.set_hold(hold);
                        b.set_hold(hold);
                    }
                    _ => {
                        let (want, free) = (rnd(600) * MIB, rnd(2_000) * MIB / 2);
                        assert_eq!(
                            a.evict(want, free),
                            b.evict(want, free),
                            "case {case} step {step}"
                        );
                    }
                }
                assert_eq!(a.dump(), b.dump(), "case {case} step {step}");
                assert_eq!(a.counts(), b.counts());
                for k in kinds {
                    assert_eq!(a.promise(k), b.promise(k));
                }
                if rnd(4) == 0 {
                    assert_eq!(a.take_saved(), b.take_saved(), "case {case} step {step}");
                }
            }
        }
    }

    // What follows fails: findings of the contracts written from SPEC alone
    // (`tb_pool::blind`), each as the sequence of calls that shows it. Ignored: the code is
    // as it was.

    /// A ledger of `n` inputs of one kind measured at 40 MiB, all let on at the start with
    /// regions of 24 MiB, their decoders on the card: the ledger, the kind's key, and the
    /// free memory once the regions are made (the decoders' memory is still to be taken).
    fn settled(n: usize, spare: u64) -> (Decoders, u32, u64) {
        let key = kind_key(&sd());
        let saved = Saved {
            kinds: vec![(key, 40 * MIB, 0)],
            region: 24 * MIB,
        };
        let floor = 512 * MIB;
        let mut d = Decoders::new(floor, 144 * MIB, &saved);
        let free0 = floor + n as u64 * 64 * MIB + spare;
        let (on, region) = d.start(0, free0, n, 24 * MIB, 0);
        assert!(on.iter().all(|x| *x) && region == 24 * MIB);
        for i in 0..n {
            d.report(i, key, true, 24 * MIB, 0);
        }
        (d, key, free0 - n as u64 * 24 * MIB)
    }

    /// FINDING (Verus: `evict` does not keep `tb_pool::ledger::tight`). An input that is
    /// told to leave while its promise stands keeps the promise; let on again before the
    /// promise is old, it is given a new one over it, and the budget counts the first for
    /// good: nobody holds it, so nobody settles it.
    #[test]
    #[ignore = "finding: a promise is lost when its holder leaves the card and comes back"]
    fn a_promise_is_not_lost_when_its_holder_leaves_and_comes_back() {
        let (mut d, key, free) = settled(2, 100 * MIB);
        // five seconds after the start a session needs an extent the driver has no room
        // for: both decoders leave (their promises of the start, 64 MiB each, still stand)
        let free = free - 80 * MIB;
        d.set_hold(256 * MIB);
        assert_eq!(d.evict(256 * MIB, free), [1, 0]);
        for i in 0..2 {
            d.report(i, key, false, 24 * MIB, 0);
        }
        // the card has room again a second later (the session closed): they come back
        d.set_hold(0);
        assert_eq!(d.sample(6 * HZ, 0, free + 1_000 * MIB), [0, 1]);
        for i in 0..2 {
            d.report(i, key, true, 24 * MIB, 0);
        }
        // long after, every promise is old and was settled
        assert!(d.sample(10 * SETTLE, 80 * MIB, free + 920 * MIB).is_empty());
        assert_eq!(d.promised(), 0, "nobody is starting: nothing is promised");
        // (what it does: with 300 MiB free beyond the floor and an extent of 256 MiB
        // wanted, nothing is short, and yet a decoder is told to leave)
        assert!(d.evict(256 * MIB, 512 * MIB + 300 * MIB).is_empty());
    }

    /// FINDING (Verus: `sample` does not keep `tb_pool::ledger::left`). An input told to
    /// leave is let on again before its thread has read the word (the threads read it once
    /// a second): it never leaves, so it never reports that it has, and stays marked as
    /// leaving for good. It can then not be told to leave again, and every later eviction
    /// counts its decoder as memory that is about to come free.
    #[test]
    #[ignore = "finding: an input let on again while leaving stays marked as leaving"]
    fn one_told_to_leave_and_let_on_again_can_leave_again() {
        let (mut d, key, free) = settled(2, 0);
        // the decoders have opened (40 MiB each); 226 MiB are free beyond the floor
        let free = free - 80 * MIB + 226 * MIB;
        assert_eq!(free, 512 * MIB + 226 * MIB);
        assert!(d.sample(SETTLE, 80 * MIB, free).is_empty());
        // an extent of 256 MiB: 30 MiB short, one decoder leaves
        d.set_hold(256 * MIB);
        assert_eq!(d.evict(256 * MIB, free), [1]);
        // another process gives memory back within the second; the extent is made; the
        // input is let on again, and its thread, which had not read the word, goes on
        d.set_hold(0);
        assert_eq!(d.sample(SETTLE + HZ, 80 * MIB, free + 100 * MIB), [1]);
        d.report(1, key, true, 24 * MIB, 0);
        d.report(0, key, true, 24 * MIB, 5);
        assert!(d.sample(3 * SETTLE, 80 * MIB, free).is_empty());
        // the same shortage again: the less important input 1 is on the card and must go
        d.set_hold(256 * MIB);
        assert_eq!(d.evict(256 * MIB, free), [1]);
    }

    /// FINDING (reading `sample` against `blind::settled_means_taken`). A promise ends by
    /// its age alone. An input let on after the start is moved onto the card by the
    /// placement governor, which takes a minute or more (SPEC §10.7); its promise is
    /// settled after 20 s with no byte taken, and the same free memory is granted to the
    /// next input that waits, and so on every 20 s until every input is let on, whatever
    /// the card holds.
    #[test]
    #[ignore = "finding: a promise ends before its decoder has started; the bytes are granted again"]
    fn free_memory_is_granted_once_while_a_decoder_let_on_has_not_started() {
        let key = kind_key(&sd());
        let saved = Saved {
            kinds: vec![(key, 40 * MIB, 0)],
            region: 24 * MIB,
        };
        let floor = 512 * MIB;
        let mut d = Decoders::new(floor, 144 * MIB, &saved);
        // room for two decoders and their regions (the least, 16 MiB) at the start
        let free0 = floor + 138 * MIB;
        let (on, region) = d.start(0, free0, 4, 24 * MIB, 0);
        assert_eq!((on, region), (vec![true, true, false, false], 16 * MIB));
        let report = |d: &mut Decoders| {
            for i in 0..4 {
                d.report(i, key, i < 2, 24 * MIB, 0);
            }
        };
        report(&mut d);
        let free = free0 - 2 * region - 80 * MIB;
        assert!(d.sample(SETTLE, 80 * MIB, free).is_empty());
        // another process ends: 46 MiB are free beyond the floor, room for one decoder
        let free = free + 20 * MIB;
        assert_eq!(d.sample(SETTLE + HZ, 80 * MIB, free), [2]);
        // input 2 is still decoded in software (the governor's hold): nothing was taken.
        // Twenty seconds on the card is as it was, and the 46 MiB are input 2's
        report(&mut d);
        assert!(d.sample(2 * SETTLE + HZ, 80 * MIB, free).is_empty());
    }

    /// FINDING (`blind`, VAGUE 11, and reading the callers). The decoders are measured
    /// whenever no promise stands, by the threads' reports of the last second against the
    /// memory read now. A decoder that opens between the two (an input the governor moves
    /// up: its promise ended long before) is in the memory and not among those it is
    /// divided by; the estimate takes the most ever measured and the margin the largest
    /// surprise, neither ever falls, and both go to the state file.
    #[test]
    #[ignore = "finding: a decoder that opens between its report and the memory read raises the estimate for good"]
    fn a_decoder_that_opens_is_not_measured_as_the_others() {
        let (mut d, key, free) = settled(3, 0);
        // input 2 was let on at the start and is decoded in software (the governor's)
        d.report(2, key, false, 24 * MIB, 0);
        let free = free - 80 * MIB;
        assert!(d.sample(SETTLE, 80 * MIB, free).is_empty());
        assert_eq!(d.promise(key), 40 * MIB);
        // the governor moves it up: its decoder opens, 40 MiB as the others'; its thread
        // reports once a second and has not yet
        assert!(d.sample(SETTLE + HZ, 120 * MIB, free - 40 * MIB).is_empty());
        d.report(2, key, true, 24 * MIB, 0);
        assert!(
            d.sample(SETTLE + 2 * HZ, 120 * MIB, free - 40 * MIB)
                .is_empty()
        );
        assert_eq!(d.promise(key), 40 * MIB, "three decoders of 40 MiB");
    }

    /// FINDING (reading `sample` against `blind::measurement`: what the kinds are measured
    /// at sums to what was measured). The sum of the estimates is taken before any kind is
    /// measured, each kind's own estimate after the kinds before it were: a kind never
    /// measured is "as the largest that was", which the kind measured just before it has
    /// changed. On a first start with one input whose pictures are not seen yet beside the
    /// others, the others' kind is measured at a quarter of what its decoders take.
    #[test]
    #[ignore = "finding: a kind first measured beside another is not given its share"]
    fn a_kind_first_measured_beside_another_gets_its_share() {
        let key = kind_key(&sd());
        let mut d = Decoders::new(512 * MIB, 144 * MIB, &Saved::default());
        let (on, _) = d.start(0, 4_000 * MIB, 3, 64 * MIB, 0);
        assert!(on.iter().all(|x| *x));
        // three decoders of 40 MiB on the card; the pictures of the first are not seen yet
        d.report(0, UNKNOWN, true, 0, 0);
        d.report(1, key, true, 24 * MIB, 0);
        d.report(2, key, true, 24 * MIB, 0);
        assert!(d.sample(SETTLE, 120 * MIB, 3_000 * MIB).is_empty());
        assert_eq!(d.promise(UNKNOWN), 40 * MIB);
        assert_eq!(d.promise(key), 40 * MIB, "120 MiB among three decoders");
    }

    /// FINDING (the words of SPEC §13.4 themselves; `blind`, VAGUE 2 and 6). "What must
    /// come free is the extent, the floor and what is promised, less what is free": while
    /// promises stand (20 s from the start, the regions' bytes in them) the free memory
    /// read has already lost what the decoders and the regions took, so they are counted
    /// twice, and an extent that is 56 MiB short takes every decoder off the card.
    #[test]
    #[ignore = "finding: an eviction while promises stand counts taken memory twice and takes every decoder"]
    fn an_eviction_while_decoders_start_takes_what_is_short() {
        let (mut d, _, free) = settled(8, 200 * MIB);
        // five seconds after the start: the regions are made, the decoders have opened
        // (40 MiB each); 200 MiB are free beyond the floor, an extent needs 256
        let free = free - 8 * 40 * MIB;
        assert_eq!(free, 512 * MIB + 200 * MIB);
        d.set_hold(256 * MIB);
        let out = d.evict(256 * MIB, free);
        assert!(out.len() <= 2, "56 MiB short; {} decoders leave", out.len());
    }

    /// FINDING (Verus: the sum of what the leaving give has no bound; an unmet
    /// precondition). The estimates come from the state file as any 64-bit number
    /// (`Saved::from_json`). With four leaving decoders of a kind kept at 2^62 bytes the
    /// sum wraps to nothing (the debug build of the code as it was panicked there), and
    /// two more leave for a need the four cover twice over.
    #[test]
    #[ignore = "finding: what the leaving give is summed without a bound on what the state file holds"]
    fn what_the_leaving_give_does_not_wrap() {
        let key = kind_key(&sd());
        let saved = Saved {
            kinds: vec![(key, 1 << 62, 0)],
            region: 0,
        };
        let mut d = Decoders::new(0, 1, &saved);
        let (on, _) = d.start(0, 1 << 40, 6, 0, 0);
        assert!(on.iter().all(|x| *x));
        for i in 0..6 {
            d.report(i, key, true, 0, i as i32);
        }
        d.sample(SETTLE, 0, 1 << 40);
        // two leave, then two more for a larger need
        assert_eq!(d.evict(1 << 63, 0), [0, 1]);
        assert_eq!(d.evict(u64::MAX, 0), [2, 3]);
        // asked for less before they have left: the four cover it
        assert!(d.evict(1 << 63, 0).is_empty());
    }
}
