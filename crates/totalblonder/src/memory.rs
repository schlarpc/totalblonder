//! The encoder's memory on the card, taken and given back at run time (SPEC §13.4).
//!
//! The encoder lays its batches out in **extents**: equal blocks of device memory, each a
//! driver allocation of its own. Which extent holds what, and which sessions are moved
//! together, is the encoder's (`tb_m2v_encoder`, by `tb_pool::extents`). This module is the
//! part with a driver in it:
//!
//! - a **memory thread** owns the driver calls: it allocates and clears an extent, frees
//!   one, and reads the card's free memory. With an extent it page-locks the extent's slab
//!   of the host arena, where that arena is address space until it is used
//!   (`tb_device_gpu::GpuDevice::new_lazy`), and with the extent the slab's lock ends and
//!   its pages go back to the system: so an extent that is not mapped costs no host memory
//!   either, and there is no number of extents to set at start. It grants an allocation by
//!   the card's one account (`tb_pool::budget::Budget`, SPEC §13.4, objective 7): only when
//!   the free memory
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
    /// Page-locks a range of the device's host arena (`SurfaceDevice::host_range`) that
    /// comes into use. `Err`: not locked; the range works all the same, more slowly.
    fn pin(&mut self, _r: &HostRange) -> Result<(), String> {
        Ok(())
    }
    /// A range goes out of use: its lock (`locked`: [`ExtentSource::pin`] took it) ends and
    /// its pages go back to the system. Nothing reads or writes the range from when the hub
    /// hands it over until it is locked again.
    fn unpin(&mut self, _r: &HostRange, _locked: bool) {}
    /// A handle by which a decoder worker opens memory [`ExtentSource::make`] gave (a
    /// picture region). `None`: this device does not export.
    fn export(&mut self, _mem: &ExtentMem) -> Option<Result<RegionKey, String>> {
        None
    }
}

/// What a decoder worker opens a picture region with (a CUDA IPC handle).
pub type RegionKey = [u8; tb_device_gpu::IPC_HANDLE_BYTES];

/// The memory thread's answer about a picture region (SPEC §13.4, "Picture regions on
/// air"). Each comes when a read of the card's free memory taken after the driver's call is
/// in ([`Memory::card`]).
pub enum RegionRep {
    /// Region `id` is made, cleared and exported.
    Made {
        /// The region's name in the table (`tb_pool::regions::RegionId`).
        id: u32,
        /// Its memory, for the hub's device to take.
        mem: ExtentMem,
        /// What the worker opens it with.
        key: RegionKey,
    },
    /// The driver did not make or export region `id`.
    Refused {
        /// The region's name.
        id: u32,
        /// Why.
        why: String,
    },
    /// Region `id` is freed.
    Gone {
        /// The region's name.
        id: u32,
    },
}

/// Pages of the hub's host arena that are locked when they come into use and given back
/// when they go out of use: an extent's host slab, an H.264 program's picture.
pub use tb_device_gpu::HostRange;

/// A range of host memory in use, and whether its lock was taken.
type Pinned = Option<(HostRange, bool)>;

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
    /// Extent `k`: its device memory, and its host slab locked.
    Make { k: usize, slab: Option<HostRange> },
    /// An extent's device memory is freed and its host slab given back.
    Unmake { mem: ExtentMem, slab: Pinned },
    /// A range of host memory comes into use (an H.264 program's picture): locked.
    Pin { tag: u64, r: HostRange },
    /// A range of host memory has gone out of use: unlocked, its pages back to the system.
    Unpin { r: HostRange, locked: bool },
    /// Something to do off the tick thread (a write of the state file).
    Job(Box<dyn FnOnce() + Send>),
    /// A picture region of `len` bytes: made, cleared, exported.
    Region { id: u32, len: u64 },
    /// A picture region goes back to the driver.
    RegionBack { id: u32, mem: ExtentMem },
}

/// The card's memory as the memory thread last read it: free and total bytes (`u64::MAX`:
/// not read, or the driver does not say); and the other way, what the decoders' ledger
/// counts as promised, bytes, as the hub last published it.
#[derive(Debug)]
struct CardMemory {
    free: AtomicU64,
    total: AtomicU64,
    promised: AtomicU64,
    /// Until when the hub submits no plan, nanoseconds since `since`: the time between a
    /// tick's end and the next tick's wake, which the hub publishes ([`Memory::quiet`]).
    /// [`BUSY`]: a tick is at work. [`IDLE`]: the hub is not ticking (before its first tick,
    /// an offline run).
    quiet_until: AtomicU64,
    since: std::time::Instant,
}

