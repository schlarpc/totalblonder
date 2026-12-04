//! The GPU adapter on a real card. Needs a GPU and its driver, so `nix flake check` does not
//! run these tests; run them where the card is, with the runtime's tests selected by a filter:
//!
//! ```sh
//! nix run .#gpu-plumbing -- cuda::    # an NVIDIA card
//! nix run .#gpu-plumbing -- hip::     # an AMD card
//! ```
//!
//! Every test is written once over the runtime and instantiated in the modules `cuda` and `hip`
//! (bottom of the file); what differs between the vendors' cards is in [`Card`].
//!
//! The tests share the device's primary context (one process, and the test harness runs tests
//! on several threads), and some reset it, so each takes `CARD` first. The test that faults on
//! the device runs its body in a child process, because the fault poisons the process.
#![allow(
    clippy::print_stdout,
    reason = "digests, timings and the statuses seen are the tests' report"
)]
#![allow(clippy::unwrap_used, reason = "a test file: the helpers fail the test")]

use std::sync::{Mutex, MutexGuard};

use tb_device::kernel::{BufsRef, Me, Pyr};
use tb_device::plan::{EventId, Op, Plan, StreamId};
use tb_device::sim::{Recorder, Replay};
use tb_device::{
    ArenaSizes, DevBuf, Device, DeviceError, HostBuf, Kernel, Launch, Nanos, selftest,
};
use tb_device_gpu::{Cuda, GpuDevice, GpuError, Hip, Runtime, WaitMode};
use tb_kernel_abi::{Geo, SL_CUR, SL_ZERO};

mod float_parity;

static CARD: Mutex<()> = Mutex::new(());

fn card() -> MutexGuard<'static, ()> {
    CARD.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What differs between the vendors' cards, as measured.
trait Card: Runtime {
    /// The test module of this runtime (for running one test in a child process).
    const MODULE: &'static str;
    /// A launch of `k_me` (blocks, threads per block) that the launch call refuses, and its
    /// status.
    const TOO_BIG: (u32, u32);
    const TOO_BIG_STATUS: i32;
    /// The session index that makes `k_pyr` read far outside the arena ([`faulting_plan`]),
    /// and the status that read surfaces with.
    const FAULT_SESSION: i32;
    const FAULT_STATUS: i32;
}

impl Card for Cuda {
    const MODULE: &'static str = "cuda";
    // k_me uses about 168 registers per thread: 1024 threads need more than a multiprocessor
    // has.
    const TOO_BIG: (u32, u32) = (1, 1024);
    const TOO_BIG_STATUS: i32 = tb_device_gpu::cuda::CUDA_ERROR_LAUNCH_OUT_OF_RESOURCES;
    const FAULT_SESSION: i32 = 1 << 30;
    const FAULT_STATUS: i32 = tb_device_gpu::cuda::CUDA_ERROR_ILLEGAL_ADDRESS;
}

impl Card for Hip {
    const MODULE: &'static str = "hip";
    // The RX 7900 runs k_me with 1024 threads per block (its 192 registers per lane fit a
    // workgroup processor's register file); a grid of 2^31 such blocks is more work-items than
    // a dispatch can name.
    const TOO_BIG: (u32, u32) = (1 << 31, 1024);
    const TOO_BIG_STATUS: i32 = tb_device_gpu::hip::hipErrorInvalidValue;
    // 2^36 bytes past the arena is still mapped in the GPU's view of the process on ROCm (the
    // read returns whatever is there); 2^37 bytes below it is not.
    const FAULT_SESSION: i32 = i32::MIN;
    // A status rather than abort(), because the adapter turns core files off
    // (`hip::no_core_dumps`).
    const FAULT_STATUS: i32 = tb_device_gpu::hip::hipErrorIllegalAddress;
}

/// Large enough for the self-test's layout and a slow upload beside it.
const BIG: ArenaSizes = ArenaSizes {
    device: 160 << 20,
    host: 160 << 20,
};
/// A 64 MiB copy (about 5 ms over the bus) at 1 MiB, clear of the self-test's buffers.
const SLOW_DST: DevBuf = DevBuf::new(1 << 20, 64 << 20);
const SLOW_SRC: HostBuf = HostBuf::new(1 << 20, 64 << 20);

fn rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|v| v.split_whitespace().next()?.parse().ok())
        .unwrap()
}

fn digest_of<R: Runtime>(dev: &GpuDevice<R>, d1: HostBuf, d2: HostBuf) -> u64 {
    let out = selftest::PyrOutput {
        d1: d1.of(dev.host()).unwrap().to_vec(),
        d2: d2.of(dev.host()).unwrap().to_vec(),
        completion: tb_device::Completion {
            ticket: tb_device::Ticket(0),
            status: Ok(()),
            submitted: Nanos(0),
            finished: Nanos(0),
        },
    };
    selftest::digest(&out)
}

/// The self-test's download targets, read from its plan.
fn outputs(plan: &Plan) -> (HostBuf, HostBuf) {
    let d: Vec<HostBuf> = plan
        .steps
        .iter()
        .filter_map(|s| match s.op {
            Op::Download { dst, .. } => Some(dst),
            _ => None,
        })
        .collect();
    (d[0], d[1])
}

fn pyramid_matches_the_definition_on_the_card<R: Card>() {
    let _card = card();
    let mut dev = GpuDevice::<R>::new(0, selftest::ARENAS, &R::IMAGE).unwrap();
    let out = selftest::run(&mut dev).unwrap();
    let (d1, d2) = selftest::expected(&selftest::source());
    assert_eq!(out.d1, d1);
    assert_eq!(out.d2, d2);
    assert_eq!(selftest::digest(&out), selftest::EXPECTED_DIGEST);
    println!(
        "k_pyr on {}: digest {:016x}, {} ns from submit to completion",
        dev.name(),
        selftest::digest(&out),
        out.completion.finished.0 - out.completion.submitted.0
    );
}

