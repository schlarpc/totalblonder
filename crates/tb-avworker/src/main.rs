//! `tb-avworker`: the sandboxed decoder. The only program of the workspace that links libav.
//!
//! Started by `tb-decoder-client` through `tb-sandbox`; never run by hand (it refuses to run
//! outside a sandbox). Its life:
//!
//! 1. [`tb_sandbox::child::enter`]: the namespace's init splits off; death signal, not
//!    dumpable, Landlock.
//! 2. `Hello` on the control channel (fd 3); `Configure` comes back with the input ring's memfd.
//! 3. libav is initialized: log level; with GPU decode, the hardware device is opened (CUDA,
//!    else VA-API: the driver's libraries are loaded now, while files can still be opened).
//! 4. The seccomp filter goes on ([`tb_sandbox::child::Entered::lock_down`]); the confinement
//!    report is complete; `Ready`.
//! 5. The loop: `Streams` opens a libavcodec decoder per stream (allow-listed codecs only);
//!    `Packet` names bytes in the input ring, which are copied into a padded `AVPacket`
//!    (credit returns at once with `Consumed`), decoded, and every frame is written into a
//!    free slot of the stream's output pool and announced with `Video` / `Audio`; `End`
//!    drains the decoders; `Ping` is answered with counters.
//!
//! Linked: libavcodec, libavutil, libswscale, libswresample. No demuxers, no protocols, no
//! device or filter libraries; the worker gets packets, nothing else. Software decode is the
//! default; with `Configure::hw`, the streams the parent asks to decode on the device
//! (`StreamOpen::decode`) use NVDEC through the `cuda` hwaccel, or VA-API through the `vaapi`
//! hwaccel (AMD: Mesa's radeonsi VA driver on the card's DRM render node), with
//! `av_hwframe_transfer_data` to host memory (NV12 or P010) before the copy into the slot.
//!
//! # Pictures that stay on the card (`StreamOpen::device_frames`)
//!
//! A picture decoded on the device is handed over in a slot of the stream's device pool,
//! NV12 or P010 as decoded, without passing through host memory:
//!
//! - **NVDEC**: the parent owns the memory (a region it exported with CUDA IPC, which the
//!   worker opens in libav's CUDA context). The decoder returns its own surfaces
//!   (`AV_HWACCEL_FLAG_UNSAFE_OUTPUT`), and the worker copies each picture into its slot on
//!   the card (`cuMemcpy2D`, done when the call returns), rows aligned to 64 bytes.
//! - **VA-API**: the decoder's surfaces are made linear and exported as DMA-BUFs. A slot is a
//!   surface: the first time a surface comes out of the decoder the worker binds it to a slot
//!   (`SurfaceBind`, with the descriptor), and it keeps a reference to the decoded frame
//!   until the parent releases the slot, so that the decoder does not reuse the surface.
//!
//! A picture goes the usual way through host memory instead when it was decoded in software,
//! when the device pool was denied, when no device slot is free at that moment (the worker
//! does not wait for one), when the surface is not a linear two-plane one, or when more
//! surfaces are in use than the pool has slots. Device slots are used again as soon as the
//! parent's releases arrive.
//!
//! # Output per stream (`StreamOpen::output`)
//!
//! - **Native** (the default): pictures as decoded, in planar 8-bit 4:2:0 (also from 4:2:2,
//!   chroma rows averaged), NV12, or P010 (also from planar 10-bit), rows aligned to 64 bytes;
//!   audio as f32 planar at the stream's own rate and channels. No scaling, no resampling.
//! - **Converted video** (`VideoSpec`): libswscale, Lanczos with accurate rounding, to planar
//!   8-bit 4:2:0 of the target size with rows unpadded (the encoder's host layout), limited
//!   range, the target's matrix (BT.709 from 720 lines up, BT.601 below; an unspecified
//!   source is taken as BT.709 from 720 lines up). `Fit` letterboxes or pillarboxes with
//!   black (Y 16, U/V 128) by the source's display aspect (its SAR) against the target's;
//!   `Stretch` fills. Bob deinterlacing of pictures flagged interlaced: each field, read as
//!   every other row, scaled to the full height (no half-line shift between the fields:
//!   simple bob), first field first; the second picture is half the packet's duration later
//!   (or half a period of the announced frame rate; without either, no timestamp).
//! - **Times**: a picture's time is its packet's (libav's best effort); a picture whose
//!   packet had none (H.222.0 §2.7.4 asks for a PTS at most 0.7 s apart) is given the end of
//!   the picture before it (`Worker::time_picture`).
//! - **Resampled audio** (`AudioSpec`): libswresample to 48 kHz f32 planar, stereo or 5.1 in
//!   A/52 order (L, C, R, Ls, Rs, LFE); its default matrix for up- and downmixing. Timestamps
//!   are the input's, less the resampler's delay, in the stream's time base; the resampler is
//!   flushed at `End`.
//!
//! Exit codes: 0 after `Shutdown` or when the parent closes the channel;
//! [`supervise::EXIT_OOM`] when memory runs out (the global allocator and libav's `ENOMEM`);
//! [`supervise::EXIT_PROTOCOL`] when the parent's messages are malformed;
//! [`supervise::EXIT_SETUP`] when the sandbox or initialization fails.

#[allow(
    unsafe_code,
    reason = "the libav FFI, each block with its SAFETY comment"
)]
mod av;
mod convert;

use std::collections::VecDeque;
use std::ffi::CStr;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{Duration, Instant};

use tb_decoder_proto::pool::{audio_bytes, pack_planes, plane_shapes};
use tb_decoder_proto::ring;
use tb_decoder_proto::supervise::{EXIT_OOM, EXIT_PROTOCOL, EXIT_SETUP};
use tb_decoder_proto::wire::{
    Aspect, AudioLayout, AudioOut, AudioSpec, Configure, Deinterlace, Fault, FromWorker, HwDecode,
    MAX_MESSAGE, OutputSpec, PacketRef, PoolClass, PoolGrant, PoolMemory, ProbeOp, ProbeResult,
    ProbeStage, RESAMPLED_RATE, Refusal, SeccompMode, StreamOpen, StreamState, ToWorker, VideoOut,
    VideoSpec, WorkerStats,
};
use tb_media::{
    AudioFrameDesc, CodecId, DecodeOn, Matrix, MediaKind, PixelFormat, Range, Rational,
    SourcePicture, StreamIndex, StreamInfo, VideoFrameDesc,
};

/// What the test modes' made-up pictures say of their source.
const FAULT_SOURCE: SourcePicture = SourcePicture {
    width: 64,
    height: 64,
    interlaced: false,
    ten_bit: false,
    frame_rate: None,
    decoded_on: DecodeOn::Host,
};
use tb_sandbox::seccomp::{Action, Profile};
use tb_sandbox::shm::Mapping;

/// The allocator: the system's, but a failed allocation ends the process with
/// [`EXIT_OOM`] (instead of an abort the parent could not tell from a crash).
mod oom {
    #![allow(unsafe_code, reason = "a GlobalAlloc wrapper")]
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

