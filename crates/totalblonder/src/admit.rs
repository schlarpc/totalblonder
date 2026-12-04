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
//! - **The measurement** is `in use − ours − other`, divided among the kinds of the inputs
//!   that decode on the card in proportion to their estimates: with one kind on the card,
//!   as on the plant, it is that kind's mean, the workers' contexts included. The memory is
//!   read now and the reports are up to a second old, so it is taken only when no input
//!   has come onto the card, left it or changed its kind there for [`SETTLE`], and is the
//!   least read of that time (`tb_pool::ledger`): a decoder that opens or closes between
//!   its report and the read does not raise it.
//! - **The estimate** of a kind (`tb_pool::budget::Estimate`) is the first measurement of
//!   this run, then the most measured in it; its margin is the most a measurement exceeded
//!   the estimate made before it. Before the first measurement it is the prior: what the
//!   last run kept in the state file, estimate and margin, so a start admits by what the
//!   last run measured; or the constant. **What is kept is this run's**: the first
//!   measurement takes the place of what was kept, lower or higher, so an estimate that
//!   one run measured too high (another process took memory meanwhile) is gone after the
//!   next run's first measurement. Within a run it does not fall.
//! - **Admission** is `tb_pool::budget::Budget::grant`: an input's decoder is let onto the
//!   card when the free memory read holds its estimate and margin (and, at start, its
//!   picture region), everything promised to decoders that have yet to take their memory,
//!   and the floor.
//! - **A promise** is those bytes, held for the input from the moment it is let on. It ends
//!   on evidence that the decoder has taken them: the input's thread reports its decoder on
//!   the card (it has decoded a picture there) and has for [`TAKEN`]; or the input gives it
//!   up (it is told to leave the card). Not by its age: an input let on after the start is
//!   moved onto the card by the placement governor, a minute or more later (SPEC §10.7).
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
pub use tb_pool::ledger::Ticks;
use tb_timeline::admission::InputKind;

use crate::time::HZ;

/// How long no input has come onto the card, left it or changed its kind there when the
/// decoders are measured, 27 MHz ticks: longer than a decoder takes from the worker's
/// opening it (its memory is in use) to its first picture (its thread says so), which is
/// up to a GOP of its input. The measurement is the least read of that time.
pub const SETTLE: u64 = 20 * HZ;

