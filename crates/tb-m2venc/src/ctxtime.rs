//! `ctxtime`: what another process's CUDA context costs the card's other users, step by step.
//!
//! A decoder worker makes a CUDA context of its own, and the card serves the server's kernels
//! late while it does (STATUS §1.6v). This makes the steps of such a start one at a time, as
//! libav's `hwcontext_cuda` and `cuviddec` make them, with a pause between two steps, and
//! prints when each began and ended (UTC, to the microsecond), so that a late tick of a
//! server running beside it can be laid on the step that was running.
//!
//! ```sh
//! tb-m2venc ctxtime cuda [GAP_MS=300] [ROUNDS=1] [STEPS=init,ctx,alloc,caps,dec,free,destroy]
//! ```
//!
//! Each round is what one worker does: `cuInit` (the first round only: once per process),
//! `cuDeviceGet`, `cuCtxCreate`, an allocation of 1 MiB, the first NVDEC calls
//! (`cuvidGetDecoderCaps`, `cuvidCreateDecoder` of an H.264 decoder of 1920x1080), and the
//! way back. A step left out of `STEPS` is not made.
//!
//! `tb-m2venc ctxtime cuda ping SECONDS [OVER_US] [EVERY_US]` is the other side, for a card
//! with no server on it: a context of its own that uses the card every half millisecond and
//! prints each time it was served late, so that the time the card is away is known to the
//! millisecond.
#![allow(
    unsafe_code,
    reason = "calls of the CUDA driver and of NVDEC, loaded at run time"
)]
#![allow(clippy::print_stdout, reason = "a command's report")]

use std::ffi::{c_int, c_uint, c_ulong, c_void};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};

type CuResult = c_int;

/// `CUVIDDECODECREATEINFO` (`nvcuvid.h`).
#[repr(C)]
#[derive(Default)]
struct DecodeCreateInfo {
    width: c_ulong,
    height: c_ulong,
    num_decode_surfaces: c_ulong,
    codec: c_int,
    chroma: c_int,
    creation_flags: c_ulong,
    bit_depth_minus8: c_ulong,
    intra_only: c_ulong,
    max_width: c_ulong,
    max_height: c_ulong,
    reserved1: c_ulong,
    display_area: [i16; 4],
    output_format: c_int,
    deinterlace: c_int,
    target_width: c_ulong,
    target_height: c_ulong,
    num_output_surfaces: c_ulong,
    vid_lock: usize,
    target_rect: [i16; 4],
    enable_histogram: c_ulong,
    reserved2: [c_ulong; 4],
    /// Room past the end, should a driver's structure be longer than this header's.
    slack: [c_ulong; 8],
}

/// `CUVIDDECODECAPS`.
#[repr(C)]
struct DecodeCaps {
    codec: c_int,
    chroma: c_int,
    bit_depth_minus8: c_uint,
    reserved1: [c_uint; 3],
    rest: [u8; 256],
}

fn stamp() -> String {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let s = d.as_secs() % 86_400;
    format!(
        "{:02}:{:02}:{:02}.{:06}",
        s / 3600,
        s / 60 % 60,
        s % 60,
        d.subsec_micros()
    )
}

/// Runs one step and prints its line.
fn step(name: &str, f: impl FnOnce() -> CuResult) -> CuResult {
    let (at, t) = (stamp(), Instant::now());
    let r = f();
    println!(
        "{at} {name} {:.3} ms status {r} end {}",
        t.elapsed().as_secs_f64() * 1e3,
        stamp()
    );
    r
}

/// A kernel that does nothing, as PTX: what the ping runs with `BYTES` 0.
const NOP_PTX: &[u8] = b"\
.version 6.0\n\
.target sm_50\n\
.address_size 64\n\
.visible .entry nop()\n\
{\n\
  ret;\n\
}\n\0";

