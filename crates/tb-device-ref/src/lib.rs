//! The CPU reference adapter.
//!
//! Executes device plans on the host: the two arenas are ordinary memory, copies are `memcpy`,
//! and a launch calls the kernel compiled from the same source as the device image
//! (`crates/tb-kernel-abi/kernels/tb_kernels_ref.cc` with `crates/tb-kernel-abi/kernels/shim/cuda_runtime.h`), block after block, thread
//! after thread. Everything is synchronous: `submit` runs the plan, `wait` returns its result.
//!
//! It exists so that the whole encoder runs in the Nix sandbox, without a GPU, on the kernels'
//! real arithmetic. It is slow (one host thread) and meant for small pictures.
//!
//! Streams and events need no model here: plans are executed in queue order, which satisfies
//! every ordering a plan can state (an event is recorded before anything waits for it, because
//! the core queues the record first).
//!
//! `unsafe` in this crate: the three calls into the kernel library and the raw copies inside
//! the arenas, each after the plan has been validated.
#![allow(unsafe_code, reason = "FFI adapter: the host build of the kernels")]

use std::ffi::{CStr, c_char, c_int, c_uint, c_void};

use tb_device::plan::{Op, Plan};
use tb_device::{
    ArenaSizes, Completion, DevBuf, Device, DeviceError, ExtentMap, Kernel, Launch, Nanos, Ticket,
};

pub mod isolate;
pub use isolate::{IsolationHandle, IsolationReport};

mod ffi {
    use super::{c_char, c_int, c_uint, c_void};
    // Declared in crates/tb-kernel-abi/kernels/tb_kernels_ref.h.
    unsafe extern "C" {
        pub safe fn tbk_kernel_count() -> c_int;
        pub fn tbk_kernel_name(kernel: c_int) -> *const c_char;
        pub fn tbk_kernel_params(kernel: c_int, sizes: *mut c_uint, max: c_int) -> c_int;
        pub fn tbk_launch(
            kernel: c_int,
            grid: c_uint,
            block: c_uint,
            params: *mut *mut c_void,
        ) -> c_int;
        pub safe fn tbk_sanitized() -> c_int;
        pub safe fn tbk_test_kernel_count() -> c_int;
        pub fn tbk_test_launch(
            kernel: c_int,
            grid: c_uint,
            block: c_uint,
            out: *mut u32,
            arg: c_int,
        ) -> c_int;
    }
}

/// Why the adapter could not be made.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RefError {
    /// The kernel library lacks a kernel the protocol names.
    #[error("the host kernel library has no kernel named {0}")]
    MissingKernel(&'static str),
    /// A kernel's parameters in the library differ from the protocol's record.
    #[error(
        "kernel {name}: the library takes parameters of sizes {lib:?}, the protocol passes {ours:?}"
    )]
    Signature {
        /// The kernel.
        name: &'static str,
        /// Sizes of the C parameters.
        lib: Vec<usize>,
        /// Sizes of the values the protocol passes.
        ours: Vec<usize>,
    },
    /// An arena size does not fit this machine's address space.
    #[error("arena too large")]
    TooLarge,
}

/// Names of the kernels in the library, in its order.
pub fn library_kernels() -> Vec<String> {
    (0..ffi::tbk_kernel_count())
        .filter_map(|i| {
            // SAFETY: `i` is below tbk_kernel_count(), for which the library returns a pointer
            // to a NUL-terminated string literal that lives as long as the program.
            let p = unsafe { ffi::tbk_kernel_name(i) };
            if p.is_null() {
                return None;
            }
            // SAFETY: as above: non-null, NUL-terminated, static.
            Some(unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned())
        })
        .collect()
}

/// Sizes in bytes of the parameters of library kernel `index`.
pub fn library_param_sizes(index: usize) -> Vec<usize> {
    let mut sizes = [0 as c_uint; tb_device::kernel::MAX_ARGS];
    let Ok(k) = c_int::try_from(index) else {
        return Vec::new();
    };
    // SAFETY: `sizes` has MAX_ARGS elements and that is the `max` passed; the library writes
    // at most `max` entries.
    let n = unsafe { ffi::tbk_kernel_params(k, sizes.as_mut_ptr(), sizes.len() as c_int) };
    let n = usize::try_from(n).unwrap_or(0).min(sizes.len());
    sizes[..n].iter().map(|s| *s as usize).collect()
}

