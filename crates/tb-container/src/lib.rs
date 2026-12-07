//! The file containers a file input may hold besides MPEG-TS, read in pure Rust into
//! `tb_media` events: Matroska / WebM ([`mkv`]) and MP4 / QuickTime ([`mp4`]).
//!
//! Container parsing stays in the server and in safe Rust, as `tb-tsin` (MPEG-TS), `tb-rtmp`
//! (FLV) and `tb-hls` (fragmented MP4) do it: libav, in the sandboxed decoder worker, sees
//! codec packets only (docs/SPEC.md §9.2). Timed-text tracks need no decoder at all: they come
//! out as [`tb_media::CodecId::Text`] packets for `tb_subtitles::TextStream`.
//!
//! Both readers report malformed input as a [`ContainerError`] and never panic; tracks that
//! are not carried (bitmap subtitles among them) are listed as [`Skipped`].
#![forbid(unsafe_code)]

pub mod mkv;
pub mod mp4;

use tb_media::Rational;

/// Which container a file is, by its first bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    /// MPEG-2 transport stream (a sync byte 0x47 every 188 bytes).
    MpegTs,
    /// Matroska or WebM (the EBML magic 1A 45 DF A3).
    Matroska,
    /// MP4 / QuickTime (an `ftyp`, `moov`, `mdat`, `free`, `skip` or `wide` box first).
    Mp4,
}

/// The container of a file that begins with `head` (at least 8 bytes; 2 × 188 + 1 to tell a
/// transport stream for sure), if it is one of the three.
pub fn sniff(head: &[u8]) -> Option<Container> {
    if head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Some(Container::Matroska);
    }
    if let Some(k) = head.get(4..8)
        && matches!(k, b"ftyp" | b"moov" | b"mdat" | b"free" | b"skip" | b"wide")
    {
        return Some(Container::Mp4);
    }
    if head.first() == Some(&0x47)
        && head.get(188).is_none_or(|b| *b == 0x47)
        && head.get(376).is_none_or(|b| *b == 0x47)
    {
        return Some(Container::MpegTs);
    }
    None
}

/// Why a file could not be read (further).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ContainerError {
    /// Reading failed.
    #[error("read: {0}")]
    Io(String),
    /// The file ends inside an element.
    #[error("the file ends inside an element")]
    Truncated,
    /// The structure is not what the format says.
    #[error("{0}")]
    Malformed(String),
}

/// A track that is not carried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    /// Its number (Matroska `TrackNumber`, MP4 `track_ID`).
    pub track: u64,
    /// What it is (the codec ID or sample entry, and why it is not carried).
    pub what: String,
    /// Its language, if given.
    pub language: Option<[u8; 3]>,
    /// It is a bitmap subtitle track (PGS, VobSub, DVB subtitles): captions are made from
    /// text, so these are not read.
    pub bitmap: bool,
}

/// An ISO 639-2 code from a container's language string (`und` and anything that is not
/// three letters: none). Upper case is folded.
pub fn language_code(s: &str) -> Option<[u8; 3]> {
    let s = s.trim_end_matches('\0').trim();
    let b = s.as_bytes();
    if b.len() != 3 || !b.iter().all(u8::is_ascii_alphabetic) {
        return None;
    }
    let l = [
        b[0].to_ascii_lowercase(),
        b[1].to_ascii_lowercase(),
        b[2].to_ascii_lowercase(),
    ];
    (&l != b"und").then_some(l)
}

/// The frame rate of a frame period of `ns` nanoseconds, when it is one of the usual rates
/// (within 0.1 %).
pub fn frame_rate_of_period(ns: u64) -> Option<Rational> {
    const RATES: [(u32, u32); 8] = [
        (24000, 1001),
        (24, 1),
        (25, 1),
        (30000, 1001),
        (30, 1),
        (50, 1),
        (60000, 1001),
        (60, 1),
    ];
    RATES.iter().find_map(|&(n, d)| {
        let want = 1_000_000_000u64 * u64::from(d) / u64::from(n);
        (ns.abs_diff(want).saturating_mul(1000) <= want).then(|| Rational::new(n, d).ok())?
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffing() {
        assert_eq!(
            sniff(&[0x1A, 0x45, 0xDF, 0xA3, 0, 0, 0, 0]),
            Some(Container::Matroska)
        );
        assert_eq!(sniff(b"\0\0\0\x20ftypisom"), Some(Container::Mp4));
        let mut ts = vec![0u8; 400];
        ts[0] = 0x47;
        ts[188] = 0x47;
        ts[376] = 0x47;
        assert_eq!(sniff(&ts), Some(Container::MpegTs));
        ts[188] = 0;
        assert_eq!(sniff(&ts), None);
        assert_eq!(sniff(b"WEBVTT\n\n"), None);
    }

    #[test]
    fn languages_and_rates() {
        assert_eq!(language_code("ENG"), Some(*b"eng"));
        assert_eq!(language_code("und"), None);
        assert_eq!(language_code("en"), None);
        assert_eq!(
            frame_rate_of_period(33_366_667),
            Some(Rational::new(30000, 1001).unwrap())
        );
        assert_eq!(
            frame_rate_of_period(40_000_000),
            Some(Rational::new(25, 1).unwrap())
        );
        assert_eq!(frame_rate_of_period(12_345_678), None);
    }
}