    /// Dies of `SIGSEGV`, as a fault in libav would (fault injection). Rust's runtime handles
    /// `SIGSEGV` (stack overflow detection) and ignores a raised one, so the default action is
    /// restored first.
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

thread_local! {
    /// This thread serves one input of a worker that serves several ([`shared_main`]).
    static SESSION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// How a session of a shared worker ends ([`exit`]): carried up its thread's stack.
struct SessionEnd;

/// Ends the worker with `code`. In a worker that serves several inputs, on the thread of one
/// of them, it ends that input's session only: the thread unwinds (its decoders and mappings
/// are dropped on the way) and the parent sees the session's socket close. Memory running out
/// still ends the process: no session can go on then. An end that is not asked for says where
/// in this file it was decided (the parent logs the worker's standard error).
#[track_caller]
fn exit(code: i32) -> ! {
    if code != 0 {
        let at = std::panic::Location::caller();
        eprintln!("tb-avworker: ending with code {code} (line {})", at.line());
    }
    if SESSION.get() && code != EXIT_OOM {
        std::panic::resume_unwind(Box::new(SessionEnd));
    }
    std::process::exit(code)
}

/// The control channel.
struct Chan {
    sock: OwnedFd,
    buf: Vec<u8>,
    out: Vec<u8>,
}

impl Chan {
    fn send(&mut self, m: &FromWorker) {
        self.send_with(m, None);
    }

    /// Sends a message, with a descriptor (`SurfaceBind` only).
    fn send_with(&mut self, m: &FromWorker, fd: Option<BorrowedFd<'_>>) {
        if m.encode(&mut self.out).is_err() {
            // a message this worker built does not encode: a bug here
            exit(EXIT_PROTOCOL);
        }
        if tb_sandbox::ipc::send(self.sock.as_fd(), &self.out, fd, false).is_err() {
            // the parent is gone
            exit(0);
        }
    }

    /// The next message, waiting at most `timeout` (`None`: for ever). `Ok(None)`: timeout.
    fn recv(&mut self, timeout: Option<Duration>) -> Option<(ToWorker, Option<OwnedFd>)> {
        if let Some(t) = timeout {
            let mut p = [rustix::event::PollFd::new(
                &self.sock,
                rustix::event::PollFlags::IN,
            )];
            let ts = rustix::time::Timespec {
                tv_sec: t.as_secs() as i64,
                tv_nsec: i64::from(t.subsec_nanos()),
            };
            match rustix::event::poll(&mut p, Some(&ts)) {
                Ok(0) => return None,
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(_) => exit(0),
            }
        }
        self.buf.resize(MAX_MESSAGE, 0);
        let r = match tb_sandbox::ipc::recv(self.sock.as_fd(), &mut self.buf, timeout.is_some()) {
            Ok(Some(r)) => r,
            Ok(None) => exit(0),
            Err(rustix::io::Errno::AGAIN) => return None,
            Err(_) => exit(0),
        };
        if r.truncated || r.extra_fds {
            exit(EXIT_PROTOCOL);
        }
        let Some(bytes) = self.buf.get(..r.len) else {
            exit(EXIT_PROTOCOL)
        };
        match ToWorker::decode(bytes) {
            Ok(m) => Some((m, r.fd)),
            Err(_) => exit(EXIT_PROTOCOL),
        }
    }
}

/// An output pool as the worker sees it.
struct Pool {
    id: u32,
    map: Mapping,
    slot_size: u64,
    free: Vec<bool>,
}

/// The memory of a device pool.
enum DeviceMem {
    /// A range of one of the parent's regions, from `base`. The pool keeps its region open:
    /// a decoder's region may be another from one pool to the next.
    Region {
        base: u64,
        region: Rc<av::CudaRegion>,
    },
    /// The decoder's own surfaces, one bound to each slot in use.
    Surfaces {
        /// The frames context the surfaces are of.
        ctx: av::FramesRef,
        /// The surface bound to each slot (`VASurfaceID`), in the order they were bound.
        ids: Vec<u32>,
        /// Pictures in a row that came on a surface with no slot while every slot was bound.
        misses: usize,
        /// Per slot, a reference to the decoded frame while the parent holds the slot: the
        /// decoder does not write a surface that is referenced.
        held: Vec<av::Frame>,
    },
}

/// How long after a denied device pool the worker asks again: the parent holds about a second
/// of pictures, and a pool's range is free when the last of them is released.
const DEVICE_RETRY: Duration = Duration::from_secs(2);

/// How long a picture waits for a slot of a device pool that is full. The parent gives one
/// back with every picture it shows, so this is a few frame periods of the slowest source
/// (42 ms at 23.976 Hz).
const DEVICE_SLOT_WAIT: Duration = Duration::from_millis(100);

/// Times a device pool that came out smaller than the region is asked for anew.
const DEVICE_GROWS: u8 = 3;

/// Retired pools of surfaces kept at most while the parent has not said it is done with them.
const KEPT_POOLS: usize = 8;

/// A device pool as the worker sees it.
struct DevicePool {
    id: u32,
    slot_size: u64,
    free: Vec<bool>,
    mem: DeviceMem,
}

/// One announced stream.
struct Stream {
    info: StreamInfo,
    /// Native or converted frames.
    output: OutputSpec,
    /// Where the parent asked for it to be decoded.
    decode: DecodeOn,
    /// Pictures decoded on the device are handed over on the card.
    device_frames: bool,
    /// The device pool, beside the host pool.
    dpool: Option<DevicePool>,
    /// No device frames for this stream any more: its surfaces cannot be handed over.
    no_device: bool,
    /// No device pool is asked for before this time: the last request was denied (the
    /// parent's region was still full of the pictures of a pool before).
    device_retry: Option<Instant>,
    /// The pool has fewer slots than the region could hold, because pictures of the pool
    /// before it were still held when it was made: when to ask anew, and how often that was
    /// done.
    device_grow: Option<(Instant, u8)>,
    state: StreamState,
    dec: Option<av::Decoder>,
    parser: Option<av::Parser>,
    /// MPEG audio: the decoder is chosen from the first frame header.
    pending_mpa: bool,
    /// The scaler of converted video.
    scaler: Option<av::Scaler>,
    /// The resampler of resampled audio.
    resampler: Option<av::Resampler>,
    /// Resampled audio: position of the next output sample, in 1/48000 s.
    next48: Option<i64>,
    /// `AudioLayout::Source`: the target chosen for the frames now passing (mask, order).
    source_target: Option<(u64, &'static [usize])>,
    /// Duration of the last packet (for what a parser still holds at the end).
    last_dur: Option<i64>,
    /// Video: when the picture handed out last ends, stream time base: the time of the next
    /// picture if its packet had no PTS ([`Worker::time_picture`]). `None` before the
    /// session's first timed picture and after the decoder is flushed.
    next_pts: Option<i64>,
    pool: Option<Pool>,
    denied: bool,
}

impl Stream {
    /// A new parser in place of the stream's, if it has one. A parser that was flushed is
    /// not fed again: it keeps the next unit to itself and stamps the one after with an old
    /// time.
    fn fresh_parser(&mut self) {
        if self.parser.is_some()
            && let Ok(c) = decoder_for(self.info.codec, &[], false)
        {
            self.parser = av::Parser::new(c);
        }
    }
}

struct Worker {
    chan: Chan,
    cfg: Configure,
    ring: Mapping,
    ring_len: u64,
    streams: Vec<Stream>,
    deferred: VecDeque<(ToWorker, Option<OwnedFd>)>,
    frame: av::Frame,
    sw: av::Frame,
    /// The parent's device memory that a pool of this worker is in, each region opened
    /// once (the pools hold them too, `DeviceMem::Region`). Declared before `hw`, as
    /// `streams` is: dropped first (they live in the device's context).
    regions: Vec<Rc<av::CudaRegion>>,
    /// A picture decoded in software, laid out as the card takes it, on its way there.
    upload: Vec<u8>,
    /// The luma of that picture is not in `upload`: it goes to the card from the decoder's
    /// frame, where it lies as the card takes it (8-bit planar sources).
    upload_luma_in_frame: bool,
    /// Retired pools of the decoder's own surfaces, kept (the frames context, and with it
    /// every surface, and the frames the parent still shows) until the parent says it has
    /// unmapped them (`PoolGone`). Declared before `hw`: dropped first.
    kept: VecDeque<(u32, DeviceMem)>,
    hw: Option<av::HwDevice>,
    stats: WorkerStats,
    packets_seen: u32,
    warned: u32,
}

/// libav's decoder for a codec (the allow-list), if this build has it.
fn decoder_for(codec: CodecId, first: &[u8], gpu: bool) -> Result<av::Codec, Refusal> {
    let names: &[&CStr] = match codec {
        CodecId::H264 => &[c"h264"],
        CodecId::Hevc => &[c"hevc"],
        CodecId::Mpeg2Video => &[c"mpeg2video"],
        // the native AV1 decoder only drives hardware; software is dav1d
        CodecId::Av1 if gpu => &[c"av1", c"libdav1d"],
        CodecId::Av1 => &[c"libdav1d", c"av1"],
        CodecId::Vp9 => &[c"vp9"],
        CodecId::Aac => &[c"aac"],
        CodecId::Ac3 => &[c"ac3"],
        CodecId::Eac3 => &[c"eac3"],
        CodecId::MpegAudio => match mpeg_audio_layer(first) {
            Some(1) => &[c"mp1float", c"mp1"],
            Some(2) => &[c"mp2float", c"mp2"],
            _ => &[c"mp3float", c"mp3"],
        },
        CodecId::Opus => &[c"opus"],
        _ => return Err(Refusal::NotAllowed),
    };
    names
        .iter()
        .find_map(|n| av::Codec::find(n))
        .ok_or(Refusal::NoDecoder)
}

/// The layer of the first MPEG audio frame header in `b` (1, 2 or 3).
fn mpeg_audio_layer(b: &[u8]) -> Option<u8> {
    b.windows(2).find_map(|w| {
        if w[0] == 0xff && w[1] & 0xe0 == 0xe0 {
            match (w[1] >> 1) & 3 {
                3 => Some(1),
                2 => Some(2),
                1 => Some(3),
                _ => None,
            }
        } else {
            None
        }
    })
}

/// Whether a codec's packets need a parser to become access units.
fn needs_parser(s: &StreamInfo) -> bool {
    let annex_b = s.extradata.is_empty()
        || s.extradata.starts_with(&[0, 0, 1])
        || s.extradata.starts_with(&[0, 0, 0, 1]);
    match s.codec {
        CodecId::H264 | CodecId::Hevc => annex_b,
        CodecId::Mpeg2Video | CodecId::Ac3 | CodecId::Eac3 | CodecId::MpegAudio => true,
        CodecId::Aac => s.extradata.is_empty(),
        _ => false,
    }
}

fn tb(r: Rational) -> (i32, i32) {
    (
        i32::try_from(r.num()).unwrap_or(1),
        i32::try_from(r.den()).unwrap_or(1),
    )
}

impl Worker {
    fn send(&mut self, m: &FromWorker) {
        self.chan.send(m);
    }

    fn error(&mut self, code: u16, text: &str) {
        // at most a few dozen notes per worker: the parent logs them
        if self.warned < 32 {
            self.warned += 1;
            let text = text.as_bytes().iter().take(200).copied().collect();
            self.send(&FromWorker::Error { code, text });
        }
    }

    fn stats(&self) -> WorkerStats {
        let t = rustix::time::clock_gettime(rustix::time::ClockId::ProcessCPUTime);
        WorkerStats {
            cpu_us: t.tv_sec as u64 * 1_000_000 + t.tv_nsec as u64 / 1_000,
            ..self.stats
        }
    }

    /// The next message: deferred ones first.
    fn next(&mut self) -> (ToWorker, Option<OwnedFd>) {
        if let Some(m) = self.deferred.pop_front() {
            return m;
        }
        loop {
            if let Some(m) = self.chan.recv(None) {
                return m;
            }
        }
    }

    /// While waiting for something (a pool grant, a free slot): answers pings, applies
    /// releases, exits on shutdown, defers the rest. Returns a grant or denial when one comes,
    /// `None` at the deadline.
    fn wait_aside(&mut self, until: Instant) -> Option<(ToWorker, Option<OwnedFd>)> {
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            let (m, fd) = self.chan.recv(Some(left))?;
            match m {
                ToWorker::Ping { seq } => {
                    let stats = self.stats();
                    self.send(&FromWorker::Pong { seq, stats });
                }
                ToWorker::CardCheck { seq } => {
                    let ok = card_answers(self.hw.as_ref(), self.cfg.fault);
                    self.send(&FromWorker::CardChecked { seq, ok });
                }
                ToWorker::Release { pool, slots } => {
                    self.release(pool, &slots);
                    return Some((
                        ToWorker::Release {
                            pool,
                            slots: vec![],
                        },
                        None,
                    ));
                }
                ToWorker::Shutdown => exit(0),
                ToWorker::PoolGone { pool } => self.pool_gone(pool),
                m @ (ToWorker::PoolGrant(_) | ToWorker::PoolDenied { .. }) => return Some((m, fd)),
                m => self.deferred.push_back((m, fd)),
            }
        }
    }

    fn release(&mut self, pool: u32, slots: &[u16]) {
        let host = self
            .streams
            .iter_mut()
            .filter_map(|s| s.pool.as_mut())
            .find(|p| p.id == pool);
        if let Some(p) = host {
            for s in slots {
                match p.free.get_mut(usize::from(*s)) {
                    Some(f) => *f = true,
                    None => exit(EXIT_PROTOCOL),
                }
            }
            return;
        }
        let Some(p) = self
            .streams
            .iter_mut()
            .filter_map(|s| s.dpool.as_mut())
            .find(|p| p.id == pool)
        else {
            // a pool retired since: nothing to do
            return;
        };
        for s in slots {
            let k = usize::from(*s);
            match p.free.get_mut(k) {
                Some(f) => *f = true,
                None => exit(EXIT_PROTOCOL),
            }
            // the decoder may have the surface again
            if let DeviceMem::Surfaces { held, .. } = &mut p.mem
                && let Some(h) = held.get_mut(k)
            {
                h.unref();
            }
        }
    }

    /// Retires stream `i`'s device pool, if it has one: the references the worker holds for
    /// it go with it (slots the parent holds stay the parent's to read).
    fn retire_device(&mut self, i: usize) {
        if let Some(old) = self.streams[i].dpool.take() {
            self.send(&FromWorker::RetirePool { pool: old.id });
            self.keep(old);
        }
    }

    /// A retired pool of the decoder's own surfaces stays alive until the parent has unmapped
    /// it (`PoolGone`); a parent that never says so loses the oldest when more than
    /// [`KEPT_POOLS`] wait.
    fn keep(&mut self, pool: DevicePool) {
        if matches!(pool.mem, DeviceMem::Surfaces { .. }) {
            self.kept.push_back((pool.id, pool.mem));
            while self.kept.len() > KEPT_POOLS {
                self.kept.pop_front();
            }
        }
    }

    /// The parent no longer maps a retired pool's surfaces: they may go.
    fn pool_gone(&mut self, pool: u32) {
        self.kept.retain(|(id, _)| *id != pool);
    }

    /// The parent's device memory changed (`ToWorker::Repool`): every stream asks for its
    /// device pool anew with its next picture. A pool in a region is retired then and the
    /// new one asked for; a stream that was denied asks at once.
    fn repool(&mut self) {
        let now = Instant::now();
        for s in &mut self.streams {
            s.device_retry = None;
            if s.dpool
                .as_ref()
                .is_some_and(|p| matches!(p.mem, DeviceMem::Region { .. }))
            {
                s.device_grow = Some((now, 0));
            }
        }
    }

    fn handle_streams(&mut self, list: Vec<StreamOpen>) {
        // A pool in the parent's region goes on to the stream of the same index in the new
        // set (a session that starts over, a reconfiguration): its memory is the parent's and
        // does not depend on the decoder. Retiring it would leave the new session without a
        // pool for as long as the parent holds the old one's pictures (about a second), since
        // both do not fit the region. A pool of the decoder's own surfaces goes with the
        // decoder.
        let mut kept: Vec<(StreamIndex, DevicePool)> = Vec::new();
        for mut s in std::mem::take(&mut self.streams) {
            let stays = |p: &DevicePool| {
                matches!(p.mem, DeviceMem::Region { .. })
                    && list.iter().any(|o| {
                        o.info.index == s.info.index
                            && o.info.codec.kind() == MediaKind::Video
                            && o.device_frames
                    })
            };
            if s.dpool.as_ref().is_some_and(stays)
                && let Some(p) = s.dpool.take()
            {
                kept.push((s.info.index, p));
            }
            for id in [
                s.pool.as_ref().map(|p| p.id),
                s.dpool.as_ref().map(|p| p.id),
            ]
            .into_iter()
            .flatten()
            {
                self.send(&FromWorker::RetirePool { pool: id });
            }
            if let Some(p) = s.dpool.take() {
                self.keep(p);
            }
        }
        for StreamOpen {
            info,
            output,
            decode,
            device_frames,
        } in list
        {
            let mut s = Stream {
                output,
                decode,
                device_frames,
                dpool: kept
                    .iter()
                    .position(|(k, _)| *k == info.index)
                    .map(|k| kept.swap_remove(k).1),
                no_device: false,
                device_retry: None,
                device_grow: None,
                state: StreamState::Accepted,
                dec: None,
                parser: None,
                pending_mpa: false,
                scaler: None,
                resampler: None,
                source_target: None,
                next48: None,
                last_dur: None,
                next_pts: None,
                pool: None,
                denied: false,
                info,
            };
            match s.info.codec {
                CodecId::PcmS16le => {
                    let ok = matches!(s.info.audio.sample_rate, Some(1000..=384_000))
                        && matches!(s.info.audio.channels, Some(1..=16));
                    if !ok {
                        s.state = StreamState::Refused(Refusal::MissingParameters);
                    }
                }
                CodecId::MpegAudio => {
                    // the layer is in the first packet: open then
                    if decoder_for(CodecId::MpegAudio, &[], false).is_err() {
                        s.state = StreamState::Refused(Refusal::NoDecoder);
                    } else {
                        s.pending_mpa = true;
                    }
                }
                _ => {
                    if let Err(r) = self.open(&mut s, &[]) {
                        s.state = StreamState::Refused(r);
                    }
                }
            }
            self.send(&FromWorker::StreamStatus {
                stream: s.info.index,
                state: s.state,
            });
            self.streams.push(s);
        }
    }

    fn open(&mut self, s: &mut Stream, first: &[u8]) -> Result<(), Refusal> {
        let gpu = self.hw.is_some()
            && s.info.codec.kind() == MediaKind::Video
            && s.decode == DecodeOn::Device;
        let codec = decoder_for(s.info.codec, first, gpu)?;
        let p = av::OpenParams {
            extradata: &s.info.extradata,
            time_base: tb(s.info.time_base),
            threads: i32::from(self.cfg.threads),
            audio: match (s.info.audio.sample_rate, s.info.audio.channels) {
                (Some(r), Some(c)) => Some((i32::try_from(r).unwrap_or(0), i32::from(c))),
                _ => None,
            },
            video: match (s.info.video.width, s.info.video.height) {
                (Some(w), Some(h)) => {
                    Some((i32::try_from(w).unwrap_or(0), i32::try_from(h).unwrap_or(0)))
                }
                _ => None,
            },
            hw: if gpu { self.hw.as_ref() } else { None },
            device_frames: gpu && s.device_frames && self.cfg.device_slots > 0,
            // (for the pictures the parent holds: a stream without device frames has none
            // held on the card)
            held_frames: if s.device_frames {
                self.cfg.device_slots
            } else {
                0
            },
            no_drc: matches!(s.info.codec, CodecId::Ac3 | CodecId::Eac3),
        };
        let dec = av::Decoder::open(codec, &p).map_err(|e| {
            if e.0 == av::ENOMEM {
                exit(EXIT_OOM);
            }
            Refusal::OpenFailed
        })?;
        s.parser = if needs_parser(&s.info) {
            av::Parser::new(codec)
        } else {
            None
        };
        s.dec = Some(dec);
        Ok(())
    }

    fn fault(&mut self) {
        self.packets_seen = self.packets_seen.saturating_add(1);
        let n = self.packets_seen;
        match self.cfg.fault {
            Fault::CrashAfter(k) if n == k => oom::segfault(),
            Fault::HangAfter(k) if n == k => loop {
                std::thread::sleep(Duration::from_secs(3600));
            },
            Fault::SpinAfter(k) if n == k => loop {
                std::hint::spin_loop();
            },
            Fault::AllocAfter(k) if n == k => {
                // address space only (never touched): the AS limit ends it without using RAM
                let mut keep: Vec<Vec<u8>> = Vec::new();
                loop {
                    keep.push(Vec::with_capacity(64 << 20));
                    std::hint::black_box(&keep);
                }
            }
            Fault::StatusFloodAfter(k) if n == k => {
                let stream = self
                    .streams
                    .first()
                    .map_or(StreamIndex(0), |s| s.info.index);
                loop {
                    self.send(&FromWorker::StreamStatus {
                        stream,
                        state: StreamState::Refused(Refusal::OpenFailed),
                    });
                }
            }
            Fault::FrameFloodAfter(k) if n == k => {
                let (planes, need) = pack_planes(PixelFormat::Yuv420p, 64, 64, 64);
                let slots = self.cfg.video_slots;
                if self.streams.is_empty() || !self.ensure_pool(0, need, need, slots) {
                    exit(EXIT_PROTOCOL);
                }
                let stream = self.streams[0].info.index;
                loop {
                    let Some(slot) = self.acquire(0) else {
                        continue;
                    };
                    let Some(pool) = self.streams[0].pool.as_mut() else {
                        exit(EXIT_PROTOCOL)
                    };
                    if let Some(f) = pool.free.get_mut(usize::from(slot)) {
                        *f = false;
                    }
                    let pool = pool.id;
                    self.send(&FromWorker::Video(VideoOut {
                        pool,
                        slot,
                        desc: VideoFrameDesc {
                            stream,
                            pts: None,
                            width: 64,
                            height: 64,
                            format: PixelFormat::Yuv420p,
                            planes: planes.clone(),
                            interlaced: false,
                            top_field_first: false,
                            matrix: Matrix::Unspecified,
                            range: Range::Unspecified,
                            sample_aspect: None,
                            cc_data: vec![],
                            corrupt: false,
                            active: None,
                            source: FAULT_SOURCE,
                        },
                    }));
                }
            }
            Fault::BadDescriptorAfter(k) if n == k => {
                let pool = self
                    .streams
                    .iter()
                    .find_map(|s| s.pool.as_ref().map(|p| p.id))
                    .unwrap_or(0);
                let stream = self
                    .streams
                    .first()
                    .map_or(StreamIndex(0), |s| s.info.index);
                let (planes, _) = pack_planes(PixelFormat::Yuv420p, 64, 64, 64);
                self.send(&FromWorker::Video(VideoOut {
                    pool,
                    slot: 60_000,
                    desc: VideoFrameDesc {
                        stream,
                        pts: None,
                        width: 64,
                        height: 64,
                        format: PixelFormat::Yuv420p,
                        planes,
                        interlaced: false,
                        top_field_first: false,
                        matrix: Matrix::Unspecified,
                        range: Range::Unspecified,
                        sample_aspect: None,
                        cc_data: vec![],
                        corrupt: false,
                        active: None,
                        source: FAULT_SOURCE,
                    },
                }));
            }
            _ => {}
        }
    }

    fn handle_packet(&mut self, p: PacketRef) {
        self.fault();
        let range = match ring::locate(self.ring_len, p.pos, p.len) {
            Ok(r) => r,
            Err(_) => exit(EXIT_PROTOCOL),
        };
        let si = self.streams.iter().position(|s| s.info.index == p.stream);
        let accepted = si.is_some_and(|i| self.streams[i].state == StreamState::Accepted);
        // an owned copy (the only way to read shared memory): the ring's space goes back at
        // once
        let pkt_bytes = if accepted {
            match self.ring.copy_to_vec(range.start, range.len()) {
                Some(b) => Some(b),
                None => exit(EXIT_PROTOCOL),
            }
        } else {
            None
        };
        self.stats.packets += 1;
        self.send(&FromWorker::Consumed {
            upto: p.pos + u64::from(p.len),
        });
        let (Some(i), Some(bytes)) = (si, pkt_bytes) else {
            self.stats.dropped_packets += 1;
            return;
        };
        if self.streams[i].info.codec == CodecId::PcmS16le {
            self.pcm(i, &bytes, p.pts);
            return;
        }
        if self.streams[i].pending_mpa {
            let mut s = std::mem::replace(&mut self.streams[i], placeholder());
            s.pending_mpa = false;
            if let Err(r) = self.open(&mut s, &bytes) {
                s.state = StreamState::Refused(r);
                self.send(&FromWorker::StreamStatus {
                    stream: s.info.index,
                    state: s.state,
                });
            }
            self.streams[i] = s;
            if self.streams[i].state != StreamState::Accepted {
                return;
            }
        }
        self.decode(i, &bytes, p);
        if p.alone {
            self.hand_out_now(i);
        }
    }

    /// Everything stream `i`'s parser and decoder hold comes out now, and the decoder starts
    /// anew (`PacketRef::alone`). A decoder hands out a picture when the ones after it have
    /// pushed it through its delay (reordering, its threads): a key frame with nothing sent
    /// after it would come out when later key frames have, seconds late.
    ///
    /// The parser starts anew as well, as at a session's end. (It did not: of an input at
    /// key frames only, every other key frame then gave no picture, and the others came
    /// with no time or the time of a key frame before, so that every picture was late and
    /// the input was never found ahead again.)
    fn hand_out_now(&mut self, i: usize) {
        let mut units = Vec::new();
        {
            let s = &mut self.streams[i];
            if let (Some(parser), Some(dec)) = (s.parser.as_mut(), s.dec.as_mut()) {
                let _ = parser.parse(dec, &[], (None, None), s.last_dur, |u| units.push(u.packet));
            }
        }
        for u in units {
            self.send_unit(i, Some(&u));
        }
        self.send_unit(i, None);
        let s = &mut self.streams[i];
        if let Some(dec) = s.dec.as_mut() {
            dec.flush();
        }
        // (the pictures between key frames are not decoded: the next one has its own time)
        s.next_pts = None;
        s.fresh_parser();
    }

    fn decode(&mut self, i: usize, bytes: &[u8], p: PacketRef) {
        let mut units = Vec::new();
        {
            let s = &mut self.streams[i];
            s.last_dur = p.duration;
            let Some(dec) = s.dec.as_mut() else { return };
            match s.parser.as_mut() {
                Some(parser) => {
                    if parser
                        .parse(dec, bytes, (p.pts, p.dts), p.duration, |u| {
                            units.push(u.packet)
                        })
                        .is_err()
                    {
                        self.stats.decode_errors += 1;
                    }
                }
                None => match av::Packet::copy(bytes, p.pts, p.dts, p.duration, p.keyframe) {
                    Ok(pk) => units.push(pk),
                    Err(e) if e.0 == av::ENOMEM => exit(EXIT_OOM),
                    Err(_) => self.stats.decode_errors += 1,
                },
            }
        }
        for u in units {
            self.send_unit(i, Some(&u));
        }
    }

    /// Sends one unit (or the end, `None`) and hands out every frame that comes.
    fn send_unit(&mut self, i: usize, u: Option<&av::Packet>) {
        loop {
            let r = match self.streams[i].dec.as_mut() {
                Some(d) => d.send(u),
                None => return,
            };
            match r {
                Ok(()) => {
                    self.receive_all(i);
                    return;
                }
                Err(e) if e.0 == av::EAGAIN => {
                    // the decoder's output is full: drain it, then send again
                    self.receive_all(i);
                }
                Err(e) if e.0 == av::ENOMEM => exit(EXIT_OOM),
                Err(e) if e.0 == av::EOF => return,
                Err(_) => {
                    self.stats.decode_errors += 1;
                    self.receive_all(i);
                    return;
                }
            }
        }
    }

    fn receive_all(&mut self, i: usize) {
        loop {
            let r = match self.streams[i].dec.as_mut() {
                Some(d) => d.receive(&mut self.frame),
                None => return,
            };
            match r {
                Ok(true) => {
                    match self.streams[i].info.codec.kind() {
                        MediaKind::Video => {
                            self.time_picture(i);
                            self.emit_video(i);
                        }
                        _ => self.emit_audio(i),
                    }
                    self.frame.unref();
                }
                Ok(false) => return,
                Err(e) if e.0 == av::ENOMEM => exit(EXIT_OOM),
                Err(_) => {
                    self.stats.decode_errors += 1;
                    return;
                }
            }
        }
    }

    /// Gives the picture just decoded (`self.frame`, of video stream `i`, in display order)
    /// its presentation time, for every way it is handed out. H.222.0 §2.7.4 asks for a PTS
    /// at most 0.7 s apart, not on every picture (a DVD remuxed to MPEG-TS has one on a
    /// picture in five), and libav has no time for a picture whose packet had neither PTS
    /// nor DTS. Such a picture is presented when the one before it ends (§2.4.3.7,
    /// `tp_n(k)`): that picture's time plus its display period, its frame's duration if libav
    /// knows one, else two fields and its repeated ones at the bitstream's frame rate (H.262
    /// §6.3.10, `repeat_first_field`; H.264 `pic_struct`). A picture before the session's
    /// first timed one has none (§2.7.5 puts a PTS on the first).
    ///
    /// Until 2026-12-09 such pictures went out with no time and the server dropped them: a
    /// PAL DVD clip with a PTS on 310 of 1501 pictures aired five pictures a second.
    fn time_picture(&mut self, i: usize) {
        let t = match self.frame.pts() {
            Some(t) => Some(t),
            None => {
                let t = self.streams[i].next_pts;
                if let Some(t) = t {
                    self.frame.set_pts(t);
                }
                t
            }
        };
        let s = &self.streams[i];
        let rate = s
            .dec
            .as_ref()
            .and_then(av::Decoder::frame_rate)
            .and_then(|(n, d)| Rational::new(n, d).ok())
            .or(s.info.video.frame_rate);
        let fields = 2 + i64::from(self.frame.repeat_fields().min(4));
        let period = self.frame.duration().or_else(|| {
            let r = rate?;
            // a field is half a frame period: den / (2 num) s
            let field = Rational::new(r.den(), r.num().checked_mul(2)?).ok()?;
            Some(field.rescale(fields, s.info.time_base)).filter(|&d| d > 0)
        });
        self.streams[i].next_pts = t.zip(period).map(|(t, d)| t.saturating_add(d));
    }

    /// A pool for stream `i` with slots of at least `need` bytes. Waits for the grant.
    fn ensure_pool(&mut self, i: usize, need: u64, ask: u64, slots: u16) -> bool {
        if self.streams[i].denied {
            return false;
        }
        if self.streams[i]
            .pool
            .as_ref()
            .is_some_and(|p| p.slot_size >= need)
        {
            return true;
        }
        if let Some(old) = self.streams[i].pool.take() {
            self.send(&FromWorker::RetirePool { pool: old.id });
        }
        match self.request_pool(i, PoolClass::Host, ask, slots) {
            Some((g, fd)) => self.take_grant(i, g, fd),
            None => {
                self.streams[i].denied = true;
                self.error(2, "output pool denied");
                false
            }
        }
    }

    /// Asks for a pool of `class` for stream `i` and waits for the answer: the grant (of the
    /// class asked for, for this stream, with at least one slot), or `None` if it was denied.
    fn request_pool(
        &mut self,
        i: usize,
        class: PoolClass,
        slot_size: u64,
        slots: u16,
    ) -> Option<(PoolGrant, Option<OwnedFd>)> {
        let stream = self.streams[i].info.index;
        self.send(&FromWorker::NeedPool {
            stream,
            class,
            slot_size,
            slots,
        });
        // the parent answers at once; a parent that does not is the parent's watchdog's
        // business, not this one's
        let until = Instant::now() + Duration::from_secs(3600);
        loop {
            match self.wait_aside(until) {
                Some((ToWorker::PoolGrant(g), fd)) => {
                    if g.stream != stream || g.slots == 0 || g.memory.class() != class {
                        exit(EXIT_PROTOCOL);
                    }
                    return Some((g, fd));
                }
                Some((ToWorker::PoolDenied { stream: s }, _)) if s == stream => return None,
                Some((ToWorker::Release { .. }, _)) => {}
                Some(_) | None => exit(EXIT_PROTOCOL),
            }
        }
    }

    /// Hands the picture in `self.frame` over on the card, if it is a device frame of a
    /// stream asked for device frames and a device slot can be had now. False: it was not
    /// handed over, and goes through host memory.
    fn emit_device(&mut self, i: usize) -> bool {
        let s = &self.streams[i];
        if !s.device_frames || s.no_device || self.cfg.device_slots == 0 {
            return false;
        }
        let (w, h) = self.frame.size();
        if w == 0 || h == 0 || w > 16384 || h > 16384 {
            return false;
        }
        let device = self.frame.device();
        let (format, placed) = match device {
            Some((kind, pix)) => {
                let format = match pix {
                    av::Pix::Nv12 => PixelFormat::Nv12,
                    av::Pix::P010 => PixelFormat::P010,
                    _ => return false,
                };
                let placed = match kind {
                    av::DeviceKind::Cuda => self.place_in_region(i, format, w, h, false),
                    av::DeviceKind::Vaapi => self.place_surface(i, pix),
                };
                (format, placed)
            }
            // Decoded in software, by a worker with the card's context: the worker uploads
            // it to the parent's region itself, on this input's own thread. Through host
            // memory, the parent's one video thread would copy it and upload it, for every
            // input in turn.
            None => {
                if self
                    .hw
                    .as_ref()
                    .and_then(av::HwDevice::cuda_context)
                    .is_none()
                {
                    return false;
                }
                let Some(format) = self.fill_upload(w, h) else {
                    return false;
                };
                (format, self.place_in_region(i, format, w, h, true))
            }
        };
        let Some((pool, slot, planes)) = placed else {
            return false;
        };
        let mut source = self.source_of(i, &self.frame, device.is_some());
        source.ten_bit = format == PixelFormat::P010;
        let stream = self.streams[i].info.index;
        let desc = picture_desc(stream, &self.frame, format, (w, h), planes, source);
        self.stats.frames += 1;
        self.send(&FromWorker::Video(VideoOut { pool, slot, desc }));
        true
    }

    /// The software picture in `self.frame` into `self.upload`, as NV12 or P010 with the
    /// layout of a slot in the region (`pack_planes` with rows aligned to 64). `None`: a
    /// format the card's path does not take; the picture goes through host memory.
    fn fill_upload(&mut self, w: u32, h: u32) -> Option<PixelFormat> {
        let f = &self.frame;
        let pix = f.pix();
        let format = match pix {
            av::Pix::Yuv420p | av::Pix::Yuv422p | av::Pix::Nv12 => PixelFormat::Nv12,
            av::Pix::Yuv420p10 | av::Pix::P010 => PixelFormat::P010,
            av::Pix::Device | av::Pix::Other(_) => return None,
        };
        let (planes, need) = pack_planes(format, w, h, 64);
        let shapes = plane_shapes(format, w, h);
        let need = usize::try_from(need).ok()?;
        if self.upload.len() < need {
            self.upload.resize(need, 0);
        }
        let dst = &mut self.upload[..need];
        let ok = match pix {
            av::Pix::Yuv420p | av::Pix::Yuv422p => {
                let (y, c) = (planes.first()?, planes.get(1)?);
                let ((yrow, yrows), (crow, crows)) = (*shapes.first()?, *shapes.get(1)?);
                let (yrow, yrows, crows) = (yrow as usize, yrows as usize, crows as usize);
                let n = crow as usize / 2;
                // the luma is uploaded from the frame (`place_in_region`)
                let luma = y.offset == 0 && f.plane(0, yrows, yrow).is_some();
                let cd = dst.get_mut(c.offset as usize..)?;
                let chroma = if pix == av::Pix::Yuv420p {
                    convert::interleave(
                        cd,
                        c.stride as usize,
                        crows,
                        n,
                        |r| f.row(1, r, n),
                        |r| f.row(2, r, n),
                    )
                } else {
                    // 4:2:2: each plane to 4:2:0 first
                    let mut uv = [vec![0u8; n * crows], vec![0u8; n * crows]];
                    let halved = uv.iter_mut().zip([1, 2]).all(|(p, k)| {
                        convert::chroma_422_to_420(p, n, crows, h as usize, n, |r| f.row(k, r, n))
                    });
                    halved
                        && convert::interleave(
                            cd,
                            c.stride as usize,
                            crows,
                            n,
                            |r| uv[0].get(r * n..(r + 1) * n),
                            |r| uv[1].get(r * n..(r + 1) * n),
                        )
                };
                luma && chroma
            }
            _ => write_picture(dst, f, pix, &planes, &shapes, h),
        };
        self.upload_luma_in_frame = matches!(pix, av::Pix::Yuv420p | av::Pix::Yuv422p);
        ok.then_some(format)
    }

    /// NVDEC: copies the picture in `self.frame` into a free slot of stream `i`'s pool in
    /// the parent's region, on the card. Returns the pool, the slot (taken) and the planes.
    fn place_in_region(
        &mut self,
        i: usize,
        format: PixelFormat,
        w: u32,
        h: u32,
        host: bool,
    ) -> Option<(u32, u16, Vec<tb_media::Plane>)> {
        // rows aligned to 64 bytes: the parent's kernels need offsets and pitches that are
        // multiples of 4
        let (planes, need) = pack_planes(format, w, h, 64);
        let fits =
            |p: &DevicePool| matches!(p.mem, DeviceMem::Region { .. }) && p.slot_size >= need;
        let now = Instant::now();
        if self.streams[i].device_retry.is_some_and(|t| now < t) {
            return None;
        }
        let grow = self.streams[i].device_grow.is_some_and(|(t, _)| now >= t);
        if grow || !self.streams[i].dpool.as_ref().is_some_and(fits) {
            let grown = match (grow, self.streams[i].device_grow) {
                (true, Some((_, n))) => n + 1,
                _ => 0,
            };
            self.streams[i].device_grow = None;
            self.retire_device(i);
            let slots = self.cfg.device_slots;
            let Some((g, _)) = self.request_pool(i, PoolClass::Device, need, slots) else {
                // the region is still full of the pictures of the pool before: asked again
                // when the parent has had time to show them
                self.streams[i].device_retry = Some(now + DEVICE_RETRY);
                self.error(
                    4,
                    "device pool denied: pictures go through host memory for now",
                );
                return None;
            };
            self.streams[i].device_retry = None;
            let PoolMemory::Cuda {
                handle,
                region_len,
                offset,
            } = g.memory
            else {
                exit(EXIT_PROTOCOL)
            };
            if g.slot_size < need {
                exit(EXIT_PROTOCOL);
            }
            // The region the grant names: opened once, and kept open while a pool is in it
            // (one that no pool is in any more is closed here: the parent gives a region
            // back only when no pool and no picture of it is left).
            self.regions.retain(|r| Rc::strong_count(r) > 1);
            let region = match self.regions.iter().find(|r| r.is(&handle, region_len)) {
                Some(r) => Rc::clone(r),
                None => {
                    let opened = self
                        .hw
                        .as_ref()
                        .ok_or_else(|| "no device".to_owned())
                        .and_then(|hw| av::CudaRegion::open(hw, &handle, region_len));
                    match opened {
                        Ok(r) => {
                            let r = Rc::new(r);
                            self.regions.push(Rc::clone(&r));
                            r
                        }
                        Err(e) => {
                            self.send(&FromWorker::RetirePool { pool: g.pool });
                            self.streams[i].no_device = true;
                            let t = format!("device region: {e}: pictures go through host memory");
                            self.error(4, &t);
                            return None;
                        }
                    }
                }
            };
            // Fewer slots than the region holds when it is empty: pictures of the pool before
            // were in the way. Asked anew later, a few times at most (each new pool starts
            // beside what is left of the one before it).
            let room = u16::try_from(region_len / g.slot_size.max(1)).unwrap_or(u16::MAX);
            if g.slots < slots.min(room) && grown < DEVICE_GROWS {
                self.streams[i].device_grow = Some((now + DEVICE_RETRY * 2, grown));
            }
            self.streams[i].dpool = Some(DevicePool {
                id: g.pool,
                slot_size: g.slot_size,
                free: vec![true; usize::from(g.slots)],
                mem: DeviceMem::Region {
                    base: offset,
                    region,
                },
            });
        }
        let pool = self.streams[i].dpool.as_mut()?;
        let DeviceMem::Region { base, region } = &pool.mem else {
            return None;
        };
        let (base, region) = (*base, Rc::clone(region));
        // A pool with every slot taken holds the pictures the parent has yet to show: the
        // decoder is that far ahead, and waits for the parent to give one back (as for a
        // slot in host memory). Only when none comes does the host path take the picture:
        // that is a download from the card for a picture decoded there, and a copy and an
        // upload on the parent's one video thread for every one.
        let k = self.acquire_device(i)?;
        let pool = self.streams[i].dpool.as_mut()?;
        let slot = u16::try_from(k).ok()?;
        let at = base + u64::from(slot) * pool.slot_size;
        let shapes = plane_shapes(format, w, h);
        let written = if host {
            let luma = match (self.upload_luma_in_frame, shapes.first()) {
                (true, Some(&(row, rows))) => self.frame.plane(0, rows as usize, row as usize),
                _ => None,
            };
            (luma.is_some() || !self.upload_luma_in_frame)
                && region.upload(&self.upload, luma, at, &planes, &shapes)
        } else {
            region.write(&self.frame, at, &planes, &shapes)
        };
        if !written {
            self.stats.decode_errors += 1;
            return None;
        }
        *pool.free.get_mut(k)? = false;
        Some((pool.id, slot, planes))
    }

    /// VA-API: the surface of the picture in `self.frame` as a slot of stream `i`'s pool of
    /// surfaces, bound if it is new. Returns the pool, the slot (taken, with a reference to
    /// the frame held for it) and the planes.
    fn place_surface(
        &mut self,
        i: usize,
        pix: av::Pix,
    ) -> Option<(u32, u16, Vec<tb_media::Plane>)> {
        let id = self.frame.va_surface()?;
        // a frame of another frames context than the pool's: the decoder was configured
        // again (another size), its surfaces are new ones
        let stale = |p: &DevicePool| match &p.mem {
            DeviceMem::Surfaces { ctx, .. } => !ctx.owns(&self.frame),
            DeviceMem::Region { .. } => true,
        };
        if self.streams[i].dpool.as_ref().is_some_and(stale) {
            self.retire_device(i);
        }
        // before the export: is there a slot for this surface at all?
        let mut renew = false;
        if let Some(DevicePool {
            free,
            mem: DeviceMem::Surfaces { ids, misses, .. },
            ..
        }) = &mut self.streams[i].dpool
        {
            match ids.iter().position(|s| *s == id) {
                Some(k) if !free.get(k).copied().unwrap_or(false) => return None,
                Some(_) => *misses = 0,
                None if ids.len() >= free.len() => {
                    // Every slot is bound, to other surfaces. A slot is bound once, so the
                    // pool cannot take this one. If that goes on while the parent holds
                    // nothing (the decoder has moved on to other surfaces, as after a long
                    // time with every slot held), a new pool starts with the surfaces in
                    // use now.
                    *misses += 1;
                    if *misses < free.len() || !free.iter().all(|f| *f) {
                        return None;
                    }
                    renew = true;
                }
                None => {}
            }
        }
        if renew {
            self.retire_device(i);
        }
        // the export waits for the decoder to finish the picture
        let Ok(map) = self.frame.map_drm() else {
            self.stats.decode_errors += 1;
            return None;
        };
        let plane = |(offset, pitch): (u64, u64)| {
            let p = tb_media::Plane {
                offset: u32::try_from(offset).ok()?,
                stride: u32::try_from(pitch).ok()?,
            };
            (p.offset.is_multiple_of(4) && p.stride.is_multiple_of(4)).then_some(p)
        };
        let layout = map.layout(pix).and_then(|l| {
            let planes = vec![plane(l.planes[0])?, plane(l.planes[1])?];
            (l.size > 0).then_some((l.fd, l.size, planes))
        });
        let Some((fd, size, planes)) = layout else {
            self.retire_device(i);
            self.streams[i].no_device = true;
            self.error(
                4,
                "decoder surfaces are not linear two-plane buffers: pictures go through host memory",
            );
            return None;
        };
        if self.streams[i].dpool.is_none() {
            let slots = self.cfg.device_slots;
            // (the parent wants slot sizes that are multiples of 4)
            let ask = size.div_ceil(4) * 4;
            let Some((g, _)) = self.request_pool(i, PoolClass::Device, ask, slots) else {
                self.streams[i].no_device = true;
                self.error(4, "device pool denied: pictures go through host memory");
                return None;
            };
            if g.memory != PoolMemory::Surfaces {
                exit(EXIT_PROTOCOL);
            }
            let Some(ctx) = self.frame.frames_ref() else {
                exit(EXIT_OOM)
            };
            let held = (0..g.slots)
                .map(|_| av::Frame::new().unwrap_or_else(|_| exit(EXIT_OOM)))
                .collect();
            self.streams[i].dpool = Some(DevicePool {
                id: g.pool,
                slot_size: g.slot_size,
                free: vec![true; usize::from(g.slots)],
                mem: DeviceMem::Surfaces {
                    ctx,
                    ids: Vec::new(),
                    misses: 0,
                    held,
                },
            });
        }
        let pool = self.streams[i].dpool.as_mut()?;
        let pool_id = pool.id;
        let DeviceMem::Surfaces { ids, held, .. } = &mut pool.mem else {
            return None;
        };
        if size > pool.slot_size {
            return None;
        }
        let k = match ids.iter().position(|s| *s == id) {
            Some(k) => k,
            None if ids.len() < pool.free.len() => {
                // a surface seen for the first time: the next slot is bound to it
                let k = ids.len();
                self.chan.send_with(
                    &FromWorker::SurfaceBind {
                        pool: pool_id,
                        slot: u16::try_from(k).ok()?,
                        len: size,
                    },
                    Some(fd),
                );
                ids.push(id);
                k
            }
            None => return None,
        };
        if !pool.free.get(k).copied().unwrap_or(false) {
            return None;
        }
        // the surface is the worker's until the parent gives the slot back
        match held.get_mut(k)?.ref_from(&self.frame) {
            Ok(()) => {}
            Err(e) if e.0 == av::ENOMEM => exit(EXIT_OOM),
            Err(_) => return None,
        }
        *pool.free.get_mut(k)? = false;
        Some((pool_id, u16::try_from(k).ok()?, planes))
    }

    fn take_grant(&mut self, i: usize, g: PoolGrant, fd: Option<OwnedFd>) -> bool {
        let bytes = g.slot_size.checked_mul(u64::from(g.slots));
        let (Some(fd), Some(bytes)) = (fd, bytes) else {
            exit(EXIT_PROTOCOL)
        };
        if tb_sandbox::shm::check(fd.as_fd(), bytes).is_err() {
            exit(EXIT_PROTOCOL);
        }
        let Ok(len) = usize::try_from(bytes) else {
            exit(EXIT_PROTOCOL)
        };
        let map = match Mapping::map(&fd, len, true) {
            Ok(m) => m,
            Err(rustix::io::Errno::NOMEM) => exit(EXIT_OOM),
            Err(_) => exit(EXIT_PROTOCOL),
        };
        self.streams[i].pool = Some(Pool {
            id: g.pool,
            map,
            slot_size: g.slot_size,
            free: vec![true; usize::from(g.slots)],
        });
        true
    }

    /// A free slot of stream `i`'s pool, waiting up to `slot_wait_ms` for a release.
    fn acquire(&mut self, i: usize) -> Option<u16> {
        let find = |s: &Stream| s.pool.as_ref().and_then(|p| p.free.iter().position(|f| *f));
        if let Some(k) = find(&self.streams[i]) {
            return u16::try_from(k).ok();
        }
        let until = Instant::now() + Duration::from_millis(u64::from(self.cfg.slot_wait_ms));
        loop {
            match self.wait_aside(until) {
                Some((ToWorker::Release { .. }, _)) => {
                    if let Some(k) = find(&self.streams[i]) {
                        return u16::try_from(k).ok();
                    }
                }
                None => return None,
                Some(_) => exit(EXIT_PROTOCOL),
            }
        }
    }

    /// A free slot of stream `i`'s device pool, waiting for a release: [`DEVICE_SLOT_WAIT`],
    /// or not at all for a parent that set `slot_wait_ms` to 0.
    fn acquire_device(&mut self, i: usize) -> Option<usize> {
        let find = |s: &Stream| {
            s.dpool
                .as_ref()
                .and_then(|p| p.free.iter().position(|f| *f))
        };
        if let Some(k) = find(&self.streams[i]) {
            return Some(k);
        }
        if self.cfg.slot_wait_ms == 0 {
            return None;
        }
        let until = Instant::now() + DEVICE_SLOT_WAIT;
        loop {
            match self.wait_aside(until) {
                Some((ToWorker::Release { .. }, _)) => {
                    if let Some(k) = find(&self.streams[i]) {
                        return Some(k);
                    }
                }
                None => return None,
                Some(_) => exit(EXIT_PROTOCOL),
            }
        }
    }

    /// The picture as decoded (`f`, in host memory), and where: what the parent's admission
    /// control learns the input's real cost from.
    fn source_of(&self, i: usize, f: &av::Frame, on_device: bool) -> SourcePicture {
        let s = &self.streams[i];
        let (width, height) = f.size();
        SourcePicture {
            width,
            height,
            interlaced: f.interlace().0,
            ten_bit: matches!(f.pix(), av::Pix::Yuv420p10 | av::Pix::P010),
            frame_rate: s
                .dec
                .as_ref()
                .and_then(av::Decoder::frame_rate)
                .and_then(|(n, d)| Rational::new(n, d).ok())
                .or(s.info.video.frame_rate),
            decoded_on: if on_device {
                DecodeOn::Device
            } else {
                DecodeOn::Host
            },
        }
    }

    fn emit_video(&mut self, i: usize) {
        if self.emit_device(i) {
            return;
        }
        if let OutputSpec::Video(spec) = self.streams[i].output {
            self.emit_converted(i, spec);
            return;
        }
        let on_device = self.frame.pix() == av::Pix::Device;
        if on_device && self.frame.transfer_to(&mut self.sw).is_err() {
            self.stats.decode_errors += 1;
            return;
        }
        let f = if on_device { &self.sw } else { &self.frame };
        let source = self.source_of(i, f, on_device);
        let pix = f.pix();
        let (w, h) = f.size();
        let format = match pix {
            av::Pix::Yuv420p | av::Pix::Yuv422p => PixelFormat::Yuv420p,
            av::Pix::Nv12 => PixelFormat::Nv12,
            av::Pix::Yuv420p10 | av::Pix::P010 => PixelFormat::P010,
            av::Pix::Device | av::Pix::Other(_) => {
                self.stats.unsupported_frames += 1;
                let t = format!("unsupported pixel format {pix:?}");
                self.error(1, &t);
                return;
            }
        };
        if w == 0 || h == 0 || w > 16384 || h > 16384 {
            self.stats.unsupported_frames += 1;
            return;
        }
        let (planes, need) = pack_planes(format, w, h, 64);
        let slots = self.cfg.video_slots;
        if need > self.cfg.max_frame_bytes || !self.ensure_pool(i, need, need, slots) {
            self.stats.dropped_no_slot += 1;
            return;
        }
        let Some(slot) = self.acquire(i) else {
            self.stats.dropped_no_slot += 1;
            return;
        };
        // borrow the frame again (ensure_pool and acquire took `self` mutably)
        let f = if on_device { &self.sw } else { &self.frame };
        let s = &mut self.streams[i];
        let Some(pool) = s.pool.as_mut() else { return };
        let off = usize::from(slot) * pool.slot_size as usize;
        let Some(dst) = pool.map.slice_mut(off, need as usize) else {
            return;
        };
        let shapes = plane_shapes(format, w, h);
        let ok = write_picture(dst, f, pix, &planes, &shapes, h);
        if !ok {
            self.stats.unsupported_frames += 1;
            return;
        }
        let desc = picture_desc(s.info.index, f, format, (w, h), planes, source);
        let pool_id = pool.id;
        if let Some(fr) = pool.free.get_mut(usize::from(slot)) {
            *fr = false;
        }
        self.stats.frames += 1;
        self.send(&FromWorker::Video(VideoOut {
            pool: pool_id,
            slot,
            desc,
        }));
    }

    fn emit_audio(&mut self, i: usize) {
        if let OutputSpec::Audio(spec) = self.streams[i].output {
            self.emit_resampled(i, spec, false);
            return;
        }
        let (n, rate, ch) = self.frame.audio();
        let kind = match self.frame.smp() {
            av::Smp::Fltp => Some((convert::Sample::F32, false)),
            av::Smp::Flt => Some((convert::Sample::F32, true)),
            av::Smp::S16(p) => Some((convert::Sample::S16, !p)),
            av::Smp::S32(p) => Some((convert::Sample::S32, !p)),
            av::Smp::Dbl(p) => Some((convert::Sample::F64, !p)),
            av::Smp::Other(_) => None,
        };
        let (Some((kind, packed)), Ok(ch8)) = (kind, u8::try_from(ch)) else {
            self.stats.unsupported_frames += 1;
            return;
        };
        if n == 0 || ch == 0 || ch > 8 || !(1000..=384_000).contains(&rate) {
            self.stats.unsupported_frames += 1;
            return;
        }
        let pts = self.frame.pts();
        let need = audio_bytes(ch8, n);
        let ask = audio_bytes(ch8, n.max(2048));
        let slots = self.cfg.audio_slots;
        if !self.ensure_pool(i, need, ask, slots) {
            self.stats.dropped_no_slot += 1;
            return;
        }
        let Some(slot) = self.acquire(i) else {
            self.stats.dropped_no_slot += 1;
            return;
        };
        let f = &self.frame;
        let s = &mut self.streams[i];
        let Some(pool) = s.pool.as_mut() else { return };
        let off = usize::from(slot) * pool.slot_size as usize;
        let Some(dst) = pool.map.slice_mut(off, need as usize) else {
            return;
        };
        let (chu, nu) = (ch as usize, n as usize);
        let plane_bytes = if packed {
            nu * chu * kind.size()
        } else {
            nu * kind.size()
        };
        let ok = convert::audio_to_f32_planar(dst, chu, nu, kind, packed, |c| {
            f.audio_plane(c, plane_bytes)
        });
        if !ok {
            self.stats.unsupported_frames += 1;
            return;
        }
        let pool_id = pool.id;
        if let Some(fr) = pool.free.get_mut(usize::from(slot)) {
            *fr = false;
        }
        let stream = s.info.index;
        self.stats.frames += 1;
        self.send(&FromWorker::Audio(AudioOut {
            pool: pool_id,
            slot,
            desc: AudioFrameDesc {
                stream,
                pts,
                sample_rate: rate,
                channels: ch8,
                samples: n,
            },
        }));
    }

    /// Linear PCM, signed 16-bit little-endian interleaved: no libav.
    fn pcm(&mut self, i: usize, bytes: &[u8], pts: Option<i64>) {
        let (Some(rate), Some(ch)) = (
            self.streams[i].info.audio.sample_rate,
            self.streams[i].info.audio.channels,
        ) else {
            return;
        };
        let n = (bytes.len() / (2 * usize::from(ch.max(1)))) as u32;
        if n == 0 {
            return;
        }
        let need = audio_bytes(ch, n);
        if !self.ensure_pool(i, need, audio_bytes(ch, n.max(2048)), self.cfg.audio_slots) {
            self.stats.dropped_no_slot += 1;
            return;
        }
        let Some(slot) = self.acquire(i) else {
            self.stats.dropped_no_slot += 1;
            return;
        };
        let s = &mut self.streams[i];
        let Some(pool) = s.pool.as_mut() else { return };
        let off = usize::from(slot) * pool.slot_size as usize;
        let Some(dst) = pool.map.slice_mut(off, need as usize) else {
            return;
        };
        if !convert::audio_to_f32_planar(
            dst,
            usize::from(ch),
            n as usize,
            convert::Sample::S16,
            true,
            |_| Some(bytes),
        ) {
            return;
        }
        let pool_id = pool.id;
        if let Some(fr) = pool.free.get_mut(usize::from(slot)) {
            *fr = false;
        }
        let stream = s.info.index;
        self.stats.frames += 1;
        self.send(&FromWorker::Audio(AudioOut {
            pool: pool_id,
            slot,
            desc: AudioFrameDesc {
                stream,
                pts,
                sample_rate: rate,
                channels: ch,
                samples: n,
            },
        }));
    }

    /// Converted video: libswscale (Lanczos) to planar 4:2:0 of the target size, rows without
    /// padding, BT.709 from 720 lines up and BT.601 below, limited range; letterboxed or
    /// pillarboxed with black, or stretched; bob deinterlacing (each field to the full height,
    /// two pictures) of pictures flagged interlaced when asked.
    fn emit_converted(&mut self, i: usize, spec: VideoSpec) {
        let on_device = self.frame.pix() == av::Pix::Device;
        if on_device && self.frame.transfer_to(&mut self.sw).is_err() {
            self.stats.decode_errors += 1;
            return;
        }
        // the picture is taken out of `self` for the loop below, which needs `self` mutably
        let blank = match av::Frame::new() {
            Ok(f) => f,
            Err(_) => exit(EXIT_OOM),
        };
        let f = std::mem::replace(
            if on_device {
                &mut self.sw
            } else {
                &mut self.frame
            },
            blank,
        );
        let source = self.source_of(i, &f, on_device);
        self.convert_picture(i, spec, &f, source);
        *(if on_device {
            &mut self.sw
        } else {
            &mut self.frame
        }) = f;
    }

    fn convert_picture(&mut self, i: usize, spec: VideoSpec, f: &av::Frame, source: SourcePicture) {
        let (w, h) = f.size();
        if w < 2 || h < 2 || w > 16384 || h > 16384 {
            self.stats.unsupported_frames += 1;
            return;
        }
        let (interlaced, tff) = f.interlace();
        let bob = spec.deinterlace == Deinterlace::Bob && interlaced && h % 4 == 0;
        let fields: &[Option<usize>] = match (bob, tff) {
            (false, _) => &[None],
            (true, true) => &[Some(0), Some(1)],
            (true, false) => &[Some(1), Some(0)],
        };
        let src_h = if bob { h / 2 } else { h };
        let (tw, th) = (spec.width, spec.height);
        // the source's display aspect, and the rectangle it fills
        let (sn, sd) = f.sar().unwrap_or((1, 1));
        let src_dar = f64::from(w) * f64::from(sn) / (f64::from(h) * f64::from(sd));
        let tgt_dar = f64::from(spec.display_aspect.num()) / f64::from(spec.display_aspect.den());
        let even = |x: f64, max: u32| ((x / 2.0).round() as u32 * 2).clamp(2, max);
        let (rw, rh) = match spec.aspect {
            Aspect::Stretch => (tw, th),
            Aspect::Fit if src_dar > tgt_dar => (tw, even(f64::from(th) * tgt_dar / src_dar, th)),
            Aspect::Fit => (even(f64::from(tw) * src_dar / tgt_dar, tw), th),
        };
        let (x0, y0) = (((tw - rw) / 4 * 2) as usize, ((th - rh) / 4 * 2) as usize);
        let src_m = match f.matrix() {
            0 if h >= 720 => 1,
            0 => 2,
            m => m,
        };
        let dst_m = if th >= 720 { 1 } else { 2 };
        let key = (
            w as i32,
            src_h as i32,
            f.raw_format(),
            av::sws_cs(src_m),
            f.full_range() == Some(true),
            rw as i32,
            rh as i32,
            av::sws_cs(dst_m),
        );
        if self.streams[i].scaler.as_ref().is_none_or(|s| s.key != key) {
            self.streams[i].scaler = av::Scaler::new(key);
        }
        if self.streams[i].scaler.is_none() {
            self.stats.unsupported_frames += 1;
            self.error(1, "libswscale cannot convert this pixel format");
            return;
        }
        let (tw_u, th_u) = (tw as usize, th as usize);
        let need = (tw_u * th_u * 3 / 2) as u64;
        if !self.ensure_pool(i, need, need, self.cfg.video_slots) {
            self.stats.dropped_no_slot += 1;
            return;
        }
        let pts0 = f.pts();
        // the second field half a picture later: from the frame's duration, else the rate
        let half = f.duration().map(|d| d / 2).or_else(|| {
            let r = self.streams[i].info.video.frame_rate?;
            let tb = self.streams[i].info.time_base;
            Some(Rational::new(r.den(), r.num()).ok()?.rescale(1, tb) / 2)
        });
        let cc = {
            let mut cc = f.a53_cc();
            cc.truncate(tb_decoder_proto::wire::MAX_CC / 3 * 3);
            cc.truncate(cc.len() / 3 * 3);
            cc
        };
        let corrupt = f.corrupt();
        let (planes, _) = pack_planes(PixelFormat::Yuv420p, tw, th, 1);
        let sar = Rational::new(
            spec.display_aspect.num() * th,
            spec.display_aspect.den() * tw,
        )
        .ok();
        for (k, field) in fields.iter().enumerate() {
            let Some(slot) = self.acquire(i) else {
                self.stats.dropped_no_slot += 1;
                continue;
            };
            let s = &mut self.streams[i];
            let (Some(pool), Some(scaler)) = (s.pool.as_mut(), s.scaler.as_mut()) else {
                return;
            };
            let off = usize::from(slot) * pool.slot_size as usize;
            let Some(dst) = pool.map.slice_mut(off, need as usize) else {
                return;
            };
            let (y, c) = dst.split_at_mut(tw_u * th_u);
            let (u, v) = c.split_at_mut(tw_u * th_u / 4);
            if (rw, rh) != (tw, th) {
                y.fill(16);
                u.fill(128);
                v.fill(128);
            }
            let cs = tw_u / 2;
            let yo = y0 * tw_u + x0;
            let co = (y0 / 2) * cs + x0 / 2;
            let ok = match (y.get_mut(yo..), u.get_mut(co..), v.get_mut(co..)) {
                (Some(y), Some(u), Some(v)) => scaler.scale(
                    f,
                    *field,
                    av::Dst {
                        planes: [y, u, v],
                        strides: [tw_u, cs, cs],
                    },
                ),
                _ => false,
            };
            if !ok {
                self.stats.unsupported_frames += 1;
                return;
            }
            let pool_id = pool.id;
            if let Some(fr) = pool.free.get_mut(usize::from(slot)) {
                *fr = false;
            }
            let desc = VideoFrameDesc {
                stream: s.info.index,
                pts: if k == 0 {
                    pts0
                } else {
                    pts0.zip(half).map(|(p, d)| p + d)
                },
                width: tw,
                height: th,
                format: PixelFormat::Yuv420p,
                planes: planes.clone(),
                interlaced: interlaced && !bob,
                top_field_first: interlaced && !bob && tff,
                matrix: spec.matrix(),
                range: Range::Limited,
                sample_aspect: sar,
                cc_data: if k == 0 { cc.clone() } else { Vec::new() },
                corrupt,
                active: Some((rw, rh)),
                source,
            };
            self.stats.frames += 1;
            self.send(&FromWorker::Video(VideoOut {
                pool: pool_id,
                slot,
                desc,
            }));
        }
    }

    /// Resampled audio: libswresample to 48 kHz f32 planar, mono, stereo or 5.1 in A/52 order
    /// (L, C, R, Ls, Rs, LFE), or (`AudioLayout::Source`) whichever of those the frame is: one
    /// channel stays mono, two stay stereo, more become 5.1; `AudioLayout::SourceWide` keeps
    /// seven channels or more as 7.1 (L, C, R, Ls, Rs, Lrs, Rrs, LFE). `flush`: what the
    /// resampler still holds (at the session's end).
    fn emit_resampled(&mut self, i: usize, spec: AudioSpec, flush: bool) {
        // libav's native order of the mask's bits: FC; FL FR; FL FR FC LFE SL SR (A/52 wants
        // L C R Ls Rs LFE)
        const MONO: (u64, &[usize]) = (0x4, &[0]);
        const STEREO: (u64, &[usize]) = (0x3, &[0, 1]);
        const FIVE_ONE: (u64, &[usize]) = (0x60f, &[0, 2, 1, 4, 5, 3]);
        // FL FR FC LFE BL BR SL SR; the encoder's 7.1 is L C R Ls Rs Lrs Rrs LFE, with the
        // side pair as Ls/Rs and the back pair as Lrs/Rrs
        const SEVEN_ONE: (u64, &[usize]) = (0x63f, &[0, 2, 1, 6, 7, 4, 5, 3]);
        let (mask, order): (u64, &'static [usize]) = match spec.layout {
            AudioLayout::Stereo => STEREO,
            AudioLayout::Mono => MONO,
            AudioLayout::Surround51 => FIVE_ONE,
            AudioLayout::Source | AudioLayout::SourceWide if flush => {
                self.streams[i].source_target.unwrap_or(STEREO)
            }
            AudioLayout::Source | AudioLayout::SourceWide => {
                let wide = spec.layout == AudioLayout::SourceWide;
                let t = match self.frame.audio().2 {
                    1 => MONO,
                    2 => STEREO,
                    n if wide && n >= 7 => SEVEN_ONE,
                    _ => FIVE_ONE,
                };
                self.streams[i].source_target = Some(t);
                t
            }
        };
        let tb = self.streams[i].info.time_base;
        let r48 = match Rational::new(1, RESAMPLED_RATE) {
            Ok(r) => r,
            Err(_) => return,
        };
        let s = &mut self.streams[i];
        if !flush {
            if s.resampler.as_ref().is_none_or(|r| !r.fits(&self.frame)) {
                s.resampler = av::Resampler::new(&self.frame, mask, RESAMPLED_RATE as i32);
            }
            if let Some(p) = self.frame.pts()
                && let Some(r) = s.resampler.as_ref()
            {
                s.next48 = Some(tb.rescale(p, r48) - r.delay(i64::from(RESAMPLED_RATE)));
            }
        }
        let Some(r) = s.resampler.as_mut() else {
            if !flush {
                self.stats.unsupported_frames += 1;
            }
            return;
        };
        let planes: Vec<Vec<f32>> = match r.convert(if flush { None } else { Some(&self.frame) }) {
            Ok(p) => order.iter().filter_map(|&c| p.get(c).cloned()).collect(),
            Err(e) if e.0 == av::ENOMEM => exit(EXIT_OOM),
            Err(_) => {
                self.stats.decode_errors += 1;
                return;
            }
        };
        let n = planes.first().map_or(0, Vec::len);
        if n == 0 || planes.len() != order.len() {
            return;
        }
        let pts48 = s.next48;
        s.next48 = pts48.map(|p| p + n as i64);
        let pts = pts48.map(|p| r48.rescale(p, tb));
        let ch = order.len() as u8;
        let n32 = n as u32;
        let need = audio_bytes(ch, n32);
        if !self.ensure_pool(
            i,
            need,
            audio_bytes(ch, n32.max(2048)),
            self.cfg.audio_slots,
        ) {
            self.stats.dropped_no_slot += 1;
            return;
        }
        let Some(slot) = self.acquire(i) else {
            self.stats.dropped_no_slot += 1;
            return;
        };
        let s = &mut self.streams[i];
        let Some(pool) = s.pool.as_mut() else { return };
        let off = usize::from(slot) * pool.slot_size as usize;
        let Some(dst) = pool.map.slice_mut(off, need as usize) else {
            return;
        };
        for (c, plane) in planes.iter().enumerate() {
            for (j, v) in plane.iter().enumerate() {
                let o = (c * n + j) * 4;
                if let Some(d) = dst.get_mut(o..o + 4) {
                    d.copy_from_slice(&v.to_le_bytes());
                }
            }
        }
        let pool_id = pool.id;
        if let Some(fr) = pool.free.get_mut(usize::from(slot)) {
            *fr = false;
        }
        let stream = s.info.index;
        self.stats.frames += 1;
        self.send(&FromWorker::Audio(AudioOut {
            pool: pool_id,
            slot,
            desc: AudioFrameDesc {
                stream,
                pts,
                sample_rate: RESAMPLED_RATE,
                channels: ch,
                samples: n32,
            },
        }));
    }

    fn handle_end(&mut self) {
        for i in 0..self.streams.len() {
            if self.streams[i].dec.is_none() {
                continue;
            }
            // what the parser still holds, then the decoder's own delay
            let mut units = Vec::new();
            {
                let s = &mut self.streams[i];
                if let (Some(parser), Some(dec)) = (s.parser.as_mut(), s.dec.as_mut()) {
                    let _ =
                        parser.parse(dec, &[], (None, None), s.last_dur, |u| units.push(u.packet));
                }
            }
            for u in units {
                self.send_unit(i, Some(&u));
            }
            self.send_unit(i, None);
            if let OutputSpec::Audio(spec) = self.streams[i].output {
                self.emit_resampled(i, spec, true);
            }
            let s = &mut self.streams[i];
            s.resampler = None;
            s.next48 = None;
            s.next_pts = None;
            if let Some(d) = s.dec.as_mut() {
                d.flush();
            }
            // (for the next session)
            s.fresh_parser();
        }
        self.send(&FromWorker::Ended);
    }
}

/// The descriptor of a picture as decoded: `f` carries its time, flags, color and captions
/// (for a device frame too), `format`, `size` and `planes` say where its pixels are.
fn picture_desc(
    stream: StreamIndex,
    f: &av::Frame,
    format: PixelFormat,
    (width, height): (u32, u32),
    planes: Vec<tb_media::Plane>,
    source: SourcePicture,
) -> VideoFrameDesc {
    let (interlaced, tff) = f.interlace();
    VideoFrameDesc {
        stream,
        pts: f.pts(),
        width,
        height,
        format,
        planes,
        interlaced,
        top_field_first: interlaced && tff,
        matrix: match f.matrix() {
            1 => Matrix::Bt709,
            2 => Matrix::Bt601,
            3 => Matrix::Bt2020,
            _ => Matrix::Unspecified,
        },
        range: match f.full_range() {
            Some(true) => Range::Full,
            Some(false) => Range::Limited,
            None => Range::Unspecified,
        },
        sample_aspect: f.sar().and_then(|(n, d)| Rational::new(n, d).ok()),
        cc_data: {
            let mut cc = f.a53_cc();
            cc.truncate(tb_decoder_proto::wire::MAX_CC / 3 * 3);
            cc.truncate(cc.len() / 3 * 3);
            cc
        },
        corrupt: f.corrupt(),
        active: None,
        source,
    }
}

/// Copies or converts the picture in `f` into `dst` laid out as `planes`.
fn write_picture(
    dst: &mut [u8],
    f: &av::Frame,
    pix: av::Pix,
    planes: &[tb_media::Plane],
    shapes: &[(u64, u64)],
    h: u32,
) -> bool {
    let plane = |k: usize| {
        let p = planes.get(k)?;
        let (row, rows) = *shapes.get(k)?;
        Some((
            p.offset as usize,
            p.stride as usize,
            row as usize,
            rows as usize,
        ))
    };
    let mut ok = true;
    match pix {
        av::Pix::Yuv420p | av::Pix::Nv12 | av::Pix::P010 => {
            for k in 0..planes.len() {
                let Some((off, stride, row, rows)) = plane(k) else {
                    return false;
                };
                let Some(d) = dst.get_mut(off..) else {
                    return false;
                };
                ok &= convert::copy_plane(d, stride, rows, row, |r| f.row(k, r, row));
            }
        }
        av::Pix::Yuv422p => {
            let Some((off, stride, row, rows)) = plane(0) else {
                return false;
            };
            let Some(d) = dst.get_mut(off..) else {
                return false;
            };
            ok &= convert::copy_plane(d, stride, rows, row, |r| f.row(0, r, row));
            for k in 1..3 {
                let Some((off, stride, row, rows)) = plane(k) else {
                    return false;
                };
                let Some(d) = dst.get_mut(off..) else {
                    return false;
                };
                ok &= convert::chroma_422_to_420(d, stride, rows, h as usize, row, |r| {
                    f.row(k, r, row)
                });
            }
        }
        av::Pix::Yuv420p10 => {
            let Some((off, stride, row, rows)) = plane(0) else {
                return false;
            };
            let Some(d) = dst.get_mut(off..) else {
                return false;
            };
            let n = row / 2;
            ok &= convert::luma_10_to_p010(d, stride, rows, n, |r| f.row(0, r, 2 * n));
            let Some((off, stride, row, rows)) = plane(1) else {
                return false;
            };
            let Some(d) = dst.get_mut(off..) else {
                return false;
            };
            let n = row / 4;
            ok &= convert::chroma_10_to_p010(
                d,
                stride,
                rows,
                n,
                |r| f.row(1, r, 2 * n),
                |r| f.row(2, r, 2 * n),
            );
        }
        av::Pix::Device | av::Pix::Other(_) => return false,
    }
    ok
}

fn placeholder() -> Stream {
    Stream {
        output: OutputSpec::Native,
        decode: DecodeOn::Host,
        device_frames: false,
        dpool: None,
        no_device: true,
        device_retry: None,
        device_grow: None,
        info: StreamInfo {
            index: StreamIndex(u16::MAX),
            codec: CodecId::Text,
            time_base: Rational::MILLIS,
            extradata: vec![],
            video: Default::default(),
            audio: Default::default(),
            language: None,
        },
        state: StreamState::Refused(Refusal::NotAllowed),
        dec: None,
        parser: None,
        pending_mpa: false,
        scaler: None,
        resampler: None,
        source_target: None,
        next48: None,
        last_dur: None,
        next_pts: None,
        pool: None,
        denied: true,
    }
}

fn probe_ops(ops: &[tb_sandbox::probe::Op]) -> Vec<ProbeResult> {
    use tb_sandbox::probe::Op;
    ops.iter()
        .map(|op| ProbeResult {
            op: match op {
                Op::ReadPasswd => ProbeOp::ReadPasswd,
                Op::WriteFile => ProbeOp::WriteFile,
                Op::Socket => ProbeOp::Socket,
                Op::ConnectUnix => ProbeOp::ConnectUnix,
                Op::Exec => ProbeOp::Exec,
                Op::Ptrace => ProbeOp::Ptrace,
                Op::SignalOutside => ProbeOp::SignalOutside,
                Op::Network => ProbeOp::Network,
            },
            errno: tb_sandbox::probe::attempt(*op),
        })
        .collect()
}

/// The answer to `ToWorker::CardCheck`: the hardware device, if the worker opened one,
/// does a little work now ([`av::HwDevice::answers`]). A worker without one has nothing to
/// lose and says yes. [`Fault::CardLost`] says no from the second time on (the tests' device
/// that is lost after the worker was made ready).
fn card_answers(hw: Option<&av::HwDevice>, fault: Fault) -> bool {
    static CHECKS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let first = CHECKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0;
    (first || fault != Fault::CardLost) && hw.is_none_or(av::HwDevice::answers)
}

/// libav's hardware device for `hw`: everything that needs files happens here, before the
/// system-call filter.
fn open_hw(hw: HwDecode) -> Option<av::HwDevice> {
    let kind = match hw {
        HwDecode::Off => None,
        HwDecode::Cuda => {
            // NVDEC's library is loaded by libavcodec when a decoder opens, which is after
            // the system-call filter (no more opening of files): load it now. VA-API's driver
            // is loaded when its device opens, below.
            av::preload(&[
                c"/run/opengl-driver/lib/libnvcuvid.so.1",
                c"libnvcuvid.so.1",
            ]);
            Some(av::HwKind::Cuda)
        }
        HwDecode::Vaapi => Some(av::HwKind::Vaapi),
    };
    kind.and_then(|k| match av::HwDevice::open(k) {
        Ok(d) => {
            eprintln!("tb-avworker: hardware decoder {k:?}");
            Some(d)
        }
        Err(e) => {
            // every picture then says it was decoded on the host, which the parent counts
            eprintln!("tb-avworker: no {k:?} decoder ({}): software decode", e.0);
            None
        }
    })
}

/// The input ring a `Configure` brought, mapped.
fn map_ring(cfg: &Configure, ring_fd: OwnedFd) -> Result<(Mapping, usize), i32> {
    let ring_len = usize::try_from(cfg.input_ring_len).map_err(|_| EXIT_PROTOCOL)?;
    if tb_sandbox::shm::check(ring_fd.as_fd(), cfg.input_ring_len).is_err() {
        return Err(EXIT_PROTOCOL);
    }
    let ring = Mapping::map(&ring_fd, ring_len, false).map_err(|_| EXIT_SETUP)?;
    Ok((ring, ring_len))
}

/// Serves one input until the parent says `Shutdown` (or, by [`exit`], until something ends
/// the session).
fn serve(chan: Chan, cfg: Configure, ring: Mapping, ring_len: usize, hw: Option<av::HwDevice>) {
    let (Ok(frame), Ok(sw)) = (av::Frame::new(), av::Frame::new()) else {
        exit(EXIT_OOM)
    };
    let mut w = Worker {
        chan,
        cfg,
        ring,
        ring_len: ring_len as u64,
        streams: Vec::new(),
        deferred: VecDeque::new(),
        frame,
        sw,
        regions: Vec::new(),
        upload: Vec::new(),
        upload_luma_in_frame: false,
        kept: VecDeque::new(),
        hw,
        stats: WorkerStats::default(),
        packets_seen: 0,
        warned: 0,
    };
    loop {
        let (m, fd) = w.next();
        if fd.is_some() {
            // descriptors come only with Configure and the grant of a host pool
            exit(EXIT_PROTOCOL);
        }
        match m {
            ToWorker::Packet(p) => w.handle_packet(p),
            ToWorker::Streams(list) => w.handle_streams(list),
            ToWorker::End => w.handle_end(),
            ToWorker::Release { pool, slots } => w.release(pool, &slots),
            ToWorker::Ping { seq } => {
                let stats = w.stats();
                w.send(&FromWorker::Pong { seq, stats });
            }
            ToWorker::Shutdown => return,
            ToWorker::PoolGone { pool } => w.pool_gone(pool),
            ToWorker::Repool => w.repool(),
            ToWorker::CardCheck { seq } => {
                let ok = card_answers(w.hw.as_ref(), w.cfg.fault);
                w.send(&FromWorker::CardChecked { seq, ok });
            }
            ToWorker::Configure(_)
            | ToWorker::PoolGrant(_)
            | ToWorker::PoolDenied { .. }
            | ToWorker::Attach => exit(EXIT_PROTOCOL),
        }
    }
}

fn hello() -> FromWorker {
    FromWorker::Hello {
        pid: rustix::process::getpid().as_raw_nonzero().get() as u32,
        avcodec_version: av::avcodec_version(),
    }
}

fn new_chan(sock: OwnedFd) -> Chan {
    Chan {
        sock,
        buf: vec![0; MAX_MESSAGE],
        out: Vec::with_capacity(MAX_MESSAGE),
    }
}

/// A worker for several inputs (`--shared`): one process, one sandbox, one hardware device
/// (on an NVIDIA card one context, which is most of what a worker takes of the card's
/// memory), and a thread for each input.
///
/// The channel it starts with is its own: `Hello`, the parent's `Configure` (the hardware
/// decoder and the filter's mode; no ring), the device and the system-call filter, `Ready`.
/// After that each `Attach` brings the socket of one input, and a new thread serves it as a
/// worker of its own would, from `Hello` on. An input's session that ends (its parent closed
/// the socket, or something of its own went wrong) ends its thread; the process goes on for
/// the others, and ends when the parent closes the worker's own channel or kills it.
fn shared_main(sb: tb_sandbox::child::Entered, sock: OwnedFd) -> ExitCode {
    let mut chan = new_chan(sock);
    chan.send(&hello());
    let Some((ToWorker::Configure(cfg), None)) = chan.recv(None) else {
        return ExitCode::from(EXIT_PROTOCOL as u8);
    };
    av::quiet();
    let hw = open_hw(cfg.hw);
    let action = match cfg.seccomp {
        SeccompMode::Kill => Action::Kill,
        SeccompMode::Errno | SeccompMode::Off => Action::Errno,
    };
    let profile = if hw.is_some() {
        Profile::ComputeGpu
    } else {
        Profile::Compute
    };
    if let Err(e) = sb.lock_down(profile, action) {
        eprintln!("tb-avworker: {e}");
        return ExitCode::from(EXIT_SETUP as u8);
    }
    chan.send(&FromWorker::Ready);
    loop {
        match chan.recv(None) {
            Some((ToWorker::Attach, Some(sock))) => {
                let hw = hw.clone();
                let spawned = std::thread::Builder::new()
                    .name("session".into())
                    .stack_size(8 << 20)
                    .spawn(move || session(sock, hw));
                if spawned.is_err() {
                    // (no thread: the socket is dropped and the parent sees the session end)
                    eprintln!("tb-avworker: no thread for a session");
                }
            }
            Some((ToWorker::Shutdown, None)) => return ExitCode::SUCCESS,
            _ => return ExitCode::from(EXIT_PROTOCOL as u8),
        }
    }
}

/// One input's thread in a shared worker.
fn session(sock: OwnedFd, hw: Option<av::HwDevice>) {
    SESSION.set(true);
    let run = std::panic::AssertUnwindSafe(move || {
        let mut chan = new_chan(sock);
        chan.send(&hello());
        let Some((ToWorker::Configure(cfg), Some(ring_fd))) = chan.recv(None) else {
            exit(EXIT_PROTOCOL)
        };
        let (ring, ring_len) = map_ring(&cfg, ring_fd).unwrap_or_else(|c| exit(c));
        chan.send(&FromWorker::Ready);
        serve(chan, cfg, ring, ring_len, hw);
    });
    if let Err(end) = std::panic::catch_unwind(run)
        && end.downcast_ref::<SessionEnd>().is_none()
    {
        // not a session's own end but a bug: nothing of this process can be trusted
        std::process::exit(EXIT_PROTOCOL);
    }
}

fn main() -> ExitCode {
    let mut sb = match tb_sandbox::child::enter() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("tb-avworker: {e}");
            return ExitCode::from(EXIT_SETUP as u8);
        }
    };
    let Some(sock) = sb.take_ipc() else {
        return ExitCode::from(EXIT_SETUP as u8);
    };
    if std::env::args().any(|a| a == "--shared") {
        return shared_main(sb, sock);
    }
    let mut chan = new_chan(sock);
    chan.send(&hello());
    let Some((ToWorker::Configure(cfg), Some(ring_fd))) = chan.recv(None) else {
        return ExitCode::from(EXIT_PROTOCOL as u8);
    };
    let (ring, ring_len) = match map_ring(&cfg, ring_fd) {
        Ok(r) => r,
        Err(c) => return ExitCode::from(c as u8),
    };