/// The host launcher's own test kernels (`tbk_test_launch` in `crates/tb-kernel-abi/kernels/tb_kernels_ref.cc`):
/// small kernels with barriers that check the fibers and shuffles every kernel with barriers
/// runs on, and misuses the launcher must report. Each writes one word per thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LauncherTest {
    /// Three phases through shared memory separated by `__syncthreads`: thread `t` of block `b`
    /// writes `((b << 16) | t) + 1` only if no thread ran ahead of a barrier.
    Sync,
    /// `__shfl_xor_sync` of `(b << 16) | t` with delta `arg`.
    ShflXor,
    /// `__shfl_up_sync` of `(b << 16) | t` with delta `arg`.
    ShflUp,
    /// Inclusive prefix sum over the block of `t * arg + 1`, as `k_ent_rowsum` computes it.
    Scan,
    /// Odd threads wait at `__syncthreads` while even threads shuffle: reported as code -3.
    DivergeKind,
    /// Thread 0 passes one barrier more than the others: reported as code -3.
    DivergeCount,
    /// The lanes shuffle with different deltas: reported as code -3.
    DivergeDelta,
    /// [`LauncherTest::Sync`] run as a plain loop (without the barrier flag): reported as -5.
    SyncUnflagged,
}

impl LauncherTest {
    /// Every test kernel, in the library's order.
    pub const ALL: [LauncherTest; 8] = [
        LauncherTest::Sync,
        LauncherTest::ShflXor,
        LauncherTest::ShflUp,
        LauncherTest::Scan,
        LauncherTest::DivergeKind,
        LauncherTest::DivergeCount,
        LauncherTest::DivergeDelta,
        LauncherTest::SyncUnflagged,
    ];
}

/// Whether the linked kernel library was built with AddressSanitizer (the feature `asan`).
pub fn sanitized() -> bool {
    ffi::tbk_sanitized() != 0
}

/// Number of test kernels in the library (must equal `LauncherTest::ALL.len()`).
pub fn launcher_test_count() -> usize {
    usize::try_from(ffi::tbk_test_kernel_count()).unwrap_or(0)
}

/// Runs a launcher test kernel over `grid` blocks of `block` threads with argument `arg`.
/// Returns one word per thread (block-major), or the launcher's status code (as
/// [`DeviceError::Failed`] carries it: -2 block size, -3 barriers not reached together, -4 no
/// memory, -5 a barrier outside the fibers).
pub fn run_launcher_test(
    test: LauncherTest,
    grid: u32,
    block: u32,
    arg: i32,
) -> Result<Vec<u32>, i32> {
    let n = usize::try_from(u64::from(grid) * u64::from(block)).map_err(|_| -2)?;
    let mut out = vec![0u32; n];
    let k = test as c_int;
    // SAFETY: `k` is a valid test kernel index (the enum follows the library's order; checked
    // by the tests against tbk_test_kernel_count). Each test kernel writes only
    // out[b * block + t] for b < grid, t < block, and `out` has grid * block words; the
    // launcher rejects block sizes outside 1..=1024 before running anything.
    let r = unsafe { ffi::tbk_test_launch(k, grid, block, out.as_mut_ptr(), arg) };
    if r == 0 { Ok(out) } else { Err(r) }
}

/// A device made of host memory and host-compiled kernels.
#[derive(Debug)]
pub struct RefDevice {
    arenas: ArenaSizes,
    /// The device arena and behind it the extents, each at its offsets (an offset into the
    /// device memory is an index here), as u64 words so that every kernel's loads are aligned.
    dev: Vec<u64>,
    /// The extents; none until `set_extents`.
    ext: ExtentMap,
    /// Whether each extent was ever mapped (its memory may hold what a plan wrote).
    ext_used: Vec<bool>,
    /// The host arena.
    host: Vec<u64>,
    /// Foreign regions by slot (memory "on the device" outside the arena: what a decoder's
    /// surfaces are on the card), as u64 words; empty: not bound.
    foreign: Vec<Vec<u64>>,
    /// Library index of each kernel of `Kernel::NAMES`.
    lib_index: Vec<c_int>,
    /// Completions of plans not yet waited for.
    done: Vec<Completion>,
    next_ticket: u64,
    /// A deterministic clock: one tick per executed step.
    clock: u64,
    /// The report of the isolation check, when it is on ([`RefDevice::check_isolation`]).
    isolation: Option<IsolationHandle>,
}

