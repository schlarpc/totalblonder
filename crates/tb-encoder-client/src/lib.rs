//! The server's side of the sandboxed H.264 encoder.
//!
//! ```text
//! let pool = EncoderPool::new(EncoderConfig::new(worker_path))?;  // strict sandbox, or an error
//! let mut enc = pool.open("program-3", params)?;    // starts a sandboxed tb-encworker
//! loop {                                            // a plain OS thread, no async runtime
//!     let mut slot = enc.slot()?;                   // a free slot of shared memory (or Full)
//!     slot.planes_mut() ... write Y, U, V ...;      // planar 8-bit 4:2:0, rows unpadded
//!     slot.submit(pts, force_idr, sei)?;            // never blocks
//!     while let Some(au) = enc.poll() { mux(au) }   // never blocks
//!     let t = enc.set_rate(cap)?;                   // a ticket; access units report theirs
//!     for e in enc.events() { ... }                 // crashes, restarts, violations
//! }
//! ```
//!
//! An [`Encoder`] is one program's video encoder: a supervised worker process of its own,
//! owned and driven by one thread, with no thread inside. Every call does the bookkeeping
//! that is due (the worker's messages, heartbeats, the watchdog, its exit, restarts).
//!
//! - **Never blocks the caller.** [`Encoder::slot`] and [`Encoder::submit`] take a free slot
//!   of the frame pool or refuse ([`SubmitError::Full`], counted); the picture is written
//!   once, into shared memory, and announced in a small message sent with `MSG_DONTWAIT`.
//!   [`Encoder::poll`] returns at once. [`Encoder::wait`] is for a caller that wants to
//!   sleep until something happens; the encoder's descriptor ([`AsFd`]) is readable then, for
//!   a caller that multiplexes with `epoll`.
//! - **Input format**: planar 8-bit 4:2:0 (Y, then U, then V), rows unpadded, the session's
//!   size; one slot per picture. The PTS is a 90 kHz tick on the caller's grid, strictly
//!   increasing.
//! - **Nothing the worker says is believed unchecked** ([`tb_encoder_proto::session`]):
//!   access units must lie where the ring's accounting puts them, name a picture in flight,
//!   carry the IDR flag and ticket it was sent with, keep the reordering and latency bounds,
//!   and have an access unit's NAL structure ([`tb_encoder_proto::annexb`]). The parent
//!   computes every timestamp itself. A violation kills the worker.
//! - **A crash is an event**: [`Event::Exited`] with its class, [`Event::Lost`] for the
//!   pictures that died with it, then [`Event::Restarting`] or [`Event::CircuitOpen`]. The
//!   next worker starts with an IDR picture, at the latest cap, with its buffer as full as
//!   the parent's model of the mux's queue allows.
//!
//! This crate does not link libx264; the worker binary (`tb-encworker`) does.

use std::collections::VecDeque;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustix::event::epoll;
use rustix::io::Errno;
use tb_decoder_proto::flood::{FloodLimits, LogLimiter, StderrBudget};
use tb_decoder_proto::supervise::{
    Action, Counters, ExitClass, KillReason, Millis, Outcome, Progress, RawExit, RestartPolicy,
    Supervisor, Verdict, Watchdog, WatchdogConfig, classify,
};
use tb_decoder_proto::wire::{SeccompMode, sanitize};
pub use tb_encoder_proto::params::PicStruct;
use tb_encoder_proto::params::{ParamError, RateCap, SessionParams};
use tb_encoder_proto::session::{Program, SubmitError as ProtoSubmit, Violation};
use tb_encoder_proto::wire::{Configure, Fault, FromWorker, MAX_MESSAGE, ToWorker, WorkerStats};
use tb_sandbox::shm::Mapping;
use tb_sandbox::{Confinement, Layer};

/// The protocol crate: parameters, picture types, limits and policies used in this API.
pub use tb_encoder_proto as proto;
pub use tb_encoder_proto::session::SubmitError;
pub use tb_encoder_proto::wire::{PicType, Sei};

/// A sandbox that may be less than whole: **tests and development only**.
#[derive(Debug, Clone)]
pub struct BestEffort {
    /// The policy: any layer may be best effort or off.
    pub policy: tb_sandbox::Policy,
    /// What the system-call filter does to a call outside its list.
    pub seccomp: SeccompMode,
}

/// How the workers are confined.
#[derive(Debug, Clone)]
pub enum Sandbox {
    /// Production: every layer required and a filter that kills. A system that does not offer
    /// the layers fails [`EncoderPool::new`].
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

    /// Where the workers' stderr goes (the default, a pipe, is logged line by line).
    pub fn set_stderr(&mut self, stderr: tb_sandbox::Stderr) {
        match self {
            Self::Strict(p) => p.set_stderr(stderr),
            Self::BestEffort(b) => b.policy.stderr = stderr,
        }
    }
}

/// Configuration shared by the encoders of a pool.
#[derive(Debug, Clone)]
pub struct EncoderConfig {
    /// The `tb-encworker` binary.
    pub worker: PathBuf,
    /// The sandbox: strict from [`EncoderConfig::new`].
    pub sandbox: Sandbox,
    /// Restarts.
    pub restart: RestartPolicy,
    /// Heartbeats and stalls.
    pub watchdog: WatchdogConfig,
    /// How much a worker may write to its stderr.
    pub flood: FloodLimits,
    /// Slots of the frame pool: pictures written and not yet taken by the encoder.
    pub slots: u16,
    /// Test modes of the worker.
    #[doc(hidden)]
    pub fault: Fault,
}

impl EncoderConfig {
    /// The configuration of production for a worker binary at `worker`: the strict sandbox.
    pub fn new(worker: impl Into<PathBuf>) -> Self {
        Self::with_sandbox(worker, Sandbox::Strict(tb_sandbox::StrictPolicy::new()))
    }

    /// **Tests and development only**: a best-effort sandbox (where the system lacks a layer,
    /// workers run without it, with a warning).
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
            flood: FloodLimits::default(),
            slots: 4,
            fault: Fault::None,
        }
    }
}