fn recorded_run_on_the_card_replays<R: Card>() {
    let _card = card();
    let mut rec = Recorder::new(GpuDevice::<R>::new(0, selftest::ARENAS, &R::IMAGE).unwrap());
    let live = selftest::run(&mut rec).unwrap();
    let (trace, _) = rec.finish();
    let again = selftest::run(&mut Replay::new(trace)).unwrap();
    assert_eq!((again.d1, again.d2), (live.d1, live.d2));
}

fn repeated_plans_and_a_timed_wait<R: Card>() {
    let _card = card();
    let mut dev = GpuDevice::<R>::new(0, selftest::ARENAS, &R::IMAGE).unwrap();
    selftest::fill_host(dev.host_mut()).unwrap();
    for mode in [WaitMode::Blocking, WaitMode::Hybrid] {
        dev.set_wait_mode(mode);
        for _ in 0..100 {
            let t = dev.submit(&selftest::plan()).unwrap();
            let c = dev.wait(t, Some(Nanos(2_000_000_000)));
            assert_eq!(c.status, Ok(()));
            assert_eq!(dev.wait(t, None).status, Err(DeviceError::UnknownTicket));
        }
    }
}

fn upload2d_lands_at_its_pitch<R: Card>() {
    let _card = card();
    let mut dev = GpuDevice::<R>::new(0, selftest::ARENAS, &R::IMAGE).unwrap();
    let (width, rows, src_pitch, dst_pitch) = (90u32, 7u32, 100u32, 128u32);
    let src = HostBuf::new(0, u64::from((rows - 1) * src_pitch + width));
    let dst = DevBuf::new(1024, u64::from((rows - 1) * dst_pitch + width));
    let back = HostBuf::new(4096, dst.len);
    for (i, b) in src.of_mut(dev.host_mut()).unwrap().iter_mut().enumerate() {
        *b = (i * 7 + 3) as u8;
    }
    let mut p = Plan::new();
    p.main(Op::Fill { dst, byte: 0xee });
    p.main(Op::Upload2d {
        dst,
        dst_pitch,
        src,
        src_pitch,
        width,
        rows,
    });
    p.main(Op::Download {
        dst: back,
        src: dst,
    });
    let t = dev.submit(&p).unwrap();
    assert_eq!(dev.wait(t, None).status, Ok(()));
    let got = back.of(dev.host()).unwrap();
    let s = src.of(dev.host()).unwrap();
    for (i, b) in got.iter().enumerate() {
        let (r, x) = (i / dst_pitch as usize, i % dst_pitch as usize);
        let want = if x < width as usize {
            s[r * src_pitch as usize + x]
        } else {
            0xee
        };
        assert_eq!(*b, want, "byte {i} (row {r}, column {x})");
    }
}

/// The self-test's plan with a slow copy queued on the upload stream ahead of the frames, so
/// that the frames arrive milliseconds after the kernel would have run without its event.
fn fenced_plan(with_wait: bool) -> Plan {
    let mut p = Plan::new();
    for s in selftest::plan().steps {
        if s.op == Op::WaitFor(EventId::FRAMES) && !with_wait {
            continue;
        }
        p.steps.push(s);
        if s.op == Op::WaitFor(EventId::PARAMS) {
            p.push(
                StreamId::UPLOAD,
                Op::Upload {
                    dst: SLOW_DST,
                    src: SLOW_SRC,
                },
            );
        }
    }
    p
}

fn events_order_streams_in_one_plan_and_across_plans<R: Card>() {
    let _card = card();
    let mut dev = GpuDevice::<R>::new(0, BIG, &R::IMAGE).unwrap();
    selftest::fill_host(dev.host_mut()).unwrap();
    let (h1, h2) = outputs(&selftest::plan());

    // One plan: the kernel waits for FRAMES, recorded by the upload stream of the same plan.
    let t = dev.submit(&fenced_plan(true)).unwrap();
    assert_eq!(dev.wait(t, None).status, Ok(()));
    assert_eq!(digest_of(&dev, h1, h2), selftest::EXPECTED_DIGEST);

    // Two plans: the first queues parameters and frames and waits on the upload stream; the
    // second's kernel waits for FRAMES recorded by the first. The second is waited for first.
    let full = fenced_plan(true);
    let cut = full
        .steps
        .iter()
        .position(|s| s.op == Op::WaitFor(EventId::FRAMES))
        .unwrap();
    let a = Plan {
        steps: full.steps[..cut].to_vec(),
        wait: StreamId::UPLOAD,
    };
    let b = Plan {
        steps: full.steps[cut..].to_vec(),
        wait: StreamId::MAIN,
    };
    for o in [h1, h2] {
        o.of_mut(dev.host_mut()).unwrap().fill(0);
    }
    let ta = dev.submit(&a).unwrap();
    let tb = dev.submit(&b).unwrap();
    assert_eq!(dev.wait(tb, None).status, Ok(()));
    assert_eq!(dev.wait(ta, None).status, Ok(()));
    assert_eq!(digest_of(&dev, h1, h2), selftest::EXPECTED_DIGEST);

    // Control: without the wait the kernel reads the frames before they arrive.
    dev.restore().unwrap(); // a clean device arena
    selftest::fill_host(dev.host_mut()).unwrap();
    let t = dev.submit(&fenced_plan(false)).unwrap();
    assert_eq!(dev.wait(t, None).status, Ok(()));
    let unfenced = digest_of(&dev, h1, h2);
    println!(
        "without WaitFor(FRAMES) the digest is {unfenced:016x} ({})",
        if unfenced == selftest::EXPECTED_DIGEST {
            "the same: the copy happened to finish first"
        } else {
            "different: the event is what orders the kernel after the copy"
        }
    );
}

