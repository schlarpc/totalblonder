//! Which bytes of the picture stores a launch may read, and the check that nothing else
//! reaches a result.
//!
//! The kernels that read pictures (`k_pyr`, `k_mbstat`, `k_me`, `k_mvsmooth`, `k_xf` and their
//! variants) load packed words, and a load may run a few bytes over the end of a row
//! (`kernels.h`, above `me_search`): into the next row, into the plane of another session or
//! slot, or into the guard bytes around the buffer. That is sound only if the bytes outside
//! the session's own planes never reach a result. This module states, per kernel and session,
//! the planes the session's threads may read ([`planes`]) and how far outside a plane a load
//! may reach ([`Plane::before`], [`Plane::after`]), and checks both on the kernels' real code:
//!
//! - **No foreign byte reaches a result.** Before a launch of one of these kernels, each
//!   listed session is run on its own, twice, with every byte around the launch's buffers
//!   that is neither one of the session's planes nor one of the launch's other buffers set to
//!   a pattern and then to the pattern's complement. The two runs must leave the same bytes
//!   everywhere else, and must leave the pattern alone. Then the memory is put back and the
//!   launch runs as the plan asked. A difference is a [`IsolationReport::findings`] entry.
//! - **No load reaches further than stated.** With the feature `asan` the same runs mark the
//!   bytes beyond the stated reach as unaddressable (AddressSanitizer's manual poisoning, in
//!   granules of eight bytes), so a load beyond it ends the process with the sanitizer's
//!   report.
//!
//! What this does not see: a byte of the session's own plane that a load reads from the wrong
//! row (the candidate masks of the search answer for those; `tests/motion.rs` compares
//! `k_mvsmooth` with a model, and the decoders of the gate decode what `k_xf` predicted), and
//! the other buffers of a launch, which are allowed whole.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use tb_device::DevBuf;
use tb_device::kernel::{BufsRef, Kernel};
use tb_kernel_abi::{Geo, ME_MAX_RANGE2, PIC_B, PIC_I, SL_CUR, SL_REC, SessPar};

/// What [`crate::RefDevice::check_isolation`] has seen so far.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IsolationReport {
    /// Single-session runs made, by kernel.
    pub runs: BTreeMap<&'static str, u64>,
    /// Bytes set to the pattern, over all runs.
    pub poisoned: u64,
    /// Every dependence on a foreign byte and every write outside the launch's buffers, in
    /// words. Empty when the kernels keep the rule.
    pub findings: Vec<String>,
}

/// The shared report of a device that checks isolation.
pub type IsolationHandle = Arc<Mutex<IsolationReport>>;

/// One plane a session's threads may read: `len` bytes at `off`, and how many bytes before
/// its first and after its last byte a packed load may touch without using them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plane {
    /// First byte, as an offset into the device memory.
    pub off: u64,
    /// Bytes.
    pub len: u64,
    /// Bytes before the plane a load may touch.
    pub before: u64,
    /// Bytes after the plane a load may touch.
    pub after: u64,
}

/// A launch of a kernel that reads pictures, as this check needs it.
pub(crate) struct Subject {
    /// The session list (`int`) and how many entries the launch uses.
    pub list: DevBuf,
    pub na: i32,
    /// The `SessPar` records.
    pub par: DevBuf,
    /// The picture stores the launch names: allowed only as [`planes`].
    pub stores: Vec<DevBuf>,
}

/// The widest reach of the quarter-resolution search before a row of its reference
/// (`me_search`: `rp[-nwx]`), for the range the kernel clamps to.
fn reach2(g: &Geo) -> u64 {
    let r = g.range2.clamp(0, ME_MAX_RANGE2);
    4 * u64::from(r.unsigned_abs().div_ceil(4))
}

fn plane(base: DevBuf, index: u64, stride: u64, len: u64, before: u64, after: u64) -> Plane {
    Plane {
        off: base.off + index * stride,
        len,
        before,
        after,
    }
}

