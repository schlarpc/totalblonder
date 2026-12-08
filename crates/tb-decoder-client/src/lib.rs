//! The server's side of the sandboxed decoder (`docs/ARCHITECTURE.md` §5.5).
//!
//! ```text
//! let pool = DecoderPool::new(PoolConfig::new(worker_path))?;  // strict sandbox, or an error
//! let mut dec = pool.spawn("input-1")?;          // starts a sandboxed tb-avworker
//! loop {                                          // a plain OS thread, no async runtime
//!     for ev in receiver.events() { let _ = dec.try_send(ev); }   // never blocks
//!     for frame in dec.frames(deadline) { ... }   // frames in shared memory; a bounded batch
//!     for e in dec.events() { ... }               // crashes, restarts, refusals
//! }
//! ```
//!
//! A [`Decoder`] is owned by one thread and driven by it: there is no thread inside. Every
//! call does the bookkeeping that is due (messages from the worker, slots given back by
//! dropped frames, heartbeats, the watchdog, the worker's exit, restarts); [`Decoder::poll`]
//! waits for whichever comes first of a frame, an event, or the caller's deadline, and the
//! decoder's descriptor ([`AsFd`]) is readable whenever there is something to do, for a
//! caller that multiplexes several decoders with `epoll`.
//!
//! - **Never blocks the caller.** [`Decoder::try_send`] copies a packet into the input ring
//!   and sends a 40-byte message with `MSG_DONTWAIT`; a full ring or socket is
//!   [`SendError::Full`], the packet is dropped and counted. Control messages (`Streams`,
//!   `End`) are queued if the socket is full and go first when it drains.
//! - **No copy between the processes.** A frame is a validated descriptor plus a guard on
//!   its slot of shared memory; dropping the frame gives the slot back (from any thread). The
//!   caller reads the slot by copying out of it, once, to where the pixels go: a worker that
//!   breaks the protocol can still write the slot, so no `&[u8]` into it is ever handed out.
//! - **Pictures can stay on the card.** With [`PoolConfig::device_slots`] and a stream
//!   announced with `device_frames`, a picture decoded on the device arrives as
//!   [`Decoded::DeviceVideo`]: a descriptor and a place in device memory ([`Place`]), never
//!   copied to the host. On NVIDIA the memory is the caller's ([`DeviceRegion`]: allocated and
//!   exported by the caller, one region per decoder, and the worker copies each picture into
//!   it on the card); with VA-API it is the worker's decoder surface, handed over as a
//!   DMA-BUF ([`Surface`]). Any picture that cannot go that way comes as a host frame.
//! - **Nothing the worker says is believed unchecked** ([`tb_decoder_proto::pool`]): a
//!   message that does not validate is a violation, the worker is killed, and the restart
//!   policy applies.
//! - **A worker cannot make work without end.** Every message is paid for by something the
//!   caller sent or draws on a token bucket ([`tb_decoder_proto::flood`]); the events a
//!   worker can cause are bounded by what was announced, and the queue of events is bounded;
//!   its log lines are rate limited and counted. [`Decoder::frames`] hands out a bounded
//!   batch, so a caller's loop comes round whatever the worker sends.
//! - **A crash is an event**, never a panic or an error of the caller's next call:
//!   [`Event::Exited`] with its [`ExitClass`], then [`Event::Restarting`] or
//!   [`Event::CircuitOpen`]. Frames the caller holds stay valid. After a restart the last
//!   `Streams` is sent again and video waits for a key frame.
//!
//! This crate does not link libav; the worker binary (`tb-avworker`) does.

mod frames;
mod warm;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustix::event::epoll;
use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use rustix::io::Errno;
use tb_decoder_proto::flood::{Cost, FloodLimits, LogLimiter, MessageBudget, StderrBudget};
use tb_decoder_proto::pool::{
    DeviceMemory, Limits, PoolTable, Region, Released, SlotMemory, Streams, Violation,
};
use tb_decoder_proto::ring::InputRing;
use tb_decoder_proto::supervise::{
    Action, Counters, ExitClass, KillReason, Millis, Outcome, Progress, RawExit, RestartPolicy,
    Supervisor, Verdict, Watchdog, WatchdogConfig, classify,
};
use tb_decoder_proto::wire::{
    AudioSpec, Configure, DEVICE_HANDLE_BYTES, Fault, FromWorker, HwDecode, MAX_MESSAGE,
    OutputSpec, PacketRef, PoolClass, ProbeResult, ProbeStage, Refusal, SeccompMode, StreamOpen,
    StreamState, ToWorker, VideoSpec, WorkerStats, codec_supported, sanitize,
};
use tb_media::{DecodeOn, InputEvent, MediaKind, StreamIndex};
use tb_sandbox::shm::Mapping;
use tb_sandbox::{Confinement, Layer};

pub use frames::{AudioFrame, Decoded, DeviceFrame, Place, Surface, VideoFrame};
/// The protocol crate: specs, exit classes, limits and policies used in this API.
pub use tb_decoder_proto as proto;
pub use warm::{
    AlwaysFree, CHECK_MS, Discard, FAILING_AFTER, MAX_READY, ReadyStats, RefillGate, StartsFailing,
    TRICKLE_MS,
};

/// A sandbox that may be less than whole: **tests and development only**.
#[derive(Debug, Clone)]
pub struct BestEffort {
    /// The policy: any layer may be best effort or off.
    pub policy: tb_sandbox::Policy,
    /// What the system-call filter does to a call outside its list.
    pub seccomp: SeccompMode,
}

/// How the workers of a pool are confined.
#[derive(Debug, Clone)]
pub enum Sandbox {
    /// Production: every layer required ([`tb_sandbox::StrictPolicy`], which cannot hold a
    /// lower requirement) and a filter that kills. A system that does not offer the layers
    /// fails [`DecoderPool::new`]; a worker whose report shows one missing is killed and no
    /// other is started ([`Event::Fatal`]).
    Strict(tb_sandbox::StrictPolicy),
    /// Tests and development: whatever confinement the system offers, reported and logged.
    BestEffort(BestEffort),
}

impl Sandbox {
    /// The policy workers are started with.
    pub fn policy(&self) -> &tb_sandbox::Policy {
        match self {
            Self::Strict(p) => p.policy(),
            Self::BestEffort(b) => &b.policy,
        }
    }

    /// What the filter does to a call outside its list: always kill when strict.
    pub fn seccomp(&self) -> SeccompMode {
        match self {
            Self::Strict(_) => SeccompMode::Kill,
            Self::BestEffort(b) => b.seccomp,
        }
    }

    /// The resource limits of the workers.
    pub fn rlimits_mut(&mut self) -> &mut tb_sandbox::Rlimits {
        match self {
            Self::Strict(p) => p.rlimits_mut(),
            Self::BestEffort(b) => &mut b.policy.rlimits,
        }
    }

    /// Where the workers' stderr goes (the default, a pipe, is logged line by line).
    pub fn set_stderr(&mut self, stderr: tb_sandbox::Stderr) {
        match self {
            Self::Strict(p) => p.set_stderr(stderr),
            Self::BestEffort(b) => b.policy.stderr = stderr,
        }
    }

    /// The best-effort settings, if this is not the strict sandbox (tests change layers and
    /// the filter's action through it).
    pub fn best_effort_mut(&mut self) -> Option<&mut BestEffort> {
        match self {
            Self::Strict(_) => None,
            Self::BestEffort(b) => Some(b),
        }
    }
}

/// Configuration shared by the decoders of a pool.
#[derive(Debug, Clone)]
pub struct PoolConfig {
    /// The `tb-avworker` binary.
    pub worker: PathBuf,
    /// The sandbox: strict from [`PoolConfig::new`].
    pub sandbox: Sandbox,
    /// Restarts.
    pub restart: RestartPolicy,
    /// Heartbeats and stalls.
    pub watchdog: WatchdogConfig,
    /// What a worker may say.
    pub limits: Limits,
    /// How much a worker may say, and write to its stderr.
    pub flood: FloodLimits,
    /// Bytes of each worker's input ring (packets: twice the largest).
    pub input_ring_bytes: u64,
    /// Slots of a video pool.
    pub video_slots: u16,
    /// Slots of an audio pool.
    pub audio_slots: u16,
    /// Slots a worker asks for in a device pool: the pictures of a stream that can be
    /// outstanding on the card at once (the caller holds each until it has used it). 0 (the
    /// default): no device pools, every picture comes through host memory. It takes effect
    /// with [`HwDecode::Vaapi`] (the worker's surfaces), and with [`HwDecode::Cuda`] for a
    /// decoder that has a region ([`DecoderPool::spawn_on`]). A pool can be granted fewer
    /// slots: what fits the region and [`Limits`].
    pub device_slots: u16,
    /// Milliseconds a worker waits for a free slot before it drops a frame.
    pub slot_wait_ms: u32,
    /// Threads per software decoder (0: libav's choice).
    pub threads: u8,
    /// The GPU video decoder workers open; video streams announced through
    /// [`Decoder::try_send`] then decode on it ([`Decoder::try_send_streams`] chooses per
    /// stream).
    pub hw: HwDecode,
    /// Inputs a worker serves ([`Group`]). 1 (the default): a worker of its own for each
    /// decoder. More: decoders share workers, this many to a process.
    pub shared: u8,
    /// Milliseconds between two ready workers handed out ([`DecoderPool::set_ready_workers`];
    /// 0, the default: none). A worker's first calls after it has its input (its decoder's
    /// making) are calls of the driver that the driver makes one at a time for the whole
    /// machine: with a gap, sixteen inputs that come together do not hold the driver for
    /// half a second.
    pub ready_gap_ms: u64,
    /// Test modes of the worker.
    #[doc(hidden)]
    pub fault: Fault,
}

impl PoolConfig {
    /// The configuration of production for a worker binary at `worker`: the strict sandbox
    /// ([`Sandbox::Strict`]). A system that cannot confine a worker fully does not get a pool.
    pub fn new(worker: impl Into<PathBuf>) -> Self {
        Self::with_sandbox(worker, Sandbox::Strict(tb_sandbox::StrictPolicy::new()))
    }

    /// **Tests and development only**: as [`PoolConfig::new`], but with a best-effort sandbox
    /// ([`Sandbox::BestEffort`]): where the system lacks a layer (no user namespaces in a
    /// build sandbox or a container) workers run without it, with a warning.
    pub fn best_effort(worker: impl Into<PathBuf>) -> Self {
        Self::with_sandbox(
            worker,
            Sandbox::BestEffort(BestEffort {
                policy: tb_sandbox::Policy::best_effort(),
                seccomp: SeccompMode::Kill,
            }),
        )
    }

    fn with_sandbox(worker: impl Into<PathBuf>, sandbox: Sandbox) -> Self {
        Self {
            worker: worker.into(),
            sandbox,
            restart: RestartPolicy::default(),
            watchdog: WatchdogConfig::default(),
            limits: Limits::default(),
            flood: FloodLimits::default(),
            input_ring_bytes: 8 << 20,
            video_slots: 8,
            audio_slots: 32,
            device_slots: 0,
            slot_wait_ms: 20,
            threads: 1,
            hw: HwDecode::Off,
            shared: 1,
            ready_gap_ms: 0,
            fault: Fault::None,
        }
    }
}

/// Why a decoder could not be made.
#[derive(Debug, thiserror::Error)]
pub enum DecoderError {
    /// The configuration cannot work.
    #[error("decoder configuration: {0}")]
    Config(String),
    /// This system does not offer a layer the strict sandbox requires (user namespaces off
    /// by a kernel setting, a container or the unit's `RestrictNamespaces=`; no Landlock).
    #[error("decoder sandbox: {0}; the server does not run workers in a degraded sandbox")]
    Sandbox(String),
    /// A system call of this process failed.
    #[error("decoder: {what}: {errno}")]
    Sys {
        /// The call.
        what: &'static str,
        /// The error.
        errno: Errno,
    },
}

fn sys(what: &'static str) -> impl FnOnce(Errno) -> DecoderError {
    move |errno| DecoderError::Sys { what, errno }
}

