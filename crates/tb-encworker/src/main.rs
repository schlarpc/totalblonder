//! `tb-encworker`: the sandboxed H.264 encoder. The only program of the workspace that links
//! libx264.
//!
//! **License.** libx264 is GPL-2.0-or-later, and this program links it, so the program is
//! distributed under GPL-2.0-or-later (the crate's license metadata says so). Nothing else in
//! the workspace links x264: the server talks to this program over a socket and shared
//! memory, and stays MIT.
//!
//! Started by `tb-encoder-client` through `tb-sandbox`; it refuses to run outside a sandbox.
//! Its life:
//!
//! 1. [`tb_sandbox::child::enter`]: the namespace's init splits off; death signal, not
//!    dumpable, Landlock.
//! 2. `Hello` on the control channel (fd 3); `Configure` comes back with the frame pool's
//!    memfd (sealed by the parent: read-only here), `OutputRing` with the ring's (sealed
//!    against resizing: written here, read by the parent by copying).
//! 3. The seccomp filter goes on (the compute profile, kill on anything else); `Ready`.
//!    libx264 needs no file: it is opened after the filter, when `Open` comes, and its
//!    threads are threads (`clone` with `CLONE_THREAD`, which the filter allows).
//! 4. `Open`: x264 with the session's settings (see [`x264`] for each setting and its rule);
//!    `Opened` with the latency, the reordering depth, and the profile and level of the SPS.
//! 5. The loop: `Frame` names a slot; x264 copies the picture in its `encode` call, the slot
//!    goes back at once (`Taken`), and an access unit that comes out is written into the ring
//!    and announced (`Au`). A ring that is full waits for the parent's `Consumed` (the
//!    worker waits, never the parent). `SetRate` is `x264_encoder_reconfig` before the next
//!    picture; `End` codes every picture held back, then `Ended`; `Ping` is answered with
//!    counters.
//!
//! One process holds one session. A crash of the encoder then ends one program's video and
//! nothing else, and the supervisor can kill a stuck session without taking others with it.
//! Fifty processes are cheap here: there is no device context to share (the decoder groups
//! sessions because each NVIDIA context costs ~90 MiB of the card), and x264's memory is per
//! session either way.
//!
//! # A hardware encoder later
//!
//! The per-session code is behind [`backend::SessionEncoder`] and the protocol names a
//! [`tb_encoder_proto::params::Backend`]; adding NVENC or VA-API is another member of that
//! enum and another implementation of the trait, not a new worker or protocol. What it adds:
//!
//! - **Device access in the sandbox**, as `tb-avworker` has for NVDEC and VA-API: the device
//!   nodes (`/dev/nvidia*`, or the DRM render nodes) as `Policy::devices`, the drivers'
//!   libraries (`/run/opengl-driver`) and `/sys` read-only, `/proc` for CUDA, no address-space
//!   limit, and the GPU seccomp profile (`Profile::ComputeGpu`: `ioctl`, opening files under
//!   Landlock). The device is opened before the filter goes on, like `open_hw` in the decoder.
//! - **Rate changes at a GOP boundary**: NVENC forces an IDR picture on a change of its VBV
//!   (SPEC §8.1, §8.6), so its `set_rate` would hold the cap until the next IDR picture of
//!   the cadence and code that picture with it. The tickets already say when a cap took
//!   effect, so the statmux needs no change; the encoder's capabilities would report
//!   `RateChange::AtNextGop`.
//! - **Interlace**: NVENC on Ada has no interlaced coding (SPEC §8.1); a session for an
//!   interlaced format would stay on x264.
//! - **Shared workers**, perhaps: one CUDA context per process costs card memory, which is
//!   the reason the decoder can put several sessions in one process.
//! - Pictures could come from the card directly (the hub's device memory, as the decoder's
//!   pictures go the other way); the frame pool would then name device memory.
//!
//! Exit codes: 0 after `Shutdown` or when the parent closes the channel;
//! [`tb_encoder_proto::EXIT_ENCODER`] when x264 fails (open, reconfigure, encode, or an
//! access unit larger than the ring takes); `EXIT_PROTOCOL` when the parent's messages are
//! malformed; `EXIT_SETUP` when the sandbox or the set-up fails; `EXIT_OOM` when memory runs
//! out.

