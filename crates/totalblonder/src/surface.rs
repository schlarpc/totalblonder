//! Decoded pictures that stay on the card (SPEC §9; ARCHITECTURE §5.5).
//!
//! A live input decoded on the card's video decoder does not come to the host. The decoder
//! worker leaves each picture in device memory as decoded (NV12 or P010, at the source's
//! size), and the video hub converts it into the encoder's input planes with its own kernels
//! (`crate::devconv`). Two kinds of device memory, by vendor:
//!
//! - **NVIDIA** (CUDA): the hub allocates one *region* per input decoder when it starts and
//!   exports it (CUDA IPC). The worker opens it and copies each decoded surface into a slot
//!   of it, on the card. The memory is the server's: it stays valid whatever the worker does.
//! - **AMD** (HIP): each VA-API surface of the worker is a DMA-BUF; the worker passes its
//!   descriptor once, and the hub maps it (`hipImportExternalMemory`). The mapping keeps the
//!   memory alive; its contents are the worker's to change, as with the shared host memory.
//!
//! Either way a picture is a [`DevicePicture`]: a guard of its slot (given back to the worker
//! when the last reference is dropped) and the geometry the worker declared, which the decoder
//! client validated against the slot and [`DevicePicture::from_frame`] validates against what
//! the kernels read. The worker is not trusted: a picture whose planes do not lie wholly in
//! its memory is never bound, so a kernel never reads outside memory the hub mapped.
//!
//! [`SurfaceDevice`] is what the hub needs of its adapter for this, [`Shares`] the hub's table
//! of mapped memory, and [`Regions`] the hand-over of the hub's answer ([`CardMode`]: exported
//! regions, surfaces, or nothing) from the hub's thread, where the device lives, to the decoder
//! threads.

use crate::memory::{ExtentMem, ExtentSource, HostRange};
use std::os::fd::AsFd;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use tb_decoder_client::{DeviceFrame, Place, Surface, VideoFrame};
use tb_device_gpu::{GpuDevice, IPC_HANDLE_BYTES, Runtime, ShareId};
use tb_device_ref::RefDevice;
use tb_engine::device::{Guarded, TickDevice};
use tb_media::{Matrix, PixelFormat, Range, VideoFrameDesc};

/// Where a picture's samples are.
#[derive(Debug)]
enum Mem {
    /// A slot of the decoder worker's device pool; dropping it gives the slot back.
    Frame(DeviceFrame),
    /// Host memory: a picture decoded in software. The hub uploads it into its staging area
    /// on the device for the tick that converts it.
    Bytes(Vec<u8>),
}

/// The buffers of pictures in host memory that are no longer shown, kept for the next ones.
///
/// A picture in host memory is megabytes (6.2 MB at 1080 lines and 10 bits), which the
/// allocator takes from the system and gives back to it with a system call each. The
/// decoder threads make such pictures; the video hub's thread is where the last reference
/// to one usually goes, in a tick. Until 2026-12-04 the buffer was freed there: the turn of
/// a program whose input's pictures came through host memory took 13 ms of the tick thread
/// when a run of them went at once, and a tick of programs that had nothing to do with it
/// ended late (nixark, STATUS §1.6u). Now whoever drops a picture only puts its buffer
/// here (a lock and a push), and the decoder threads take their buffers from here and
/// free what is more than [`HOST_BUFS_KEPT`] ([`trim_host_bufs`]): no thread but a decoder's
/// asks the system for a picture's memory or gives it back.
static HOST_BUFS: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());

/// Buffers kept for the next pictures at most (the rest is freed by a decoder thread).
pub const HOST_BUFS_KEPT: usize = 48;

/// A buffer smaller than this is not kept: the allocator has it without the system.
const HOST_BUF_LEAST: usize = 64 << 10;

/// An empty buffer that holds `len` bytes without growing: one a dropped picture left, if
/// one fits (not more than twice the size), else a new one. For the thread that makes a
/// picture in host memory (a decoder's).
fn host_buf(len: usize) -> Vec<u8> {
    let found = {
        let mut kept = HOST_BUFS.lock().unwrap_or_else(PoisonError::into_inner);
        kept.iter()
            .position(|b| b.capacity() >= len && b.capacity() / 2 <= len)
            .map(|i| kept.swap_remove(i))
    };
    match found {
        Some(mut b) => {
            b.clear();
            b
        }
        None => Vec::with_capacity(len),
    }
}

/// Frees the kept buffers beyond [`HOST_BUFS_KEPT`], the oldest first. Called by the decoder
/// threads (about once a second each, and whenever one makes a picture in host memory): the
/// system calls of the frees are theirs. Returns how many were freed.
pub fn trim_host_bufs() -> usize {
    let extra: Vec<Vec<u8>> = {
        let mut kept = HOST_BUFS.lock().unwrap_or_else(PoisonError::into_inner);
        let n = kept.len().saturating_sub(HOST_BUFS_KEPT);
        kept.drain(..n).collect()
    };
    extra.len()
}

impl Drop for DevicePicture {
    /// The buffer of a picture in host memory is kept, not freed: see [`HOST_BUFS`].
    fn drop(&mut self) {
        if let Mem::Bytes(b) = &mut self.mem
            && b.capacity() >= HOST_BUF_LEAST
        {
            let b = std::mem::take(b);
            HOST_BUFS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(b);
        }
    }
}

/// One plane of a picture: where it starts in the picture's memory, the bytes from one row to
/// the next, and its rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaneAt {
    /// Byte offset in the picture's memory (the decoder's region, or the surface).
    pub off: u64,
    /// Bytes from one row to the next (a multiple of four).
    pub pitch: u32,
    /// Rows.
    pub rows: u32,
}

impl PlaneAt {
    /// Bytes a kernel may read of the plane: every row at its full pitch.
    pub fn len(&self) -> u64 {
        u64::from(self.pitch) * u64::from(self.rows)
    }

    /// Whether the plane has no bytes.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Why a device frame is not used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Unusable {
    /// Not NV12 or P010, or not two planes.
    #[error("not an NV12 or P010 picture")]
    Format,
    /// Narrower or lower than two samples.
    #[error("picture too small")]
    Size,
    /// A plane offset or pitch that is not a multiple of four bytes (the kernels load words).
    #[error("planes not aligned to four bytes")]
    Unaligned,
    /// A plane's rows at their full pitch do not lie in the picture's memory.
    #[error("planes outside the picture's memory")]
    Bounds,
}

