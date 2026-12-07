//! An MP4 / QuickTime demuxer for whole files (ISO/IEC 14496-12:2022), with the sample tables
//! of `moov`: the kind of file an encoder or `ffmpeg` writes, `moov` before or after `mdat`.
//! (Fragmented MP4 is `tb_hls::fmp4`'s.)
//!
//! Read per `trak` (§8.3 to §8.7): `tkhd` `track_ID`, `mdhd` timescale and language, `hdlr`,
//! `edts/elst`'s first edit that has media (its `media_time` is where presentation starts),
//! and `stbl`: `stsd`'s first entry, `stts` (decoding times), `ctts` (composition offsets),
//! `stsc`, `stsz` or `stz2`, `stco` or `co64` (where the samples are), `stss` (sync samples).
//!
//! - Audio and video tracks (`vide`, `soun`): their sample entries as `tb_hls::fmp4` reads
//!   them (H.264, HEVC, AV1, VP9, AAC, MPEG audio, AC-3, E-AC-3, Opus).
//! - Timed text (`text`, `sbtl`, `subt` handlers):
//!   - `tx3g` (3GPP TS 26.245 timed text, `mov_text`): each sample is a 16-bit length, the
//!     text (UTF-8, or UTF-16 with its byte order mark) and modifier boxes, of which `styl`
//!     (§5.16: style records of character ranges, with bold 1, italic 2, underline 4 in
//!     `face-style-flags`, and the text color) is read. The entry's default style record and
//!     justification apply to the whole sample. A sample becomes a [`CodecId::Text`] packet
//!     of SubRip markup (`<i>`, `<u>`, `<font color>`, `{\anN}`), as `tb_subtitles` reads it;
//!     an empty sample (the gap between two cues) is no packet. Other modifier boxes
//!     (`hlit`, `hclr`, `krok`, `dlay`, `href`, `tbox`, `blnk`, `twrp`) are not read.
//!   - `wvtt` (ISO/IEC 14496-30 §7: WebVTT): the `vttC` configuration (the file's header)
//!     is the stream's extradata, and each sample's `vttc` boxes' `payl` (the cue text) one
//!     packet; `sttg` (the cue settings) is not read, so cues are placed by their text alone.
//!   - Anything else (`stpp` TTML, `c608` CEA-608 in a track) is listed as skipped.
//!
//! Times are in the track's timescale. Video gets decoding times from `stts` and presentation
//! times from them plus `ctts`, less the edit's `media_time`; the other tracks the same.
//! Samples of all tracks are given in the order of their decoding times.
//!
//! A hostile file gives an error, never a panic: `moov` is read into memory only up to
//! [`MAX_MOOV`] bytes, a track has at most [`MAX_SAMPLES`] samples, a sample at most
//! [`MAX_SAMPLE`] bytes.

use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};

use tb_media::{
    AudioHint, CodecId, InputEvent, Packet, Rational, StreamIndex, StreamInfo, VideoHint,
};

use crate::{ContainerError, Skipped};

/// The largest `moov` read: 64 MiB.
pub const MAX_MOOV: u64 = 64 << 20;
/// The most samples of one track (more than 24 hours at 60 frames a second).
pub const MAX_SAMPLES: u32 = 8_000_000;
/// The largest sample read: 32 MiB.
pub const MAX_SAMPLE: u32 = 32 << 20;

fn bad(s: impl Into<String>) -> ContainerError {
    ContainerError::Malformed(format!("MP4: {}", s.into()))
}

/// What a timed-text track's samples are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextKind {
    /// `tx3g`, with the entry's defaults.
    Tx3g(Tx3gStyle),
    /// `wvtt`.
    Wvtt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Tx3gStyle {
    italic: bool,
    underline: bool,
    /// 0xRRGGBB, if not white.
    color: Option<u32>,
    /// `{\anN}` for the entry's justification, if not bottom center.
    an: Option<u8>,
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    offset: u64,
    size: u32,
    dts: i64,
    pts: i64,
    duration: u32,
    sync: bool,
}