/// Device memory of the caller for the pictures of one decoder that stay on an NVIDIA card:
/// the caller allocated `len` bytes in its CUDA context and exported them
/// (`tb_device_gpu::GpuDevice::share_export`); `handle` is what the export returned.
///
/// A decoder has one region at a time, and may be given another while it lives
/// ([`Decoder::set_region`]): its workers open the handle the pool they are granted names,
/// and the decoder carves its device pools out of `[0, len)` of the region it has now. The
/// caller keeps a region's memory allocated while the decoder has it
/// ([`Decoder::has_region`]: until its last pool in it is gone and every [`DeviceFrame`] in
/// it is dropped) or until the decoder is dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceRegion {
    /// The caller's name for the region: what a frame's [`Place::Region`] says.
    pub id: u32,
    /// The handle of the exported memory (`CUipcMemHandle`).
    pub handle: [u8; DEVICE_HANDLE_BYTES],
    /// Bytes of the memory.
    pub len: u64,
}

/// Makes decoders that share a configuration.
#[derive(Debug, Clone)]
pub struct DecoderPool {
    cfg: Arc<PoolConfig>,
    gate: Arc<StartGate>,
    /// The shared workers and how many decoders each was given ([`PoolConfig::shared`]).
    groups: Arc<std::sync::Mutex<Groups>>,
    /// The workers made ahead ([`DecoderPool::set_ready_workers`]).
    warm: Arc<warm::Warm>,
}

/// The shared workers of a pool and the decoders given to each.
type Groups = Vec<(Arc<Group>, usize)>;

/// How many workers of a pool may be between their start and their `Ready` at once.
///
/// A worker's start is the costly part of its life: the sandbox, and on a card a context and
/// a decoder, which the driver makes one at a time for the whole machine. Fifty workers
/// started together each wait for the forty-nine others; none is ready inside its start-up
/// time, every one is killed and started again, and so on without end (seen on nixark: 260
/// start-up kills in 110 s, a handful of inputs ever decoded). Through the gate they start a
/// few at a time, each with the machine nearly to itself, and the start-up time keeps its
/// meaning: a worker that needs longer than that alone is stuck.
#[derive(Debug, Default)]
pub struct StartGate {
    starting: std::sync::atomic::AtomicUsize,
}

impl StartGate {
    /// Workers starting at once.
    pub const MAX: usize = 3;

    fn try_enter(&self) -> bool {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        self.starting
            .try_update(AcqRel, Acquire, |n| (n < Self::MAX).then_some(n + 1))
            .is_ok()
    }

    fn leave(&self) {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        let _ = self
            .starting
            .try_update(AcqRel, Acquire, |n| n.checked_sub(1));
    }
}

impl DecoderPool {
    /// A pool; checks that the worker binary exists and, with the strict sandbox, that this
    /// system offers every layer it requires ([`tb_sandbox::preflight`]): a server that could
    /// only run its workers degraded fails here, at start-up.
    pub fn new(cfg: PoolConfig) -> Result<Self, DecoderError> {
        if let Sandbox::Strict(p) = &cfg.sandbox {
            tb_sandbox::preflight(p).map_err(|e| DecoderError::Sandbox(e.to_string()))?;
        }
        if !cfg.worker.is_absolute() || !cfg.worker.is_file() {
            return Err(DecoderError::Config(format!(
                "worker {} is not an absolute path to a file",
                cfg.worker.display()
            )));
        }
        if cfg.input_ring_bytes < 64 << 10 || cfg.video_slots == 0 || cfg.audio_slots == 0 {
            return Err(DecoderError::Config("ring or slot counts too small".into()));
        }
        let cfg = Arc::new(cfg);
        Ok(Self {
            warm: Arc::new(warm::Warm::new(Arc::clone(&cfg))),
            cfg,
            gate: Arc::default(),
            groups: Default::default(),
        })
    }

    /// How many workers the pool keeps ready ahead of the inputs that will need them (at
    /// most [`MAX_READY`]; 0, as a new pool has it: none). A ready worker is started,
    /// confined and configured, has its hardware device open and has said `Ready`; a decoder
    /// that needs a worker takes one and has it at once, and the pool makes another, one at
    /// a time, when its gate lets it ([`DecoderPool::set_refill_gate`]). A lower number lets
    /// the newest go. A worker that has served a decoder never comes back.
    ///
    /// Not for a pool whose decoders share workers ([`PoolConfig::shared`] above 1: a
    /// decoder joins a worker that runs, and no device is opened for it): the number is
    /// taken as 0 there.
    pub fn set_ready_workers(&self, wanted: usize) {
        self.warm
            .set_wanted(if self.cfg.shared > 1 { 0 } else { wanted });
    }

    /// Makes `target` workers ready now, `at_once` at a time, and returns when they are (how
    /// many). For a caller that is not on air yet and is about to make `target` less
    /// [`DecoderPool::set_ready_workers`] decoders: no gate is asked, each of those decoders
    /// finds a worker, and the pool is full afterwards. 0 where decoders share workers.
    pub fn fill_ready(&self, target: usize, at_once: usize) -> usize {
        if self.cfg.shared > 1 {
            return 0;
        }
        self.warm.prefill(target.min(4 * MAX_READY), at_once)
    }

    /// The gate asked before a worker made ahead opens its hardware device. Without one a
    /// device is opened whenever the pool is short of a worker.
    pub fn set_refill_gate(&self, gate: Arc<dyn RefillGate>) {
        self.warm.set_gate(gate);
    }

    /// The pool's ready workers: how many, how many wanted, and what became of the others.
    pub fn ready_stats(&self) -> ReadyStats {
        self.warm.stats()
    }

    /// Whether the pool's workers cannot be started: `Some` while the last
    /// [`FAILING_AFTER`] starts or more failed, and none has ended well since (or the last
    /// failed and its decoder does not try again). It counts every start of the pool: the
    /// workers made ahead, and those a decoder that found none ready starts for itself. A
    /// start ends well when its worker has said `Ready` with the confinement required; it
    /// fails when the worker cannot be made, ends or is killed before it is ready, or is not
    /// confined as required. A pool that has started nothing is not failing.
    pub fn starts_failing(&self) -> Option<StartsFailing> {
        self.warm.starts_failing()
    }

    /// The ready workers' process ids, oldest first (the next decoder takes the first): for
    /// tests and for an operator's tools.
    pub fn ready_pids(&self) -> Vec<i32> {
        self.warm.pids()
    }

    /// The configuration the pool was made with.
    pub fn config(&self) -> &PoolConfig {
        &self.cfg
    }

    /// A decoder; its first worker starts now (it is ready a few milliseconds later; packets
    /// sent meanwhile wait in the ring).
    pub fn spawn(&self, name: &str) -> Result<Decoder, DecoderError> {
        self.spawn_on(name, None)
    }

    /// As [`DecoderPool::spawn`], with device memory for the decoder's pictures that stay on
    /// an NVIDIA card ([`DeviceRegion`]). `None`: no region. Without one a worker that decodes
    /// with [`HwDecode::Cuda`] gets no device pool, and its pictures come through the host;
    /// VA-API needs none (the memory is the worker's surfaces).
    pub fn spawn_on(
        &self,
        name: &str,
        region: Option<DeviceRegion>,
    ) -> Result<Decoder, DecoderError> {
        self.spawn_with(name, region, region.is_some())
    }

    /// As [`DecoderPool::spawn_on`], for a decoder that may be given a region later
    /// ([`Decoder::set_region`]) when it has none now: its workers ask for device pools all
    /// the same, are denied while there is no region (their pictures come through the
    /// host), and are told to ask again when there is one.
    pub fn spawn_for_regions(
        &self,
        name: &str,
        region: Option<DeviceRegion>,
    ) -> Result<Decoder, DecoderError> {
        self.spawn_with(name, region, true)
    }

    fn spawn_with(
        &self,
        name: &str,
        region: Option<DeviceRegion>,
        card: bool,
    ) -> Result<Decoder, DecoderError> {
        if region.is_some_and(|r| r.len == 0) {
            return Err(DecoderError::Config("an empty device region".into()));
        }
        let group = (self.cfg.shared > 1).then(|| {
            let mut groups = self.groups.lock().unwrap_or_else(|e| e.into_inner());
            // the first group with a place, else a new one
            let at = groups
                .iter()
                .position(|(_, n)| *n < usize::from(self.cfg.shared));
            let at = at.unwrap_or_else(|| {
                let name = format!("shared-{}", groups.len());
                groups.push((Arc::new(Group::new(Arc::clone(&self.cfg), name)), 0));
                groups.len() - 1
            });
            groups[at].1 += 1;
            Arc::clone(&groups[at].0)
        });
        Decoder::new(
            Arc::clone(&self.cfg),
            Arc::clone(&self.gate),
            group,
            name,
            DevRegions::new(region, card),
            Arc::clone(&self.warm),
        )
    }
}

/// A decoder's device regions: the one its pools are granted from now, and those before it
/// that a pool or a frame of the caller is still in.
#[derive(Debug)]
struct DevRegions {
    /// Workers ask for device pools (CUDA): there is a region, or one may come.
    card: bool,
    cur: Option<(u32, Region)>,
    old: Vec<(u32, Region)>,
}

impl DevRegions {
    fn new(region: Option<DeviceRegion>, card: bool) -> Self {
        Self {
            card,
            cur: region.map(|r| (r.id, Region::new(r.handle, r.len))),
            old: Vec::new(),
        }
    }

    fn all(&mut self) -> impl Iterator<Item = &mut (u32, Region)> {
        self.cur.iter_mut().chain(self.old.iter_mut())
    }

    /// The caller took a frame of pool `pool` of worker `generation`: the region it is in.
    fn hold(&mut self, generation: u64, pool: u32) -> Option<u32> {
        let (id, r) = self.all().find(|(_, r)| r.has(generation, pool))?;
        r.hold(generation, pool);
        Some(*id)
    }

    fn unhold(&mut self, generation: u64, pool: u32) {
        for (_, r) in self.all() {
            r.unhold(generation, pool);
        }
        self.sweep();
    }

    fn pool_gone(&mut self, generation: u64, pool: u32) {
        for (_, r) in self.all() {
            r.pool_gone(generation, pool);
        }
        self.sweep();
    }

    fn worker_gone(&mut self, generation: u64) {
        for (_, r) in self.all() {
            r.worker_gone(generation);
        }
        self.sweep();
    }

    /// A region before the current one goes when nothing is in it any more.
    fn sweep(&mut self) {
        self.old.retain(|(_, r)| r.used() > 0);
    }

    /// Another region (or none) from now on. False: it is the one there is.
    fn set(&mut self, region: Option<DeviceRegion>) -> bool {
        if self.cur.as_ref().map(|c| c.0) == region.map(|r| r.id) {
            return false;
        }
        if let Some(c) = self.cur.take() {
            self.old.push(c);
        }
        self.cur = region.map(|r| (r.id, Region::new(r.handle, r.len)));
        self.card |= self.cur.is_some();
        self.sweep();
        true
    }

    fn has(&self, id: u32) -> bool {
        self.cur.as_ref().is_some_and(|c| c.0 == id) || self.old.iter().any(|o| o.0 == id)
    }
}

/// Why a packet or event was not taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SendError {
    /// The ring or the socket is full: the worker is behind. Dropped and counted.
    #[error("input full")]
    Full,
    /// No worker is running (restarting, circuit open, stopped). Dropped and counted.
    #[error("no worker")]
    Unavailable,
    /// The packet is larger than half the input ring. Dropped and counted.
    #[error("packet too large")]
    TooLarge,
    /// The packet's stream was not announced. Dropped and counted.
    #[error("unknown stream")]
    UnknownStream,
    /// Video after a (re)start waits for a key frame. Dropped and counted.
    #[error("waiting for a key frame")]
    AwaitingKeyframe,
    /// The stream set cannot be sent (a codec the protocol cannot name, too many streams,
    /// extradata too large).
    #[error("stream set refused")]
    BadStreams,
}