/// [`CardMemory::quiet_until`]: a tick is at work.
const BUSY: u64 = 0;
/// [`CardMemory::quiet_until`]: no tick is due.
const IDLE: u64 = u64::MAX;

/// What a call of the driver for memory needs of the time between two ticks, when nothing
/// was measured yet: an extent's allocation with its clear (3.7 ms beside the encoder on the
/// plant's card, 4.7 ms at most), a lock of host memory that has its pages (0.8 ms, 2.3 ms
/// at most), a free (1.3 ms).
const NEED_MAKE: Duration = Duration::from_micros(4500);
const NEED_LOCK: Duration = Duration::from_micros(2000);
const NEED_FREE: Duration = Duration::from_micros(2000);
/// How long the memory thread waits for a time between ticks that holds its call before it
/// makes the call all the same (a hub whose ticks leave no such time).
const PATIENCE: Duration = Duration::from_millis(400);

impl CardMemory {
    /// Waits for a time between two ticks that holds a call of `need`, and returns `true`;
    /// `false` when none came within [`PATIENCE`] (the call is made beside a tick).
    ///
    /// Why: a call of the driver for memory holds up the plans the hub submits while it
    /// runs (an allocation of 256 MiB made a tick of 10.0 ms one of up to 16.4 ms, a lock of
    /// 26 MiB one of up to 20.2 ms: nixark, RTX 2000 Ada, 2026-12-04). Made when no plan is
    /// submitted, it holds up nothing.
    fn window(&self, need: Duration) -> bool {
        let began = std::time::Instant::now();
        loop {
            let q = self.quiet_until.load(Ordering::Acquire);
            let now = self.since.elapsed().as_nanos() as u64;
            if q == IDLE || (q != BUSY && now.saturating_add(need.as_nanos() as u64) <= q) {
                return true;
            }
            if began.elapsed() >= PATIENCE {
                return false;
            }
            std::thread::sleep(Duration::from_micros(200));
        }
    }
}

/// How often the memory thread reads the card's memory.
const READ_EVERY: Duration = Duration::from_secs(1);

/// When a decoder worker last started or ended, milliseconds since [`CALM_FROM`] (0: never).
/// While a worker's process makes its context on the card, or the driver takes one down, a
/// call of the driver for memory takes tens of milliseconds where it takes a fraction of
/// one, and the hub's plans wait for it: on nixark (RTX 2000 Ada) the free of a 64 MiB
/// region took 40 and 81 ms in the second in which three workers were killed (0.25 ms a
/// second before), and the ticks beside it waited 26 and 78 ms to submit (STATUS §1.6w).
static CONTEXT_EVENT_MS: AtomicU64 = AtomicU64::new(0);
static CALM_FROM: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// How long after a worker's start or end the memory thread makes or frees no picture
/// region.
const CALM_AFTER: Duration = Duration::from_millis(1500);
/// How long a region's making waits for that at most (its input's pictures come through
/// host memory meanwhile), and a region's free (nothing waits for a free).
const CALM_WAIT_MAKE: Duration = Duration::from_secs(3);
const CALM_WAIT_FREE: Duration = Duration::from_secs(15);

/// A decoder worker has started or ended (said by its decoder thread).
pub fn card_context_event() {
    let ms = CALM_FROM
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64;
    CONTEXT_EVENT_MS.store(ms.max(1), Ordering::Relaxed);
}

