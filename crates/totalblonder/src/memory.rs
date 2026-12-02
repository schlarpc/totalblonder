//! The encoder's memory on the card, taken and given back at run time (SPEC §13.4).
//!
//! The encoder lays its batches out in **extents**: equal blocks of device memory, each a
//! driver allocation of its own. Which extent holds what, and which sessions are moved
//! together, is the encoder's (`tb_m2v_encoder`, by `tb_pool::extents`). This module is the
//! part with a driver in it:
//!
//! - a **memory thread** owns the driver calls: it allocates and clears an extent, frees
//!   one, and reads the card's free memory. It grants an allocation by the budget
//!   (`tb_pool::budget::Budget`): only when the free memory holds the extent and the floor
//!   that stays free;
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

use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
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
    /// The card's free memory now, if the driver says.
    fn free_bytes(&mut self) -> Option<u64>;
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
}

enum Rep {
    Made(ExtentMem),
    Refused(String),
}

/// Bytes of the card the server leaves free when it takes an extent: what the driver and the
/// decoders that are starting take meanwhile. (The decoders' admission by the same budget is
/// not built yet, SPEC §13.4: until it is, this is the whole of the margin between the two.)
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
    /// A request is with the memory thread.
    pending: bool,
    /// Not before this time is the driver asked again.
    ask_at: u64,
    /// Not before this time is a refusal logged again.
    warn_at: u64,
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
    len: u64,
    floor: u64,
    rx: &Receiver<Req>,
    tx: &Sender<Rep>,
) {
    let budget = Budget::new(floor);
    for req in rx {
        match req {
            Req::Make => {
                // (a copy: nothing here is a promise, the extent is taken at once)
                let mut b = budget;
                let granted = match src.free_bytes() {
                    Some(free) if !b.grant(free, len, false) => Err(format!(
                        "the card has {} MiB free: not {} MiB for an extent beside the {} MiB \
                         that stay free",
                        free >> 20,
                        len >> 20,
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
            }
            Req::Unmake(mem) => src.unmake(mem),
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
        std::thread::Builder::new()
            .name("video-memory".into())
            .spawn(move || serve(src, len, floor, &thread_rx, &thread_tx))
            .map_err(|e| format!("memory thread: {e}"))?;
        Ok(Some(Memory {
            setup,
            tx,
            rx,
            pending: false,
            ask_at: 0,
            warn_at: 0,
            idle_since: None,
            wanted: false,
            stats: MemoryStats::default(),
        }))
    }

    /// The counters.
    pub fn stats(&self) -> MemoryStats {
        self.stats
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
                self.adopt(eng, mem);
            }
            Ok(Rep::Refused(e)) => {
                self.pending = false;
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