/// What happened to the decoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A worker is ready, with this confinement.
    Started {
        /// Number of the worker (from 1).
        generation: u64,
        /// What took effect.
        confinement: Confinement,
    },
    /// A worker ended.
    Exited {
        /// Its number.
        generation: u64,
        /// How.
        class: ExitClass,
    },
    /// The next worker starts after this delay.
    Restarting {
        /// The delay.
        after: Duration,
    },
    /// Too many failures: no worker for this long (the program goes to standby or slate).
    CircuitOpen {
        /// How long.
        for_: Duration,
    },
    /// The worker has been healthy long enough: backoff reset, circuit closed.
    Healthy,
    /// The worker said something that does not validate (it is being killed).
    Violation {
        /// What.
        what: String,
    },
    /// The worker does not decode a stream.
    StreamRefused {
        /// The stream.
        stream: StreamIndex,
        /// Why.
        reason: Refusal,
    },
    /// The session's `End` was processed: every frame of it has been delivered.
    Drained,
    /// No more workers will be started: the configuration cannot be satisfied (a required
    /// confinement layer is missing) or the decoder was shut down.
    Fatal {
        /// Why.
        reason: String,
    },
    /// Results of a sandbox probe (test mode).
    #[doc(hidden)]
    Probe {
        /// When.
        stage: ProbeStage,
        /// Results.
        results: Vec<ProbeResult>,
    },
}

/// Counters of a decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stats {
    /// Packets sent to a worker.
    pub packets: u64,
    /// Their bytes.
    pub bytes: u64,
    /// Dropped: ring or socket full.
    pub dropped_full: u64,
    /// Dropped: no worker.
    pub dropped_unavailable: u64,
    /// Dropped: too large.
    pub dropped_too_large: u64,
    /// Dropped: unknown stream.
    pub dropped_unknown: u64,
    /// Dropped: waiting for a key frame.
    pub dropped_awaiting_key: u64,
    /// Pictures delivered, in host memory and in device memory.
    pub video_frames: u64,
    /// Of those, the pictures delivered in device memory ([`Decoded::DeviceVideo`]).
    pub device_frames: u64,
    /// Audio blocks delivered.
    pub audio_frames: u64,
    /// Protocol violations by workers.
    pub violations: u64,
    /// Pool requests denied.
    pub pools_denied: u64,
    /// Log lines of workers (notes, stderr) not logged: beyond the rate limit.
    pub log_lines_suppressed: u64,
    /// Events dropped because the caller did not take them (the oldest go first).
    pub events_lost: u64,
    /// The latest counters of the current worker.
    pub worker: WorkerStats,
    /// The supervisor's counters.
    pub supervisor: Counters,
}

const KEY_SOCK: u64 = 1;
const KEY_PIDFD: u64 = 2;
const KEY_STDERR: u64 = 3;
const KEY_TIMER: u64 = 4;
const KEY_WAKE: u64 = 5;

/// Messages read per call at most (a flood cannot hold the caller).
const BATCH: usize = 256;
/// Events kept for the caller at most.
const MAX_EVENTS: usize = 256;

/// The events the caller has not taken yet: never more than [`MAX_EVENTS`]. The two ways in
/// are the two kinds of event. One a worker's message causes is refused when the queue is
/// full, and that is the worker's violation (what a worker can cause is bounded by what the
/// caller announced, so a full queue means a caller that never looks, or a flood). One of
/// the decoder's own (a start, an exit, a restart) is never refused: the oldest event makes
/// room and is counted lost.
#[derive(Debug, Default)]
struct EventQueue {
    q: VecDeque<Event>,
    /// Events ever queued (for [`Decoder::poll`]'s early return).
    pushed: u64,
    lost: u64,
}

impl EventQueue {
    /// An event caused by a message of the worker.
    fn push_worker(&mut self, e: Event) -> Result<(), Violation> {
        if self.q.len() >= MAX_EVENTS {
            return Err(Violation::Flood("events"));
        }
        self.q.push_back(e);
        self.pushed += 1;
        Ok(())
    }

    /// An event of the decoder's own.
    fn push(&mut self, e: Event) {
        if self.q.len() >= MAX_EVENTS {
            self.q.pop_front();
            self.lost += 1;
        }
        self.q.push_back(e);
        self.pushed += 1;
    }
}
/// Control messages queued while the socket is full, at most; beyond, the worker is stalled.
const MAX_PENDING: usize = 4096;

/// Tasks of a software worker with one thread per decoder: two in use (the PID namespace's
/// init, the program's thread), the rest slack.
const WORKER_TASKS: u64 = 8;
/// Tasks of a worker that decodes on the GPU (the driver's threads).
const WORKER_TASKS_GPU: u64 = 64;

/// One running worker.
struct Running {
    generation: u64,
    child: Proc,
    sock: OwnedFd,
    ring: InputRing,
    ring_map: Mapping,
    pools: PoolTable,
    maps: BTreeMap<u32, Arc<Mapping>>,
    /// The surfaces bound to the slots of each pool of surfaces.
    surfaces: BTreeMap<u32, Vec<Option<Arc<Surface>>>>,
    /// Per pool of surfaces, the token its surfaces share: when the last holder drops it, the
    /// worker is told that the pool has gone ([`frames::PoolToken`]).
    tokens: BTreeMap<u32, Arc<frames::PoolToken>>,
    streams: Streams,
    wd: Watchdog,
    hello: bool,
    ready: bool,
    killed: Option<KillReason>,
    shutdown: bool,
    pending: VecDeque<(Vec<u8>, Option<OwnedFd>)>,
    wait_key: BTreeSet<StreamIndex>,
    sock_closed: bool,
    stderr_buf: Vec<u8>,
    /// The token bucket of the messages nothing else pays for.
    budget: MessageBudget,
    stderr_budget: StderrBudget,
    /// Which of the worker's lines reach the log.
    log: LogLimiter,
    /// The probe stages reported (test mode): each once.
    probes: u8,
}

/// The sandbox of a worker that serves `inputs` inputs.
fn worker_policy(cfg: &PoolConfig, inputs: u64) -> tb_sandbox::Policy {
    let mut policy = cfg.sandbox.policy().clone();
    // The tasks a worker needs: the namespace's init and its own first thread, and
    // libav's decoder threads when more than one is asked for (up to four decoders with
    // threads; at one thread per decoder, the default, a software worker starts none,
    // as traced under its tests). The rest is slack for the C library. A GPU driver
    // starts threads of its own (seven with Mesa's VA driver; CUDA more).
    let threads = match cfg.threads {
        0 => std::thread::available_parallelism().map_or(8, |n| n.get() as u64),
        n => u64::from(n),
    };
    let need = if cfg.hw != HwDecode::Off {
        WORKER_TASKS_GPU
    } else {
        WORKER_TASKS + if threads > 1 { 4 * threads } else { 0 }
    };
    policy.rlimits.tasks = policy.rlimits.tasks.map(|t| t.max(need));
    if cfg.hw != HwDecode::Off {
        // the decoder's device nodes only: NVIDIA's for NVDEC, the DRM render nodes for
        // VA-API (AMD, Intel)
        let nodes: Vec<String> = match cfg.hw {
            HwDecode::Cuda => [
                "/dev/nvidiactl",
                "/dev/nvidia0",
                "/dev/nvidia-uvm",
                "/dev/nvidia-uvm-tools",
            ]
            .map(String::from)
            .into(),
            HwDecode::Vaapi => (128..136).map(|n| format!("/dev/dri/renderD{n}")).collect(),
            HwDecode::Off => Vec::new(),
        };
        for d in nodes {
            let p = PathBuf::from(d);
            if p.exists() && !policy.devices.contains(&p) {
                policy.devices.push(p);
            }
        }
        // the drivers' libraries (CUDA's, Mesa's VA driver); CUDA's initialization also reads
        // /sys (CPU and NUMA topology) and /proc, Mesa /sys (the device's PCI identity):
        // GPU mode is wider by necessity
        for p in ["/run/opengl-driver", "/sys"] {
            let p = PathBuf::from(p);
            if p.exists() && !policy.ro_paths.contains(&p) {
                policy.ro_paths.push(p);
            }
        }
        // off NixOS: the links to NVIDIA's libraries this process loads, and the files they
        // point to (only those, not the host's library directory); `driver_env` puts the
        // links on the worker's LD_LIBRARY_PATH
        if cfg.hw == HwDecode::Cuda
            && let Some((paths, _)) = tb_driver_path::sandbox_paths()
        {
            for p in paths {
                if !policy.ro_paths.contains(&p) {
                    policy.ro_paths.push(p);
                }
            }
        }
        policy.rlimits.address_space = None;
        policy.proc = true;
        // CUDA names its threads through /proc/self/task/<tid>/comm and fails to
        // initialize (CUDA_ERROR_OPERATING_SYSTEM) if it cannot: the worker's own tasks only
        let task = PathBuf::from("/proc/self/task");
        if !policy.landlock_rw.contains(&task) {
            policy.landlock_rw.push(task);
        }
    }
    // a worker for several inputs: each one's threads, descriptors and memory
    if inputs > 1 {
        policy.rlimits.tasks = policy.rlimits.tasks.map(|t| t * inputs);
        policy.rlimits.nofile += 16 * inputs;
        policy.rlimits.address_space = policy.rlimits.address_space.map(|a| a * inputs);
    }
    policy
}

/// The Mesa VA-API drivers built with this program (nixpkgs' `mesa`, set by Nix at build
/// time), for a host whose own are not usable in the worker: off NixOS they are built against
/// the host's libraries, which Nix's loader does not find, and the sandbox does not show them.
const VA_DRIVERS: Option<&str> = option_env!("TB_VA_DRIVERS");

/// The command of a worker: its program and the driver environment ([`driver_env`]). Every
/// worker is made by this, so none lacks the environment its sandbox was bound for.
pub(crate) fn worker_command(cfg: &PoolConfig) -> tb_sandbox::Command {
    let mut cmd = tb_sandbox::Command::new(&cfg.worker);
    driver_env(&mut cmd, cfg);
    cmd
}

/// The worker's driver environment (it is otherwise empty).
///
/// NVDEC off NixOS: `LD_LIBRARY_PATH` to the links of `tb_driver_path`, bound into its root by
/// [`worker_policy`]. VA-API: `LIBVA_DRIVERS_PATH`, NixOS's drivers first (as libva's own
/// default has them), then [`VA_DRIVERS`] in the store, never the host's `/usr/lib/.../dri`.
fn driver_env(cmd: &mut tb_sandbox::Command, cfg: &PoolConfig) {
    match cfg.hw {
        HwDecode::Cuda => {
            if let Some((_, path)) = tb_driver_path::sandbox_paths() {
                cmd.env("LD_LIBRARY_PATH", path);
            }
        }
        HwDecode::Vaapi => {
            if let Some(d) = VA_DRIVERS {
                cmd.env(
                    "LIBVA_DRIVERS_PATH",
                    format!("{}/dri:{d}", tb_driver_path::NIXOS_DIR),
                );
            }
        }
        HwDecode::Off => {}
    }
}

fn spawn_error(e: tb_sandbox::SpawnError) -> StartError {
    match e {
        tb_sandbox::SpawnError::BadPolicy(_) | tb_sandbox::SpawnError::Unavailable { .. } => {
            StartError::Fatal(e.to_string())
        }
        e => StartError::Spawn(e.to_string()),
    }
}

/// A worker process that serves several decoders ([`PoolConfig::shared`]).
///
/// Each decoder's worker is otherwise a process of its own, and on an NVIDIA card each
/// process has a context of its own: about 90 MiB of the card's memory before it has decoded
/// anything (measured on nixark: eight inputs took 1,552 MiB in eight processes and 880 MiB
/// in one), and a copy of libav and the driver's libraries in host memory. A group is one
/// sandboxed process with one device, and a thread in it for each decoder.
///
/// What a decoder sees does not change: it has its own socket, input ring, pools, heartbeat
/// and supervision, and speaks the same protocol on them, to its thread in the worker instead
/// of to a process. What changes is what a failure takes with it. A session that ends alone
/// (a protocol error of its own, its decoder dropped) ends alone. But a crash in libav, or a
/// kill (a session that stalled or flooded: a thread cannot be killed), ends the process, and
/// with it every session of the group; each decoder then starts its session again, the first
/// of them the worker.
pub struct Group {
    cfg: Arc<PoolConfig>,
    name: String,
    inner: std::sync::Mutex<GroupInner>,
}

impl std::fmt::Debug for Group {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Group").field("name", &self.name).finish()
    }
}

