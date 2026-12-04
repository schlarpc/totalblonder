//! The H.264 programs' picture memory, taken for the programs that are H.264 now and given
//! back when they are not (SPEC §13.4).
//!
//! An H.264 program has one picture in host memory, which the slate is drawn into, a
//! converted picture is downloaded into and the encoder worker's copy is made from; and,
//! where live pictures are converted on the card, one on the card that the conversion
//! writes (`encode::x264::Pictures`). Until 2026-12-03 both were parts of the hub's arenas
//! laid out at start: one for each H.264 program of the start and `[tuning.gpu]
//! spare_sessions` more, and a reload that made more programs H.264, or one with a larger
//! picture, was refused.
//!
//! Now a program holds a **slot**: room for one picture of the largest format, the same for
//! every program, so a slot serves any format and a program keeps its slot through every
//! switch of its format.
//!
//! - **Who holds which slot** is `tb_pool::extents::Pool`, the state machine the encoder's
//!   extents are kept by, proven there: a slot has one holder, a program is in one slot, a
//!   slot is given back by its holder, once. Its "extents" are here **groups** of slots,
//!   and a group is mapped while it has its memory.
//! - **Host memory.** The slots lie in the tail of the host arena, which on a card is
//!   address space until it is used (`tb_device_gpu::GpuDevice::new_lazy`): a slot is
//!   page-locked by the memory thread when a program takes it ([`Memory::pin`]), and a slot
//!   nobody has held for a while is unlocked and its pages go back to the system.
//! - **Device memory**, where pictures are converted on the card: a group's pictures lie
//!   in one extent of the encoder's, taken when the group's first slot is taken
//!   (`Encoder::reserve_extent`) and given back when the group has held nothing for a
//!   while (`Encoder::release_extent`), to be another kind's or the driver's. One extent
//!   holds the pictures of 86 programs at the usual size.
//!
//! The tick thread never waits: a slot whose lock has been asked for is not handed out
//! until the memory thread has answered ([`PictureStore::get`] says "not yet", and the
//! program's encoder is opened at a later tick), except before the first tick and in an
//! offline run, whose time does not pass while it waits.

use tb_device::{DevBuf, HostBuf};
use tb_engine::Engine;
use tb_pool::extents::{Place, Pool};

use crate::config::Format;
use crate::encode::x264::Pictures;
use crate::memory::{HostRange, Memory};
use crate::surface::SurfaceDevice;
use crate::time::HZ;

/// The kind of every picture slot in the store's pool (it has one kind).
const KIND: u32 = 0;

/// How long a slot nobody holds stays locked, and a group that holds nothing keeps its
/// extent, 27 MHz ticks: longer than a switch, so that a program switched to MPEG-2 and
/// back finds its memory there.
const GIVE_BACK_AFTER: u64 = 30 * HZ;

/// The picture slots a card's hub has address space for: 1,024 (whole groups of them are
/// used: 946 at the usual extent), more H.264 programs than the cores of a host code.
/// (Address space only: [`slot_bytes`] each, 3.0 GiB in all.)
pub const SLOTS_CARD: usize = 1024;

/// The H.264 programs the hub on the reference device has host memory for (its arena is the
/// process's own memory): 64.
pub const SLOTS_REF: usize = 64;

/// Bytes of one slot: a picture of the largest format the server codes, in whole pages.
pub fn slot_bytes() -> u64 {
    Format::all()
        .map(Pictures::bytes)
        .max()
        .unwrap_or(0)
        .div_ceil(4096)
        * 4096
}

/// The bytes of the host arena's tail the store of `slots` slots takes.
pub fn host_bytes(slots: usize) -> u64 {
    // (whole huge pages: what lies above the slots in the arena, the extents' slabs, begins
    // at one)
    (slots as u64 * slot_bytes()).div_ceil(crate::video::HUGE_PAGE) * crate::video::HUGE_PAGE
}

/// Whether a slot's host memory is locked.
#[derive(Debug)]
enum Pin {
    /// Not asked for: the slot was never held, or was given back to the system.
    No,
    /// The memory thread has been asked.
    Asked,
    /// Ready: the range and whether its lock was taken; `None` where the arena is all there
    /// from the start.
    Held(Option<(HostRange, bool)>),
}

