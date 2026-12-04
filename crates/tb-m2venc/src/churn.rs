//! `--driver-churn` and `memtime`: what device memory costs at run time on a card.
//!
//! An encoder whose memory comes and goes takes it from the driver on a thread beside the
//! tick loop ([`tb_device_gpu::ExtentMaker`]). [`DriverChurn`] is that thread at its worst: it
//! allocates, clears, holds and frees a block again and again while the run's ticks go on, and
//! reports how long the driver took; the run's own report says what the ticks saw of it.
//! [`mem_times`] times the device-side copies and fills that moving a batch between
//! allocations is made of.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tb_device::plan::{Op, Plan};
use tb_device::{ArenaSizes, DevBuf, Device, DeviceError};
use tb_device_gpu::{ExtentMaker, GpuDevice, GpuError, Runtime};

/// Milliseconds of a set of calls.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Times {
    /// How many.
    pub n: usize,
    /// The shortest.
    pub min: f64,
    /// The mean.
    pub mean: f64,
    /// The 99th percentile.
    pub p99: f64,
    /// The longest.
    pub max: f64,
}

impl Times {
    /// Of these durations in milliseconds.
    pub fn of(ms: &mut [f64]) -> Self {
        if ms.is_empty() {
            return Self::default();
        }
        ms.sort_by(f64::total_cmp);
        let n = ms.len();
        Self {
            n,
            min: ms[0],
            mean: ms.iter().sum::<f64>() / n as f64,
            p99: ms[((n as f64 * 0.99) as usize).min(n - 1)],
            max: ms[n - 1],
        }
    }
}

impl std::fmt::Display for Times {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "min {:.3} mean {:.3} p99 {:.3} max {:.3}",
            self.min, self.mean, self.p99, self.max
        )
    }
}

/// What a churn thread saw.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChurnReport {
    /// MiB per allocation.
    pub mib: u64,
    /// Milliseconds each was held.
    pub hold_ms: u64,
    /// `alloc`: the allocation and its clear, waited for.
    pub alloc: Times,
    /// The first `alloc` (the driver has nothing of this size to hand out again yet).
    pub first_alloc_ms: f64,
    /// `free`.
    pub free: Times,
    /// MiB of host memory page-locked in each cycle (0: none), and whether pages were put
    /// under them first.
    pub lock_mib: u64,
    /// See `lock_mib`.
    pub touched: bool,
    /// Putting the pages under the range, where asked.
    pub touch: Times,
    /// The lock (`cuMemHostRegister`, `hipHostRegister`).
    pub lock: Times,
    /// Ending the lock and giving the pages back.
    pub unlock: Times,
    /// The call that ended the churn early, if one failed.
    pub error: Option<String>,
}

impl ChurnReport {
    /// The report's line.
    pub fn line(&self) -> String {
        format!(
            "driver churn: {} MiB held {} ms, {} cycles; alloc ms: {} first {:.3}; free ms: {}{}",
            self.mib,
            self.hold_ms,
            self.alloc.n,
            self.alloc,
            self.first_alloc_ms,
            self.free,
            if self.lock_mib > 0 {
                format!(
                    "; host lock of {} MiB{} ms: {}; touch ms: {}; unlock ms: {}",
                    self.lock_mib,
                    if self.touched { " (touched first)" } else { "" },
                    self.lock,
                    self.touch,
                    self.unlock
                )
            } else {
                String::new()
            } + &self
                .error
                .as_ref()
                .map(|e| format!("; stopped by: {e}"))
                .unwrap_or_default()
        )
    }
}

/// A thread that allocates `mib` MiB of device memory, holds them `hold_ms` and frees them,
/// until it is stopped.
#[derive(Debug)]
pub struct DriverChurn {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<ChurnReport>,
}

impl DriverChurn {
    /// Start it.
    pub fn start<R: Runtime + Send>(
        mut maker: ExtentMaker<R>,
        mib: u64,
        hold_ms: u64,
        lock: Option<(u64, bool)>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            let (mut allocs, mut frees) = (Vec::new(), Vec::new());
            let (mut touches, mut locks, mut unlocks) = (Vec::new(), Vec::new(), Vec::new());
            let (lock_mib, touched) = lock.unwrap_or((0, false));
            let range = (lock_mib > 0)
                .then(|| tb_device_gpu::HostRange::detached(lock_mib << 20))
                .flatten();
            let mut error = None;
            let ms = |t: Instant| t.elapsed().as_secs_f64() * 1e3;
            let fail = |e: GpuError| Some(e.to_string());
            while !stopped.load(Ordering::Relaxed) {
                let t = Instant::now();
                // (`TB_CHURN_RAW`: the allocation without its clear, to tell the two apart)
                let made = if std::env::var_os("TB_CHURN_RAW").is_some() {
                    maker.alloc_uncleared(mib << 20)
                } else {
                    maker.alloc(mib << 20)
                };
                let mem = match made {
                    Ok(m) => m,
                    Err(e) => {
                        error = fail(e);
                        break;
                    }
                };
                allocs.push(ms(t));
                let mut locked = false;
                if let Some(r) = range.as_ref() {
                    if touched {
                        let t = Instant::now();
                        r.populate();
                        touches.push(ms(t));
                    }
                    let t = Instant::now();
                    match maker.pin(r) {
                        Ok(()) => locked = true,
                        Err(e) => error = fail(e),
                    }
                    locks.push(ms(t));
                }
                std::thread::sleep(Duration::from_millis(hold_ms));
                if let Some(r) = range.as_ref() {
                    let t = Instant::now();
                    if let Err(e) = maker.unpin(r, locked) {
                        error = fail(e);
                    }
                    unlocks.push(ms(t));
                }
                let t = Instant::now();
                if let Err(e) = maker.free(mem) {
                    error = fail(e);
                    break;
                }
                frees.push(ms(t));
            }
            ChurnReport {
                mib,
                hold_ms,
                first_alloc_ms: allocs.first().copied().unwrap_or(0.0),
                alloc: Times::of(&mut allocs),
                free: Times::of(&mut frees),
                lock_mib,
                touched,
                touch: Times::of(&mut touches),
                lock: Times::of(&mut locks),
                unlock: Times::of(&mut unlocks),
                error,
            }
        });
        Self { stop, thread }
    }

    /// Stop it after the cycle it is in and take its report.
    pub fn finish(self) -> ChurnReport {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.join().unwrap_or_else(|_| ChurnReport {
            error: Some("the churn thread panicked".to_owned()),
            ..ChurnReport::default()
        })
    }
}