/// A picture's place in its input: which run of the input it is of, and its time in it. A run
/// starts each time the input announces its streams: a new connection, or a file played from
/// its start again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaAt {
    /// The run, counted from 1.
    pub run: u32,
    /// Milliseconds from the run's first picture.
    pub ms: i64,
}

/// A decoded picture in device memory.
#[derive(Debug)]
pub struct DevicePicture {
    /// Width in samples.
    pub width: u32,
    /// Height in samples.
    pub height: u32,
    /// Bytes per sample: 1 (NV12) or 2 (P010).
    pub bps: u32,
    /// The luma plane.
    pub y: PlaneAt,
    /// The interleaved chroma plane.
    pub uv: PlaneAt,
    /// Its two fields are from different instants.
    pub interlaced: bool,
    /// The top field is the earlier one, if interlaced.
    pub top_field_first: bool,
    /// The source's frame rate as its bitstream says it, if it does.
    pub rate: Option<(u32, u32)>,
    /// BT.709 samples (else BT.601): as the stream says, or by the height when it does not.
    pub bt709: bool,
    /// Full-range samples.
    pub full_range: bool,
    /// Sample aspect ratio, if the stream gave one.
    pub sar: Option<(u32, u32)>,
    /// The caption data the picture came with (A/53 `cc_data` triplets).
    pub cc: Vec<u8>,
    /// Where the picture is in its input, if the input said (`live.rs`).
    pub media: Option<MediaAt>,
    /// Held while the picture lives: its decoder's place is not given to another decoder
    /// before (`crate::inputs`).
    _lease: Option<RegionLease>,
    /// Held while the picture lives: the region it is in (which its frame names,
    /// `Place::Region`) is not given back to the driver before (SPEC §13.4).
    _region: Option<RegionLease>,
    mem: Mem,
}

/// A decoder's hold on an exported region (`crate::inputs`): the input set keeps one, the
/// decoder thread one, and every picture in the region one. The region is given to another
/// decoder only when the input set's is the last (the old decoder's worker has ended and its
/// last picture is gone), so no worker writes over a picture still shown.
#[derive(Debug, Clone, Default)]
pub struct RegionLease(Arc<()>);

impl RegionLease {
    /// Whether anything but the holder that asks holds it.
    pub fn in_use(&self) -> bool {
        Arc::strong_count(&self.0) > 1
    }
}

impl DevicePicture {
    fn build(d: &VideoFrameDesc, base: u64, avail: u64) -> Result<Self, Unusable> {
        let bps = match d.format {
            PixelFormat::Nv12 => 1,
            PixelFormat::P010 => 2,
            PixelFormat::Yuv420p => return Err(Unusable::Format),
        };
        let [py, puv] = d.planes[..] else {
            return Err(Unusable::Format);
        };
        if d.width < 2 || d.height < 2 {
            return Err(Unusable::Size);
        }
        let plane = |p: tb_media::Plane, rows: u32| -> Result<PlaneAt, Unusable> {
            if !p.offset.is_multiple_of(4) || !p.stride.is_multiple_of(4) {
                return Err(Unusable::Unaligned);
            }
            let at = PlaneAt {
                off: base + u64::from(p.offset),
                pitch: p.stride,
                rows,
            };
            // The kernels load whole words and may read a row to the end of its pitch: the
            // last row's pitch must lie in the memory too, not only its samples.
            if p.stride < d.width.next_multiple_of(2) * bps
                || u64::from(p.offset) + at.len() > avail
            {
                return Err(Unusable::Bounds);
            }
            Ok(at)
        };
        Ok(Self {
            width: d.width,
            height: d.height,
            bps,
            y: plane(py, d.height)?,
            uv: plane(puv, d.height.div_ceil(2))?,
            interlaced: d.interlaced,
            top_field_first: d.top_field_first,
            rate: d.source.frame_rate.map(|r| (r.num(), r.den())),
            bt709: match d.matrix {
                Matrix::Bt709 => true,
                Matrix::Bt601 => false,
                Matrix::Bt2020 | Matrix::Unspecified => d.height >= 720,
            },
            full_range: d.range == Range::Full,
            sar: d.sample_aspect.map(|r| (r.num(), r.den())),
            cc: d.cc_data.clone(),
            media: None,
            _lease: None,
            _region: None,
            mem: Mem::Bytes(Vec::new()),
        })
    }

    /// The picture of a frame the decoder client handed over, written into exported region
    /// `region` if its decoder has one. The frame (and with it the worker's slot) is dropped
    /// when the picture is refused.
    pub fn from_frame(
        frame: DeviceFrame,
        place: Option<RegionLease>,
        region: Option<RegionLease>,
    ) -> Result<Self, Unusable> {
        let (base, avail) = match frame.place() {
            Place::Region { offset, len, .. } => (offset, len),
            Place::Surface(s) => (0, s.len()),
        };
        let mut p = Self::build(&frame.desc, base, avail)?;
        p._lease = place;
        p._region = region;
        p.mem = Mem::Frame(frame);
        Ok(p)
    }

    /// A picture in host memory: `bytes` laid out as `desc` says (NV12 or P010).
    pub fn from_bytes(desc: &VideoFrameDesc, bytes: Vec<u8>) -> Result<Self, Unusable> {
        let mut p = Self::build(desc, 0, bytes.len() as u64)?;
        p.mem = Mem::Bytes(bytes);
        Ok(p)
    }