/// `ctxtime cuda ping SECONDS [OVER_US=2000] [EVERY_US=500] [FLAGS=1] [BYTES=4096]`: a
/// context of this process's own uses the card again and again and prints every time that
/// took longer than `OVER_US`: when the card did not serve this process, to the
/// millisecond. With `BYTES` above 0 it sets that many bytes of the card's memory (the
/// card's copy engine); with 0 it runs a kernel that does nothing and waits for it (the
/// compute engine, which is what a server's kernels wait for).
fn ping(args: &[&str]) -> anyhow::Result<()> {
    let secs: u64 = args.first().map_or(Ok(30), |s| s.parse())?;
    let over = Duration::from_micros(args.get(1).map_or(Ok(2000), |s| s.parse())?);
    let every = Duration::from_micros(args.get(2).map_or(Ok(500), |s| s.parse())?);
    // the context's scheduling flags (1: it spins; 4: it sleeps until the card interrupts,
    // as the server's does) and the bytes set each time (0: a kernel is run)
    let flags: c_uint = args.get(3).map_or(Ok(1), |s| s.parse())?;
    let bytes: usize = args.get(4).map_or(Ok(4096), |s| s.parse())?;
    // SAFETY: loads the driver's library, whose initializers are the driver's own.
    let cuda = unsafe { libloading::Library::new("libcuda.so.1") }
        // SAFETY: as above.
        .or_else(|_| unsafe { libloading::Library::new("/run/opengl-driver/lib/libcuda.so.1") })
        .context("libcuda.so.1")?;
    // SAFETY: each symbol is given the signature `cuda.h` declares for it; the context made
    // here is this thread's current one for the calls that follow.
    unsafe {
        let cu_init: libloading::Symbol<'_, unsafe extern "C" fn(c_uint) -> CuResult> =
            cuda.get(b"cuInit")?;
        let cu_ctx_create: libloading::Symbol<
            '_,
            unsafe extern "C" fn(*mut *mut c_void, c_uint, c_int) -> CuResult,
        > = cuda.get(b"cuCtxCreate_v2")?;
        let cu_mem_alloc: libloading::Symbol<
            '_,
            unsafe extern "C" fn(*mut u64, usize) -> CuResult,
        > = cuda.get(b"cuMemAlloc_v2")?;
        let cu_memset: libloading::Symbol<'_, unsafe extern "C" fn(u64, u8, usize) -> CuResult> =
            cuda.get(b"cuMemsetD8_v2")?;
        let cu_module_load: libloading::Symbol<
            '_,
            unsafe extern "C" fn(*mut *mut c_void, *const c_void) -> CuResult,
        > = cuda.get(b"cuModuleLoadData")?;
        let cu_module_function: libloading::Symbol<
            '_,
            unsafe extern "C" fn(*mut *mut c_void, *mut c_void, *const u8) -> CuResult,
        > = cuda.get(b"cuModuleGetFunction")?;
        #[allow(
            clippy::type_complexity,
            reason = "cuLaunchKernel as cuda.h declares it"
        )]
        let cu_launch: libloading::Symbol<
            '_,
            unsafe extern "C" fn(
                *mut c_void,
                c_uint,
                c_uint,
                c_uint,
                c_uint,
                c_uint,
                c_uint,
                c_uint,
                *mut c_void,
                *mut *mut c_void,
                *mut *mut c_void,
            ) -> CuResult,
        > = cuda.get(b"cuLaunchKernel")?;
        let cu_sync: libloading::Symbol<'_, unsafe extern "C" fn() -> CuResult> =
            cuda.get(b"cuCtxSynchronize")?;
        let mut ctx: *mut c_void = std::ptr::null_mut();
        let mut mem: u64 = 0;
        if cu_init(0) != 0
            || cu_ctx_create(&raw mut ctx, flags, 0) != 0
            || cu_mem_alloc(&raw mut mem, bytes.max(4096)) != 0
        {
            bail!("no context for the ping");
        }
        let (mut module, mut nop): (*mut c_void, *mut c_void) =
            (std::ptr::null_mut(), std::ptr::null_mut());
        if bytes == 0
            && (cu_module_load(&raw mut module, NOP_PTX.as_ptr().cast()) != 0
                || cu_module_function(&raw mut nop, module, c"nop".as_ptr().cast()) != 0)
        {
            bail!("the ping's kernel could not be loaded");
        }
        println!(
            "{} ping begins: over {} us, every {} us",
            stamp(),
            over.as_micros(),
            every.as_micros()
        );
        let end = Instant::now() + Duration::from_secs(secs);
        let (mut n, mut worst) = (0u64, Duration::ZERO);
        while Instant::now() < end {
            let (at, t) = (stamp(), Instant::now());
            let r = if bytes == 0 {
                let r = cu_launch(
                    nop,
                    1,
                    1,
                    1,
                    1,
                    1,
                    1,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
                if r == 0 { cu_sync() } else { r }
            } else {
                cu_memset(mem, n as u8, bytes)
            };
            let d = t.elapsed();
            n += 1;
            worst = worst.max(d);
            if d > over || r != 0 {
                println!(
                    "{at} ping {:.3} ms status {r} end {}",
                    d.as_secs_f64() * 1e3,
                    stamp()
                );
            }
            std::thread::sleep(every);
        }
        println!(
            "{} ping ends: {n} pings, the longest {:.3} ms",
            stamp(),
            worst.as_secs_f64() * 1e3
        );
    }
    Ok(())
}