/// The reference slots a picture of this type predicts from.
fn ref_slots(p: &SessPar) -> Vec<u8> {
    match p.pic_type {
        PIC_I => Vec::new(),
        PIC_B => vec![p.fwd, p.bwd],
        _ => vec![p.fwd],
    }
}

fn me_planes(g: &Geo, b: &BufsRef, p: &SessPar, s: u64, search: bool) -> Vec<Plane> {
    let n = u64::from(g.n.unsigned_abs());
    let ysz = u64::from(g.w.unsigned_abs()) * u64::from(g.h.unsigned_abs());
    let mut v = vec![plane(
        b.ring_y,
        u64::from(p.cur) * n + s,
        b.ring_stride,
        ysz,
        0,
        0,
    )];
    if search {
        v.push(plane(b.cur1, s, ysz / 4, ysz / 4, 0, 0));
        v.push(plane(b.cur2, s, ysz / 16, ysz / 16, 0, 0));
    }
    for slot in ref_slots(p) {
        let i = u64::from(slot) * n + s;
        if search {
            // the full- and half-sample windows start at (x - 1) & !3 and are six words long
            v.push(plane(b.ref_y, i, ysz, ysz, 4, 4));
            v.push(plane(b.ref_y1, i, ysz / 4, ysz / 4, 4, 4));
            // rp[-nwx] .. rp[nwx + 1] around a block of one word
            let r = reach2(g);
            v.push(plane(b.ref_y2, i, ysz / 16, ysz / 16, r, r + 4));
        } else {
            // hp16x: five words from x & !3
            v.push(plane(b.ref_y, i, ysz, ysz, 0, 4));
        }
    }
    v
}

fn xf_planes(g: &Geo, b: &BufsRef, p: &SessPar, s: u64) -> Vec<Plane> {
    let n = u64::from(g.n.unsigned_abs());
    let ysz = u64::from(g.w.unsigned_abs()) * u64::from(g.h.unsigned_abs());
    let csz = ysz / 4;
    let c = u64::from(p.cur) * n + s;
    let mut v = vec![
        plane(b.ring_y, c, b.ring_stride, ysz, 0, 0),
        plane(b.ring_u, c, b.ring_stride, csz, 0, 0),
        plane(b.ring_v, c, b.ring_stride, csz, 0, 0),
    ];
    for slot in ref_slots(p) {
        let i = u64::from(slot) * n + s;
        // mc_row8: three words from x & !3
        v.push(plane(b.ref_y, i, ysz, ysz, 0, 4));
        v.push(plane(b.ref_u, i, csz, csz, 0, 4));
        v.push(plane(b.ref_v, i, csz, csz, 0, 4));
    }
    v
}

/// The planes the threads of session `s` (parameters `p`) may read in a launch of `k`, or
/// `None` for a kernel that reads no pictures by session (it is not checked).
pub fn planes(k: &Kernel, p: &SessPar, s: u32) -> Option<Vec<Plane>> {
    let s = u64::from(s);
    Some(match k {
        Kernel::Pyr(a) => {
            let slot = match a.ssel {
                SL_CUR => p.cur,
                SL_REC => p.rec,
                _ => 0,
            };
            let len = u64::from(a.sw.unsigned_abs()) * u64::from(a.sh.unsigned_abs());
            let i = u64::from(slot) * u64::from(a.n.unsigned_abs()) + s;
            vec![plane(a.src, i, a.sstride, len, 0, 0)]
        }
        Kernel::MbStat(a) => mbstat_planes(&a.g, a.ring_y, a.ring_stride, p, s),
        Kernel::MbStatAcc(a) => mbstat_planes(&a.g, a.ring_y, a.ring_stride, p, s),
        Kernel::Me(a) => me_planes(&a.g, &a.b, p, s, true),
        Kernel::MeAcc(a) => me_planes(&a.g, &a.b, p, s, true),
        Kernel::MvSmooth(a) => me_planes(&a.g, &a.b, p, s, false),
        Kernel::MvSmoothAcc(a) => me_planes(&a.g, &a.b, p, s, false),
        Kernel::Xf(a) => xf_planes(&a.g, &a.b, p, s),
        Kernel::Xf16(a) => xf_planes(&a.g, &a.b, p, s),
        Kernel::Xf32(a) => xf_planes(&a.g, &a.b, p, s),
        Kernel::Xf64(a) => xf_planes(&a.g, &a.b, p, s),
        _ => return None,
    })
}