fn plans_in_flight_complete_in_any_order<R: Card>() {
    let _card = card();
    let mut dev = GpuDevice::<R>::new(0, BIG, &R::IMAGE).unwrap();
    let mut slow = Plan::new();
    slow.push(
        StreamId::UPLOAD,
        Op::Upload {
            dst: SLOW_DST,
            src: SLOW_SRC,
        },
    );
    slow.wait = StreamId::UPLOAD;
    // A quick plan on MAIN only, independent of the upload stream.
    let quick_dst = HostBuf::new(0, 4096);
    let mut quick = Plan::new();
    quick.main(Op::Fill {
        dst: DevBuf::new(0, 4096),
        byte: 0x5a,
    });
    quick.main(Op::Download {
        dst: quick_dst,
        src: DevBuf::new(0, 4096),
    });
    // Which plan the card finishes first is its own scheduling, not the adapter's: with
    // another process on the card, the quick plan's fill waited for the compute queue while
    // the copy engine finished the upload (RX 7900 XTX beside the server's GPU tests: the
    // quick plan 78 to 145 ms; the upload done first in 41 of 600 rounds beside one test,
    // in 96 to 99 of 100 beside the suite). The test asserted that the upload was still
    // running once the quick plan had finished, and failed then. What the adapter promises
    // holds in either order and is checked: plans are waited for in any order, a wait with
    // no time left on a plan that cannot have finished reports it running and keeps its
    // ticket, each completion is its own plan's, and a ticket is spent once waited for.
    let mut quick_first = 0;
    for _ in 0..10 {
        quick_dst.of_mut(dev.host_mut()).unwrap().fill(0);
        let t0 = std::time::Instant::now();
        let ts = dev.submit(&slow).unwrap();
        let first = dev.wait(ts, Some(Nanos(0)));
        // (64 MiB take more than 2 ms over a PCIe 4 x16 bus: within 1 ms of the submit the
        // upload cannot have finished)
        if t0.elapsed() < std::time::Duration::from_millis(1) {
            assert_eq!(first.status, Err(DeviceError::Timeout));
        }
        let tq = dev.submit(&quick).unwrap();
        // The later plan is waited for first, the earlier one (as a rule) not yet waited for.
        let cq = dev.wait(tq, None);
        assert_eq!(cq.status, Ok(()), "{cq:?}");
        assert!(quick_dst.of(dev.host()).unwrap().iter().all(|b| *b == 0x5a));
        let c = if first.status == Err(DeviceError::Timeout) {
            let early = dev.wait(ts, Some(Nanos(0)));
            match early.status {
                Err(DeviceError::Timeout) => {
                    quick_first += 1;
                    dev.wait(ts, None)
                }
                _ => early,
            }
        } else {
            first
        };
        assert_eq!(c.status, Ok(()), "{c:?}");
        assert_eq!(c.ticket, ts);
        assert!(c.finished.0 - c.submitted.0 > 1_000_000, "{c:?}");
        assert_eq!(
            dev.wait(ts, Some(Nanos(0))).status,
            Err(DeviceError::UnknownTicket)
        );
        assert_eq!(dev.wait(tq, None).status, Err(DeviceError::UnknownTicket));
    }
    println!("the quick plan finished while the upload ran in {quick_first} of 10 rounds");
}

fn timing_events_report_device_time<R: Card>() {
    let _card = card();
    let mut dev = GpuDevice::<R>::new(0, BIG, &R::IMAGE).unwrap();
    dev.set_timing(true);
    let p = fenced_plan(true);
    let t = dev.submit(&p).unwrap();
    let c = dev.wait(t, None);
    assert_eq!(c.status, Ok(()));
    let (tt, d) = dev.last_device_time().unwrap();
    assert_eq!(tt, t);
    // The plan's wait stream (MAIN) waits for the 64 MiB copy: milliseconds on the device,
    // within the host's view of the plan.
    assert!(
        d.0 > 1_000_000 && d.0 <= c.finished.0 - c.submitted.0 + 1_000_000,
        "{d:?} {c:?}"
    );
    println!(
        "device time {} µs, host {} µs",
        d.0 / 1000,
        (c.finished.0 - c.submitted.0) / 1000
    );
}

fn me_launch(grid: u32, block: u32) -> Op {
    let d = DevBuf::new(0, 0);
    Op::Launch(Launch {
        kernel: Kernel::Me(Me {
            g: Geo::default(),
            b: BufsRef::default(),
            par: d,
            list: d,
            na: 0,
            prev: d,
            out: d,
        }),
        grid,
        block,
    })
}

fn launch_out_of_resources_fails_the_plan_only<R: Card>() {
    let _card = card();
    let mut dev = GpuDevice::<R>::new(0, selftest::ARENAS, &R::IMAGE).unwrap();
    let mut p = Plan::new();
    p.main(Op::Fill {
        dst: DevBuf::new(0, 4096),
        byte: 1,
    });
    // A launch the card cannot run ([`Card::TOO_BIG`]). The launch call refuses it.
    let (grid, block) = R::TOO_BIG;
    p.main(me_launch(grid, block));
    p.main(Op::Download {
        dst: HostBuf::new(0, 4096),
        src: DevBuf::new(0, 4096),
    });
    let t = dev.submit(&p).unwrap();
    let c = dev.wait(t, None);
    println!("k_me with {grid} blocks of {block} threads: {:?}", c.status);
    assert_eq!(
        c.status,
        Err(DeviceError::Failed {
            step: 1,
            code: R::TOO_BIG_STATUS
        })
    );
    assert!(!dev.is_lost());
    // The same kernel at a size it can run, and the self-test, work on the same context.
    let mut ok = Plan::new();
    ok.main(me_launch(1, 64));
    let t = dev.submit(&ok).unwrap();
    assert_eq!(dev.wait(t, None).status, Ok(()));
    let out = selftest::run(&mut dev).unwrap();
    assert_eq!(selftest::digest(&out), selftest::EXPECTED_DIGEST);
}

