//! The frame pool as the worker sees it: a read-only mapping of the parent's sealed memfd,
//! and the planes of a slot as addresses for the encoder's C code.
//!
//! The parent writes a slot only while the worker does not hold it, but a parent with a bug
//! could write it at any time; and the memory is shared. So no Rust reference into it is ever
//! made: the planes are raw addresses that only the encoder's C code reads (a racing write
//! can only change pixel values). The memfd is sealed against shrinking (the worker checks its
//! size before mapping it), so every address stays backed while the mapping lives.

use std::os::fd::{AsFd, OwnedFd};
use std::ptr::NonNull;

/// A read-only shared mapping of the frame pool.
#[derive(Debug)]
pub struct Pool {
    base: NonNull<u8>,
    len: usize,
    slots: u16,
    slot_bytes: usize,
    width: u32,
    height: u32,
    _fd: OwnedFd,
}

/// A slot's picture: planar 8-bit 4:2:0, rows unpadded (Y, then U, then V).
#[derive(Debug, Clone, Copy)]
pub struct Picture {
    /// Addresses of the planes, inside the pool's mapping.
    pub planes: [*const u8; 3],
    /// Bytes per row of each plane.
    pub strides: [i32; 3],
}

impl Pool {
    /// Maps `slots × slot_bytes` bytes of `fd` read-only, after checking the memfd is at least
    /// that large.
    pub fn map(fd: OwnedFd, slots: u16, slot_bytes: u64) -> Result<Self, rustix::io::Errno> {
        let len = u64::from(slots)
            .checked_mul(slot_bytes)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n > 0)
            .ok_or(rustix::io::Errno::INVAL)?;
        tb_sandbox::shm::check(fd.as_fd(), len as u64)?;
        // SAFETY: a new read-only shared mapping at an address the kernel chooses; nothing
        // else refers to it. The memfd is sealed against shrinking by the parent (checked to
        // be large enough just above), so the pages stay backed.
        let p = unsafe {
            rustix::mm::mmap(
                std::ptr::null_mut(),
                len,
                rustix::mm::ProtFlags::READ,
                rustix::mm::MapFlags::SHARED,
                fd.as_fd(),
                0,
            )?
        };
        let base = NonNull::new(p.cast::<u8>()).ok_or(rustix::io::Errno::NOMEM)?;
        Ok(Self {
            base,
            len,
            slots,
            slot_bytes: len / usize::from(slots),
            width: 0,
            height: 0,
            _fd: fd,
        })
    }

    /// The picture size the slots hold from now on. False if a picture does not fit a slot.
    pub fn set_size(&mut self, width: u32, height: u32) -> bool {
        let (w, h) = (width as usize, height as usize);
        let need = w * h + 2 * (w / 2) * (h / 2);
        if need == 0 || need > self.slot_bytes {
            return false;
        }
        self.width = width;
        self.height = height;
        true
    }

    /// The picture in `slot`, or `None` for a slot outside the pool or before a size is set.
    pub fn picture(&self, slot: u16) -> Option<Picture> {
        if slot >= self.slots || self.width == 0 {
            return None;
        }
        let (w, h) = (self.width as usize, self.height as usize);
        let off = usize::from(slot) * self.slot_bytes;
        let offs = [off, off + w * h, off + w * h + (w / 2) * (h / 2)];
        // (in bounds: the slot holds a picture, set_size checked)
        if offs[2] + (w / 2) * (h / 2) > self.len {
            return None;
        }
        let base = self.base.as_ptr().cast_const();
        Some(Picture {
            // wrapping_add: plain address arithmetic, no dereference here
            planes: offs.map(|o| base.wrapping_add(o)),
            strides: [w as i32, (w / 2) as i32, (w / 2) as i32],
        })
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        // SAFETY: the mapping this object made. Nothing keeps an address into it beyond a
        // call: the encoder copies a picture inside `encode` and keeps no pointer to it.
        let _ = unsafe { rustix::mm::munmap(self.base.as_ptr().cast(), self.len) };
    }
}
