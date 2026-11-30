//! Reading the bits of a raw byte sequence payload (RBSP): fixed-length fields, Exp-Golomb
//! codes (H.264 §9.1), more_rbsp_data() and rbsp_trailing_bits() (§7.2, §7.3.2.11).
//!
//! Every read names the syntax element, so an error says what was being read. No read can
//! loop or allocate: an Exp-Golomb code is at most 63 bits long.

use crate::error::ParseError;

/// A reader over the bits of an RBSP (emulation prevention already removed).
#[derive(Debug, Clone)]
pub(crate) struct BitReader<'a> {
    data: &'a [u8],
    /// Position in bits from the start.
    pos: usize,
}

impl<'a> BitReader<'a> {
    /// A reader at the first bit of `data`.
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// Bits left to read.
    pub(crate) fn bits_left(&self) -> usize {
        (self.data.len() * 8).saturating_sub(self.pos)
    }

    /// Position in bits from the start.
    pub(crate) fn position(&self) -> usize {
        self.pos
    }

    /// True on a byte boundary.
    pub(crate) fn byte_aligned(&self) -> bool {
        self.pos.is_multiple_of(8)
    }

    /// One bit.
    pub(crate) fn bit(&mut self, element: &'static str) -> Result<bool, ParseError> {
        let byte = *self
            .data
            .get(self.pos / 8)
            .ok_or(ParseError::Truncated { element })?;
        let b = (byte >> (7 - (self.pos % 8))) & 1;
        self.pos += 1;
        Ok(b == 1)
    }

    /// `n` bits (0 to 32), most significant first: u(n).
    pub(crate) fn u(&mut self, n: u32, element: &'static str) -> Result<u32, ParseError> {
        debug_assert!(n <= 32);
        if self.bits_left() < n as usize {
            return Err(ParseError::Truncated { element });
        }
        let mut v: u64 = 0;
        for _ in 0..n {
            v = (v << 1) | u64::from(self.bit(element)?);
        }
        // n <= 32, so v fits.
        Ok(u32::try_from(v).unwrap_or(u32::MAX))
    }

    /// An 8-bit field.
    pub(crate) fn u8(&mut self, element: &'static str) -> Result<u8, ParseError> {
        let v = self.u(8, element)?;
        Ok(u8::try_from(v).unwrap_or(u8::MAX))
    }

    /// Skips `n` bits.
    pub(crate) fn skip(&mut self, n: usize, element: &'static str) -> Result<(), ParseError> {
        if self.bits_left() < n {
            return Err(ParseError::Truncated { element });
        }
        self.pos += n;
        Ok(())
    }

    /// An unsigned Exp-Golomb code: ue(v) (§9.1). Values up to 2^32 − 2.
    pub(crate) fn ue(&mut self, element: &'static str) -> Result<u32, ParseError> {
        let mut zeros = 0u32;
        while !self.bit(element)? {
            zeros += 1;
            if zeros > 31 {
                return Err(ParseError::ExpGolombTooLong { element });
            }
        }
        if zeros == 0 {
            return Ok(0);
        }
        let rest = self.u(zeros, element)?;
        // (2^zeros − 1) + rest <= 2^32 − 2 for zeros <= 31.
        let v = ((1u64 << zeros) - 1) + u64::from(rest);
        u32::try_from(v).map_err(|_| ParseError::ExpGolombTooLong { element })
    }

    /// ue(v) that must not exceed `max`.
    pub(crate) fn ue_max(&mut self, max: u32, element: &'static str) -> Result<u32, ParseError> {
        let v = self.ue(element)?;
        if v > max {
            return Err(ParseError::OutOfRange {
                element,
                value: i64::from(v),
                min: 0,
                max: i64::from(max),
            });
        }
        Ok(v)
    }

    /// A signed Exp-Golomb code: se(v) (§9.1.1).
    pub(crate) fn se(&mut self, element: &'static str) -> Result<i32, ParseError> {
        let k = i64::from(self.ue(element)?);
        let magnitude = (k + 1) / 2;
        let v = if k % 2 == 1 { magnitude } else { -magnitude };
        // |v| <= 2^31 − 1.
        Ok(i32::try_from(v).unwrap_or(0))
    }

    /// se(v) that must lie in `min..=max`.
    pub(crate) fn se_range(
        &mut self,
        min: i32,
        max: i32,
        element: &'static str,
    ) -> Result<i32, ParseError> {
        let v = self.se(element)?;
        if v < min || v > max {
            return Err(ParseError::OutOfRange {
                element,
                value: i64::from(v),
                min: i64::from(min),
                max: i64::from(max),
            });
        }
        Ok(v)
    }

