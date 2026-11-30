//! A bit reader for the syntax of H.264 (with Exp-Golomb codes, §9.1) and E-AC-3.

/// Reads bits most significant first; every read returns `None` past the end.
#[derive(Debug, Clone)]
pub(crate) struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Bits<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// One bit.
    pub(crate) fn bit(&mut self) -> Option<bool> {
        let b = *self.data.get(self.pos / 8)?;
        let v = (b >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Some(v == 1)
    }

    /// `n` bits (at most 32) as an unsigned number.
    pub(crate) fn u(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | u32::from(self.bit()?);
        }
        Some(v)
    }

    /// Skips `n` bits.
    pub(crate) fn skip(&mut self, n: usize) -> Option<()> {
        let to = self.pos.checked_add(n)?;
        if to > self.data.len() * 8 {
            return None;
        }
        self.pos = to;
        Some(())
    }

    /// ue(v), H.264 §9.1 (at most 31 leading zeros).
    pub(crate) fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.bit()? {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let rest = self.u(zeros)?;
        Some(((1u64 << zeros) - 1 + u64::from(rest)).min(u64::from(u32::MAX)) as u32)
    }

    /// se(v), H.264 §9.1.1.
    pub(crate) fn se(&mut self) -> Option<i32> {
        let k = self.ue()?;
        let m = k.div_ceil(2) as i32;
        Some(if k % 2 == 1 { m } else { -m })
    }
}

/// The RBSP of a NAL unit's payload: emulation_prevention_three_byte removed (H.264 §7.3.1,
/// §7.4.1).
pub(crate) fn rbsp(ebsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ebsp.len());
    let mut zeros = 0;
    for &b in ebsp {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exp_golomb() {
        // 1 | 010 | 011 | 00100 | 00101 -> 0, 1, 2, 3 (ue) then se of 4 -> -2.
        let d = [0b1010_0110, 0b0100_0010, 0b1000_0000];
        let mut b = Bits::new(&d);
        assert_eq!(b.ue(), Some(0));
        assert_eq!(b.ue(), Some(1));
        assert_eq!(b.ue(), Some(2));
        assert_eq!(b.ue(), Some(3));
        assert_eq!(b.se(), Some(-2));
    }

    #[test]
    fn emulation_prevention() {
        assert_eq!(
            rbsp(&[0, 0, 3, 1, 0, 0, 3, 0, 3]),
            vec![0, 0, 1, 0, 0, 0, 3]
        );
    }
}
