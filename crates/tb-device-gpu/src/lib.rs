//! The GPU adapter: executes device plans on an NVIDIA card through the CUDA driver API or on an
//! AMD card through HIP, with one implementation of the protocol over both.
//!
//! [`GpuDevice<R>`] is written once against the operations of a [`Runtime`] ([`Cuda`]:
//! `libcuda.so.1`; [`Hip`]: `libamdhip64.so`), which HIP mirrors nearly name for name. Both
//! runtimes are bound by hand and loaded at run time, so one binary runs on either vendor and
//! builds and starts without either. Each embeds its device image, built by Nix from the same
//! kernel sources (`nix/kernels.nix`: `nvcc -ptx` for sm_75 and later, which the driver
//! compiles for the card at load; clang for the AMD targets of `deviceImageHip`).
//!
//! The device: its primary context with blocking-sync scheduling, the kernel image, three
//! streams, two events, one block of device memory and one block of pinned host memory taken
//! when the adapter is made (the C++ `Encoder::Encoder` with `--overlap` and `--arena`).
//!
//! Device memory beyond that block comes and goes in *extents* (`tb_device::ExtentMap`,
//! [`GpuDevice::set_extents`]): each a driver allocation of its own, made, cleared and freed by
//! an [`ExtentMaker`] on another thread (the calls take milliseconds), and mapped into the
//! adapter's offsets or out of them on the adapter's thread without a driver call.
//!
//! - `submit` validates the plan, queues every step in order and records a completion event of
//!   its own at the end of the plan's wait stream; it does not wait.
//! - Several plans may be in flight on different streams; each is waited for by its own event,
//!   so they complete in any order, and a later plan on the same stream does not delay the
//!   wait of an earlier one.
//! - `wait` is the hybrid wait of the C++ ([`WaitMode`], module `wait`).
//! - [`GpuDevice::set_timing`] brackets each plan with a pair of timing events on its wait
//!   stream; [`GpuDevice::last_device_time`] reports the device-side duration of the last plan
//!   waited for (the stage profile of the benchmarks).
//! - [`GpuDevice::restore`] makes the context's objects again after `DeviceError::Lost`,
//!   where the runtime allows it (not after a fault on the device: see below).
//!
//! # Errors
//!
//! Every runtime status is a value; none aborts. 0 is success; the statuses of the runtime's
//! `context_lost` ([`cuda::context_lost`], [`hip::context_lost`]) are `DeviceError::Lost` (the
//! context is unusable: every later submit returns `Lost` until [`GpuDevice::restore`]); every
//! other status, including statuses this crate has no name for, is `DeviceError::Failed` with
//! the code as the runtime gave it.
//!
//! A launch the card refuses is `Failed` at its step, reported at the wait after the stream has
//! drained; the context stays usable. A kernel that faults on the device surfaces at the wait as
//! `Lost`, and where the runtime keeps the fault for the process, [`GpuDevice::restore`]
//! returns [`GpuError::ProcessPoisoned`]. Where each status arrives on each vendor's card is
//! documented in the runtime's module and tested in `tests/plumbing.rs`.
//!
//! The adapter belongs to the thread that made it (the context is current there); it is not
//! `Send`.
//!
//! `unsafe` in this crate: the runtime calls. Each call site states why the handles and
//! addresses it passes are valid.
#![allow(unsafe_code, reason = "FFI adapter: the CUDA driver API and HIP")]

#[doc(hidden)]
pub mod cost;
pub mod cuda;
pub mod hip;
pub mod nvml;
mod runtime;
mod wait;

use std::ffi::{CString, c_void};
use std::time::{Duration, Instant};

pub use cuda::Cuda;
pub use hip::Hip;
use runtime::{Handle, Status};
pub use runtime::{IPC_HANDLE_BYTES, Runtime};
use tb_device::plan::{EventId, Op, Plan, StreamId};
use tb_device::{
    ArenaSizes, Completion, DevBuf, Device, DeviceError, ExtentMap, HostBuf, Kernel, Nanos,
    Segment, Ticket,
};
pub use wait::WaitMode;
use wait::{Schedule, WaitStats};

/// The adapter on an NVIDIA card.
pub type CudaDevice = GpuDevice<Cuda>;
/// The adapter on an AMD card.
pub type HipDevice = GpuDevice<Hip>;

/// Success, in both runtimes.
const SUCCESS: Status = 0;

/// A device image and the names of its kernels, as built by `nix/kernels.nix` (`deviceImage`,
/// `deviceImageHip`). The flake names the files in `TB_KERNEL_IMAGE_CUDA` /
/// `TB_KERNEL_SYMBOLS_CUDA` and `TB_KERNEL_IMAGE_HIP` / `TB_KERNEL_SYMBOLS_HIP` for this
/// package's build and in the dev shell; each runtime embeds its own ([`Runtime::IMAGE`]).
#[derive(Clone, Copy, Debug)]
pub struct KernelImage {
    /// The PTX, ending with a NUL (CUDA), or the code object or offload bundle (HIP).
    pub image: &'static [u8],
    /// One line per kernel: its name, a space, its (mangled) symbol in the image.
    pub symbols: &'static str,
}

impl KernelImage {
    /// A digest of the image and its symbols (64-bit FNV-1a): another build of the kernels
    /// has another digest, with overwhelming likelihood. Keys what was measured with them
    /// (the transform kernel's thread blocks, `tb_engine::calibrate`).
    pub fn digest(&self) -> u64 {
        let mut h = 0xCBF2_9CE4_8422_2325u64;
        for b in self.image.iter().chain(self.symbols.as_bytes()) {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0100_0000_01B3);
        }
        h
    }
}

/// Which card an adapter runs on, and with which driver: what a measurement on the card
/// depends on beside the kernels ([`GpuDevice::identity`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceIdentity {
    /// The runtime ("CUDA", "HIP").
    pub runtime: &'static str,
    /// The card's name as the runtime reports it.
    pub name: String,
    /// The card's PCI bus id (`domain:bus:device.function`), empty if the runtime gave none.
    pub pci_bus_id: String,
    /// The driver's version as the runtime reports it (`cuDriverGetVersion`,
    /// `hipDriverGetVersion`), 0 if it gave none.
    pub driver_version: i32,
}

/// The card `ordinal` of runtime `R` and its driver, as [`GpuDevice::identity`] gives them,
/// without a context, arenas or kernels: the runtime is initialized and asked, nothing more
/// (what a check of a kept measurement needs, `tb_engine::calibrate`).
pub fn identify<R: Runtime>(ordinal: i32) -> Result<DeviceIdentity, GpuError> {
    let api = R::load().map_err(|detail| GpuError::Driver {
        runtime: R::NAME,
        detail,
    })?;
    // SAFETY: the runtime's first calls; out-pointers are to locals inside `init`.
    let device = unsafe { api.init(ordinal) }.map_err(|c| {
        if R::poisons_process(c.status) {
            GpuError::ProcessPoisoned { status: c.status }
        } else {
            GpuError::Call {
                call: c.call,
                status: c.status,
                name: api
                    .status_name(c.status)
                    .unwrap_or_else(|| "unknown".to_owned()),
            }
        }
    })?;
    // SAFETY: `device` is the handle `init` returned; the runtime is initialized.
    let (name, pci_bus_id, driver_version) = unsafe {
        (
            api.device_name(device).unwrap_or_default(),
            api.pci_bus_id(device).unwrap_or_default(),
            api.driver_version().unwrap_or(0),
        )
    };
    Ok(DeviceIdentity {
        runtime: R::NAME,
        name,
        pci_bus_id,
        driver_version,
    })
}

/// Plans that may be in flight at once. More is a bug of the caller (a ticket never waited
/// for), reported as `DeviceError::BadPlan` by `submit`.
pub const MAX_IN_FLIGHT: usize = 64;