    /// The picture of a frame decoded in software, copied out of the worker's shared memory
    /// (the one copy: a misbehaving worker can still write its slot) as NV12 or P010 with
    /// every row at its full pitch. Planar 4:2:0 is interleaved on the way.
    pub fn from_host(frame: &VideoFrame) -> Result<Self, Unusable> {
        let d = &frame.desc;
        let Some(&first) = d.planes.first() else {
            return Err(Unusable::Format);
        };
        let pitch = first.stride as usize;
        let (h, ch) = (d.height as usize, (d.height as usize).div_ceil(2));
        trim_host_bufs();
        let mut bytes = host_buf(pitch * (h + ch));
        if !frame.append_plane(0, &mut bytes) {
            return Err(Unusable::Format);
        }
        bytes.resize(pitch * h, 0);
        match d.format {
            PixelFormat::Nv12 | PixelFormat::P010 => {
                if d.planes.get(1).map(|p| p.stride as usize) != Some(pitch)
                    || !frame.append_plane(1, &mut bytes)
                {
                    return Err(Unusable::Format);
                }
            }
            PixelFormat::Yuv420p => {
                let (Some(u), Some(v), Some(pu)) =
                    (frame.plane(1), frame.plane(2), d.planes.get(1))
                else {
                    return Err(Unusable::Format);
                };
                let (su, cw) = (pu.stride as usize, (d.width as usize).div_ceil(2));
                if pitch < 2 * cw {
                    return Err(Unusable::Bounds);
                }
                for row in 0..ch {
                    let at = bytes.len();
                    let (Some(ur), Some(vr)) = (
                        u.get(row * su..row * su + cw),
                        v.get(row * su..row * su + cw),
                    ) else {
                        return Err(Unusable::Bounds);
                    };
                    bytes.extend(ur.iter().zip(vr).flat_map(|(a, b)| [*a, *b]));
                    bytes.resize(at + pitch, 0);
                }
            }
        }
        bytes.resize(pitch * (h + ch), 0);
        let mut nv = d.clone();
        if d.format == PixelFormat::Yuv420p {
            nv.format = PixelFormat::Nv12;
        }
        nv.planes = vec![
            tb_media::Plane {
                offset: 0,
                stride: first.stride,
            },
            tb_media::Plane {
                offset: u32::try_from(pitch * h).map_err(|_| Unusable::Bounds)?,
                stride: first.stride,
            },
        ];
        Self::from_bytes(&nv, bytes)
    }

    /// The picture's bytes, if it is in host memory.
    pub fn host_bytes(&self) -> Option<&[u8]> {
        match &self.mem {
            Mem::Bytes(b) => Some(b),
            Mem::Frame(_) => None,
        }
    }
}

/// What the video hub needs of its device to read pictures another process left on the card.
/// The defaults are those of a device that cannot (the answer is "no", never an error).
pub trait SurfaceDevice: TickDevice {
    /// Device memory of `len` bytes outside the arena, exported for one decoder worker to
    /// write: the share and the handle the worker opens it with. `None`: this device does not
    /// export (then pictures come as surfaces of the worker, or not on the card at all).
    fn export(&mut self, _len: u64) -> Option<Result<(ShareId, [u8; IPC_HANDLE_BYTES]), String>> {
        None
    }
    /// Whether this device exports memory for decoder workers at all: where it does,
    /// picture regions are made, moved and given back on air (SPEC §13.4).
    fn exports(&self) -> bool {
        false
    }
    /// Takes memory the device's [`SurfaceDevice::extent_source`] made and exported (a
    /// picture region made on air) as shared memory. No driver call. `Err`: not taken.
    fn adopt_share(&mut self, mem: ExtentMem) -> Result<ShareId, ExtentMem> {
        Err(mem)
    }
    /// Memory taken with [`SurfaceDevice::adopt_share`] and given up
    /// ([`SurfaceDevice::release`]) that no plan in flight reads any more, if there is some:
    /// which share it was, and the memory, for the memory thread to free.
    fn surrendered(&mut self) -> Option<(ShareId, ExtentMem)> {
        None
    }
    /// Gives up shared memory that is this device's own allocation (exported or taken with
    /// [`SurfaceDevice::adopt_share`]) without a call of the driver: it comes back from
    /// [`SurfaceDevice::surrendered`] for the memory thread to free. A device that hands
    /// nothing back releases it as [`SurfaceDevice::release`] does.
    fn hand_back(&mut self, share: ShareId) {
        self.release(share);
    }
    /// Maps a surface of a decoder worker.
    fn import(&mut self, _surface: &Surface) -> Result<ShareId, String> {
        Err("this device maps no surfaces".to_owned())
    }
    /// Binds `len` bytes at `off` of a share to foreign slot `slot`.
    fn bind_share(&mut self, _slot: u16, _share: ShareId, _off: u64, _len: u64) -> bool {
        false
    }
    /// Gives a share up (the device frees it when no plan can read it any more).
    fn release(&mut self, _share: ShareId) {}
    /// Device memory free now and in all, if the device can say (a call of the driver: for
    /// the start; on air the memory thread reads it, `memory::Memory::card`).
    fn mem_bytes(&self) -> Option<(u64, u64)> {
        None
    }
    /// Unbinds every foreign slot.
    fn unbind(&mut self) {}
    /// What makes and frees extents for this device on another thread (SPEC §13.4). `None`:
    /// the device has no extents.
    fn extent_source(&mut self) -> Option<Box<dyn crate::memory::ExtentSource>> {
        None
    }
    /// Declares `cap` extents of `len` bytes beyond the device arena, none mapped: their
    /// range.
    fn set_extents(&mut self, _len: u64, _cap: usize) -> Option<tb_device::DevBuf> {
        None
    }
    /// Extent `k` is `mem` (made by the [`SurfaceDevice::extent_source`]) from now on. No
    /// driver call. `Err`: not taken; the memory comes back.
    fn extent_adopt(&mut self, _k: usize, mem: ExtentMem) -> Result<(), ExtentMem> {
        Err(mem)
    }
    /// Extent `k` is given up: its memory, for the source to free. `None`: a plan is in
    /// flight, or it is not mapped. No driver call.
    fn extent_release(&mut self, _k: usize) -> Option<ExtentMem> {
        None
    }
    /// The pages of region `b` of the host arena, where the arena is page-locked by range
    /// (`tb_device_gpu::GpuDevice::new_lazy`): what the [`SurfaceDevice::extent_source`]
    /// locks when the region comes into use and gives back when it goes out of use. `None`:
    /// the whole arena is there from the start (nothing to do).
    fn host_range(&self, _b: tb_device::HostBuf) -> Option<HostRange> {
        None
    }
}

/// The extents of a card: the adapter's maker, on the memory thread.
struct CardExtents<R: Runtime>(tb_device_gpu::ExtentMaker<R>);