mod backend;
#[allow(unsafe_code, reason = "a read-only mapping of the frame pool")]
mod pool;
mod x264;

use std::collections::VecDeque;
use std::os::fd::{AsFd, OwnedFd};
use std::process::ExitCode;

use tb_decoder_proto::ring::InputRing;
use tb_decoder_proto::supervise::{EXIT_OOM, EXIT_PROTOCOL, EXIT_SETUP};
use tb_decoder_proto::wire::SeccompMode;
use tb_encoder_proto::EXIT_ENCODER;
use tb_encoder_proto::wire::{
    AuDesc, Configure, Fault, FrameIn, FromWorker, MAX_MESSAGE, ToWorker, WorkerStats,
};
use tb_sandbox::seccomp::{Action, Profile};
use tb_sandbox::shm::Mapping;

use backend::{Coded, EncodeError, Input, SessionEncoder};

/// The allocator: the system's, but a failed allocation ends the process with [`EXIT_OOM`]
/// (instead of an abort the parent could not tell from a crash).
mod oom {
    #![allow(unsafe_code, reason = "a GlobalAlloc wrapper and fault injection")]
    use std::alloc::{GlobalAlloc, Layout, System};

    pub struct ExitOnOom;

    fn out_of_memory() -> ! {
        // SAFETY: ends the process at once; runs nothing that could allocate.
        unsafe { libc::_exit(super::EXIT_OOM) }
    }

    // SAFETY: every call forwards to the system allocator with the same arguments; only a
    // null result is turned into an exit.
    unsafe impl GlobalAlloc for ExitOnOom {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 {
            // SAFETY: forwarded as received.
            let p = unsafe { System.alloc(l) };
            if p.is_null() {
                out_of_memory();
            }
            p
        }
        unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
            // SAFETY: forwarded as received.
            let p = unsafe { System.alloc_zeroed(l) };
            if p.is_null() {
                out_of_memory();
            }
            p
        }
        unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
            // SAFETY: forwarded as received.
            unsafe { System.dealloc(p, l) }
        }
        unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
            // SAFETY: forwarded as received.
            let q = unsafe { System.realloc(p, l, n) };
            if q.is_null() {
                out_of_memory();
            }
            q
        }
    }

    /// Dies of `SIGSEGV`, as a fault in x264 would (fault injection). Rust's runtime handles
    /// `SIGSEGV` and ignores a raised one, so the default action is restored first.
    pub fn segfault() -> ! {
        // SAFETY: signal and raise take no memory arguments.
        unsafe {
            libc::signal(libc::SIGSEGV, libc::SIG_DFL);
            libc::raise(libc::SIGSEGV);
            libc::_exit(1)
        }
    }
}

#[global_allocator]
static ALLOC: oom::ExitOnOom = oom::ExitOnOom;

/// Ends the worker with `code`; an end nobody asked for says where it was decided (the
/// parent logs the worker's standard error).
#[track_caller]
fn exit(code: i32) -> ! {
    if code != 0 {
        let at = std::panic::Location::caller();
        eprintln!("tb-encworker: ending with code {code} (line {})", at.line());
    }
    std::process::exit(code)
}

fn encoder_failed(e: &EncodeError) -> ! {
    eprintln!("tb-encworker: encoder: {}", e.0);
    exit(EXIT_ENCODER)
}

/// The control channel.
struct Chan {
    sock: OwnedFd,
    buf: Vec<u8>,
    out: Vec<u8>,
}