/// A plan whose kernel reads far outside the device arena: `k_pyr` with a session list naming
/// session 2^30, so that it reads its parameters about 2^36 bytes past the arena.
fn faulting_plan<R: Card>(dev: &mut GpuDevice<R>) -> Plan {
    let list = HostBuf::new(0, 4);
    list.of_mut(dev.host_mut())
        .unwrap()
        .copy_from_slice(&R::FAULT_SESSION.to_ne_bytes());
    let dlist = DevBuf::new(0, 4);
    let mut p = Plan::new();
    p.main(Op::Upload {
        dst: dlist,
        src: list,
    });
    p.main(Op::Launch(Launch {
        kernel: Kernel::Pyr(Pyr {
            src: DevBuf::new(4096, 2048),
            sstride: 2048,
            sw: 64,
            sh: 32,
            d1: DevBuf::new(8192, 512),
            d1stride: 512,
            d2: DevBuf::new(9216, 128),
            d2stride: 128,
            n: 1,
            list: dlist,
            na: 1,
            par: DevBuf::new(256, 64),
            ssel: SL_CUR,
            dsel: SL_ZERO,
        }),
        grid: 1,
        block: 32,
    }));
    p
}

/// Run test `name` of this binary in a child process: for a test that poisons the process.
/// In the child (it sees `TB_IN_CHILD`) returns `None`: run the body. In the parent returns the
/// child's output, its stdout and stderr printed.
fn child(name: &str) -> Option<std::process::Output> {
    if std::env::var_os("TB_IN_CHILD").is_some() {
        return None;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            name,
            "--exact",
            "--include-ignored",
            "--nocapture",
            "--test-threads",
            "1",
        ])
        .env("TB_IN_CHILD", "1")
        .output()
        .unwrap();
    print!("{}", String::from_utf8_lossy(&out.stdout));
    print!("{}", String::from_utf8_lossy(&out.stderr));
    Some(out)
}

fn device_fault_is_lost_and_poisons_the_process<R: Card>() {
    let _card = card();
    let name = format!(
        "{}::device_fault_is_lost_and_poisons_the_process",
        R::MODULE
    );
    if let Some(out) = child(&name) {
        assert!(
            out.status.success(),
            "child process failed: {:?}",
            out.status
        );
        return;
    }
    let mut dev = GpuDevice::<R>::new(0, selftest::ARENAS, &R::IMAGE).unwrap();
    selftest::fill_host(dev.host_mut()).unwrap();
    // A plan in flight beside the faulting one also ends lost.
    let other = dev.submit(&selftest::plan()).unwrap();
    let p = faulting_plan(&mut dev);
    let t = dev.submit(&p).unwrap();
    let c = dev.wait(t, None);
    println!(
        "kernel reading outside the arena: submit Ok, wait {:?}",
        c.status
    );
    let Err(DeviceError::Lost { code }) = c.status else {
        panic!("expected Lost, got {:?}", c.status);
    };
    assert_eq!(code, R::FAULT_STATUS);
    assert!(dev.is_lost());
    let o = dev.wait(other, None).status;
    assert!(matches!(o, Ok(()) | Err(DeviceError::Lost { .. })), "{o:?}");
    // Nothing more is accepted.
    assert_eq!(
        dev.submit(&selftest::plan()),
        Err(DeviceError::Lost { code })
    );
    // The driver will not make a context in this process again.
    for _ in 0..2 {
        let r = dev.restore();
        println!("restore: {r:?}");
        assert_eq!(r, Err(GpuError::ProcessPoisoned { status: code }));
        assert!(dev.is_lost());
        assert!(dev.host().is_empty());
        assert_eq!(
            dev.submit(&selftest::plan()),
            Err(DeviceError::Lost {
                code: R::CONTEXT_IS_DESTROYED
            })
        );
    }
    drop(dev);
    let again = GpuDevice::<R>::new(0, selftest::ARENAS, &R::IMAGE);
    println!(
        "a new adapter in the same process: {:?}",
        again.as_ref().err()
    );
    assert!(matches!(again, Err(GpuError::ProcessPoisoned { .. })));
}

fn restore_does_not_leak_the_pinned_arena<R: Card>() {
    let _card = card();
    let arenas = ArenaSizes {
        device: 64 << 20,
        host: 128 << 20,
    };
    let mut dev = GpuDevice::<R>::new(0, arenas, &R::IMAGE).unwrap();
    dev.restore().unwrap();
    let before = rss_kib();
    for _ in 0..20 {
        // With a plan in flight: restore drains it and forgets its ticket.
        selftest::fill_host(dev.host_mut()).unwrap();
        let t = dev.submit(&selftest::plan()).unwrap();
        dev.restore().unwrap();
        assert_eq!(dev.wait(t, None).status, Err(DeviceError::UnknownTicket));
        let out = selftest::run(&mut dev).unwrap();
        assert_eq!(selftest::digest(&out), selftest::EXPECTED_DIGEST);
    }
    let after = rss_kib();
    println!("20 restores of a 128 MiB pinned arena: RSS {before} -> {after} KiB");
    // One leaked arena would be 131072 KiB.
    assert!(after < before + 32 * 1024, "{before} -> {after} KiB");
}

fn ten_thousand_plans_without_growth<R: Card>() {
    let _card = card();
    let mut dev = GpuDevice::<R>::new(0, selftest::ARENAS, &R::IMAGE).unwrap();
    selftest::fill_host(dev.host_mut()).unwrap();
    let plan = selftest::plan();
    let (h1, h2) = outputs(&plan);
    let run = |dev: &mut GpuDevice<R>, n: usize, class: Option<u8>| {
        for _ in 0..n {
            let t = match class {
                Some(c) => dev.submit_class(&plan, c),
                None => dev.submit(&plan),
            }
            .unwrap();
            assert_eq!(dev.wait(t, None).status, Ok(()));
        }
    };
    run(&mut dev, 500, None);
    run(&mut dev, 500, Some(1));
    let before = rss_kib();
    let t0 = std::time::Instant::now();
    run(&mut dev, 5_000, None);
    run(&mut dev, 5_000, Some(1));
    let el = t0.elapsed();
    let after = rss_kib();
    assert_eq!(digest_of(&dev, h1, h2), selftest::EXPECTED_DIGEST);
    println!(
        "10000 plans in {:.2} s ({:.1} µs each): RSS {before} -> {after} KiB",
        el.as_secs_f64(),
        el.as_secs_f64() * 1e6 / 10_000.0
    );
    assert!(after <= before + 256, "{before} -> {after} KiB");
}