fn mbstat_planes(g: &Geo, ring_y: DevBuf, stride: u64, p: &SessPar, s: u64) -> Vec<Plane> {
    let n = u64::from(g.n.unsigned_abs());
    let ysz = u64::from(g.w.unsigned_abs()) * u64::from(g.h.unsigned_abs());
    vec![plane(ring_y, u64::from(p.cur) * n + s, stride, ysz, 0, 0)]
}

fn stores_of(b: &BufsRef) -> Vec<DevBuf> {
    vec![
        // the ring is one allocation: its three handles overlap
        DevBuf::new(b.ring_y.off, b.ring_v.end().saturating_sub(b.ring_y.off)),
        b.cur1,
        b.cur2,
        b.ref_y,
        b.ref_u,
        b.ref_v,
        b.ref_y1,
        b.ref_y2,
    ]
}

/// The launch as a subject of the check, or `None` for a kernel that is not checked.
pub(crate) fn subject(k: &Kernel) -> Option<Subject> {
    let of = |list, na, par, stores| Subject {
        list,
        na,
        par,
        stores,
    };
    Some(match k {
        Kernel::Pyr(a) => of(a.list, a.na, a.par, vec![a.src]),
        Kernel::MbStat(a) => of(a.list, a.na, a.par, vec![a.ring_y]),
        Kernel::MbStatAcc(a) => of(a.list, a.na, a.par, vec![a.ring_y]),
        Kernel::Me(a) => of(a.list, a.na, a.par, stores_of(&a.b)),
        Kernel::MeAcc(a) => of(a.list, a.na, a.par, stores_of(&a.b)),
        Kernel::MvSmooth(a) => of(a.list, a.na, a.par, stores_of(&a.b)),
        Kernel::MvSmoothAcc(a) => of(a.list, a.na, a.par, stores_of(&a.b)),
        Kernel::Xf(a) => of(a.list, a.na, a.par, stores_of(&a.b)),
        Kernel::Xf16(a) => of(a.list, a.na, a.par, stores_of(&a.b)),
        Kernel::Xf32(a) => of(a.list, a.na, a.par, stores_of(&a.b)),
        Kernel::Xf64(a) => of(a.list, a.na, a.par, stores_of(&a.b)),
        _ => return None,
    })
}

/// The same launch for the first entry of its list only.
pub(crate) fn single(k: &Kernel) -> Kernel {
    let mut k = *k;
    match &mut k {
        Kernel::Pyr(a) => a.na = 1,
        Kernel::MbStat(a) => a.na = 1,
        Kernel::MbStatAcc(a) => a.na = 1,
        Kernel::Me(a) => a.na = 1,
        Kernel::MeAcc(a) => a.na = 1,
        Kernel::MvSmooth(a) => a.na = 1,
        Kernel::MvSmoothAcc(a) => a.na = 1,
        Kernel::Xf(a) => a.na = 1,
        Kernel::Xf16(a) => a.na = 1,
        Kernel::Xf32(a) => a.na = 1,
        Kernel::Xf64(a) => a.na = 1,
        _ => {}
    }
    k
}

/// Every buffer the launch names.
pub(crate) fn named(k: &Kernel) -> Vec<DevBuf> {
    let v = std::cell::RefCell::new(Vec::new());
    k.bufs_all(&|b: DevBuf| {
        v.borrow_mut().push(b);
        true
    });
    v.into_inner()
}

/// Period of the pattern in bytes: a prime, so that rows, words and planes all see it shift.
const PERIOD: usize = 251;

