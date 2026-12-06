//! A bit reader over one syncframe that reads a field with one 64-bit load.
//!
//! The frame is copied into a buffer with [`PAD`] zero bytes after it, so a read at any
//! position up to the frame's end can load eight bytes without a bounds branch per bit. A read
//! that would pass the frame's end is an error, never a panic.

use super::FrameError;

/// Zero bytes after the frame in the reader's buffer.
pub(super) const PAD: usize = 8;

/// Reads bits, most significant first, from `buf[..len_bits / 8]`.
pub(super) struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
    len_bits: usize,
}

impl<'a> Reader<'a> {
    /// A reader of the first `len` bytes of `buf`, which must have [`PAD`] more bytes after
    /// them (a shorter buffer reads as truncated where the padding is missing).
    pub(super) fn new(buf: &'a [u8], len: usize) -> Self {
        Self {
            buf,
            pos: 0,
            len_bits: len.min(buf.len().saturating_sub(PAD)) * 8,
        }
    }

    /// Reads `n` bits, 0..=32.
    #[inline]
    pub(super) fn get(&mut self, n: u32) -> Result<u32, FrameError> {
        if n == 0 {
            return Ok(0);
        }
        let end = self.pos + n as usize;
        if end > self.len_bits {
            return Err(FrameError::Truncated);
        }
        let byte = self.pos >> 3;
        let word: [u8; 8] = self
            .buf
            .get(byte..byte + 8)
            .and_then(|s| s.try_into().ok())
            .ok_or(FrameError::Truncated)?;
        let v = u64::from_be_bytes(word) << (self.pos & 7);
        self.pos = end;
        Ok((v >> (64 - n)) as u32)
    }

    /// Reads one bit.
    #[inline]
    pub(super) fn flag(&mut self) -> Result<bool, FrameError> {
        Ok(self.get(1)? == 1)
    }

    /// Skips `n` bits.
    pub(super) fn skip(&mut self, n: usize) -> Result<(), FrameError> {
        if self.pos + n > self.len_bits {
            return Err(FrameError::Truncated);
        }
        self.pos += n;
        Ok(())
    }

    /// Moves to bit `pos`.
    pub(super) fn seek(&mut self, pos: usize) -> Result<(), FrameError> {
        if pos > self.len_bits {
            return Err(FrameError::Truncated);
        }
        self.pos = pos;
        Ok(())
    }

    /// The bit position.
    #[cfg(test)]
    pub(super) fn position(&self) -> usize {
        self.pos
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_fields_across_bytes_and_stops_at_the_end() {
        let mut buf = vec![0b1011_0011, 0b0101_0101, 0xff];
        buf.extend([0u8; PAD]);
        let mut r = Reader::new(&buf, 3);
        assert_eq!(r.get(3), Ok(0b101));
        assert_eq!(r.get(7), Ok(0b100_1101));
        assert_eq!(r.get(14), Ok(0b01_0101_1111_1111));
        assert_eq!(r.position(), 24);
        assert_eq!(r.get(1), Err(FrameError::Truncated));
        let mut r = Reader::new(&buf, 3);
        assert_eq!(r.get(32), Err(FrameError::Truncated));
        assert_eq!(r.get(24), Ok(0xb355ff));
    }
}