/// What the test's second thread does with its [`tb_device_gpu::ExtentMaker`].
enum Make {
    Alloc(u64),
    Free(tb_device_gpu::Extent),
    Reset,
}

/// Shared memory that another thread makes and frees (a picture region on air, SPEC §13.4):
/// the maker allocates and exports it, the adapter takes it as a share and reads it, gives
/// it up, and gets the allocation back to hand to the maker, which frees it; the card's
/// free memory is then what it was. On a runtime that does not export (HIP) the maker says
/// so, and the rest holds all the same.
fn a_share_is_made_and_freed_by_the_maker<R: Card + Send>() {
    let _card = card();
    const LEN: u64 = 48 << 20;
    let mut dev = GpuDevice::<R>::new(0, BIG, &R::IMAGE).unwrap();
    let mut maker = dev.extent_maker().unwrap();
    let free0 = dev.mem_info().unwrap().0;
    // (on its own thread, as beside a tick loop)
    let (mem, exported, mut maker) = std::thread::spawn(move || {
        let mem = maker.alloc(LEN).unwrap();
        let exported = maker.export(&mem);
        (mem, exported, maker)
    })
    .join()
    .unwrap();
    match &exported {
        Some(Ok(handle)) => {
            assert_eq!(R::NAME, "CUDA");
            assert!(handle.iter().any(|b| *b != 0), "an empty handle");
        }
        None => assert_eq!(R::NAME, "HIP"),
        Some(Err(e)) => panic!("export: {e}"),
    }
    let free1 = dev.mem_info().unwrap().0;
    assert!(free0 - free1 >= LEN, "{free0} {free1}");
    let share = dev.share_adopt(mem).unwrap();
    assert!(dev.share_surrendered().is_none());
    // cleared by the maker, and readable through the adapter
    let mut back = vec![0xAAu8; 4096];
    dev.share_read(share, LEN - 4096, &mut back).unwrap();
    assert!(back.iter().all(|b| *b == 0));
    assert!(dev.bind_shared(0, share, 0, LEN).is_ok());
    dev.share_release(share);
    assert!(dev.bind_shared(0, share, 0, LEN).is_err());
    // nothing in flight: it comes back at once, once
    let (was, mem) = dev.share_surrendered().unwrap();
    assert_eq!((was, mem.size()), (share, LEN));
    assert!(dev.share_surrendered().is_none());
    std::thread::spawn(move || maker.free(mem).unwrap())
        .join()
        .unwrap();
    let free2 = dev.mem_info().unwrap().0;
    println!("free: {free0} before, {free1} with the share, {free2} after");
    assert!(free2 >= free1 + LEN, "{free1} {free2}");
    // Memory the adapter exported itself (a region of the start) is handed back the same
    // way: not freed by the adapter, freed by the maker.
    if exported.is_some() {
        let mut maker = dev.extent_maker().unwrap();
        let (own, _) = dev.share_export(LEN).unwrap();
        let free3 = dev.mem_info().unwrap().0;
        dev.share_hand_back(own);
        assert!(dev.bind_shared(0, own, 0, LEN).is_err());
        // (still allocated: the adapter did not free it)
        assert!(dev.mem_info().unwrap().0 < free3 + LEN / 2);
        let (was, mem) = dev.share_surrendered().unwrap();
        assert_eq!((was, mem.size()), (own, LEN));
        std::thread::spawn(move || maker.free(mem).unwrap())
            .join()
            .unwrap();
        assert!(dev.mem_info().unwrap().0 >= free3 + LEN);
    }
}

