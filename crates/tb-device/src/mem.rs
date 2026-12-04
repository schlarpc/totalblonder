//! Buffer handles and the arena allocator.
//!
//! An adapter owns two blocks of memory, taken once when it is made: the device arena and the
//! host arena (pinned, for the CUDA adapter). A buffer is an offset and a length in one of
//! them. The core lays batches out with [`ArenaAlloc`], which is arithmetic on offsets: making
//! or freeing a batch needs no call into a driver (the C++ `Arena`).

/// A region of the device arena.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct DevBuf {
    /// Offset of the first byte from the start of the arena.
    pub off: u64,
    /// Length in bytes.
    pub len: u64,
}

/// A region of the host arena.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct HostBuf {
    /// Offset of the first byte from the start of the arena.
    pub off: u64,
    /// Length in bytes.
    pub len: u64,
}

macro_rules! buf_impl {
    ($t:ident) => {
        impl $t {
            /// A region of `len` bytes at `off`.
            pub const fn new(off: u64, len: u64) -> Self {
                Self { off, len }
            }
            /// The part of this region that starts `off` bytes in and is `len` bytes long, or
            /// `None` when it does not lie inside.
            pub fn slice(self, off: u64, len: u64) -> Option<Self> {
                let end = off.checked_add(len)?;
                (end <= self.len).then(|| Self {
                    off: self.off + off,
                    len,
                })
            }
            /// One past the last byte.
            pub const fn end(self) -> u64 {
                self.off + self.len
            }
            /// Whether the region lies inside an arena of `arena` bytes.
            pub fn fits(self, arena: u64) -> bool {
                self.off.checked_add(self.len).is_some_and(|e| e <= arena)
            }
        }
    };
}
buf_impl!(DevBuf);
buf_impl!(HostBuf);

impl HostBuf {
    /// The bytes of this region in the host arena, or `None` when it does not lie inside.
    pub fn of(self, arena: &[u8]) -> Option<&[u8]> {
        arena.get(usize::try_from(self.off).ok()?..usize::try_from(self.end()).ok()?)
    }
    /// The bytes of this region in the host arena, mutable.
    pub fn of_mut(self, arena: &mut [u8]) -> Option<&mut [u8]> {
        arena.get_mut(usize::try_from(self.off).ok()?..usize::try_from(self.end()).ok()?)
    }
}

/// Which part of the device memory a buffer lies in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Segment {
    /// The base arena.
    Base,
    /// Extent `k`.
    Extent(usize),
}

/// The device memory beyond the base arena: `cap` equal ranges of offsets (*extents*), each a
/// driver allocation of its own that exists only while it is *mapped*. Extent `k` covers the
/// offsets `ext0 + k * ext_len .. + ext_len`, where `ext0` is the base arena's length rounded
/// up to a multiple of `ext_len`: no extent's offsets overlap the base arena's, and an offset
/// names its segment by arithmetic. A buffer lies wholly inside the base arena or inside one
/// extent; an adapter adds the address of that segment's allocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtentMap {
    base_len: u64,
    ext0: u64,
    ext_len: u64,
    mapped: Vec<bool>,
}

impl ExtentMap {
    /// A base arena of `base_len` bytes and no extents.
    pub const fn none(base_len: u64) -> Self {
        Self {
            base_len,
            ext0: base_len,
            ext_len: 0,
            mapped: Vec::new(),
        }
    }

    /// A base arena of `base_len` bytes and `cap` extents of `ext_len` bytes, none mapped.
    /// `None` when `ext_len` is 0 or the offsets do not fit 64 bits.
    pub fn new(base_len: u64, ext_len: u64, cap: usize) -> Option<Self> {
        if ext_len == 0 {
            return None;
        }
        let ext0 = base_len.checked_next_multiple_of(ext_len)?;
        ext0.checked_add(ext_len.checked_mul(u64::try_from(cap).ok()?)?)?;
        Some(Self {
            base_len,
            ext0,
            ext_len,
            mapped: vec![false; cap],
        })
    }

    /// Bytes of the base arena.
    pub fn base_len(&self) -> u64 {
        self.base_len
    }
    /// Offset of extent 0.
    pub fn ext0(&self) -> u64 {
        self.ext0
    }
    /// Bytes of one extent (0: there are none).
    pub fn ext_len(&self) -> u64 {
        self.ext_len
    }
    /// Number of extents, mapped or not.
    pub fn cap(&self) -> usize {
        self.mapped.len()
    }
    /// Which extents are mapped.
    pub fn mapped(&self) -> &[bool] {
        &self.mapped
    }
    /// Whether extent `k` is mapped.
    pub fn is_mapped(&self, k: usize) -> bool {
        self.mapped.get(k).copied().unwrap_or(false)
    }
    /// One past the last offset of the last extent.
    pub fn end(&self) -> u64 {
        // (`new` checked the product and the sum)
        self.ext0 + self.ext_len * self.mapped.len() as u64
    }
    /// The offsets of all extents.
    pub fn all(&self) -> DevBuf {
        DevBuf::new(self.ext0, self.end() - self.ext0)
    }

