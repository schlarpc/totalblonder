//! The encoder's memory on the card, taken and given back at run time (SPEC §13.4).
//!
//! The encoder lays its batches out in **extents**: equal blocks of device memory, each a
//! driver allocation of its own. Which extent holds what, and which sessions are moved
//! together, is the encoder's (`tb_m2v_encoder`, by `tb_pool::extents`). This module is the
//! part with a driver in it:
//!
//! - a **memory thread** owns the driver calls: it allocates and clears an extent, frees
//!   one, and reads the card's free memory. It grants an allocation by the card's one
//!   account (`tb_pool::budget::Budget`, SPEC §13.4, objective 7): only when the free memory
//!   holds the extent beside everything promised to decoders that have yet to take their
//!   memory and the floor that stays free. The promises are the decoders' ledger's
//!   (`admit::Decoders`); the hub publishes them here whenever they change
//!   ([`Memory::set_promised`]);
//! - the **hub** ([`Memory`]) never calls the driver: once a tick it takes what the thread
//!   has ready and has the device adopt it (an entry in a table), asks for an extent when
//!   fewer than `spare_extents` hold nothing, and gives one up when more do for a while.
//!
//! So the tick thread never waits for memory. What it waits for is at start only: the
//! extents the first sessions need are made before the first tick ([`Memory::room_now`]).
//!
//! **Who is granted what** ([`Memory::may_open`]). A session a program must have (its start,
//! a step down, a reload's switch) is opened whenever the encoder can place it. A session a
//! program could do without (a step up, a raster followed) is opened only when placing it
//! leaves `spare_extents` extents that hold nothing, or takes none: so the room a step down
//! needs is not spent on a step up.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::time::Duration;

use tb_device::DevBuf;
use tb_engine::Engine;
use tb_m2v_encoder::{ExtentSpec, SessionConfig};
use tb_pool::budget::Budget;

use crate::config::ExtentPlan;
use crate::surface::SurfaceDevice;
use crate::time::HZ;

/// The memory of one extent, as its device knows it (an allocation of the driver's): made
/// and freed by the device's [`ExtentSource`], adopted and released by the device.
pub type ExtentMem = Box<dyn std::any::Any + Send>;

/// What makes and frees extents: the driver, on the memory thread.
pub trait ExtentSource: Send {
    /// Device memory of `len` bytes, cleared.
    fn make(&mut self, len: u64) -> Result<ExtentMem, String>;
    /// Frees memory [`ExtentSource::make`] gave.
    fn unmake(&mut self, mem: ExtentMem);
    /// The card's free and total memory now, if the driver says.
    fn mem_bytes(&mut self) -> Option<(u64, u64)>;
}

/// The hub's setup of its extents: what the arenas were sized with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtentSetup {
    /// `[tuning.gpu]`.
    pub plan: ExtentPlan,
    /// How many extents there are, mapped or not.
    pub cap: usize,
    /// Bytes of pinned host memory per extent.
    pub slab_len: u64,
    /// Bytes of the card that stay free.
    pub floor: u64,
}

enum Req {
    Make,
    Unmake(ExtentMem),
    /// Something to do off the tick thread (a write of the state file).
    Job(Box<dyn FnOnce() + Send>),
}

/// The card's memory as the memory thread last read it: free and total bytes (`u64::MAX`:
/// not read, or the driver does not say); and the other way, what the decoders' ledger
/// counts as promised, bytes, as the hub last published it.
#[derive(Debug)]
struct CardMemory {
    free: AtomicU64,
    total: AtomicU64,
    promised: AtomicU64,
}

/// How often the memory thread reads the card's memory.
const READ_EVERY: Duration = Duration::from_secs(1);

enum Rep {
    Made(ExtentMem),
    Refused(String),
}

/// Bytes of the card that stay free whatever is granted: the floor of the card's one
/// account (SPEC §13.4), for an extent the server takes and for a decoder let onto the card
/// alike. It is what the driver takes for itself and what a decoder takes beyond its
/// promise. What decoders that are starting have yet to take is not in it: that is the
/// account's promises, which an extent is granted beside.
pub const FREE_FLOOR: u64 = 512 << 20;