/// Why an encoder could not be made.
#[derive(Debug, thiserror::Error)]
pub enum EncoderError {
    /// The configuration cannot work.
    #[error("encoder configuration: {0}")]
    Config(String),
    /// The session's parameters break a rule.
    #[error("encoder session: {0}")]
    Params(#[from] ParamError),
    /// This system does not offer a layer the strict sandbox requires.
    #[error("encoder sandbox: {0}; the server does not run workers in a degraded sandbox")]
    Sandbox(String),
    /// A system call of this process failed.
    #[error("encoder: {what}: {errno}")]
    Sys {
        /// The call.
        what: &'static str,
        /// The error.
        errno: Errno,
    },
}

fn sys(what: &'static str) -> impl FnOnce(Errno) -> EncoderError {
    move |errno| EncoderError::Sys { what, errno }
}

/// Why a rate change was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RateError {
    /// The cap breaks a rule of the session (level, buffer model, ceiling).
    #[error("{0}")]
    Cap(#[from] ParamError),
    /// The session signals the HRD, whose buffer x264 cannot change: its rate is fixed.
    #[error("the session signals the HRD: its rate is fixed")]
    Fixed,
}

/// How many workers may be between their start and their `Opened` at once (as the decoder's
/// start gate: fifty started together would each wait for the others).
#[derive(Debug, Default)]
struct StartGate {
    starting: std::sync::atomic::AtomicUsize,
}

impl StartGate {
    const MAX: usize = 4;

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

/// The thread a pool's workers are started on, one after another. One thread for the pool's
/// life, not one a start: a sandboxed child is killed when the thread that made it ends
/// (its parent-death signal is the thread's), so the thread lives as long as the pool or
/// any encoder of it.
#[derive(Debug)]
struct Spawner {
    tx: std::sync::Mutex<std::sync::mpsc::Sender<Box<dyn FnOnce() + Send>>>,
}

impl Spawner {
    fn new() -> std::io::Result<Self> {
        let (tx, rx) = std::sync::mpsc::channel::<Box<dyn FnOnce() + Send>>();
        std::thread::Builder::new()
            .name("encoder-spawn".into())
            .spawn(move || {
                for job in rx {
                    job();
                }
            })?;
        Ok(Self {
            tx: std::sync::Mutex::new(tx),
        })
    }

    /// Has the thread do `job`. `false`: the thread is gone.
    fn run(&self, job: Box<dyn FnOnce() + Send>) -> bool {
        self.tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .send(job)
            .is_ok()
    }
}

/// Makes encoders that share a configuration.
#[derive(Debug, Clone)]
pub struct EncoderPool {
    cfg: Arc<EncoderConfig>,
    gate: Arc<StartGate>,
    spawner: Arc<Spawner>,
}

impl EncoderPool {
    /// A pool; checks that the worker binary exists and, with the strict sandbox, that this
    /// system offers every layer it requires.
    pub fn new(cfg: EncoderConfig) -> Result<Self, EncoderError> {
        if let Sandbox::Strict(p) = &cfg.sandbox {
            tb_sandbox::preflight(p).map_err(|e| EncoderError::Sandbox(e.to_string()))?;
        }
        if !cfg.worker.is_absolute() || !cfg.worker.is_file() {
            return Err(EncoderError::Config(format!(
                "worker {} is not an absolute path to a file",
                cfg.worker.display()
            )));
        }
        if cfg.slots == 0 {
            return Err(EncoderError::Config("no slots".into()));
        }
        Ok(Self {
            cfg: Arc::new(cfg),
            gate: Arc::default(),
            spawner: Arc::new(
                Spawner::new()
                    .map_err(|e| EncoderError::Sandbox(format!("the spawning thread: {e}")))?,
            ),
        })
    }

    /// An encoder for one program; its worker starts now (it is ready some milliseconds
    /// later: [`Event::Opened`], [`Encoder::is_ready`]).
    pub fn open(&self, name: &str, params: SessionParams) -> Result<Encoder, EncoderError> {
        self.open_starting(name, params, None)
    }

    /// An encoder whose stream follows another one (a switch, SPEC §12.1): its first picture
    /// may take at most `start_fill` bits of the buffer ([`Program::set_start_fill`]), so the
    /// encoder starts with its buffer that full. `None`: full, as [`EncoderPool::open`].
    pub fn open_starting(
        &self,
        name: &str,
        params: SessionParams,
        start_fill: Option<u64>,
    ) -> Result<Encoder, EncoderError> {
        let mut program = Program::new(params, self.cfg.slots)?;
        if let Some(f) = start_fill {
            program.set_start_fill(f);
        }
        Encoder::new(
            Arc::clone(&self.cfg),
            (Arc::clone(&self.gate), Arc::clone(&self.spawner)),
            name,
            program,
        )
    }
}

/// A rate change's ticket: access units whose [`AccessUnit::ticket`] is this or newer were
/// coded under that cap or a newer one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RateTicket(pub u32);

/// One coded picture.
#[derive(Debug, Clone, PartialEq)]
pub struct AccessUnit {
    /// Annex B bytes: access unit delimiter, SPS and PPS at an IDR picture, SEI, slices.
    pub data: Vec<u8>,
    /// Presentation time, 90 kHz, as submitted.
    pub pts: i64,
    /// Decoding time, 90 kHz: the PTS of the picture submitted R pictures earlier (R =
    /// [`Latency::reorder`]), so on the caller's grid, R pictures before the PTS of that
    /// position (R frame periods, unless in film mode), and never after this picture's PTS.
    pub dts: i64,
    /// An IDR picture (a random access point).
    pub idr: bool,
    /// Its type.
    pub pic_type: PicType,
    /// How it is shown (`pic_struct`), as submitted.
    pub pic_struct: PicStruct,
    /// The picture's quantizer (x264's frame QP).
    pub qp: f32,
    /// The newest rate ticket at its submission: coded under that cap or a newer one (SPEC
    /// §8.6: a decrease has taken effect once an access unit with its ticket is out).
    pub ticket: RateTicket,
    /// The newest ticket the encoder had applied when it came out: coded under no newer cap.
    pub ticket_eager: RateTicket,
    /// The worker generation that coded it.
    pub generation: u64,
}

/// The encoder's delay, reported when a worker opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Latency {
    /// Pictures the encoder holds back at most: the access unit of a picture comes out after
    /// at most this many later pictures were submitted.
    pub frames: u16,
    /// Reordering depth R (0, 1 or 2).
    pub reorder: u8,
}

/// What happened to the encoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A worker started, with this confinement.
    Started {
        /// Number of the worker (from 1).
        generation: u64,
        /// What took effect.
        confinement: Confinement,
    },
    /// The worker's encoder is open: pictures are taken from now on.
    Opened {
        /// Its number.
        generation: u64,
        /// Its delay.
        latency: Latency,
    },
    /// A worker ended.
    Exited {
        /// Its number.
        generation: u64,
        /// How ([`ExitClass::Code`] with [`proto::EXIT_ENCODER`]: x264 failed).
        class: ExitClass,
    },
    /// Pictures that were sent to a worker that ended before coding them.
    Lost {
        /// How many.
        frames: u64,
    },
    /// The next worker starts after this delay.
    Restarting {
        /// The delay.
        after: Duration,
    },
    /// Too many failures: no worker for this long.
    CircuitOpen {
        /// How long.
        for_: Duration,
    },
    /// The worker has been healthy long enough: backoff reset.
    Healthy,
    /// The worker said something that does not validate (it is being killed).
    Violation {
        /// What.
        what: String,
    },
    /// [`Encoder::drain`] is done: every picture has come out.
    Drained,
    /// No more workers will be started.
    Fatal {
        /// Why.
        reason: String,
    },
}