/// Why the adapter could not be made or made again.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum GpuError {
    /// The runtime's library could not be loaded, or lacks a function.
    #[error("{runtime} runtime library: {detail}")]
    Driver {
        /// "CUDA" or "HIP".
        runtime: &'static str,
        /// What the loader said.
        detail: String,
    },
    /// A runtime call failed while the adapter was being made.
    #[error("{call} failed with status {status} ({name})")]
    Call {
        /// The runtime function.
        call: &'static str,
        /// Its status.
        status: i32,
        /// The status's name as the runtime gives it, or "unknown".
        name: String,
    },
    /// The image has no symbol for a kernel the protocol names.
    #[error("the kernel image has no kernel named {0}")]
    MissingKernel(&'static str),
    /// The runtime refuses to make any context in this process again: after a fault on the
    /// device (an illegal address, a trap, a launch failure) the driver keeps the status for
    /// the whole process ("the process must be terminated and relaunched", as `cuda.h` says).
    /// Only a new process can use the card.
    #[error("status {status} poisons this process: it must be restarted to use the card")]
    ProcessPoisoned {
        /// The status the runtime keeps returning.
        status: i32,
    },
    /// [`GpuDevice::set_extents`] was refused.
    #[error("extents: {0}")]
    Extents(&'static str),
    /// The host arena of [`GpuDevice::new_lazy`] could not be mapped.
    #[error("the host arena: {0}")]
    HostArena(&'static str),
}

/// The page size the host arena's ranges are whole numbers of.
const PAGE: usize = 4096;

/// A host arena that is a mapping of this process's own ([`GpuDevice::new_lazy`]): private,
/// anonymous, zero pages until written. It lives while the adapter or any [`HostRange`] of it
/// does, so a range named to another thread is never an address the system gave to
/// something else.
#[derive(Debug)]
struct HostMap {
    /// The arena's first byte: a multiple of [`HUGE`], so that a range of whole huge pages
    /// in the arena is one in the system's eyes.
    base: *mut u8,
    len: usize,
    /// The mapping itself, which begins up to a huge page before `base`.
    mapped: (*mut u8, usize),
    /// Huge pages are asked for under a range of whole ones (`Runtime::HOST_HUGE`).
    huge: bool,
}

/// The system's huge page: a range that is whole multiples of it can be backed by huge
/// pages (`MADV_HUGEPAGE`), of which a lock handles 512 times fewer.
pub const HUGE: usize = 2 << 20;

// SAFETY: the value is an address and a length of a mapping that lives as long as the value;
// it has no interior state. What is done to the memory through it is each caller's to justify.
unsafe impl Send for HostMap {}
// SAFETY: as above.
unsafe impl Sync for HostMap {}

impl HostMap {
    fn new(len: usize, huge: bool) -> Option<Self> {
        // (a huge page more than asked: the arena begins at the first whole one)
        let whole = len.checked_add(HUGE)?;
        // SAFETY: a new private anonymous mapping at an address the system picks; no existing
        // mapping is touched. `MAP_NORESERVE`: no swap is set aside for pages nobody writes.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                whole,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED || p.is_null() {
            return None;
        }
        let skip = (HUGE - p.addr() % HUGE) % HUGE;
        // A child process does not get the mapping (the server starts worker processes):
        // page-locked pages are not copied for it, and it could not use them. As the
        // runtime's own pinned allocations are. (Advice: a kernel that refuses it changes
        // nothing here.)
        // SAFETY: the range is the mapping just made.
        unsafe {
            libc::madvise(p, whole, libc::MADV_DONTFORK);
        }
        Some(Self {
            // SAFETY: `skip < HUGE`, and the mapping has `len + HUGE` bytes.
            base: unsafe { p.cast::<u8>().add(skip) },
            len,
            mapped: (p.cast(), whole),
            huge,
        })
    }

    /// Gives every page back to the system: the arena reads as zeros again.
    fn zero(&self) {
        // SAFETY: the range is this mapping, private and anonymous: `MADV_DONTNEED` drops its
        // pages, and the next read of each finds zeros. Called from `setup`, when no plan is
        // in flight and no reference into the arena is alive (`&mut self` of the adapter).
        unsafe {
            libc::madvise(self.base.cast(), self.len, libc::MADV_DONTNEED);
        }
    }
}

impl Drop for HostMap {
    fn drop(&mut self) {
        // SAFETY: the mapping `new` made, unmapped once, when the last holder has gone.
        unsafe {
            libc::munmap(self.mapped.0.cast(), self.mapped.1);
        }
    }
}

/// Whole pages of a host arena made by [`GpuDevice::new_lazy`], named for another thread
/// ([`GpuDevice::host_range`]): what [`ExtentMaker::pin`] page-locks and
/// [`ExtentMaker::unpin`] gives back. It keeps the arena's mapping alive.
#[derive(Debug, Clone)]
pub struct HostRange {
    map: std::sync::Arc<HostMap>,
    off: usize,
    len: usize,
}

impl HostRange {
    /// Pages of no arena: `len` bytes (rounded up to whole pages) of a mapping of their own.
    /// A stand-in where the host arena is not page-locked by range (the reference device),
    /// so that what takes and gives back ranges runs there as on a card. `None`: no bytes,
    /// or the system gave no address space.
    pub fn detached(len: u64) -> Option<Self> {
        let len = usize::try_from(len).ok()?.checked_next_multiple_of(PAGE)?;
        if len == 0 {
            return None;
        }
        Some(Self {
            map: std::sync::Arc::new(HostMap::new(len, true)?),
            off: 0,
            len,
        })
    }
    /// Has the system put pages under the whole range now (zeros where nothing was written;
    /// what is there stays). Before [`ExtentMaker::pin`], so that the lock finds its pages
    /// and the runtime's call is the shorter for it.
    ///
    /// Without holding up the process's other threads: the pages come in by a write to each,
    /// one fault at a time, each under the lock of the range's own mapping only (the
    /// kernel's per-VMA lock). Not by `MADV_POPULATE_WRITE`, which holds the process's
    /// memory map (`mmap_lock`) for reading for its whole run: up to 276 ms for a slab on
    /// nixark where each huge page had to be compacted first, while a thread that changed
    /// the map (an allocator growing its heap) waited for all of it and the faults of every
    /// other thread queued behind that one (STATUS §1.6zc; pinned by
    /// `tests::populating_a_range_does_not_hold_up_the_memory_map`).
    ///
    /// Where the system has no page to give, the fault is the system's out-of-memory
    /// handling, as for any page of the process's heap (the madvise returned `ENOMEM`).
    pub fn populate(&self) {
        // SAFETY: whole pages of a private anonymous mapping that the range keeps alive.
        // `MADV_HUGEPAGE` (for a range of whole huge pages, on a runtime that is the better
        // for them) asks for huge pages where the system has them; it changes the mapping's
        // flags (a short hold of the map for writing) and no byte.
        unsafe {
            if self.map.huge
                && self.ptr().addr().is_multiple_of(HUGE)
                && self.len.is_multiple_of(HUGE)
            {
                libc::madvise(self.ptr(), self.len, libc::MADV_HUGEPAGE);
            }
        }
        let base = self.ptr().cast::<u8>();
        for off in (0..self.len).step_by(PAGE) {
            // SAFETY: `off < len`, inside the range, which lies in a live mapping that is
            // readable and writable. The byte is reached as an atomic, so whoever else
            // reads or writes it meanwhile (nobody should: the range is coming into use)
            // races with nothing. A compare-and-swap of 0 for 0 changes no byte, and it
            // writes whenever the byte is 0, which it is where no page is there yet; so the
            // fault is a write fault, which puts a page of the process's own there (a huge one
            // where the mapping asks for them), not the shared zero page a read would map. A
            // byte that is not 0 is on such a page already.
            unsafe {
                let b = std::sync::atomic::AtomicU8::from_ptr(base.add(off));
                let _ = b.compare_exchange(
                    0,
                    0,
                    std::sync::atomic::Ordering::Relaxed,
                    std::sync::atomic::Ordering::Relaxed,
                );
            }
        }
    }

    /// The address of the first byte: what names the range (two ranges of one arena that
    /// are alive at once and start at one address are the same pages).
    pub fn addr(&self) -> usize {
        self.map.base.addr() + self.off
    }
    /// Bytes.
    pub fn len(&self) -> u64 {
        self.len as u64
    }
    /// No bytes.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    fn ptr(&self) -> *mut c_void {
        // SAFETY: `off + len` lies inside the mapping (`GpuDevice::host_range` checked it),
        // which lives while `self.map` does.
        unsafe { self.map.base.add(self.off).cast() }
    }
}

/// Device memory outside the arena that this adapter shares with another process: memory it
/// allocated and exported ([`GpuDevice::share_export`]) or memory of the other process it
/// mapped ([`GpuDevice::share_import`]). The adapter owns it until
/// [`GpuDevice::share_release`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ShareId(u32);

/// Why shared memory could not be made, bound or read.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ShareError {
    /// The runtime has no such operation (export on HIP, import on CUDA), or refused it.
    #[error("{call} failed with status {status} ({name})")]
    Call {
        /// The runtime function.
        call: &'static str,
        /// Its status.
        status: i32,
        /// The status's name as the runtime gives it, or "unknown".
        name: String,
    },
    /// No such share (released, or of a context that was made again).
    #[error("unknown shared memory")]
    Unknown,
    /// A range outside the share, or empty.
    #[error("range {off}+{len} outside the shared memory of {size} bytes")]
    Range {
        /// Offset asked for.
        off: u64,
        /// Length asked for.
        len: u64,
        /// Bytes of the share.
        size: u64,
    },
    /// The context is lost.
    #[error("the device context is lost")]
    Lost,
}

/// One share: where it is, and what to free it with.
struct Share {
    id: u32,
    base: u64,
    len: u64,
    /// The runtime's object of an import; null for an allocation of this adapter.
    object: Handle,
    /// An allocation another thread made ([`ExtentMaker::alloc`]) and this adapter took
    /// ([`GpuDevice::share_adopt`]): it is not freed here but handed back
    /// ([`GpuDevice::share_surrendered`]).
    adopted: bool,
}

/// Completion and timing events of one plan in flight. Made when first needed and kept for the
/// adapter's life, so that the steady state makes no driver objects.
#[derive(Clone, Copy)]
struct Slot {
    done: Handle,
    start: Handle,
    end: Handle,
    busy: bool,
}

struct InFlight {
    ticket: Ticket,
    /// The slot whose completion event follows the plan; `NO_SLOT` for a plan without steps,
    /// which is a wait for `stream` itself.
    slot: usize,
    stream: Handle,
    class: u64,
    steps: usize,
    timed: bool,
    submitted: Nanos,
    /// An error noticed while queueing: reported at the wait, after the stream has drained.
    failed: Option<DeviceError>,
}

/// [`InFlight::slot`] of a plan that has no completion event.
const NO_SLOT: usize = usize::MAX;

/// What a wait waits for.
#[derive(Clone, Copy)]
enum Target {
    /// A plan's completion event.
    Event(Handle),
    /// A stream: everything queued on it (a plan without steps).
    Stream(Handle),
}

/// A GPU executing plans through runtime `R` ([`Cuda`] or [`Hip`]).
pub struct GpuDevice<R: Runtime> {
    api: R,
    device: i32,
    image: KernelImage,
    /// Whether the primary context is retained (released on teardown).
    retained: bool,
    /// The primary context while retained (null where the runtime hands none out).
    ctx: Handle,
    module: Handle,
    /// The function of each kernel of `Kernel::NAMES`.
    functions: Vec<Handle>,
    streams: [Handle; StreamId::COUNT],
    /// A stream outside the protocol, made on request for another user of the context.
    aux_stream: Handle,
    events: [Handle; EventId::COUNT],
    slots: Vec<Slot>,
    arenas: ArenaSizes,
    dev_base: u64,
    host_base: *mut u8,
    /// The host arena when it is a mapping of this process's own, page-locked by range
    /// ([`GpuDevice::new_lazy`]); `None`: one pinned allocation of the runtime.
    host_map: Option<std::sync::Arc<HostMap>>,
    /// Bytes at the head of a mapped host arena that `setup` page-locks.
    host_pinned: u64,
    /// The head of a mapped host arena is registered with the runtime now.
    host_head_registered: bool,
    /// The extents beyond the device arena; none until `set_extents`.
    ext: ExtentMap,
    /// Address and length of each extent's allocation; (0, 0): not mapped.
    ext_mem: Vec<(u64, u64)>,
    in_flight: Vec<InFlight>,
    /// Foreign device regions by slot: base address and length (length 0: not bound).
    foreign: Vec<(u64, u64)>,
    /// The share each foreign slot points into, if it was bound with `bind_shared`.
    foreign_share: Vec<Option<u32>>,
    /// Shared memory alive.
    shares: Vec<Share>,
    /// Shared memory released while plans were in flight: freed when none is.
    retired: Vec<Share>,
    /// Adopted shares that were released and are no longer read: to hand back.
    surrendered: Vec<(ShareId, Extent)>,
    next_share: u32,
    /// The context is unusable since this status; cleared by a successful `restore`.
    lost: Option<i32>,
    mode: WaitMode,
    stats: WaitStats,
    timing: bool,
    last_time: Option<(Ticket, Nanos)>,
    /// Time every launch on its own ([`GpuDevice::set_kernel_timing`]).
    kernel_timing: bool,
    /// The pair of timing events around a launch; null until the first timed launch.
    kernel_events: [Handle; 2],
    /// Device-side time of the timed launches of each kernel of `Kernel::NAMES`, nanoseconds.
    kernel_ns: Vec<u64>,
    next_ticket: u64,
    epoch: Instant,
    name: String,
    /// The card's PCI bus id (empty if the runtime gave none).
    pci_bus_id: String,
    /// The driver's version (0 if the runtime gave none).
    driver_version: i32,
}

impl<R: Runtime> std::fmt::Debug for GpuDevice<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuDevice")
            .field("runtime", &R::NAME)
            .field("name", &self.name)
            .field("arenas", &self.arenas)
            .field("lost", &self.lost)
            .finish()
    }
}