/// How long an extent more than `spare_extents` holds nothing before it is given back, 27
/// MHz ticks: longer than a switch, so that the extent a session left is there for the next.
const GIVE_BACK_AFTER: u64 = 30 * HZ;
/// How long after a refusal the driver is asked again, 27 MHz ticks.
const ASK_AGAIN_AFTER: u64 = HZ;
/// How long the start waits for one extent.
const START_WAIT: Duration = Duration::from_secs(20);

/// Counters of the hub's extents.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemoryStats {
    /// Extents taken from the driver.
    pub made: u64,
    /// Extents given back.
    pub given_back: u64,
    /// Requests the budget or the driver refused.
    pub refused: u64,
}

/// The hub's side of the extents.
pub struct Memory {
    setup: ExtentSetup,
    tx: Sender<Req>,
    rx: Receiver<Rep>,
    card: Arc<CardMemory>,
    /// A request is with the memory thread.
    pending: bool,
    /// Not before this time is the driver asked again.
    ask_at: u64,
    /// Not before this time is a refusal logged again.
    warn_at: u64,
    /// The last request was refused.
    starved: bool,
    /// Since when more extents than wanted hold nothing.
    idle_since: Option<u64>,
    /// A switch waits for room: one more extent than `spare` is wanted until it is there.
    wanted: bool,
    stats: MemoryStats,
}

impl std::fmt::Debug for Memory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Memory")
            .field("setup", &self.setup)
            .field("pending", &self.pending)
            .field("stats", &self.stats)
            .finish()
    }
}