/// Counters of an encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stats {
    /// Pictures sent to a worker.
    pub frames: u64,
    /// Refused: no free slot or the socket full.
    pub refused_full: u64,
    /// Refused: no worker.
    pub refused_unavailable: u64,
    /// Access units delivered.
    pub aus: u64,
    /// Their bytes.
    pub bytes: u64,
    /// Pictures lost with a worker.
    pub lost: u64,
    /// Protocol violations by workers.
    pub violations: u64,
    /// Rate changes made.
    pub rate_changes: u64,
    /// Worker log lines not logged (rate limit).
    pub log_lines_suppressed: u64,
    /// Events dropped because the caller did not take them.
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
const KEY_SPAWNED: u64 = 5;

/// Messages read per call at most.
const BATCH: usize = 256;
/// Events kept for the caller at most (the oldest go first, counted).
const MAX_EVENTS: usize = 256;
/// Control messages queued while the socket is full, at most; beyond, the worker is stalled.
const MAX_PENDING: usize = 4096;
/// Tasks of a worker besides x264's threads (the namespace's init, its own thread, slack).
const WORKER_TASKS: u64 = 8;

/// One running worker.
struct Running {
    generation: u64,
    child: tb_sandbox::Child,
    sock: OwnedFd,
    pool: Mapping,
    slot_bytes: usize,
    ring: Mapping,
    wd: Watchdog,
    hello: bool,
    ready: bool,
    opened: bool,
    killed: Option<KillReason>,
    shutdown: bool,
    pending: VecDeque<(Vec<u8>, Option<OwnedFd>)>,
    sock_closed: bool,
    stderr_buf: Vec<u8>,
    stderr_budget: StderrBudget,
    log: LogLimiter,
}

/// A worker that is being started: the sandbox is made on a thread of its own (namespaces,
/// mounts, the exec: 13 to 28 ms measured on the plant's host), because the caller's thread
/// may be one that keeps a stream's time, and a worker is started for one program while the
/// others are on air. What was made before the spawn waits here for the child.
struct Starting {
    rx: std::sync::mpsc::Receiver<Result<tb_sandbox::Child, tb_sandbox::SpawnError>>,
    sock: OwnedFd,
    pool: Mapping,
    pool_fd: OwnedFd,
    slot_bytes: u64,
    slots: u16,
    ring: Mapping,
    ring_fd: OwnedFd,
    ring_len: u64,
}

/// An encoder: one program's supervised sandboxed worker and the state to feed it.
pub struct Encoder {
    cfg: Arc<EncoderConfig>,
    gate: Arc<StartGate>,
    spawner: Arc<Spawner>,
    in_gate: bool,
    name: String,
    epoch: Instant,
    sup: Supervisor,
    run: Option<Running>,
    /// The worker being started, until its child is there.
    starting: Option<Starting>,
    program: Program,
    latency: Option<Latency>,
    out: VecDeque<AccessUnit>,
    events: VecDeque<Event>,
    events_pushed: u64,
    epoll: OwnedFd,
    timer: OwnedFd,
    /// Written by the spawning thread when the child is there (wakes [`Encoder::wait`]).
    spawned: OwnedFd,
    stats: Stats,
    stopped: bool,
    draining: bool,
    buf: Vec<u8>,
    msg: Vec<u8>,
}

impl std::fmt::Debug for Encoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Encoder")
            .field("name", &self.name)
            .field("phase", &self.sup.phase())
            .finish_non_exhaustive()
    }
}

impl AsFd for Encoder {
    /// Readable when a call has something to do (an `epoll` descriptor).
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.epoll.as_fd()
    }
}

/// A free slot of the frame pool, the caller's to write until it submits or drops it.
#[derive(Debug)]
pub struct FrameSlot<'a> {
    enc: &'a mut Encoder,
    slot: u16,
    generation: u64,
    done: bool,
}

impl FrameSlot<'_> {
    /// The slot's planes: Y (`width × height`), U and V (`width/2 × height/2` each), rows
    /// unpadded. The worker can only read this memory (its memfd is sealed against writes
    /// beyond the parent's own mapping), and does not while the caller holds the slot.
    pub fn planes_mut(&mut self) -> Option<[&mut [u8]; 3]> {
        let p = self.enc.program.params();
        let (w, h) = (p.width as usize, p.height as usize);
        let (ly, lc) = (w * h, (w / 2) * (h / 2));
        let run = self
            .enc
            .run
            .as_mut()
            .filter(|r| r.generation == self.generation)?;
        let off = usize::from(self.slot) * run.slot_bytes;
        let all = run.pool.slice_mut(off, ly + 2 * lc)?;
        let (y, rest) = all.split_at_mut(ly);
        let (u, v) = rest.split_at_mut(lc);
        Some([y, u, v])
    }

    /// Where `shown` at `pts` goes in this slot's worker ([`fit`]): unchanged unless its
    /// first field is not the one after the last field this worker was given or, for a new
    /// worker, the last one coded (H.264 §D.2.3). The slot holds the worker's state from
    /// [`Encoder::slot`] to the submit (nothing restarts a worker in between: no call can
    /// service the encoder while the slot borrows it), so what this says is what
    /// [`FrameSlot::submit_shown`] requires: a picture fitted here is never refused for its
    /// field order, whatever was lost before it (a picture given up, a worker that was killed
    /// with pictures in flight).
    pub fn fit(&self, pts: i64, shown: PicStruct) -> (i64, PicStruct) {
        let p = self.enc.program.params();
        fit(
            pts,
            shown,
            self.enc.program.next_bottom_first(),
            p.rate.rational(),
        )
    }

    /// Sends the picture: `pts` in 90 kHz ticks on the caller's grid (strictly increasing),
    /// shown for one frame period, an IDR picture if `force_idr`, with these SEI messages.
    /// Never blocks. On an error the slot is free again.
    pub fn submit(self, pts: i64, force_idr: bool, sei: Vec<Sei>) -> Result<(), SubmitError> {
        let ps = PicStruct::ordinary(self.enc.program.params().scan);
        self.submit_shown(pts, ps, force_idr, sei)
    }

    /// Sends the picture as [`FrameSlot::submit`] does, shown as `pic_struct` (film mode,
    /// [`SessionParams::film`]: two or three fields, one to three frame periods). In film mode
    /// the PTS is that of its first field, and it is not before the picture before has been
    /// shown for its whole time; an interlaced picture starts with the field after the last
    /// one of the picture before ([`Encoder::next_bottom_first`]).
    pub fn submit_shown(
        mut self,
        pts: i64,
        pic_struct: PicStruct,
        force_idr: bool,
        sei: Vec<Sei>,
    ) -> Result<(), SubmitError> {
        self.done = true;
        let (slot, generation) = (self.slot, self.generation);
        self.enc
            .send_frame(slot, generation, pts, pic_struct, force_idr, sei)
    }
}