/// Status from the runtime: success, or the status as an error to report.
fn ok(s: Status) -> Result<(), Status> {
    if s == SUCCESS { Ok(()) } else { Err(s) }
}

/// A status as a protocol error at `step`.
fn device_error<R: Runtime>(step: usize, status: Status) -> DeviceError {
    if R::context_lost(status) {
        DeviceError::Lost { code: status }
    } else {
        DeviceError::Failed { step, code: status }
    }
}

impl<R: Runtime> GpuDevice<R> {
    /// Make an adapter on device `ordinal` of runtime `R` with arenas of these sizes and the
    /// kernels of `image` (normally `&R::IMAGE`). The device arena is cleared.
    pub fn new(ordinal: i32, arenas: ArenaSizes, image: &KernelImage) -> Result<Self, GpuError> {
        Self::make(ordinal, arenas, image, None)
    }

    /// [`GpuDevice::new`] with a host arena that costs memory only where it is used: the
    /// arena is a mapping of the process's own (pages come when they are first written), of
    /// which the first `pinned` bytes (rounded up to whole pages) are page-locked here, as
    /// the whole arena of [`GpuDevice::new`] is. The rest is page-locked by range, when it
    /// comes into use, and given back when it goes out of use: [`GpuDevice::host_range`],
    /// [`ExtentMaker::pin`], [`ExtentMaker::unpin`]. A range that is not page-locked works
    /// all the same, more slowly (the runtime copies through memory of its own). So the
    /// arena may be as large as anything could ever need: what nobody uses is address space.
    pub fn new_lazy(
        ordinal: i32,
        arenas: ArenaSizes,
        image: &KernelImage,
        pinned: u64,
    ) -> Result<Self, GpuError> {
        Self::make(ordinal, arenas, image, Some(pinned))
    }

    fn make(
        ordinal: i32,
        arenas: ArenaSizes,
        image: &KernelImage,
        lazy: Option<u64>,
    ) -> Result<Self, GpuError> {
        let (host_map, host_pinned) = match lazy {
            None => (None, 0),
            Some(pinned) => {
                let len = usize::try_from(arenas.host.max(1))
                    .ok()
                    .and_then(|n| n.checked_next_multiple_of(PAGE))
                    .ok_or(GpuError::HostArena("its length"))?;
                let map = HostMap::new(len, R::HOST_HUGE).ok_or(GpuError::HostArena(
                    "the system gave no address space for it",
                ))?;
                let head = pinned
                    .min(arenas.host)
                    .checked_next_multiple_of(PAGE as u64)
                    .ok_or(GpuError::HostArena("its length"))?
                    .min(len as u64);
                (Some(std::sync::Arc::new(map)), head)
            }
        };
        let api = R::load().map_err(|detail| GpuError::Driver {
            runtime: R::NAME,
            detail,
        })?;
        let null = std::ptr::null_mut();
        let mut this = Self {
            api,
            device: 0,
            image: *image,
            retained: false,
            ctx: null,
            module: null,
            functions: Vec::with_capacity(Kernel::NAMES.len()),
            streams: [null; StreamId::COUNT],
            aux_stream: null,
            events: [null; EventId::COUNT],
            slots: Vec::with_capacity(MAX_IN_FLIGHT),
            arenas,
            dev_base: 0,
            host_base: std::ptr::null_mut(),
            host_map,
            host_pinned,
            host_head_registered: false,
            ext: ExtentMap::none(arenas.device),
            ext_mem: Vec::new(),
            in_flight: Vec::with_capacity(MAX_IN_FLIGHT),
            foreign: Vec::new(),
            foreign_share: Vec::new(),
            shares: Vec::new(),
            retired: Vec::new(),
            surrendered: Vec::new(),
            next_share: 0,
            lost: None,
            mode: WaitMode::default(),
            stats: WaitStats::default(),
            timing: false,
            last_time: None,
            kernel_timing: false,
            kernel_events: [std::ptr::null_mut(); 2],
            kernel_ns: vec![0; Kernel::NAMES.len()],
            next_ticket: 0,
            epoch: Instant::now(),
            name: String::new(),
            pci_bus_id: String::new(),
            driver_version: 0,
        };
        // SAFETY: the runtime's first calls; out-pointers are to locals inside `init`.
        let device = unsafe { this.api.init(ordinal) }.map_err(|c| this.call_error(c))?;
        this.device = device;
        // SAFETY: `device` is the handle `init` returned.
        this.name = unsafe { this.api.device_name(device) }.unwrap_or_default();
        // SAFETY: as above; the runtime is initialized.
        this.pci_bus_id = unsafe { this.api.pci_bus_id(device) }.unwrap_or_default();
        // SAFETY: the runtime is initialized.
        this.driver_version = unsafe { this.api.driver_version() }.unwrap_or(0);
        // On an error `this` is dropped, which frees what `setup` made so far.
        this.setup()?;
        tracing::info!(
            runtime = R::NAME, device = %this.name, device_bytes = arenas.device,
            host_bytes = arenas.host, kernels = this.functions.len(), "GPU device ready"
        );
        Ok(this)
    }

    /// The device's name as the runtime reports it.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The card and its driver.
    pub fn identity(&self) -> DeviceIdentity {
        DeviceIdentity {
            runtime: R::NAME,
            name: self.name.clone(),
            pci_bus_id: self.pci_bus_id.clone(),
            driver_version: self.driver_version,
        }
    }

    /// The device image the adapter runs.
    pub fn image(&self) -> &KernelImage {
        &self.image
    }