fn extents_come_and_go_from_a_second_thread<R: Card + Send>() {
    use std::sync::mpsc;
    use tb_device::Segment;
    let _card = card();
    const LEN: u64 = 4 << 20;
    let arenas = ArenaSizes {
        device: 10 << 20,
        host: 3 * LEN,
    };
    let mut dev = GpuDevice::<R>::new(0, arenas, &R::IMAGE).unwrap();
    assert!(dev.extent_map().is_none());
    let free0 = dev.mem_info().unwrap().0;
    // 10 MiB rounded up to the extents' length.
    assert_eq!(dev.set_extents(LEN, 3), Ok(DevBuf::new(12 << 20, 3 * LEN)));
    assert!(matches!(dev.set_extents(LEN, 3), Err(GpuError::Extents(_))));
    let map = dev.extent_map().unwrap().clone();
    let (e0, e1) = (map.range(0).unwrap(), map.range(1).unwrap());
    let base = DevBuf::new(1 << 20, LEN);

    // The maker lives on its own thread, as it does beside a tick loop.
    let mut maker = dev.extent_maker().unwrap();
    let (ask, asked) = mpsc::channel::<Make>();
    let (answer, answers) = mpsc::channel::<Result<Option<tb_device_gpu::Extent>, GpuError>>();
    let worker = std::thread::spawn(move || {
        for m in asked {
            let r = match m {
                Make::Alloc(len) => maker.alloc(len).map(Some),
                Make::Free(mem) => maker.free(mem).map(|()| None),
                Make::Reset => {
                    maker.reset();
                    Ok(None)
                }
            };
            if answer.send(r).is_err() {
                break;
            }
        }
    });
    let make = |m: Make| {
        ask.send(m).unwrap();
        answers.recv().unwrap()
    };

    let fill = |dst, byte| {
        let mut p = Plan::new();
        p.main(Op::Fill { dst, byte });
        p
    };
    // Nothing is mapped yet.
    assert!(matches!(
        dev.submit(&fill(e0, 1)),
        Err(DeviceError::BadPlan { step: 0, .. })
    ));
    let alloc = |len| make(Make::Alloc(len)).unwrap().unwrap();
    let (m0, m1) = (alloc(LEN), alloc(LEN));
    let a0 = m0.addr();
    assert!(a0 != 0 && m1.addr() != 0 && a0 != m1.addr() && m0.size() == LEN);
    assert_eq!(dev.extent_adopt(0, m0), Ok(()));
    assert_eq!(dev.extent_adopt(1, m1), Ok(()));
    // Mapped already, no such extent, too short: the allocation comes back.
    let m = dev.extent_adopt(1, alloc(LEN)).unwrap_err();
    let m = dev.extent_adopt(3, m).unwrap_err();
    make(Make::Free(m)).unwrap();
    let short = dev.extent_adopt(2, alloc(LEN - 1)).unwrap_err();
    make(Make::Free(short)).unwrap();
    assert_eq!(
        dev.extent_map().unwrap().segment(e1),
        Some(Segment::Extent(1))
    );

    // A fresh extent reads as zeros (the maker cleared it).
    let host = |i: u64| HostBuf::new(i * LEN, LEN);
    let n = LEN as usize;
    dev.host_mut().fill(0x5a);
    let mut p = Plan::new();
    p.main(Op::Download {
        dst: host(0),
        src: e1,
    });
    let t = dev.submit(&p).unwrap();
    assert_eq!(dev.wait(t, None).status, Ok(()));
    assert!(dev.host()[..n].iter().all(|b| *b == 0));

    // A pattern into extent 0, from there into extent 1 and into the arena, all back.
    let pattern: Vec<u8> = (0..LEN).map(|i| (i * 7 + i / 256) as u8).collect();
    dev.host_mut()[..n].copy_from_slice(&pattern);
    let mut p = Plan::new();
    p.main(Op::Upload {
        dst: e0,
        src: host(0),
    });
    p.main(Op::Copy { dst: e1, src: e0 });
    p.main(Op::Copy { dst: base, src: e0 });
    p.main(Op::Fill {
        dst: e0,
        byte: 0xa5,
    });
    p.main(Op::Download {
        dst: host(0),
        src: e0,
    });
    p.main(Op::Download {
        dst: host(1),
        src: e1,
    });
    p.main(Op::Download {
        dst: host(2),
        src: base,
    });
    let t = dev.submit(&p).unwrap();
    // In flight: the extent stays.
    assert_eq!(dev.extent_release(0), None);
    assert_eq!(dev.wait(t, None).status, Ok(()));
    assert!(dev.host()[..n].iter().all(|b| *b == 0xa5));
    assert!(dev.host()[n..2 * n] == pattern[..]);
    assert!(dev.host()[2 * n..] == pattern[..]);

    // Released and freed: plans that name it are refused; the other extent still works.
    let m0 = dev.extent_release(0).unwrap();
    assert_eq!((m0.addr(), m0.size()), (a0, LEN));
    assert_eq!(dev.extent_release(0), None);
    make(Make::Free(m0)).unwrap();
    assert!(matches!(
        dev.submit(&p),
        Err(DeviceError::BadPlan { step: 0, .. })
    ));
    let t = dev.submit(&fill(e1, 3)).unwrap();
    assert_eq!(dev.wait(t, None).status, Ok(()));

    // A restore forgets what was mapped (the reset freed it); the maker starts over.
    dev.restore().unwrap();
    assert_eq!(dev.extent_map().unwrap().mapped(), [false; 3]);
    assert!(dev.submit(&fill(e1, 3)).is_err());
    make(Make::Reset).unwrap();
    // (the adapter frees this one when it is dropped)
    assert_eq!(dev.extent_adopt(2, alloc(LEN)), Ok(()));
    let t = dev.submit(&fill(map.range(2).unwrap(), 9)).unwrap();
    assert_eq!(dev.wait(t, None).status, Ok(()));
    let out = selftest::run(&mut dev).unwrap();
    assert_eq!(selftest::digest(&out), selftest::EXPECTED_DIGEST);

    drop(ask);
    worker.join().unwrap();
    let mapped = dev.mem_info().unwrap().0;
    println!(
        "extents on {}: free memory {free0} at the start, {mapped} with one extent of {LEN} mapped",
        dev.name()
    );
}