impl Drop for FrameSlot<'_> {
    fn drop(&mut self) {
        if !self.done
            && self
                .enc
                .program
                .generation()
                .is_some_and(|g| g.number() == self.generation)
        {
            self.enc.program.release(self.slot);
        }
    }
}

/// The picture to send in place of `shown` at `pts` when the worker wants the first field to
/// be the bottom one (`bottom_first`, `None`: either; [`FrameSlot::fit`]) and `shown` starts
/// with the other: a picture of three fields loses its first and starts a field later, one of
/// two fields gains a field before and starts a field earlier. Its last field, its end and so
/// the order of the fields after it stay. (This happens only after a picture was not coded:
/// given up, or lost with a worker; the earlier start goes into its display time.) `fps` is
/// the session's frame rate; a field is half its period, rounded to 90 kHz.
pub fn fit(
    pts: i64,
    shown: PicStruct,
    bottom_first: Option<bool>,
    (fps_n, fps_d): (u32, u32),
) -> (i64, PicStruct) {
    let Some(bottom) = bottom_first else {
        return (pts, shown);
    };
    if !shown.interlaced() || shown.bottom_first() == bottom || fps_n == 0 {
        return (pts, shown);
    }
    let field = (45_000 * i64::from(fps_d) + i64::from(fps_n) / 2) / i64::from(fps_n);
    let longer = shown.units() == 2;
    let units = if longer { 3 } else { 2 };
    match PicStruct::of_units(true, units, !bottom) {
        Some(p) if longer => (pts - field, p),
        Some(p) => (pts + field, p),
        None => (pts, shown),
    }
}

/// A picture in the caller's memory, for [`Encoder::submit`] (one copy into a slot).
#[derive(Debug, Clone, Copy)]
pub struct Picture<'a> {
    /// Y, U, V planes.
    pub planes: [&'a [u8]; 3],
    /// Bytes per row of each plane (at least its width).
    pub strides: [usize; 3],
}

impl Encoder {
    fn new(
        cfg: Arc<EncoderConfig>,
        (gate, spawner): (Arc<StartGate>, Arc<Spawner>),
        name: &str,
        program: Program,
    ) -> Result<Self, EncoderError> {
        let ep = epoll::create(epoll::CreateFlags::CLOEXEC).map_err(sys("epoll_create"))?;
        let timer = rustix::time::timerfd_create(
            rustix::time::TimerfdClockId::Monotonic,
            rustix::time::TimerfdFlags::CLOEXEC | rustix::time::TimerfdFlags::NONBLOCK,
        )
        .map_err(sys("timerfd_create"))?;
        epoll::add(
            &ep,
            &timer,
            epoll::EventData::new_u64(KEY_TIMER),
            epoll::EventFlags::IN,
        )
        .map_err(sys("epoll_ctl"))?;
        let spawned = rustix::event::eventfd(
            0,
            rustix::event::EventfdFlags::CLOEXEC | rustix::event::EventfdFlags::NONBLOCK,
        )
        .map_err(sys("eventfd"))?;
        epoll::add(
            &ep,
            &spawned,
            epoll::EventData::new_u64(KEY_SPAWNED),
            epoll::EventFlags::IN,
        )
        .map_err(sys("epoll_ctl"))?;
        let seed = u64::from(std::process::id()) ^ ((name.len() as u64) << 32) ^ 0x9e37_79b9;
        let mut e = Self {
            sup: Supervisor::new(cfg.restart.clone(), seed),
            cfg,
            gate,
            spawner,
            in_gate: false,
            name: name.to_owned(),
            epoch: Instant::now(),
            run: None,
            starting: None,
            program,
            latency: None,
            out: VecDeque::new(),
            events: VecDeque::new(),
            events_pushed: 0,
            epoll: ep,
            timer,
            spawned,
            stats: Stats::default(),
            stopped: false,
            draining: false,
            buf: vec![0; MAX_MESSAGE],
            msg: Vec::with_capacity(MAX_MESSAGE),
        };
        e.service();
        if let Some(Event::Fatal { reason }) = e.events.back() {
            return Err(EncoderError::Config(reason.clone()));
        }
        Ok(e)
    }

    fn now(&self) -> Millis {
        self.epoch.elapsed().as_millis() as Millis
    }

    fn push(&mut self, e: Event) {
        if self.events.len() >= MAX_EVENTS {
            self.events.pop_front();
            self.stats.events_lost += 1;
        }
        self.events.push_back(e);
        self.events_pushed += 1;
    }

    /// The session.
    pub fn params(&self) -> &SessionParams {
        self.program.params()
    }

    /// The current worker's delay, once it has opened.
    pub fn latency(&self) -> Option<Latency> {
        self.latency
    }

    /// The presentation time of the last IDR picture submitted.
    pub fn last_idr_pts(&self) -> Option<i64> {
        self.program.last_idr_pts()
    }

    /// Interlaced: whether the next picture must start with the bottom field, the one after
    /// the last field of the last picture sent to this worker (H.264 §D.2.3). `None`: either
    /// may start (progressive, or no picture yet).
    pub fn next_bottom_first(&self) -> Option<bool> {
        self.program.next_bottom_first()
    }