    /// more_rbsp_data() (§7.2): true if there is more data before the rbsp_stop_one_bit.
    pub(crate) fn more_rbsp_data(&self) -> bool {
        match last_one_bit(self.data) {
            Some(stop) => self.pos < stop,
            None => false,
        }
    }

    /// rbsp_trailing_bits() (§7.3.2.11): the stop bit, zero bits to the byte boundary, and
    /// nothing after.
    pub(crate) fn trailing_bits(&mut self, structure: &'static str) -> Result<(), ParseError> {
        let stop = self
            .bit("rbsp_stop_one_bit")
            .map_err(|_| ParseError::TrailingBits {
                structure,
                detail: "the data ends before the stop bit",
            })?;
        if !stop {
            return Err(ParseError::TrailingBits {
                structure,
                detail: "rbsp_stop_one_bit is 0 (the structure is longer than its syntax)",
            });
        }
        while !self.byte_aligned() {
            if self.bit("rbsp_alignment_zero_bit")? {
                return Err(ParseError::TrailingBits {
                    structure,
                    detail: "an rbsp_alignment_zero_bit is 1",
                });
            }
        }
        if self.pos / 8 < self.data.len() {
            return Err(ParseError::TrailingBits {
                structure,
                detail: "bytes follow the trailing bits",
            });
        }
        Ok(())
    }
}

/// Position (in bits) of the last bit equal to one, which is the rbsp_stop_one_bit of a
/// well-formed RBSP.
fn last_one_bit(data: &[u8]) -> Option<usize> {
    let (i, byte) = data.iter().enumerate().rev().find(|(_, b)| **b != 0)?;
    let tz = byte.trailing_zeros() as usize;
    Some(i * 8 + 7 - tz)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]
    use super::*;

    #[test]
    fn exp_golomb_values() {
        // 1, 010, 011, 00100, 00101 = 0, 1, 2, 3, 4; then se 010 = +1, 011 = -1
        // bits: 1 010 011 00100 00101 010 011 -> pad with stop bit
        let bits = "1010011001000010101001110000000";
        let mut bytes = vec![0u8; bits.len().div_ceil(8)];
        for (i, c) in bits.chars().enumerate() {
            if c == '1' {
                bytes[i / 8] |= 0x80 >> (i % 8);
            }
        }
        let mut r = BitReader::new(&bytes);
        assert_eq!(r.ue("a").unwrap(), 0);
        assert_eq!(r.ue("a").unwrap(), 1);
        assert_eq!(r.ue("a").unwrap(), 2);
        assert_eq!(r.ue("a").unwrap(), 3);
        assert_eq!(r.ue("a").unwrap(), 4);
        assert_eq!(r.se("a").unwrap(), 1);
        assert_eq!(r.se("a").unwrap(), -1);
    }

    #[test]
    fn exp_golomb_limits() {
        // 31 zeros, a one and 31 ones: 2^32 - 2.
        let mut bytes = vec![0u8; 8];
        for pos in 31..63 {
            bytes[pos / 8] |= 0x80 >> (pos % 8);
        }
        let mut r = BitReader::new(&bytes);
        assert_eq!(r.ue("x").unwrap(), u32::MAX - 1);
        // 32 zeros: too long.
        let mut r = BitReader::new(&[0, 0, 0, 0, 0x80]);
        assert_eq!(
            r.ue("x"),
            Err(ParseError::ExpGolombTooLong { element: "x" })
        );
        // All zeros: never loops past the end.
        let mut r = BitReader::new(&[0, 0]);
        assert_eq!(r.ue("x"), Err(ParseError::Truncated { element: "x" }));
        // se of the largest code
        let mut r = BitReader::new(&bytes);
        assert_eq!(r.se("x").unwrap(), -(i32::MAX));
    }

    #[test]
    fn trailing_bits_and_more_data() {
        let mut r = BitReader::new(&[0b1010_0000]);
        assert!(r.more_rbsp_data());
        assert!(r.bit("a").unwrap());
        assert!(r.more_rbsp_data());
        assert!(!r.bit("b").unwrap());
        assert!(!r.more_rbsp_data());
        r.trailing_bits("t").unwrap();
        let mut r = BitReader::new(&[0b1000_0000, 0]);
        assert!(r.trailing_bits("t").is_err());
        let mut r = BitReader::new(&[0b1100_0000]);
        assert!(r.trailing_bits("t").is_err());
        let mut r = BitReader::new(&[]);
        assert!(!r.more_rbsp_data());
        assert!(r.trailing_bits("t").is_err());
    }
}