/// A host arena that is address space until it is used ([`GpuDevice::new_lazy`]): its head
/// is page-locked when the adapter is made, a range beyond it by a maker on another thread
/// when it comes into use, and given back when it goes out of use.
///
/// - Copies to the card and back are right from the head, from a range that is locked,
///   and from a range that is not (the runtime copies through its own memory).
/// - The arena costs memory only where it is written: 1 GiB of it adds nothing to the
///   process until a range is used, a used range adds its bytes, and a range given back
///   takes them away again and reads as zeros.
/// - What `host_range` names: whole pages beyond the head, inside the arena; nothing of
///   an arena that is one pinned allocation.
fn a_lazy_host_arena_is_locked_by_range<R: Card + Send>() {
    let _card = card();
    const HEAD: u64 = 1 << 20;
    const RANGE: u64 = 32 << 20;
    let arenas = ArenaSizes {
        device: 80 << 20,
        host: 1 << 30,
    };
    let rss0 = rss_kib();
    let mut dev = GpuDevice::<R>::new_lazy(0, arenas, &R::IMAGE, HEAD).unwrap();
    assert_eq!(dev.host().len() as u64, arenas.host);
    let made = rss_kib();
    println!("rss: {rss0} KiB before, {made} KiB with the adapter (host arena 1 GiB)");
    assert!(
        made < rss0 + (700 << 10),
        "the arena's pages are there before they are used"
    );
    // what is named: whole pages beyond the head, inside the arena
    let at = |off: u64, len: u64| HostBuf::new(off, len);
    assert!(
        dev.host_range(at(0, 4096)).is_none(),
        "the head is the adapter's"
    );
    assert!(dev.host_range(at(HEAD + 1, 4096)).is_none());
    assert!(dev.host_range(at(HEAD, 4097)).is_none());
    assert!(dev.host_range(at(HEAD, 0)).is_none());
    assert!(dev.host_range(at(arenas.host - 4096, 8192)).is_none());
    let a = at(HEAD, RANGE);
    let b = at(HEAD + RANGE, RANGE);
    let (ra, rb) = (dev.host_range(a).unwrap(), dev.host_range(b).unwrap());
    assert_eq!((ra.len(), rb.len()), (RANGE, RANGE));
    assert_eq!(rb.addr(), ra.addr() + RANGE as usize);

    // the maker on its own thread, as beside a tick loop
    let mut maker = dev.extent_maker().unwrap();
    let (ask, asked) = std::sync::mpsc::channel::<(tb_device_gpu::HostRange, bool, bool)>();
    let (answer, answers) = std::sync::mpsc::channel::<Result<(), GpuError>>();
    let worker = std::thread::spawn(move || {
        for (r, pin, locked) in asked {
            let res = if pin {
                maker.pin(&r)
            } else {
                maker.unpin(&r, locked)
            };
            if answer.send(res).is_err() {
                break;
            }
        }
    });
    let pin = |r: &tb_device_gpu::HostRange, pin: bool, locked: bool| {
        ask.send((r.clone(), pin, locked)).unwrap();
        answers.recv().unwrap()
    };
    pin(&ra, true, false).unwrap();
    println!("rss: {} KiB with 32 MiB locked", rss_kib());

    // a round trip from each: the head, the locked range, the range that is not locked
    // (each copy inside one of them: a copy across the end of a locked range is the
    // runtime's to refuse, and HIP does)
    let d = DevBuf::new(1 << 20, 1 << 20);
    for (k, (h, back)) in [
        (at(4096, 256 << 10), at(512 << 10, 256 << 10)),
        (at(a.off + 8192, 1 << 20), at(a.off + (2 << 20), 1 << 20)),
        (at(b.off + 8192, 1 << 20), at(b.off + (2 << 20), 1 << 20)),
    ]
    .into_iter()
    .enumerate()
    {
        for (i, x) in h.of_mut(dev.host_mut()).unwrap().iter_mut().enumerate() {
            *x = (i as u8).wrapping_mul(31).wrapping_add(k as u8 + 1);
        }
        let d = DevBuf::new(d.off, h.len);
        let mut p = Plan::new();
        p.main(Op::Upload { dst: d, src: h });
        p.main(Op::Download { dst: back, src: d });
        let t = dev.submit(&p).unwrap();
        assert_eq!(dev.wait(t, None).status, Ok(()), "range {k}");
        let (src, dst) = (h.of(dev.host()).unwrap(), back.of(dev.host()).unwrap());
        assert!(src == dst, "range {k}: the bytes came back changed");
    }
    let used = rss_kib();
    // given back: the lock ends, the pages go, the ranges read as zeros
    pin(&ra, false, true).unwrap();
    pin(&rb, false, false).unwrap();
    let back = rss_kib();
    println!("rss: {used} KiB in use, {back} KiB given back");
    assert!(back < used, "nothing went back: {back} KiB");
    assert!(a.of(dev.host()).unwrap().iter().all(|x| *x == 0));
    assert!(b.of(dev.host()).unwrap().iter().all(|x| *x == 0));
    // Taken and given back twenty times, the whole range written each time: locked, its
    // 32 MiB are in the process; given back, they are not, and nothing is left behind.
    let h = at(a.off, 1 << 20);
    let (mut least_locked, mut most_back) = (u64::MAX, 0);
    let mut backs = Vec::new();
    for round in 0..20u8 {
        pin(&ra, true, false).unwrap();
        a.of_mut(dev.host_mut()).unwrap().fill(round + 1);
        let mut p = Plan::new();
        p.main(Op::Upload { dst: d, src: h });
        p.main(Op::Download {
            dst: at(a.off + (4 << 20), 1 << 20),
            src: d,
        });
        let t = dev.submit(&p).unwrap();
        assert_eq!(dev.wait(t, None).status, Ok(()));
        assert!(
            at(a.off + (4 << 20), 1 << 20)
                .of(dev.host())
                .unwrap()
                .iter()
                .all(|x| *x == round + 1)
        );
        least_locked = least_locked.min(rss_kib());
        pin(&ra, false, true).unwrap();
        most_back = most_back.max(rss_kib());
        backs.push(rss_kib());
        assert!(a.of(dev.host()).unwrap().iter().all(|x| *x == 0));
    }
    println!(
        "20 rounds of 32 MiB: at least {least_locked} KiB locked, at most {most_back} KiB \
         given back ({back} KiB before them); after each round: {backs:?}"
    );
    assert!(
        most_back + (16 << 10) <= least_locked,
        "a range given back is still in the process"
    );
    // (what the runtime keeps for itself moves by megabytes from round to round; the least
    // of the last rounds is not above the least of the first: nothing is left behind)
    let least = |v: &[u64]| v.iter().copied().min().unwrap_or(0);
    assert!(
        least(&backs[15..]) < least(&backs[..5]) + (4 << 10),
        "the rounds left memory behind: {backs:?}"
    );
    pin(&ra, true, false).unwrap();
    // the same range locked twice is the runtime's to refuse; the adapter goes on
    println!(
        "a second lock of a locked range: {:?}",
        pin(&ra, true, false)
    );
    pin(&ra, false, true).unwrap();
    drop(ask);
    worker.join().unwrap();
    // a restore: the arena is zeros, its head locked again, and copies work
    h.of_mut(dev.host_mut()).unwrap().fill(1);
    dev.restore().unwrap();
    assert!(dev.host().iter().step_by(4096).all(|x| *x == 0));
    let out = selftest::run(&mut dev).unwrap();
    assert_eq!(selftest::digest(&out), selftest::EXPECTED_DIGEST);
    // an arena that is one pinned allocation names nothing
    drop(dev);
    let dev = GpuDevice::<R>::new(0, selftest::ARENAS, &R::IMAGE).unwrap();
    assert!(dev.host_range(at(1 << 20, 4096)).is_none());
}