#[derive(Debug)]
struct Slot {
    pin: Pin,
    /// Since when nobody has held it (`None`: held).
    free_since: Option<u64>,
}

#[derive(Debug, Default)]
struct Group {
    /// Its extent, where pictures are converted on the card.
    dev: Option<DevBuf>,
    /// Since when it has held nothing.
    idle_since: Option<u64>,
}

/// What [`PictureStore::get`] says.
#[derive(Debug)]
pub enum Got {
    /// The program's picture memory.
    Ready(Pictures),
    /// Its slot is taken and its memory is on its way: ask again at the next tick.
    NotYet,
    /// There is no memory for it now: why. Ask again in a while.
    None(String),
}

/// Counters of the store.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PictureStats {
    /// Slots held now.
    pub held: usize,
    /// Slots whose host memory is there (locked, or asked to be).
    pub locked: usize,
    /// Groups that have their memory.
    pub groups: usize,
    /// Slots taken since the start, and given back.
    pub taken: u64,
    /// Slots given back by their holders.
    pub given: u64,
    /// Slots whose host memory went back to the system.
    pub unlocked: u64,
    /// Groups whose extent went back.
    pub groups_given: u64,
}

/// The picture slots of the H.264 programs.
#[derive(Debug)]
pub struct PictureStore {
    pool: Pool,
    /// Slots of a group.
    per_group: usize,
    slot_len: u64,
    /// The slots' range of the host arena: slot `n` of group `g` at `(g * per_group + n) *
    /// slot_len`.
    host: HostBuf,
    /// Pictures are converted on the card: a group has an extent.
    card: bool,
    groups: Vec<Group>,
    slots: Vec<Slot>,
    /// Where each holder is.
    held: Vec<(u32, Place)>,
    stats: PictureStats,
}

impl PictureStore {
    /// A store over `host`, a range of the host arena nothing else uses (the hub takes it
    /// from the arena's tail), with groups of what an extent of `ext_len` bytes holds;
    /// `card`: pictures are converted on the card.
    pub fn new(host: HostBuf, ext_len: u64, card: bool) -> Self {
        let slot_len = slot_bytes().max(4096);
        let n = usize::try_from(host.len / slot_len).unwrap_or(0);
        let per_group = usize::try_from(ext_len / slot_len)
            .unwrap_or(1)
            .clamp(1, n.max(1));
        // (whole groups: a slot the range has no room for is no slot)
        let groups = n / per_group;
        Self {
            pool: Pool::new(groups),
            per_group,
            slot_len,
            host,
            card,
            groups: (0..groups).map(|_| Group::default()).collect(),
            slots: (0..groups * per_group)
                .map(|_| Slot {
                    pin: Pin::No,
                    free_since: None,
                })
                .collect(),
            held: Vec::new(),
            stats: PictureStats::default(),
        }
    }

    /// The counters.
    pub fn stats(&self) -> PictureStats {
        PictureStats {
            held: self.held.len(),
            locked: self
                .slots
                .iter()
                .filter(|s| !matches!(s.pin, Pin::No))
                .count(),
            groups: (0..self.groups.len())
                .filter(|g| self.pool.ext.get(*g).is_some_and(|e| e.mapped))
                .count(),
            ..self.stats
        }
    }

    fn index(&self, p: Place) -> usize {
        p.ext * self.per_group + p.slot
    }

    /// Slot `i` of the host range.
    fn host_of(&self, i: usize) -> Option<HostBuf> {
        self.host.slice(i as u64 * self.slot_len, self.slot_len)
    }

    fn pictures(&self, p: Place) -> Option<Pictures> {
        let host = self.host_of(self.index(p))?;
        let dev = match (self.card, self.groups.get(p.ext).and_then(|g| g.dev)) {
            (false, _) => None,
            (true, Some(d)) => Some(d.slice(p.slot as u64 * self.slot_len, self.slot_len)?),
            (true, None) => return None,
        };
        Some(Pictures { host, dev })
    }