    /// The runtime's name ("CUDA", "HIP").
    pub fn runtime(&self) -> &'static str {
        R::NAME
    }

    /// How `wait` waits (default [`WaitMode::Hybrid`]).
    pub fn set_wait_mode(&mut self, mode: WaitMode) {
        self.mode = mode;
    }

    /// Bracket every plan submitted from now on with timing events, for
    /// [`GpuDevice::last_device_time`]. Off by default (the events cost a little).
    pub fn set_timing(&mut self, on: bool) {
        self.timing = on;
    }

    /// Time every kernel launch submitted from now on by itself, for
    /// [`GpuDevice::kernel_ns`]: a pair of timing events around the launch, and a wait for
    /// its stream before the next step is queued. A measuring mode: the launches of a plan no
    /// longer queue behind each other, so plans take longer than they do without it (the
    /// whole tick is measured with this off).
    pub fn set_kernel_timing(&mut self, on: bool) {
        self.kernel_timing = on;
    }

    /// Device-side time of the launches timed so far ([`GpuDevice::set_kernel_timing`]), in
    /// nanoseconds per kernel, in the order of `Kernel::NAMES`.
    pub fn kernel_ns(&self) -> &[u64] {
        &self.kernel_ns
    }

    /// The device-side duration of the last plan waited for that was submitted with timing on:
    /// from the start of its wait stream's first operation of the plan to the end of its last.
    pub fn last_device_time(&self) -> Option<(Ticket, Nanos)> {
        self.last_time
    }

    /// Free and total memory of the card in bytes, as the runtime reports them for this
    /// context: everything every process holds counts as used.
    pub fn mem_info(&self) -> Option<(u64, u64)> {
        let (mut free, mut total) = (0usize, 0usize);
        // SAFETY: out-pointers to locals; the context is current on this thread.
        let s = unsafe { self.api.mem_info(&mut free, &mut total) };
        (s == SUCCESS).then_some((free as u64, total as u64))
    }

    /// Give the adapter `cap` extents of `ext_len` bytes beyond its arena, none mapped yet
    /// (`tb_device::ExtentMap`); returns the offsets of all of them. Once, before any extent is
    /// mapped. No driver call.
    pub fn set_extents(&mut self, ext_len: u64, cap: usize) -> Result<DevBuf, GpuError> {
        if self.ext.ext_len() != 0 {
            return Err(GpuError::Extents("set already"));
        }
        let ext = ExtentMap::new(self.arenas.device, ext_len, cap)
            .ok_or(GpuError::Extents("no length, or offsets beyond 64 bits"))?;
        // Handle records name offsets in 48 bits (`tb_device::kernel::DevRef`).
        if ext.end() > 1 << 48 {
            return Err(GpuError::Extents("offsets beyond 48 bits"));
        }
        self.ext_mem = vec![(0, 0); cap];
        self.ext = ext;
        Ok(self.ext.all())
    }

    /// Map extent `k` onto the allocation `mem`: from now on plans may name its offsets. The
    /// adapter owns the allocation until [`GpuDevice::extent_release`] hands it back; it frees
    /// what is still mapped when it is dropped, and forgets it on [`GpuDevice::restore`] (the
    /// reset of the context frees it). Refused, with the allocation handed back, when `k` is
    /// no extent or is mapped already, the allocation is shorter than an extent or the context
    /// is lost. No driver call.
    ///
    /// `mem` is of this adapter's context as it is now: one of a maker of another device, or
    /// made before a [`GpuDevice::restore`], names memory that is not there, and plans on it
    /// fail on the device.
    pub fn extent_adopt(&mut self, k: usize, mem: Extent) -> Result<(), Extent> {
        if self.lost.is_some() || mem.len < self.ext.ext_len() || !self.ext.set_mapped(k, true) {
            return Err(mem);
        }
        self.ext_mem[k] = (mem.addr, mem.len);
        Ok(())
    }

    /// Unmap extent `k` and hand its allocation back, for freeing ([`ExtentMaker::free`]): a
    /// plan that names its offsets is a `BadPlan` from now on. `None`, and it stays mapped,
    /// while any plan is in flight (it may still use the memory) or when `k` is not mapped.
    /// No driver call.
    pub fn extent_release(&mut self, k: usize) -> Option<Extent> {
        if !self.in_flight.is_empty() || !self.ext.set_mapped(k, false) {
            return None;
        }
        let (addr, len) = std::mem::take(&mut self.ext_mem[k]);
        Some(Extent { addr, len })
    }

    /// The pages of region `b` of a host arena made by [`GpuDevice::new_lazy`], for
    /// [`ExtentMaker::pin`] and [`ExtentMaker::unpin`]. `None`: the arena is one pinned
    /// allocation ([`GpuDevice::new`]), or `b` is not whole pages beyond the head that the
    /// adapter page-locked itself, or has no bytes.
    pub fn host_range(&self, b: HostBuf) -> Option<HostRange> {
        let map = self.host_map.as_ref()?;
        let (off, len) = (usize::try_from(b.off).ok()?, usize::try_from(b.len).ok()?);
        let end = off.checked_add(len)?;
        (len > 0
            && off % PAGE == 0
            && len % PAGE == 0
            && b.off >= self.host_pinned
            && end <= map.len
            && b.off + b.len <= self.arenas.host)
            .then(|| HostRange {
                map: map.clone(),
                off,
                len,
            })
    }

    /// What makes and frees the allocations of extents on another thread, with a load of the
    /// runtime's library and a stream of its own.
    pub fn extent_maker(&self) -> Result<ExtentMaker<R>, GpuError> {
        let api = R::load().map_err(|detail| GpuError::Driver {
            runtime: R::NAME,
            detail,
        })?;
        Ok(ExtentMaker {
            api,
            device: self.device,
            thread: None,
            enters: 0,
            stream: std::ptr::null_mut(),
        })
    }

    /// The device address of the start of region `b`: in the arena, or in the allocation of
    /// the extent it lies in. For regions of a plan that `Plan::validate_in` accepted against
    /// `self.ext`; any other gets the arena's address (not reached).
    fn addr(&self, b: DevBuf) -> u64 {
        match self.ext.locate(b) {
            Some((Segment::Extent(k), off)) => self.ext_mem[k].0.wrapping_add(off),
            _ => self.dev_base.wrapping_add(b.off),
        }
    }

    /// A stream of the adapter's context that no plan uses, for another user of the context
    /// (libavcodec's copies of decoder surfaces): created on the first call with the
    /// non-blocking flag, so that work on it neither waits for nor holds up the default stream,
    /// and destroyed with the adapter. The handle is the runtime's stream; it is invalid after
    /// [`GpuDevice::restore`] (ask again).
    pub fn aux_stream(&mut self) -> Result<*mut c_void, GpuError> {
        if self.aux_stream.is_null() {
            let mut s = std::ptr::null_mut();
            // SAFETY: the out-pointer is to a local; the context made in `setup` is current on
            // this thread (the type is not `Send`).
            let status = unsafe { self.api.stream_create(&mut s, true) };
            self.ck("stream create", status)?;
            self.aux_stream = s;
        }
        Ok(self.aux_stream)
    }

    /// Bind device memory the adapter does not own (a decoder surface) to foreign slot `slot`,
    /// so that handle records of a plan can name it (`tb_device::kernel::DevRef::foreign`).
    /// A slot that is bound already is bound anew.
    ///
    /// # Safety
    /// `base .. base + len` must be device memory of this adapter's context, readable by
    /// kernels, and must stay so until the slot is bound to something else or unbound **and**
    /// every plan submitted while it was bound has completed.
    pub unsafe fn bind_foreign(&mut self, slot: u16, base: u64, len: u64) {
        self.set_foreign(slot, base, len, None);
    }

    fn set_foreign(&mut self, slot: u16, base: u64, len: u64, share: Option<u32>) {
        let i = usize::from(slot);
        if self.foreign.len() <= i {
            self.foreign.resize(i + 1, (0, 0));
            self.foreign_share.resize(i + 1, None);
        }
        self.foreign[i] = (base, len);
        self.foreign_share[i] = share;
    }

    /// Unbind every foreign slot. Plans already submitted keep the addresses they were given.
    pub fn unbind_foreign(&mut self) {
        self.foreign.clear();
        self.foreign_share.clear();
    }

    fn share_error(&self, call: &'static str, status: Status) -> ShareError {
        ShareError::Call {
            call,
            status,
            name: self.status_name(status),
        }
    }

    fn new_share(&mut self, base: u64, len: u64, object: Handle) -> ShareId {
        let id = self.next_share;
        self.next_share = self.next_share.wrapping_add(1);
        self.shares.push(Share {
            id,
            base,
            len,
            object,
            adopted: false,
        });
        ShareId(id)
    }

    /// Takes device memory that [`ExtentMaker::alloc`] made (on another thread, where the
    /// driver's milliseconds disturb no tick) as shared memory of this adapter, to bind
    /// ([`GpuDevice::bind_shared`]) and read ([`GpuDevice::share_read`]). The maker exported
    /// it for the process that writes it ([`ExtentMaker::export`]). It is given up with
    /// [`GpuDevice::share_release`] like any share, and is then not freed here: it comes back
    /// from [`GpuDevice::share_surrendered`] when no plan in flight can read it any more, for
    /// the maker to free. `Err`: the context is lost; the allocation is handed back.
    pub fn share_adopt(&mut self, mem: Extent) -> Result<ShareId, Extent> {
        if self.lost.is_some() {
            return Err(mem);
        }
        let id = self.new_share(mem.addr, mem.len, std::ptr::null_mut());
        if let Some(s) = self.shares.last_mut() {
            s.adopted = true;
        }
        Ok(id)
    }

    /// Gives up shared memory that is this adapter's allocation (an export of
    /// [`GpuDevice::share_export`], or adopted) **without freeing it here**: its foreign
    /// slots are unbound now, and the allocation comes back from
    /// [`GpuDevice::share_surrendered`] when nothing queued reads it any more, for
    /// [`ExtentMaker::free`] on a thread that may wait. (A free is a call of the driver:
    /// 53 ms on the plant's card while decoder workers were making their contexts, which
    /// was the hub's tick thread's until 2026-12-04.) An import is released as by
    /// [`GpuDevice::share_release`]: unmapping it is this adapter's.
    pub fn share_hand_back(&mut self, id: ShareId) {
        if let Some(s) = self.shares.iter_mut().find(|s| s.id == id.0)
            && s.object.is_null()
        {
            s.adopted = true;
        }
        self.share_release(id);
    }

    /// An adopted share that was released and that nothing queued reads any more, if there is
    /// one: which share it was, and the allocation, for [`ExtentMaker::free`].
    pub fn share_surrendered(&mut self) -> Option<(ShareId, Extent)> {
        self.reap();
        self.surrendered.pop()
    }

    /// Allocates `len` bytes of device memory outside the arena, cleared, and exports them:
    /// another process opens the memory with the handle returned (CUDA IPC:
    /// [`cuda::IpcImport`]) and writes into it; this adapter's kernels read it through a
    /// foreign slot ([`GpuDevice::bind_shared`]). The memory is this adapter's: it stays valid
    /// whatever the other process does, until [`GpuDevice::share_release`].
    ///
    /// A driver allocation (milliseconds): made when the adapter is set up, not in a tick.
    /// Only CUDA exports; HIP returns [`ShareError::Call`] with status 801.
    pub fn share_export(
        &mut self,
        len: u64,
    ) -> Result<(ShareId, [u8; IPC_HANDLE_BYTES]), ShareError> {
        if self.lost.is_some() {
            return Err(ShareError::Lost);
        }
        let n = usize::try_from(len.max(1)).map_err(|_| ShareError::Range {
            off: 0,
            len,
            size: 0,
        })?;
        let mut base = 0u64;
        let mut handle = [0u8; IPC_HANDLE_BYTES];
        // SAFETY: out-pointers to locals; the context is current on this thread; `base` is the
        // start of the allocation just made when it is cleared, exported and, on a failure,
        // freed. Stream 0 is synchronized so that the fill has run before anyone reads.
        unsafe {
            let s = self.api.mem_alloc(&mut base, n);
            if s != SUCCESS {
                return Err(self.share_error("device alloc", s));
            }
            let mut s = self.api.memset_d8(base, 0, n, self.streams[0]);
            if s == SUCCESS {
                s = self.api.stream_sync(self.streams[0]);
            }
            let call = if s == SUCCESS {
                s = self.api.ipc_export(base, &mut handle);
                "export of device memory"
            } else {
                "memset"
            };
            if s != SUCCESS {
                let _ = self.api.mem_free(base);
                return Err(self.share_error(call, s));
            }
        }
        Ok((self.new_share(base, len, std::ptr::null_mut()), handle))
    }

    /// Maps `len` bytes of device memory of this card that another process made, named by a
    /// descriptor (a DMA-BUF: a VA-API decoder surface), into this adapter's context. The
    /// descriptor stays the caller's and may be closed after the call. The mapping holds the
    /// memory until [`GpuDevice::share_release`], whatever the other process does with it
    /// (its contents are the other process's to change, as with any shared memory).
    ///
    /// The caller has checked `len` against the descriptor's real size. Only HIP imports;
    /// CUDA returns [`ShareError::Call`] with status 801.
    pub fn share_import(
        &mut self,
        fd: std::os::fd::BorrowedFd<'_>,
        len: u64,
    ) -> Result<ShareId, ShareError> {
        use std::os::fd::AsRawFd;
        if self.lost.is_some() {
            return Err(ShareError::Lost);
        }
        if len == 0 {
            return Err(ShareError::Range {
                off: 0,
                len,
                size: 0,
            });
        }
        let (mut object, mut base) = (std::ptr::null_mut(), 0u64);
        // SAFETY: an open descriptor (borrowed for the call); out-pointers to locals; the
        // context is current on this thread.
        let s = unsafe {
            self.api
                .fd_import(fd.as_raw_fd(), len, &mut object, &mut base)
        };
        if s != SUCCESS {
            return Err(self.share_error("import of device memory", s));
        }
        Ok(self.new_share(base, len, object))
    }

    /// Bind `len` bytes at `off` of shared memory to foreign slot `slot`, so that handle
    /// records of a plan can name them (`tb_device::kernel::DevRef::foreign`). Safe where
    /// [`GpuDevice::bind_foreign`] is not: the adapter owns the memory and frees it only when
    /// no plan is in flight and no slot names it.
    pub fn bind_shared(
        &mut self,
        slot: u16,
        id: ShareId,
        off: u64,
        len: u64,
    ) -> Result<(), ShareError> {
        let sh = self
            .shares
            .iter()
            .find(|s| s.id == id.0)
            .ok_or(ShareError::Unknown)?;
        let (base, size) = (sh.base, sh.len);
        if len == 0 || off.checked_add(len).is_none_or(|e| e > size) {
            return Err(ShareError::Range { off, len, size });
        }
        self.set_foreign(slot, base + off, len, Some(id.0));
        Ok(())
    }

    /// Gives shared memory up: its foreign slots are unbound now; the memory is freed (an
    /// export) or unmapped (an import) as soon as no plan is in flight. An unknown share is
    /// ignored.
    pub fn share_release(&mut self, id: ShareId) {
        let Some(i) = self.shares.iter().position(|s| s.id == id.0) else {
            return;
        };
        let sh = self.shares.swap_remove(i);
        for (f, s) in self.foreign.iter_mut().zip(&mut self.foreign_share) {
            if *s == Some(id.0) {
                *f = (0, 0);
                *s = None;
            }
        }
        self.retired.push(sh);
        self.reap();
    }

    /// Frees released shares once nothing queued can still read them.
    fn reap(&mut self) {
        if !self.in_flight.is_empty() || self.retired.is_empty() {
            return;
        }
        for sh in std::mem::take(&mut self.retired) {
            if sh.adopted {
                self.surrendered.push((
                    ShareId(sh.id),
                    Extent {
                        addr: sh.base,
                        len: sh.len,
                    },
                ));
            } else {
                self.free_share(&sh);
            }
        }
    }

    fn free_share(&self, sh: &Share) {
        // SAFETY: `sh` is a share this adapter made and has not freed (it is removed from the
        // lists before this call); no plan in flight reads it (`reap`), or the streams were
        // synchronized or the context is lost (`teardown`). Statuses are ignored: on a lost
        // context the calls fail and the reset frees the memory.
        unsafe {
            if sh.object.is_null() {
                let _ = self.api.mem_free(sh.base);
            } else {
                let _ = self.api.fd_release(sh.object);
            }
        }
    }

    /// Copies `dst.len()` bytes at `off` of shared memory to the host, waiting for it (and for
    /// everything queued on the kernel stream before). For tests and diagnostics: the hot
    /// path reads shared memory with kernels.
    pub fn share_read(&mut self, id: ShareId, off: u64, dst: &mut [u8]) -> Result<(), ShareError> {
        if self.lost.is_some() {
            return Err(ShareError::Lost);
        }
        let sh = self
            .shares
            .iter()
            .find(|s| s.id == id.0)
            .ok_or(ShareError::Unknown)?;
        let (base, size, len) = (sh.base, sh.len, dst.len() as u64);
        if len == 0 || off.checked_add(len).is_none_or(|e| e > size) {
            return Err(ShareError::Range { off, len, size });
        }
        // SAFETY: the source range lies inside the share (checked above); the destination is
        // the caller's slice, which outlives the copy because the stream is synchronized
        // before this returns.
        let s = unsafe {
            let s = self.api.dtoh(
                dst.as_mut_ptr().cast(),
                base + off,
                dst.len(),
                self.streams[0],
            );
            if s == SUCCESS {
                self.api.stream_sync(self.streams[0])
            } else {
                // (still drain the stream: nothing may read `dst` after this returns)
                let _ = self.api.stream_sync(self.streams[0]);
                s
            }
        };
        if s != SUCCESS {
            return Err(self.share_error("read of shared memory", s));
        }
        Ok(())
    }

    /// Whether the context was lost and [`GpuDevice::restore`] is needed.
    pub fn is_lost(&self) -> bool {
        self.lost.is_some()
    }

    /// Destroy the context's objects and make them again: after `DeviceError::Lost`, or at any
    /// time. The primary context is reset (every allocation of it is freed by the runtime, the
    /// pinned arena included), then made again with the same arena sizes and image. Plans in
    /// flight are forgotten (their tickets become unknown), the host arena is zeroed and may
    /// move, the device arena is cleared, every extent is unmapped and its allocation gone
    /// (an [`ExtentMaker`] of before needs [`ExtentMaker::reset`]). If it fails, the adapter
    /// stays lost (no host arena,
    /// every submit `Lost`) and `restore` may be tried again.
    ///
    /// After a fault on the device this cannot succeed where the runtime keeps the fault for
    /// the process (CUDA: driver 595 returns 700 from `cuDevicePrimaryCtxRetain` and
    /// `cuCtxCreate` after `cuDevicePrimaryCtxReset`), and `restore` returns
    /// [`GpuError::ProcessPoisoned`]. The process must then be restarted; a restore succeeds
    /// after losses that do not poison the process (a context destroyed or reset by another
    /// part of the process) and on a healthy context.
    pub fn restore(&mut self) -> Result<(), GpuError> {
        tracing::warn!(runtime = R::NAME, lost = ?self.lost, "making the GPU context again");
        self.teardown(true);
        self.lost = Some(R::CONTEXT_IS_DESTROYED);
        self.setup()?;
        self.lost = None;
        Ok(())
    }

    fn status_name(&self, s: Status) -> String {
        self.api
            .status_name(s)
            .unwrap_or_else(|| "unknown".to_owned())
    }

    fn call_error(&self, c: runtime::Call) -> GpuError {
        if R::poisons_process(c.status) {
            GpuError::ProcessPoisoned { status: c.status }
        } else {
            GpuError::Call {
                call: c.call,
                status: c.status,
                name: self.status_name(c.status),
            }
        }
    }

    fn ck(&self, call: &'static str, status: Status) -> Result<(), GpuError> {
        runtime::call(call, status).map_err(|c| self.call_error(c))
    }

    /// Enter the primary context, load the image, make streams, events and arenas. Every
    /// object made is recorded in `self` as soon as it exists, so that `teardown` frees
    /// exactly what was made, also after a failure half-way.
    fn setup(&mut self) -> Result<(), GpuError> {
        let null = std::ptr::null_mut();
        // SAFETY: `device` is the handle `init` returned; on success the context stays
        // entered until `teardown`.
        let ctx = unsafe { self.api.enter(self.device) }.map_err(|c| self.call_error(c))?;
        self.retained = true;
        self.ctx = ctx;
        let mut module = null;
        // SAFETY: the image is the runtime's own format, which `module_load` checks it can
        // read to its end; the out-pointer is to a local.
        let s = unsafe { self.api.module_load(&mut module, self.image.image) };
        self.ck("module load", s)?;
        self.module = module;
        self.functions.clear();
        for kernel in Kernel::NAMES {
            let symbol = self
                .image
                .symbols
                .lines()
                .filter_map(|l| l.split_once(' '))
                .find_map(|(n, s)| (n == *kernel).then_some(s.trim()))
                .ok_or(GpuError::MissingKernel(kernel))?;
            let c = CString::new(symbol).map_err(|_| GpuError::MissingKernel(kernel))?;
            let mut f = null;
            // SAFETY: `module` is the module loaded above; `c` is NUL-terminated and lives
            // across the call.
            let s = unsafe { self.api.module_function(&mut f, self.module, c.as_ptr()) };
            if s != SUCCESS {
                return Err(GpuError::MissingKernel(kernel));
            }
            self.functions.push(f);
        }
        let mut host: *mut c_void = null;
        // SAFETY: out-pointers to fields and locals; sizes are the arena sizes (at least one
        // byte each, so that the handles are never null); the host arena has `arenas.host`
        // bytes when it is zeroed; stream 0 exists before the fill queued on it.
        unsafe {
            for i in 0..StreamId::COUNT {
                let mut s = null;
                self.ck("stream create", self.api.stream_create(&mut s, false))?;
                self.streams[i] = s;
            }
            for i in 0..EventId::COUNT {
                let mut e = null;
                self.ck("event create", self.api.event_create(&mut e, false, false))?;
                self.events[i] = e;
            }
            let dev_len = self.arenas.device.max(1) as usize;
            let mut base = 0;
            self.ck("device alloc", self.api.mem_alloc(&mut base, dev_len))?;
            self.dev_base = base;
            match self.host_map.clone() {
                None => {
                    self.ck(
                        "pinned host alloc",
                        self.api
                            .host_alloc(&mut host, self.arenas.host.max(1) as usize),
                    )?;
                    self.host_base = host.cast();
                    std::ptr::write_bytes(self.host_base, 0, self.arenas.host as usize);
                }
                // A mapping of our own: zeros (new, or after a restore given back to the
                // system, which hands zero pages out again), its head page-locked. Without
                // the lock the arena works all the same, more slowly: said, not fatal.
                Some(map) => {
                    map.zero();
                    self.host_base = map.base;
                    if self.host_pinned > 0 {
                        let s = self
                            .api
                            .host_register(map.base.cast(), self.host_pinned as usize);
                        self.host_head_registered = s == SUCCESS;
                        if s != SUCCESS {
                            tracing::warn!(
                                runtime = R::NAME,
                                status = s,
                                bytes = self.host_pinned,
                                "the host arena's head could not be page-locked: copies \
                                 to and from the card go through the runtime's own memory"
                            );
                        }
                    }
                }
            }
            self.ck(
                "memset",
                self.api
                    .memset_d8(self.dev_base, 0, dev_len, self.streams[0]),
            )?;
            self.ck("stream synchronize", self.api.stream_sync(self.streams[0]))?;
        }
        Ok(())
    }

    /// Free everything `setup` made; with `reset`, also reset the primary context (after a
    /// lost context, so that its broken state goes with it). Statuses are ignored: on a lost
    /// context the calls fail, and the reset frees what they could not.
    fn teardown(&mut self, reset: bool) {
        let null = std::ptr::null_mut();
        let api = &self.api;
        // SAFETY: every handle is either null (never made: skipped) or one `setup` or
        // `slot_for` made and nothing has freed. Streams are synchronized before the memory
        // they may still be using is freed. Each handle is set to null after it is freed.
        // An extent's address is 0 or an allocation of this context that the adapter owns
        // (an `Extent` given to `extent_adopt`).
        unsafe {
            if self.lost.is_none() {
                for s in self.streams {
                    if !s.is_null() {
                        let _ = api.stream_sync(s);
                    }
                }
            }
            if let Some(map) = self.host_map.as_ref() {
                // (the mapping stays, for a restore and for the ranges others hold; what the
                // runtime had page-locked of it by range goes with the context)
                if self.host_head_registered {
                    let _ = api.host_unregister(map.base.cast());
                    self.host_head_registered = false;
                }
            } else if !self.host_base.is_null() {
                let _ = api.host_free(self.host_base.cast());
                self.host_base = std::ptr::null_mut();
            }
            if self.dev_base != 0 {
                let _ = api.mem_free(self.dev_base);
                self.dev_base = 0;
            }
            for m in &mut self.ext_mem {
                if m.0 != 0 {
                    let _ = api.mem_free(m.0);
                    *m = (0, 0);
                }
            }
            for sh in self.shares.drain(..).chain(self.retired.drain(..)) {
                if sh.object.is_null() {
                    let _ = api.mem_free(sh.base);
                } else {
                    let _ = api.fd_release(sh.object);
                }
            }
            for slot in &self.slots {
                for e in [slot.done, slot.start, slot.end] {
                    if !e.is_null() {
                        let _ = api.event_destroy(e);
                    }
                }
            }
            for e in self.events.iter_mut().chain(&mut self.kernel_events) {
                if !e.is_null() {
                    let _ = api.event_destroy(*e);
                    *e = null;
                }
            }
            for s in self.streams.iter_mut().chain([&mut self.aux_stream]) {
                if !s.is_null() {
                    let _ = api.stream_destroy(*s);
                    *s = null;
                }
            }
            if !self.module.is_null() {
                let _ = api.module_unload(self.module);
                self.module = null;
            }
            if self.retained {
                api.leave(self.device);
                self.retained = false;
                self.ctx = null;
            }
            if reset {
                api.reset(self.device);
            }
        }
        self.slots.clear();
        self.functions.clear();
        self.in_flight.clear();
        self.foreign.clear();
        self.foreign_share.clear();
        self.ext.unmap_all();
    }

    /// A free slot with the events a plan needs, made if there is none yet.
    fn slot_for(&mut self, timed: bool) -> Result<usize, Status> {
        let i = match self.slots.iter().position(|s| !s.busy) {
            Some(i) => i,
            None => {
                let null = std::ptr::null_mut();
                let mut done = null;
                // SAFETY: out-pointer to a local. The completion event sleeps in a synchronize
                // (the context's blocking-sync flag covers stream waits, this flag the event's)
                // and keeps no time stamp.
                ok(unsafe { self.api.event_create(&mut done, true, false) })?;
                self.slots.push(Slot {
                    done,
                    start: null,
                    end: null,
                    busy: false,
                });
                self.slots.len() - 1
            }
        };
        if timed && self.slots[i].start.is_null() {
            let (mut start, mut end) = (std::ptr::null_mut(), std::ptr::null_mut());
            // SAFETY: out-pointers to locals; timing events. Each is stored as soon as it
            // exists, so that teardown destroys it.
            unsafe {
                ok(self.api.event_create(&mut start, false, true))?;
                self.slots[i].start = start;
                ok(self.api.event_create(&mut end, false, true))?;
                self.slots[i].end = end;
            }
        }
        self.slots[i].busy = true;
        Ok(i)
    }

    /// Queue the steps. Returns the first error with its step; earlier steps stay queued.
    fn queue(&mut self, plan: &Plan) -> Result<(), DeviceError> {
        if self.kernel_timing {
            for k in 0..2 {
                if self.kernel_events[k].is_null() {
                    let mut e = std::ptr::null_mut();
                    // SAFETY: out-pointer to a local; a timing event, stored as soon as it
                    // exists, so that teardown destroys it.
                    let s = unsafe { self.api.event_create(&mut e, false, true) };
                    ok(s).map_err(|s| device_error::<R>(0, s))?;
                    self.kernel_events[k] = e;
                }
            }
        }
        let api = &self.api;
        for (i, step) in plan.steps.iter().enumerate() {
            let stream = self.streams[usize::from(step.stream.0)];
            if self.kernel_timing
                && let Op::Launch(l) = step.op
            {
                let [start, end] = self.kernel_events;
                let mut args = l.kernel.resolve_with(&|b| self.addr(b));
                let mut ptrs = args.pointers();
                let mut ms: f32 = 0.0;
                // SAFETY: as for the launch below; the events are the two made above, and the
                // elapsed time is asked for after the wait for the stream they were recorded on.
                let status = unsafe {
                    let mut s = api.event_record(start, stream);
                    if s == SUCCESS {
                        s = api.launch(
                            self.functions[l.kernel.index()],
                            l.grid,
                            l.block,
                            stream,
                            ptrs.as_mut_ptr(),
                        );
                    }
                    if s == SUCCESS {
                        s = api.event_record(end, stream);
                    }
                    if s == SUCCESS {
                        s = api.stream_sync(stream);
                    }
                    if s == SUCCESS {
                        s = api.event_elapsed(&mut ms, start, end);
                    }
                    s
                };
                if status != SUCCESS {
                    return Err(device_error::<R>(i, status));
                }
                self.kernel_ns[l.kernel.index()] += (f64::from(ms) * 1e6).round() as u64;
                continue;
            }
            // SAFETY: (all arms) the plan was validated against the arena sizes and the mapped
            // extents, so every device region lies in the device allocation or in one mapped
            // extent's (`addr` gives its address there) and every host address in the pinned
            // allocation. The arenas are owned by `self` and alive until teardown (after all
            // streams are synchronized); an extent's allocation is the adapter's while it is
            // mapped (`extent_adopt` took the `Extent`, at least an extent long) and is handed
            // back only when no plan is in flight (`extent_release`). Streams, events and
            // functions are
            // the handles made in `setup`. The runtime copies kernel arguments and the 2-D copy
            // descriptor during the call, so pointers into `args` need to live only across it.
            let status = unsafe {
                match step.op {
                    Op::Fill { dst, byte } => {
                        api.memset_d8(self.addr(dst), byte, dst.len as usize, stream)
                    }
                    // The handles were resolved in place by `submit_keyed` before anything was
                    // queued: from here it is a copy like any other.
                    Op::Upload { dst, src } | Op::UploadRefs { dst, src, .. } => api.htod(
                        self.addr(dst),
                        self.host_base.add(src.off as usize).cast(),
                        src.len as usize,
                        stream,
                    ),
                    Op::Copy { dst, src } => {
                        api.dtod(self.addr(dst), self.addr(src), src.len as usize, stream)
                    }
                    Op::Download { dst, src } => api.dtoh(
                        self.host_base.add(dst.off as usize).cast(),
                        self.addr(src),
                        src.len as usize,
                        stream,
                    ),
                    Op::Upload2d {
                        dst,
                        dst_pitch,
                        src,
                        src_pitch,
                        width,
                        rows,
                    } => api.htod_2d(
                        self.addr(dst),
                        dst_pitch as usize,
                        self.host_base.add(src.off as usize).cast(),
                        src_pitch as usize,
                        width as usize,
                        rows as usize,
                        stream,
                    ),
                    Op::Launch(l) => {
                        // Every argument by its own segment: a launch may name a batch's
                        // planes in an extent and an overlay's in the arena.
                        let mut args = l.kernel.resolve_with(&|b| self.addr(b));
                        let mut ptrs = args.pointers();
                        api.launch(
                            self.functions[l.kernel.index()],
                            l.grid,
                            l.block,
                            stream,
                            ptrs.as_mut_ptr(),
                        )
                    }
                    Op::Record(e) => api.event_record(self.events[usize::from(e.0)], stream),
                    Op::WaitFor(e) => api.stream_wait_event(stream, self.events[usize::from(e.0)]),
                }
            };
            if status != SUCCESS {
                return Err(device_error::<R>(i, status));
            }
        }
        Ok(())
    }

    /// Queue a plan whose waits are accounted under `class` (0 to 255, the caller's numbering
    /// of its phases, as the C++ numbers its three waits) for the hybrid wait. `submit` keys on
    /// the plan's wait stream and length instead.
    pub fn submit_class(&mut self, plan: &Plan, class: u8) -> Result<Ticket, DeviceError> {
        self.submit_keyed(plan, wait::explicit_class(class))
    }

    fn submit_keyed(&mut self, plan: &Plan, class: u64) -> Result<Ticket, DeviceError> {
        if let Some(code) = self.lost {
            return Err(DeviceError::Lost { code });
        }
        plan.validate_in(self.arenas, &self.ext)?;
        if self.in_flight.len() >= MAX_IN_FLIGHT {
            return Err(DeviceError::BadPlan {
                step: 0,
                what: "too many plans in flight (tickets not waited for)",
            });
        }
        // Handle records become addresses, in the host arena, before anything is queued: a
        // handle that cannot be resolved rejects the plan whole.
        for (i, step) in plan.steps.iter().enumerate() {
            if let Op::UploadRefs { src, kind, .. } = step.op {
                let foreign = &self.foreign;
                // (a handle names a byte: a region of one)
                let arena = |off: u64| {
                    let b = DevBuf::new(off, 1);
                    self.ext.segment(b).map(|_| self.addr(b))
                };
                let lookup = |slot: u16| {
                    foreign
                        .get(usize::from(slot))
                        .copied()
                        .filter(|&(_, len)| len > 0)
                };
                // SAFETY: the plan was validated, so `src` lies inside the pinned host arena,
                // which `self` owns; no other reference to the arena exists while `&mut self`
                // is held, and the protocol's rule keeps the device from reading this region
                // (it is named by no plan in flight).
                let bytes = unsafe {
                    std::slice::from_raw_parts_mut(
                        self.host_base.add(src.off as usize),
                        src.len as usize,
                    )
                };
                kind.resolve(bytes, &arena, &lookup)
                    .map_err(|what| DeviceError::BadPlan { step: i, what })?;
            }
        }
        let timed = self.timing;
        if plan.steps.is_empty() && !timed {
            // A plan without steps is a wait for its stream (the host's wait for the upload
            // stream at the start of a tick, a settle). An event recorded on an idle stream
            // costs a round trip to the device before it reads as complete (measured on CUDA:
            // about 30 us per tick, 0.5 to 1 % of a free-running tick); asking the stream
            // itself returns at once when it is idle, as the C++ `cudaStreamSynchronize` does.
            let ticket = Ticket(self.next_ticket);
            self.next_ticket += 1;
            self.in_flight.push(InFlight {
                ticket,
                slot: NO_SLOT,
                stream: self.streams[usize::from(plan.wait.0)],
                class,
                steps: 0,
                timed: false,
                submitted: self.now(),
                failed: None,
            });
            return Ok(ticket);
        }
        let slot = self.slot_for(timed).map_err(|s| device_error::<R>(0, s))?;
        let Slot {
            done, start, end, ..
        } = self.slots[slot];
        let wait_stream = self.streams[usize::from(plan.wait.0)];
        let n = plan.steps.len();
        let mut failed = if timed {
            // SAFETY: the events are the slot's, made by `slot_for` (start and end when
            // `timed`); the stream is one of `setup`'s.
            let s = unsafe { self.api.event_record(start, wait_stream) };
            ok(s).err().map(|s| device_error::<R>(0, s))
        } else {
            None
        };
        if failed.is_none() {
            failed = self.queue(plan).err();
        }
        // The completion event goes behind whatever was queued, also after a failure, so that
        // the wait drains the stream before it reports. Not on a lost context: nothing runs.
        if !matches!(failed, Some(DeviceError::Lost { .. })) {
            // SAFETY: as above.
            let s = unsafe {
                if timed {
                    let s = self.api.event_record(end, wait_stream);
                    if s != SUCCESS {
                        s
                    } else {
                        self.api.event_record(done, wait_stream)
                    }
                } else {
                    self.api.event_record(done, wait_stream)
                }
            };
            if let Err(s) = ok(s) {
                failed = failed.or(Some(device_error::<R>(n, s)));
            }
        }
        if let Some(e) = &failed {
            if let DeviceError::Lost { code } = e {
                self.lost = Some(*code);
            }
            if let DeviceError::Failed { code, .. } | DeviceError::Lost { code } = e {
                tracing::warn!(error = %e, status = %self.status_name(*code), "queueing a plan failed");
            }
        }
        let ticket = Ticket(self.next_ticket);
        self.next_ticket += 1;
        self.in_flight.push(InFlight {
            ticket,
            slot,
            stream: wait_stream,
            class,
            steps: n,
            timed,
            submitted: self.now(),
            failed,
        });
        Ok(ticket)
    }

    /// Wait for a completion event or a stream in the current mode. `Err(())`: the timeout
    /// passed first.
    fn wait_event(
        &mut self,
        target: Target,
        class: u64,
        timeout: Option<Nanos>,
    ) -> Result<Status, ()> {
        let query = |api: &R| {
            // SAFETY: an event is a slot's completion event, made in `slot_for` and recorded
            // by `submit_keyed`; a stream is one of `setup`'s. Both live until teardown, which
            // takes `&mut self`.
            unsafe {
                match target {
                    Target::Event(done) => api.event_query(done),
                    Target::Stream(s) => api.stream_query(s),
                }
            }
        };
        let block = |api: &R| {
            // SAFETY: as for `query`.
            unsafe {
                match target {
                    Target::Event(done) => api.event_sync(done),
                    Target::Stream(s) => api.stream_sync(s),
                }
            }
        };
        let limit = timeout.map(|t| t.0 as f64 * 1e-9);
        let t0 = Instant::now();
        let secs = |t: Instant| t.elapsed().as_secs_f64();
        // Never panics: a negative or NaN length sleeps for nothing.
        let sleep = |d: f64| std::thread::sleep(Duration::try_from_secs_f64(d).unwrap_or_default());
        let pause = |left: f64| sleep(left.clamp(0.0, 50e-6));
        let status = match self.mode {
            WaitMode::Blocking => match limit {
                None => block(&self.api),
                Some(l) => loop {
                    let s = query(&self.api);
                    if s != R::NOT_READY {
                        break s;
                    }
                    if secs(t0) >= l {
                        return Err(());
                    }
                    pause(l - secs(t0));
                },
            },
            WaitMode::Hybrid => {
                let mut plan = Schedule::of(self.stats.ema(class));
                if matches!(target, Target::Stream(_)) {
                    // What is left of a stream's work at an arbitrary moment (the frame
                    // upload at the start of the next tick) varies from call to call, unlike
                    // the length of a phase: a nap sized by the average overshoots. Poll.
                    plan.nap = 0.0;
                }
                if plan.nap > 0.0 {
                    sleep(limit.map_or(plan.nap, |l| plan.nap.min(l)));
                }
                loop {
                    let s = query(&self.api);
                    if s != R::NOT_READY {
                        break s;
                    }
                    let el = secs(t0);
                    if limit.is_some_and(|l| el >= l) {
                        return Err(());
                    }
                    if el > plan.block_after {
                        // Not as expected: block (with a limit, sleep in short steps instead).
                        match limit {
                            None => break block(&self.api),
                            Some(l) => pause(l - el),
                        }
                    }
                }
            }
        };
        if status == SUCCESS {
            self.stats.update(class, secs(t0));
        }
        Ok(status)
    }
}