#[derive(Debug)]
struct Track {
    info: StreamInfo,
    text: Option<TextKind>,
    samples: Vec<Sample>,
    next: usize,
    timescale: u32,
}

/// An MP4 reader (see the module documentation).
pub struct Mp4<R> {
    r: R,
    tracks: Vec<Track>,
    skipped: Vec<Skipped>,
    out: VecDeque<InputEvent>,
}

/// One box in memory: its type and payload.
fn boxes(b: &[u8]) -> impl Iterator<Item = Result<([u8; 4], &[u8]), ContainerError>> {
    let mut rest = b;
    let mut failed = false;
    std::iter::from_fn(move || {
        if rest.is_empty() || failed {
            return None;
        }
        let r = (|| {
            let size32 = be32(rest, 0)?;
            let kind: [u8; 4] = rest
                .get(4..8)
                .and_then(|k| k.try_into().ok())
                .ok_or_else(|| bad("box header truncated"))?;
            let (size, head) = match size32 {
                0 => (rest.len(), 8),
                1 => (
                    usize::try_from(be64(rest, 8)?).map_err(|_| bad("box too large"))?,
                    16,
                ),
                n => (n as usize, 8),
            };
            let payload = rest.get(head..size).ok_or_else(|| {
                bad(format!(
                    "box {} of {size} bytes in {} left",
                    String::from_utf8_lossy(&kind),
                    rest.len()
                ))
            })?;
            rest = &rest[size..];
            Ok((kind, payload))
        })();
        failed = r.is_err();
        Some(r)
    })
}

fn child<'a>(b: &'a [u8], kind: &[u8; 4]) -> Result<Option<&'a [u8]>, ContainerError> {
    for x in boxes(b) {
        let (k, p) = x?;
        if &k == kind {
            return Ok(Some(p));
        }
    }
    Ok(None)
}

fn be16(b: &[u8], at: usize) -> Result<u16, ContainerError> {
    b.get(at..at + 2)
        .map(|s| u16::from_be_bytes([s[0], s[1]]))
        .ok_or_else(|| bad("field truncated"))
}

fn be32(b: &[u8], at: usize) -> Result<u32, ContainerError> {
    b.get(at..at + 4)
        .map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or_else(|| bad("field truncated"))
}