#[derive(Default)]
struct GroupInner {
    /// Counts the group's workers.
    generation: u64,
    worker: Option<GroupWorker>,
    /// How the last worker ended, for the sessions that were in it.
    ended: Option<(u64, tb_sandbox::Exit)>,
}

struct GroupWorker {
    child: tb_sandbox::Child,
    /// The worker's own channel: `Attach` goes here.
    ctl: OwnedFd,
}

impl Group {
    fn new(cfg: Arc<PoolConfig>, name: String) -> Self {
        Self {
            cfg,
            name,
            inner: Default::default(),
        }
    }

    /// A session for one decoder in the group's worker: `theirs` is the worker's end of the
    /// decoder's socket. Starts the worker if none runs, which takes as long as a worker's
    /// start (the caller is the decoder's own thread, inside the start gate).
    fn attach(self: &Arc<Self>, theirs: OwnedFd) -> Result<Member, StartError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // a worker that has ended is not attached to
        let gen_now = inner.generation;
        if let Some(w) = inner.worker.as_mut()
            && let Ok(Some(exit)) = w.child.try_wait()
        {
            inner.ended = Some((gen_now, exit));
            inner.worker = None;
        }
        let mut msg = Vec::new();
        ToWorker::Attach
            .encode(&mut msg)
            .map_err(|_| StartError::Sys(Errno::INVAL))?;
        // (twice at most: a worker that turns out to have ended when it is written to is
        // replaced once)
        for fresh in [false, true] {
            if inner.worker.is_none() {
                let w = self.start()?;
                inner.generation += 1;
                inner.worker = Some(w);
            }
            let generation = inner.generation;
            let Some(w) = inner.worker.as_mut() else {
                return Err(StartError::Sys(Errno::INVAL));
            };
            match tb_sandbox::ipc::send(w.ctl.as_fd(), &msg, Some(theirs.as_fd()), false) {
                Ok(()) => break,
                Err(e) if fresh => return Err(StartError::Sys(e)),
                Err(_) => {
                    // it has ended, or is ending: what its sessions see is its exit
                    let _ = w.child.kill();
                    if let Ok(exit) = w.child.wait() {
                        inner.ended = Some((generation, exit));
                    }
                    inner.worker = None;
                }
            }
        }
        let generation = inner.generation;
        let Some(w) = inner.worker.as_mut() else {
            return Err(StartError::Sys(Errno::INVAL));
        };
        let pidfd = rustix::io::fcntl_dupfd_cloexec(w.child.pidfd(), 3).map_err(StartError::Sys)?;
        Ok(Member {
            group: Arc::clone(self),
            generation,
            pid: w.child.pid(),
            pidfd,
            confinement: w.child.confinement().clone(),
        })
    }

    /// Starts the group's worker and waits for it to be ready.
    fn start(&self) -> Result<GroupWorker, StartError> {
        let cfg = &*self.cfg;
        let (ctl, theirs) = tb_sandbox::ipc::pair().map_err(StartError::Sys)?;
        let policy = worker_policy(cfg, u64::from(cfg.shared));
        let mut cmd = worker_command(cfg);
        cmd.arg(&self.name).arg("--shared");
        let mut child = tb_sandbox::spawn(&cmd, theirs, &policy).map_err(spawn_error)?;
        let deadline = Instant::now() + Duration::from_millis(cfg.watchdog.startup_ms);
        let mut buf = vec![0u8; MAX_MESSAGE];
        let mut next = |what: &'static str| -> Result<FromWorker, StartError> {
            let left = deadline.saturating_duration_since(Instant::now());
            let ts = rustix::time::Timespec {
                tv_sec: left.as_secs() as i64,
                tv_nsec: i64::from(left.subsec_nanos()),
            };
            let mut p = [rustix::event::PollFd::new(
                &ctl,
                rustix::event::PollFlags::IN,
            )];
            match rustix::event::poll(&mut p, Some(&ts)) {
                Ok(0) => {
                    return Err(StartError::Spawn(format!(
                        "no {what} from the shared worker in its start-up time"
                    )));
                }
                Ok(_) | Err(Errno::INTR) => {}
                Err(e) => return Err(StartError::Sys(e)),
            }
            let r = tb_sandbox::ipc::recv(ctl.as_fd(), &mut buf, true)
                .map_err(StartError::Sys)?
                .ok_or_else(|| {
                    StartError::Spawn(format!("the shared worker ended before its {what}"))
                })?;
            FromWorker::decode(buf.get(..r.len).unwrap_or(&[])).map_err(|_| {
                StartError::Spawn(format!("the shared worker's {what} does not decode"))
            })
        };
        if !matches!(next("Hello")?, FromWorker::Hello { .. }) {
            return Err(StartError::Spawn(
                "the shared worker did not say Hello".into(),
            ));
        }
        let mut msg = Vec::new();
        ToWorker::Configure(Configure {
            input_ring_len: 0,
            threads: cfg.threads,
            hw: cfg.hw,
            seccomp: cfg.sandbox.seccomp(),
            video_slots: 0,
            audio_slots: 0,
            device_slots: 0,
            slot_wait_ms: 0,
            max_frame_bytes: cfg.limits.max_frame_bytes,
            fault: Fault::None,
        })
        .encode(&mut msg)
        .map_err(|_| StartError::Sys(Errno::INVAL))?;
        tb_sandbox::ipc::send(ctl.as_fd(), &msg, None, false).map_err(StartError::Sys)?;
        if !matches!(next("Ready")?, FromWorker::Ready) {
            return Err(StartError::Spawn(
                "the shared worker did not say Ready".into(),
            ));
        }
        child.finish_reports(Duration::from_millis(200));
        let conf = child.confinement().clone();
        let missing = conf.missing(cfg.sandbox.policy().required());
        if !missing.is_empty() {
            let _ = child.kill();
            return Err(StartError::Fatal(format!(
                "required confinement missing: {missing:?} (have: {conf})"
            )));
        }
        // What the worker writes to stderr is read here, on a thread of its own (no one
        // decoder owns the worker): a line each, at most twenty a second.
        if let Some(fd) = child
            .stderr()
            .and_then(|fd| rustix::io::fcntl_dupfd_cloexec(fd, 3).ok())
        {
            let name = self.name.clone();
            let _ = std::thread::Builder::new()
                .name("worker-stderr".into())
                .spawn(move || group_stderr(&name, fd));
        }
        tracing::info!(worker = %self.name, inputs = cfg.shared, confinement = %conf, "shared worker ready");
        Ok(GroupWorker { child, ctl })
    }
}

/// Reads a shared worker's stderr to its end and logs it, a bounded number of lines a second.
fn group_stderr(name: &str, fd: OwnedFd) {
    let mut buf = [0u8; 4096];
    let mut line = Vec::new();
    let (mut window, mut lines, mut suppressed) = (Instant::now(), 0u32, 0u64);
    loop {
        let n = match rustix::io::read(&fd, &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        for &b in &buf[..n] {
            if b != b'\n' && line.len() < 512 {
                line.push(b);
                continue;
            }
            if window.elapsed() >= Duration::from_secs(1) {
                (window, lines) = (Instant::now(), 0);
            }
            if lines < 20 {
                lines += 1;
                tracing::warn!(
                    worker = name,
                    suppressed,
                    "worker stderr: {}",
                    String::from_utf8_lossy(&line)
                );
                suppressed = 0;
            } else {
                suppressed += 1;
            }
            line.clear();
        }
    }
}

/// A decoder's place in a shared worker.
struct Member {
    group: Arc<Group>,
    /// The group's worker this session is in.
    generation: u64,
    /// The worker's process id (as this process sees it).
    pid: i32,
    /// The worker's pidfd, this session's own copy (for its poll set).
    pidfd: OwnedFd,
    confinement: Confinement,
}

impl Member {
    /// How the session's worker ended, if it has. `alone`: the session's socket has closed,
    /// which without the worker's end is the end of the session only.
    fn try_wait(&mut self, alone: bool) -> Result<Option<tb_sandbox::Exit>, Errno> {
        let mut inner = self.group.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.generation == self.generation
            && let Some(w) = inner.worker.as_mut()
        {
            // A worker that dies closes its sockets a moment before it can be waited for: a
            // session whose socket has closed gives it that moment, so that the worker's end
            // is not taken for the session's own.
            let tries = if alone { 25 } else { 1 };
            for k in 0..tries {
                if let Some(exit) = w.child.try_wait()? {
                    inner.ended = Some((self.generation, exit));
                    inner.worker = None;
                    return Ok(Some(exit));
                }
                if k + 1 < tries {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            return Ok(alone.then_some(SESSION_ENDED));
        }
        // the worker has gone (another session saw it end, or a new one runs already)
        Ok(Some(match inner.ended {
            Some((g, exit)) if g == self.generation => exit,
            _ => SESSION_ENDED,
        }))
    }

    /// Kills the worker, if it is still this session's: every session in it ends.
    fn kill(&self) {
        let inner = self.group.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.generation == self.generation
            && let Some(w) = inner.worker.as_ref()
        {
            tracing::warn!(worker = %self.group.name, "killing the shared worker: its other sessions end with it");
            let _ = w.child.kill();
        }
    }
}

/// What a session that ended without its worker counts as: the exit of a worker that the
/// parent did not ask to stop.
const SESSION_ENDED: tb_sandbox::Exit = tb_sandbox::Exit {
    status: tb_sandbox::ExitStatus::Exited(tb_decoder_proto::supervise::EXIT_PROTOCOL),
    setup_failed: None,
};

/// A decoder's worker: a process of its own, or a session in a shared one.
enum Proc {
    Own(tb_sandbox::Child),
    Shared(Member),
}

impl Proc {
    fn confinement(&self) -> &Confinement {
        match self {
            Self::Own(c) => c.confinement(),
            Self::Shared(m) => &m.confinement,
        }
    }

    fn finish_reports(&mut self, timeout: Duration) {
        if let Self::Own(c) = self {
            c.finish_reports(timeout);
        }
    }

    fn try_wait(&mut self, sock_closed: bool) -> Result<Option<tb_sandbox::Exit>, Errno> {
        match self {
            Self::Own(c) => c.try_wait(),
            Self::Shared(m) => m.try_wait(sock_closed),
        }
    }

    fn kill(&self) {
        match self {
            Self::Own(c) => {
                let _ = c.kill();
            }
            Self::Shared(m) => m.kill(),
        }
    }

    fn pid(&self) -> i32 {
        match self {
            Self::Own(c) => c.pid(),
            Self::Shared(m) => m.pid,
        }
    }

    fn pidfd(&self) -> BorrowedFd<'_> {
        match self {
            Self::Own(c) => c.pidfd(),
            Self::Shared(m) => m.pidfd.as_fd(),
        }
    }

    /// The worker's stderr, for a worker of the decoder's own (a shared worker's is read by
    /// its group).
    fn stderr(&self) -> Option<BorrowedFd<'_>> {
        match self {
            Self::Own(c) => c.stderr(),
            Self::Shared(_) => None,
        }
    }
}

/// A decoder: a supervised sandboxed worker and the state to feed it.
pub struct Decoder {
    cfg: Arc<PoolConfig>,
    /// The pool's start gate, and whether this decoder's worker is inside it.
    gate: Arc<StartGate>,
    in_gate: bool,
    /// The shared worker this decoder's sessions run in, if workers are shared.
    group: Option<Arc<Group>>,
    /// The pool's workers made ahead: a worker of the decoder's own is taken from them.
    warm: Arc<warm::Warm>,
    /// Since when this decoder waits for the pool's next worker ([`TRICKLE_MS`] at most).
    trickle_from: Option<Millis>,
    /// A ready worker was found unfit for this start: it does not wait for another (ready
    /// workers whose devices do not answer are not waited for one after the other).
    unfit: bool,
    name: String,
    epoch: Instant,
    sup: Supervisor,
    run: Option<Running>,
    generation: u64,
    session: Option<Vec<StreamOpen>>,
    /// The caller's device memory and which of it the workers' pools use (it outlives them).
    region: DevRegions,
    video_spec: Option<VideoSpec>,
    audio_spec: Option<AudioSpec>,
    /// Frames validated and not yet taken: each holds a slot, so never more than the pools'
    /// slots.
    out: VecDeque<Decoded>,
    events: EventQueue,
    releases: Arc<frames::ReleaseQueue>,
    epoll: OwnedFd,
    timer: OwnedFd,
    stats: Stats,
    stopped: bool,
    buf: Vec<u8>,
    msg: Vec<u8>,
}

impl std::fmt::Debug for Decoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Decoder")
            .field("name", &self.name)
            .field("generation", &self.generation)
            .field("phase", &self.sup.phase())
            .finish_non_exhaustive()
    }
}