    /// The picture memory of holder `id` (a program), taken if it has none. Never waits,
    /// unless `wait` (before the first tick, and in an offline run): then the memory thread
    /// is waited for, so that the answer is [`Got::Ready`] or [`Got::None`].
    pub fn get<D: SurfaceDevice>(
        &mut self,
        eng: &mut Engine<D>,
        mut mem: Option<&mut Memory>,
        id: u32,
        wait: bool,
    ) -> Got {
        let place = match self.held.iter().find(|h| h.0 == id) {
            Some(h) => h.1,
            None => match self.take(eng, mem.as_deref_mut(), id, wait) {
                Ok(p) => p,
                Err(e) => return Got::None(e),
            },
        };
        let i = self.index(place);
        let Some(host) = self.host_of(i) else {
            return Got::None("the picture slot lies beyond the store".to_owned());
        };
        if matches!(self.slots[i].pin, Pin::No) {
            self.slots[i].pin = match (eng.dev().host_range(host), mem.as_deref_mut()) {
                (Some(r), Some(m)) => {
                    if m.pin(i as u64, r) {
                        Pin::Asked
                    } else {
                        // (the memory thread is gone: used as it is)
                        Pin::Held(None)
                    }
                }
                // (an arena that is all there, or nobody to lock it: used as it is)
                _ => Pin::Held(None),
            };
        }
        if matches!(self.slots[i].pin, Pin::Asked)
            && let Some(m) = mem
        {
            let answer = if wait {
                m.pinned_now(i as u64)
            } else {
                m.pinned(i as u64)
            };
            if let Some(a) = answer {
                self.slots[i].pin = Pin::Held(Some(a));
            }
        }
        match (&self.slots[i].pin, self.pictures(place)) {
            (Pin::Held(_), Some(p)) => Got::Ready(p),
            (Pin::Held(_), None) => Got::None("the slot's group has no extent".to_owned()),
            _ => Got::NotYet,
        }
    }

    /// A slot for `id`: in a group that has one free, else in the first group without
    /// memory, which gets its extent first where pictures are converted on the card (with
    /// `wait`, before the first tick, the extent is made now if none holds nothing: a plant
    /// that starts with H.264 programs has no spare extent yet).
    fn take<D: SurfaceDevice>(
        &mut self,
        eng: &mut Engine<D>,
        mut mem: Option<&mut Memory>,
        id: u32,
        wait: bool,
    ) -> Result<Place, String> {
        let place = match self.pool.take(KIND, self.per_group, id) {
            Some(p) => p,
            None => {
                let Some(g) = self.pool.ext.iter().position(|e| !e.mapped) else {
                    return Err(format!(
                        "all {} picture slots of the H.264 programs are held",
                        self.slots.len()
                    ));
                };
                if self.card {
                    if wait
                        && let Some(m) = mem.as_deref_mut()
                        && let Err(e) = m.spare_now(eng)
                    {
                        return Err(format!(
                            "no extent on the card for the H.264 programs' pictures: {e}"
                        ));
                    }
                    let Some(dev) = eng.enc_mut().reserve_extent() else {
                        if let Some(m) = mem {
                            m.want();
                        }
                        return Err(
                            "no extent on the card for the H.264 programs' pictures now: one \
                             was asked for"
                                .to_owned(),
                        );
                    };
                    self.groups[g].dev = Some(dev);
                }
                self.pool.map(g);
                self.pool
                    .take(KIND, self.per_group, id)
                    .ok_or("the picture slot was not granted")?
            }
        };
        self.held.push((id, place));
        let i = self.index(place);
        self.slots[i].free_since = None;
        self.groups[place.ext].idle_since = None;
        self.stats.taken += 1;
        Ok(place)
    }

    /// Whether `id` holds a slot.
    pub fn holds(&self, id: u32) -> bool {
        self.held.iter().any(|h| h.0 == id)
    }