/// The command: `args` after `ctxtime cuda`.
pub fn run(args: &[&str]) -> anyhow::Result<()> {
    if let ["ping", rest @ ..] = args {
        return ping(rest);
    }
    let gap = Duration::from_millis(args.first().map_or(Ok(300), |s| s.parse())?);
    let rounds: u32 = args.get(1).map_or(Ok(1), |s| s.parse())?;
    let steps = args
        .get(2)
        .copied()
        .unwrap_or("init,ctx,alloc,caps,dec,free,destroy");
    let has = |s: &str| steps.split(',').any(|x| x == s);
    let open = |names: &[&str]| -> anyhow::Result<libloading::Library> {
        for n in names {
            // SAFETY: loads the driver's library, whose initializers are the driver's own.
            if let Ok(l) = unsafe { libloading::Library::new(*n) } {
                return Ok(l);
            }
        }
        bail!("none of {names:?} could be loaded")
    };
    let cuda = open(&["libcuda.so.1", "/run/opengl-driver/lib/libcuda.so.1"])?;
    let cuvid = open(&["libnvcuvid.so.1", "/run/opengl-driver/lib/libnvcuvid.so.1"]).ok();
    // SAFETY: each symbol is given the signature `cuda.h` and `nvcuvid.h` declare for it.
    unsafe {
        let cu_init: libloading::Symbol<'_, unsafe extern "C" fn(c_uint) -> CuResult> =
            cuda.get(b"cuInit").context("cuInit")?;
        let cu_device_get: libloading::Symbol<
            '_,
            unsafe extern "C" fn(*mut c_int, c_int) -> CuResult,
        > = cuda.get(b"cuDeviceGet")?;
        let cu_ctx_create: libloading::Symbol<
            '_,
            unsafe extern "C" fn(*mut *mut c_void, c_uint, c_int) -> CuResult,
        > = cuda.get(b"cuCtxCreate_v2")?;
        let cu_ctx_destroy: libloading::Symbol<'_, unsafe extern "C" fn(*mut c_void) -> CuResult> =
            cuda.get(b"cuCtxDestroy_v2")?;
        let cu_mem_alloc: libloading::Symbol<
            '_,
            unsafe extern "C" fn(*mut u64, usize) -> CuResult,
        > = cuda.get(b"cuMemAlloc_v2")?;
        let cu_mem_free: libloading::Symbol<'_, unsafe extern "C" fn(u64) -> CuResult> =
            cuda.get(b"cuMemFree_v2")?;
        println!(
            "{} begin gap {} ms rounds {rounds} steps {steps}",
            stamp(),
            gap.as_millis()
        );
        for round in 0..rounds {
            std::thread::sleep(gap);
            if round == 0 && has("init") {
                step("cuInit", || cu_init(0));
                std::thread::sleep(gap);
            }
            let mut dev: c_int = 0;
            step("cuDeviceGet", || cu_device_get(&raw mut dev, 0));
            let mut ctx: *mut c_void = std::ptr::null_mut();
            if has("ctx") {
                std::thread::sleep(gap);
                // (4: CU_CTX_SCHED_BLOCKING_SYNC, as libav asks)
                if step("cuCtxCreate", || cu_ctx_create(&raw mut ctx, 4, dev)) != 0 {
                    bail!("no context");
                }
            }
            let mut mem: u64 = 0;
            if has("alloc") && !ctx.is_null() {
                std::thread::sleep(gap);
                step("cuMemAlloc 1 MiB", || cu_mem_alloc(&raw mut mem, 1 << 20));
            }
            let mut decoder: *mut c_void = std::ptr::null_mut();
            if let Some(cuvid) = &cuvid
                && !ctx.is_null()
            {
                if has("caps") {
                    let caps: libloading::Symbol<
                        '_,
                        unsafe extern "C" fn(*mut DecodeCaps) -> CuResult,
                    > = cuvid.get(b"cuvidGetDecoderCaps")?;
                    let mut c = DecodeCaps {
                        codec: 4,
                        chroma: 1,
                        bit_depth_minus8: 0,
                        reserved1: [0; 3],
                        rest: [0; 256],
                    };
                    std::thread::sleep(gap);
                    step("cuvidGetDecoderCaps", || caps(&raw mut c));
                }
                if has("dec") {
                    let create: libloading::Symbol<
                        '_,
                        unsafe extern "C" fn(*mut *mut c_void, *mut DecodeCreateInfo) -> CuResult,
                    > = cuvid.get(b"cuvidCreateDecoder")?;
                    let lock_create: libloading::Symbol<
                        '_,
                        unsafe extern "C" fn(*mut usize, *mut c_void) -> CuResult,
                    > = cuvid.get(b"cuvidCtxLockCreate")?;
                    let mut lock = 0usize;
                    lock_create(&raw mut lock, ctx);
                    let mut info = DecodeCreateInfo {
                        width: 1920,
                        height: 1088,
                        num_decode_surfaces: 10,
                        codec: 4,          // cudaVideoCodec_H264
                        chroma: 1,         // 4:2:0
                        creation_flags: 4, // cudaVideoCreate_PreferCUVID
                        max_width: 1920,
                        max_height: 1088,
                        display_area: [0, 0, 1920, 1080],
                        target_width: 1920,
                        target_height: 1080,
                        num_output_surfaces: 1,
                        vid_lock: lock,
                        target_rect: [0, 0, 1920, 1080],
                        ..Default::default()
                    };
                    std::thread::sleep(gap);
                    step("cuvidCreateDecoder", || {
                        create(&raw mut decoder, &raw mut info)
                    });
                }
            }
            if has("free") {
                if !decoder.is_null()
                    && let Some(cuvid) = &cuvid
                {
                    let destroy: libloading::Symbol<
                        '_,
                        unsafe extern "C" fn(*mut c_void) -> CuResult,
                    > = cuvid.get(b"cuvidDestroyDecoder")?;
                    std::thread::sleep(gap);
                    step("cuvidDestroyDecoder", || destroy(decoder));
                }
                if mem != 0 {
                    std::thread::sleep(gap);
                    step("cuMemFree", || cu_mem_free(mem));
                }
            }
            if has("destroy") && !ctx.is_null() {
                std::thread::sleep(gap);
                step("cuCtxDestroy", || cu_ctx_destroy(ctx));
            }
        }
        std::thread::sleep(gap);
        println!("{} end (the process ends now)", stamp());
    }
    Ok(())
}