impl<R: Runtime + Send> ExtentSource for CardExtents<R> {
    fn make(&mut self, len: u64) -> Result<ExtentMem, String> {
        self.0
            .alloc(len)
            .map(|m| Box::new(m) as ExtentMem)
            .map_err(|e| e.to_string())
    }
    fn unmake(&mut self, mem: ExtentMem) {
        if let Ok(m) = mem.downcast::<tb_device_gpu::Extent>()
            && let Err(e) = self.0.free(*m)
        {
            tracing::warn!("an extent was not freed: {e}");
        }
    }
    fn mem_bytes(&mut self) -> Option<(u64, u64)> {
        self.0.mem_info()
    }
    fn pin(&mut self, r: &HostRange) -> Result<(), String> {
        // Pages first, huge ones where the range is whole huge pages (a slab is): the
        // runtime's lock holds up the encoder's plans while it runs, and on the plant's
        // card it took 8 to 11 ms for a slab of small pages it had to bring in itself,
        // 0.6 to 2.3 ms for one of huge pages that were there (SPEC §13.4). Brought in a
        // page at a time, so that no thread that keeps the stream's time waits for them
        // (`HostRange::populate`).
        r.populate();
        self.0.pin(r).map_err(|e| e.to_string())
    }
    fn unpin(&mut self, r: &HostRange, locked: bool) {
        if let Err(e) = self.0.unpin(r, locked) {
            tracing::warn!("host memory was not unlocked: {e}");
        }
    }
    fn export(&mut self, mem: &ExtentMem) -> Option<Result<crate::memory::RegionKey, String>> {
        let Some(m) = mem.downcast_ref::<tb_device_gpu::Extent>() else {
            return Some(Err("not memory of this device".to_owned()));
        };
        self.0.export(m).map(|r| r.map_err(|e| e.to_string()))
    }
}

/// The extents of the reference device: parts of its own memory, there at once.
struct RefExtents;

impl ExtentSource for RefExtents {
    fn make(&mut self, _len: u64) -> Result<ExtentMem, String> {
        Ok(Box::new(()))
    }
    fn unmake(&mut self, _mem: ExtentMem) {}
    fn mem_bytes(&mut self) -> Option<(u64, u64)> {
        None
    }
}

impl<R: Runtime + Send> SurfaceDevice for GpuDevice<R> {
    fn mem_bytes(&self) -> Option<(u64, u64)> {
        self.mem_info()
    }
    fn extent_source(&mut self) -> Option<Box<dyn ExtentSource>> {
        match self.extent_maker() {
            Ok(m) => Some(Box::new(CardExtents(m))),
            Err(e) => {
                tracing::error!("no maker of extents for this device: {e}");
                None
            }
        }
    }
    fn set_extents(&mut self, len: u64, cap: usize) -> Option<tb_device::DevBuf> {
        GpuDevice::set_extents(self, len, cap).ok()
    }
    fn extent_adopt(&mut self, k: usize, mem: ExtentMem) -> Result<(), ExtentMem> {
        let m = mem.downcast::<tb_device_gpu::Extent>()?;
        GpuDevice::extent_adopt(self, k, *m).map_err(|m| Box::new(m) as ExtentMem)
    }
    fn extent_release(&mut self, k: usize) -> Option<ExtentMem> {
        GpuDevice::extent_release(self, k).map(|m| Box::new(m) as ExtentMem)
    }
    fn host_range(&self, b: tb_device::HostBuf) -> Option<HostRange> {
        GpuDevice::host_range(self, b)
    }
    fn exports(&self) -> bool {
        R::NAME == "CUDA"
    }
    fn adopt_share(&mut self, mem: ExtentMem) -> Result<ShareId, ExtentMem> {
        match mem.downcast::<tb_device_gpu::Extent>() {
            Ok(m) => self.share_adopt(*m).map_err(|m| Box::new(m) as ExtentMem),
            Err(mem) => Err(mem),
        }
    }
    fn surrendered(&mut self) -> Option<(ShareId, ExtentMem)> {
        self.share_surrendered()
            .map(|(id, m)| (id, Box::new(m) as ExtentMem))
    }
    fn hand_back(&mut self, share: ShareId) {
        self.share_hand_back(share);
    }
    fn export(&mut self, len: u64) -> Option<Result<(ShareId, [u8; IPC_HANDLE_BYTES]), String>> {
        match self.share_export(len) {
            Ok(x) => Some(Ok(x)),
            // the runtime's "not supported" (HIP): this device takes surfaces instead
            Err(tb_device_gpu::ShareError::Call { status: 801, .. }) => None,
            Err(e) => Some(Err(e.to_string())),
        }
    }
    fn import(&mut self, surface: &Surface) -> Result<ShareId, String> {
        self.share_import(surface.as_fd(), surface.len())
            .map_err(|e| e.to_string())
    }
    fn bind_share(&mut self, slot: u16, share: ShareId, off: u64, len: u64) -> bool {
        self.bind_shared(slot, share, off, len).is_ok()
    }
    fn release(&mut self, share: ShareId) {
        self.share_release(share);
    }
    fn unbind(&mut self) {
        self.unbind_foreign();
    }
}

impl SurfaceDevice for RefDevice {
    fn unbind(&mut self) {
        self.unbind_foreign();
    }
    fn extent_source(&mut self) -> Option<Box<dyn ExtentSource>> {
        Some(Box::new(RefExtents))
    }
    fn set_extents(&mut self, len: u64, cap: usize) -> Option<tb_device::DevBuf> {
        RefDevice::set_extents(self, len, cap)
    }
    fn extent_adopt(&mut self, k: usize, mem: ExtentMem) -> Result<(), ExtentMem> {
        if RefDevice::extent_adopt(self, k) {
            Ok(())
        } else {
            Err(mem)
        }
    }
    fn extent_release(&mut self, k: usize) -> Option<ExtentMem> {
        RefDevice::extent_release(self, k).then(|| Box::new(()) as ExtentMem)
    }
    /// (Its host arena is all there: pages of their own stand in, so that the ranges are
    /// taken and given back here as on a card.)
    fn host_range(&self, b: tb_device::HostBuf) -> Option<HostRange> {
        HostRange::detached(b.len)
    }
}