impl Chan {
    fn send(&mut self, m: &FromWorker) {
        if m.encode(&mut self.out).is_err() {
            // a message this worker built does not encode: a bug here
            exit(EXIT_PROTOCOL);
        }
        if tb_sandbox::ipc::send(self.sock.as_fd(), &self.out, None, false).is_err() {
            // the parent is gone
            exit(0);
        }
    }

    /// The next message (waits for it).
    fn recv(&mut self) -> (ToWorker, Option<OwnedFd>) {
        self.buf.resize(MAX_MESSAGE, 0);
        let r = match tb_sandbox::ipc::recv(self.sock.as_fd(), &mut self.buf, false) {
            Ok(Some(r)) => r,
            Ok(None) | Err(_) => exit(0),
        };
        if r.truncated || r.extra_fds {
            exit(EXIT_PROTOCOL);
        }
        let Some(bytes) = self.buf.get(..r.len) else {
            exit(EXIT_PROTOCOL)
        };
        match ToWorker::decode(bytes) {
            Ok(m) => (m, r.fd),
            Err(_) => exit(EXIT_PROTOCOL),
        }
    }
}

/// One session.
struct Worker {
    chan: Chan,
    cfg: Configure,
    pool: pool::Pool,
    ring: Mapping,
    /// The worker's side of the ring's accounting: it reserves, the parent's `Consumed`
    /// returns space.
    acct: InputRing,
    enc: Option<Box<dyn SessionEncoder>>,
    /// Messages that came while waiting for ring space, handled next.
    deferred: VecDeque<ToWorker>,
    next_seq: u64,
    ticket: u32,
    stats: WorkerStats,
    frames_seen: u32,
    ended: bool,
}

impl Worker {
    fn next(&mut self) -> ToWorker {
        if let Some(m) = self.deferred.pop_front() {
            return m;
        }
        let (m, fd) = self.chan.recv();
        if fd.is_some() {
            // descriptors come only with Configure and OutputRing
            exit(EXIT_PROTOCOL);
        }
        m
    }

    fn pong(&mut self, seq: u64) {
        let (warnings, errors) = self.enc.as_ref().map_or((0, 0), |e| e.log_counts());
        self.stats.warnings = warnings;
        self.stats.errors = errors;
        let stats = self.stats;
        self.chan.send(&FromWorker::Pong { seq, stats });
    }

    fn consumed(&mut self, upto: u64) {
        if self.acct.consumed(upto).is_err() {
            exit(EXIT_PROTOCOL);
        }
    }

    /// Places an access unit in the ring (waiting for space); returns its descriptor.
    fn put(&mut self, c: &Coded<'_>, ticket: u32) -> AuDesc {
        let len = u32::try_from(c.bytes.len()).unwrap_or(u32::MAX);
        if u64::from(len) > self.acct.max_packet() {
            eprintln!(
                "tb-encworker: an access unit of {} bytes is larger than the ring takes",
                c.bytes.len()
            );
            exit(EXIT_ENCODER);
        }
        let span = loop {
            if let Some(s) = self.acct.reserve(len) {
                break s;
            }
            // full: the parent has not read yet. Wait, answering what cannot wait.
            let (m, fd) = self.chan.recv();
            if fd.is_some() {
                exit(EXIT_PROTOCOL);
            }
            match m {
                ToWorker::Consumed { upto } => self.consumed(upto),
                ToWorker::Ping { seq } => self.pong(seq),
                ToWorker::Shutdown => exit(0),
                other => self.deferred.push_back(other),
            }
        };
        if !self.ring.copy_in(span.offset, c.bytes) {
            exit(EXIT_PROTOCOL);
        }
        let mut au = AuDesc {
            seq: c.seq,
            pos: span.pos,
            len,
            idr: c.idr,
            pic_type: c.pic_type,
            qp_x100: (c.qp * 100.0).clamp(0.0, 5100.0) as u16,
            ticket,
            ticket_eager: self.ticket,
            pic_struct: c.pic_struct,
        };
        if let Fault::LieAfter(n) = self.cfg.fault
            && self.frames_seen >= n
        {
            au.pos = self.acct.capacity() * 16;
        }
        self.stats.aus += 1;
        self.stats.bytes += u64::from(len);
        au
    }