impl RefDevice {
    /// A device with arenas of these sizes, zeroed. Fails when the library and the protocol
    /// disagree about the kernels.
    pub fn new(arenas: ArenaSizes) -> Result<Self, RefError> {
        let words = |bytes: u64| usize::try_from(bytes.div_ceil(8)).map_err(|_| RefError::TooLarge);
        let lib = library_kernels();
        let mut lib_index = Vec::with_capacity(Kernel::NAMES.len());
        for name in Kernel::NAMES {
            let i = lib
                .iter()
                .position(|n| n == name)
                .ok_or(RefError::MissingKernel(name))?;
            lib_index.push(c_int::try_from(i).map_err(|_| RefError::TooLarge)?);
        }
        let d = Self {
            arenas,
            dev: vec![0; words(arenas.device)?],
            ext: ExtentMap::none(arenas.device),
            ext_used: Vec::new(),
            host: vec![0; words(arenas.host)?],
            foreign: Vec::new(),
            lib_index,
            done: Vec::new(),
            next_ticket: 0,
            clock: 0,
            isolation: None,
        };
        tracing::debug!(
            device = arenas.device,
            host = arenas.host,
            "reference device ready"
        );
        Ok(d)
    }

    /// Check, from now on, every launch of a kernel that reads pictures by session: that no
    /// byte outside the session's own planes reaches a result, and (feature `asan`) that no
    /// load reaches further outside a plane than [`isolate::planes`] states. See [`isolate`].
    /// The plans run as without the check (the same results, the same clock); what the check
    /// finds is in the report this returns.
    pub fn check_isolation(&mut self) -> IsolationHandle {
        self.isolation.get_or_insert_with(Default::default).clone()
    }

    /// Bind foreign slot `slot` to a region of `len` zeroed bytes owned by the adapter and
    /// return it for filling: the stand-in for a decoder surface, which handle records of a
    /// plan name with `tb_device::kernel::DevRef::foreign`. A slot bound already is replaced.
    pub fn bind_foreign(&mut self, slot: u16, len: usize) -> &mut [u8] {
        let i = usize::from(slot);
        if self.foreign.len() <= i {
            self.foreign.resize(i + 1, Vec::new());
        }
        // Eight bytes of slack: the kernels load whole 32-bit words up to the row's end.
        self.foreign[i] = vec![0; len.div_ceil(8) + 1];
        &mut bytemuck::cast_slice_mut(&mut self.foreign[i])[..len]
    }

    /// The bytes of a bound foreign slot.
    pub fn foreign(&self, slot: u16) -> Option<&[u8]> {
        let v = self
            .foreign
            .get(usize::from(slot))
            .filter(|v| !v.is_empty())?;
        Some(bytemuck::cast_slice(v))
    }

    /// Unbind every foreign slot.
    pub fn unbind_foreign(&mut self) {
        self.foreign.clear();
    }

    /// Give the device `cap` extents of `ext_len` bytes beyond its arena, none mapped yet
    /// ([`ExtentMap`]); returns the offsets of all of them. Once: `None` when there are
    /// extents already, `ext_len` is 0 or the memory does not fit this machine. The memory of
    /// every extent is taken here (the offsets are indices into one vector); what the card
    /// does at run time, taking an extent's memory and giving it back, is here only the mark
    /// that it is mapped.
    pub fn set_extents(&mut self, ext_len: u64, cap: usize) -> Option<DevBuf> {
        if self.ext.ext_len() != 0 {
            return None;
        }
        let ext = ExtentMap::new(self.arenas.device, ext_len, cap)?;
        // A new vector of zeros (pages the system gives when they are first written: the
        // extents nobody uses cost nothing), with the arena's contents carried over.
        let mut dev = vec![0u64; usize::try_from(ext.end().div_ceil(8)).ok()?];
        dev[..self.dev.len()].copy_from_slice(&self.dev);
        self.dev = dev;
        self.ext_used = vec![false; cap];
        self.ext = ext;
        Some(self.ext.all())
    }