impl<D: SurfaceDevice> SurfaceDevice for Guarded<D> {
    fn mem_bytes(&self) -> Option<(u64, u64)> {
        self.inner().mem_bytes()
    }
    fn export(&mut self, len: u64) -> Option<Result<(ShareId, [u8; IPC_HANDLE_BYTES]), String>> {
        self.inner_mut().export(len)
    }
    fn exports(&self) -> bool {
        self.inner().exports()
    }
    fn adopt_share(&mut self, mem: ExtentMem) -> Result<ShareId, ExtentMem> {
        self.inner_mut().adopt_share(mem)
    }
    fn surrendered(&mut self) -> Option<(ShareId, ExtentMem)> {
        self.inner_mut().surrendered()
    }
    fn hand_back(&mut self, share: ShareId) {
        self.inner_mut().hand_back(share);
    }
    fn import(&mut self, surface: &Surface) -> Result<ShareId, String> {
        self.inner_mut().import(surface)
    }
    fn bind_share(&mut self, slot: u16, share: ShareId, off: u64, len: u64) -> bool {
        self.inner_mut().bind_share(slot, share, off, len)
    }
    fn release(&mut self, share: ShareId) {
        self.inner_mut().release(share);
    }
    fn unbind(&mut self) {
        self.inner_mut().unbind();
    }
    fn extent_source(&mut self) -> Option<Box<dyn ExtentSource>> {
        self.inner_mut().extent_source()
    }
    fn set_extents(&mut self, len: u64, cap: usize) -> Option<tb_device::DevBuf> {
        self.inner_mut().set_extents(len, cap)
    }
    fn extent_adopt(&mut self, k: usize, mem: ExtentMem) -> Result<(), ExtentMem> {
        self.inner_mut().extent_adopt(k, mem)
    }
    fn extent_release(&mut self, k: usize) -> Option<ExtentMem> {
        self.inner_mut().extent_release(k)
    }
    fn host_range(&self, b: tb_device::HostBuf) -> Option<HostRange> {
        self.inner().host_range(b)
    }
}

/// Surfaces the hub keeps mapped at most. Past this the least recently made mapping of a
/// surface no picture holds any more goes first; a decoder has at most its pool's slots.
const MAX_IMPORTS: usize = 1024;

/// The hub's table of device memory shared with the decoder workers: the regions it exported
/// and the surfaces it mapped.
#[derive(Debug, Default)]
pub struct Shares {
    /// The regions the device has, by their names in the table (`tb_pool::regions`): the
    /// share, the table's own hold on it (a picture in it holds another, and the decoder
    /// thread that has it), and whether the memory thread made it (it is then handed back
    /// to that thread, and not freed by the device).
    regions: Vec<(u32, ShareId, RegionLease, bool)>,
    /// Regions given up on the device and not handed back by it yet.
    going: Vec<(u32, ShareId)>,
    /// Mapped surfaces, by the identity of the client's `Surface`. A mapping goes when nothing
    /// else holds its surface (the worker's pool was retired and every picture of it
    /// dropped). The table's own reference is dropped only after the unmapping: the worker
    /// keeps a pool's surfaces alive until the last `Surface` of it has gone here, so no
    /// surface is destroyed while this device still maps it.
    imports: Vec<(Arc<Surface>, ShareId)>,
    /// Imports refused by the device, for the log (once per run of failures).
    import_failed: bool,
}

impl Shares {
    /// Exports a region of `len` bytes for each decoder that `on` lets onto the card
    /// (`crate::admit`), on a device that exports; says how the decoders' pictures reach
    /// this device otherwise. A decoder not let on is decoded in software.
    pub fn export_regions<D: SurfaceDevice>(
        &mut self,
        dev: &mut D,
        on: &[bool],
        len: u64,
        name: &mut dyn FnMut(usize) -> Option<u32>,
    ) -> CardMode {
        let (count, on_card) = (on.len(), on.iter().filter(|x| **x).count());
        if on_card < count {
            tracing::warn!(
                inputs = count,
                on_card,
                region_bytes = len,
                "the card has no memory for every input's decoder now: {} inputs are decoded \
                 in software until it has",
                count - on_card
            );
        }
        let mut out = Vec::with_capacity(count);
        for (i, let_on) in on.iter().enumerate() {
            if !*let_on {
                out.push(RegionSlot::Software);
                continue;
            }
            let made = match dev.export(len) {
                // no export on this device: it maps the workers' own surfaces
                None => return CardMode::Surfaces,
                // (named by the table: one it cannot name is not kept)
                Some(Ok((share, handle))) => match name(i) {
                    Some(id) => Some((share, RegionHandle { handle, len, id })),
                    None => {
                        dev.release(share);
                        None
                    }
                },
                Some(Err(e)) => {
                    tracing::error!(
                        region = i,
                        bytes = len,
                        "no device memory for a decoder's pictures ({e}): its pictures come \
                         through host memory"
                    );
                    None
                }
            };
            if let Some((share, h)) = &made {
                self.regions
                    .push((h.id, *share, RegionLease::default(), false));
            }
            out.push(made.map_or(RegionSlot::HostMemory, |m| RegionSlot::Region(m.1)));
        }
        CardMode::Regions(out)
    }

    /// A region the memory thread made on air, now the device's: its name, its share. The
    /// hold to hand on with it.
    pub fn add_region(&mut self, id: u32, share: ShareId) -> RegionLease {
        let lease = RegionLease::default();
        self.regions.push((id, share, lease.clone(), true));
        lease
    }

    /// The hold on region `id`, to hand on with it.
    pub fn lease(&self, id: u32) -> Option<RegionLease> {
        self.regions.iter().find(|r| r.0 == id).map(|r| r.2.clone())
    }

    /// Whether nothing but this table holds region `id`: no picture in it, no decoder
    /// thread that has it, nothing on its way to one. (`false` for a region not here.)
    pub fn idle(&self, id: u32) -> bool {
        self.regions.iter().any(|r| r.0 == id && !r.2.in_use())
    }

    /// Gives region `id` up on the device: no picture binds it from now on, and its memory
    /// comes back with [`Shares::surrendered`], for the memory thread to free. So also a
    /// region the device exported itself at start: the device frees nothing here (a free
    /// is a call of the driver, and this is the tick thread; until 2026-12-04 a region of
    /// the start was freed here, 53 ms once on the plant's card, STATUS §1.6w).
    pub fn give_up<D: SurfaceDevice>(&mut self, dev: &mut D, id: u32) {
        let Some(i) = self.regions.iter().position(|r| r.0 == id) else {
            return;
        };
        let (_, share, _, _) = self.regions.swap_remove(i);
        dev.hand_back(share);
        self.going.push((id, share));
    }

    /// The regions given up that the device has handed back: their names and their memory.
    pub fn surrendered<D: SurfaceDevice>(&mut self, dev: &mut D) -> Vec<(u32, ExtentMem)> {
        let mut out = Vec::new();
        while let Some((share, mem)) = dev.surrendered() {
            if let Some(i) = self.going.iter().position(|g| g.1 == share) {
                out.push((self.going.swap_remove(i).0, mem));
            }
        }
        out
    }