    fn handle_frame(&mut self, f: FrameIn, tickets: &mut VecDeque<(u64, u32)>) {
        self.frames_seen = self.frames_seen.saturating_add(1);
        match self.cfg.fault {
            Fault::CrashAfter(n) if self.frames_seen >= n => oom::segfault(),
            Fault::HangAfter(n) if self.frames_seen >= n => loop {
                std::thread::sleep(std::time::Duration::from_secs(3600));
            },
            _ => {}
        }
        if self.enc.is_none() || self.ended || f.seq != self.next_seq || f.ticket != self.ticket {
            exit(EXIT_PROTOCOL);
        }
        let Some(picture) = self.pool.picture(f.slot) else {
            exit(EXIT_PROTOCOL)
        };
        self.next_seq += 1;
        self.stats.frames += 1;
        tickets.push_back((f.seq, f.ticket));
        let input = Input {
            picture,
            seq: f.seq,
            idr: f.idr,
            pic_struct: f.pic_struct,
            sei: &f.sei,
        };
        let mut out: Vec<(Vec<u8>, Coded<'static>)> = Vec::new();
        let r = self.encode(Some(input), &mut out);
        // x264 has copied the picture: the slot is the parent's again
        self.chan.send(&FromWorker::Taken { slot: f.slot });
        if let Err(e) = r {
            encoder_failed(&e);
        }
        self.emit(out, tickets);
    }

    /// Runs the encoder once; the access units that come out are copied (the encoder's
    /// buffers are its own until the next call).
    fn encode(
        &mut self,
        input: Option<Input<'_>>,
        out: &mut Vec<(Vec<u8>, Coded<'static>)>,
    ) -> Result<(), EncodeError> {
        let Some(enc) = self.enc.as_mut() else {
            exit(EXIT_PROTOCOL)
        };
        enc.encode(input, &mut |c| {
            out.push((
                c.bytes.to_vec(),
                Coded {
                    bytes: &[],
                    seq: c.seq,
                    idr: c.idr,
                    pic_type: c.pic_type,
                    pic_struct: c.pic_struct,
                    qp: c.qp,
                },
            ));
            Ok(())
        })
    }

    fn emit(&mut self, out: Vec<(Vec<u8>, Coded<'static>)>, tickets: &mut VecDeque<(u64, u32)>) {
        for (bytes, c) in out {
            let c = Coded { bytes: &bytes, ..c };
            let ticket = tickets
                .iter()
                .find(|(s, _)| *s == c.seq)
                .map(|(_, t)| *t)
                .unwrap_or_else(|| exit(EXIT_ENCODER));
            tickets.retain(|(s, _)| *s != c.seq);
            let au = self.put(&c, ticket);
            self.chan.send(&FromWorker::Au(au));
        }
    }

    fn end(&mut self, tickets: &mut VecDeque<(u64, u32)>) {
        self.ended = true;
        while self.enc.as_ref().is_some_and(|e| e.delayed() > 0) {
            let mut out = Vec::new();
            if let Err(e) = self.encode(None, &mut out) {
                encoder_failed(&e);
            }
            self.emit(out, tickets);
        }
        self.chan.send(&FromWorker::Ended);
    }
}

fn serve(mut w: Worker) {
    // (seq, ticket) of the pictures given to the encoder and not out yet
    let mut tickets: VecDeque<(u64, u32)> = VecDeque::new();
    loop {
        match w.next() {
            ToWorker::Open {
                params,
                vbv_init_permille,
                ticket,
            } => {
                if w.enc.is_some() {
                    exit(EXIT_PROTOCOL);
                }
                let Ok(signaled) = params.check() else {
                    exit(EXIT_PROTOCOL)
                };
                if !w.pool.set_size(params.width, params.height)
                    || params.output_ring_bytes() > w.acct.capacity()
                {
                    exit(EXIT_PROTOCOL);
                }
                let init = f32::from(vbv_init_permille) / 1000.0;
                let enc = match backend::open(&params, &signaled, init) {
                    Ok(e) => e,
                    Err(e) => encoder_failed(&e),
                };
                let o = enc.opened();
                w.enc = Some(enc);
                w.ticket = ticket;
                w.chan.send(&FromWorker::Opened {
                    latency_frames: o.latency_frames,
                    reorder: o.reorder,
                    profile_idc: o.profile_idc,
                    level_idc: o.level_idc,
                });
            }
            ToWorker::Frame(f) => w.handle_frame(f, &mut tickets),
            ToWorker::SetRate { ticket, cap } => {
                if ticket != w.ticket.wrapping_add(1).max(1) {
                    exit(EXIT_PROTOCOL);
                }
                w.ticket = ticket;
                if let Some(enc) = w.enc.as_mut()
                    && let Err(e) = enc.set_rate(&cap)
                {
                    encoder_failed(&e);
                }
            }
            ToWorker::Consumed { upto } => w.consumed(upto),
            ToWorker::End => {
                if w.ended {
                    exit(EXIT_PROTOCOL);
                }
                w.end(&mut tickets);
            }
            ToWorker::Ping { seq } => w.pong(seq),
            ToWorker::Shutdown => return,
            ToWorker::Configure(_) | ToWorker::OutputRing { .. } => exit(EXIT_PROTOCOL),
        }
    }
}

fn main() -> ExitCode {
    let mut sb = match tb_sandbox::child::enter() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("tb-encworker: {e}");
            return ExitCode::from(EXIT_SETUP as u8);
        }
    };
    let Some(sock) = sb.take_ipc() else {
        return ExitCode::from(EXIT_SETUP as u8);
    };
    let mut chan = Chan {
        sock,
        buf: vec![0; MAX_MESSAGE],
        out: Vec::with_capacity(MAX_MESSAGE),
    };
    chan.send(&FromWorker::Hello {
        pid: rustix::process::getpid().as_raw_nonzero().get() as u32,
        build: x264::BUILD,
    });
    let (ToWorker::Configure(cfg), Some(pool_fd)) = chan.recv() else {
        return ExitCode::from(EXIT_PROTOCOL as u8);
    };
    let (ToWorker::OutputRing { bytes }, Some(ring_fd)) = chan.recv() else {
        return ExitCode::from(EXIT_PROTOCOL as u8);
    };
    let pool = match pool::Pool::map(pool_fd, cfg.slots, cfg.slot_bytes) {
        Ok(p) => p,
        Err(_) => return ExitCode::from(EXIT_PROTOCOL as u8),
    };
    let ring_len = match usize::try_from(bytes) {
        Ok(n) if tb_sandbox::shm::check(ring_fd.as_fd(), bytes).is_ok() => n,
        _ => return ExitCode::from(EXIT_PROTOCOL as u8),
    };
    let (Ok(ring), Ok(acct)) = (
        Mapping::map(&ring_fd, ring_len, true),
        InputRing::new(bytes),
    ) else {
        return ExitCode::from(EXIT_SETUP as u8);
    };
    drop(ring_fd);
    let action = match cfg.seccomp {
        SeccompMode::Kill => Action::Kill,
        SeccompMode::Errno | SeccompMode::Off => Action::Errno,
    };
    if let Err(e) = sb.lock_down(Profile::Compute, action) {
        eprintln!("tb-encworker: {e}");
        return ExitCode::from(EXIT_SETUP as u8);
    }
    chan.send(&FromWorker::Ready);
    serve(Worker {
        chan,
        cfg,
        pool,
        ring,
        acct,
        enc: None,
        deferred: VecDeque::new(),
        next_seq: 0,
        ticket: 0,
        stats: WorkerStats::default(),
        frames_seen: 0,
        ended: false,
    });
    ExitCode::SUCCESS
}