/// One timed kind of plan.
#[derive(Clone, Debug, PartialEq)]
pub struct MemTime {
    /// What ("copy", "fill").
    pub what: &'static str,
    /// Bytes moved or set.
    pub bytes: u64,
    /// Median of the repetitions, submit to completion, milliseconds.
    pub median_ms: f64,
    /// The shortest.
    pub min_ms: f64,
    /// The longest.
    pub max_ms: f64,
}

impl MemTime {
    /// GiB per second at the median.
    pub fn gib_per_s(&self) -> f64 {
        self.bytes as f64 / (1u64 << 30) as f64 / (self.median_ms * 1e-3)
    }
}

/// The arenas [`mem_times`] needs.
pub const MEM_TIME_ARENAS: ArenaSizes = ArenaSizes {
    device: 16 << 20,
    host: 1 << 20,
};

/// Time on the card, `reps` times each, submit to completion: a device-to-device copy of
/// 32 MiB and of 128 MiB between two allocations (extents), a fill of 256 MiB, and eight of
/// the copies with a download behind them. `dev` has
/// the arenas [`MEM_TIME_ARENAS`] and no extents yet.
pub fn mem_times<R: Runtime + Send>(
    dev: &mut GpuDevice<R>,
    reps: usize,
) -> Result<Vec<MemTime>, String> {
    const EXT: u64 = 256 << 20;
    let all = dev.set_extents(EXT, 2).map_err(|e| e.to_string())?;
    let mut maker = dev.extent_maker().map_err(|e| e.to_string())?;
    // The maker on a thread of its own, as in a run.
    let made = std::thread::spawn(move || {
        let a = maker.alloc(EXT);
        let b = maker.alloc(EXT);
        (maker, a, b)
    })
    .join()
    .map_err(|_| "the maker's thread panicked".to_owned())?;
    let (mut maker, a, b) = made;
    for (k, m) in [a, b].into_iter().enumerate() {
        let m = m.map_err(|e| e.to_string())?;
        dev.extent_adopt(k, m)
            .map_err(|_| "extent refused".to_owned())?;
    }
    let (e0, e1) = (DevBuf::new(all.off, EXT), DevBuf::new(all.off + EXT, EXT));
    let copy = |n: u64| Op::Copy {
        dst: DevBuf::new(e1.off, n),
        src: DevBuf::new(e0.off, n),
    };
    // The last case checks the others: eight copies and a download, whose bytes are on the
    // host only when the copies before it have run. It takes eight times one copy if the
    // wait of a plan that is one copy waits for the copy.
    let read = Op::Download {
        dst: tb_device::HostBuf::new(0, 4096),
        src: DevBuf::new(e1.off, 4096),
    };
    let cases = [
        ("copy", 32u64 << 20, vec![copy(32 << 20)]),
        ("copy", 128 << 20, vec![copy(128 << 20)]),
        ("fill", EXT, vec![Op::Fill { dst: e0, byte: 0 }]),
        (
            "8 copies and a download",
            8 * (128 << 20),
            [vec![copy(128 << 20); 8], vec![read]].concat(),
        ),
    ];
    let time = |dev: &mut GpuDevice<R>| -> Result<Vec<MemTime>, DeviceError> {
        let mut out = Vec::new();
        for (what, bytes, ops) in cases {
            let mut plan = Plan::new();
            for op in ops {
                plan.main(op);
            }
            let mut ms = Vec::with_capacity(reps);
            for rep in 0..reps + 2 {
                let t = Instant::now();
                let ticket = dev.submit(&plan)?;
                dev.wait(ticket, None).status?;
                // (the first two warm the slot and the wait's statistics)
                if rep >= 2 {
                    ms.push(t.elapsed().as_secs_f64() * 1e3);
                }
            }
            ms.sort_by(f64::total_cmp);
            out.push(MemTime {
                what,
                bytes,
                median_ms: ms.get(ms.len() / 2).copied().unwrap_or(0.0),
                min_ms: ms.first().copied().unwrap_or(0.0),
                max_ms: ms.last().copied().unwrap_or(0.0),
            });
        }
        Ok(out)
    };
    let r = time(dev).map_err(|e| e.to_string());
    // Hand the memory back whatever happened (nothing is in flight: every plan was waited
    // for, or the device is lost and frees nothing).
    for k in 0..2 {
        if let Some(m) = dev.extent_release(k) {
            let _ = maker.free(m);
        }
    }
    r
}