impl CudaDevice {
    /// The CUDA context the adapter works in (the device's primary context), as the driver's
    /// `CUcontext` handle, for code that must put its own work into the same context (the
    /// decoders: two contexts time-slice even inside one process). Null after a failed restore.
    pub fn context(&self) -> *mut c_void {
        self.ctx
    }
}

impl<R: Runtime> Device for GpuDevice<R> {
    fn arenas(&self) -> ArenaSizes {
        self.arenas
    }
    fn extent_map(&self) -> Option<&ExtentMap> {
        (self.ext.ext_len() != 0).then_some(&self.ext)
    }
    fn host(&self) -> &[u8] {
        if self.host_base.is_null() {
            // Only after a failed `restore`: there is no host arena.
            return &[];
        }
        // SAFETY: `host_base` is the pinned allocation of `arenas.host` bytes (at least one
        // byte was allocated), initialized in `setup`, alive until teardown, which takes
        // `&mut self`. The runtime writes to it only for downloads of plans in flight; the
        // protocol forbids reading those regions before the completion (tb_device::Device).
        unsafe { std::slice::from_raw_parts(self.host_base, self.arenas.host as usize) }
    }
    fn host_mut(&mut self) -> &mut [u8] {
        if self.host_base.is_null() {
            return &mut [];
        }
        // SAFETY: as in `host`; `&mut self` makes this the only reference from Rust.
        unsafe { std::slice::from_raw_parts_mut(self.host_base, self.arenas.host as usize) }
    }
    fn now(&self) -> Nanos {
        Nanos(u64::try_from(self.epoch.elapsed().as_nanos()).unwrap_or(u64::MAX))
    }
    fn submit(&mut self, plan: &Plan) -> Result<Ticket, DeviceError> {
        self.submit_keyed(plan, wait::implicit_class(plan.wait.0, plan.steps.len()))
    }
    fn wait(&mut self, ticket: Ticket, timeout: Option<Nanos>) -> Completion {
        let Some(i) = self.in_flight.iter().position(|f| f.ticket == ticket) else {
            let t = self.now();
            return Completion {
                ticket,
                status: Err(DeviceError::UnknownTicket),
                submitted: t,
                finished: t,
            };
        };
        let f = &self.in_flight[i];
        let (slot, class, submitted, steps, timed) =
            (f.slot, f.class, f.submitted, f.steps, f.timed);
        let lost_at_queue = matches!(f.failed, Some(DeviceError::Lost { .. }));
        let status = if lost_at_queue {
            SUCCESS
        } else {
            let target = if slot == NO_SLOT {
                Target::Stream(f.stream)
            } else {
                Target::Event(self.slots[slot].done)
            };
            match self.wait_event(target, class, timeout) {
                Ok(s) => s,
                Err(()) => {
                    return Completion {
                        ticket,
                        status: Err(DeviceError::Timeout),
                        submitted,
                        finished: self.now(),
                    };
                }
            }
        };
        let f = self.in_flight.swap_remove(i);
        if let Some(s) = self.slots.get_mut(slot) {
            s.busy = false;
        }
        self.reap();
        let status = match (f.failed, status) {
            (Some(e), _) => Err(e),
            (None, SUCCESS) => Ok(()),
            // An asynchronous error surfaces at the wait; which step caused it is not known,
            // so it is reported at the end of the plan.
            (None, s) => Err(device_error::<R>(steps, s)),
        };
        if let Err(DeviceError::Lost { code }) = status {
            self.lost = Some(code);
        }
        if status.is_ok() && timed {
            let mut ms: f32 = 0.0;
            let Slot { start, end, .. } = self.slots[slot];
            // SAFETY: both are timing events of this slot, recorded around the plan, which has
            // completed (its completion event follows `end` on the same stream).
            if unsafe { self.api.event_elapsed(&mut ms, start, end) } == SUCCESS {
                self.last_time = Some((ticket, Nanos((f64::from(ms) * 1e6).round() as u64)));
            }
        }
        Completion {
            ticket,
            status,
            submitted,
            finished: self.now(),
        }
    }
}