impl AsFd for Decoder {
    /// Readable when a call has something to do (an `epoll` descriptor).
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.epoll.as_fd()
    }
}

impl Decoder {
    fn new(
        cfg: Arc<PoolConfig>,
        gate: Arc<StartGate>,
        group: Option<Arc<Group>>,
        name: &str,
        region: DevRegions,
        warm: Arc<warm::Warm>,
    ) -> Result<Self, DecoderError> {
        let ep = epoll::create(epoll::CreateFlags::CLOEXEC).map_err(sys("epoll_create"))?;
        let timer = rustix::time::timerfd_create(
            rustix::time::TimerfdClockId::Monotonic,
            rustix::time::TimerfdFlags::CLOEXEC | rustix::time::TimerfdFlags::NONBLOCK,
        )
        .map_err(sys("timerfd_create"))?;
        let wake = rustix::event::eventfd(
            0,
            rustix::event::EventfdFlags::CLOEXEC | rustix::event::EventfdFlags::NONBLOCK,
        )
        .map_err(sys("eventfd"))?;
        let releases = frames::ReleaseQueue::new(wake);
        epoll::add(
            &ep,
            &timer,
            epoll::EventData::new_u64(KEY_TIMER),
            epoll::EventFlags::IN,
        )
        .map_err(sys("epoll_ctl"))?;
        epoll::add(
            &ep,
            releases.wake_fd(),
            epoll::EventData::new_u64(KEY_WAKE),
            epoll::EventFlags::IN,
        )
        .map_err(sys("epoll_ctl"))?;
        let seed = std::process::id() as u64 ^ (name.len() as u64) << 32 ^ 0x9e37_79b9;
        let mut d = Self {
            sup: Supervisor::new(cfg.restart.clone(), seed),
            cfg,
            name: name.to_owned(),
            epoch: Instant::now(),
            run: None,
            generation: 0,
            session: None,
            region,
            gate,
            in_gate: false,
            group,
            warm,
            trickle_from: None,
            unfit: false,
            video_spec: None,
            audio_spec: None,
            out: VecDeque::new(),
            events: EventQueue::default(),
            releases,
            epoll: ep,
            timer,
            stats: Stats::default(),
            stopped: false,
            buf: vec![0; MAX_MESSAGE],
            msg: Vec::with_capacity(MAX_MESSAGE),
        };
        d.service();
        if let Some(Event::Fatal { reason }) = d.events.q.back() {
            return Err(DecoderError::Config(reason.clone()));
        }
        Ok(d)
    }

    fn now(&self) -> Millis {
        self.epoch.elapsed().as_millis() as Millis
    }

    /// Converted output for every video stream of the next `Streams` (and of the current
    /// session, sent again): `None` for native frames.
    pub fn set_video_output(&mut self, spec: Option<VideoSpec>) {
        self.video_spec = spec;
    }

    /// Resampled output for every audio stream of the next `Streams`: `None` for native.
    pub fn set_audio_output(&mut self, spec: Option<AudioSpec>) {
        self.audio_spec = spec;
    }

    /// Sends one event of a receiver. Never blocks. Video streams are announced to decode on
    /// the device when the pool has a hardware decoder ([`PoolConfig::hw`]), and with
    /// `device_frames` when it also has device slots ([`PoolConfig::device_slots`]).
    pub fn try_send(&mut self, ev: InputEvent) -> Result<(), SendError> {
        self.service();
        match ev {
            InputEvent::Streams(list) => {
                let opens = list
                    .into_iter()
                    .map(|info| {
                        let output = match info.codec.kind() {
                            MediaKind::Video => self
                                .video_spec
                                .map_or(OutputSpec::Native, OutputSpec::Video),
                            MediaKind::Audio => self
                                .audio_spec
                                .map_or(OutputSpec::Native, OutputSpec::Audio),
                            MediaKind::Data => OutputSpec::Native,
                        };
                        let decode = if self.cfg.hw != HwDecode::Off
                            && info.codec.kind() == MediaKind::Video
                        {
                            DecodeOn::Device
                        } else {
                            DecodeOn::Host
                        };
                        StreamOpen {
                            info,
                            output,
                            decode,
                            device_frames: decode == DecodeOn::Device && self.cfg.device_slots > 0,
                        }
                    })
                    .collect();
                self.try_send_streams(opens)
            }
            InputEvent::Packet(p) => self.send_packet(p, false),
            InputEvent::End(_) => {
                self.session = None;
                if let Some(run) = self.run.as_mut() {
                    let now = self.epoch.elapsed().as_millis() as Millis;
                    run.wd.end_sent(now);
                    self.ctrl(&ToWorker::End, None);
                }
                Ok(())
            }
        }
    }

    /// Announces streams with an explicit output for each.
    pub fn try_send_streams(&mut self, opens: Vec<StreamOpen>) -> Result<(), SendError> {
        if opens.iter().any(|o| !codec_supported(o.info.codec))
            || ToWorker::Streams(opens.clone())
                .encode(&mut self.msg)
                .is_err()
        {
            return Err(SendError::BadStreams);
        }
        // A decoder on an NVIDIA card that has no device memory, and is not to get any, asks
        // for no device frames: its worker may be one made ahead, which was told the pool's
        // device slots and would ask for a pool to be denied it.
        let mut opens = opens;
        if self.cfg.hw == HwDecode::Cuda && !self.region.card {
            for o in &mut opens {
                o.device_frames = false;
            }
        }
        self.session = Some(opens.clone());
        if let Some(run) = self.run.as_mut() {
            run.streams.replace(&opens);
            let now = self.epoch.elapsed().as_millis() as Millis;
            run.budget.set_streams(run.streams.len(), now);
            run.wait_key.clear();
            self.ctrl(&ToWorker::Streams(opens), None);
        }
        Ok(())
    }

    /// Sends a key frame whose following packets will not be sent (`PacketRef::alone`): the
    /// worker hands out its picture at once. Never blocks.
    pub fn try_send_alone(&mut self, p: tb_media::Packet) -> Result<(), SendError> {
        self.service();
        self.send_packet(p, true)
    }

    fn send_packet(&mut self, p: tb_media::Packet, alone: bool) -> Result<(), SendError> {
        let stats = &mut self.stats;
        let Some(run) = self
            .run
            .as_mut()
            .filter(|r| !r.sock_closed && r.killed.is_none())
        else {
            stats.dropped_unavailable += 1;
            return Err(SendError::Unavailable);
        };
        let Some(kind) = run.streams.kind(p.stream) else {
            stats.dropped_unknown += 1;
            return Err(SendError::UnknownStream);
        };
        if kind == MediaKind::Video && run.wait_key.contains(&p.stream) {
            if !p.keyframe {
                stats.dropped_awaiting_key += 1;
                return Err(SendError::AwaitingKeyframe);
            }
            run.wait_key.remove(&p.stream);
        }
        let Ok(len) = u32::try_from(p.data.len()) else {
            stats.dropped_too_large += 1;
            return Err(SendError::TooLarge);
        };
        if u64::from(len) > run.ring.max_packet() || len == 0 {
            stats.dropped_too_large += 1;
            return Err(SendError::TooLarge);
        }
        if !run.pending.is_empty() {
            stats.dropped_full += 1;
            return Err(SendError::Full);
        }
        let Some(span) = run.ring.reserve(len) else {
            stats.dropped_full += 1;
            return Err(SendError::Full);
        };
        if !run.ring_map.copy_in(span.offset, &p.data) {
            let _ = run.ring.unreserve(span);
            stats.dropped_full += 1;
            return Err(SendError::Full);
        }
        let m = ToWorker::Packet(PacketRef {
            stream: p.stream,
            pts: p.pts,
            dts: p.dts,
            duration: p.duration,
            keyframe: p.keyframe,
            alone,
            pos: span.pos,
            len,
        });
        if m.encode(&mut self.msg).is_err() {
            let _ = run.ring.unreserve(span);
            stats.dropped_too_large += 1;
            return Err(SendError::TooLarge);
        }
        match tb_sandbox::ipc::send(run.sock.as_fd(), &self.msg, None, true) {
            Ok(()) => {}
            Err(_) => {
                let _ = run.ring.unreserve(span);
                stats.dropped_full += 1;
                return Err(SendError::Full);
            }
        }
        run.streams.note_packet(p.stream, p.pts, p.dts);
        stats.packets += 1;
        stats.bytes += u64::from(len);
        let now = self.epoch.elapsed().as_millis() as Millis;
        run.wd.set_pending(true, now);
        Ok(())
    }

    /// Sends a control message, or queues it behind others while the socket is full.
    fn ctrl(&mut self, m: &ToWorker, fd: Option<OwnedFd>) {
        let Some(run) = self.run.as_mut() else { return };
        if m.encode(&mut self.msg).is_err() {
            tracing::error!(decoder = %self.name, "control message does not encode");
            return;
        }
        run.pending.push_back((self.msg.clone(), fd));
        flush(run);
        if run.pending.len() > MAX_PENDING {
            kill(run, KillReason::Stall);
        }
    }

    /// The next decoded frame, waiting until `deadline` (`None`: do not wait). Returns `None`
    /// at the deadline, or early when an event was queued ([`Decoder::events`]).
    ///
    /// A loop on this alone (`while let Some(f) = dec.poll(..)`) ends only when the worker
    /// stops sending: use [`Decoder::frames`], which is bounded, for the loop of a thread
    /// that has other things to do.
    pub fn poll(&mut self, deadline: Option<Instant>) -> Option<Decoded> {
        let events_before = self.events.pushed;
        loop {
            self.service();
            if let Some(f) = self.out.pop_front() {
                return Some(f);
            }
            if self.events.pushed != events_before {
                return None;
            }
            let left = deadline?.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            let ts = rustix::time::Timespec {
                tv_sec: left.as_secs() as i64,
                tv_nsec: i64::from(left.subsec_nanos()),
            };
            let mut evs = Vec::with_capacity(8);
            let _ = epoll::wait(
                &self.epoll,
                rustix::buffer::spare_capacity(&mut evs),
                Some(&ts),
            );
        }
    }