    /// Map extent `k`, cleared. `false` when it is mapped already or is no extent.
    pub fn extent_adopt(&mut self, k: usize) -> bool {
        if !self.ext.set_mapped(k, true) {
            return false;
        }
        // (an extent that was never mapped is zeros still)
        if let (Some(r), Some(true)) = (self.ext.range(k), self.ext_used.get(k).copied()) {
            self.dev_bytes()[r.off as usize..r.end() as usize].fill(0);
        }
        if let Some(u) = self.ext_used.get_mut(k) {
            *u = true;
        }
        true
    }

    /// Unmap extent `k`: a plan that names it is a `BadPlan` from now on. `false` when it is
    /// not mapped.
    pub fn extent_release(&mut self, k: usize) -> bool {
        self.ext.set_mapped(k, false)
    }

    fn dev_bytes(&mut self) -> &mut [u8] {
        bytemuck::cast_slice_mut(&mut self.dev)
    }

    /// Run one launch of a validated plan; the library's status.
    fn launch(&mut self, l: &Launch) -> c_int {
        let base = self.dev.as_mut_ptr() as u64;
        let mut args = l.kernel.resolve(base);
        let mut ptrs = args.pointers();
        let k = self.lib_index[l.kernel.index()];
        // SAFETY: `k` is a library index found by name in `new`. `ptrs` holds one
        // pointer per parameter of that kernel, each to a live value of the
        // parameter's size (`args` outlives the call; sizes are compared with the
        // library's in the tests of this crate). Every address among the values
        // points into `self.dev`, which is not otherwise borrowed during the call
        // and whose regions `Plan::validate_in` has checked against the arena and
        // the mapped extents (all inside `self.dev`: `set_extents`).
        // Job records on the device (the conversion kernels) hold addresses
        // resolved by `UploadRefs` into `self.dev` or a bound foreign region, each
        // checked against its space; they stay valid while the region stays bound,
        // which is the caller's rule on the card as well.
        // What a kernel reads and writes through those addresses is determined by
        // its integer arguments, which the core derives from the same layout; a
        // wrong plan can corrupt the arena's contents or read outside it, as it
        // would on the card.
        unsafe { ffi::tbk_launch(k, l.grid, l.block, ptrs.as_mut_ptr()) }
    }