impl<R: Runtime> Drop for GpuDevice<R> {
    fn drop(&mut self) {
        self.teardown(false);
    }
}

/// A device allocation for an extent: made by [`ExtentMaker::alloc`], owned by whoever holds
/// the value. An adapter takes it with [`GpuDevice::extent_adopt`] and hands it back with
/// [`GpuDevice::extent_release`]; [`ExtentMaker::free`] ends it. One that is dropped instead
/// stays allocated until the context ends.
#[derive(Debug, PartialEq, Eq)]
pub struct Extent {
    addr: u64,
    len: u64,
}

impl Extent {
    /// The device address of the first byte.
    pub fn addr(&self) -> u64 {
        self.addr
    }
    /// Bytes asked for.
    pub fn size(&self) -> u64 {
        self.len
    }
}

/// Makes and frees the device allocations of extents ([`GpuDevice::extent_maker`]) on a thread
/// other than the adapter's: an allocation and its clearing take milliseconds, which a tick
/// does not have. It has its own load of the runtime's library and its own stream; the
/// device's primary context, which every thread of the process shares, is made current on the
/// thread that calls, at its first call there.
///
/// Drop it on the thread that used it (elsewhere its stream is left to the context's end).
pub struct ExtentMaker<R: Runtime> {
    api: R,
    device: i32,
    /// The thread on which the context was last made current by this value.
    thread: Option<std::thread::ThreadId>,
    /// How often `enter` succeeded (each is left again on drop).
    enters: u32,
    /// The stream the clears run on; null until the first call.
    stream: Handle,
}