    /// The offsets of extent `k`, mapped or not.
    pub fn range(&self, k: usize) -> Option<DevBuf> {
        (k < self.mapped.len())
            .then(|| DevBuf::new(self.ext0 + self.ext_len * k as u64, self.ext_len))
    }

    /// The segment `b` lies wholly inside: the base arena, or a mapped extent. `None` for a
    /// region that crosses the end of its segment, lies in an extent that is not mapped or
    /// lies outside everything. A region of no bytes belongs where its offset does; at the
    /// end of a segment, to that segment if it is there.
    pub fn segment(&self, b: DevBuf) -> Option<Segment> {
        if b.fits(self.base_len) {
            return Some(Segment::Base);
        }
        let end = b.off.checked_add(b.len)?;
        if self.ext_len == 0 || b.off < self.ext0 {
            return None;
        }
        let k = usize::try_from((b.off - self.ext0) / self.ext_len).ok()?;
        if self.is_mapped(k) && self.range(k).is_some_and(|r| end <= r.end()) {
            return Some(Segment::Extent(k));
        }
        let before = k.checked_sub(1)?;
        (b.len == 0 && self.is_mapped(before) && self.range(before)?.end() == b.off)
            .then_some(Segment::Extent(before))
    }

    /// As [`ExtentMap::segment`], with the offset of `b` inside its segment.
    pub fn locate(&self, b: DevBuf) -> Option<(Segment, u64)> {
        Some(match self.segment(b)? {
            Segment::Base => (Segment::Base, b.off),
            Segment::Extent(k) => (Segment::Extent(k), b.off - self.range(k)?.off),
        })
    }

    /// Mark extent `k` mapped or not. Whether that changed anything (`false` also for a `k`
    /// that is no extent).
    pub fn set_mapped(&mut self, k: usize, mapped: bool) -> bool {
        match self.mapped.get_mut(k) {
            Some(m) if *m != mapped => {
                *m = mapped;
                true
            }
            _ => false,
        }
    }

    /// Mark every extent not mapped.
    pub fn unmap_all(&mut self) {
        self.mapped.fill(false);
    }
}

/// First-fit allocator over one arena: a list of free ranges, neighbors merged on return.
/// Port of the C++ `Arena` without the mutex (the core is single-threaded).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArenaAlloc {
    size: u64,
    /// Free ranges as (offset, length), ascending, never adjacent.
    free: Vec<(u64, u64)>,
}

impl ArenaAlloc {
    /// An allocator over `size` bytes, all free.
    pub fn new(size: u64) -> Self {
        Self {
            size,
            free: if size > 0 {
                vec![(0, size)]
            } else {
                Vec::new()
            },
        }
    }

    /// Size of the arena.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Take `len` bytes from the first free range that has them. Returns the offset.
    pub fn take(&mut self, len: u64) -> Option<u64> {
        if len == 0 {
            return None;
        }
        let i = self.free.iter().position(|&(_, n)| n >= len)?;
        let (off, n) = self.free[i];
        if n == len {
            self.free.remove(i);
        } else {
            self.free[i] = (off + len, n - len);
        }
        Some(off)
    }

    /// Take `len` bytes from the end of the highest free range, if it has them: what is
    /// taken so lies above everything [`ArenaAlloc::take`] hands out while the ranges below
    /// last. Returns the offset.
    pub fn take_tail(&mut self, len: u64) -> Option<u64> {
        let &(off, n) = self.free.last()?;
        if len == 0 || n < len {
            return None;
        }
        if n == len {
            self.free.pop();
        } else if let Some(last) = self.free.last_mut() {
            last.1 = n - len;
        }
        Some(off + n - len)
    }

    /// Give back `len` bytes at `off` (a range obtained from [`ArenaAlloc::take`]).
    pub fn give(&mut self, off: u64, len: u64) {
        let i = self.free.partition_point(|&(o, _)| o < off);
        self.free.insert(i, (off, len));
        if i + 1 < self.free.len() && self.free[i].0 + self.free[i].1 == self.free[i + 1].0 {
            self.free[i].1 += self.free[i + 1].1;
            self.free.remove(i + 1);
        }
        if i > 0 && self.free[i - 1].0 + self.free[i - 1].1 == self.free[i].0 {
            self.free[i - 1].1 += self.free[i].1;
            self.free.remove(i);
        }
    }

