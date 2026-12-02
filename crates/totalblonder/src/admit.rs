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

use tb_pool::budget::{Budget, Estimate};
use tb_timeline::admission::InputKind;

use crate::time::HZ;

/// How long a decoder that was let onto the card has to take its memory before the card is
/// measured again, 27 MHz ticks: workers start a few at a time, and each opens its decoder
/// at its input's first key frame.
pub const SETTLE: u64 = 20 * HZ;

/// The kind of an input whose pictures have not been seen.
pub const UNKNOWN: u32 = 0;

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
}

/// The ledger of the decoders on one card.
#[derive(Debug)]
pub struct Decoders {
    budget: Budget,
    prior: u64,
    est: Vec<(u32, Estimate)>,
    inputs: Vec<Input>,
    /// Bytes in use on the card that are neither the server's nor the decoders'.
    other: u64,
    region: u64,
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
            budget: Budget::new(floor),
            prior,
            est,
            inputs: Vec::new(),
            other: 0,
            region: saved.region,
            dirty: false,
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

    /// The picture region to give each input at start: the largest any input needed in the
    /// last run, else `fallback`; at most `most`.
    pub fn region_at_start(&self, fallback: u64, most: u64) -> u64 {
        match self.region {
            0 => fallback.min(most),
            n => n.min(most),
        }
    }

    /// At start, before any decoder runs: `in_use_not_ours` bytes of the card are in use
    /// that the server does not hold (other processes'), `free` are free. Which of `n`
    /// inputs get a decoder on the card, each with a picture region of `region` bytes
    /// (which the server allocates right after): the first as many as the budget grants.
    pub fn start(
        &mut self,
        in_use_not_ours: u64,
        free: u64,
        n: usize,
        region: u64,
        now: u64,
    ) -> Vec<bool> {
        self.other = in_use_not_ours;
        self.inputs = vec![Input::default(); n];
        let want = self.promise(UNKNOWN).saturating_add(region);
        self.inputs
            .iter_mut()
            .map(|i| {
                if self.budget.grant(free, want, true) {
                    (i.allowed, i.promised, i.since) = (true, want, now);
                }
                i.allowed
            })
            .collect()
    }

    /// What decoder thread `index` reports: its input's kind (once its pictures are seen),
    /// whether its decoder runs on the card now, and the picture region it needs.
    pub fn report(&mut self, index: usize, kind: u32, on_card: bool, need: u64) {
        if let Some(i) = self.inputs.get_mut(index) {
            (i.kind, i.on_card, i.need) = (kind, on_card, need);
        }
        if need > self.region {
            self.region = need;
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
            if !self.budget.grant(free, want, true) {
                break;
            }
            let i = &mut self.inputs[k];
            (i.allowed, i.promised, i.since) = (true, want, now);
            let_on.push(k);
        }
        let_on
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
            region: self.region,
        })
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
        let region = d.region_at_start(64 * MIB, 256 * MIB);
        assert_eq!(region, 64 * MIB);
        let on = d.start(p.not_ours(), p.free(), 64, region, 0);
        let n = on.iter().filter(|x| **x).count();
        assert_eq!(n, 53);
        assert!(on[..53].iter().all(|x| *x) && on[53..].iter().all(|x| !*x));
        // their regions are made, their workers start, their pictures are seen
        p.ours += 53 * region;
        p.decoders = 53 * 37 * MIB;
        let key = kind_key(&sd());
        for (i, on) in on.iter().enumerate() {
            d.report(i, key, *on, region_need(&sd()));
        }
        // while they start nothing is measured, and nobody else is promised their memory
        assert!(d.sample(HZ, p.not_ours(), p.free()).is_empty());
        assert_eq!(d.promise(key), 144 * MIB);
        // settled: measured, and the rest let on (their pictures through host memory)
        let more = d.sample(SETTLE, p.not_ours(), p.free());
        assert_eq!(d.promise(key), 37 * MIB);
        assert_eq!(more, (53..64).collect::<Vec<_>>());
        assert_eq!(d.counts(), (64, 64));
        for i in more {
            d.report(i, key, true, region_need(&sd()));
        }
        p.decoders = 64 * 37 * MIB;
        assert!(d.sample(3 * SETTLE, p.not_ours(), p.free()).is_empty());
        assert_eq!(d.promise(key), 37 * MIB);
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
        let region = d.region_at_start(64 * MIB, 256 * MIB);
        assert_eq!(region, 23 * MIB);
        let on = d.start(p.not_ours(), p.free(), 64, region, 0);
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
        // room for three decoders and their regions beside the floor, not four
        let free = 512 * MIB + 3 * 61 * MIB + 60 * MIB;
        let on = d.start(0, free, 5, 24 * MIB, 0);
        assert_eq!(on, [true, true, true, false, false]);
        for (i, on) in on.iter().enumerate() {
            d.report(i, key, *on, 24 * MIB);
        }
        // they take 45 MiB each: the estimate is 45, the margin 8
        let (ours, decoders) = (3 * 24 * MIB, 3 * 45 * MIB);
        let free = free - ours - decoders;
        assert!(d.sample(SETTLE, decoders, free).is_empty());
        assert_eq!(d.promise(key), 53 * MIB);
        assert!(d.sample(2 * SETTLE, 3 * 40 * MIB, free).is_empty());
        assert_eq!(d.promise(key), 53 * MIB);
        // one leaves the card: its memory is free, and one that waited is let on
        d.report(0, key, false, 24 * MIB);
        let now = d.sample(3 * SETTLE, 2 * 45 * MIB, free + 45 * MIB);
        assert_eq!(now, [3]);
        // (what it was promised counts until it has settled)
        assert!(
            d.sample(3 * SETTLE + HZ, 2 * 45 * MIB, free + 45 * MIB)
                .is_empty()
        );
    }
}