/// What a copy between host memory and the card costs by how its host range is locked: in
/// one locked range, across the end of one locked range into the next (two locks side by
/// side), and in a range that is not locked. The bytes are checked wherever the runtime
/// takes the copy; a refusal is printed (HIP refuses a copy across two locks).
fn copies_by_how_their_host_range_is_locked<R: Card + Send>() {
    let _card = card();
    const HEAD: u64 = 1 << 20;
    const RANGE: u64 = 16 << 20;
    const LEN: u64 = 4 << 20;
    let arenas = ArenaSizes {
        device: 80 << 20,
        host: 256 << 20,
    };
    let mut dev = GpuDevice::<R>::new_lazy(0, arenas, &R::IMAGE, HEAD).unwrap();
    let at = |off: u64, len: u64| HostBuf::new(off, len);
    let (a, b, c) = (
        at(HEAD, RANGE),
        at(HEAD + RANGE, RANGE),
        at(HEAD + 2 * RANGE, 2 * RANGE),
    );
    let mut maker = dev.extent_maker().unwrap();
    for r in [a, b] {
        maker.pin(&dev.host_range(r).unwrap()).unwrap();
    }
    let d = DevBuf::new(1 << 20, LEN);
    let cases = [
        (
            "in one locked range",
            at(a.off + (1 << 20), LEN),
            at(a.off + (8 << 20), LEN),
        ),
        (
            "across two locked ranges",
            at(b.off - LEN / 2, LEN),
            at(b.off + (8 << 20), LEN),
        ),
        (
            "in a range that is not locked",
            at(c.off + (1 << 20), LEN),
            at(c.off + (16 << 20), LEN),
        ),
    ];
    for (name, h, back) in cases {
        for (i, x) in h.of_mut(dev.host_mut()).unwrap().iter_mut().enumerate() {
            *x = (i as u8).wrapping_mul(29).wrapping_add(3);
        }
        let mut p = Plan::new();
        p.main(Op::Upload { dst: d, src: h });
        p.main(Op::Download { dst: back, src: d });
        let mut times = Vec::new();
        let mut status = Ok(());
        for _ in 0..40 {
            let t = std::time::Instant::now();
            match dev.submit(&p) {
                Ok(ticket) => {
                    let submit = t.elapsed();
                    status = dev.wait(ticket, None).status;
                    times.push((submit.as_secs_f64() * 1e3, t.elapsed().as_secs_f64() * 1e3));
                }
                Err(e) => status = Err(e),
            }
            if status.is_err() {
                break;
            }
        }
        match status {
            Ok(()) => {
                assert!(
                    h.of(dev.host()).unwrap() == back.of(dev.host()).unwrap(),
                    "{name}"
                );
                times.sort_by(|x, y| x.1.total_cmp(&y.1));
                let m = times[times.len() / 2];
                println!(
                    "4 MiB up and down {name}: submit {:.3} ms, done {:.3} ms (median of 40)",
                    m.0, m.1
                );
            }
            Err(e) => println!("4 MiB up and down {name}: refused: {e:?}"),
        }
    }
}

/// Every test above, on one runtime.
macro_rules! tests_on {
    ($m:ident, $rt:ty, $why:literal) => {
        mod $m {
            #![allow(clippy::wildcard_imports, reason = "the tests of the parent module")]
            use super::*;

            #[test]
            #[ignore = $why]
            fn pyramid_matches_the_definition_on_the_card() {
                super::pyramid_matches_the_definition_on_the_card::<$rt>();
            }

            #[test]
            #[ignore = $why]
            fn recorded_run_on_the_card_replays() {
                super::recorded_run_on_the_card_replays::<$rt>();
            }

            #[test]
            #[ignore = $why]
            fn repeated_plans_and_a_timed_wait() {
                super::repeated_plans_and_a_timed_wait::<$rt>();
            }

            #[test]
            #[ignore = $why]
            fn upload2d_lands_at_its_pitch() {
                super::upload2d_lands_at_its_pitch::<$rt>();
            }

            #[test]
            #[ignore = $why]
            fn events_order_streams_in_one_plan_and_across_plans() {
                super::events_order_streams_in_one_plan_and_across_plans::<$rt>();
            }

            #[test]
            #[ignore = $why]
            fn plans_in_flight_complete_in_any_order() {
                super::plans_in_flight_complete_in_any_order::<$rt>();
            }

            #[test]
            #[ignore = $why]
            fn timing_events_report_device_time() {
                super::timing_events_report_device_time::<$rt>();
            }

            #[test]
            #[ignore = $why]
            fn launch_out_of_resources_fails_the_plan_only() {
                super::launch_out_of_resources_fails_the_plan_only::<$rt>();
            }

            #[test]
            #[ignore = $why]
            fn device_fault_is_lost_and_poisons_the_process() {
                super::device_fault_is_lost_and_poisons_the_process::<$rt>();
            }

            #[test]
            #[ignore = $why]
            fn restore_does_not_leak_the_pinned_arena() {
                super::restore_does_not_leak_the_pinned_arena::<$rt>();
            }

            #[test]
            #[ignore = $why]
            fn ten_thousand_plans_without_growth() {
                super::ten_thousand_plans_without_growth::<$rt>();
            }

            #[test]
            #[ignore = $why]
            fn extents_come_and_go_from_a_second_thread() {
                super::extents_come_and_go_from_a_second_thread::<$rt>();
            }

            #[test]
            #[ignore = $why]
            fn a_share_is_made_and_freed_by_the_maker() {
                super::a_share_is_made_and_freed_by_the_maker::<$rt>();
            }

            #[test]
            #[ignore = $why]
            fn a_lazy_host_arena_is_locked_by_range() {
                super::a_lazy_host_arena_is_locked_by_range::<$rt>();
            }

            #[test]
            #[ignore = $why]
            fn copies_by_how_their_host_range_is_locked() {
                super::copies_by_how_their_host_range_is_locked::<$rt>();
            }

            #[test]
            #[ignore = $why]
            fn float_kernels_on_the_card_equal_the_reference_adapter() {
                super::float_parity::float_kernels_on_the_card_equal_the_reference_adapter::<$rt>();
            }
        }
    };
}

tests_on!(cuda, Cuda, "needs an NVIDIA card and its driver");
tests_on!(hip, Hip, "needs an AMD card and ROCm");