    /// Bytes not taken.
    pub fn free_bytes(&self) -> u64 {
        self.free.iter().map(|&(_, n)| n).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn take_give_merges() {
        let mut a = ArenaAlloc::new(1000);
        let x = a.take(100).unwrap();
        let y = a.take(200).unwrap();
        let z = a.take(300).unwrap();
        assert_eq!((x, y, z), (0, 100, 300));
        assert_eq!(a.free_bytes(), 400);
        a.give(y, 200);
        assert_eq!(a.take(250), Some(600));
        a.give(x, 100);
        a.give(z, 300);
        a.give(600, 250);
        assert_eq!(a, ArenaAlloc::new(1000));
        assert_eq!(a.take(1001), None);
    }

    #[test]
    fn the_tail_is_taken_from_the_end() {
        let mut a = ArenaAlloc::new(1000);
        assert_eq!(a.take_tail(0), None);
        assert_eq!(a.take_tail(1001), None);
        assert_eq!(a.take_tail(300), Some(700));
        // the rest is taken from the front as before, and never reaches into the tail
        assert_eq!(a.take(100), Some(0));
        assert_eq!(a.take(601), None);
        // the next tail lies below the first, at the end of what is free
        assert_eq!(a.take_tail(200), Some(500));
        assert_eq!(a.take(400), Some(100));
        assert_eq!(a.free_bytes(), 0);
        assert_eq!(a.take_tail(1), None);
        // the highest free range is the one asked: no lower one is searched
        let mut b = ArenaAlloc::new(1000);
        let x = b.take(1000).unwrap();
        b.give(x, 500);
        b.give(900, 100);
        assert_eq!(b.take_tail(200), None);
        assert_eq!(b.take_tail(100), Some(900));
        assert_eq!(b.take_tail(500), Some(0));
    }

    #[test]
    fn slices_stay_inside() {
        let b = DevBuf::new(64, 100);
        assert_eq!(b.slice(10, 90), Some(DevBuf::new(74, 90)));
        assert_eq!(b.slice(10, 91), None);
        assert!(b.fits(164) && !b.fits(163));
    }

    #[test]
    fn extents_follow_the_base_arena() {
        let none = ExtentMap::none(1000);
        assert_eq!((none.cap(), none.range(0)), (0, None));
        assert_eq!(none.segment(DevBuf::new(0, 1000)), Some(Segment::Base));
        assert_eq!(none.segment(DevBuf::new(1000, 0)), Some(Segment::Base));
        assert_eq!(none.segment(DevBuf::new(1, 1000)), None);
        assert_eq!(none.segment(DevBuf::new(u64::MAX, 2)), None);

        assert_eq!(ExtentMap::new(1000, 0, 4), None);
        assert_eq!(ExtentMap::new(1000, u64::MAX / 2, 4), None);
        let mut m = ExtentMap::new(1000, 256, 3).unwrap();
        assert_eq!(
            (m.base_len(), m.ext0(), m.ext_len(), m.cap()),
            (1000, 1024, 256, 3)
        );
        assert_eq!(m.all(), DevBuf::new(1024, 768));
        assert_eq!(m.range(2), Some(DevBuf::new(1536, 256)));
        assert_eq!(m.range(3), None);
        // nothing mapped: only the base arena
        assert_eq!(m.segment(DevBuf::new(1024, 16)), None);
        assert_eq!(m.segment(DevBuf::new(984, 16)), Some(Segment::Base));
        assert!(m.set_mapped(1, true) && !m.set_mapped(1, true) && !m.set_mapped(3, true));
        assert_eq!(m.mapped(), [false, true, false]);
        assert_eq!(m.segment(DevBuf::new(1280, 256)), Some(Segment::Extent(1)));
        assert_eq!(
            m.locate(DevBuf::new(1290, 8)),
            Some((Segment::Extent(1), 10))
        );
        assert_eq!(m.locate(DevBuf::new(990, 8)), Some((Segment::Base, 990)));
        // crossing an end, the gap behind the base arena, an extent that is not mapped
        assert_eq!(m.segment(DevBuf::new(1280, 257)), None);
        assert_eq!(m.segment(DevBuf::new(1279, 2)), None);
        assert_eq!(m.segment(DevBuf::new(1000, 8)), None);
        assert_eq!(m.segment(DevBuf::new(1024, 1)), None);
        assert_eq!(m.segment(DevBuf::new(1536, 1)), None);
        assert_eq!(m.segment(DevBuf::new(1792, 0)), None);
        assert_eq!(m.segment(DevBuf::new(1535, u64::MAX)), None);
        // no bytes: where the offset is
        assert_eq!(m.segment(DevBuf::new(1280, 0)), Some(Segment::Extent(1)));
        assert_eq!(
            m.locate(DevBuf::new(1536, 0)),
            Some((Segment::Extent(1), 256))
        );
        assert_eq!(m.segment(DevBuf::new(1000, 0)), Some(Segment::Base));
        assert!(m.set_mapped(1, false));
        assert_eq!(m.segment(DevBuf::new(1280, 256)), None);
        m.set_mapped(0, true);
        m.unmap_all();
        assert_eq!(m.mapped(), [false; 3]);
    }
}