/// The pattern byte of device offset `at`: different in neighboring bytes and words.
pub(crate) fn pattern(at: usize, complement: bool) -> u8 {
    let i = at % PERIOD;
    let b = (i.wrapping_mul(167).wrapping_add(i >> 3).wrapping_add(13)) as u8;
    if complement { !b } else { b }
}

/// Write the pattern of device offsets `at ..` into `dst`.
pub(crate) fn fill_pattern(dst: &mut [u8], at: usize, complement: bool) {
    let mut table = [0u8; 2 * PERIOD];
    for (i, t) in table.iter_mut().enumerate() {
        *t = pattern(i, complement);
    }
    let mut at = at % PERIOD;
    let mut dst = dst;
    while !dst.is_empty() {
        let n = dst.len().min(PERIOD);
        let (head, rest) = dst.split_at_mut(n);
        head.copy_from_slice(&table[at..at + n]);
        at = (at + n) % PERIOD;
        dst = rest;
    }
}

/// The maximal runs of `mask` that equal `value`.
pub(crate) fn runs(mask: &[bool], value: bool) -> Vec<std::ops::Range<usize>> {
    let mut v = Vec::new();
    let mut i = 0;
    while i < mask.len() {
        let j = mask[i..]
            .iter()
            .position(|m| *m != mask[i])
            .map_or(mask.len(), |d| i + d);
        if mask[i] == value {
            v.push(i..j);
        }
        i = j;
    }
    v
}

/// `mask[i]` for every byte of `[lo, lo + mask.len())` that `r` covers.
pub(crate) fn mark(mask: &mut [bool], lo: u64, off: u64, len: u64, value: bool) {
    let a = off.max(lo) - lo;
    let b = (off + len).max(lo) - lo;
    let (a, b) = (
        usize::try_from(a).unwrap_or(usize::MAX).min(mask.len()),
        usize::try_from(b).unwrap_or(usize::MAX).min(mask.len()),
    );
    if a < b {
        mask[a..b].fill(value);
    }
}

#[cfg(feature = "asan")]
mod shadow {
    use std::ffi::c_void;
    // AddressSanitizer's interface (sanitizer/asan_interface.h); the runtime is linked with
    // the feature `asan` (build.rs).
    unsafe extern "C" {
        fn __asan_poison_memory_region(addr: *const c_void, size: usize);
        fn __asan_unpoison_memory_region(addr: *const c_void, size: usize);
    }
    pub(crate) fn poison(bytes: &[u8]) {
        // SAFETY: marks the bytes of a live slice in the sanitizer's shadow; no memory of the
        // program is read or written.
        unsafe { __asan_poison_memory_region(bytes.as_ptr().cast(), bytes.len()) }
    }
    pub(crate) fn unpoison(bytes: &[u8]) {
        // SAFETY: as above.
        unsafe { __asan_unpoison_memory_region(bytes.as_ptr().cast(), bytes.len()) }
    }
}
#[cfg(not(feature = "asan"))]
mod shadow {
    pub(crate) fn poison(_: &[u8]) {}
    pub(crate) fn unpoison(_: &[u8]) {}
}

/// Make the runs of `reachable == false` in `window` unaddressable for the kernels (feature
/// `asan`; nothing otherwise).
pub(crate) fn fence(window: &[u8], reachable: &[bool]) {
    if cfg!(feature = "asan") {
        for r in runs(reachable, false) {
            shadow::poison(&window[r]);
        }
    }
}

/// Undo [`fence`].
pub(crate) fn unfence(window: &[u8]) {
    shadow::unpoison(window);
}

/// The session's parameters, from the device.
pub(crate) fn par_of(dev: &[u8], par: DevBuf, s: u32) -> Option<SessPar> {
    let at = usize::try_from(par.off).ok()? + s as usize * size_of::<SessPar>();
    dev.get(at..at + size_of::<SessPar>())
        .map(bytemuck::pod_read_unaligned)
}