/// How long a decoder has been reported on the card when the free memory read is taken to
/// have its memory, 27 MHz ticks: the report says it has decoded a picture there, so the
/// driver gave it its memory before; the memory thread reads the free memory once a second
/// and the hub looks once a second, so the read is from after the report by the second
/// look.
pub const TAKEN: u64 = 2 * HZ;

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
    /// The most an estimate, a margin or a region read from the state file may be, bytes:
    /// 64 GiB, more than a card has. A larger number is not a measurement.
    pub const MOST: u64 = 64 << 30;

    /// The most kinds read from the state file.
    pub const KINDS: usize = 256;

    /// As a member of the state file.
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "kinds": self.kinds.iter().map(|(k, b, s)| serde_json::json!([k, b, s])).collect::<Vec<_>>(),
            "region": self.region,
        })
    }

    /// From the state file's member (anything else: nothing saved). The file is what a
    /// run wrote, or what somebody edited: a kind is taken only if it is a kind
    /// ([`kind_key`] is never [`UNKNOWN`]), is there once, and its estimate and margin are
    /// at most [`Saved::MOST`]; at most [`Saved::KINDS`] of them; a region above
    /// [`Saved::MOST`] is none. What is not taken is as if not kept: the prior.
    pub fn from_json(v: &serde_json::Value) -> Saved {
        let mut kinds: Vec<(u32, u64, u64)> = Vec::new();
        for e in v["kinds"].as_array().map_or(&[][..], |a| a) {
            let entry = (|| {
                Some((
                    u32::try_from(e[0].as_u64()?).ok()?,
                    e[1].as_u64()?,
                    e[2].as_u64()?,
                ))
            })();
            let Some((k, bytes, surprise)) = entry else {
                continue;
            };
            let known = kinds.iter().any(|x| x.0 == k);
            if k != UNKNOWN && !known && bytes <= Self::MOST && surprise <= Self::MOST {
                kinds.push((k, bytes, surprise));
            }
            if kinds.len() == Self::KINDS {
                break;
            }
        }
        Saved {
            kinds,
            region: v["region"]
                .as_u64()
                .filter(|r| *r <= Self::MOST)
                .unwrap_or(0),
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
                    // (a prior: this run's first measurement of the kind takes its place)
                    Estimate {
                        bytes,
                        surprise,
                        seen: 0,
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

    /// At start, before any decoder runs, at the time `now`: `in_use_not_ours` bytes of the
    /// card are in use that the server does not hold (other processes'), `free` are free;
    /// `region` is bytes too. Which of `n`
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
    ///
    /// An input is let on when the free memory holds its decoder's promise and its region
    /// beside those of the inputs before it and the floor. **The region is not a
    /// promise**: the caller makes the regions right after this, before the free memory
    /// is read again, so what the input holds in the ledger is its decoder's part.
    pub fn start(
        &mut self,
        in_use_not_ours: u64,
        free: u64,
        n: usize,
        region: u64,
        now: Ticks,
    ) -> (Vec<bool>, u64) {
        self.ledger.start(in_use_not_ours, free, n, region, now)
    }

    /// What decoder thread `index` reports: its input's kind (once its pictures are seen),
    /// whether its decoder runs on the card now (the last picture it decoded was decoded
    /// there: the evidence a promise ends on), and the picture region it needs.
    pub fn report(&mut self, index: usize, kind: u32, on_card: bool, need: u64, prio: i32) {
        self.ledger.report(index, kind, on_card, need, prio);
        // (this run's inputs, as they are now: a need an input no longer has is forgotten)
        let most = self.ledger.inputs.iter().map(|i| i.need).max().unwrap_or(0);
        if most != self.region && most > 0 {
            self.region = most;
            self.dirty = true;
        }
    }

    /// Once a second, at the time `now`: `in_use_not_ours` and `free`, bytes, as just read. Settles the promises whose
    /// holders' decoders have been on the card for [`TAKEN`], measures the decoders when
    /// the reports have not changed for [`SETTLE`], and lets the inputs that wait onto the
    /// card as far as the budget grants: their indices.
    pub fn sample(&mut self, now: Ticks, in_use_not_ours: u64, free: u64) -> Vec<usize> {
        let (let_on, changed) =
            self.ledger
                .sample(now, in_use_not_ours, free, Ticks(TAKEN), Ticks(SETTLE));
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
    /// of CPU time. What must come free is `want` and the floor, and what is still to be
    /// taken out of the free memory read (the promises of inputs whose decoders are not on
    /// the card yet), less what is free and what the decoders already told to leave will
    /// give. The inputs of the least important programs leave first (among equals, the one
    /// let on last): one whose decoder is on the card gives its kind's estimate, when it
    /// has left; one that was let on and is not on the card yet gives the promise it
    /// holds, at once. The selection is carried out only if it keeps the rule proven in
    /// `tb_pool::select`: nobody leaves while less important ones together could have
    /// covered the need. Inputs are degraded by this, never refused; they are let on
    /// again when the card has room (and nothing is held).
    pub fn evict(&mut self, want: u64, free: u64) -> Vec<usize> {
        self.ledger.evict(want, free)
    }

    /// Inputs let onto the card, and inputs in all.
    pub fn counts(&self) -> (usize, usize) {
        self.ledger.counts()
    }

    /// A reload added an input (SPEC §13.4, "Picture regions on air", 7): listed after the
    /// others, not let onto the card until a sample grants it. Its index.
    pub fn join(&mut self) -> usize {
        self.ledger.join()
    }

    /// Inputs listed.
    pub fn inputs(&self) -> usize {
        self.ledger.inputs.len()
    }

    /// What the card's account counts as promised to decoders that have yet to take their
    /// memory, bytes: what an extent the server takes is granted beside
    /// (`memory::Memory::set_promised`).
    pub fn promised(&self) -> u64 {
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

/// For how long an input's need must have been at most half of its region before it asks
/// for a smaller one (SPEC §13.4, "Picture regions on air", 5): 60 s, 27 MHz ticks.
pub const REGION_LESS: u64 = tb_pool::regions::REGION_LESS;

/// What the hub does for a region the table decided on ([`Air::second`], [`Air::made`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionAct {
    /// Region `id` of `len` bytes was granted to an input: the memory thread makes it.
    Make {
        /// The region's name.
        id: u32,
        /// Its bytes.
        len: u64,
    },
    /// Input `holder` holds no region any more (it is gone, or not let onto the card):
    /// its decoder is told so.
    Unhand {
        /// The input.
        holder: usize,
    },
}

/// The picture regions on air (SPEC §13.4, "Picture regions on air"): the table
/// (`tb_pool::regions::Regions`, checked by Verus against the contract written from SPEC:
/// who holds which region, promised, held or leaving, and what they sum to) and what the
/// table is not told by itself: since when each input has needed at most half of its
/// region, and which leaving regions are already on their way back to the driver. No
/// arithmetic on bytes is done here.
#[derive(Debug)]
pub struct Air {
    table: tb_pool::regions::Regions,
    /// `[tuning.decode] decode_pool_mib`, bytes.
    most: u64,
    /// By input: since when its need has been at most half of its region, without a break.
    less_since: Vec<Option<u64>>,
    /// Leaving regions handed to the memory thread to free (or freed by the device).
    going: Vec<u32>,
}

impl Air {
    /// No region; none larger than `most` bytes is asked for.
    pub fn new(most: u64) -> Air {
        Air {
            table: tb_pool::regions::Regions::new(),
            most,
            less_since: Vec::new(),
            going: Vec::new(),
        }
    }

    /// A region of `len` bytes the server made for input `holder` before the first tick
    /// (rule 7): its name. `None`: the table does not take it (the caller frees it).
    pub fn adopt(&mut self, holder: usize, len: u64) -> Option<u32> {
        use tb_pool::regions::{Bytes, Holder};
        self.table.adopt(Holder(holder), Bytes(len)).map(|id| id.0)
    }

    /// Once a second, after the decoders' sample (rules 1, 2 and 5), with `free` as just
    /// read and `waited` what a session's extent waits for: the region of every input that
    /// is not let onto the card (or whose place is `vacant`) is leaving; then the inputs
    /// ask in their order, and what the table grants is to be made.
    pub fn second(
        &mut self,
        l: &Decoders,
        vacant: impl Fn(usize) -> bool,
        waited: u64,
        free: u64,
        now: Ticks,
    ) -> Vec<RegionAct> {
        use tb_pool::regions::{Bytes, Holder, ask};
        let mut acts = Vec::new();
        let n = l.ledger.inputs.len();
        self.less_since.resize(n, None);
        for h in 0..n {
            let x = &l.ledger.inputs[h];
            let allowed = x.allowed && !x.leaving && !vacant(h);
            if !allowed && self.table.leave(Holder(h)).is_some() {
                acts.push(RegionAct::Unhand { holder: h });
            }
            let has = self.table.of(Holder(h)).map_or(0, |r| r.len.0);
            // (at most half of what it holds, since when: a break starts the time anew)
            let less = has > 0 && x.need > 0 && x.need <= has / 2;
            self.less_since[h] = match (less, self.less_since[h]) {
                (false, _) => None,
                (true, None) => Some(now.0),
                (true, since) => since,
            };
            let less_for = self.less_since[h].map_or(0, |t| now.0.saturating_sub(t));
            if self.table.asking(Holder(h)) {
                continue;
            }
            let want = ask(
                allowed,
                Bytes(x.need),
                Bytes(self.most),
                Bytes(has),
                Ticks(less_for),
            );
            if want.0 == 0 {
                continue;
            }
            if let Some(id) = self.table.grant(
                &l.ledger.budget,
                Bytes(waited),
                Bytes(free),
                Holder(h),
                want,
            ) {
                acts.push(RegionAct::Make {
                    id: id.0,
                    len: want.0,
                });
            }
        }
        acts
    }

    /// The memory thread's answer for the promised region `id`, with a read of the free
    /// memory taken after it in (rule 3): made (`true`), its promise ends and it is held:
    /// its holder, its bytes, and the region that is leaving by this; or refused, and its
    /// promise ends with nothing held. `None`: refused, or the table knows no such promise.
    pub fn made(&mut self, id: u32, made: bool) -> Option<(usize, u64, Option<u32>)> {
        use tb_pool::regions::{RegionId, State};
        if !made {
            self.table.refuse(RegionId(id));
            return None;
        }
        let row = self
            .table
            .rows()
            .iter()
            .find(|r| r.id.0 == id && r.state == State::Promised)
            .copied()?;
        let (ok, left) = self.table.settle(RegionId(id));
        ok.then_some((row.holder.0, row.len.0, left.map(|l| l.0)))
    }

    /// The region input `holder` holds, if it is `id`: it is leaving (a region that was
    /// made and cannot be used: the device did not take it).
    pub fn drop_held(&mut self, holder: usize, id: u32) {
        use tb_pool::regions::Holder;
        if self.table.of(Holder(holder)).is_some_and(|r| r.id.0 == id) {
            self.table.leave(Holder(holder));
        }
    }

    /// The leaving regions that are not on their way back yet: the hub gives each back when
    /// no picture in it is held ([`Air::sent`]).
    pub fn leaving(&self) -> Vec<u32> {
        use tb_pool::regions::State;
        self.table
            .rows()
            .iter()
            .filter(|r| r.state == State::Leaving && !self.going.contains(&r.id.0))
            .map(|r| r.id.0)
            .collect()
    }

    /// The leaving region `id` is on its way back to the driver.
    pub fn sent(&mut self, id: u32) {
        if !self.going.contains(&id) {
            self.going.push(id);
        }
    }

    /// The leaving region `id` is freed, and a read of the free memory taken after that is
    /// in (rule 5): it is no longer the server's.
    pub fn gone(&mut self, id: u32) -> bool {
        self.going.retain(|g| *g != id);
        self.table.give_back(tb_pool::regions::RegionId(id))
    }

    /// The regions' part of the account's promises, bytes: a decoder and an extent are
    /// granted beside it.
    pub fn promised(&self) -> u64 {
        self.table.promised().0
    }

    /// Everything promised on the card's account, to decoders and to regions (SPEC §13.4,
    /// "Picture regions on air", 2 and 3): what an extent the server takes is granted
    /// beside (`memory::Memory::set_promised`). The sum is the table's
    /// (`tb_pool::regions::Regions::account_promised`, checked by Verus).
    pub fn account_promised(&self, l: &Decoders) -> u64 {
        self.table.account_promised(&l.ledger.budget).0
    }

    /// Holds the decoders back by what a session's extent waits for (`waited`) and by what
    /// is promised to regions that are being made: no decoder is let on with those bytes
    /// (the card's one account). The sum is the table's (`Regions::held_back`, checked by
    /// Verus).
    pub fn hold_decoders(&self, l: &mut Decoders, waited: u64) {
        let hold = self.table.held_back(tb_pool::regions::Bytes(waited)).0;
        l.set_hold(hold);
    }

    /// What the server counts as its regions, bytes: the held and the leaving ones.
    pub fn held(&self) -> u64 {
        self.table.held().0
    }

    /// Regions promised, held and leaving.
    pub fn counts(&self) -> (usize, usize, usize) {
        use tb_pool::regions::State;
        let n = |s: State| self.table.rows().iter().filter(|r| r.state == s).count();
        (n(State::Promised), n(State::Held), n(State::Leaving))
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

    /// The first start takes a decoder to need what was guessed (144 MiB): all 64 fit
    /// beside regions cut to 29 MiB. Once all have been on the card for twenty seconds the
    /// decoders are measured at 37 MiB. The next start admits all 64 with regions of their
    /// pictures' size, and 7,790 MiB stay free.
    #[test]
    fn the_plant_s_inputs_all_come_onto_the_card() {
        let floor = 512 * MIB;
        let mut d = Decoders::new(floor, 144 * MIB, &Saved::default());
        let mut p = Plant {
            ours: 4_450 * MIB,
            decoders: 0,
        };
        assert_eq!(d.region_kept(), 0);
        let (on, region) = d.start(p.not_ours(), p.free(), 64, 64 * MIB, Ticks(0));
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
        assert!(d.sample(Ticks(HZ), p.not_ours(), p.free()).is_empty());
        assert!(d.take_saved().is_none());
        // their pictures are seen
        let key = kind_key(&sd());
        for i in 0..64 {
            d.report(i, key, true, region_need(&sd()), 0);
        }
        assert_eq!(d.promise(key), 144 * MIB);
        // twenty seconds after the last of them came onto the card: measured
        assert!(d.sample(Ticks(SETTLE), p.not_ours(), p.free()).is_empty());
        assert_eq!(d.promise(key), 144 * MIB);
        assert!(
            d.sample(Ticks(HZ + SETTLE), p.not_ours(), p.free())
                .is_empty()
        );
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
        let (on, region) = d.start(p.not_ours(), p.free(), 64, d.region_kept(), Ticks(0));
        assert_eq!(region, 23 * MIB);
        assert!(on.iter().all(|x| *x));
        p.ours += 64 * region;
        p.decoders = 64 * 37 * MIB;
        assert_eq!(p.free(), 7_790 * MIB);
    }

    /// A measurement above the estimate raises it and becomes the margin of every later
    /// promise; one below, after the first of the run, changes nothing. A card with no room lets nobody on, and lets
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
        let (on, region) = d.start(0, free, 5, 24 * MIB, Ticks(0));
        assert_eq!(region, REGION_LEAST);
        assert_eq!(on, [true, true, true, true, false]);
        for (i, on) in on.iter().enumerate() {
            d.report(i, key, *on, 24 * MIB, 0);
        }
        // they take 45 MiB each: the estimate is 45, the margin 8
        let free = free - 4 * region - 4 * 45 * MIB;
        assert!(d.sample(Ticks(HZ), 4 * 45 * MIB, free).is_empty());
        assert!(d.sample(Ticks(HZ + SETTLE), 4 * 45 * MIB, free).is_empty());
        assert_eq!(d.promise(key), 53 * MIB);
        assert!(d.sample(Ticks(2 * SETTLE), 4 * 40 * MIB, free).is_empty());
        assert_eq!(d.promise(key), 53 * MIB);
        // one leaves the card: not room enough; two: the one that waited is let on
        d.report(0, key, false, 24 * MIB, 0);
        assert!(
            d.sample(Ticks(3 * SETTLE), 3 * 45 * MIB, free + 45 * MIB)
                .is_empty()
        );
        d.report(1, key, false, 24 * MIB, 0);
        let now = d.sample(Ticks(4 * SETTLE), 2 * 45 * MIB, free + 90 * MIB);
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
        let (on, region) = d.start(0, free0, 8, 24 * MIB, Ticks(0));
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
        assert!(d.sample(Ticks(SETTLE), 8 * 40 * MIB, free).is_empty());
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
        assert!(d.sample(Ticks(2 * SETTLE), 4 * 40 * MIB, free).is_empty());
        // the extent is taken: 4 MiB are free beyond the floor, nobody comes back
        d.set_hold(0);
        let free = free - 256 * MIB;
        assert!(d.sample(Ticks(3 * SETTLE), 4 * 40 * MIB, free).is_empty());
        // and when the extent has gone back to the driver, they do
        let back = d.sample(Ticks(4 * SETTLE), 4 * 40 * MIB, free + 256 * MIB);
        assert_eq!(back, [4, 5, 6, 7]);
        // a need that even every decoder cannot cover: all leave, the least important first
        report(&mut d, &[]);
        d.sample(Ticks(6 * SETTLE), 8 * 40 * MIB, free);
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
        let (on, region) = d.start(
            300 * MIB,
            free,
            64,
            d.region_kept().min(256 * MIB),
            Ticks(0),
        );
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
                let (on, region) = d.start(300 * MIB, free, n, want, Ticks(0));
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

    /// What the ledger holds, checked as the contracts state it (`tb_pool::ledger::tight`:
    /// the budget counts what the inputs hold and nothing else, and only an input that is
    /// let on holds a promise; `left`: one told to leave is not let on).
    fn check(d: &Decoders, what: &str) {
        let l = &d.ledger;
        let held: u128 = l.inputs.iter().map(|i| u128::from(i.promised)).sum();
        assert_eq!(held, u128::from(l.budget.promised), "{what}: {l:?}");
        for i in &l.inputs {
            assert!(i.promised == 0 || i.allowed, "{what}: {i:?}");
            assert!(!(i.leaving && i.allowed), "{what}: {i:?}");
        }
    }

    /// The preconditions of the ledger's steps (`tb_pool::ledger`, checked by Verus) are
    /// its own invariants: through random sequences of calls, as the hub makes them, they
    /// hold before every step, and each answer is what the contracts say of it. (Until the
    /// findings below were fixed this test compared the ledger with the code as it was in
    /// this file, answer by answer; that code had the faults.)
    #[test]
    fn the_ledger_keeps_its_invariants() {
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
            let mut d = Decoders::new(floor, prior, &saved);
            let n = rnd(12) as usize;
            let (other, free, region) = (rnd(500) * MIB, rnd(3_000) * MIB, rnd(300) * MIB);
            let (on, region) = d.start(other, free, n, region, Ticks(0));
            assert_eq!(on.len(), n);
            check(&d, "start");
            // one account: the promises, the regions and the floor
            let regions = on.iter().filter(|x| **x).count() as u128 * u128::from(region);
            let all = u128::from(d.promised()) + regions + u128::from(floor);
            assert!(regions == 0 || u128::from(free) >= all, "case {case}");
            let (mut now, mut hold) = (0, 0);
            for step in 0..80 {
                let what = format!("case {case} step {step}");
                let before = d.ledger.inputs.clone();
                match rnd(8) {
                    0..=2 => {
                        let (i, kind) = (rnd(n as u64 + 2) as usize, kinds[rnd(5) as usize]);
                        let (on, need, prio) = (rnd(3) > 0, rnd(300) * MIB, rnd(4) as i32 - 1);
                        d.report(i, kind, on, need, prio);
                    }
                    3..=5 => {
                        now += rnd(4) * SETTLE / 3;
                        let (used, free) = (rnd(2_000) * MIB / 4, rnd(3_000) * MIB / 2);
                        let let_on = d.sample(Ticks(now), used, free);
                        let l = &d.ledger;
                        for &i in &let_on {
                            assert!(!before[i].allowed && l.inputs[i].allowed, "{what}");
                            assert!(l.inputs[i].since == now, "{what}");
                        }
                        // a promise ends on evidence: its holder's decoder is on the card
                        for (was, is) in before.iter().zip(&l.inputs) {
                            let ended = was.promised > 0 && is.promised == 0;
                            assert!(!ended || was.on_card, "{what}");
                        }
                        // one account: what is let on, the free memory read holds beside
                        // every promise, the floor and what is held for the server
                        if !let_on.is_empty() {
                            let all = u128::from(l.budget.promised) + u128::from(floor);
                            assert!(u128::from(free.saturating_sub(hold)) >= all, "{what}");
                        }
                    }
                    6 => {
                        hold = rnd(2) * 256 * MIB;
                        d.set_hold(hold);
                    }
                    _ => {
                        let (want, free) = (rnd(600) * MIB, rnd(2_000) * MIB / 2);
                        let out = d.evict(want, free);
                        for &i in &out {
                            let (was, is) = (before[i], d.ledger.inputs[i]);
                            assert!(was.allowed && !was.leaving, "{what}");
                            assert!(was.on_card || was.promised > 0, "{what}");
                            assert!(!is.allowed && is.promised == 0, "{what}");
                            assert_eq!(is.leaving, was.on_card, "{what}");
                        }
                    }
                }
                check(&d, &what);
                assert_eq!(d.counts().1, n);
            }
        }
    }

    // What follows: findings of the contracts written from SPEC alone (`tb_pool::blind`),
    // each as the sequence of calls that shows it. Those still ignored fail: the code is as
    // it was.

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
        let (on, region) = d.start(0, free0, n, 24 * MIB, Ticks(0));
        assert!(on.iter().all(|x| *x) && region == 24 * MIB);
        for i in 0..n {
            d.report(i, key, true, 24 * MIB, 0);
        }
        (d, key, free0 - n as u64 * 24 * MIB)
    }

    /// FOUND by Verus (`evict` did not keep `tb_pool::ledger::tight`), fixed 2026-12-02. An
    /// input that was told to leave while its promise stood kept the promise; let on again
    /// before the promise was old, it was given a new one over it, and the budget counted
    /// the first for good: nobody held it, so nobody settled it. Now the one that leaves
    /// gives its promise up.
    #[test]
    fn a_promise_is_not_lost_when_its_holder_leaves_and_comes_back() {
        let (mut d, key, free) = settled(2, 100 * MIB);
        // five seconds after the start a session needs an extent the driver has no room
        // for: both decoders leave (their promises of the start, 40 MiB each, still stand)
        let free = free - 80 * MIB;
        d.set_hold(256 * MIB);
        assert_eq!(d.evict(256 * MIB, free), [1, 0]);
        for i in 0..2 {
            d.report(i, key, false, 24 * MIB, 0);
        }
        // the card has room again a second later (the session closed): they come back
        d.set_hold(0);
        assert_eq!(d.sample(Ticks(6 * HZ), 0, free + 1_000 * MIB), [0, 1]);
        for i in 0..2 {
            d.report(i, key, true, 24 * MIB, 0);
        }
        // long after, every promise is old and was settled
        assert!(
            d.sample(Ticks(10 * SETTLE), 80 * MIB, free + 920 * MIB)
                .is_empty()
        );
        assert_eq!(d.promised(), 0, "nobody is starting: nothing is promised");
        // (what it does: with 300 MiB free beyond the floor and an extent of 256 MiB
        // wanted, nothing is short, and yet a decoder is told to leave)
        assert!(d.evict(256 * MIB, 512 * MIB + 300 * MIB).is_empty());
    }

    /// FOUND by Verus (`sample` did not keep `tb_pool::ledger::left`), fixed 2026-12-02. An
    /// input told to leave is let on again before its thread has read the word (the threads
    /// read it once a second): it never leaves, so it never reports that it has, and it
    /// stayed marked as leaving for good. It could then not be told to leave again, and
    /// every later eviction counted its decoder as memory about to come free. Now the mark
    /// goes when the word is taken back.
    #[test]
    fn one_told_to_leave_and_let_on_again_can_leave_again() {
        let (mut d, key, free) = settled(2, 0);
        // the decoders have opened (40 MiB each); 226 MiB are free beyond the floor
        let free = free - 80 * MIB + 226 * MIB;
        assert_eq!(free, 512 * MIB + 226 * MIB);
        assert!(d.sample(Ticks(SETTLE), 80 * MIB, free).is_empty());
        // an extent of 256 MiB: 30 MiB short, one decoder leaves
        d.set_hold(256 * MIB);
        assert_eq!(d.evict(256 * MIB, free), [1]);
        // another process gives memory back within the second; the extent is made; the
        // input is let on again, and its thread, which had not read the word, goes on
        d.set_hold(0);
        assert_eq!(
            d.sample(Ticks(SETTLE + HZ), 80 * MIB, free + 100 * MIB),
            [1]
        );
        d.report(1, key, true, 24 * MIB, 0);
        d.report(0, key, true, 24 * MIB, 5);
        assert!(d.sample(Ticks(3 * SETTLE), 80 * MIB, free).is_empty());
        // the same shortage again: the less important input 1 is on the card and must go
        d.set_hold(256 * MIB);
        assert_eq!(d.evict(256 * MIB, free), [1]);
    }

    /// FOUND on reading `sample` against `blind::settled_means_taken`, fixed 2026-12-02. A
    /// promise ended by its age alone. An input let on after the start is moved onto the
    /// card by the placement governor, which takes a minute or more (SPEC §10.7); its
    /// promise was settled after 20 s with no byte taken, and the same free memory was
    /// granted to the next input that waited, and so on every 20 s until every input was
    /// let on, whatever the card held. Now a promise stands until its holder's decoder is
    /// on the card.
    #[test]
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
        let (on, region) = d.start(0, free0, 4, 24 * MIB, Ticks(0));
        assert_eq!((on, region), (vec![true, true, false, false], 16 * MIB));
        let report = |d: &mut Decoders| {
            for i in 0..4 {
                d.report(i, key, i < 2, 24 * MIB, 0);
            }
        };
        report(&mut d);
        let free = free0 - 2 * region - 80 * MIB;
        assert!(d.sample(Ticks(SETTLE), 80 * MIB, free).is_empty());
        // another process ends: 46 MiB are free beyond the floor, room for one decoder
        let free = free + 20 * MIB;
        assert_eq!(d.sample(Ticks(SETTLE + HZ), 80 * MIB, free), [2]);
        // input 2 is still decoded in software (the governor's hold): nothing was taken.
        // Twenty seconds on the card is as it was, and the 46 MiB are input 2's
        report(&mut d);
        assert!(d.sample(Ticks(2 * SETTLE + HZ), 80 * MIB, free).is_empty());
        // a minute on the governor moves it up; its decoder takes its 40 MiB; two seconds
        // after its thread says so the promise has ended, and 6 MiB are free beyond the
        // floor: input 3 still waits
        assert!(d.sample(Ticks(5 * SETTLE), 80 * MIB, free).is_empty());
        assert_eq!(d.promised(), 40 * MIB);
        d.report(2, key, true, 24 * MIB, 0);
        let free = free - 40 * MIB;
        assert!(d.sample(Ticks(5 * SETTLE + HZ), 120 * MIB, free).is_empty());
        assert_eq!(d.promised(), 40 * MIB);
        assert!(
            d.sample(Ticks(5 * SETTLE + 3 * HZ), 120 * MIB, free)
                .is_empty()
        );
        assert_eq!(d.promised(), 0);
    }

    /// FOUND by `blind`, VAGUE 11, and reading the callers; fixed 2026-12-02. The decoders
    /// were measured whenever no promise stood, by the threads' reports of the last second
    /// against the memory read now. A decoder that opened between the two (an input the
    /// governor moves up) was in the memory and not among those it was divided by; the
    /// estimate took the most ever measured and the margin the largest surprise, neither
    /// ever fell, and both went to the state file. Now the measurement is the least read
    /// of twenty seconds without a change in the reports.
    #[test]
    fn a_decoder_that_opens_is_not_measured_as_the_others() {
        let (mut d, key, free) = settled(3, 0);
        // input 2 was let on at the start and is decoded in software (the governor's)
        d.report(2, key, false, 24 * MIB, 0);
        let free = free - 80 * MIB;
        assert!(d.sample(Ticks(SETTLE), 80 * MIB, free).is_empty());
        assert_eq!(d.promise(key), 40 * MIB);
        // the governor moves it up: its decoder opens, 40 MiB as the others'; its thread
        // reports once a second and has not yet
        assert!(
            d.sample(Ticks(SETTLE + HZ), 120 * MIB, free - 40 * MIB)
                .is_empty()
        );
        d.report(2, key, true, 24 * MIB, 0);
        assert!(
            d.sample(Ticks(SETTLE + 2 * HZ), 120 * MIB, free - 40 * MIB)
                .is_empty()
        );
        assert_eq!(d.promise(key), 40 * MIB, "three decoders of 40 MiB");
        // and twenty quiet seconds on they are measured, the three of them
        assert!(
            d.sample(Ticks(2 * SETTLE + 2 * HZ), 120 * MIB, free - 40 * MIB)
                .is_empty()
        );
        assert_eq!(d.promise(key), 40 * MIB);
        assert_eq!(d.ledger.est[0].1.seen, 1, "measured");
    }

    /// A decoder opens at the very end of twenty quiet seconds, before its thread says so:
    /// the measurement is the least read of the time, which it is not in.
    #[test]
    fn the_measurement_is_the_least_read_of_a_quiet_time() {
        let (mut d, key, free) = settled(3, 0);
        d.report(2, key, false, 24 * MIB, 0);
        let free = free - 80 * MIB;
        for s in 0..20 {
            assert!(d.sample(Ticks(s * HZ), 80 * MIB, free).is_empty());
        }
        assert!(
            d.sample(Ticks(SETTLE), 120 * MIB, free - 40 * MIB)
                .is_empty()
        );
        assert_eq!(d.promise(key), 40 * MIB);
        assert_eq!(d.ledger.est[0].1.seen, 1, "measured");
        // a read at which a change is first seen is not counted: it may be from before
        d.report(2, key, true, 24 * MIB, 0);
        assert!(d.sample(Ticks(SETTLE + HZ), 80 * MIB, free).is_empty());
        assert!(d.sample(Ticks(2 * SETTLE + HZ), 120 * MIB, free).is_empty());
        assert_eq!(d.promise(key), 40 * MIB);
        assert_eq!(d.ledger.est[0].1.seen, 2);
    }

    /// The state file as the fault above left it: 60 MiB and a margin of 20 for decoders
    /// that take 40. The start promises by it (and no more than the prior); this run's
    /// first measurement takes its place, estimate and margin, and is what is kept.
    #[test]
    fn an_estimate_kept_too_high_comes_down_with_the_run_s_first_measurement() {
        let key = kind_key(&sd());
        let saved = Saved {
            kinds: vec![(key, 60 * MIB, 20 * MIB)],
            region: 24 * MIB,
        };
        let mut d = Decoders::new(512 * MIB, 144 * MIB, &saved);
        assert_eq!(d.promise(key), 80 * MIB);
        let (on, _) = d.start(0, 4_000 * MIB, 3, 24 * MIB, Ticks(0));
        assert!(on.iter().all(|x| *x));
        for i in 0..3 {
            d.report(i, key, true, 24 * MIB, 0);
        }
        assert!(d.sample(Ticks(HZ), 120 * MIB, 3_000 * MIB).is_empty());
        assert_eq!(d.promise(key), 80 * MIB);
        assert!(
            d.sample(Ticks(HZ + SETTLE), 120 * MIB, 3_000 * MIB)
                .is_empty()
        );
        assert_eq!(d.promise(key), 40 * MIB);
        assert_eq!(
            d.take_saved().unwrap().kinds,
            vec![(key, 40 * MIB, 0)],
            "what is kept is this run's"
        );
        // within the run it does not fall: a lower measurement changes nothing
        assert!(
            d.sample(Ticks(HZ + 2 * SETTLE), 90 * MIB, 3_000 * MIB)
                .is_empty()
        );
        assert_eq!(d.promise(key), 40 * MIB);
    }

    /// What was kept for a kind that this run does not see (an input that is gone) stays
    /// that kind's: a kind never seen is taken as the largest measured in this run, once
    /// the run has measured, and as the largest kept only until then.
    #[test]
    fn a_kind_kept_and_not_seen_weighs_on_no_other() {
        let (key, gone, new) = (kind_key(&sd()), 3, 5);
        let saved = Saved {
            kinds: vec![(gone, 300 * MIB, 50 * MIB), (key, 40 * MIB, 0)],
            region: 24 * MIB,
        };
        let mut d = Decoders::new(512 * MIB, 144 * MIB, &saved);
        assert_eq!(d.promise(new), 350 * MIB);
        let (on, _) = d.start(0, 4_000 * MIB, 3, 24 * MIB, Ticks(0));
        assert!(on.iter().all(|x| *x));
        for i in 0..3 {
            d.report(i, key, true, 24 * MIB, 0);
        }
        assert!(d.sample(Ticks(HZ), 120 * MIB, 3_000 * MIB).is_empty());
        assert_eq!(d.promise(new), 350 * MIB);
        assert!(
            d.sample(Ticks(HZ + SETTLE), 120 * MIB, 3_000 * MIB)
                .is_empty()
        );
        assert_eq!(d.promise(new), 40 * MIB);
        assert_eq!(d.promise(gone), 350 * MIB);
    }

    /// FOUND on reading `sample` against `blind::measurement` (what the kinds are measured
    /// at sums to what was measured), fixed 2026-12-02. The sum of the estimates was taken
    /// before any kind was measured, each kind's own estimate after the kinds before it
    /// were: a kind never measured is "as the largest that was", which the kind measured
    /// just before it had changed. On a first start with one input whose pictures were not
    /// seen yet beside the others, the others' kind was measured at a quarter of what its
    /// decoders take. Now every estimate is read before any is changed.
    #[test]
    fn a_kind_first_measured_beside_another_gets_its_share() {
        let key = kind_key(&sd());
        let mut d = Decoders::new(512 * MIB, 144 * MIB, &Saved::default());
        let (on, _) = d.start(0, 4_000 * MIB, 3, 64 * MIB, Ticks(0));
        assert!(on.iter().all(|x| *x));
        // three decoders of 40 MiB on the card; the pictures of the first are not seen yet
        d.report(0, UNKNOWN, true, 0, 0);
        d.report(1, key, true, 24 * MIB, 0);
        d.report(2, key, true, 24 * MIB, 0);
        // (measured twenty seconds after the reports last changed: fixed with the finding
        // before this one, when this test had one sample)
        assert!(d.sample(Ticks(HZ), 120 * MIB, 3_000 * MIB).is_empty());
        assert!(
            d.sample(Ticks(HZ + SETTLE), 120 * MIB, 3_000 * MIB)
                .is_empty()
        );
        assert_eq!(d.promise(UNKNOWN), 40 * MIB);
        assert_eq!(d.promise(key), 40 * MIB, "120 MiB among three decoders");
    }

    /// FOUND in the words of SPEC §13.4 themselves (`blind`, VAGUE 2 and 6), fixed with
    /// SPEC 2026-12-02. "What must come free is the extent, the floor and what is
    /// promised, less what is free": while promises stood (20 s from the start, the
    /// regions' bytes in them) the free memory read had already lost what the decoders and
    /// the regions took, so they were counted twice, and an extent that was 56 MiB short
    /// took every decoder off the card. Now a region is not a promise, and what must come
    /// free counts the promises of decoders that are not on the card yet, and no others.
    #[test]
    fn an_eviction_while_decoders_start_takes_what_is_short() {
        let (mut d, _, free) = settled(8, 200 * MIB);
        // five seconds after the start: the regions are made, the decoders have opened
        // (40 MiB each); 200 MiB are free beyond the floor, an extent needs 256
        let free = free - 8 * 40 * MIB;
        assert_eq!(free, 512 * MIB + 200 * MIB);
        d.set_hold(256 * MIB);
        let out = d.evict(256 * MIB, free);
        assert!(out.len() <= 2, "56 MiB short; {} decoders leave", out.len());
        assert_eq!(out, [7, 6]);
    }

    /// An extent is short because of what is promised to inputs that are not on the card
    /// yet: the least important leaves whether its decoder runs or not. One that has not
    /// started gives its promise, at once (it is not leaving: it holds nothing on the
    /// card); one that runs gives its decoder's memory when it has left.
    #[test]
    fn one_that_has_not_started_gives_its_promise() {
        let (mut d, key, free) = settled(4, 0);
        // inputs 0 and 1 run on the card (40 MiB each); 2 and 3 are let on and have not
        // started: 80 MiB of the free memory are theirs. Input 3 is the least important
        for i in 0..4 {
            d.report(i, key, i < 2, 24 * MIB, [5, 0, 5, 0][i]);
        }
        let free = free - 80 * MIB;
        assert_eq!(free, 512 * MIB + 80 * MIB);
        assert!(d.sample(Ticks(HZ), 80 * MIB, free).is_empty());
        assert!(d.sample(Ticks(3 * HZ), 80 * MIB, free).is_empty());
        assert_eq!(d.promised(), 80 * MIB);
        // an extent of 60 MiB: 60 + 512 + 80 promised, less 592 free: 60 MiB short
        d.set_hold(60 * MIB);
        assert_eq!(d.evict(60 * MIB, free), [3, 1]);
        assert_eq!(d.promised(), 40 * MIB);
        let l = &d.ledger.inputs;
        assert!(!l[3].leaving && l[1].leaving && !l[3].allowed && !l[1].allowed);
        // asked again before input 1 has left: 20 MiB short, and input 1 will give 40
        assert!(d.evict(60 * MIB, free).is_empty());
    }

    /// FOUND by Verus (the sum of what the leaving give had no bound: an unmet
    /// precondition), fixed 2026-12-02. The estimates came from the state file as any
    /// 64-bit number (`Saved::from_json`). With four leaving decoders of a kind kept at
    /// 2^62 bytes the sum wrapped to nothing (the debug build of the code as it was
    /// panicked there), and two more left for a need the four covered twice over. Now the
    /// sum is counted up to what 64 bits hold, whatever the estimates are, and what is
    /// read from the state file is bounded (`what_the_state_file_holds_is_bounded`).
    #[test]
    fn what_the_leaving_give_does_not_wrap() {
        let key = kind_key(&sd());
        let saved = Saved {
            kinds: vec![(key, 1 << 62, 0)],
            region: 0,
        };
        let mut d = Decoders::new(0, 1, &saved);
        let (on, _) = d.start(0, 1 << 40, 6, 0, Ticks(0));
        assert!(on.iter().all(|x| *x));
        for i in 0..6 {
            d.report(i, key, true, 0, i as i32);
        }
        d.sample(Ticks(SETTLE), 0, 1 << 40);
        // two leave, then two more for a larger need
        assert_eq!(d.evict(1 << 63, 0), [0, 1]);
        assert_eq!(d.evict(u64::MAX, 0), [2, 3]);
        // asked for less before they have left: the four cover it
        assert!(d.evict(1 << 63, 0).is_empty());
    }

    /// FOUND by an audit against `blind::minimal` ("only as many as needed": decoders are
    /// taken off the card "for the bytes an extent needs"), fixed 2026-12-02. Those of one
    /// importance left one after another until the need was covered, and all of them
    /// then left: a small decoder taken first was not needed once a large one after it
    /// covered the need alone. Now nobody of the most important class that gives leaves
    /// whose leaving the need does not take. (Those of less importance all leave: that
    /// is the rule of priorities, `tb_pool::select`.)
    #[test]
    fn nobody_leaves_whom_the_need_does_not_take() {
        let (small, large) = (kind_key(&sd()), 3);
        let saved = Saved {
            kinds: vec![(small, 10 * MIB, 0), (large, 50 * MIB, 0)],
            region: 0,
        };
        let mut d = Decoders::new(512 * MIB, 144 * MIB, &saved);
        let (on, _) = d.start(0, 4_000 * MIB, 4, 0, Ticks(0));
        assert!(on.iter().all(|x| *x));
        // inputs 0 and 3 are less important; 1 has a large decoder, 2 a small one
        for (i, (kind, prio)) in [(small, 0), (large, 1), (small, 1), (small, 0)]
            .into_iter()
            .enumerate()
        {
            d.report(i, kind, true, 0, prio);
        }
        assert!(d.sample(Ticks(HZ), 80 * MIB, 2_000 * MIB).is_empty());
        assert!(d.sample(Ticks(3 * HZ), 80 * MIB, 2_000 * MIB).is_empty());
        assert_eq!(d.promised(), 0);
        // 70 MiB short: the two less important give 20, the large one the other 50; the
        // small one beside it is not needed
        d.set_hold(256 * MIB);
        let free = 512 * MIB + 256 * MIB - 70 * MIB;
        assert_eq!(d.evict(256 * MIB, free), [3, 0, 1]);
        // 5 MiB short of the next: the small one covers it
        report_left(&mut d, &[0, 1, 3], small);
        let free = 512 * MIB + 256 * MIB - 5 * MIB;
        assert_eq!(d.evict(256 * MIB, free), [2]);
    }

    /// The inputs `off` report that their decoders have left the card.
    fn report_left(d: &mut Decoders, off: &[usize], kind: u32) {
        for &i in off {
            d.report(i, kind, false, 0, 0);
        }
    }

    /// The state file is read with bounds: an estimate, margin or region no card could
    /// hold is not taken, nor the kind that is no kind, nor a kind a second time, nor
    /// more kinds than any plant has; what a run writes is read back as it was.
    #[test]
    fn what_the_state_file_holds_is_bounded() {
        let key = kind_key(&sd());
        let v = serde_json::json!({
            "kinds": [
                [key, 37 * MIB, MIB],
                [key, 99 * MIB, 0],
                [UNKNOWN, 37 * MIB, 0],
                [key + 2, 1u64 << 62, 0],
                [key + 4, 37 * MIB, u64::MAX],
                [key + 6, Saved::MOST, Saved::MOST],
                [1u64 << 40, 37 * MIB, 0],
                [key + 8, -5, 0],
                "kind",
            ],
            "region": u64::MAX,
        });
        let s = Saved::from_json(&v);
        assert_eq!(
            s,
            Saved {
                kinds: vec![(key, 37 * MIB, MIB), (key + 6, Saved::MOST, Saved::MOST)],
                region: 0
            }
        );
        assert_eq!(Saved::from_json(&s.json()), s);
        let many: Vec<_> = (0..1000u32)
            .map(|k| serde_json::json!([2 * k + 1, MIB, 0]))
            .collect();
        let s = Saved::from_json(&serde_json::json!({ "kinds": many, "region": 23 * MIB }));
        assert_eq!((s.kinds.len(), s.region), (Saved::KINDS, 23 * MIB));
        assert_eq!(Saved::from_json(&serde_json::json!(7)), Saved::default());
    }
    /// The picture regions on air, by the rule of SPEC §13.4 ("Picture regions on air"),
    /// through the table the hub drives: an input that outgrows its region asks for one of
    /// its need and is promised it when the free memory holds it beside every promise and
    /// the floor, and not otherwise (it stays as it is and asks again); the promise ends
    /// when the region is made, the region before is leaving and is given back once; an
    /// input that has needed at most half of its region for 60 s asks for a smaller one, and
    /// not before; an input a reload adds is listed, let on by a sample, and asks then; an
    /// input that is gone has its region leaving. What is held and what is promised is
    /// counted at every step.
    #[test]
    fn regions_are_asked_for_moved_and_given_back_on_air() {
        let s = 27_000_000u64;
        let hd = InputKind::new(Codec::H264, 1920, 1080, 29.97);
        let (need_sd, need_hd) = (region_need(&sd()), region_need(&hd));
        let hd_mib = need_hd.div_ceil(MIB) * MIB;
        let sd_mib = need_sd.div_ceil(MIB) * MIB;
        assert!(need_sd <= 32 * MIB && need_hd > 64 * MIB);
        let mut d = Decoders::new(512 * MIB, 144 * MIB, &Saved::default());
        let (on, len) = d.start(300 * MIB, 4000 * MIB, 2, 64 * MIB, Ticks(0));
        assert_eq!((on, len), (vec![true, true], 64 * MIB));
        let mut air = Air::new(256 * MIB);
        assert_eq!((air.adopt(0, len), air.adopt(1, len)), (Some(0), Some(1)));
        assert_eq!((air.held(), air.promised()), (128 * MIB, 0));
        let nobody = |_: usize| false;
        // nothing decoded yet: nobody asks
        assert_eq!(air.second(&d, nobody, 0, 3000 * MIB, Ticks(s)), vec![]);
        d.report(0, kind_key(&sd()), true, need_sd, 0);
        d.report(1, kind_key(&hd), true, need_hd, 0);
        // the card is full: input 1 stays in its region and asks again; with a session's
        // extent waited for, likewise
        let promised = d.promised();
        let short = hd_mib + promised + 512 * MIB - 1;
        assert_eq!(air.second(&d, nobody, 0, short, Ticks(2 * s)), vec![]);
        assert_eq!(
            air.second(&d, nobody, 256 * MIB, short + 256 * MIB, Ticks(2 * s)),
            vec![]
        );
        assert_eq!(
            (air.held(), air.promised(), air.counts()),
            (128 * MIB, 0, (0, 2, 0))
        );
        // one byte more: granted, a promise; no second ask while it stands
        let acts = air.second(&d, nobody, 0, short + 1, Ticks(3 * s));
        assert_eq!(acts, vec![RegionAct::Make { id: 2, len: hd_mib }]);
        assert_eq!((air.held(), air.promised()), (128 * MIB, hd_mib));
        assert_eq!(air.second(&d, nobody, 0, 3000 * MIB, Ticks(4 * s)), vec![]);
        // made: held by input 1, the region before leaving, given back once
        assert_eq!(air.made(2, true), Some((1, hd_mib, Some(1))));
        assert_eq!(air.made(2, true), None);
        assert_eq!((air.held(), air.promised()), (128 * MIB + hd_mib, 0));
        assert_eq!(air.leaving(), vec![1]);
        air.sent(1);
        assert_eq!(air.leaving(), Vec::<u32>::new());
        assert!(air.gone(1) && !air.gone(1) && !air.gone(2));
        assert_eq!((air.held(), air.counts()), (64 * MIB + hd_mib, (0, 2, 0)));
        // input 0 needs less than half of its 64 MiB (seen first at 2 s): no ask before it
        // has for 60 s without a break
        // (and a second in which it needed more than half starts the 60 s anew: at 30 s)
        for t in 5..91 {
            let need = if t == 30 { 40 * MIB } else { need_sd };
            d.report(0, kind_key(&sd()), true, need, 0);
            assert_eq!(
                air.second(&d, nobody, 0, 3000 * MIB, Ticks(t * s)),
                vec![],
                "{t}"
            );
        }
        let acts = air.second(&d, nobody, 0, 3000 * MIB, Ticks(91 * s));
        assert_eq!(acts, vec![RegionAct::Make { id: 3, len: sd_mib }]);
        // the driver refuses: nothing held, and it asks again
        assert_eq!(air.made(3, false), None);
        assert_eq!((air.held(), air.promised()), (64 * MIB + hd_mib, 0));
        let acts = air.second(&d, nobody, 0, 3000 * MIB, Ticks(92 * s));
        assert_eq!(acts, vec![RegionAct::Make { id: 4, len: sd_mib }]);
        assert_eq!(air.made(4, true), Some((0, sd_mib, Some(0))));
        air.sent(0);
        assert!(air.gone(0));
        assert_eq!((air.held(), air.promised()), (sd_mib + hd_mib, 0));
        // an input a reload adds: listed, not let on, asks for nothing until it is
        assert_eq!((d.join(), d.inputs()), (2, 3));
        d.report(2, UNKNOWN, false, 0, 0);
        assert_eq!(air.second(&d, nobody, 0, 3000 * MIB, Ticks(93 * s)), vec![]);
        assert_eq!(d.sample(Ticks(94 * s), 300 * MIB, 3000 * MIB), vec![2]);
        assert_eq!(air.second(&d, nobody, 0, 3000 * MIB, Ticks(94 * s)), vec![]);
        d.report(2, kind_key(&hd), true, need_hd, 0);
        let acts = air.second(&d, nobody, 0, 3000 * MIB, Ticks(95 * s));
        assert_eq!(acts, vec![RegionAct::Make { id: 5, len: hd_mib }]);
        // input 1 is gone meanwhile: its region is leaving, and it is told so once
        let gone = |i: usize| i == 1;
        let acts = air.second(&d, gone, 0, 3000 * MIB, Ticks(96 * s));
        assert_eq!(acts, vec![RegionAct::Unhand { holder: 1 }]);
        assert_eq!(air.second(&d, gone, 0, 3000 * MIB, Ticks(97 * s)), vec![]);
        assert_eq!(air.leaving(), vec![2]);
        assert_eq!(air.made(5, true), Some((2, hd_mib, None)));
        air.sent(2);
        assert!(air.gone(2));
        assert_eq!((air.held(), air.promised()), (sd_mib + hd_mib, 0));
        assert_eq!(air.counts(), (0, 2, 0));
        // an input that needs more than the configuration's largest region asks for that
        let hd10 = InputKind::new(Codec::Hevc, 1920, 1080, 59.94).ten_bit();
        assert!(region_need(&hd10) > 256 * MIB);
        d.report(2, kind_key(&hd10), true, region_need(&hd10), 0);
        let acts = air.second(&d, gone, 0, 3000 * MIB, Ticks(98 * s));
        assert_eq!(
            acts,
            vec![RegionAct::Make {
                id: 6,
                len: 256 * MIB
            }]
        );
    }
    /// The card's one account (SPEC §13.4, "Picture regions on air", 2 and 3): what is
    /// promised to a region that is being made is not given to a decoder, and an extent is
    /// granted beside the decoders' and the regions' promises together. The hub makes
    /// neither sum itself: `Air::hold_decoders` and `Air::account_promised` do, with the
    /// table's verified sums. A decoder that waits is let on at the byte at which the free
    /// memory holds its promise beside the region's, and not one byte before; with the
    /// decoders not held back (the fault this pins) it is let on out of the region's bytes.
    #[test]
    fn no_decoder_is_let_on_with_what_is_promised_to_a_region() {
        let s = 27_000_000u64;
        let hd = InputKind::new(Codec::H264, 1920, 1080, 29.97);
        let hd_mib = region_need(&hd).div_ceil(MIB) * MIB;
        // an input on the card that is promised a region, and one a reload added that waits
        let state = || {
            let mut d = Decoders::new(512 * MIB, 144 * MIB, &Saved::default());
            let (on, len) = d.start(300 * MIB, 4000 * MIB, 1, 64 * MIB, Ticks(0));
            assert_eq!(on, vec![true]);
            let mut air = Air::new(256 * MIB);
            assert_eq!(air.adopt(0, len), Some(0));
            d.report(0, kind_key(&hd), true, region_need(&hd), 0);
            let acts = air.second(&d, |_| false, 0, 4000 * MIB, Ticks(s));
            assert_eq!(acts, vec![RegionAct::Make { id: 1, len: hd_mib }]);
            assert_eq!(d.join(), 1);
            (d, air)
        };
        let (mut d, air) = state();
        assert_eq!(air.account_promised(&d), d.promised() + hd_mib);
        // What the waiting decoder needs beside the region's promise and the floor (the first
        // input's own promise ends in the sample: its decoder has been on the card for 2 s).
        let need = d.promise(UNKNOWN) + 512 * MIB + hd_mib;
        air.hold_decoders(&mut d, 0);
        assert_eq!(
            d.sample(Ticks(5 * s), 300 * MIB, need - 1),
            Vec::<usize>::new()
        );
        assert_eq!(d.sample(Ticks(6 * s), 300 * MIB, need), vec![1]);
        // with a session's extent waited for as well: that much later
        let (mut d, air) = state();
        air.hold_decoders(&mut d, 256 * MIB);
        assert_eq!(
            d.sample(Ticks(5 * s), 300 * MIB, need + 256 * MIB - 1),
            Vec::<usize>::new()
        );
        assert_eq!(d.sample(Ticks(6 * s), 300 * MIB, need + 256 * MIB), vec![1]);
        // not held back: let on out of the region's bytes (what the hub must not do)
        let (mut d, _air) = state();
        d.set_hold(0);
        assert_eq!(d.sample(Ticks(5 * s), 300 * MIB, need - 1), vec![1]);
    }
}