    // libav: everything that may need files happens now
    av::quiet();
    let hw = open_hw(cfg.hw);

    let probe = cfg.fault == Fault::Probe;
    if probe {
        chan.send(&FromWorker::Probe {
            stage: ProbeStage::BeforeSeccomp,
            results: probe_ops(&tb_sandbox::probe::Op::SAFE),
        });
    }
    let action = match cfg.seccomp {
        SeccompMode::Kill => Action::Kill,
        SeccompMode::Errno | SeccompMode::Off => Action::Errno,
    };
    let profile = if hw.is_some() {
        Profile::ComputeGpu
    } else {
        Profile::Compute
    };
    // with the sandbox's seccomp turned off, this reports it off and installs nothing
    if let Err(e) = sb.lock_down(profile, action) {
        eprintln!("tb-avworker: {e}");
        return ExitCode::from(EXIT_SETUP as u8);
    }
    if probe && cfg.seccomp == SeccompMode::Errno {
        let mut ops = tb_sandbox::probe::Op::SAFE.to_vec();
        ops.push(tb_sandbox::probe::Op::Exec);
        chan.send(&FromWorker::Probe {
            stage: ProbeStage::AfterSeccomp,
            results: probe_ops(&ops),
        });
    }
    chan.send(&FromWorker::Ready);
    if probe && cfg.seccomp == SeccompMode::Kill {
        // outside the allow-list: the filter kills the process here
        let _ = tb_sandbox::probe::attempt(tb_sandbox::probe::Op::Socket);
    }
    serve(chan, cfg, ring, ring_len, hw);
    ExitCode::SUCCESS
}