    /// The frames of one turn of the caller's loop: those ready now and those that arrive
    /// until `deadline`, and at most [`Decoder::frame_budget`] of them. The iterator ends at
    /// the deadline, at the budget, or when an event was queued, whichever comes first, so
    /// the loop around it comes round to its other work (its input, its events, its stop
    /// flag) however fast a worker sends. What it did not hand out waits for the next turn.
    pub fn frames(&mut self, deadline: Instant) -> Frames<'_> {
        Frames {
            left: self.frame_budget(),
            taken: false,
            deadline,
            dec: self,
        }
    }

    /// Frames one [`Decoder::frames`] hands out at most: the slots of a video pool, of a
    /// device pool and of an audio pool, what a worker with one stream of each can have ready
    /// at once.
    pub fn frame_budget(&self) -> usize {
        usize::from(self.cfg.video_slots)
            + usize::from(self.cfg.device_slots)
            + usize::from(self.cfg.audio_slots)
    }

    /// Events since the last call.
    pub fn events(&mut self) -> impl Iterator<Item = Event> + '_ {
        self.events.q.drain(..)
    }

    /// Another region for this decoder's pictures from now on, or none (`None`). The pools
    /// its worker has stay where they are until the worker has asked anew, which it is told
    /// to do now; frames in the region before stay valid, and the caller keeps that region
    /// while [`Decoder::has_region`] says so. Given the region it has already, nothing
    /// happens.
    pub fn set_region(&mut self, region: Option<DeviceRegion>) -> Result<(), DecoderError> {
        if region.is_some_and(|r| r.len == 0) {
            return Err(DecoderError::Config("an empty device region".into()));
        }
        if self.region.set(region) {
            self.ctrl(&ToWorker::Repool, None);
        }
        Ok(())
    }

    /// Whether region `id` ([`DeviceRegion::id`]) is this decoder's: the one its pools are
    /// granted from, or one before it that a pool of its worker or a frame the caller holds
    /// is still in. Up to date after [`Decoder::service`].
    pub fn has_region(&self, id: u32) -> bool {
        self.region.has(id)
    }

    /// The counters.
    pub fn stats(&self) -> Stats {
        Stats {
            supervisor: self.sup.counters(),
            events_lost: self.events.lost,
            ..self.stats
        }
    }

    /// The confinement of the current worker (as reported so far).
    pub fn confinement(&self) -> Option<&Confinement> {
        self.run.as_ref().map(|r| r.child.confinement())
    }

    /// The process id of the current worker (as this process sees it). Decoders that share a
    /// worker ([`PoolConfig::shared`]) have the same.
    pub fn worker_pid(&self) -> Option<i32> {
        self.run.as_ref().map(|r| r.child.pid())
    }

    /// Whether a worker is ready.
    pub fn is_ready(&self) -> bool {
        self.run.as_ref().is_some_and(|r| r.ready)
    }

    /// Waits until a worker is ready, at most `timeout`. Frames that arrive meanwhile stay
    /// queued for [`Decoder::poll`].
    pub fn wait_ready(&mut self, timeout: Duration) -> bool {
        let end = Instant::now() + timeout;
        loop {
            self.service();
            if self.is_ready() {
                return true;
            }
            if self.stopped || Instant::now() >= end {
                return false;
            }
            let mut evs = Vec::with_capacity(8);
            let ts = rustix::time::Timespec {
                tv_sec: 0,
                tv_nsec: 5_000_000,
            };
            let _ = epoll::wait(
                &self.epoll,
                rustix::buffer::spare_capacity(&mut evs),
                Some(&ts),
            );
        }
    }

    /// Stops: asks the worker to exit, waits at most `timeout`, then kills it. No restarts.
    pub fn shutdown(mut self, timeout: Duration) {
        self.sup.stop();
        self.stopped = true;
        let Some(mut run) = self.run.take() else {
            return;
        };
        run.shutdown = true;
        if ToWorker::Shutdown.encode(&mut self.msg).is_ok() {
            run.pending.push_back((self.msg.clone(), None));
            flush(&mut run);
        }
        let Proc::Own(child) = &mut run.child else {
            // a session of a shared worker: told to end; the worker goes on for the others
            return;
        };
        let end = Instant::now() + timeout;
        while Instant::now() < end {
            if let Ok(Some(_)) = child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    // -----------------------------------------------------------------------------------------

    /// Everything that is due now.
    fn service(&mut self) {
        let now = self.now();
        // slots given back by dropped frames
        let released = self.releases.drain();
        let mut by_pool: BTreeMap<u32, Vec<u16>> = BTreeMap::new();
        for (g, slot) in released {
            // a frame in the region, of this worker or of one before it: its range can go
            // once the pool is gone and no frame of it is held
            if slot.memory() == SlotMemory::Region {
                self.region.unhold(g, slot.pool());
            }
            let Some(run) = self.run.as_mut().filter(|r| r.generation == g) else {
                continue;
            };
            match run.pools.release(slot) {
                Released::ToWorker { pool, slot } => by_pool.entry(pool).or_default().push(slot),
                Released::PoolGone(p) => forget_pool(run, &mut self.region, p),
                Released::Nothing => {}
            }
        }
        for (pool, slots) in by_pool {
            self.ctrl(&ToWorker::Release { pool, slots }, None);
        }
        // pools of surfaces nothing here can map any more: the worker may destroy them
        for (g, pool) in self.releases.drain_gone() {
            if self.run.as_ref().is_some_and(|r| r.generation == g) {
                self.ctrl(&ToWorker::PoolGone { pool }, None);
            }
        }
        self.read_messages(now);
        if let Err(v) = self.drain_stderr(now) {
            self.violation(v);
        }
        if let Some(run) = self.run.as_mut() {
            flush(run);
            if run.ready {
                run.wd.set_pending(run.ring.pending() > 0, now);
            }
            match run.wd.check(now) {
                Verdict::Ok => {}
                Verdict::Ping(seq) => self.ctrl(&ToWorker::Ping { seq }, None),
                Verdict::Kill(r) => {
                    // (once: the verdict stays until the worker's exit has been seen)
                    if let Some(run) = self.run.as_mut()
                        && run.killed.is_none()
                    {
                        tracing::warn!(decoder = %self.name, reason = ?r, "killing the worker");
                        kill(run, r);
                    }
                }
            }
        }
        self.check_exit(now);
        match self.sup.poll(now) {
            Some(Action::Spawn) if !self.stopped => {
                // A worker made ahead, if the pool has one: it is ready now, and nothing is
                // started. Else a worker is started, through the gate (no place in it:
                // asked again at the next poll).
                let waited = now.saturating_sub(*self.trickle_from.get_or_insert(now));
                if !self.in_gate && self.group.is_none() && waited < TRICKLE_MS && self.warm.held()
                {
                    // the pool holds the starts, or has just handed a worker out: at a
                    // next poll
                } else if !self.in_gate
                    && let Some(run) = self.adopt(now)
                {
                    self.trickle_from = None;
                    self.unfit = false;
                    self.begin(run, now);
                    self.ready(now);
                } else if !self.in_gate
                    && self.group.is_none()
                    && !self.unfit
                    && self.warm.trickling()
                    && waited < TRICKLE_MS
                {
                    // the pool's next worker is on its way: taken at a next poll
                } else if self.in_gate || self.gate.try_enter() {
                    self.trickle_from = None;
                    self.unfit = false;
                    self.in_gate = true;
                    if self.group.is_none() {
                        self.warm.found_none();
                    }
                    self.start(now);
                    if self.run.is_none() {
                        self.leave_gate();
                    }
                }
            }
            Some(Action::Healthy) => self.events.push(Event::Healthy),
            _ => {}
        }
        self.arm_timer(now);
    }

    fn arm_timer(&mut self, now: Millis) {
        let mut next = self.sup.deadline();
        if let Some(run) = &self.run {
            let d = run.wd.deadline();
            next = Some(next.map_or(d, |n| n.min(d)));
        }
        let delay = next.map(|t| t.saturating_sub(now).max(1));
        let spec = rustix::time::Itimerspec {
            it_interval: rustix::time::Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            it_value: match delay {
                Some(ms) => rustix::time::Timespec {
                    tv_sec: (ms / 1000) as i64,
                    tv_nsec: ((ms % 1000) * 1_000_000) as i64,
                },
                None => rustix::time::Timespec {
                    tv_sec: 0,
                    tv_nsec: 0,
                },
            },
        };
        let mut b = [0u8; 8];
        let _ = rustix::io::read(&self.timer, &mut b);
        let _ = rustix::time::timerfd_settime(
            &self.timer,
            rustix::time::TimerfdTimerFlags::empty(),
            &spec,
        );
    }

    /// A worker has been started (or taken ready): it is this decoder's, and is told the
    /// session's streams if there is a session.
    fn begin(&mut self, run: Running, now: Millis) {
        self.sup.started(now);
        self.run = Some(run);
        if let Some(opens) = self.session.clone()
            && let Some(run) = self.run.as_mut()
        {
            // the session goes on: video resumes at a key frame
            run.streams.replace(&opens);
            run.budget.set_streams(run.streams.len(), now);
            run.wait_key = opens
                .iter()
                .filter(|o| o.info.codec.kind() == MediaKind::Video)
                .map(|o| o.info.index)
                .collect();
            self.ctrl(&ToWorker::Streams(opens), None);
        }
    }

    /// The worker has said `Ready` and its confinement holds: the decoder says so.
    fn ready(&mut self, now: Millis) {
        let Some(run) = self.run.as_mut() else { return };
        let conf = run.child.confinement().clone();
        run.wd.ready(now);
        self.sup.ready(now);
        self.events.push(Event::Started {
            generation: run.generation,
            confinement: conf,
        });
    }

    /// A worker made ahead, as this decoder's running worker: the oldest of the pool that
    /// has not ended and whose device answers ([`warm::check`]). The others are discarded
    /// on the way. `None`: the pool has none (or the decoder shares its worker), and a
    /// worker is started.
    fn adopt(&mut self, now: Millis) -> Option<Running> {
        if self.group.is_some() {
            return None;
        }
        loop {
            let mut r = self.warm.take()?;
            if let Err(why) = warm::check(&mut r) {
                tracing::warn!(decoder = %self.name, worker = %r.name, ?why, waited_s = r.since.elapsed().as_secs(), "a ready worker is not fit for an input: discarded");
                self.warm.discarded(why);
                self.unfit = true;
                // (dropped here: killed and reaped)
                continue;
            }
            let waited = r.since.elapsed();
            let (worker, conf) = (r.name.clone(), r.confinement.clone());
            match self.running(Proc::Own(r.child), r.sock, r.ring_map, None, now) {
                Ok(mut run) => {
                    run.hello = true;
                    run.ready = true;
                    self.warm.handed_out();
                    tracing::info!(decoder = %self.name, generation = run.generation, worker = %worker, waited_s = waited.as_secs(), confinement = %conf, "worker ready (made ahead)");
                    return Some(run);
                }
                Err(e) => {
                    tracing::error!(decoder = %self.name, worker = %worker, error = %e, "a ready worker could not be taken");
                    self.warm.discarded(Discard::NoAnswer);
                }
            }
        }
    }

    fn start(&mut self, now: Millis) {
        match self.try_start(now) {
            Ok(run) => self.begin(run, now),
            Err(e) => {
                tracing::error!(decoder = %self.name, error = %e, "worker could not be started");
                self.warm
                    .start_failed(&e.to_string(), matches!(e, StartError::Fatal(_)));
                self.sup.started(now);
                if matches!(e, StartError::Fatal(_)) {
                    self.sup.stop();
                    self.stopped = true;
                    self.events.push(Event::Fatal {
                        reason: e.to_string(),
                    });
                }
                let o = self.sup.exited(now, ExitClass::SetupFailed);
                self.outcome(now, o);
            }
        }
    }

    fn try_start(&mut self, now: Millis) -> Result<Running, StartError> {
        let cfg = &*self.cfg;
        let (ours, theirs) = tb_sandbox::ipc::pair().map_err(StartError::Sys)?;
        let ring_fd = tb_sandbox::shm::create(c"tb-input-ring", cfg.input_ring_bytes)
            .map_err(StartError::Sys)?;
        let len =
            usize::try_from(cfg.input_ring_bytes).map_err(|_| StartError::Sys(Errno::INVAL))?;
        let ring_map = Mapping::map(&ring_fd, len, true).map_err(StartError::Sys)?;
        tb_sandbox::shm::seal(ring_fd.as_fd(), true).map_err(StartError::Sys)?;
        let policy = worker_policy(cfg, 1);
        let child = match &self.group {
            // a session in the group's worker (which this may start)
            Some(g) => Proc::Shared(g.attach(theirs)?),
            None => {
                let mut cmd = worker_command(cfg);
                cmd.arg(&self.name);
                Proc::Own(tb_sandbox::spawn(&cmd, theirs, &policy).map_err(spawn_error)?)
            }
        };
        let configure = ToWorker::Configure(Configure {
            // only what this decoder can grant: a worker told 0 asks for no device pool
            device_slots: match cfg.hw {
                HwDecode::Vaapi => cfg.device_slots,
                HwDecode::Cuda if self.region.card => cfg.device_slots,
                HwDecode::Cuda | HwDecode::Off => 0,
            },
            ..warm::ready_configure(cfg)
        });
        self.running(child, ours, ring_map, Some((configure, ring_fd)), now)
    }

    /// The state of a worker that is this decoder's from now: its socket, its ring, its
    /// descriptors in the decoder's poll set. `configure`: the first message and the ring's
    /// memfd, for a worker that has yet to be told (one made ahead has been).
    fn running(
        &mut self,
        child: Proc,
        ours: OwnedFd,
        ring_map: Mapping,
        configure: Option<(ToWorker, OwnedFd)>,
        now: Millis,
    ) -> Result<Running, StartError> {
        let cfg = &*self.cfg;
        tb_sandbox::ipc::set_nonblocking(&ours).map_err(StartError::Sys)?;
        self.generation += 1;
        let mut run = Running {
            generation: self.generation,
            child,
            sock: ours,
            ring: InputRing::new(cfg.input_ring_bytes)
                .map_err(|_| StartError::Sys(Errno::INVAL))?,
            ring_map,
            pools: PoolTable::default(),
            maps: BTreeMap::new(),
            surfaces: BTreeMap::new(),
            tokens: BTreeMap::new(),
            streams: Streams::default(),
            wd: Watchdog::new(cfg.watchdog.clone(), now),
            hello: false,
            ready: false,
            killed: None,
            shutdown: false,
            pending: VecDeque::new(),
            wait_key: BTreeSet::new(),
            sock_closed: false,
            stderr_buf: Vec::new(),
            budget: MessageBudget::new(cfg.flood.clone(), now),
            stderr_budget: StderrBudget::new(&cfg.flood, now),
            log: LogLimiter::new(&cfg.flood, now),
            probes: 0,
        };
        if let Some((configure, ring_fd)) = configure {
            configure
                .encode(&mut self.msg)
                .map_err(|_| StartError::Sys(Errno::INVAL))?;
            run.pending.push_back((self.msg.clone(), Some(ring_fd)));
            flush(&mut run);
        }
        for (key, fd) in [
            (KEY_SOCK, Some(run.sock.as_fd())),
            (KEY_PIDFD, Some(run.child.pidfd())),
            (KEY_STDERR, run.child.stderr()),
        ] {
            if let Some(fd) = fd {
                epoll::add(
                    &self.epoll,
                    fd,
                    epoll::EventData::new_u64(key),
                    epoll::EventFlags::IN,
                )
                .map_err(StartError::Sys)?;
            }
        }
        Ok(run)
    }

    fn read_messages(&mut self, now: Millis) {
        for _ in 0..BATCH {
            let Some(run) = self.run.as_mut() else { return };
            // (a worker being killed is not listened to any more)
            if run.sock_closed || run.killed.is_some() {
                return;
            }
            let r = tb_sandbox::ipc::recv(run.sock.as_fd(), &mut self.buf, true);
            let m = match r {
                Ok(Some(m)) => m,
                Ok(None) | Err(Errno::CONNRESET) => {
                    run.sock_closed = true;
                    return;
                }
                Err(_) => return,
            };
            let res = if m.truncated || m.extra_fds {
                Err(Violation::Unexpected("oversized message or descriptors"))
            } else {
                FromWorker::decode(self.buf.get(..m.len).unwrap_or_default())
                    .map_err(Violation::from)
                    .and_then(|msg| {
                        // a descriptor comes with SurfaceBind, and with nothing else
                        if m.fd.is_some() != matches!(msg, FromWorker::SurfaceBind { .. }) {
                            return Err(Violation::Unexpected(
                                "descriptor, or SurfaceBind without one",
                            ));
                        }
                        self.handle(msg, m.fd, now)
                    })
            };
            if let Err(v) = res {
                self.violation(v);
                return;
            }
        }
    }

    fn violation(&mut self, v: Violation) {
        tracing::error!(decoder = %self.name, violation = %v, "worker protocol violation");
        self.stats.violations += 1;
        self.events.push(Event::Violation {
            what: v.to_string(),
        });
        if let Some(run) = self.run.as_mut() {
            kill(run, KillReason::Violation);
        }
    }

    fn handle(
        &mut self,
        msg: FromWorker,
        fd: Option<OwnedFd>,
        now: Millis,
    ) -> Result<(), Violation> {
        let Some(run) = self.run.as_mut() else {
            return Ok(());
        };
        if run.killed.is_some() {
            return Ok(());
        }
        if !run.hello && !matches!(msg, FromWorker::Hello { .. }) {
            return Err(Violation::Unexpected("message before Hello"));
        }
        if run.hello && !run.ready && !matches!(msg, FromWorker::Ready | FromWorker::Probe { .. }) {
            return Err(Violation::Unexpected("message before Ready"));
        }
        let limits = &self.cfg.limits;
        // What nothing the caller sent pays for draws on the worker's token bucket; the rest
        // is accounted where it is validated (`tb_decoder_proto::flood`).
        let cost = match &msg {
            FromWorker::Video(_) | FromWorker::Audio(_) => Some(Cost::Frame),
            FromWorker::NeedPool { .. } => Some(Cost::PoolRequest),
            FromWorker::RetirePool { .. } => Some(Cost::PoolRetire),
            FromWorker::SurfaceBind { .. } => Some(Cost::SurfaceBind),
            FromWorker::Error { .. } => Some(Cost::Note),
            FromWorker::Hello { .. }
            | FromWorker::Ready
            | FromWorker::StreamStatus { .. }
            | FromWorker::Consumed { .. }
            | FromWorker::Pong { .. }
            | FromWorker::CardChecked { .. }
            | FromWorker::Ended
            | FromWorker::Probe { .. } => None,
        };
        if let Some(cost) = cost {
            run.budget.charge(cost, now)?;
        }
        match msg {
            FromWorker::Hello { .. } => {
                if run.hello {
                    return Err(Violation::Unexpected("second Hello"));
                }
                run.hello = true;
            }
            FromWorker::Ready => {
                if run.ready {
                    return Err(Violation::Unexpected("second Ready"));
                }
                run.ready = true;
                if std::mem::take(&mut self.in_gate) {
                    self.gate.leave();
                }
                run.child.finish_reports(Duration::from_millis(200));
                let conf = run.child.confinement().clone();
                let missing = conf.missing(self.cfg.sandbox.policy().required());
                if !missing.is_empty() {
                    let reason =
                        format!("required confinement missing: {missing:?} (have: {conf})");
                    tracing::error!(decoder = %self.name, "{reason}");
                    self.warm.start_failed(&reason, true);
                    self.sup.stop();
                    self.stopped = true;
                    kill(run, KillReason::Startup);
                    self.events.push(Event::Fatal { reason });
                    return Ok(());
                }
                self.warm.start_ok();
                let weak = Layer::ALL.iter().any(|l| !conf.satisfied(*l));
                if weak {
                    tracing::warn!(decoder = %self.name, generation = run.generation, confinement = %conf, "worker ready with REDUCED confinement");
                } else {
                    tracing::info!(decoder = %self.name, generation = run.generation, confinement = %conf, "worker ready");
                }
                self.ready(now);
            }
            // (asked only of a worker made ahead, before it is a decoder's: here nothing
            // asked)
            FromWorker::CardChecked { .. } => {
                return Err(Violation::Unexpected("CardChecked nobody asked for"));
            }
            FromWorker::StreamStatus { stream, state } => {
                // owed by an announcement, or a violation: at most one refusal per announced
                // stream, so at most as many of these events
                run.streams.status(stream, state)?;
                if let StreamState::Refused(reason) = state {
                    self.events
                        .push_worker(Event::StreamRefused { stream, reason })?;
                }
            }
            // A device pool: surfaces of the worker with VA-API, a range of the caller's
            // region with CUDA. Where the configuration offers neither (no hardware decoder,
            // no device slots, CUDA without a region) the request is denied, not a violation:
            // the worker was told to ask for no device slots, and one that asks all the same
            // gets nothing by it.
            FromWorker::NeedPool {
                stream,
                class: PoolClass::Device,
                slot_size,
                slots,
            } => {
                let memory = match (self.cfg.hw, self.region.cur.as_mut()) {
                    _ if self.cfg.device_slots == 0 => DeviceMemory::None,
                    (HwDecode::Vaapi, _) => DeviceMemory::Surfaces,
                    (HwDecode::Cuda, Some((_, region))) => DeviceMemory::Region {
                        region,
                        generation: run.generation,
                    },
                    (HwDecode::Cuda | HwDecode::Off, _) => DeviceMemory::None,
                };
                match run.pools.request_device(
                    &run.streams,
                    stream,
                    slot_size,
                    slots,
                    limits,
                    memory,
                )? {
                    Ok(g) => {
                        if g.memory == tb_decoder_proto::wire::PoolMemory::Surfaces {
                            run.surfaces
                                .insert(g.pool, vec![None; usize::from(g.slots)]);
                            run.tokens.insert(
                                g.pool,
                                frames::PoolToken::new(
                                    Arc::clone(&self.releases),
                                    run.generation,
                                    g.pool,
                                ),
                            );
                        }
                        self.ctrl(&ToWorker::PoolGrant(g), None);
                    }
                    Err(deny) => {
                        if matches!(deny, tb_decoder_proto::pool::Deny::NoDevice) {
                            tracing::info!(decoder = %self.name, stream = stream.0, %deny, "device pool denied: host memory until a region is had");
                        } else {
                            tracing::warn!(decoder = %self.name, stream = stream.0, %deny, "device pool denied");
                        }
                        self.stats.pools_denied += 1;
                        self.ctrl(&ToWorker::PoolDenied { stream }, None);
                    }
                }
            }
            FromWorker::SurfaceBind { pool, slot, len } => {
                let Some(fd) = fd else {
                    return Err(Violation::Unexpected("SurfaceBind without a descriptor"));
                };
                // the descriptor's real size (a DMA-BUF reports it at a seek to its end;
                // what cannot seek is no buffer)
                let size = rustix::fs::seek(&fd, rustix::fs::SeekFrom::End(0)).unwrap_or(0);
                if size < len {
                    return Err(Violation::Bind { pool, slot, len });
                }
                run.pools.bind(pool, slot, len)?;
                let token = run
                    .tokens
                    .get(&pool)
                    .cloned()
                    .ok_or(Violation::UnknownPool(pool))?;
                let place = run
                    .surfaces
                    .get_mut(&pool)
                    .and_then(|s| s.get_mut(usize::from(slot)))
                    .ok_or(Violation::UnknownPool(pool))?;
                *place = Some(Arc::new(Surface::new(fd, len, token)));
            }
            FromWorker::NeedPool {
                stream,
                class: PoolClass::Host,
                slot_size,
                slots,
            } => match run
                .pools
                .request(&run.streams, stream, slot_size, slots, limits)?
            {
                Ok(g) => {
                    let bytes = g.slot_size * u64::from(g.slots);
                    let made = (|| -> Result<(OwnedFd, Mapping), Errno> {
                        let fd = tb_sandbox::shm::create(c"tb-output-pool", bytes)?;
                        tb_sandbox::shm::seal(fd.as_fd(), false)?;
                        let len = usize::try_from(bytes).map_err(|_| Errno::INVAL)?;
                        let map = Mapping::map(&fd, len, false)?;
                        Ok((fd, map))
                    })();
                    match made {
                        Ok((fd, map)) => {
                            run.maps.insert(g.pool, Arc::new(map));
                            self.ctrl(&ToWorker::PoolGrant(g), Some(fd));
                        }
                        Err(e) => {
                            tracing::error!(decoder = %self.name, error = %e, "output pool");
                            let _ = run.pools.retire(g.pool);
                            self.stats.pools_denied += 1;
                            self.ctrl(&ToWorker::PoolDenied { stream }, None);
                        }
                    }
                }
                Err(deny) => {
                    tracing::warn!(decoder = %self.name, stream = stream.0, %deny, "output pool denied");
                    self.stats.pools_denied += 1;
                    self.ctrl(&ToWorker::PoolDenied { stream }, None);
                }
            },
            FromWorker::RetirePool { pool } => {
                if run.pools.retire(pool)? {
                    forget_pool(run, &mut self.region, pool);
                }
            }
            FromWorker::Video(v) => {
                let slot = run.pools.accept_video(&v, &run.streams, limits)?;
                let unknown = Violation::UnknownPool(v.pool);
                let mem = match slot.memory() {
                    SlotMemory::Host => None,
                    SlotMemory::Region => {
                        let region = self
                            .region
                            .hold(run.generation, v.pool)
                            .ok_or(unknown.clone())?;
                        Some(frames::DeviceMem::Region {
                            region,
                            offset: slot.offset(),
                            len: slot.len(),
                        })
                    }
                    SlotMemory::Surface => Some(frames::DeviceMem::Surface(
                        run.surfaces
                            .get(&v.pool)
                            .and_then(|s| s.get(usize::from(slot.slot())))
                            .cloned()
                            .flatten()
                            .ok_or(unknown.clone())?,
                    )),
                };
                run.wd.progress(Progress::frame(&slot), now);
                self.stats.video_frames += 1;
                let queue = Arc::clone(&self.releases);
                self.out.push_back(match mem {
                    Some(mem) => {
                        self.stats.device_frames += 1;
                        frames::device_video(v.desc, mem, slot, run.generation, queue)
                    }
                    None => {
                        let map = run.maps.get(&v.pool).cloned().ok_or(unknown)?;
                        frames::video(v.desc, map, slot, run.generation, queue)
                    }
                });
            }
            FromWorker::Audio(a) => {
                let slot = run.pools.accept_audio(&a, &run.streams, limits)?;
                let map = run
                    .maps
                    .get(&a.pool)
                    .cloned()
                    .ok_or(Violation::UnknownPool(a.pool))?;
                run.wd.progress(Progress::frame(&slot), now);
                self.stats.audio_frames += 1;
                self.out.push_back(frames::audio(
                    a.desc,
                    map,
                    slot,
                    run.generation,
                    Arc::clone(&self.releases),
                ));
            }
            FromWorker::Consumed { upto } => {
                // only an advance of the ring is progress: the proof comes from the ring
                let advanced = run.ring.consumed(upto)?;
                run.wd.progress(advanced.into(), now);
            }
            FromWorker::Pong { seq, stats } => {
                run.wd.pong(seq)?;
                self.stats.worker = stats;
            }
            FromWorker::Ended => {
                run.wd.ended(now)?;
                self.events.push_worker(Event::Drained)?;
            }
            // (code 4, a device pool denied, is the worker going through host memory until the
            // caller has a region for it, which a decoder started by a reload has a moment
            // later: no warning, 12 of them at a new install's first Apply on nixark)
            FromWorker::Error { code: 4, text } => {
                tracing::info!(decoder = %self.name, text = %sanitize(&text), "worker");
            }
            FromWorker::Error { code, text } => match run.log.line(now) {
                Some(suppressed) => {
                    tracing::warn!(decoder = %self.name, code, text = %sanitize(&text), suppressed, "worker");
                }
                None => self.stats.log_lines_suppressed += 1,
            },
            FromWorker::Probe { stage, results } => {
                // a test mode: each stage once, and only when the probe was asked for
                let bit = match stage {
                    ProbeStage::BeforeSeccomp => 1,
                    ProbeStage::AfterSeccomp => 2,
                };
                if self.cfg.fault != Fault::Probe || run.probes & bit != 0 {
                    return Err(Violation::Unexpected("Probe"));
                }
                run.probes |= bit;
                self.events.push_worker(Event::Probe { stage, results })?;
            }
        }
        Ok(())
    }

    /// Reads the worker's stderr (a bounded amount per call) and logs its lines, as many as
    /// the rate limit lets through; the rest are counted. More bytes than the worker's
    /// stderr budget is a violation.
    fn drain_stderr(&mut self, now: Millis) -> Result<(), Violation> {
        let Some(run) = self.run.as_mut() else {
            return Ok(());
        };
        let Some(fd) = run.child.stderr() else {
            return Ok(());
        };
        let mut b = [0u8; 4096];
        let mut read = 0usize;
        for _ in 0..4 {
            match rustix::io::read(fd, &mut b) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    read += n;
                    run.stderr_buf
                        .extend_from_slice(b.get(..n).unwrap_or_default());
                }
            }
        }
        let mut suppressed_now = 0u64;
        let mut line = |text: &[u8], log: &mut LogLimiter| {
            // (its line ending is not part of it: sanitized, it read as a '?')
            let text = text.strip_suffix(b"\n").unwrap_or(text);
            let text = text.strip_suffix(b"\r").unwrap_or(text);
            // (the worker saying it has its hardware decoder is no warning)
            if text.starts_with(b"tb-avworker: hardware decoder ") {
                tracing::debug!(decoder = %self.name, generation = run.generation, "worker: {}", sanitize(text));
                return;
            }
            match log.line(now) {
                Some(suppressed) => {
                    tracing::warn!(decoder = %self.name, generation = run.generation, suppressed, "worker stderr: {}", sanitize(text));
                }
                None => suppressed_now += 1,
            }
        };
        while let Some(i) = run.stderr_buf.iter().position(|c| *c == b'\n') {
            let text: Vec<u8> = run.stderr_buf.drain(..=i).collect();
            line(&text, &mut run.log);
        }
        if run.stderr_buf.len() > 1024 {
            line(&run.stderr_buf, &mut run.log);
            run.stderr_buf.clear();
        }
        self.stats.log_lines_suppressed += suppressed_now;
        run.stderr_budget.charge(read, now)
    }

    fn check_exit(&mut self, now: Millis) {
        let Some(run) = self.run.as_mut() else { return };
        let exit = match run.child.try_wait(run.sock_closed) {
            Ok(Some(e)) => e,
            Ok(None) => return,
            Err(e) => {
                tracing::error!(decoder = %self.name, error = %e, "waitid");
                return;
            }
        };
        let raw = match exit.status {
            tb_sandbox::ExitStatus::Exited(c) => RawExit::Code(c),
            tb_sandbox::ExitStatus::Signaled(s) => RawExit::Signal(s),
        };
        let class = if let Some((stage, errno)) = exit.setup_failed {
            tracing::error!(decoder = %self.name, ?stage, errno, "sandbox set-up failed");
            ExitClass::SetupFailed
        } else {
            classify(raw, run.killed, run.shutdown)
        };
        // a worker that ends before it is ready is a start that failed (one the decoder
        // ends itself, as it stops, is not)
        if !run.ready && !run.shutdown {
            let why = match exit.setup_failed {
                Some((stage, errno)) => {
                    format!("the worker's sandbox set-up failed ({stage:?}, errno {errno})")
                }
                None => format!(
                    "the worker ended before its {} ({class:?})",
                    if run.hello { "Ready" } else { "Hello" }
                ),
            };
            self.warm.start_failed(&why, false);
        }
        let generation = run.generation;
        // unregister and drop the worker's descriptors and mappings (frames the caller holds
        // keep their own mappings alive)
        for fd in [
            Some(run.sock.as_fd()),
            Some(run.child.pidfd()),
            run.child.stderr(),
        ]
        .into_iter()
        .flatten()
        {
            let _ = epoll::delete(&self.epoll, fd);
        }
        // its last words (it is dead: a flood of them is no violation any more)
        let _ = self.drain_stderr(now);
        if let Some(n) = self
            .run
            .as_mut()
            .map(|r| r.log.take_suppressed())
            .filter(|n| *n > 0)
        {
            tracing::warn!(decoder = %self.name, generation, suppressed = n, "worker log lines suppressed (rate limit)");
        }
        self.run = None;
        self.leave_gate();
        // its device pools are gone; ranges with frames the caller holds stay taken
        self.region.worker_gone(generation);
        match class {
            ExitClass::Clean => tracing::info!(decoder = %self.name, generation, "worker exited"),
            c => tracing::warn!(decoder = %self.name, generation, class = ?c, "worker ended"),
        }
        self.events.push(Event::Exited { generation, class });
        let o = self.sup.exited(now, class);
        self.outcome(now, o);
    }

    fn outcome(&mut self, now: Millis, o: Outcome) {
        match o {
            Outcome::RestartAt(t) => self.events.push(Event::Restarting {
                after: Duration::from_millis(t.saturating_sub(now)),
            }),
            Outcome::CircuitOpen(t) => {
                tracing::error!(decoder = %self.name, "circuit open: no decoding for {} ms", t.saturating_sub(now));
                self.events.push(Event::CircuitOpen {
                    for_: Duration::from_millis(t.saturating_sub(now)),
                });
            }
            Outcome::Stopped => {}
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // the Child's own drop kills and reaps the worker
        self.run = None;
        self.leave_gate();
    }
}