    /// A free slot to write a picture into. Never blocks: [`SubmitError::Full`] when every
    /// slot is busy, [`SubmitError::Unavailable`] when no worker is open.
    pub fn slot(&mut self) -> Result<FrameSlot<'_>, SubmitError> {
        self.service();
        let r = self.program.acquire();
        match r {
            Ok(slot) => {
                let generation = self.program.generation().map_or(0, |g| g.number());
                Ok(FrameSlot {
                    enc: self,
                    slot,
                    generation,
                    done: false,
                })
            }
            Err(e) => {
                self.count_refusal(e);
                Err(e)
            }
        }
    }

    fn count_refusal(&mut self, e: ProtoSubmit) {
        match e {
            ProtoSubmit::Full => self.stats.refused_full += 1,
            ProtoSubmit::Unavailable | ProtoSubmit::Stale => self.stats.refused_unavailable += 1,
            _ => {}
        }
    }

    /// Copies a picture from the caller's memory into a free slot and sends it (see
    /// [`FrameSlot::submit`]). Never blocks.
    pub fn submit(
        &mut self,
        pic: &Picture<'_>,
        pts: i64,
        force_idr: bool,
        sei: Vec<Sei>,
    ) -> Result<(), SubmitError> {
        let p = self.program.params();
        let (w, h) = (p.width as usize, p.height as usize);
        let rows = [(w, h), (w / 2, h / 2), (w / 2, h / 2)];
        for ((&(rw, rh), stride), plane) in rows.iter().zip(pic.strides).zip(pic.planes) {
            if stride < rw || plane.len() < stride * (rh - 1) + rw {
                return Err(SubmitError::Picture);
            }
        }
        let mut slot = self.slot()?;
        {
            let Some(planes) = slot.planes_mut() else {
                return Err(SubmitError::Unavailable);
            };
            for (i, dst) in planes.into_iter().enumerate() {
                let (rw, rh) = rows[i];
                for r in 0..rh {
                    let s = r * pic.strides[i];
                    dst[r * rw..(r + 1) * rw].copy_from_slice(&pic.planes[i][s..s + rw]);
                }
            }
        }
        slot.submit(pts, force_idr, sei)
    }

    /// Sends the picture in `slot` (the body of [`FrameSlot::submit`]).
    fn send_frame(
        &mut self,
        slot: u16,
        generation: u64,
        pts: i64,
        pic_struct: PicStruct,
        force_idr: bool,
        sei: Vec<Sei>,
    ) -> Result<(), SubmitError> {
        if self.program.generation().map(|g| g.number()) != Some(generation) {
            return Err(SubmitError::Unavailable);
        }
        let snap = self.program.snapshot();
        let f = match self.program.submit(slot, pts, pic_struct, force_idr, sei) {
            Ok(f) => f,
            Err(e) => {
                self.program.release(slot);
                self.count_refusal(e);
                return Err(e);
            }
        };
        let Some(run) = self.run.as_mut() else {
            self.program.unsubmit(&f, snap);
            self.program.release(slot);
            return Err(SubmitError::Unavailable);
        };
        let ok = ToWorker::Frame(f.clone()).encode(&mut self.msg).is_ok()
            && run.pending.is_empty()
            && tb_sandbox::ipc::send(run.sock.as_fd(), &self.msg, None, true).is_ok();
        if !ok {
            self.program.unsubmit(&f, snap);
            self.program.release(slot);
            self.stats.refused_full += 1;
            return Err(SubmitError::Full);
        }
        self.stats.frames += 1;
        let now = self.now();
        if let Some(run) = self.run.as_mut() {
            run.wd.set_pending(true, now);
        }
        Ok(())
    }

    /// A new cap from the next picture submitted on. Returns its ticket; the access units of
    /// pictures submitted from now on carry it (or a newer one). Never blocks.
    pub fn set_rate(&mut self, cap: RateCap) -> Result<RateTicket, RateError> {
        if self.program.params().hrd {
            return Err(RateError::Fixed);
        }
        let ticket = self.program.set_rate(cap)?;
        self.stats.rate_changes += 1;
        if self.run.is_some() {
            self.ctrl(&ToWorker::SetRate { ticket, cap }, None);
        }
        Ok(RateTicket(ticket))
    }

    /// The next access unit, if one is ready. Never blocks.
    pub fn poll(&mut self) -> Option<AccessUnit> {
        self.service();
        self.out.pop_front()
    }

    /// Waits until something happens (an access unit, an event, a timer of the supervisor)
    /// or `deadline`, whichever comes first. For callers that may sleep.
    pub fn wait(&mut self, deadline: Instant) {
        let events = self.events_pushed;
        loop {
            self.service();
            if !self.out.is_empty() || self.events_pushed != events {
                return;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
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

    /// Events since the last call.
    pub fn events(&mut self) -> impl Iterator<Item = Event> + '_ {
        self.events.drain(..)
    }

    /// The counters.
    pub fn stats(&self) -> Stats {
        Stats {
            supervisor: self.sup.counters(),
            ..self.stats
        }
    }

    /// The confinement of the current worker (as reported so far).
    pub fn confinement(&self) -> Option<&Confinement> {
        self.run.as_ref().map(|r| r.child.confinement())
    }

    /// The process id of the current worker.
    pub fn worker_pid(&self) -> Option<i32> {
        self.run.as_ref().map(|r| r.child.pid())
    }

    /// Whether a worker is open and takes pictures.
    pub fn is_ready(&self) -> bool {
        self.program.accepting()
    }

    /// Waits until a worker takes pictures, at most `timeout`.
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
            self.wait(end.min(Instant::now() + Duration::from_millis(5)));
        }
    }

    /// No more pictures: the worker codes every picture it holds back, then
    /// [`Event::Drained`]. The session takes no picture afterwards.
    pub fn drain(&mut self) -> Result<(), SubmitError> {
        if !self.program.accepting() {
            return Err(SubmitError::Unavailable);
        }
        self.ctrl(&ToWorker::End, None);
        self.program.end_sent();
        self.draining = true;
        let now = self.now();
        if let Some(run) = self.run.as_mut() {
            run.wd.end_sent(now);
        }
        Ok(())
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
        let end = Instant::now() + timeout;
        while Instant::now() < end {
            if let Ok(Some(_)) = run.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let _ = run.child.kill();
        let _ = run.child.wait();
    }

    // -----------------------------------------------------------------------------------------

    fn ctrl(&mut self, m: &ToWorker, fd: Option<OwnedFd>) {
        let Some(run) = self.run.as_mut() else { return };
        if m.encode(&mut self.msg).is_err() {
            tracing::error!(encoder = %self.name, "control message does not encode");
            return;
        }
        run.pending.push_back((self.msg.clone(), fd));
        flush(run);
        if run.pending.len() > MAX_PENDING {
            kill(run, KillReason::Stall);
        }
    }

    /// Everything that is due now.
    fn service(&mut self) {
        let now = self.now();
        self.take_spawned(now);
        self.read_messages(now);
        if let Err(v) = self.drain_stderr(now) {
            self.violation(v.into());
        }
        if let Some(run) = self.run.as_mut() {
            flush(run);
            if run.opened {
                let held = self.program.generation().map_or(0, |g| g.slots_held());
                run.wd.set_pending(held > 0, now);
            }
            match run.wd.check(now) {
                Verdict::Ok => {}
                Verdict::Ping(seq) => self.ctrl(&ToWorker::Ping { seq }, None),
                Verdict::Kill(r) => {
                    if let Some(run) = self.run.as_mut()
                        && run.killed.is_none()
                    {
                        tracing::warn!(encoder = %self.name, reason = ?r, "killing the worker");
                        kill(run, r);
                    }
                }
            }
        }
        self.check_exit(now);
        match self.sup.poll(now) {
            Some(Action::Spawn) if !self.stopped && !self.draining && self.starting.is_none() => {
                if self.in_gate || self.gate.try_enter() {
                    self.in_gate = true;
                    self.start(now);
                    if self.run.is_none() && self.starting.is_none() {
                        self.leave_gate();
                    }
                }
            }
            Some(Action::Healthy) => self.push(Event::Healthy),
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
        let zero = rustix::time::Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let spec = rustix::time::Itimerspec {
            it_interval: zero,
            it_value: match delay {
                Some(ms) => rustix::time::Timespec {
                    tv_sec: (ms / 1000) as i64,
                    tv_nsec: ((ms % 1000) * 1_000_000) as i64,
                },
                None => zero,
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

    /// Begins a worker's start: what the parent makes itself, then the sandbox and the exec
    /// on a thread of their own ([`Starting`]); [`Encoder::take_spawned`] goes on from there.
    fn start(&mut self, now: Millis) {
        self.sup.started(now);
        match self.begin_start() {
            Ok(st) => self.starting = Some(st),
            Err(e) => self.start_failed(now, &e),
        }
    }

    fn start_failed(&mut self, now: Millis, e: &StartError) {
        tracing::error!(encoder = %self.name, error = %e, "worker could not be started");
        if matches!(e, StartError::Fatal(_)) {
            self.sup.stop();
            self.stopped = true;
            self.push(Event::Fatal {
                reason: e.to_string(),
            });
        }
        let o = self.sup.exited(now, ExitClass::SetupFailed);
        self.outcome(now, o);
    }

    /// The child of the start in progress, if the spawning thread has it: the worker runs
    /// from here (its first messages are sent), or the start failed.
    fn take_spawned(&mut self, now: Millis) {
        let Some(st) = self.starting.take() else {
            return;
        };
        let mut b = [0u8; 8];
        let _ = rustix::io::read(&self.spawned, &mut b);
        let child = match st.rx.try_recv() {
            Ok(c) => c,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                self.starting = Some(st);
                return;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                let e = StartError::Spawn("the spawning thread ended".to_owned());
                self.start_failed(now, &e);
                self.leave_gate();
                return;
            }
        };
        let run = child
            .map_err(spawn_error)
            .and_then(|child| self.finish_start(st, child, now));
        match run {
            Ok(run) => self.run = Some(run),
            Err(e) => {
                self.start_failed(now, &e);
                if self.run.is_none() {
                    self.leave_gate();
                }
            }
        }
    }

    fn policy(&self) -> tb_sandbox::Policy {
        let mut policy = self.cfg.sandbox.policy().clone();
        // x264's frame threads, its lookahead threads and its thread pool's, and the slack
        let threads = u64::from(self.program.params().threads);
        let need = WORKER_TASKS + 3 * threads + 2;
        policy.rlimits.tasks = policy.rlimits.tasks.map(|t| t.max(need));
        policy
    }

    fn begin_start(&mut self) -> Result<Starting, StartError> {
        let cfg = Arc::clone(&self.cfg);
        let (ours, theirs) = tb_sandbox::ipc::pair().map_err(StartError::Sys)?;
        // the frame pool: written here only (sealed against writes beyond this mapping)
        let slot_bytes = self.program.params().picture_bytes().next_multiple_of(4096);
        let slots = self.program.slot_count();
        let pool_len = slot_bytes * u64::from(slots);
        let pool_fd =
            tb_sandbox::shm::create(c"tb-frame-pool", pool_len).map_err(StartError::Sys)?;
        let pool_usize = usize::try_from(pool_len).map_err(|_| StartError::Sys(Errno::INVAL))?;
        let pool = Mapping::map(&pool_fd, pool_usize, true).map_err(StartError::Sys)?;
        tb_sandbox::shm::seal(pool_fd.as_fd(), true).map_err(StartError::Sys)?;
        // the output ring: written by the worker, read here by copying
        let ring_len = self.program.ring_bytes();
        let ring_fd =
            tb_sandbox::shm::create(c"tb-output-ring", ring_len).map_err(StartError::Sys)?;
        let ring_usize = usize::try_from(ring_len).map_err(|_| StartError::Sys(Errno::INVAL))?;
        let ring = Mapping::map(&ring_fd, ring_usize, false).map_err(StartError::Sys)?;
        tb_sandbox::shm::seal(ring_fd.as_fd(), false).map_err(StartError::Sys)?;

        let policy = self.policy();
        let mut cmd = tb_sandbox::Command::new(&cfg.worker);
        cmd.arg(&self.name);
        let (tx, rx) = std::sync::mpsc::channel();
        let wake = rustix::io::dup(&self.spawned).map_err(StartError::Sys)?;
        let asked = self.spawner.run(Box::new(move || {
            // (a start nobody waits for any more: the child ends with its handle)
            let _ = tx.send(tb_sandbox::spawn(&cmd, theirs, &policy));
            let _ = rustix::io::write(&wake, &1u64.to_ne_bytes());
        }));
        if !asked {
            return Err(StartError::Spawn("the spawning thread is gone".to_owned()));
        }
        Ok(Starting {
            rx,
            sock: ours,
            pool,
            pool_fd,
            slot_bytes,
            slots,
            ring,
            ring_fd,
            ring_len,
        })
    }

    fn finish_start(
        &mut self,
        st: Starting,
        child: tb_sandbox::Child,
        now: Millis,
    ) -> Result<Running, StartError> {
        let cfg = Arc::clone(&self.cfg);
        let Starting {
            sock: ours,
            pool,
            pool_fd,
            slot_bytes,
            slots,
            ring,
            ring_fd,
            ring_len,
            ..
        } = st;
        tb_sandbox::ipc::set_nonblocking(&ours).map_err(StartError::Sys)?;
        self.program
            .begin_generation()
            .map_err(|e| StartError::Fatal(e.to_string()))?;
        let generation = self.program.generation().map_or(0, |g| g.number());
        let mut run = Running {
            generation,
            child,
            sock: ours,
            pool,
            slot_bytes: slot_bytes as usize,
            ring,
            wd: Watchdog::new(cfg.watchdog.clone(), now),
            hello: false,
            ready: false,
            opened: false,
            killed: None,
            shutdown: false,
            pending: VecDeque::new(),
            sock_closed: false,
            stderr_buf: Vec::new(),
            stderr_budget: StderrBudget::new(&cfg.flood, now),
            log: LogLimiter::new(&cfg.flood, now),
        };
        let mut params = self.program.params().clone();
        params.cap = self.program.cap();
        let msgs = [
            (
                ToWorker::Configure(Configure {
                    seccomp: cfg.sandbox.seccomp(),
                    slots,
                    slot_bytes,
                    fault: cfg.fault,
                }),
                Some(pool_fd),
            ),
            (ToWorker::OutputRing { bytes: ring_len }, Some(ring_fd)),
            (
                ToWorker::Open {
                    params,
                    vbv_init_permille: self.program.vbv_init_permille(None),
                    ticket: self.program.ticket(),
                },
                None,
            ),
        ];
        for (m, fd) in msgs {
            m.encode(&mut self.msg)
                .map_err(|_| StartError::Sys(Errno::INVAL))?;
            run.pending.push_back((self.msg.clone(), fd));
        }
        flush(&mut run);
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
            if run.sock_closed || run.killed.is_some() {
                return;
            }
            let m = match tb_sandbox::ipc::recv(run.sock.as_fd(), &mut self.buf, true) {
                Ok(Some(m)) => m,
                Ok(None) | Err(Errno::CONNRESET) => {
                    run.sock_closed = true;
                    return;
                }
                Err(_) => return,
            };
            let res = if m.truncated || m.extra_fds || m.fd.is_some() {
                Err(Violation::Unexpected("oversized message or a descriptor"))
            } else {
                FromWorker::decode(self.buf.get(..m.len).unwrap_or_default())
                    .map_err(Violation::from)
                    .and_then(|msg| self.handle(msg, now))
            };
            if let Err(v) = res {
                self.violation(v);
                return;
            }
        }
    }

    fn violation(&mut self, v: Violation) {
        tracing::error!(encoder = %self.name, violation = %v, "worker protocol violation");
        self.stats.violations += 1;
        self.push(Event::Violation {
            what: v.to_string(),
        });
        if let Some(run) = self.run.as_mut() {
            kill(run, KillReason::Violation);
        }
    }

    fn handle(&mut self, msg: FromWorker, now: Millis) -> Result<(), Violation> {
        let Some(run) = self.run.as_mut() else {
            return Ok(());
        };
        match msg {
            FromWorker::Hello { pid, build } => {
                if run.hello {
                    return Err(Violation::Unexpected("second Hello"));
                }
                run.hello = true;
                tracing::debug!(encoder = %self.name, pid, x264_build = build, "worker hello");
            }
            FromWorker::Ready => {
                if !run.hello || run.ready {
                    return Err(Violation::Unexpected("Ready"));
                }
                run.ready = true;
                run.child.finish_reports(Duration::from_millis(500));
                let confinement = run.child.confinement().clone();
                let generation = run.generation;
                let missing = confinement.missing(self.cfg.sandbox.policy().required());
                if !missing.is_empty() {
                    let reason = format!("required confinement missing: {missing:?}");
                    tracing::error!(encoder = %self.name, %reason, "refusing the worker");
                    if let Some(run) = self.run.as_mut() {
                        kill(run, KillReason::Violation);
                    }
                    self.sup.stop();
                    self.stopped = true;
                    self.push(Event::Fatal { reason });
                    return Ok(());
                }
                if Layer::ALL.iter().any(|l| !confinement.satisfied(*l)) {
                    tracing::warn!(encoder = %self.name, generation, confinement = %confinement, "worker ready with REDUCED confinement");
                } else {
                    tracing::info!(encoder = %self.name, generation, confinement = %confinement, "worker ready");
                }
                self.push(Event::Started {
                    generation,
                    confinement,
                });
            }
            FromWorker::Opened {
                latency_frames,
                reorder,
                profile_idc,
                level_idc,
            } => {
                if !run.ready || run.opened {
                    return Err(Violation::Unexpected("Opened"));
                }
                let info =
                    self.program
                        .on_opened(latency_frames, reorder, profile_idc, level_idc)?;
                let Some(run) = self.run.as_mut() else {
                    return Ok(());
                };
                run.opened = true;
                run.wd.ready(now);
                let generation = run.generation;
                self.sup.ready(now);
                self.leave_gate();
                let latency = Latency {
                    frames: info.latency_frames,
                    reorder: info.reorder,
                };
                self.latency = Some(latency);
                self.push(Event::Opened {
                    generation,
                    latency,
                });
            }
            FromWorker::Taken { slot } => {
                if !run.opened {
                    return Err(Violation::Unexpected("Taken"));
                }
                self.program.on_taken(slot)?;
            }
            FromWorker::Au(a) => {
                let (valid, adv) = self.program.on_au(&a)?;
                let Some(run) = self.run.as_mut() else {
                    return Ok(());
                };
                let data = run
                    .ring
                    .copy_to_vec(valid.offset, valid.len as usize)
                    .ok_or(Violation::Unexpected("access unit outside the mapping"))?;
                tb_encoder_proto::annexb::check(&data, valid.meta.idr)
                    .map_err(Violation::Syntax)?;
                run.wd.progress(Progress::from(adv), now);
                self.program.count_bits(&valid.meta, data.len());
                self.ctrl(&ToWorker::Consumed { upto: valid.upto }, None);
                self.stats.aus += 1;
                self.stats.bytes += data.len() as u64;
                let m = valid.meta;
                self.out.push_back(AccessUnit {
                    data,
                    pts: m.pts,
                    dts: m.dts,
                    idr: m.idr,
                    pic_type: m.pic_type,
                    pic_struct: m.pic_struct,
                    qp: m.qp,
                    ticket: RateTicket(m.ticket),
                    ticket_eager: RateTicket(m.ticket_eager),
                    generation: m.generation,
                });
            }
            FromWorker::Pong { seq, stats } => {
                run.wd.pong(seq)?;
                self.stats.worker = stats;
            }
            FromWorker::Ended => {
                self.program.on_ended()?;
                run.wd.ended(now)?;
                self.push(Event::Drained);
            }
        }
        Ok(())
    }

    fn drain_stderr(&mut self, now: Millis) -> Result<(), tb_decoder_proto::pool::Violation> {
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
        let name = &self.name;
        let generation = run.generation;
        let mut line = |text: &[u8], log: &mut LogLimiter| match log.line(now) {
            Some(suppressed) => {
                tracing::warn!(encoder = %name, generation, suppressed, "worker stderr: {}", sanitize(text));
            }
            None => suppressed_now += 1,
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
        let exit = match run.child.try_wait() {
            Ok(Some(e)) => e,
            Ok(None) => return,
            Err(e) => {
                tracing::error!(encoder = %self.name, error = %e, "waitid");
                return;
            }
        };
        let raw = match exit.status {
            tb_sandbox::ExitStatus::Exited(c) => RawExit::Code(c),
            tb_sandbox::ExitStatus::Signaled(s) => RawExit::Signal(s),
        };
        let class = if let Some((stage, errno)) = exit.setup_failed {
            tracing::error!(encoder = %self.name, ?stage, errno, "sandbox set-up failed");
            ExitClass::SetupFailed
        } else {
            classify(raw, run.killed, run.shutdown)
        };
        let generation = run.generation;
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
        let _ = self.drain_stderr(now);
        self.run = None;
        self.leave_gate();
        self.latency = None;
        let lost = self.program.end_generation();
        match class {
            ExitClass::Clean => tracing::info!(encoder = %self.name, generation, "worker exited"),
            c => tracing::warn!(encoder = %self.name, generation, class = ?c, lost, "worker ended"),
        }
        self.push(Event::Exited { generation, class });
        if lost > 0 {
            self.stats.lost += lost;
            self.push(Event::Lost { frames: lost });
        }
        // a drained session is finished: no restart
        if self.draining {
            self.sup.stop();
            self.stopped = true;
            return;
        }
        let o = self.sup.exited(now, class);
        self.outcome(now, o);
    }

    fn outcome(&mut self, now: Millis, o: Outcome) {
        match o {
            Outcome::RestartAt(t) => self.push(Event::Restarting {
                after: Duration::from_millis(t.saturating_sub(now)),
            }),
            Outcome::CircuitOpen(t) => {
                tracing::error!(encoder = %self.name, "circuit open: no encoding for {} ms", t.saturating_sub(now));
                self.push(Event::CircuitOpen {
                    for_: Duration::from_millis(t.saturating_sub(now)),
                });
            }
            Outcome::Stopped => {}
        }
    }

    fn leave_gate(&mut self) {
        if std::mem::take(&mut self.in_gate) {
            self.gate.leave();
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // The worker is killed here; it is reaped (the Child's own drop waits for it:
        // tens of milliseconds, measured) on a thread of its own, for the same reason it
        // was started on one. (A start in progress ends with its channel.)
        if let Some(run) = self.run.take() {
            let _ = run.child.kill();
            if let Err(e) = std::thread::Builder::new()
                .name("encoder-reap".into())
                .spawn(move || drop(run))
            {
                tracing::warn!(encoder = %self.name, "no thread to reap the worker on: {e}");
            }
        }
        self.leave_gate();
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

fn spawn_error(e: tb_sandbox::SpawnError) -> StartError {
    match e {
        tb_sandbox::SpawnError::BadPolicy(_) | tb_sandbox::SpawnError::Unavailable { .. } => {
            StartError::Fatal(e.to_string())
        }
        e => StartError::Spawn(e.to_string()),
    }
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

fn kill(run: &mut Running, reason: KillReason) {
    if run.killed.is_some() {
        return;
    }
    run.killed = Some(reason);
    let _ = run.child.kill();
}

#[allow(dead_code)]
fn _assert_send() {
    fn is_send<T: Send>() {}
    is_send::<Encoder>();
    is_send::<AccessUnit>();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture that starts with the wrong field after a gap keeps its end and its last
    /// field: three fields lose the first, two gain one before.
    #[test]
    fn fit_keeps_the_end_and_the_order() {
        let fps = (30_000, 1001);
        let field = 1502;
        for (shown, bottom, want, at) in [
            (PicStruct::TopBottomTop, true, PicStruct::BottomTop, field),
            (
                PicStruct::BottomTopBottom,
                false,
                PicStruct::TopBottom,
                field,
            ),
            (
                PicStruct::TopBottom,
                true,
                PicStruct::BottomTopBottom,
                -field,
            ),
            (PicStruct::BottomTop, false, PicStruct::TopBottomTop, -field),
        ] {
            let (pts, p) = fit(9000, shown, Some(bottom), fps);
            assert_eq!((pts, p), (9000 + at, want), "{shown:?}");
            assert_eq!(p.bottom_first(), bottom);
            assert_eq!(p.ends_bottom(), shown.ends_bottom());
            // the same last field: the start moved by a field, the length the other way
            assert_eq!(at / field + i64::from(p.units()), i64::from(shown.units()));
        }
        // the right field already, no rule, or progressive: unchanged
        assert_eq!(
            fit(9000, PicStruct::TopBottom, Some(false), fps),
            (9000, PicStruct::TopBottom)
        );
        assert_eq!(
            fit(9000, PicStruct::TopBottomTop, None, fps),
            (9000, PicStruct::TopBottomTop)
        );
        assert_eq!(
            fit(9000, PicStruct::Triple, Some(true), fps),
            (9000, PicStruct::Triple)
        );
    }
}