/// Waits until no worker has started or ended for [`CALM_AFTER`], `most` at most. `false`:
/// that time did not come.
fn calm(most: Duration) -> bool {
    let began = std::time::Instant::now();
    loop {
        let last = CONTEXT_EVENT_MS.load(Ordering::Relaxed);
        let now = CALM_FROM
            .get_or_init(std::time::Instant::now)
            .elapsed()
            .as_millis() as u64;
        if last == 0 || now.saturating_sub(last) >= CALM_AFTER.as_millis() as u64 {
            return true;
        }
        if began.elapsed() >= most {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

enum Rep {
    Made {
        k: usize,
        mem: ExtentMem,
        slab: Pinned,
    },
    Refused(String),
    /// The answer to [`Req::Pin`]: the range, and whether its lock was taken.
    Pinned {
        tag: u64,
        r: HostRange,
        locked: bool,
    },
    /// About a picture region.
    Region(RegionRep),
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
    /// The host slab of each mapped extent, where slabs are locked by range, and whether its
    /// lock was taken.
    slabs: Vec<Pinned>,
    /// A slab that could not be locked was said so.
    unlocked_said: bool,
    /// The answers to [`Memory::pin`] nobody has taken yet: the tag, the range, whether its
    /// lock was taken.
    pins: Vec<(u64, HostRange, bool)>,
    /// An extent's answer that came while a lock's was waited for: taken by the next poll.
    held: Vec<Rep>,
    /// The answers about picture regions nobody has taken yet, in their order.
    regions: Vec<RegionRep>,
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
            // A picture region (the hub's table granted it: its bytes are promised, and no
            // budget is asked here). Between two ticks, as an extent; and the free memory is
            // read before the answer goes, so that whoever has the answer has a read that
            // shows the region.
            Req::Region { id, len } => {
                calm(CALM_WAIT_MAKE);
                let in_window = card.window(NEED_MAKE);
                let began = std::time::Instant::now();
                let rep = match src.make(len) {
                    Ok(mem) => match src.export(&mem) {
                        Some(Ok(key)) => RegionRep::Made { id, mem, key },
                        Some(Err(why)) => {
                            src.unmake(mem);
                            RegionRep::Refused { id, why }
                        }
                        None => {
                            src.unmake(mem);
                            RegionRep::Refused {
                                id,
                                why: "this device exports no memory".to_owned(),
                            }
                        }
                    },
                    Err(why) => RegionRep::Refused { id, why },
                };
                tracing::info!(
                    region = id,
                    bytes = len,
                    make_us = began.elapsed().as_micros() as u64,
                    made = matches!(rep, RegionRep::Made { .. }),
                    between_ticks = in_window,
                    "picture region made"
                );
                read(&mut src);
                if tx.send(Rep::Region(rep)).is_err() {
                    return;
                }
            }
            Req::RegionBack { id, mem } => {
                calm(CALM_WAIT_FREE);
                let in_window = card.window(NEED_FREE);
                let began = std::time::Instant::now();
                src.unmake(mem);
                tracing::info!(
                    region = id,
                    free_us = began.elapsed().as_micros() as u64,
                    between_ticks = in_window,
                    "picture region given back"
                );
                read(&mut src);
                if tx.send(Rep::Region(RegionRep::Gone { id })).is_err() {
                    return;
                }
            }
            Req::Pin { tag, r } => {
                card.window(NEED_LOCK);
                let began = std::time::Instant::now();
                let locked = match src.pin(&r) {
                    Ok(()) => true,
                    Err(e) => {
                        tracing::debug!(tag, "host memory not locked: {e}");
                        false
                    }
                };
                tracing::debug!(
                    bytes = r.len(),
                    locked,
                    lock_us = began.elapsed().as_micros() as u64,
                    "host memory locked for a picture slot"
                );
                if tx.send(Rep::Pinned { tag, r, locked }).is_err() {
                    return;
                }
            }
            // (the hub hands a range over when nothing of its own uses it any more)
            Req::Unpin { r, locked } => {
                card.window(NEED_FREE);
                src.unpin(&r, locked);
            }
            Req::Make { k, slab } => {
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
                let in_window = card.window(NEED_MAKE);
                let began = std::time::Instant::now();
                let made = granted.and_then(|()| src.make(len));
                let make_us = began.elapsed().as_micros() as u64;
                let lock_window = slab.is_none() || made.is_err() || card.window(NEED_LOCK);
                let began = std::time::Instant::now();
                let rep = match made {
                    Ok(mem) => {
                        // (its host slab with it: locked for the copies of its sessions)
                        let slab = slab.map(|r| {
                            let locked = match src.pin(&r) {
                                Ok(()) => true,
                                Err(e) => {
                                    tracing::debug!(extent = k, "host slab not locked: {e}");
                                    false
                                }
                            };
                            (r, locked)
                        });
                        // (what the driver took for it, beside the encoder: SPEC §13.4)
                        tracing::info!(
                            extent = k,
                            make_us,
                            lock_us = began.elapsed().as_micros() as u64,
                            slab_locked = slab.as_ref().map(|s| s.1),
                            between_ticks = in_window && lock_window,
                            "extent made"
                        );
                        Rep::Made { k, mem, slab }
                    }
                    Err(e) => Rep::Refused(e),
                };
                if tx.send(rep).is_err() {
                    return;
                }
                read(&mut src);
            }
            Req::Unmake { mem, slab } => {
                card.window(NEED_FREE);
                let began = std::time::Instant::now();
                src.unmake(mem);
                let free_us = began.elapsed().as_micros() as u64;
                if slab.is_some() {
                    card.window(NEED_FREE);
                }
                // (the hub unmapped the extent when no plan was in flight, and lays nothing
                // out in its slab until the extent is made again, after this)
                if let Some((r, locked)) = slab {
                    src.unpin(&r, locked);
                }
                tracing::info!(
                    free_us,
                    unlock_us = began.elapsed().as_micros() as u64 - free_us,
                    "extent given back"
                );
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
        Self::start_with(eng, setup, src)
    }

    /// [`Memory::start`] with `src` as what makes the extents.
    pub(crate) fn start_with<D: SurfaceDevice>(
        eng: &mut Engine<D>,
        setup: ExtentSetup,
        src: Box<dyn ExtentSource>,
    ) -> Result<Option<Memory>, String> {
        let range: DevBuf = eng
            .dev_mut()
            .set_extents(setup.plan.bytes, setup.cap)
            .ok_or("the device makes no extents")?;
        // The slabs are the tail of the host arena (`video::hub_arena_sizes`): where the
        // arena is page-locked by range, the part that is locked slab by slab, as extents
        // come and go. (An arena whose tail is not free: the encoder places them.)
        let slabs = (setup.cap as u64)
            .checked_mul(setup.slab_len)
            .and_then(|n| eng.enc_mut().reserve_host_tail(n))
            .map(|b| b.off);
        eng.enc_mut()
            .set_extents(ExtentSpec {
                device: range,
                ext_len: setup.plan.bytes,
                slab_len: setup.slab_len,
                cap: setup.cap,
                slabs,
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
            quiet_until: AtomicU64::new(IDLE),
            since: std::time::Instant::now(),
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
            slabs: (0..setup.cap).map(|_| None).collect(),
            unlocked_said: false,
            pins: Vec::new(),
            held: Vec::new(),
            regions: Vec::new(),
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

    /// The hub submits no plan until `until` (a tick has ended and the next one wakes
    /// then): the memory thread makes its calls of the driver in such times, one that fits
    /// at a time. `None`: a tick is at work from now on.
    pub fn quiet(&self, until: Option<std::time::Instant>) {
        let v = match until {
            None => BUSY,
            Some(t) => {
                (t.saturating_duration_since(self.card.since).as_nanos() as u64).clamp(1, IDLE - 1)
            }
        };
        self.card.quiet_until.store(v, Ordering::Release);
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

    /// Asks the memory thread for the lowest extent that is not mapped: its device memory,
    /// and its host slab locked where slabs are locked by range. `false`: every extent is
    /// mapped, or the thread is gone.
    fn ask<D: SurfaceDevice>(&mut self, eng: &Engine<D>) -> bool {
        let Some(k) = eng.enc().unmapped_extent() else {
            return false;
        };
        let slab = eng
            .enc()
            .extent_slab(k)
            .and_then(|b| eng.dev().host_range(b));
        self.tx.send(Req::Make { k, slab }).is_ok()
    }

    /// Has the device and the encoder take extent `k` as the thread made it. `false`: it is
    /// not taken (the memory goes back).
    fn adopt<D: SurfaceDevice>(
        &mut self,
        eng: &mut Engine<D>,
        k: usize,
        mem: ExtentMem,
        slab: Pinned,
    ) -> bool {
        if let Err(mem) = eng.dev_mut().extent_adopt(k, mem) {
            let _ = self.tx.send(Req::Unmake { mem, slab });
            return false;
        }
        if !eng.enc_mut().extent_map(k) {
            if let Some(mem) = eng.dev_mut().extent_release(k) {
                let _ = self.tx.send(Req::Unmake { mem, slab });
            }
            return false;
        }
        if matches!(slab, Some((_, false))) && !self.unlocked_said {
            self.unlocked_said = true;
            tracing::warn!(
                extent = k,
                "an extent's host memory could not be page-locked: the copies of its \
                 sessions to and from the card are slower"
            );
        }
        if let Some(s) = self.slabs.get_mut(k) {
            *s = slab;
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

    /// Before the first tick: the extents the plan takes at start (`ExtentPlan::at_start`).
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
                "all {} extents are in use ({} MiB)",
                self.setup.cap,
                (self.setup.cap as u64 * self.setup.plan.bytes) >> 20
            ));
        }
        if !self.pending && !self.ask(eng) {
            return Err("the memory thread is gone".to_owned());
        }
        self.pending = false;
        loop {
            match self.rx.recv_timeout(START_WAIT) {
                Ok(Rep::Made { k, mem, slab }) => {
                    return if self.adopt(eng, k, mem, slab) {
                        Ok(())
                    } else {
                        Err("the device did not take an extent".to_owned())
                    };
                }
                Ok(Rep::Refused(e)) => return Err(e),
                // (an answer to a lock asked for meanwhile: kept for who asked)
                Ok(Rep::Pinned { tag, r, locked }) => self.pins.push((tag, r, locked)),
                Ok(Rep::Region(r)) => self.regions.push(r),
                Err(_) => return Err("no answer from the memory thread".to_owned()),
            }
        }
    }

    /// Asks the memory thread to lock `r`, a range of the host arena that comes into use
    /// (`SurfaceDevice::host_range`); `tag` names the answer ([`Memory::pinned`]). The range
    /// is not to be used before the answer. `false`: the thread is gone.
    pub fn pin(&mut self, tag: u64, r: HostRange) -> bool {
        self.tx.send(Req::Pin { tag, r }).is_ok()
    }

    /// The answer to [`Memory::pin`] of `tag`, if it has come: the range, to be handed
    /// back with [`Memory::unpin`], and whether its lock was taken (the range is used
    /// either way). Never waits.
    pub fn pinned(&mut self, tag: u64) -> Option<(HostRange, bool)> {
        while let Ok(rep) = self.rx.try_recv() {
            self.keep(rep);
        }
        let k = self.pins.iter().position(|p| p.0 == tag)?;
        let (_, r, locked) = self.pins.swap_remove(k);
        Some((r, locked))
    }

    /// [`Memory::pinned`], waiting for the memory thread: before the first tick, and in an
    /// offline run (whose time does not pass meanwhile). `None`: no answer.
    pub fn pinned_now(&mut self, tag: u64) -> Option<(HostRange, bool)> {
        let until = std::time::Instant::now() + START_WAIT;
        loop {
            if let Some(a) = self.pinned(tag) {
                return Some(a);
            }
            let left = until.saturating_duration_since(std::time::Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(rep) => self.keep(rep),
                Err(_) => return None,
            }
        }
    }

    /// A range goes out of use: the memory thread ends its lock (`locked`: it was taken) and
    /// gives its pages back to the system. Nothing of the hub's reads or writes the range
    /// from here until it is locked again, and no plan in flight names it.
    pub fn unpin(&mut self, r: HostRange, locked: bool) {
        let _ = self.tx.send(Req::Unpin { r, locked });
    }

    /// An answer of the memory thread taken outside [`Memory::poll`]: a lock's is kept for
    /// who asked; an extent's is kept for the next poll.
    fn keep(&mut self, rep: Rep) {
        match rep {
            Rep::Pinned { tag, r, locked } => self.pins.push((tag, r, locked)),
            Rep::Region(r) => self.regions.push(r),
            other => self.held.push(other),
        }
    }

    /// Asks the memory thread for picture region `id` of `len` bytes: made, cleared and
    /// exported between two ticks. The answer comes with [`Memory::take_regions`].
    pub fn region(&self, id: u32, len: u64) {
        let _ = self.tx.send(Req::Region { id, len });
    }

    /// Hands picture region `id` back to the driver (the hub's device has given it up and
    /// nothing reads it). The answer comes with [`Memory::take_regions`].
    pub fn region_back(&self, id: u32, mem: ExtentMem) {
        let _ = self.tx.send(Req::RegionBack { id, mem });
    }

    /// The memory thread's answers about picture regions since the last call, in their
    /// order (taken in by [`Memory::poll`]).
    pub fn take_regions(&mut self) -> Vec<RegionRep> {
        std::mem::take(&mut self.regions)
    }

    /// Once a tick, between ticks: takes what the memory thread has ready, asks for an
    /// extent when fewer than wanted hold nothing, gives one back when more have for a while.
    /// Never waits.
    pub fn poll<D: SurfaceDevice>(&mut self, eng: &mut Engine<D>, now: u64) {
        loop {
            let rep = match self.held.pop() {
                Some(r) => r,
                None => match self.rx.try_recv() {
                    Ok(r) => r,
                    Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
                },
            };
            match rep {
                Rep::Made { k, mem, slab } => {
                    self.pending = false;
                    self.starved = false;
                    self.adopt(eng, k, mem, slab);
                }
                Rep::Refused(e) => {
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
                Rep::Pinned { tag, r, locked } => self.pins.push((tag, r, locked)),
                Rep::Region(r) => self.regions.push(r),
            }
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
                self.pending = self.ask(eng);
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
                let slab = self.slabs.get_mut(k).and_then(Option::take);
                let _ = self.tx.send(Req::Unmake { mem, slab });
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

/// For the tests of what locks ranges: a source of extents that records every lock taken
/// and every range given back.
#[cfg(test)]
pub(crate) mod testing {
    use super::{ExtentMem, ExtentSource, HostRange};
    use std::sync::{Arc, Mutex};

    /// What the source saw: each lock taken (the range's address and bytes) and each range
    /// given back (and whether it was said to be locked).
    #[derive(Debug, Default)]
    pub(crate) struct Seen {
        pub(crate) pins: Vec<(usize, u64)>,
        pub(crate) unpins: Vec<(usize, u64, bool)>,
        /// The lock asked for as the so-manieth (from 1) is refused.
        pub(crate) refuse: Option<usize>,
    }

    pub(crate) struct Pinning(pub(crate) Arc<Mutex<Seen>>);
    impl ExtentSource for Pinning {
        fn make(&mut self, _len: u64) -> Result<ExtentMem, String> {
            Ok(Box::new(()))
        }
        fn unmake(&mut self, _mem: ExtentMem) {}
        fn mem_bytes(&mut self) -> Option<(u64, u64)> {
            None
        }
        fn pin(&mut self, r: &HostRange) -> Result<(), String> {
            let mut s = self.0.lock().unwrap();
            s.pins.push((r.addr(), r.len()));
            if s.refuse == Some(s.pins.len()) {
                return Err("refused".to_owned());
            }
            Ok(())
        }
        fn unpin(&mut self, r: &HostRange, locked: bool) {
            self.0
                .lock()
                .unwrap()
                .unpins
                .push((r.addr(), r.len(), locked));
        }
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

    /// When every extent is in use, the start says so with the numbers; on air the session
    /// is not opened and nothing waits.
    #[test]
    fn no_extent_left_is_an_answer_not_a_wait() {
        let (mut eng, mut mem) = rig(0);
        let c = format();
        for _ in 0..3 * CAP {
            mem.room_now(&mut eng, &c).unwrap();
            eng.enc_mut().open(&c).unwrap();
        }
        let e = mem.room_now(&mut eng, &c).unwrap_err();
        assert!(e.contains("extents are in use"), "{e}");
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
            quiet_until: AtomicU64::new(IDLE),
            since: std::time::Instant::now(),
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
        tx.send(Req::Make { k: 0, slab: None }).unwrap();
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
        tx.send(Req::Make { k: 0, slab: None }).unwrap();
        let rep = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(tx);
        t.join().unwrap();
        assert!(matches!(rep, Rep::Made { k: 0, .. }));
    }

    use super::testing::{Pinning, Seen};

    /// The memory thread calls the driver between ticks (SPEC §13.4): a call waits for a
    /// time in which the hub submits no plan and that holds the call; while a tick is at
    /// work it waits; a time too short for it is passed over; a hub that is not ticking
    /// holds nothing up; and when no such time comes the call is made all the same.
    /// No picture region is made or freed while a decoder worker starts or ends: the
    /// memory thread waits until none has for [`CALM_AFTER`], and not longer than it is
    /// told to.
    #[test]
    fn a_region_s_call_waits_for_the_workers_to_settle() {
        // (the time from before the event: a thread held up between the two would otherwise
        // count less than the wait; and the event and the wait are kept in whole
        // milliseconds, so the wait may end up to 1 ms early)
        let t = std::time::Instant::now();
        card_context_event();
        assert!(!calm(Duration::from_millis(100)));
        assert!(t.elapsed() >= Duration::from_millis(100));
        assert!(calm(Duration::from_secs(5)));
        let waited = t.elapsed();
        assert!(
            waited + Duration::from_millis(1) >= CALM_AFTER && waited < Duration::from_secs(4),
            "{waited:?}"
        );
        // (calm now: at once, with no wait of 20 ms)
        let t = std::time::Instant::now();
        assert!(calm(Duration::ZERO));
        assert!(t.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn a_driver_call_waits_for_the_time_between_two_ticks() {
        let card = Arc::new(CardMemory {
            free: AtomicU64::new(u64::MAX),
            total: AtomicU64::new(u64::MAX),
            promised: AtomicU64::new(0),
            quiet_until: AtomicU64::new(IDLE),
            since: std::time::Instant::now(),
        });
        let ns = |c: &CardMemory, d: Duration| (c.since.elapsed() + d).as_nanos() as u64;
        // not ticking: at once
        let t = std::time::Instant::now();
        assert!(card.window(Duration::from_millis(4)));
        assert!(t.elapsed() < Duration::from_millis(50));
        // a time that holds the call: at once; one too short: waited out (none comes)
        card.quiet_until
            .store(ns(&card, Duration::from_millis(200)), Ordering::Release);
        let t = std::time::Instant::now();
        assert!(card.window(Duration::from_millis(4)));
        assert!(t.elapsed() < Duration::from_millis(50));
        card.quiet_until
            .store(ns(&card, Duration::from_millis(2)), Ordering::Release);
        let t = std::time::Instant::now();
        assert!(!card.window(Duration::from_millis(4)));
        assert!(t.elapsed() >= PATIENCE);
        // a tick at work: the call waits for its end, and is made in the time after it
        card.quiet_until.store(BUSY, Ordering::Release);
        let hub = card.clone();
        let tick = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            let until = (hub.since.elapsed() + Duration::from_millis(100)).as_nanos() as u64;
            hub.quiet_until.store(until, Ordering::Release);
        });
        let t = std::time::Instant::now();
        assert!(card.window(Duration::from_millis(4)));
        let waited = t.elapsed();
        tick.join().unwrap();
        assert!(
            waited >= Duration::from_millis(55) && waited < Duration::from_millis(150),
            "{waited:?}"
        );
    }

    /// A range of host memory is locked on request, by the memory thread, and the answer
    /// names it: taken once, by who asked. A range handed back is given back by the thread
    /// with the word whether its lock was taken. An extent's answer that comes while a
    /// lock's is waited for is not lost: the next poll takes it.
    #[test]
    fn a_range_is_locked_on_request_and_its_answer_taken_once() {
        let opt = EncoderOptions::default();
        let lay = |n| BatchLayout::new(&format(), n, false).unwrap();
        let bytes = ((lay(3).dev_bytes + lay(4).dev_bytes) / 2).div_ceil(4096) * 4096;
        let slab_len = (4 * lay(4).host_bytes).div_ceil(4096) * 4096;
        let dev = RefDevice::new(ArenaSizes {
            device: 1 << 20,
            host: (1 << 20) + CAP as u64 * slab_len,
        })
        .unwrap();
        let mut eng = Engine::new(dev, opt, 5.0);
        let setup = ExtentSetup {
            plan: ExtentPlan {
                bytes,
                spare: 0,
                at_start: 0,
                move_bytes: 1 << 30,
            },
            cap: CAP,
            slab_len,
            floor: FREE_FLOOR,
        };
        let seen = Arc::new(std::sync::Mutex::new(Seen {
            // (the locks as the thread is asked: the first range, the extent's slab, the
            // second range, which is refused)
            refuse: Some(3),
            ..Seen::default()
        }));
        let mut mem = Memory::start_with(&mut eng, setup, Box::new(Pinning(seen.clone())))
            .unwrap()
            .unwrap();
        let (a, b) = (
            HostRange::detached(8192).unwrap(),
            HostRange::detached(4096).unwrap(),
        );
        let (addr_a, addr_b) = (a.addr(), b.addr());
        assert!(mem.pinned(7).is_none());
        assert!(mem.pin(7, a));
        // an extent is asked for meanwhile; then the second lock is waited for
        mem.want();
        mem.poll(&mut eng, 0);
        assert!(mem.pending);
        assert!(mem.pin(9, b));
        let (rb, locked_b) = mem.pinned_now(9).unwrap();
        assert_eq!((rb.addr(), rb.len(), locked_b), (addr_b, 4096, false));
        let (ra, locked_a) = mem.pinned_now(7).unwrap();
        assert_eq!((ra.addr(), ra.len(), locked_a), (addr_a, 8192, true));
        // taken once
        assert!(mem.pinned(7).is_none() && mem.pinned(9).is_none());
        // the extent's answer was kept: the next poll takes it
        assert_eq!(eng.enc().extent_stats().unwrap().mapped, 0);
        settle(&mut mem, &mut eng, 0);
        assert_eq!(eng.enc().extent_stats().unwrap().mapped, 1);
        // handed back: given back by the thread as they were held
        mem.unpin(ra, true);
        mem.unpin(rb, false);
        for _ in 0..2000 {
            if seen.lock().unwrap().unpins.len() == 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let s = seen.lock().unwrap();
        assert_eq!(s.unpins, vec![(addr_a, 8192, true), (addr_b, 4096, false)]);
        // (the extent's slab and the two ranges: three locks asked for)
        assert_eq!(s.pins.len(), 3, "{s:?}");
    }

    /// An extent's host slab is a holding: locked once when the extent is made, by the
    /// memory thread, held while the extent is mapped, and given back once, when the extent
    /// goes back to the driver, with the word whether its lock was taken (SPEC §13.4). The
    /// slabs held are those of the mapped extents, each a whole number of pages of the
    /// slab's length. A slab whose lock is refused is used all the same, and given back as
    /// not locked.
    #[test]
    fn a_slab_is_locked_with_its_extent_and_given_back_with_it() {
        let opt = EncoderOptions::default();
        let lay = |n| BatchLayout::new(&format(), n, false).unwrap();
        let bytes = ((lay(3).dev_bytes + lay(4).dev_bytes) / 2).div_ceil(4096) * 4096;
        let slab_len = (4 * lay(4).host_bytes).div_ceil(4096) * 4096;
        let dev = RefDevice::new(ArenaSizes {
            device: 1 << 20,
            host: (1 << 20) + CAP as u64 * slab_len,
        })
        .unwrap();
        let mut eng = Engine::new(dev, opt, 5.0);
        let setup = ExtentSetup {
            plan: ExtentPlan {
                bytes,
                spare: 0,
                at_start: 0,
                move_bytes: 1 << 30,
            },
            cap: CAP,
            slab_len,
            floor: FREE_FLOOR,
        };
        let seen = Arc::new(std::sync::Mutex::new(Seen {
            // (the second lock asked for is refused)
            refuse: Some(2),
            ..Seen::default()
        }));
        let mut mem = Memory::start_with(&mut eng, setup, Box::new(Pinning(seen.clone())))
            .unwrap()
            .unwrap();
        // the slabs are the tail of the host arena, one after another
        let slab = |eng: &Engine<RefDevice>, k| eng.enc().extent_slab(k).unwrap();
        assert_eq!(slab(&eng, 0).off, 1 << 20);
        assert_eq!(slab(&eng, 1).off, (1 << 20) + slab_len);
        assert_eq!(eng.enc().extent_slab(CAP), None);
        let c = format();
        // two extents: three sessions each
        let mut ids = Vec::new();
        for _ in 0..4 {
            mem.room_now(&mut eng, &c).unwrap();
            ids.push(eng.enc_mut().open(&c).unwrap());
        }
        let held = |mem: &Memory| -> Vec<(usize, u64, bool)> {
            mem.slabs
                .iter()
                .flatten()
                .map(|(r, l)| (r.addr(), r.len(), *l))
                .collect()
        };
        {
            let s = seen.lock().unwrap();
            assert_eq!(s.pins.len(), 2, "{s:?}");
            assert!(s.unpins.is_empty(), "{s:?}");
            assert!(s.pins.iter().all(|p| p.1 == slab_len));
            // held: both, the second as not locked
            assert_eq!(
                held(&mem),
                vec![
                    (s.pins[0].0, slab_len, true),
                    (s.pins[1].0, slab_len, false)
                ]
            );
        }
        assert!(mem.slabs[0].is_some() && mem.slabs[1].is_some() && mem.slabs[2].is_none());
        // the sessions of the second extent close; after a while it goes back, and its slab
        // with it, once, as it was held
        eng.enc_mut().close(ids[3]).unwrap();
        let mut now = 0;
        mem.poll(&mut eng, now);
        now += GIVE_BACK_AFTER + 1;
        mem.poll(&mut eng, now);
        assert_eq!(mem.stats().given_back, 1);
        assert!(mem.slabs[1].is_none());
        let first = seen.lock().unwrap().pins.clone();
        // (the memory thread takes it in its turn)
        for _ in 0..2000 {
            if !seen.lock().unwrap().unpins.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            seen.lock().unwrap().unpins,
            vec![(first[1].0, slab_len, false)]
        );
        // the extent made again: its slab locked again, and held
        mem.want();
        mem.poll(&mut eng, now);
        settle(&mut mem, &mut eng, now);
        let s = seen.lock().unwrap();
        assert_eq!((s.pins.len(), s.unpins.len()), (3, 1), "{s:?}");
        assert_eq!(held(&mem).len(), 2);
        assert_eq!(held(&mem)[1], (s.pins[2].0, slab_len, true));
    }
}
