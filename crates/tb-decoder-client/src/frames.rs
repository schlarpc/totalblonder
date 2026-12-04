//! Decoded frames as the caller holds them: a validated descriptor and the slot of shared
//! memory it lives in, given back to the worker when the frame is dropped.

use std::sync::{Arc, Mutex, PoisonError};

use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use tb_decoder_proto::pool::{ValidSlot, plane_shapes};
use tb_media::{AudioFrameDesc, VideoFrameDesc};
use tb_sandbox::shm::Mapping;

/// Slots given back by dropped frames (from any thread), collected by the decoder's next
/// call. The eventfd wakes a thread waiting in [`crate::Decoder::poll`] or on its descriptor.
#[derive(Debug)]
pub(crate) struct ReleaseQueue {
    slots: Mutex<Vec<(u64, ValidSlot)>>,
    /// Pools of surfaces whose last surface has gone: worker generation and pool.
    gone: Mutex<Vec<(u64, u32)>>,
    wake: OwnedFd,
}

/// Held by the decoder's record of a pool of surfaces and by every [`Surface`] of the pool.
/// When the last of them is dropped, nothing in this process can map a surface of the pool
/// any more, and the decoder tells the worker (`ToWorker::PoolGone`), which may then destroy
/// its surfaces.
#[derive(Debug)]
pub(crate) struct PoolToken {
    queue: Arc<ReleaseQueue>,
    generation: u64,
    pool: u32,
}

impl PoolToken {
    pub(crate) fn new(queue: Arc<ReleaseQueue>, generation: u64, pool: u32) -> Arc<Self> {
        Arc::new(Self {
            queue,
            generation,
            pool,
        })
    }
}

impl Drop for PoolToken {
    fn drop(&mut self) {
        self.queue
            .gone
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((self.generation, self.pool));
        let _ = rustix::io::write(&self.queue.wake, &1u64.to_ne_bytes());
    }
}

impl ReleaseQueue {
    pub(crate) fn new(wake: OwnedFd) -> Arc<Self> {
        Arc::new(Self {
            slots: Mutex::new(Vec::new()),
            gone: Mutex::new(Vec::new()),
            wake,
        })
    }