fn be64(b: &[u8], at: usize) -> Result<u64, ContainerError> {
    b.get(at..at + 8)
        .map(|s| u64::from_be_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
        .ok_or_else(|| bad("field truncated"))
}

impl<R: Read + Seek> Mp4<R> {
    /// Reads the file's `moov` (wherever it is) and its sample tables; `Streams` is the first
    /// event.
    pub fn open(mut r: R) -> Result<Self, ContainerError> {
        let io = |e: std::io::Error| ContainerError::Io(e.to_string());
        let len = r.seek(SeekFrom::End(0)).map_err(io)?;
        let mut at = 0u64;
        let moov = loop {
            if at + 8 > len {
                return Err(bad("no moov"));
            }
            r.seek(SeekFrom::Start(at)).map_err(io)?;
            let mut h = [0u8; 16];
            r.read_exact(&mut h[..8]).map_err(io)?;
            let size32 = u32::from_be_bytes([h[0], h[1], h[2], h[3]]);
            let (size, head) = match size32 {
                0 => (len - at, 8),
                1 => {
                    r.read_exact(&mut h[8..16]).map_err(io)?;
                    (be64(&h, 8)?, 16)
                }
                n => (u64::from(n), 8),
            };
            if size < head || at + size > len {
                return Err(bad(format!("a box of {size} bytes at {at}")));
            }
            if &h[4..8] == b"moov" {
                if size - head > MAX_MOOV {
                    return Err(bad(format!("a moov of {size} bytes")));
                }
                let mut m = vec![0u8; (size - head) as usize];
                r.read_exact(&mut m).map_err(io)?;
                break m;
            }
            at += size;
        };
        let mut tracks = Vec::new();
        let mut skipped = Vec::new();
        for x in boxes(&moov) {
            let (k, trak) = x?;
            if &k != b"trak" {
                continue;
            }
            match track(trak, tracks.len())? {
                Ok(t) => {
                    if tracks.len() < usize::from(u16::MAX) {
                        tracks.push(t);
                    }
                }
                Err(Some(s)) => skipped.push(s),
                Err(None) => {}
            }
        }
        let mut out = VecDeque::new();
        out.push_back(InputEvent::Streams(
            tracks.iter().map(|t: &Track| t.info.clone()).collect(),
        ));
        Ok(Self {
            r,
            tracks,
            skipped,
            out,
        })
    }

    /// The tracks left out, and why.
    pub fn skipped(&self) -> &[Skipped] {
        &self.skipped
    }

    /// The next event: `Streams`, then the samples of every track in decoding order. `None`
    /// at the end.
    pub fn next_event(&mut self) -> Result<Option<InputEvent>, ContainerError> {
        loop {
            if let Some(e) = self.out.pop_front() {
                return Ok(Some(e));
            }
            // the track whose next sample decodes first (times compared across timescales)
            let mut best: Option<(usize, i128)> = None;
            for (i, t) in self.tracks.iter().enumerate() {
                let Some(s) = t.samples.get(t.next) else {
                    continue;
                };
                let k = i128::from(s.dts) * 1_000_000_000 / i128::from(t.timescale);
                if best.is_none_or(|(_, b)| k < b) {
                    best = Some((i, k));
                }
            }
            let Some((i, _)) = best else {
                return Ok(None);
            };
            let t = &mut self.tracks[i];
            let s = t.samples[t.next];
            t.next += 1;
            let io = |e: std::io::Error| match e.kind() {
                std::io::ErrorKind::UnexpectedEof => ContainerError::Truncated,
                _ => ContainerError::Io(e.to_string()),
            };
            self.r.seek(SeekFrom::Start(s.offset)).map_err(io)?;
            let mut data = vec![0u8; s.size as usize];
            self.r.read_exact(&mut data).map_err(io)?;
            let data = match t.text {
                None => data,
                Some(TextKind::Tx3g(style)) => match tx3g_markup(&data, style) {
                    Some(x) => x.into_bytes(),
                    None => continue,
                },
                Some(TextKind::Wvtt) => match wvtt_text(&data) {
                    Some(x) => x.into_bytes(),
                    None => continue,
                },
            };
            let text = t.text.is_some();
            self.out.push_back(InputEvent::Packet(Packet {
                stream: t.info.index,
                pts: Some(s.pts),
                dts: (!text).then_some(s.dts),
                duration: Some(i64::from(s.duration)),
                keyframe: s.sync,
                data,
            }));
        }
    }
}

/// A `trak`: `Ok` a carried track, `Err(Some)` one left out, `Err(None)` one that is not
/// media (a hint or timecode track).
#[allow(clippy::type_complexity, reason = "three outcomes of one track")]
fn track(trak: &[u8], index: usize) -> Result<Result<Track, Option<Skipped>>, ContainerError> {
    let tkhd = child(trak, b"tkhd")?.ok_or_else(|| bad("trak without tkhd"))?;
    let id = if tkhd.first() == Some(&1) {
        be32(tkhd, 20)?
    } else {
        be32(tkhd, 12)?
    };
    let mdia = child(trak, b"mdia")?.ok_or_else(|| bad("trak without mdia"))?;
    let mdhd = child(mdia, b"mdhd")?.ok_or_else(|| bad("mdia without mdhd"))?;
    let (timescale, lang_at) = if mdhd.first() == Some(&1) {
        (be32(mdhd, 20)?, 32)
    } else {
        (be32(mdhd, 12)?, 20)
    };
    if timescale == 0 {
        return Err(bad(format!("track {id}: timescale 0")));
    }
    let l = be16(mdhd, lang_at)?;
    let language = crate::language_code(&String::from_utf8_lossy(&[
        ((l >> 10) & 31) as u8 + 0x60,
        ((l >> 5) & 31) as u8 + 0x60,
        (l & 31) as u8 + 0x60,
    ]));
    let hdlr = child(mdia, b"hdlr")?.ok_or_else(|| bad("mdia without hdlr"))?;
    let handler: [u8; 4] = hdlr
        .get(8..12)
        .and_then(|h| h.try_into().ok())
        .ok_or_else(|| bad("hdlr truncated"))?;
    let stbl = child(mdia, b"minf")?
        .map(|m| child(m, b"stbl"))
        .transpose()?
        .flatten()
        .ok_or_else(|| bad(format!("track {id}: no stbl")))?;
    let stsd = child(stbl, b"stsd")?.ok_or_else(|| bad(format!("track {id}: no stsd")))?;
    let (entry_kind, entry) = boxes(stsd.get(8..).ok_or_else(|| bad("stsd truncated"))?)
        .next()
        .ok_or_else(|| bad("stsd without entries"))??;
    let skipped = |what: String, bitmap: bool| Skipped {
        track: u64::from(id),
        what,
        language,
        bitmap,
    };
    let entry_name = String::from_utf8_lossy(&entry_kind).into_owned();
    let tb = Rational::new(1, timescale).map_err(|_| bad("timescale"))?;
    let (info, text) = match &handler {
        b"vide" | b"soun" => {
            let t = tb_hls::fmp4::trak(trak)
                .map_err(|e| bad(e.0))?
                .ok_or_else(|| bad("a media track that is not one"))?;
            let Some(codec) = t.codec else {
                return Ok(Err(Some(skipped(
                    t.unsupported.unwrap_or(entry_name),
                    false,
                ))));
            };
            (
                StreamInfo {
                    index: StreamIndex(index as u16),
                    codec,
                    time_base: tb,
                    extradata: t.extradata,
                    video: VideoHint {
                        width: t.size.map(|s| s.0),
                        height: t.size.map(|s| s.1),
                        frame_rate: None,
                    },
                    audio: AudioHint {
                        sample_rate: t.audio.map(|a| a.1),
                        channels: t.audio.map(|a| a.0),
                    },
                    language,
                },
                None,
            )
        }
        b"text" | b"sbtl" | b"subt" => {
            let (kind, extradata) = match &entry_kind {
                b"tx3g" => (TextKind::Tx3g(tx3g_entry(entry)), Vec::new()),
                b"wvtt" => {
                    let cfg = entry
                        .get(8..)
                        .map(|c| child(c, b"vttC"))
                        .transpose()?
                        .flatten()
                        .filter(|c| c.starts_with(b"WEBVTT"))
                        .map_or_else(|| b"WEBVTT\n".to_vec(), <[u8]>::to_vec);
                    (TextKind::Wvtt, cfg)
                }
                _ => {
                    return Ok(Err(Some(skipped(
                        format!("subtitle sample entry {entry_name}"),
                        false,
                    ))));
                }
            };
            (
                StreamInfo {
                    index: StreamIndex(index as u16),
                    codec: CodecId::Text,
                    time_base: tb,
                    extradata,
                    video: VideoHint::default(),
                    audio: AudioHint::default(),
                    language,
                },
                Some(kind),
            )
        }
        _ => return Ok(Err(None)),
    };
    let samples = sample_table(stbl, edit_start(trak)?)?;
    Ok(Ok(Track {
        info,
        text,
        samples,
        next: 0,
        timescale,
    }))
}

/// The `media_time` of the first edit that has media (`elst`, §8.6.6), else 0.
fn edit_start(trak: &[u8]) -> Result<i64, ContainerError> {
    let Some(elst) = child(trak, b"edts")?
        .map(|e| child(e, b"elst"))
        .transpose()?
        .flatten()
    else {
        return Ok(0);
    };
    let v1 = elst.first() == Some(&1);
    let n = be32(elst, 4)?;
    let w = if v1 { 20 } else { 12 };
    for i in 0..n.min(64) as usize {
        let at = 8 + i * w;
        let t = if v1 {
            be64(elst, at + 8)? as i64
        } else {
            i64::from(be32(elst, at + 4)? as i32)
        };
        if t >= 0 {
            return Ok(t);
        }
    }
    Ok(0)
}

/// Every sample of a track: where, how large, when (§8.6, §8.7).
fn sample_table(stbl: &[u8], shift: i64) -> Result<Vec<Sample>, ContainerError> {
    // sizes
    let sizes: Vec<u32> = if let Some(stsz) = child(stbl, b"stsz")? {
        let fixed = be32(stsz, 4)?;
        let n = be32(stsz, 8)?;
        if n > MAX_SAMPLES {
            return Err(bad(format!("{n} samples")));
        }
        if fixed != 0 {
            vec![fixed; n as usize]
        } else {
            (0..n as usize)
                .map(|i| be32(stsz, 12 + 4 * i))
                .collect::<Result<_, _>>()?
        }
    } else if let Some(stz2) = child(stbl, b"stz2")? {
        let field = *stz2.get(7).ok_or_else(|| bad("stz2 truncated"))?;
        let n = be32(stz2, 8)?;
        if n > MAX_SAMPLES {
            return Err(bad(format!("{n} samples")));
        }
        (0..n as usize)
            .map(|i| match field {
                4 => stz2
                    .get(12 + i / 2)
                    .map(|b| u32::from(if i % 2 == 0 { b >> 4 } else { b & 15 }))
                    .ok_or_else(|| bad("stz2 truncated")),
                8 => stz2
                    .get(12 + i)
                    .map(|b| u32::from(*b))
                    .ok_or_else(|| bad("stz2 truncated")),
                16 => be16(stz2, 12 + 2 * i).map(u32::from),
                _ => Err(bad("stz2 field size")),
            })
            .collect::<Result<_, _>>()?
    } else {
        return Err(bad("no stsz"));
    };
    let n = sizes.len();
    // chunk offsets
    let chunks: Vec<u64> = if let Some(stco) = child(stbl, b"stco")? {
        let k = be32(stco, 4)?.min(MAX_SAMPLES);
        (0..k as usize)
            .map(|i| be32(stco, 8 + 4 * i).map(u64::from))
            .collect::<Result<_, _>>()?
    } else if let Some(co64) = child(stbl, b"co64")? {
        let k = be32(co64, 4)?.min(MAX_SAMPLES);
        (0..k as usize)
            .map(|i| be64(co64, 8 + 8 * i))
            .collect::<Result<_, _>>()?
    } else {
        return Err(bad("no stco"));
    };
    let stsc = child(stbl, b"stsc")?.ok_or_else(|| bad("no stsc"))?;
    let runs: Vec<(u32, u32)> = (0..be32(stsc, 4)?.min(MAX_SAMPLES) as usize)
        .map(|i| Ok((be32(stsc, 8 + 12 * i)?, be32(stsc, 12 + 12 * i)?)))
        .collect::<Result<_, ContainerError>>()?;
    let mut offsets = Vec::with_capacity(n);
    for (r, &(first, per)) in runs.iter().enumerate() {
        let last = runs
            .get(r + 1)
            .map_or(chunks.len() as u32, |x| x.0.saturating_sub(1));
        if first == 0 || per > MAX_SAMPLES {
            return Err(bad("stsc entry"));
        }
        for c in first..=last {
            let Some(&base) = chunks.get(c as usize - 1) else {
                break;
            };
            let mut at = base;
            for _ in 0..per {
                if offsets.len() == n {
                    break;
                }
                offsets.push(at);
                at = at.saturating_add(u64::from(sizes[offsets.len() - 1]));
            }
        }
    }
    if offsets.len() < n {
        return Err(bad(format!(
            "{} samples in chunks, {n} sized",
            offsets.len()
        )));
    }
    // decoding times
    let stts = child(stbl, b"stts")?.ok_or_else(|| bad("no stts"))?;
    let mut durations = Vec::with_capacity(n);
    for i in 0..be32(stts, 4)?.min(MAX_SAMPLES) as usize {
        let count = be32(stts, 8 + 8 * i)?;
        let delta = be32(stts, 12 + 8 * i)?;
        for _ in 0..count {
            if durations.len() == n {
                break;
            }
            durations.push(delta);
        }
    }
    durations.resize(n, durations.last().copied().unwrap_or(0));
    // composition offsets
    let mut offs = vec![0i64; n];
    if let Some(ctts) = child(stbl, b"ctts")? {
        let v1 = ctts.first() == Some(&1);
        let mut k = 0;
        for i in 0..be32(ctts, 4)?.min(MAX_SAMPLES) as usize {
            let count = be32(ctts, 8 + 8 * i)?;
            let raw = be32(ctts, 12 + 8 * i)?;
            let o = if v1 {
                i64::from(raw as i32)
            } else {
                i64::from(raw)
            };
            for _ in 0..count {
                if k == n {
                    break;
                }
                offs[k] = o;
                k += 1;
            }
        }
    }
    let sync: Option<Vec<u32>> = child(stbl, b"stss")?
        .map(|s| {
            (0..be32(s, 4)?.min(MAX_SAMPLES) as usize)
                .map(|i| be32(s, 8 + 4 * i))
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;
    let mut out = Vec::with_capacity(n);
    let mut dts = 0i64;
    for i in 0..n {
        if sizes[i] > MAX_SAMPLE {
            return Err(bad(format!("a sample of {} bytes", sizes[i])));
        }
        out.push(Sample {
            offset: offsets[i],
            size: sizes[i],
            dts: dts - shift,
            pts: dts + offs[i] - shift,
            duration: durations[i],
            sync: sync
                .as_ref()
                .is_none_or(|s| s.binary_search(&(i as u32 + 1)).is_ok()),
        });
        dts = dts.saturating_add(i64::from(durations[i]));
    }
    Ok(out)
}

/// The defaults of a `tx3g` sample entry (3GPP TS 26.245 §5.16): justification and the
/// default style record.
fn tx3g_entry(e: &[u8]) -> Tx3gStyle {
    // SampleEntry (8), displayFlags (4), horizontal and vertical justification, background
    // color (4), BoxRecord (8), StyleRecord (12)
    let h = e.get(12).map_or(1, |b| *b as i8);
    let v = e.get(13).map_or(-1, |b| *b as i8);
    let an = match (v, h) {
        (-1, 1) => None,
        (0, 0) => Some(7),
        (0, -1) => Some(9),
        (0, _) => Some(8),
        (1, 0) => Some(4),
        (1, -1) => Some(6),
        (1, _) => Some(5),
        (_, 0) => Some(1),
        (_, -1) => Some(3),
        _ => None,
    };
    let face = e.get(32).copied().unwrap_or(0);
    let color = e
        .get(34..37)
        .map(|c| (u32::from(c[0]) << 16) | (u32::from(c[1]) << 8) | u32::from(c[2]))
        .filter(|c| *c != 0xFF_FFFF);
    Tx3gStyle {
        italic: face & 2 != 0,
        underline: face & 4 != 0,
        color,
        an,
    }
}

/// A `tx3g` sample as SubRip markup; `None` for an empty one.
fn tx3g_markup(s: &[u8], d: Tx3gStyle) -> Option<String> {
    let len = usize::from(u16::from_be_bytes([*s.first()?, *s.get(1)?]));
    let raw = s.get(2..2 + len)?;
    let text: String = if raw.starts_with(&[0xFE, 0xFF]) {
        let u: Vec<u16> = raw[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes(*c))
            .collect();
        String::from_utf16_lossy(&u)
    } else {
        String::from_utf8_lossy(raw).into_owned()
    };
    if text.trim().is_empty() {
        return None;
    }
    let chars: Vec<char> = text.chars().collect();
    let mut styles = vec![d; chars.len()];
    // modifier boxes after the text
    for b in boxes(&s[2 + len..]).map_while(Result::ok) {
        if &b.0 != b"styl" {
            continue;
        }
        let p = b.1;
        let n = p
            .get(..2)
            .map_or(0, |x| usize::from(u16::from_be_bytes([x[0], x[1]])));
        for k in 0..n {
            let Some(r) = p.get(2 + 12 * k..14 + 12 * k) else {
                break;
            };
            let start = usize::from(u16::from_be_bytes([r[0], r[1]]));
            let end = usize::from(u16::from_be_bytes([r[2], r[3]])).min(chars.len());
            let face = r[6];
            let rgb = (u32::from(r[8]) << 16) | (u32::from(r[9]) << 8) | u32::from(r[10]);
            for st in styles.iter_mut().take(end).skip(start) {
                st.italic = face & 2 != 0;
                st.underline = face & 4 != 0;
                st.color = (rgb != 0xFF_FFFF).then_some(rgb);
            }
        }
    }
    let mut out = String::new();
    if let Some(an) = d.an {
        out.push_str(&format!("{{\\an{an}}}"));
    }
    let mut i = 0;
    while i < chars.len() {
        let st = styles[i];
        let mut j = i;
        while j < chars.len() && styles[j] == st {
            j += 1;
        }
        let mut close = String::new();
        if let Some(c) = st.color {
            out.push_str(&format!("<font color=\"#{c:06x}\">"));
            close.insert_str(0, "</font>");
        }
        if st.italic {
            out.push_str("<i>");
            close.insert_str(0, "</i>");
        }
        if st.underline {
            out.push_str("<u>");
            close.insert_str(0, "</u>");
        }
        for &c in &chars[i..j] {
            match c {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '\r' => {}
                c => out.push(c),
            }
        }
        out.push_str(&close);
        i = j;
    }
    Some(out)
}

/// The cue text of a `wvtt` sample: the `payl` of each `vttc`, joined by line breaks; `None`
/// for a sample of `vtte` only.
fn wvtt_text(s: &[u8]) -> Option<String> {
    let mut parts = Vec::new();
    for (k, p) in boxes(s).map_while(Result::ok) {
        if &k != b"vttc" {
            continue;
        }
        if let Ok(Some(t)) = child(p, b"payl") {
            parts.push(String::from_utf8_lossy(t).into_owned());
        }
    }
    let t = parts.join("\n");
    (!t.trim().is_empty()).then_some(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bx(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut v = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(payload);
        v
    }

    fn full(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut p = vec![0, 0, 0, 0];
        p.extend_from_slice(body);
        bx(kind, &p)
    }

    fn u32s(v: &[u32]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_be_bytes()).collect()
    }

    /// A file of one tx3g track in Spanish with two samples (a styled cue, an empty gap),
    /// `moov` after `mdat`.
    fn file() -> Vec<u8> {
        let mut s1 = Vec::new();
        let text = "Hola <mundo>";
        s1.extend_from_slice(&(text.len() as u16).to_be_bytes());
        s1.extend_from_slice(text.as_bytes());
        // styl: chars 0..4 italic yellow
        let mut styl = 1u16.to_be_bytes().to_vec();
        styl.extend_from_slice(&[0, 0, 0, 4, 0, 1, 2, 18, 255, 255, 0, 255]);
        s1.extend_from_slice(&bx(b"styl", &styl));
        let s2 = vec![0u8, 0];
        let ftyp = bx(b"ftyp", b"isom\0\0\0\0");
        let mdat_at = ftyp.len() as u32 + 8;
        let mdat = bx(b"mdat", &[s1.clone(), s2.clone()].concat());
        let mut tkhd = vec![0u8; 80];
        tkhd[12..16].copy_from_slice(&7u32.to_be_bytes());
        let mut mdhd = vec![0u8; 20];
        mdhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
        // "spa": s=19, p=16, a=1
        let l: u16 = (19 << 10) | (16 << 5) | 1;
        let mut mdhd_b = mdhd.clone();
        mdhd_b.extend_from_slice(&l.to_be_bytes());
        mdhd_b.extend_from_slice(&[0, 0]);
        let mut hdlr = vec![0u8; 8];
        hdlr.extend_from_slice(b"sbtl");
        hdlr.extend_from_slice(&[0u8; 13]);
        let mut entry = vec![0u8; 8]; // reserved, data_reference_index
        entry.extend_from_slice(&[0, 0, 0, 0, 1, 0xFF]); // flags, center, bottom
        entry.extend_from_slice(&[0, 0, 0, 0]); // background
        entry.extend_from_slice(&[0u8; 8]); // box
        entry.extend_from_slice(&[0, 0, 0, 0, 0, 1, 0, 18, 255, 255, 255, 255]);
        let stsd = full(b"stsd", &[u32s(&[1]), bx(b"tx3g", &entry)].concat());
        let stts = full(b"stts", &u32s(&[2, 1, 1500, 1, 500]));
        let stsc = full(b"stsc", &u32s(&[1, 1, 2, 1]));
        let stsz = full(b"stsz", &u32s(&[0, 2, s1.len() as u32, s2.len() as u32]));
        let stco = full(b"stco", &u32s(&[2, mdat_at, mdat_at + s1.len() as u32]));
        let stbl = bx(b"stbl", &[stsd, stts, stsc, stsz, stco].concat());
        let minf = bx(b"minf", &stbl);
        let mdia = bx(
            b"mdia",
            &[bx(b"mdhd", &mdhd_b), bx(b"hdlr", &hdlr), minf].concat(),
        );
        let elst = full(b"elst", &u32s(&[1, 2000, 0, 0x0001_0000]));
        let trak = bx(
            b"trak",
            &[bx(b"tkhd", &tkhd), bx(b"edts", &elst), mdia].concat(),
        );
        let moov = bx(b"moov", &trak);
        [ftyp, mdat, moov].concat()
    }

    #[test]
    fn tx3g_track() {
        let f = file();
        let mut m = Mp4::open(std::io::Cursor::new(f)).unwrap();
        let Some(InputEvent::Streams(s)) = m.next_event().unwrap() else {
            panic!()
        };
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].codec, CodecId::Text);
        assert_eq!(s[0].language, Some(*b"spa"));
        assert_eq!(s[0].time_base, Rational::new(1, 1000).unwrap());
        let Some(InputEvent::Packet(p)) = m.next_event().unwrap() else {
            panic!()
        };
        assert_eq!((p.pts, p.duration), (Some(0), Some(1500)));
        assert_eq!(
            String::from_utf8(p.data).unwrap(),
            "<font color=\"#ffff00\"><i>Hola</i></font> &lt;mundo&gt;"
        );
        // the empty sample is no packet
        assert_eq!(m.next_event().unwrap(), None);
    }

    #[test]
    fn hostile_files_are_errors() {
        let f = file();
        for cut in 0..f.len() {
            if let Ok(mut m) = Mp4::open(std::io::Cursor::new(&f[..cut])) {
                for _ in 0..10 {
                    if !matches!(m.next_event(), Ok(Some(_))) {
                        break;
                    }
                }
            }
        }
        let mut x = 0x9E37_79B9u32;
        for _ in 0..3000 {
            let mut g = f.clone();
            for _ in 0..3 {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                let k = (x as usize) % g.len();
                g[k] = (x >> 8) as u8;
            }
            if let Ok(mut m) = Mp4::open(std::io::Cursor::new(g)) {
                for _ in 0..10 {
                    if !matches!(m.next_event(), Ok(Some(_))) {
                        break;
                    }
                }
            }
        }
    }

    #[test]
    fn justification_and_wvtt() {
        let mut e = vec![0u8; 38];
        e[12] = 0; // left
        e[13] = 0; // top
        assert_eq!(tx3g_entry(&e).an, Some(7));
        let mut s = Vec::new();
        s.extend_from_slice(&bx(b"vttc", &bx(b"payl", b"<i>one</i>")));
        s.extend_from_slice(&bx(b"vttc", &bx(b"payl", b"two")));
        assert_eq!(wvtt_text(&s).as_deref(), Some("<i>one</i>\ntwo"));
        assert_eq!(wvtt_text(&bx(b"vtte", &[])), None);
    }
}