    fn share_of<D: SurfaceDevice>(&mut self, dev: &mut D, pic: &DevicePicture) -> Option<ShareId> {
        let Mem::Frame(frame) = &pic.mem else {
            return None;
        };
        match frame.place() {
            Place::Region { region, .. } => {
                self.regions.iter().find(|r| r.0 == region).map(|r| r.1)
            }
            Place::Surface(s) => {
                let key = Arc::as_ptr(s);
                if let Some((_, share)) = self.imports.iter().find(|(w, _)| Arc::as_ptr(w) == key) {
                    return Some(*share);
                }
                if self.imports.len() >= MAX_IMPORTS {
                    self.prune(dev);
                }
                if self.imports.len() >= MAX_IMPORTS {
                    return None;
                }
                match dev.import(s) {
                    Ok(share) => {
                        self.import_failed = false;
                        self.imports.push((Arc::clone(s), share));
                        Some(share)
                    }
                    Err(e) => {
                        if !std::mem::replace(&mut self.import_failed, true) {
                            tracing::error!("a decoder surface could not be mapped: {e}");
                        }
                        None
                    }
                }
            }
        }
    }

    /// Binds the luma plane of a picture that is on the card to foreign slot `slot` and its
    /// chroma plane to `slot + 1`. False: the picture cannot be read on this device, or is
    /// in host memory (nothing is bound that a plan may use).
    pub fn bind<D: SurfaceDevice>(&mut self, dev: &mut D, pic: &DevicePicture, slot: u16) -> bool {
        let Some(slot_uv) = slot.checked_add(1) else {
            return false;
        };
        let Some(share) = self.share_of(dev, pic) else {
            return false;
        };
        dev.bind_share(slot, share, pic.y.off, pic.y.len())
            && dev.bind_share(slot_uv, share, pic.uv.off, pic.uv.len())
    }

    /// Unmaps the surfaces that have gone, all at once (spread over ticks, each unmapping
    /// stalled the device anew: measured on an RX 7900 XTX). Call when no plan is in flight
    /// that could read them (the device defers the unmapping itself if one is).
    pub fn prune<D: SurfaceDevice>(&mut self, dev: &mut D) {
        self.imports.retain(|(s, share)| {
            let alive = Arc::strong_count(s) > 1;
            if !alive {
                dev.release(*share);
            }
            alive
        });
    }

    /// Surfaces mapped now.
    pub fn imports(&self) -> usize {
        self.imports.len()
    }
}

/// An exported region as a decoder thread needs it: what its worker opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegionHandle {
    /// The CUDA IPC handle.
    pub handle: [u8; IPC_HANDLE_BYTES],
    /// Bytes of the region.
    pub len: u64,
    /// Its name in the table (`tb_pool::regions::RegionId`): what a frame in it says
    /// (`Place::Region`).
    pub id: u32,
}

/// How the decoders' pictures stay on the hub's card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardMode {
    /// They do not: every picture comes through host memory.
    Off,
    /// Each decoder's worker writes into the region the hub exported for it, by decoder index
    /// (`None`: no region could be made for that one).
    Regions(Vec<RegionSlot>),
    /// The hub maps the workers' own surfaces.
    Surfaces,
}

/// What device memory a decoder worker's context and its video decoder take, bytes: an
/// estimate from what `nvidia-smi` shows of the workers on nixark (100 to 260 MiB: 480-line
/// MPEG-2 the least, 10-bit HEVC of 1080 lines the most), rounded up.
pub const WORKER_DEVICE_BYTES: u64 = 240 << 20;

/// What device memory a decoder worker takes for each of its inputs, when `inputs` share a
/// worker. A worker of its own: [`WORKER_DEVICE_BYTES`]. Shared, the context (about 100 MiB)
/// is one for the group and each input adds its decoder: measured on nixark with libav's own
/// tool, 8 inputs in one process took 880 MiB and 24 took 2,461 MiB (103 MiB each).
pub fn worker_device_bytes(inputs: u8) -> u64 {
    match inputs {
        0 | 1 => WORKER_DEVICE_BYTES,
        n => (130 << 20) + (110 << 20) / u64::from(n),
    }
}

/// The picture region of an input whose pictures were never seen (the first start; from
/// then on a region is the size the inputs' pictures needed, `crate::admit::region_need`):
/// what an input of 1080 lines at 29.97 Hz, or of 720 lines at 59.94 Hz, has waiting
/// between its decoder and the hub. A region too small for its input costs CPU time, never
/// pictures: the worker hands the pictures that find no slot over through host memory.
pub const MIN_REGION_BYTES: u64 = 64 << 20;

/// What a decoder thread's place in [`CardMode::Regions`] holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionSlot {
    /// Its region.
    Region(RegionHandle),
    /// The card refused the region: decoded on the card, pictures through host memory.
    HostMemory,
    /// The card has no memory for this input's decoder: decoded in software.
    Software,
}

/// What one decoder thread is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grant {
    /// Decoded in software: the card has no memory for this input's decoder now
    /// (`crate::admit`). It is let on when there is ([`Regions::word`]).
    Software,
    /// Pictures through host memory.
    Host,
    /// Pictures in this region.
    Region(RegionHandle),
    /// Pictures in the worker's surfaces.
    Surfaces,
}

/// One decoder thread's cell of [`Regions`].
#[derive(Debug, Clone, Default)]
struct Live {
    kind: u32,
    on_card: bool,
    need: u64,
    prio: i32,
    /// The hub's last word since the thread started: on the card, or off it.
    word: Option<bool>,
    /// The region the hub has for this decoder now, with a hold on it for whoever takes it.
    region: Option<(RegionHandle, RegionLease)>,
    /// No decoder thread has this place now (its input is gone).
    vacant: bool,
}

/// The hub's answer on its way from the hub's thread, which knows it when its device is up,
/// to the decoder threads, which start their workers with it. A decoder thread asks for its
/// own by index and waits until the hub has published.
#[derive(Debug, Default)]
pub struct Regions {
    published: Mutex<Option<CardMode>>,
    ready: Condvar,
    /// What each decoder thread reports, and what the hub has let it do since it started.
    live: Mutex<Vec<Live>>,
    /// Regions are made, moved and given back on air (a device that exports).
    on_air: std::sync::atomic::AtomicBool,
    /// How many places there are: those of the start, and one for each input a reload
    /// added past them ([`Regions::join`]).
    places: std::sync::atomic::AtomicUsize,
}