impl Decoder {
    fn leave_gate(&mut self) {
        if std::mem::take(&mut self.in_gate) {
            self.gate.leave();
        }
    }
}

/// A bounded batch of frames ([`Decoder::frames`]).
#[derive(Debug)]
pub struct Frames<'a> {
    dec: &'a mut Decoder,
    deadline: Instant,
    left: usize,
    taken: bool,
}

impl Iterator for Frames<'_> {
    type Item = Decoded;

    fn next(&mut self) -> Option<Decoded> {
        // The budget, and the deadline even while frames are ready (after the first, so that
        // a caller whose own work takes longer than its deadline still gets one each turn).
        if self.left == 0 || (self.taken && Instant::now() >= self.deadline) {
            return None;
        }
        let f = self.dec.poll(Some(self.deadline))?;
        self.left -= 1;
        self.taken = true;
        Some(f)
    }
}

/// Why a worker could not be started.
#[derive(Debug, thiserror::Error)]
enum StartError {
    #[error("{0}")]
    Sys(Errno),
    #[error("spawn: {0}")]
    Spawn(String),
    #[error("{0}")]
    Fatal(String),
}

/// Sends queued control messages until the socket is full.
fn flush(run: &mut Running) {
    while let Some((m, fd)) = run.pending.front() {
        match tb_sandbox::ipc::send(run.sock.as_fd(), m, fd.as_ref().map(AsFd::as_fd), true) {
            Ok(()) => {
                run.pending.pop_front();
            }
            Err(Errno::AGAIN) => return,
            Err(_) => {
                run.sock_closed = true;
                run.pending.clear();
                return;
            }
        }
    }
}