// SAFETY: the one field that is not `Send` is the stream's handle. The runtime ties a stream to
// its context, not to a thread: any thread on which that context is current may use it, and
// `ready` makes it current on the calling thread before every use.
unsafe impl<R: Runtime + Send> Send for ExtentMaker<R> {}

impl<R: Runtime> std::fmt::Debug for ExtentMaker<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExtentMaker")
            .field("runtime", &R::NAME)
            .field("device", &self.device)
            .finish()
    }
}

impl<R: Runtime> ExtentMaker<R> {
    fn error(&self, call: &'static str, status: Status) -> GpuError {
        if R::poisons_process(status) {
            GpuError::ProcessPoisoned { status }
        } else {
            GpuError::Call {
                call,
                status,
                name: self
                    .api
                    .status_name(status)
                    .unwrap_or_else(|| "unknown".to_owned()),
            }
        }
    }

    /// Free and total memory of the card in bytes, as [`GpuDevice::mem_info`] reads them:
    /// read here so that the adapter's thread does not ask the driver.
    pub fn mem_info(&mut self) -> Option<(u64, u64)> {
        self.ready().ok()?;
        let (mut free, mut total) = (0usize, 0usize);
        // SAFETY: out-pointers to locals; `ready` made the context current on this thread.
        let s = unsafe { self.api.mem_info(&mut free, &mut total) };
        (s == SUCCESS).then_some((free as u64, total as u64))
    }

    /// The context current on this thread and the stream made.
    fn ready(&mut self) -> Result<(), GpuError> {
        let me = std::thread::current().id();
        if self.thread != Some(me) {
            // SAFETY: `device` is the handle the adapter's `init` returned (the same in every
            // load of the library); the runtime is initialized, because the adapter exists.
            unsafe { self.api.enter(self.device) }.map_err(|c| self.error(c.call, c.status))?;
            self.enters += 1;
            self.thread = Some(me);
        }
        if self.stream.is_null() {
            let mut s = std::ptr::null_mut();
            // SAFETY: the out-pointer is to a local; the context is current on this thread
            // (above). Non-blocking: work on it neither waits for the default stream nor holds
            // it up.
            let status = unsafe { self.api.stream_create(&mut s, true) };
            if status != SUCCESS {
                return Err(self.error("stream create", status));
            }
            self.stream = s;
        }
        Ok(())
    }

    /// Allocate `len` bytes of device memory and clear them, waiting for the clear: when the
    /// allocation is returned nothing is queued on the memory. Milliseconds: on a thread that
    /// may wait.
    pub fn alloc(&mut self, len: u64) -> Result<Extent, GpuError> {
        let mem = self.alloc_uncleared(len)?;
        self.clear(mem)
    }

    /// A handle by which another process opens the allocation `mem` (CUDA IPC:
    /// [`cuda::IpcImport`]) and writes into it. `None`: this runtime does not export (HIP).
    pub fn export(&mut self, mem: &Extent) -> Option<Result<[u8; IPC_HANDLE_BYTES], GpuError>> {
        if let Err(e) = self.ready() {
            return Some(Err(e));
        }
        let mut handle = [0u8; IPC_HANDLE_BYTES];
        // SAFETY: the context is current on this thread (`ready`); `mem` is a live allocation
        // of it (held by reference); the out-pointer is to a local.
        let s = unsafe { self.api.ipc_export(mem.addr, &mut handle) };
        match s {
            SUCCESS => Some(Ok(handle)),
            // the runtime's "not supported"
            801 => None,
            s => Some(Err(self.error("export of device memory", s))),
        }
    }

    /// Allocate `len` bytes of device memory and do not clear them: for memory whose user
    /// writes every byte before reading it, or clears it itself ([`ExtentMaker::clear`]).
    pub fn alloc_uncleared(&mut self, len: u64) -> Result<Extent, GpuError> {
        self.ready()?;
        let n = usize::try_from(len.max(1)).map_err(|_| GpuError::Extents("length"))?;
        let mut base = 0u64;
        // SAFETY: the context is current on this thread (`ready`); the out-pointer is to a
        // local.
        let s = unsafe { self.api.mem_alloc(&mut base, n) };
        if s != SUCCESS {
            return Err(self.error("device alloc", s));
        }
        Ok(Extent { addr: base, len })
    }