    /// The isolation check of one launch ([`isolate`]): every listed session on its own,
    /// twice, with the bytes it may not use set to a pattern and to its complement. Leaves
    /// the device memory as it found it.
    fn isolated(&mut self, l: &Launch, report: &IsolationHandle) {
        /// Bytes around the launch's buffers that are part of the check.
        const AROUND: u64 = 4096;
        let Some(sub) = isolate::subject(&l.kernel) else {
            return;
        };
        let name = l.kernel.name();
        let named = isolate::named(&l.kernel);
        let total = self.dev.len() as u64 * 8;
        let lo = named.iter().map(|b| b.off).min().unwrap_or(0);
        let hi = named.iter().map(|b| b.end()).max().unwrap_or(0);
        let (lo, hi) = (lo.saturating_sub(AROUND), (hi + AROUND).min(total));
        let (Ok(wlo), Ok(whi)) = (usize::try_from(lo), usize::try_from(hi)) else {
            return;
        };
        if wlo >= whi {
            return;
        }
        let saved = self.dev_bytes()[wlo..whi].to_vec();
        let sessions: Vec<u32> = (0..sub.na.max(0) as usize)
            .filter_map(|k| {
                let at = usize::try_from(sub.list.off).ok()? + 4 * k;
                let v: i32 = bytemuck::pod_read_unaligned(self.dev_bytes().get(at..at + 4)?);
                u32::try_from(v).ok()
            })
            .collect();
        let one = Launch {
            kernel: isolate::single(&l.kernel),
            grid: l.grid.div_ceil(sub.na.max(1).unsigned_abs()),
            block: l.block,
        };
        let mut found = Vec::new();
        let mut poisoned = 0u64;
        for &s in &sessions {
            let Some(par) = isolate::par_of(self.dev_bytes(), sub.par, s) else {
                continue;
            };
            let Some(planes) = isolate::planes(&l.kernel, &par, s) else {
                continue;
            };
            // usable: what a result may depend on; reachable: what a load may touch
            let mut usable = vec![false; whi - wlo];
            for b in &named {
                isolate::mark(&mut usable, lo, b.off, b.len, true);
            }
            for b in &sub.stores {
                isolate::mark(&mut usable, lo, b.off, b.len, false);
            }
            let mut reachable = usable.clone();
            for p in &planes {
                isolate::mark(&mut usable, lo, p.off, p.len, true);
                let from = p.off.saturating_sub(p.before);
                let len = p.off + p.len + p.after - from;
                isolate::mark(&mut reachable, lo, from, len, true);
            }
            let foreign = isolate::runs(&usable, false);
            let own = isolate::runs(&usable, true);
            let mut out: [Vec<u8>; 2] = [Vec::new(), Vec::new()];
            for (v, kept) in out.iter_mut().enumerate() {
                let dev = self.dev_bytes();
                dev[wlo..whi].copy_from_slice(&saved);
                for r in &foreign {
                    isolate::fill_pattern(
                        &mut dev[wlo + r.start..wlo + r.end],
                        wlo + r.start,
                        v == 1,
                    );
                    poisoned += r.len() as u64;
                }
                if let Ok(at) = usize::try_from(sub.list.off)
                    && let Some(first) = dev.get_mut(at..at + 4)
                {
                    first.copy_from_slice(&(s as i32).to_ne_bytes());
                }
                isolate::fence(&self.dev_bytes()[wlo..whi], &reachable);
                let r = self.launch(&one);
                isolate::unfence(&self.dev_bytes()[wlo..whi]);
                if r != 0 {
                    found.push(format!("{name}, session {s} alone: status {r}"));
                }
                let dev = self.dev_bytes();
                let mut want = Vec::new();
                for r in &foreign {
                    want.resize(r.len(), 0);
                    isolate::fill_pattern(&mut want, wlo + r.start, v == 1);
                    let got = &dev[wlo + r.start..wlo + r.end];
                    if let Some(i) = (0..want.len()).find(|&i| got[i] != want[i]) {
                        found.push(format!(
                            "{name}, session {s}: wrote outside its buffers, at device offset {}",
                            wlo + r.start + i
                        ));
                        break;
                    }
                }
                *kept = dev[wlo..whi].to_vec();
            }
            for r in &own {
                let (x, y) = (&out[0][r.clone()], &out[1][r.clone()]);
                if let Some(i) = (0..x.len()).find(|&i| x[i] != y[i]) {
                    let at = (wlo + r.start + i) as u64;
                    let which = named
                        .iter()
                        .position(|b| b.off <= at && at < b.end())
                        .map_or_else(String::new, |k| format!(" (buffer {k} of the launch)"));
                    found.push(format!(
                        "{name}, session {s}: a result depends on bytes outside the session's \
                         planes, first at device offset {at}{which}"
                    ));
                    break;
                }
            }
        }
        self.dev_bytes()[wlo..whi].copy_from_slice(&saved);
        if let Ok(mut r) = report.lock() {
            *r.runs.entry(name).or_default() += 2 * sessions.len() as u64;
            r.poisoned += poisoned;
            r.findings.extend(found);
        }
    }