/// A pool left the worker's table: its mapping, its surfaces and its range of the region go
/// (frames the caller holds keep their own mapping or surface).
fn forget_pool(run: &mut Running, region: &mut DevRegions, pool: u32) {
    run.maps.remove(&pool);
    run.surfaces.remove(&pool);
    // (the surfaces' holders elsewhere keep the token; the worker hears when the last goes)
    run.tokens.remove(&pool);
    region.pool_gone(run.generation, pool);
}

fn kill(run: &mut Running, reason: KillReason) {
    if run.killed.is_some() {
        return;
    }
    run.killed = Some(reason);
    match (&run.child, reason) {
        // A session of a shared worker that stalls, lies or does not shut down is ended by
        // itself: its socket is closed, its thread in the worker sees that the next time it
        // looks (it looks while it waits for anything) and ends, and the other sessions of
        // the worker go on. Seen on nixark with 50 inputs: sessions that stalled because the
        // machine was overloaded had their worker killed, eight inputs each time, which made
        // the overload worse.
        (
            Proc::Shared(_),
            KillReason::Stall | KillReason::Violation | KillReason::ShutdownTimeout,
        ) => {
            let _ = rustix::net::shutdown(&run.sock, rustix::net::Shutdown::Both);
            run.sock_closed = true;
        }
        // A session that does not answer its heartbeat is inside libav and looks at nothing:
        // only the process can be ended. A worker that does not start has no sessions yet.
        _ => run.child.kill(),
    }
}

#[allow(dead_code)]
fn _assert_send() {
    fn is_send<T: Send>() {}
    is_send::<Decoder>();
    is_send::<Decoded>();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The queue of events never holds more than its bound: a worker's event beyond it is
    /// the worker's violation, an event of the decoder's own displaces the oldest.
    #[test]
    fn the_event_queue_is_bounded() {
        let mut q = EventQueue::default();
        let refused = |i: u16| Event::StreamRefused {
            stream: StreamIndex(i),
            reason: Refusal::NoDecoder,
        };
        for i in 0..MAX_EVENTS as u16 {
            q.push_worker(refused(i)).unwrap();
        }
        for _ in 0..10_000 {
            assert_eq!(
                q.push_worker(Event::Drained),
                Err(Violation::Flood("events"))
            );
        }
        assert_eq!((q.q.len(), q.lost), (MAX_EVENTS, 0));
        // the decoder's own events always get in: the oldest go
        for _ in 0..10_000 {
            q.push(Event::Healthy);
        }
        assert_eq!((q.q.len(), q.lost), (MAX_EVENTS, 10_000));
        assert_eq!(q.pushed, MAX_EVENTS as u64 + 10_000);
        assert!(q.q.iter().all(|e| *e == Event::Healthy));
        // taken by the caller: room again
        q.q.clear();
        q.push_worker(Event::Drained).unwrap();
    }
}
