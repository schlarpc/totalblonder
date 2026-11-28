//! The stream indices of an HLS session.
//!
//! A session has up to [`PLAYLISTS`] media playlists (the variant's and its audio
//! renditions'), each with streams of its own, numbered by the origin: the track_ID of an
//! fMP4 track, the PID of a transport stream. Stream `k` of playlist `r` has index
//! `r · 0x2000 + k` for the whole session.
//!
//! A [`tb_media::StreamIndex`] is 16 bits, so that sum is right only for `r < 8` and
//! `k < 0x2000`. Both are types here: a [`Slot`] is one of the eight playlists and a
//! [`Local`] is a stream number below 0x2000, each made only by a constructor that refuses
//! anything else, and [`Slot::stream`] joins three bits and thirteen bits, which cannot
//! overflow or make two streams one. (`0x2000 * r as u16` wrapped at the ninth playlist, and
//! `track_ID as u16` made track 65537 the same stream as track 1.)

use tb_media::StreamIndex;

/// Bits of a stream's number within its playlist.
const LOCAL_BITS: u32 = 13;

/// The most media playlists of a session: the variant's and seven audio renditions'.
pub(super) const PLAYLISTS: usize = 1 << (u16::BITS - LOCAL_BITS);

/// One of the playlists of a session: 0 the variant's, the others its audio renditions'.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Slot(u8);

impl Slot {
    /// Every slot there is, in order. A session gives its playlists their slots by going
    /// through these, so it cannot have more playlists than slots.
    pub(super) fn all() -> impl Iterator<Item = Slot> {
        (0..PLAYLISTS).filter_map(|r| u8::try_from(r).ok().map(Slot))
    }

    /// Its place among the playlists, `0 .. PLAYLISTS`.
    pub(super) fn index(self) -> usize {
        usize::from(self.0)
    }

    /// Whether it is an audio rendition's (not the variant's).
    pub(super) fn is_rendition(self) -> bool {
        self.0 != 0
    }

    /// The session's index of this playlist's stream `k`.
    pub(super) fn stream(self, k: Local) -> StreamIndex {
        // three bits beside thirteen
        StreamIndex((u16::from(self.0) << LOCAL_BITS) | k.0)
    }
}

/// The number of a stream within its playlist: a track_ID or a PID, below 0x2000.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Local(u16);

impl Local {
    /// Stream `k`; `None` when `k` is 0x2000 or more.
    pub(super) fn new(k: u32) -> Option<Self> {
        u16::try_from(k)
            .ok()
            .filter(|k| k >> LOCAL_BITS == 0)
            .map(Local)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indices_do_not_overflow_or_collide() {
        assert_eq!(PLAYLISTS, 8);
        let slots: Vec<Slot> = Slot::all().collect();
        assert_eq!(slots.len(), 8);
        assert!(!slots[0].is_rendition() && slots[1..].iter().all(|s| s.is_rendition()));
        assert_eq!(
            slots.iter().map(|s| s.index()).collect::<Vec<_>>(),
            [0, 1, 2, 3, 4, 5, 6, 7]
        );
        // track_ID as u16: 0x2000 and up ran into the next playlist, 65537 became 1
        for bad in [0x2000, 0x2001, 0xFFFF, 0x1_0000, 0x1_0001, u32::MAX] {
            assert_eq!(Local::new(bad), None, "{bad:#x}");
        }
        let k = |n| Local::new(n).unwrap();
        assert_eq!(slots[0].stream(k(1)), StreamIndex(1));
        assert_eq!(slots[1].stream(k(1)), StreamIndex(0x2001));
        assert_eq!(slots[1].stream(k(0x1FFF)), StreamIndex(0x3FFF));
        assert_eq!(slots[7].stream(k(0)), StreamIndex(0xE000));
        assert_eq!(slots[7].stream(k(0x1FFF)), StreamIndex(0xFFFF));
        // every (slot, local) is its own index
        let mut seen = std::collections::HashSet::new();
        for s in &slots {
            for n in [0, 1, 2, 0x100, 0x1FFE, 0x1FFF] {
                assert!(seen.insert(s.stream(k(n))));
            }
        }
    }
}