    fn run(&mut self, plan: &Plan) -> Result<(), DeviceError> {
        for (i, step) in plan.steps.iter().enumerate() {
            self.clock += 1;
            // The plan was validated: every region lies inside its arena or a mapped extent
            // (all inside `dev`), copy lengths agree.
            match step.op {
                Op::Fill { dst, byte } => {
                    self.dev_bytes()[dst.off as usize..dst.end() as usize].fill(byte);
                }
                Op::Upload { dst, src } => {
                    let (h, d) = (&self.host, &mut self.dev);
                    let h: &[u8] = bytemuck::cast_slice(h);
                    let d: &mut [u8] = bytemuck::cast_slice_mut(d);
                    d[dst.off as usize..dst.end() as usize]
                        .copy_from_slice(&h[src.off as usize..src.end() as usize]);
                }
                Op::Copy { dst, src } => {
                    // validated: equal lengths, inside the device memory, not overlapping
                    self.dev_bytes()
                        .copy_within(src.off as usize..src.end() as usize, dst.off as usize);
                }
                Op::UploadRefs { dst, src, kind } => {
                    let base = self.dev.as_mut_ptr() as u64;
                    let ext = &self.ext;
                    // (a handle names a byte: a region of one)
                    let arena = |off: u64| {
                        ext.segment(DevBuf::new(off, 1))
                            .map(|_| base.wrapping_add(off))
                    };
                    let foreign = &self.foreign;
                    let lookup = |slot: u16| {
                        foreign
                            .get(usize::from(slot))
                            .filter(|v| !v.is_empty())
                            .map(|v| (v.as_ptr() as u64, (v.len() as u64 - 1) * 8))
                    };
                    let h: &[u8] = bytemuck::cast_slice(&self.host);
                    let mut recs = h[src.off as usize..src.end() as usize].to_vec();
                    kind.resolve(&mut recs, &arena, &lookup)
                        .map_err(|what| DeviceError::BadPlan { step: i, what })?;
                    self.dev_bytes()[dst.off as usize..dst.end() as usize].copy_from_slice(&recs);
                }
                Op::Upload2d {
                    dst,
                    dst_pitch,
                    src,
                    src_pitch,
                    width,
                    rows,
                } => {
                    let (h, d) = (&self.host, &mut self.dev);
                    let h: &[u8] = bytemuck::cast_slice(h);
                    let d: &mut [u8] = bytemuck::cast_slice_mut(d);
                    let w = width as usize;
                    for r in 0..rows as usize {
                        let s = src.off as usize + r * src_pitch as usize;
                        let t = dst.off as usize + r * dst_pitch as usize;
                        d[t..t + w].copy_from_slice(&h[s..s + w]);
                    }
                }
                Op::Download { dst, src } => {
                    let (h, d) = (&mut self.host, &self.dev);
                    let h: &mut [u8] = bytemuck::cast_slice_mut(h);
                    let d: &[u8] = bytemuck::cast_slice(d);
                    h[dst.off as usize..dst.end() as usize]
                        .copy_from_slice(&d[src.off as usize..src.end() as usize]);
                }
                Op::Launch(l) => {
                    if let Some(report) = self.isolation.clone() {
                        self.isolated(&l, &report);
                    }
                    let r = self.launch(&l);
                    if r != 0 {
                        return Err(DeviceError::Failed { step: i, code: r });
                    }
                }
                Op::Record(_) | Op::WaitFor(_) => {}
            }
        }
        Ok(())
    }
}

impl Device for RefDevice {
    fn arenas(&self) -> ArenaSizes {
        self.arenas
    }
    fn extent_map(&self) -> Option<&ExtentMap> {
        (self.ext.ext_len() != 0).then_some(&self.ext)
    }
    fn host(&self) -> &[u8] {
        &bytemuck::cast_slice(&self.host)[..self.arenas.host as usize]
    }
    fn host_mut(&mut self) -> &mut [u8] {
        let n = self.arenas.host as usize;
        &mut bytemuck::cast_slice_mut(&mut self.host)[..n]
    }
    fn now(&self) -> Nanos {
        Nanos(self.clock * 1_000)
    }
    fn submit(&mut self, plan: &Plan) -> Result<Ticket, DeviceError> {
        plan.validate_in(self.arenas, &self.ext)?;
        let ticket = Ticket(self.next_ticket);
        self.next_ticket += 1;
        let submitted = self.now();
        let status = self.run(plan);
        if let Err(e) = &status {
            tracing::warn!(error = %e, "plan failed on the reference device");
        }
        self.done.push(Completion {
            ticket,
            status,
            submitted,
            finished: self.now(),
        });
        Ok(ticket)
    }
    fn wait(&mut self, ticket: Ticket, _timeout: Option<Nanos>) -> Completion {
        match self.done.iter().position(|c| c.ticket == ticket) {
            Some(i) => self.done.swap_remove(i),
            None => Completion {
                ticket,
                status: Err(DeviceError::UnknownTicket),
                submitted: self.now(),
                finished: self.now(),
            },
        }
    }
}
