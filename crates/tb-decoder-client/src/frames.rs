//! Decoded frames as the caller holds them: a validated descriptor and the slot of shared
//! memory it lives in, given back to the worker when the frame is dropped.

use std::sync::{Arc, Mutex, PoisonError};

use rustix::fd::{AsFd, OwnedFd};
use tb_decoder_proto::pool::{ValidSlot, plane_shapes};
use tb_media::{AudioFrameDesc, VideoFrameDesc};
use tb_sandbox::shm::Mapping;

/// Slots given back by dropped frames (from any thread), collected by the decoder's next
/// call. The eventfd wakes a thread waiting in [`crate::Decoder::poll`] or on its descriptor.
#[derive(Debug)]
pub(crate) struct ReleaseQueue {
    slots: Mutex<Vec<(u64, ValidSlot)>>,
    wake: OwnedFd,
}

impl ReleaseQueue {
    pub(crate) fn new(wake: OwnedFd) -> Arc<Self> {
        Arc::new(Self {
            slots: Mutex::new(Vec::new()),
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

/// A decoded frame.
#[derive(Debug)]
pub enum Decoded {
    /// A picture.
    Video(VideoFrame),
    /// A block of audio.
    Audio(AudioFrame),
}

impl Decoded {
    /// The stream it belongs to.
    pub fn stream(&self) -> tb_media::StreamIndex {
        match self {
            Self::Video(v) => v.desc.stream,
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