    pub(crate) fn wake_fd(&self) -> rustix::fd::BorrowedFd<'_> {
        self.wake.as_fd()
    }

    fn push(&self, generation: u64, slot: ValidSlot) {
        self.slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((generation, slot));
        let _ = rustix::io::write(&self.wake, &1u64.to_ne_bytes());
    }

    pub(crate) fn drain(&self) -> Vec<(u64, ValidSlot)> {
        let mut b = [0u8; 8];
        let _ = rustix::io::read(&self.wake, &mut b);
        std::mem::take(&mut *self.slots.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// The pools of surfaces that have gone since the last call (after [`Self::drain`], which
    /// clears the wake-up).
    pub(crate) fn drain_gone(&self) -> Vec<(u64, u32)> {
        std::mem::take(&mut *self.gone.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// A slot the caller holds. Dropping it gives the slot back.
#[derive(Debug)]
struct SlotGuard {
    map: Arc<Mapping>,
    slot: Option<ValidSlot>,
    generation: u64,
    queue: Arc<ReleaseQueue>,
}

impl SlotGuard {
    /// The offset in the mapping and the length of `n` bytes at `off` of the slot.
    fn range(&self, off: u64, n: u64) -> Option<(usize, usize)> {
        let s = self.slot.as_ref()?;
        if off.checked_add(n)? > s.len() {
            return None;
        }
        Some((
            usize::try_from(s.offset() + off).ok()?,
            usize::try_from(n).ok()?,
        ))
    }

    /// Appends `n` bytes at `off` of the slot to `dst`. The worker can still write the slot
    /// (pools have no write seal), so the bytes are only ever copied out of it.
    fn append(&self, off: u64, n: u64, dst: &mut Vec<u8>) -> bool {
        self.range(off, n)
            .is_some_and(|(at, len)| self.map.copy_append(at, len, dst))
    }

    fn len(&self) -> u64 {
        self.slot.as_ref().map_or(0, ValidSlot::len)
    }
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        if let Some(s) = self.slot.take() {
            self.queue.push(self.generation, s);
        }
    }
}

/// A decoded picture. The pixels are in shared memory, in a slot that is this frame's until
/// it is dropped, even if the worker dies meanwhile. A worker that breaks the protocol can
/// still write the slot, so there is no borrowed view of the pixels: every accessor copies
/// them out into memory of this process (a copy made while such a worker writes holds some
/// mix of its byte values, which are pixel values and nothing more).
#[derive(Debug)]
pub struct VideoFrame {
    /// The validated descriptor (a copy in this process).
    pub desc: VideoFrameDesc,
    slot: SlotGuard,
}

impl VideoFrame {
    /// Offset in the slot and bytes of plane `i`: from its first row to the end of its last
    /// row (`stride` per row, the last row only as long as the plane's rows).
    fn plane_span(&self, i: usize) -> Option<(u64, u64)> {
        let p = self.desc.planes.get(i)?;
        let (row, rows) =
            *plane_shapes(self.desc.format, self.desc.width, self.desc.height).get(i)?;
        Some((u64::from(p.offset), u64::from(p.stride) * (rows - 1) + row))
    }

    /// A copy of plane `i`: from its first row to the end of its last row (`stride` per row,
    /// the last row only as long as the plane's rows).
    pub fn plane(&self, i: usize) -> Option<Vec<u8>> {
        let mut v = Vec::new();
        self.append_plane(i, &mut v).then_some(v)
    }

    /// Appends plane `i` (as [`VideoFrame::plane`]) to `dst`; false, and nothing appended, if
    /// the format has no such plane.
    pub fn append_plane(&self, i: usize, dst: &mut Vec<u8>) -> bool {
        self.plane_span(i)
            .is_some_and(|(off, n)| self.slot.append(off, n, dst))
    }

    /// A copy of every plane, one after the other (each as [`VideoFrame::plane`]): for a
    /// converted picture, whose rows have no padding, the packed picture.
    pub fn planes(&self) -> Vec<u8> {
        let spans: Vec<(u64, u64)> = (0..self.desc.planes.len())
            .filter_map(|i| self.plane_span(i))
            .collect();
        let total = spans.iter().map(|s| s.1).sum::<u64>().min(self.slot.len());
        let mut v = Vec::with_capacity(usize::try_from(total).unwrap_or(0));
        for (off, n) in spans {
            self.slot.append(off, n, &mut v);
        }
        v
    }

    /// A copy of row `r` of plane `i`.
    pub fn row(&self, i: usize, r: usize) -> Option<Vec<u8>> {
        let p = self.desc.planes.get(i)?;
        let (row, rows) =
            *plane_shapes(self.desc.format, self.desc.width, self.desc.height).get(i)?;
        if r as u64 >= rows {
            return None;
        }
        let mut v = Vec::new();
        self.slot
            .append(
                u64::from(p.offset) + r as u64 * u64::from(p.stride),
                row,
                &mut v,
            )
            .then_some(v)
    }

    /// Bytes of the whole slot.
    pub fn slot_len(&self) -> u64 {
        self.slot.len()
    }

    /// A copy of the whole slot (planes at their offsets).
    pub fn slot_bytes(&self) -> Vec<u8> {
        let mut v = Vec::new();
        self.slot.append(0, self.slot.len(), &mut v);
        v
    }
}

/// Decoded audio: `channels` planes of `samples` f32 values, contiguous. As with
/// [`VideoFrame`], the samples can only be copied out.
#[derive(Debug)]
pub struct AudioFrame {
    /// The validated descriptor.
    pub desc: AudioFrameDesc,
    slot: SlotGuard,
}

impl AudioFrame {
    /// A copy of channel `c` as little-endian f32 bytes.
    pub fn channel_bytes(&self, c: usize) -> Option<Vec<u8>> {
        if c >= usize::from(self.desc.channels) {
            return None;
        }
        let n = u64::from(self.desc.samples) * 4;
        let mut v = Vec::new();
        self.slot.append(c as u64 * n, n, &mut v).then_some(v)
    }

    /// A copy of channel `c` as samples.
    pub fn channel(&self, c: usize) -> Option<Vec<f32>> {
        Some(
            self.channel_bytes(c)?
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b))
                .collect(),
        )
    }
}

/// A decoder surface of the worker, as the buffer it was bound to a slot with: a DMA-BUF
/// descriptor and the bytes of it that frames may use. Every frame in that slot hands out the
/// same `Arc<Surface>`, so a consumer that maps the buffer into its device context can keep
/// the mapping keyed by the `Arc`'s identity ([`Arc::as_ptr`]) for as long as it holds a clone.
///
/// **A consumer that maps the buffer holds a clone until it has unmapped it.** The worker
/// keeps the surfaces of a pool alive until the last `Surface` of the pool is dropped in this
/// process, and destroys them then, so that no surface is destroyed while a device context
/// still maps it (`ToWorker::PoolGone` says what was measured with the other order).
#[derive(Debug)]
pub struct Surface {
    fd: OwnedFd,
    len: u64,
    _pool: Arc<PoolToken>,
}

impl Surface {
    pub(crate) fn new(fd: OwnedFd, len: u64, pool: Arc<PoolToken>) -> Self {
        Self {
            fd,
            len,
            _pool: pool,
        }
    }

    /// Bytes of the buffer that frames may use. The descriptor was checked to be at least
    /// this long.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the buffer has no bytes (never: a surface is bound with a length above 0).
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl AsFd for Surface {
    /// The buffer's descriptor, to import into a device context. It came from the worker:
    /// the importer decides whether it is device memory at all.
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

/// Where the pixels of a [`DeviceFrame`] are.
#[derive(Debug, Clone, Copy)]
pub enum Place<'a> {
    /// In the decoder's device region ([`crate::DeviceRegion`]): `len` bytes at `offset`.
    /// Plane offsets of the frame's descriptor are relative to `offset`.
    Region {
        /// Which of the decoder's regions ([`crate::DeviceRegion::id`]): a decoder may be
        /// given another while frames of the one before are still held.
        region: u32,
        /// The slot's start in the region.
        offset: u64,
        /// Bytes of the slot.
        len: u64,
    },
    /// In a decoder surface of the worker. Plane offsets of the frame's descriptor are
    /// relative to the start of the buffer.
    Surface(&'a Arc<Surface>),
}

/// The memory of a device frame, owned.
#[derive(Debug)]
pub(crate) enum DeviceMem {
    Region { region: u32, offset: u64, len: u64 },
    Surface(Arc<Surface>),
}

/// A decoded picture that stayed on the card: NV12 or P010 as decoded, at the source's size,
/// in device memory that is this frame's until it is dropped (dropping it gives the slot back,
/// from any thread). The worker does not write the slot while the frame is held; one that
/// breaks the protocol can, as with host frames, and what a consumer then reads is some mix of
/// pixel values.
///
/// There is no accessor that copies the pixels to the host: they are read on the card, where
/// [`DeviceFrame::place`] says.
#[derive(Debug)]
pub struct DeviceFrame {
    /// The validated descriptor (a copy in this process). Plane offsets and strides are
    /// multiples of 4.
    pub desc: VideoFrameDesc,
    mem: DeviceMem,
    slot: Option<ValidSlot>,
    generation: u64,
    queue: Arc<ReleaseQueue>,
}

impl DeviceFrame {
    /// Where the picture is.
    pub fn place(&self) -> Place<'_> {
        match &self.mem {
            DeviceMem::Region {
                region,
                offset,
                len,
            } => Place::Region {
                region: *region,
                offset: *offset,
                len: *len,
            },
            DeviceMem::Surface(s) => Place::Surface(s),
        }
    }
}

impl Drop for DeviceFrame {
    fn drop(&mut self) {
        if let Some(s) = self.slot.take() {
            self.queue.push(self.generation, s);
        }
    }
}

/// A decoded frame.
#[derive(Debug)]
pub enum Decoded {
    /// A picture in host memory.
    Video(VideoFrame),
    /// A picture in device memory (a stream announced with `device_frames`).
    DeviceVideo(DeviceFrame),
    /// A block of audio.
    Audio(AudioFrame),
}

impl Decoded {
    /// The stream it belongs to.
    pub fn stream(&self) -> tb_media::StreamIndex {
        match self {
            Self::Video(v) => v.desc.stream,
            Self::DeviceVideo(v) => v.desc.stream,
            Self::Audio(a) => a.desc.stream,
        }
    }
}

pub(crate) fn video(
    desc: VideoFrameDesc,
    map: Arc<Mapping>,
    slot: ValidSlot,
    generation: u64,
    queue: Arc<ReleaseQueue>,
) -> Decoded {
    Decoded::Video(VideoFrame {
        desc,
        slot: SlotGuard {
            map,
            slot: Some(slot),
            generation,
            queue,
        },
    })
}

pub(crate) fn device_video(
    desc: VideoFrameDesc,
    mem: DeviceMem,
    slot: ValidSlot,
    generation: u64,
    queue: Arc<ReleaseQueue>,
) -> Decoded {
    Decoded::DeviceVideo(DeviceFrame {
        desc,
        mem,
        slot: Some(slot),
        generation,
        queue,
    })
}

pub(crate) fn audio(
    desc: AudioFrameDesc,
    map: Arc<Mapping>,
    slot: ValidSlot,
    generation: u64,
    queue: Arc<ReleaseQueue>,
) -> Decoded {
    Decoded::Audio(AudioFrame {
        desc,
        slot: SlotGuard {
            map,
            slot: Some(slot),
            generation,
            queue,
        },
    })
}