/// The memory thread: one request at a time, each answered.
fn serve(
    mut src: Box<dyn ExtentSource>,
    (len, floor): (u64, u64),
    card: &CardMemory,
    rx: &Receiver<Req>,
    tx: &Sender<Rep>,
) {
    let read = |src: &mut Box<dyn ExtentSource>| {
        let (free, total) = src.mem_bytes().unwrap_or((u64::MAX, u64::MAX));
        card.free.store(free, Ordering::Relaxed);
        card.total.store(total, Ordering::Relaxed);
    };
    read(&mut src);
    loop {
        let req = match rx.recv_timeout(READ_EVERY) {
            Ok(r) => r,
            Err(RecvTimeoutError::Timeout) => {
                read(&mut src);
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => return,
        };
        match req {
            Req::Job(f) => f(),
            Req::Make => {
                // The card's one account, as it is now: the floor, and what the decoders'
                // ledger has promised. (Nothing here is a promise: the extent is taken at
                // once, and is in the next read of the free memory.)
                let mut b = Budget {
                    floor,
                    promised: card.promised.load(Ordering::Relaxed),
                };
                let granted = match src.mem_bytes() {
                    Some((free, _)) if !b.grant(free, len, false) => Err(format!(
                        "the card has {} MiB free: not {} MiB for an extent beside the {} MiB \
                         promised to decoders and the {} MiB that stay free",
                        free >> 20,
                        len >> 20,
                        b.promised >> 20,
                        floor >> 20
                    )),
                    _ => Ok(()),
                };
                let rep = match granted.and_then(|()| src.make(len)) {
                    Ok(mem) => Rep::Made(mem),
                    Err(e) => Rep::Refused(e),
                };
                if tx.send(rep).is_err() {
                    return;
                }
                read(&mut src);
            }
            Req::Unmake(mem) => {
                src.unmake(mem);
                read(&mut src);
            }
        }
    }
}

impl Memory {
    /// Sets the extents up on the engine's device and encoder and starts the memory thread.
    /// `None`: the device has no extents (the encoder then lays batches out in its arenas).
    pub fn start<D: SurfaceDevice>(
        eng: &mut Engine<D>,
        setup: ExtentSetup,
    ) -> Result<Option<Memory>, String> {
        let Some(src) = eng.dev_mut().extent_source() else {
            return Ok(None);
        };
        let range: DevBuf = eng
            .dev_mut()
            .set_extents(setup.plan.bytes, setup.cap)
            .ok_or("the device makes no extents")?;
        eng.enc_mut()
            .set_extents(ExtentSpec {
                device: range,
                ext_len: setup.plan.bytes,
                slab_len: setup.slab_len,
                cap: setup.cap,
            })
            .map_err(|e| format!("extents: {e}"))?;
        eng.enc_mut().set_move_budget(setup.plan.move_bytes);
        let (tx, thread_rx) = channel();
        let (thread_tx, rx) = channel();
        let (len, floor) = (setup.plan.bytes, setup.floor);
        let card = Arc::new(CardMemory {
            free: AtomicU64::new(u64::MAX),
            total: AtomicU64::new(u64::MAX),
            promised: AtomicU64::new(0),
        });
        let seen = card.clone();
        std::thread::Builder::new()
            .name("video-memory".into())
            .spawn(move || serve(src, (len, floor), &seen, &thread_rx, &thread_tx))
            .map_err(|e| format!("memory thread: {e}"))?;
        Ok(Some(Memory {
            setup,
            tx,
            rx,
            card,
            pending: false,
            ask_at: 0,
            warn_at: 0,
            starved: false,
            idle_since: None,
            wanted: false,
            stats: MemoryStats::default(),
        }))
    }

    /// The counters.
    pub fn stats(&self) -> MemoryStats {
        self.stats
    }

    /// The card's free and total memory as the memory thread last read them (about once a
    /// second, and after every extent it took or freed). `None`: the driver does not say.
    pub fn card(&self) -> Option<(u64, u64)> {
        let (free, total) = (
            self.card.free.load(Ordering::Relaxed),
            self.card.total.load(Ordering::Relaxed),
        );
        (free != u64::MAX && total != u64::MAX).then_some((free, total))
    }

    /// What the decoders' ledger counts as promised now (`admit::Decoders::promised`): an
    /// extent is granted only beside it. The hub says so whenever it changes.
    pub fn set_promised(&self, bytes: u64) {
        self.card.promised.store(bytes, Ordering::Relaxed);
    }

    /// Bytes of one extent.
    pub fn extent_bytes(&self) -> u64 {
        self.setup.plan.bytes
    }

    /// Has the memory thread do `f` (a write of the state file: nothing for the tick thread).
    pub fn job(&self, f: impl FnOnce() + Send + 'static) {
        let _ = self.tx.send(Req::Job(Box::new(f)));
    }

    /// Has the device and the encoder take an extent the thread made. `false`: no extent is
    /// unmapped (the memory goes back).
    fn adopt<D: SurfaceDevice>(&mut self, eng: &mut Engine<D>, mem: ExtentMem) -> bool {
        let Some(k) = eng.enc().unmapped_extent() else {
            let _ = self.tx.send(Req::Unmake(mem));
            return false;
        };
        if let Err(mem) = eng.dev_mut().extent_adopt(k, mem) {
            let _ = self.tx.send(Req::Unmake(mem));
            return false;
        }
        if !eng.enc_mut().extent_map(k) {
            if let Some(mem) = eng.dev_mut().extent_release(k) {
                let _ = self.tx.send(Req::Unmake(mem));
            }
            return false;
        }
        self.stats.made += 1;
        true
    }

    /// Before the first tick: room for a session of `c`, waiting for the driver if an extent
    /// must be made. `Err`: there is none to be had.
    pub fn room_now<D: SurfaceDevice>(
        &mut self,
        eng: &mut Engine<D>,
        c: &SessionConfig,
    ) -> Result<(), String> {
        while !eng.enc().has_room(c) {
            self.make_now(eng)?;
        }
        Ok(())
    }

    /// Before the first tick: a mapped extent that holds nothing (for the picture
    /// converter, which takes it whole).
    pub fn spare_now<D: SurfaceDevice>(&mut self, eng: &mut Engine<D>) -> Result<(), String> {
        while eng.enc().extent_stats().is_some_and(|s| s.spare == 0) {
            self.make_now(eng)?;
        }
        Ok(())
    }

    /// Before the first tick: the extents `[tuning.gpu] extents_at_start` asks for.
    pub fn at_start<D: SurfaceDevice>(&mut self, eng: &mut Engine<D>) -> Result<(), String> {
        let want = (self.setup.plan.at_start as usize).min(self.setup.cap);
        while eng.enc().extent_stats().is_some_and(|s| s.mapped < want) {
            self.make_now(eng)?;
        }
        Ok(())
    }

    fn make_now<D: SurfaceDevice>(&mut self, eng: &mut Engine<D>) -> Result<(), String> {
        if eng.enc().unmapped_extent().is_none() {
            return Err(format!(
                "all {} extents are in use ([tuning.gpu] max_extents)",
                self.setup.cap
            ));
        }
        if !self.pending {
            self.tx
                .send(Req::Make)
                .map_err(|_| "the memory thread is gone")?;
        }
        self.pending = false;
        match self.rx.recv_timeout(START_WAIT) {
            Ok(Rep::Made(mem)) => {
                if self.adopt(eng, mem) {
                    Ok(())
                } else {
                    Err("the device did not take an extent".to_owned())
                }
            }
            Ok(Rep::Refused(e)) => Err(e),
            Err(_) => Err("no answer from the memory thread".to_owned()),
        }
    }

    /// Once a tick, between ticks: takes what the memory thread has ready, asks for an
    /// extent when fewer than wanted hold nothing, gives one back when more have for a while.
    /// Never waits.
    pub fn poll<D: SurfaceDevice>(&mut self, eng: &mut Engine<D>, now: u64) {
        match self.rx.try_recv() {
            Ok(Rep::Made(mem)) => {
                self.pending = false;
                self.starved = false;
                self.adopt(eng, mem);
            }
            Ok(Rep::Refused(e)) => {
                self.pending = false;
                self.starved = true;
                self.stats.refused += 1;
                self.ask_at = now + ASK_AGAIN_AFTER;
                // (said once in a while: it is asked again every second)
                if self.wanted && now >= self.warn_at {
                    self.warn_at = now + GIVE_BACK_AFTER;
                    tracing::warn!("no extent for the session that waits for one: {e}");
                }
            }
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => {}
        }
        let Some(st) = eng.enc().extent_stats() else {
            return;
        };
        let want = self.setup.plan.spare as usize + usize::from(self.wanted);
        if st.spare > self.setup.plan.spare as usize {
            self.wanted = false;
        }
        self.starved &= self.wanted;
        if st.spare < want {
            self.idle_since = None;
            if !self.pending && now >= self.ask_at && st.mapped < st.cap {
                self.pending = self.tx.send(Req::Make).is_ok();
            }
            return;
        }
        // more than wanted hold nothing: the highest goes back after a while
        let floor = self.setup.plan.at_start as usize;
        if st.spare <= want || st.mapped <= floor || self.pending {
            self.idle_since = None;
            return;
        }
        let since = *self.idle_since.get_or_insert(now);
        if now.saturating_sub(since) < GIVE_BACK_AFTER {
            return;
        }
        let Some(k) = eng.enc().spare_extent() else {
            return;
        };
        if !eng.enc_mut().extent_unmap(k) {
            return;
        }
        match eng.dev_mut().extent_release(k) {
            Some(mem) => {
                let _ = self.tx.send(Req::Unmake(mem));
                self.stats.given_back += 1;
                self.idle_since = None;
            }
            // (a plan is in flight: the extent stays, and is given back at a later tick)
            None => {
                eng.enc_mut().extent_map(k);
            }
        }
    }

    /// A session waits for an extent and the driver had no room for it when last asked:
    /// something must give (`admit::Decoders::evict`).
    pub fn starved(&self) -> bool {
        self.wanted && self.starved
    }

    /// A session was refused for memory: one more extent is wanted.
    pub fn want(&mut self) {
        self.wanted = true;
    }

    /// Whether a session of `c` may be opened now. `must`: the program must have it (its
    /// start, a step down, a reload's switch): then whenever the encoder can place it.
    /// Otherwise (a step up, a raster followed) only when placing it takes no extent, or
    /// leaves `spare_extents` that hold nothing. A session that may not be opened is waited
    /// for: an extent is asked for.
    pub fn may_open<D: SurfaceDevice>(
        &mut self,
        eng: &Engine<D>,
        c: &SessionConfig,
        must: bool,
    ) -> bool {
        let enc = eng.enc();
        let spare = enc.extent_stats().map_or(0, |s| s.spare);
        let ok = enc.has_slot(c)
            || (enc.has_room(c) && (must || spare > self.setup.plan.spare as usize));
        if !ok {
            self.wanted = true;
        }
        ok
    }
}

#[cfg(test)]
mod tests {
    use tb_device::ArenaSizes;
    use tb_device_ref::RefDevice;
    use tb_m2v_encoder::EncoderOptions;
    use tb_m2v_encoder::layout::BatchLayout;

    use super::*;

    const CAP: usize = 4;

    fn format() -> SessionConfig {
        SessionConfig {
            w: 64,
            h: 48,
            gop: 6,
            m: 3,
            max_bitrate: 400_000,
            vbv_bits: 196_608,
            bitrate: 400_000,
            profile: tb_m2v_encoder::Profile::H262,
            ..SessionConfig::default()
        }
    }

    /// An engine on the reference device with extents of three sessions of [`format`] each.
    fn rig(spare: u32) -> (Engine<RefDevice>, Memory) {
        let opt = EncoderOptions::default();
        let lay = |n| BatchLayout::new(&format(), n, false).unwrap();
        let bytes = ((lay(3).dev_bytes + lay(4).dev_bytes) / 2).div_ceil(4096) * 4096;
        let slab_len = 4 * lay(4).host_bytes;
        let dev = RefDevice::new(ArenaSizes {
            device: 1 << 20,
            host: (1 << 20) + CAP as u64 * slab_len,
        })
        .unwrap();
        let mut eng = Engine::new(dev, opt, 5.0);
        let setup = ExtentSetup {
            plan: ExtentPlan {
                bytes,
                max: CAP as u32,
                spare,
                at_start: 0,
                move_bytes: 1 << 30,
            },
            cap: CAP,
            slab_len,
            floor: FREE_FLOOR,
        };
        let mem = Memory::start(&mut eng, setup).unwrap().unwrap();
        (eng, mem)
    }

    /// Polls until the memory thread's answer has been taken (it answers within moments).
    fn settle(mem: &mut Memory, eng: &mut Engine<RefDevice>, now: u64) {
        for _ in 0..2000 {
            mem.poll(eng, now);
            if !mem.pending {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("the memory thread does not answer");
    }

    #[test]
    fn extents_are_taken_as_sessions_need_them_and_given_back() {
        let (mut eng, mut mem) = rig(1);
        let c = format();
        let mapped = |eng: &Engine<RefDevice>| eng.enc().extent_stats().unwrap().mapped;
        let spare = |eng: &Engine<RefDevice>| eng.enc().extent_stats().unwrap().spare;
        // at start: an extent is made for the first session, and the hub waits for it
        assert!(!eng.enc().has_room(&c));
        mem.room_now(&mut eng, &c).unwrap();
        assert_eq!((mapped(&eng), mem.stats().made), (1, 1));
        let first = eng.enc_mut().open(&c).unwrap();
        // on air: the spare one is asked for and taken when it is ready, without a wait
        mem.poll(&mut eng, 0);
        settle(&mut mem, &mut eng, 0);
        assert_eq!((mapped(&eng), spare(&eng)), (2, 1));
        // a session that takes no extent may always be opened
        assert!(mem.may_open(&eng, &c, false));
        let more = [
            eng.enc_mut().open(&c).unwrap(),
            eng.enc_mut().open(&c).unwrap(),
        ];
        // the next takes the spare extent: one the program must have may, one it could do
        // without may not, and another extent is asked for
        assert!(mem.may_open(&eng, &c, true));
        assert!(!mem.may_open(&eng, &c, false));
        mem.poll(&mut eng, 1);
        settle(&mut mem, &mut eng, 1);
        assert_eq!((mapped(&eng), spare(&eng)), (3, 2));
        assert!(mem.may_open(&eng, &c, false));
        // nobody took it: after a while the extent more than the spare goes back
        mem.poll(&mut eng, 2);
        mem.poll(&mut eng, 2 + GIVE_BACK_AFTER - 1);
        assert_eq!((mapped(&eng), mem.stats().given_back), (3, 0));
        mem.poll(&mut eng, 2 + GIVE_BACK_AFTER);
        assert_eq!(
            (mapped(&eng), spare(&eng), mem.stats().given_back),
            (2, 1, 1)
        );
        // and when the sessions are gone, the one they were in is the spare; the other goes
        for s in [first, more[0], more[1]] {
            eng.enc_mut().close(s).unwrap();
            eng.enc_mut().release(s).unwrap();
        }
        let t = 10 * GIVE_BACK_AFTER;
        mem.poll(&mut eng, t);
        mem.poll(&mut eng, t + GIVE_BACK_AFTER);
        assert_eq!(
            (mapped(&eng), spare(&eng), mem.stats().given_back),
            (1, 1, 2)
        );
        assert_eq!(mem.stats().made, 3);
    }

    /// When every extent is in use, the start says so with the setting's name; on air the
    /// session is not opened and nothing waits.
    #[test]
    fn no_extent_left_is_an_answer_not_a_wait() {
        let (mut eng, mut mem) = rig(0);
        let c = format();
        for _ in 0..3 * CAP {
            mem.room_now(&mut eng, &c).unwrap();
            eng.enc_mut().open(&c).unwrap();
        }
        let e = mem.room_now(&mut eng, &c).unwrap_err();
        assert!(e.contains("max_extents"), "{e}");
        assert!(!mem.may_open(&eng, &c, true));
        mem.poll(&mut eng, 0);
        assert!(!mem.pending);
    }

    /// FOUND by the contracts written from SPEC alone (`tb_pool::blind::one_account`; seen
    /// on reading `serve`), fixed 2026-12-02. SPEC §13.4, objective 7, "One account": "the
    /// budget grants only what the free memory read holds beside every promise and the
    /// floor". There were two budgets: the memory thread's own, which had the floor and no
    /// promise ever, and the decoders' (`admit`); an extent was granted out of the bytes
    /// promised to decoders that were still starting. Now the memory thread grants by the
    /// promises the ledger holds, as the hub publishes them.
    #[test]
    fn an_extent_is_not_granted_from_what_is_promised_to_decoders() {
        const MIB: u64 = 1 << 20;
        struct Card(u64);
        impl ExtentSource for Card {
            fn make(&mut self, _len: u64) -> Result<ExtentMem, String> {
                Ok(Box::new(()))
            }
            fn unmake(&mut self, _mem: ExtentMem) {}
            fn mem_bytes(&mut self) -> Option<(u64, u64)> {
                Some((self.0, 16_380 * MIB))
            }
        }
        // four decoders are let on at the start, 144 MiB promised to each, with regions
        // of 64 MiB (which are not promises: the server makes them at once); the regions
        // are made, the decoders have not opened yet
        let mut d = crate::admit::Decoders::new(FREE_FLOOR, 144 * MIB, &Default::default());
        let free0 = FREE_FLOOR + 4 * 208 * MIB;
        let (on, region) = d.start(0, free0, 4, 64 * MIB, crate::admit::Ticks(0));
        assert!(on.iter().all(|x| *x) && region == 64 * MIB);
        let free = free0 - 4 * region;
        let to_decoders = d.promised();
        assert_eq!(to_decoders, 4 * 144 * MIB);
        assert_eq!(free, FREE_FLOOR + to_decoders);
        // the one budget of the card does not hold an extent beside them
        let mut one = Budget {
            floor: FREE_FLOOR,
            promised: to_decoders,
        };
        assert!(!one.grant(free, 256 * MIB, false));
        // the memory thread, asked for one
        let (tx, thread_rx) = channel();
        let (thread_tx, rx) = channel();
        // (as the hub publishes them: `Memory::set_promised`)
        let card = Arc::new(CardMemory {
            free: AtomicU64::new(u64::MAX),
            total: AtomicU64::new(u64::MAX),
            promised: AtomicU64::new(to_decoders),
        });
        let seen = card.clone();
        let t = std::thread::spawn(move || {
            serve(
                Box::new(Card(free)),
                (256 * MIB, FREE_FLOOR),
                &seen,
                &thread_rx,
                &thread_tx,
            );
        });
        tx.send(Req::Make).unwrap();
        let rep = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(tx);
        t.join().unwrap();
        assert!(
            matches!(rep, Rep::Refused(_)),
            "an extent was made of memory promised to decoders"
        );
        // and with nothing promised, the same free memory holds one
        let (tx, thread_rx) = channel();
        let (thread_tx, rx) = channel();
        card.promised.store(0, Ordering::Relaxed);
        let seen = card.clone();
        let t = std::thread::spawn(move || {
            serve(
                Box::new(Card(free)),
                (256 * MIB, FREE_FLOOR),
                &seen,
                &thread_rx,
                &thread_tx,
            );
        });
        tx.send(Req::Make).unwrap();
        let rep = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(tx);
        t.join().unwrap();
        assert!(matches!(rep, Rep::Made(_)));
    }
}