    /// Holder `id` gives its slot back (a program that is H.264 no more, or has gone).
    /// `false`: it held none. The slot's memory stays for a while ([`PictureStore::poll`]).
    pub fn give(&mut self, id: u32, now: u64) -> bool {
        let Some(k) = self.held.iter().position(|h| h.0 == id) else {
            return false;
        };
        let (_, place) = self.held.swap_remove(k);
        if !self.pool.give(place, id) {
            // (the pool and the list agree: not reached)
            return false;
        }
        let i = self.index(place);
        self.slots[i].free_since = Some(now);
        self.stats.given += 1;
        true
    }

    /// Once a tick, between ticks: the host memory of a slot nobody has held for a while
    /// goes back to the system, and a group that has held nothing for a while gives its
    /// extent back. Never waits.
    pub fn poll<D: SurfaceDevice>(
        &mut self,
        eng: &mut Engine<D>,
        mut mem: Option<&mut Memory>,
        now: u64,
    ) {
        for i in 0..self.slots.len() {
            let s = &mut self.slots[i];
            let Some(since) = s.free_since else {
                continue;
            };
            if now.saturating_sub(since) < GIVE_BACK_AFTER {
                continue;
            }
            // (a lock still asked for: its answer is taken first)
            if matches!(s.pin, Pin::Asked)
                && let Some(a) = mem.as_deref_mut().and_then(|m| m.pinned(i as u64))
            {
                s.pin = Pin::Held(Some(a));
            }
            if let Pin::Held(held) = &mut s.pin {
                if let (Some((r, locked)), Some(m)) = (held.take(), mem.as_deref_mut()) {
                    m.unpin(r, locked);
                    self.stats.unlocked += 1;
                }
                s.pin = Pin::No;
            }
        }
        for g in 0..self.groups.len() {
            if !self.pool.is_spare(g) {
                self.groups[g].idle_since = None;
                continue;
            }
            let since = *self.groups[g].idle_since.get_or_insert(now);
            let slots = g * self.per_group..(g + 1) * self.per_group;
            if now.saturating_sub(since) < GIVE_BACK_AFTER
                || self.slots[slots].iter().any(|s| !matches!(s.pin, Pin::No))
            {
                continue;
            }
            // (its extent first: one the encoder does not take back now stays the group's)
            if let Some(dev) = self.groups[g].dev {
                if !eng.enc_mut().release_extent(dev) {
                    continue;
                }
                self.groups[g].dev = None;
            }
            if self.pool.unmap(g) {
                self.groups[g].idle_since = None;
                self.stats.groups_given += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tb_device::ArenaSizes;
    use tb_device_ref::RefDevice;
    use tb_m2v_encoder::EncoderOptions;

    use super::*;

    fn engine(host: u64) -> Engine<RefDevice> {
        let dev = RefDevice::new(ArenaSizes {
            device: 1 << 20,
            host,
        })
        .unwrap();
        Engine::new(dev, EncoderOptions::default(), 5.0)
    }

    /// A slot is a holding: one holder, one slot a holder, given back once by its holder;
    /// the slots are apart and inside the store's range; a holder asked again has the same
    /// memory; a slot given back is the next one taken; and when every slot is held the
    /// answer is that, not a wait.
    #[test]
    fn a_program_holds_one_slot_and_gives_it_back_once() {
        let len = slot_bytes();
        assert_eq!(len, 3_112_960);
        assert_eq!(len % 4096, 0);
        let mut eng = engine((1 << 20) + 5 * len);
        let host = eng.enc_mut().reserve_host_tail(5 * len).unwrap();
        // groups of two: two whole groups in a range of five slots
        let mut st = PictureStore::new(host, 2 * len + 100, false);
        assert_eq!((st.per_group, st.groups.len()), (2, 2));
        let mut got = Vec::new();
        for id in 1..=4u32 {
            let Got::Ready(p) = st.get(&mut eng, None, id, false) else {
                panic!("program {id} has no slot");
            };
            assert!(p.dev.is_none());
            assert_eq!(p.host.len, len);
            assert!(p.host.off >= host.off && p.host.off + len <= host.off + host.len);
            got.push(p.host.off);
        }
        // apart, in order
        assert!(got.windows(2).all(|w| w[1] == w[0] + len), "{got:?}");
        assert_eq!(st.stats().held, 4);
        // a fifth: every slot is held
        let Got::None(why) = st.get(&mut eng, None, 6, false) else {
            panic!("a slot that is not there was handed out");
        };
        assert!(why.contains("picture slot"), "{why}");
        assert!(!st.holds(6));
        // asked again: the same memory
        let Got::Ready(again) = st.get(&mut eng, None, 3, false) else {
            panic!()
        };
        assert_eq!(again.host.off, got[2]);
        assert_eq!(st.stats().taken, 4);
        // given back once, by its holder
        assert!(st.give(3, 0));
        assert!(!st.give(3, 0));
        assert!(!st.give(7, 0));
        assert_eq!((st.stats().held, st.stats().given), (3, 1));
        // the next program takes the slot that came free
        let Got::Ready(p) = st.get(&mut eng, None, 8, false) else {
            panic!()
        };
        assert_eq!(p.host.off, got[2]);
    }

    /// With a memory thread, and pictures converted on the card: a slot's host memory is
    /// locked before the slot is handed out (not yet, then ready; at once when the thread
    /// is waited for), a group takes an extent of the encoder's with its first slot, the
    /// picture on the card lies in it, and when nobody has held the slot for a while its
    /// lock is given back, and the group's extent with it.
    #[test]
    fn a_slot_is_locked_before_it_is_handed_out_and_its_group_has_an_extent() {
        use crate::memory::testing::{Pinning, Seen};
        use crate::memory::{ExtentSetup, FREE_FLOOR};
        use std::sync::{Arc, Mutex};
        let len = slot_bytes();
        const EXT: u64 = 8 << 20;
        let mut eng = engine((1 << 20) + 4 * len);
        let seen = Arc::new(Mutex::new(Seen::default()));
        let setup = ExtentSetup {
            plan: crate::config::ExtentPlan {
                bytes: EXT,
                spare: 1,
                at_start: 0,
                move_bytes: 0,
            },
            cap: 3,
            slab_len: 0,
            floor: FREE_FLOOR,
        };
        let mut mem = Memory::start_with(&mut eng, setup, Box::new(Pinning(seen.clone())))
            .unwrap()
            .unwrap();
        let host = eng.enc_mut().reserve_host_tail(4 * len).unwrap();
        // two slots to an extent of 8 MiB
        let mut st = PictureStore::new(host, EXT, true);
        assert_eq!((st.per_group, st.groups.len()), (2, 2));
        // no extent is mapped: on air the program waits, and one was asked for
        let Got::None(why) = st.get(&mut eng, Some(&mut mem), 1, false) else {
            panic!("a slot without its extent");
        };
        assert!(why.contains("extent"), "{why}");
        assert!(!st.holds(1));
        let spare = |eng: &Engine<RefDevice>| eng.enc().extent_stats().unwrap().spare;
        // Before the first tick the extent is made there and then (a plant that starts with
        // an H.264 program whose pictures are converted on the card; until 2026-12-04 it
        // did not start: "no picture memory", found on the plant's host).
        let Got::Ready(first) = st.get(&mut eng, Some(&mut mem), 9, true) else {
            panic!("a program of the start has no slot");
        };
        assert!(first.dev.is_some());
        assert!(st.give(9, 0));
        st.poll(&mut eng, Some(&mut mem), GIVE_BACK_AFTER);
        st.poll(&mut eng, Some(&mut mem), 2 * GIVE_BACK_AFTER);
        assert_eq!((st.stats().groups, spare(&eng)), (0, 1));
        seen.lock().unwrap().pins.clear();
        for _ in 0..2000 {
            if !seen.lock().unwrap().unpins.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        seen.lock().unwrap().unpins.clear();
        // the slot is taken (and the group's extent), its lock asked for: not yet, then ready
        let mut answers = Vec::new();
        let p = loop {
            match st.get(&mut eng, Some(&mut mem), 1, false) {
                Got::Ready(p) => break p,
                Got::NotYet => answers.push(false),
                Got::None(e) => panic!("{e}"),
            }
            assert!(answers.len() < 5000, "the lock's answer never came");
            std::thread::sleep(std::time::Duration::from_millis(1));
        };
        assert!(st.holds(1));
        assert_eq!(spare(&eng), 0, "the group's extent was not taken");
        assert_eq!(seen.lock().unwrap().pins.len(), 1);
        assert_eq!(seen.lock().unwrap().pins[0].1, len);
        // the picture on the card lies in the extent, apart from the next slot's
        let dev = p.dev.unwrap();
        let ext0 = eng.enc().extent_range(0).unwrap();
        assert!(dev.off >= ext0.off && dev.off + dev.len <= ext0.off + ext0.len);
        // a second program, the thread waited for: ready at once, the same extent
        let Got::Ready(q) = st.get(&mut eng, Some(&mut mem), 2, true) else {
            panic!("the second slot was not ready");
        };
        assert_eq!(q.dev.unwrap().off, dev.off + len);
        assert_eq!(q.host.off, p.host.off + len);
        assert_eq!(spare(&eng), 0);
        assert_eq!(seen.lock().unwrap().pins.len(), 2);
        // both go: after a while their locks are given back, as held, and the extent
        assert!(st.give(1, 0) && st.give(2, 0));
        st.poll(&mut eng, Some(&mut mem), GIVE_BACK_AFTER - 1);
        assert!(seen.lock().unwrap().unpins.is_empty());
        st.poll(&mut eng, Some(&mut mem), GIVE_BACK_AFTER);
        st.poll(&mut eng, Some(&mut mem), 2 * GIVE_BACK_AFTER);
        for _ in 0..2000 {
            if seen.lock().unwrap().unpins.len() == 2 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        {
            let s = seen.lock().unwrap();
            let mut pins: Vec<(usize, u64, bool)> =
                s.pins.iter().map(|p| (p.0, p.1, true)).collect();
            let mut unpins = s.unpins.clone();
            pins.sort_unstable();
            unpins.sort_unstable();
            assert_eq!(pins, unpins, "each lock taken is given back once, as held");
        }
        assert_eq!(spare(&eng), 1, "the group's extent did not go back");
        assert_eq!(st.stats().groups, 0);
        assert_eq!((st.stats().unlocked, st.stats().groups_given), (3, 2));
    }

    /// A group that has held nothing for a while goes back (its slots first), and is there
    /// again when a program needs it; a group that holds a program stays.
    #[test]
    fn a_group_goes_back_when_it_has_held_nothing_for_a_while() {
        let len = slot_bytes();
        let mut eng = engine((1 << 20) + 4 * len);
        let host = eng.enc_mut().reserve_host_tail(4 * len).unwrap();
        let mut st = PictureStore::new(host, 2 * len, false);
        for id in 1..=3u32 {
            assert!(matches!(st.get(&mut eng, None, id, false), Got::Ready(_)));
        }
        assert_eq!(st.stats().groups, 2);
        // the program of the second group goes
        assert!(st.give(3, 100));
        st.poll(&mut eng, None, 100 + GIVE_BACK_AFTER - 1);
        assert_eq!((st.stats().groups, st.stats().locked), (2, 3));
        st.poll(&mut eng, None, 100 + GIVE_BACK_AFTER);
        // (the slot's memory first, the group at a later look: it is idle since the first)
        st.poll(&mut eng, None, 100 + 2 * GIVE_BACK_AFTER);
        assert_eq!(
            (
                st.stats().groups,
                st.stats().locked,
                st.stats().groups_given
            ),
            (1, 2, 1)
        );
        // one of the first group goes: the group stays, its free slot's memory goes
        assert!(st.give(1, 100 + 2 * GIVE_BACK_AFTER));
        st.poll(&mut eng, None, 100 + 4 * GIVE_BACK_AFTER);
        assert_eq!((st.stats().groups, st.stats().locked), (1, 1));
        // and both are there again for programs that come
        for id in [4u32, 5] {
            assert!(matches!(st.get(&mut eng, None, id, false), Got::Ready(_)));
        }
        assert_eq!((st.stats().groups, st.stats().held), (2, 3));
    }
}