impl Regions {
    /// Nothing published yet.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// The hub's answer.
    pub fn publish(&self, mode: CardMode) {
        *self
            .published
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(mode);
        self.ready.notify_all();
    }

    /// The hub's answer on a device that exports: regions are made on air from now on, and
    /// there are `places` decoders' places.
    pub fn publish_on_air(&self, mode: CardMode, places: usize) {
        use std::sync::atomic::Ordering::Relaxed;
        self.places.store(places, Relaxed);
        self.on_air.store(true, Relaxed);
        self.publish(mode);
    }

    /// Whether regions are made on air (false until the hub has published).
    pub fn on_air(&self) -> bool {
        self.on_air.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// One more place, for an input a reload adds past those of the start: its index. The
    /// hub lists it in the decoders' ledger within a second (`Ledger::join`).
    pub fn join(&self) -> usize {
        self.places
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    /// How many places there are.
    pub fn places(&self) -> usize {
        self.places.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn cell<T>(&self, index: usize, f: impl FnOnce(&mut Live) -> T) -> Option<T> {
        let mut v = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        if v.len() <= index {
            if index > 4096 {
                return None;
            }
            v.resize(index + 1, Live::default());
        }
        v.get_mut(index).map(f)
    }

    /// The hub has this region for decoder `index` from now on (`None`: none): its thread
    /// takes it within a second ([`Regions::region_of`]).
    pub fn hand(&self, index: usize, region: Option<(RegionHandle, RegionLease)>) {
        self.cell(index, |l| l.region = region);
    }

    /// The region the hub has for decoder `index` now, and a hold on it.
    pub fn region_of(&self, index: usize) -> Option<(RegionHandle, RegionLease)> {
        let v = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        v.get(index).and_then(|l| l.region.clone())
    }

    /// Place `index` has no decoder thread now (`true`: its input is gone, and what it
    /// reported is forgotten), or has one again.
    pub fn vacate(&self, index: usize, vacant: bool) {
        self.cell(index, |l| {
            l.vacant = vacant;
            if vacant {
                (l.kind, l.on_card, l.need) = (0, false, 0);
            }
        });
    }

    /// Whether place `index` has no decoder thread now.
    pub fn vacant(&self, index: usize) -> bool {
        let v = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        v.get(index).is_some_and(|l| l.vacant)
    }

    /// A decoder thread's report, about once a second: its input's kind
    /// (`crate::admit::kind_key`; `UNKNOWN` until its pictures are seen), whether its
    /// decoder runs on the card now, and the picture region its input needs.
    pub fn report(&self, index: usize, kind: u32, on_card: bool, need: u64, prio: i32) {
        let mut v = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        if v.len() <= index {
            if index > 4096 {
                return;
            }
            v.resize(index + 1, Live::default());
        }
        let l = &mut v[index];
        (l.kind, l.on_card, l.need, l.prio) = (kind, on_card, need, prio);
    }

    /// The hub's last word to decoder `index` since its thread started: `Some(true)`, the
    /// card has memory for its decoder now (after [`Grant::Software`], or after it was
    /// told to leave); `Some(false)`, its decoder leaves the card (the memory is needed for
    /// a session); `None`, nothing: what its grant said.
    pub fn word(&self, index: usize) -> Option<bool> {
        let v = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        v.get(index).and_then(|l| l.word)
    }

    /// The hub lets decoder `index` onto the card (`on`), or has it leave.
    pub fn allow(&self, index: usize, on: bool) {
        let mut v = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        if v.len() <= index && index <= 4096 {
            v.resize(index + 1, Live::default());
        }
        if let Some(l) = v.get_mut(index) {
            l.word = Some(on);
        }
    }

    /// Every decoder thread's last report: index, kind, on the card, region needed,
    /// importance.
    pub fn reports(&self, mut f: impl FnMut(usize, u32, bool, u64, i32)) {
        let v = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        for (i, l) in v.iter().enumerate() {
            f(i, l.kind, l.on_card, l.need, l.prio);
        }
    }

    /// What decoder `index` gets, waiting up to `timeout` for the hub to publish. `None`: not
    /// published yet (ask again).
    pub fn get(&self, index: usize, timeout: Duration) -> Option<Grant> {
        let guard = self
            .published
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (guard, _) = self
            .ready
            .wait_timeout_while(guard, timeout, |p| p.is_none())
            .unwrap_or_else(PoisonError::into_inner);
        let on_air = self.on_air();
        let word = on_air.then(|| self.word(index)).flatten();
        let mode = guard.as_ref()?;
        match mode {
            CardMode::Off => Some(Grant::Host),
            CardMode::Surfaces => Some(Grant::Surfaces),
            // On air the hub's last word for the place decides, whatever the start gave it
            // (a place is taken again by the input of a later reload): on the card, with the
            // region the hub has for it or through host memory until it has one; or in
            // software.
            CardMode::Regions(_) if word == Some(false) => Some(Grant::Software),
            CardMode::Regions(v) => match (v.get(index), word) {
                (Some(RegionSlot::Region(r)), _) => Some(Grant::Region(*r)),
                (Some(RegionSlot::Software), None) => Some(Grant::Software),
                // A place a reload added: the hub lists it in the decoders' ledger and says
                // within a second whether its decoder fits the card now. Until it has, the
                // thread asks again: an input that fits starts on the card, as before
                // 2026-12-04 every added input did (unasked), and not in software, from
                // where the placement governor takes minutes to move it.
                (None, None) if on_air => None,
                (Some(RegionSlot::HostMemory | RegionSlot::Software) | None, _) => {
                    Some(Grant::Host)
                }
            },
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tb_media::{DecodeOn, Plane, SourcePicture, StreamIndex};

    /// The descriptor of an NV12 picture of `w` x `h` with rows `pitch` bytes apart, luma at
    /// the start of its memory and chroma right after it.
    pub(crate) fn nv12(w: u32, h: u32, pitch: u32) -> VideoFrameDesc {
        VideoFrameDesc {
            stream: StreamIndex(0),
            pts: Some(0),
            width: w,
            height: h,
            format: PixelFormat::Nv12,
            planes: vec![
                Plane {
                    offset: 0,
                    stride: pitch,
                },
                Plane {
                    offset: pitch * h,
                    stride: pitch,
                },
            ],
            interlaced: false,
            top_field_first: false,
            matrix: Matrix::Unspecified,
            range: Range::Limited,
            sample_aspect: None,
            cc_data: Vec::new(),
            corrupt: false,
            active: None,
            source: SourcePicture {
                width: w,
                height: h,
                interlaced: false,
                ten_bit: false,
                frame_rate: None,
                decoded_on: DecodeOn::Device,
            },
        }
    }

    #[test]
    fn a_picture_is_refused_unless_its_whole_pitch_lies_in_its_memory() {
        let d = nv12(64, 32, 64);
        let need = 64 * 32 + 64 * 16;
        let p = DevicePicture::from_bytes(&d, vec![0; need]).unwrap();
        assert_eq!((p.y.off, p.y.len()), (0, 64 * 32));
        assert_eq!((p.uv.off, p.uv.len()), (64 * 32, 64 * 16));
        assert!(!p.bt709, "32 lines without a matrix: BT.601");
        // one byte short: the last chroma row's pitch is not all there
        assert_eq!(
            DevicePicture::from_bytes(&d, vec![0; need - 1]).unwrap_err(),
            Unusable::Bounds
        );
        // a pitch wider than the rows, with memory only for the samples of the last row: the
        // kernels read whole words up to the pitch, so this is refused
        let wide = nv12(60, 32, 64);
        let samples = 64 * 31 + 60 + 64 * 15 + 60;
        assert_eq!(
            DevicePicture::from_bytes(&wide, vec![0; samples]).unwrap_err(),
            Unusable::Bounds
        );
        // unaligned planes and pitches
        let mut odd = nv12(64, 32, 64);
        odd.planes[1].offset += 2;
        assert_eq!(
            DevicePicture::from_bytes(&odd, vec![0; need + 4]).unwrap_err(),
            Unusable::Unaligned
        );
        assert_eq!(
            DevicePicture::from_bytes(&nv12(64, 32, 66), vec![0; 1 << 16]).unwrap_err(),
            Unusable::Unaligned
        );
        // a pitch shorter than a row
        assert_eq!(
            DevicePicture::from_bytes(&nv12(64, 32, 60), vec![0; 1 << 16]).unwrap_err(),
            Unusable::Bounds
        );
        let mut planar = nv12(64, 32, 64);
        planar.format = PixelFormat::Yuv420p;
        assert_eq!(
            DevicePicture::from_bytes(&planar, vec![0; need]).unwrap_err(),
            Unusable::Format
        );
    }

    #[test]
    fn the_hubs_answer_reaches_a_waiting_decoder_thread() {
        let r = Regions::new();
        assert_eq!(r.get(0, Duration::from_millis(1)), None);
        let r2 = Arc::clone(&r);
        let t = std::thread::spawn(move || r2.get(1, Duration::from_secs(10)));
        let h = RegionHandle {
            handle: [7; IPC_HANDLE_BYTES],
            len: 1 << 20,
            id: 3,
        };
        r.publish(CardMode::Regions(vec![
            RegionSlot::HostMemory,
            RegionSlot::Region(h),
        ]));
        assert_eq!(t.join().unwrap(), Some(Grant::Region(h)));
        // a decoder whose region could not be made, and one the hub made nothing for
        assert_eq!(r.get(0, Duration::ZERO), Some(Grant::Host));
        assert_eq!(r.get(9, Duration::ZERO), Some(Grant::Host));
        r.publish(CardMode::Surfaces);
        assert_eq!(r.get(9, Duration::ZERO), Some(Grant::Surfaces));
        r.publish(CardMode::Off);
        assert_eq!(r.get(0, Duration::ZERO), Some(Grant::Host));
    }
    /// A picture in host memory that is dropped leaves its buffer for the next one: whoever
    /// drops it (the video hub's thread, in a tick) asks the system for nothing, and the
    /// thread that makes the next picture gets the same memory. More than
    /// [`HOST_BUFS_KEPT`] are freed by [`trim_host_bufs`] (a decoder thread's call).
    #[test]
    fn a_host_pictures_buffer_is_kept_for_the_next() {
        // (a size no other test's pictures have: the kept buffers are the process's)
        let d = nv12(1004, 600, 1004);
        let need = 1004 * 900;
        let mut bytes = Vec::with_capacity(need);
        bytes.resize(need, 7u8);
        let at = bytes.as_ptr() as usize;
        let p = DevicePicture::from_bytes(&d, bytes).unwrap();
        drop(p);
        let again = host_buf(need);
        assert_eq!(
            (again.as_ptr() as usize, again.len()),
            (at, 0),
            "the dropped picture's buffer was not kept"
        );
        assert!(again.capacity() >= need);
        // a buffer much larger than asked for is not taken (it is another format's)
        let p = DevicePicture::from_bytes(&d, again).unwrap_err();
        let _ = p;
        let big = DevicePicture::from_bytes(&d, vec![0; need]).unwrap();
        drop(big);
        assert!(host_buf(need / 3).capacity() < need);
        // and what is kept is bounded by the decoder threads' trim (other tests' pictures
        // are kept here too: the buffers are the process's)
        for _ in 0..HOST_BUFS_KEPT + 5 {
            drop(DevicePicture::from_bytes(&d, vec![0; need]).unwrap());
        }
        trim_host_bufs();
        let kept = HOST_BUFS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        assert!(kept <= HOST_BUFS_KEPT + 8, "{kept}");
    }

    /// On air, a place a reload added waits for the hub's word and starts where it says:
    /// on the card (its pictures through host memory until its region is there) when its
    /// decoder fits, in software when it does not. A place of the start that is taken
    /// again starts by the hub's last word for it, not by what the start gave it.
    #[test]
    fn an_added_place_starts_where_the_hub_says() {
        let r = Regions::new();
        r.publish_on_air(CardMode::Regions(vec![RegionSlot::Software]), 1);
        assert_eq!(r.get(0, Duration::ZERO), Some(Grant::Software));
        // a place past the start's: no answer until the hub has one
        assert_eq!(r.join(), 1);
        assert_eq!(r.get(1, Duration::ZERO), None);
        r.allow(1, true);
        assert_eq!(r.get(1, Duration::ZERO), Some(Grant::Host));
        r.allow(1, false);
        assert_eq!(r.get(1, Duration::ZERO), Some(Grant::Software));
        // the start's place, let on since
        r.allow(0, true);
        assert_eq!(r.get(0, Duration::ZERO), Some(Grant::Host));
    }
}