    /// Clear an allocation nothing uses yet, waiting for the clear; on a failure it is freed.
    pub fn clear(&mut self, mem: Extent) -> Result<Extent, GpuError> {
        self.ready()?;
        let (base, n) = (mem.addr, mem.len.max(1) as usize);
        // SAFETY: the context is current on this thread and the stream is this value's
        // (`ready`); `base .. base + n` is an allocation of this maker that nothing else
        // names yet (it is held by value) when it is cleared and, on a failure, freed (after
        // the stream has drained).
        unsafe {
            let mut s = self.api.memset_d8(base, 0, n, self.stream);
            let call = if s == SUCCESS {
                s = self.api.stream_sync(self.stream);
                "stream synchronize"
            } else {
                let _ = self.api.stream_sync(self.stream);
                "memset"
            };
            if s != SUCCESS {
                let _ = self.api.mem_free(base);
                return Err(self.error(call, s));
            }
        }
        Ok(mem)
    }

    /// Free an allocation: one never adopted, or handed back by
    /// [`GpuDevice::extent_release`].
    pub fn free(&mut self, mem: Extent) -> Result<(), GpuError> {
        self.ready()?;
        // SAFETY: the context is current on this thread (`ready`). `mem` is an allocation of
        // `alloc` that nothing uses: it is not mapped (the adapter holds the value of a mapped
        // one and hands it back only when no plan is in flight) and, taken by value, is freed
        // once. One of a context that a restore destroyed is an address the runtime does not
        // know, which it refuses with a status.
        let s = unsafe { self.api.mem_free(mem.addr) };
        if s != SUCCESS {
            return Err(self.error("device free", s));
        }
        Ok(())
    }

    /// Page-lock a range of the adapter's host arena, so that copies between it and the card
    /// are as with pinned memory. Milliseconds: on a thread that may wait. The range works
    /// without it, more slowly.
    pub fn pin(&mut self, r: &HostRange) -> Result<(), GpuError> {
        self.ready()?;
        // SAFETY: the context is current on this thread (`ready`). The range is whole pages
        // of a mapping that `r` keeps alive; registering it changes none of its bytes, so
        // whatever reads or writes it meanwhile is not disturbed.
        let s = unsafe { self.api.host_register(r.ptr(), r.len) };
        if s != SUCCESS {
            return Err(self.error("host register", s));
        }
        Ok(())
    }

    /// End the page lock of a range ([`ExtentMaker::pin`]; a range that was never locked is
    /// taken too) and give its pages back to the system: it reads as zeros afterwards, and
    /// costs no memory until it is written again.
    ///
    /// The protocol (as for a download, whose region is not read before its completion): the
    /// range is out of use. No plan in flight names it, and its owner neither reads nor
    /// writes it from the moment it hands the range over until it is in use again. The
    /// mapping itself stays (the range keeps it), so the worst a breach does is zeros read
    /// or a write lost.
    pub fn unpin(&mut self, r: &HostRange, locked: bool) -> Result<(), GpuError> {
        let s = if locked {
            self.ready()?;
            // SAFETY: the context is current on this thread; the range was registered at
            // this address by `pin` (`locked`), and no copy uses it (the protocol above). A
            // range that was not registered is refused by the runtime with a status.
            unsafe { self.api.host_unregister(r.ptr()) }
        } else {
            SUCCESS
        };
        // SAFETY: whole pages of a private anonymous mapping that `r` keeps alive: the call
        // unmaps nothing, it drops the pages' contents (zeros at the next read), which by
        // the protocol above nobody reads or writes now.
        unsafe {
            libc::madvise(r.ptr(), r.len, libc::MADV_DONTNEED);
        }
        if s != SUCCESS {
            return Err(self.error("host unregister", s));
        }
        Ok(())
    }

    /// Forget the stream and the thread: after [`GpuDevice::restore`], which destroyed the
    /// context the stream was in (and every allocation: none is to be freed). The next call
    /// enters the new context.
    pub fn reset(&mut self) {
        self.stream = std::ptr::null_mut();
        self.thread = None;
    }
}

impl<R: Runtime> Drop for ExtentMaker<R> {
    fn drop(&mut self) {
        // SAFETY: the stream is null or the one `ready` made, destroyed only where its context
        // is current (the thread of the last call); `leave` gives back what each `enter` of
        // `ready` took. Statuses are ignored: the context may be lost or gone.
        unsafe {
            if !self.stream.is_null() && self.thread == Some(std::thread::current().id()) {
                let _ = self.api.stream_sync(self.stream);
                let _ = self.api.stream_destroy(self.stream);
            }
            for _ in 0..self.enters {
                self.api.leave(self.device);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_map_to_errors() {
        for lost in [700, 709] {
            assert_eq!(
                device_error::<Cuda>(3, lost),
                DeviceError::Lost { code: lost }
            );
            assert_eq!(
                device_error::<Hip>(3, lost),
                DeviceError::Lost { code: lost }
            );
        }
        assert_eq!(
            device_error::<Cuda>(3, 701),
            DeviceError::Failed { step: 3, code: 701 }
        );
        assert_eq!(
            device_error::<Hip>(3, 701),
            DeviceError::Failed { step: 3, code: 701 }
        );
        // Codes the adapter has no name for stay values.
        for code in [-7, 123_456] {
            assert_eq!(
                device_error::<Cuda>(0, code),
                DeviceError::Failed { step: 0, code }
            );
            assert_eq!(
                device_error::<Hip>(0, code),
                DeviceError::Failed { step: 0, code }
            );
        }
    }

    fn no_driver_is_an_error_value<R: Runtime>() {
        // Where the runtime's library is missing (the sandbox), making the adapter fails
        // without a panic; where it is present, it may succeed or fail for want of a device.
        match GpuDevice::<R>::new(0, tb_device::selftest::ARENAS, &R::IMAGE) {
            Ok(_) | Err(GpuError::Driver { .. } | GpuError::Call { .. }) => {}
            Err(e) => panic!("{e}"),
        }
    }

    #[test]
    fn no_cuda_driver_is_an_error_value() {
        no_driver_is_an_error_value::<Cuda>();
    }

    #[test]
    fn no_hip_runtime_is_an_error_value() {
        no_driver_is_an_error_value::<Hip>();
    }

    /// Kibibytes of anonymous memory the process has under `[addr, addr + len)`
    /// (`/proc/self/smaps`): pages the system has put there, not the shared zero page.
    fn anonymous_kib(addr: usize, len: usize) -> u64 {
        let smaps = std::fs::read_to_string("/proc/self/smaps").unwrap_or_default();
        let mut inside = false;
        let mut kib = 0;
        for line in smaps.lines() {
            let head = line.split_whitespace().next().unwrap_or("");
            if let Some((a, b)) = head.split_once('-')
                && let (Ok(a), Ok(b)) = (usize::from_str_radix(a, 16), usize::from_str_radix(b, 16))
            {
                inside = a < addr + len && addr < b;
            } else if inside && let Some(v) = line.strip_prefix("Anonymous:") {
                kib += v
                    .trim()
                    .trim_end_matches("kB")
                    .trim()
                    .parse::<u64>()
                    .unwrap_or(0);
            }
        }
        kib
    }

    /// FOUND on the plant's start of 2026-12-07 17:27:21 (STATUS §1.6zc), pinned 2026-12-07.
    /// A range's pages are put under it without holding up the rest of the process.
    ///
    /// The clauses: SPEC §13.4, "on air the hub never waits for memory", and through the
    /// muxes H.222.0 §2.7.2 (PCRs at most 0.1 s apart) and SCTE 54 §7.5 (the PAT at most
    /// 100 ms apart). [`HostRange::populate`] runs on the memory thread when an extent is
    /// made. It held the process's memory map (`mmap_lock`) for reading for as long as it
    /// ran (`MADV_POPULATE_WRITE`), 276 ms on nixark where each huge page had to be
    /// compacted first. A thread that changes the map meanwhile (an allocator growing its
    /// heap: `mprotect`, `mmap`) waits for all of it, and the faults of every other thread
    /// queue behind that writer: the video hub waited 56 ms in `mprotect`, and on
    /// 2026-12-07 carrier 1's mux made nothing for 118 ms (the self-check's PCR and PAT
    /// findings). Here a second thread changes the map (`mmap`, `munmap`) throughout a
    /// populate of 128 MiB: it must get on with it while the pages come in, and the range
    /// must have its pages afterwards.
    #[test]
    fn populating_a_range_does_not_hold_up_the_memory_map() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};
        const LEN: u64 = 128 << 20;
        let r = HostRange::detached(LEN).unwrap();
        let base = Instant::now();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        // the times at which the second thread's changes of the map were done (its memory
        // taken before it starts: it changes the map with nothing else)
        let writer = std::thread::spawn(move || {
            let mut done = vec![0u64; 1 << 16];
            let mut n = 0;
            while !stopped.load(Ordering::Relaxed) && n < done.len() {
                // SAFETY: a new private anonymous mapping of one page, unmapped at once;
                // nothing else is touched.
                unsafe {
                    let p = libc::mmap(
                        std::ptr::null_mut(),
                        PAGE,
                        libc::PROT_READ,
                        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                        -1,
                        0,
                    );
                    assert_ne!(p, libc::MAP_FAILED);
                    libc::munmap(p, PAGE);
                }
                done[n] = base.elapsed().as_nanos() as u64;
                n += 1;
                std::thread::sleep(Duration::from_micros(200));
            }
            done.truncate(n);
            done
        });
        std::thread::sleep(Duration::from_millis(20));
        let from = base.elapsed();
        r.populate();
        let to = base.elapsed();
        stop.store(true, Ordering::Relaxed);
        let done = writer.join().unwrap();
        // the pages are there
        let kib = anonymous_kib(r.addr(), LEN as usize);
        assert!(
            kib >= LEN >> 10,
            "{kib} KiB of {} under the range",
            LEN >> 10
        );
        // and the other thread changed the map all along: in the middle 80 % of the
        // populate, at least one change in every 10 ms of it
        let took = to - from;
        let (a, b) = (
            (from + took / 10).as_nanos() as u64,
            (to - took / 10).as_nanos() as u64,
        );
        let inside = done.iter().filter(|t| (a..b).contains(t)).count();
        let want = (took.as_millis() / 10).max(1) as usize;
        let longest = done.windows(2).map(|w| w[1] - w[0]).max().unwrap_or(0);
        assert!(
            inside >= want,
            "the populate took {took:?}; another thread changed the memory map {inside} \
             times in its middle (at least {want} wanted); the longest time between two \
             changes was {:.1} ms",
            longest as f64 / 1e6
        );
    }
}
