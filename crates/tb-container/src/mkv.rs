//! A Matroska / WebM demuxer (RFC 9559, Matroska; RFC 8794, EBML), read front to back.
//!
//! Read: the EBML header (`DocType` `matroska` or `webm`), the `Segment`'s `Info`
//! (`TimestampScale`), `Tracks` (per `TrackEntry`: `TrackNumber`, `TrackType`, `CodecID`,
//! `CodecPrivate`, `Language`, `DefaultDuration`, the video size, the audio rate and channels,
//! `ContentEncodings` of header stripping), and every `Cluster`'s `Timestamp`, `SimpleBlock`
//! and `BlockGroup` (`Block`, `BlockDuration`, `ReferenceBlock`) with the three kinds of
//! lacing (RFC 9559 §10.4). Skipped: `SeekHead`, `Cues`, `Chapters`, `Tags`, `Attachments`
//! (fonts), `Void`, `CRC-32`, and every element not named here. A `Segment` or `Cluster` of
//! unknown size (a live file) ends where an element of its parent's level begins.
//!
//! Codecs (the Matroska codec mappings, "Codec Specs"):
//!
//! | `CodecID` | `CodecId` | extradata |
//! |---|---|---|
//! | `V_MPEG4/ISO/AVC` | H.264 | `CodecPrivate` (`AVCDecoderConfigurationRecord`) |
//! | `V_MPEGH/ISO/HEVC` | HEVC | `CodecPrivate` (`HEVCDecoderConfigurationRecord`) |
//! | `V_MPEG2`, `V_MPEG1` | MPEG-2 video | none |
//! | `V_AV1`, `V_VP9` | AV1, VP9 | `CodecPrivate` |
//! | `A_AAC`, `A_AAC/MPEG*/*` | AAC | `CodecPrivate` (`AudioSpecificConfig`), made from the rate and channels when absent |
//! | `A_AC3`, `A_EAC3`, `A_MPEG/L2`, `A_MPEG/L3`, `A_OPUS` | AC-3, E-AC-3, MPEG audio, Opus | Opus: `CodecPrivate` (`OpusHead`) |
//! | `S_TEXT/UTF8` | Text (SubRip markup) | none |
//! | `S_TEXT/ASS`, `S_TEXT/SSA`, `S_ASS`, `S_SSA` | Text (ASS events) | `CodecPrivate` (the script's header) |
//! | `S_TEXT/WEBVTT` | Text (WebVTT cue text) | `CodecPrivate` (the file's header), `WEBVTT` when absent |
//!
//! Every other track is left out of `Streams` and listed in [`Mkv::skipped`]: bitmap
//! subtitles (`S_HDMV/PGS`, `S_VOBSUB`, `S_DVBSUB`, `S_HDMV/TEXTST`) marked as such.
//!
//! Times: a block's time is its cluster's `Timestamp` plus its own signed offset, in units of
//! `TimestampScale` nanoseconds, which is the streams' time base. Matroska stores no decoding
//! time: packets carry a presentation time only. The frames of a laced block after the first
//! are `DefaultDuration` apart, or carry no time when the track has none.
//!
//! The file may be hostile: every size is checked against what is left of its parent, an
//! element read into memory is at most [`MAX_ELEMENT`] bytes, and nothing panics.

use std::collections::VecDeque;
use std::io::Read;

use tb_media::{
    AudioHint, CodecId, InputEvent, Packet, Rational, StreamIndex, StreamInfo, VideoHint,
};

use crate::{ContainerError, Skipped, frame_rate_of_period, language_code};

/// The largest element read into memory (a block, the track list): 64 MiB.
pub const MAX_ELEMENT: u64 = 64 << 20;

const EBML: u32 = 0x1A45_DFA3;
const DOC_TYPE: u32 = 0x4282;
const SEGMENT: u32 = 0x1853_8067;
const INFO: u32 = 0x1549_A966;
const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
const TRACKS: u32 = 0x1654_AE6B;
const TRACK_ENTRY: u32 = 0xAE;
const TRACK_NUMBER: u32 = 0xD7;
const TRACK_TYPE: u32 = 0x83;
const CODEC_ID: u32 = 0x86;
const CODEC_PRIVATE: u32 = 0x63A2;
const LANGUAGE: u32 = 0x22_B59C;
const DEFAULT_DURATION: u32 = 0x23_E383;
const VIDEO: u32 = 0xE0;
const PIXEL_WIDTH: u32 = 0xB0;
const PIXEL_HEIGHT: u32 = 0xBA;
const AUDIO: u32 = 0xE1;
const SAMPLING_FREQUENCY: u32 = 0xB5;
const CHANNELS: u32 = 0x9F;
const CONTENT_ENCODINGS: u32 = 0x6D80;
const CONTENT_ENCODING: u32 = 0x6240;
const CONTENT_COMPRESSION: u32 = 0x5034;
const CONTENT_COMP_ALGO: u32 = 0x4254;
const CONTENT_COMP_SETTINGS: u32 = 0x4255;
const CONTENT_ENCRYPTION: u32 = 0x5035;
const CLUSTER: u32 = 0x1F43_B675;
const CLUSTER_TIMESTAMP: u32 = 0xE7;
const SIMPLE_BLOCK: u32 = 0xA3;
const BLOCK_GROUP: u32 = 0xA0;
const BLOCK: u32 = 0xA1;
const BLOCK_DURATION: u32 = 0x9B;
const REFERENCE_BLOCK: u32 = 0xFB;
/// Top-level elements of a `Segment` (RFC 9559 §5.1): where a `Cluster` of unknown size ends.
const SEGMENT_CHILDREN: [u32; 8] = [
    0x114D_9B74, // SeekHead
    INFO,
    TRACKS,
    CLUSTER,
    0x1C53_BB6B, // Cues
    0x1941_A469, // Attachments
    0x1043_A770, // Chapters
    0x1254_C367, // Tags
];

/// A track that is carried.
#[derive(Debug, Clone)]
struct Track {
    number: u64,
    info: StreamInfo,
    /// Header stripping: bytes put back before every frame.
    prefix: Vec<u8>,
    /// `DefaultDuration`, in time base units.
    default_duration: Option<i64>,
}

/// Where the reader is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    /// Before the EBML header.
    Start,
    /// In the segment, between its children; `end` the segment's end (`None`: unknown).
    Segment { end: Option<u64> },
    /// In a cluster; `end` its end (`None`: unknown size).
    Cluster {
        seg_end: Option<u64>,
        end: Option<u64>,
    },
    /// The segment is over.
    Done,
}

/// A Matroska reader (see the module documentation).
pub struct Mkv<R> {
    r: R,
    pos: u64,
    level: Level,
    /// Nanoseconds per time stamp unit.
    scale: u64,
    tracks: Vec<Track>,
    skipped: Vec<Skipped>,
    announced: bool,
    cluster_time: i64,
    out: VecDeque<InputEvent>,
    /// An element header read ahead (the end of a cluster of unknown size).
    peeked: Option<(u32, Option<u64>)>,
}

impl<R: Read> Mkv<R> {
    /// A reader of `r`, positioned at the start of the file.
    pub fn new(r: R) -> Self {
        Self {
            r,
            pos: 0,
            level: Level::Start,
            scale: 1_000_000,
            tracks: Vec::new(),
            skipped: Vec::new(),
            announced: false,
            cluster_time: 0,
            out: VecDeque::new(),
            peeked: None,
        }
    }

    /// The tracks left out, and why.
    pub fn skipped(&self) -> &[Skipped] {
        &self.skipped
    }

    /// The next event: `Streams` first (before the first packet), then packets in file order.
    /// `None` at the end of the file.
    pub fn next_event(&mut self) -> Result<Option<InputEvent>, ContainerError> {
        loop {
            if let Some(e) = self.out.pop_front() {
                return Ok(Some(e));
            }
            if !self.step()? {
                return Ok(None);
            }
        }
    }

    fn read_byte(&mut self) -> Result<Option<u8>, ContainerError> {
        let mut b = [0u8; 1];
        loop {
            match self.r.read(&mut b) {
                Ok(0) => return Ok(None),
                Ok(_) => {
                    self.pos += 1;
                    return Ok(Some(b[0]));
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(ContainerError::Io(e.to_string())),
            }
        }
    }

    fn read_vec(&mut self, n: u64) -> Result<Vec<u8>, ContainerError> {
        if n > MAX_ELEMENT {
            return Err(ContainerError::Malformed(format!(
                "an element of {n} bytes at byte {}",
                self.pos
            )));
        }
        let mut v = vec![0u8; n as usize];
        self.r.read_exact(&mut v).map_err(|e| match e.kind() {
            std::io::ErrorKind::UnexpectedEof => ContainerError::Truncated,
            _ => ContainerError::Io(e.to_string()),
        })?;
        self.pos += n;
        Ok(v)
    }

    fn skip(&mut self, n: u64) -> Result<(), ContainerError> {
        let got = std::io::copy(&mut (&mut self.r).take(n), &mut std::io::sink())
            .map_err(|e| ContainerError::Io(e.to_string()))?;
        self.pos += got;
        if got < n {
            return Err(ContainerError::Truncated);
        }
        Ok(())
    }

    /// An element header: its ID (with the marker bits, as the specifications write IDs) and
    /// its size (`None`: unknown). `Ok(None)` at a clean end of the file.
    fn header(&mut self) -> Result<Option<(u32, Option<u64>)>, ContainerError> {
        if let Some(h) = self.peeked.take() {
            return Ok(Some(h));
        }
        let Some(first) = self.read_byte()? else {
            return Ok(None);
        };
        let n = first.leading_zeros() as usize + 1;
        if n > 4 {
            return Err(ContainerError::Malformed(format!(
                "an element ID of {n} bytes at byte {}",
                self.pos - 1
            )));
        }
        let mut id = u32::from(first);
        for _ in 1..n {
            let b = self.read_byte()?.ok_or(ContainerError::Truncated)?;
            id = (id << 8) | u32::from(b);
        }
        let first = self.read_byte()?.ok_or(ContainerError::Truncated)?;
        let len = first.leading_zeros() as usize + 1;
        if len > 8 {
            return Err(ContainerError::Malformed(format!(
                "an element size with no length marker at byte {}",
                self.pos - 1
            )));
        }
        let mut v = u64::from(first) & (0xFF >> len);
        let mut all_ones = v == (0xFF >> len);
        for _ in 1..len {
            let b = self.read_byte()?.ok_or(ContainerError::Truncated)?;
            all_ones &= b == 0xFF;
            v = (v << 8) | u64::from(b);
        }
        Ok(Some((id, (!all_ones).then_some(v))))
    }

    /// One step: reads one element. `false` at the end.
    fn step(&mut self) -> Result<bool, ContainerError> {
        match self.level {
            Level::Done => Ok(false),
            Level::Start => {
                let (id, size) = self.header()?.ok_or(ContainerError::Truncated)?;
                if id != EBML {
                    return Err(ContainerError::Malformed("no EBML header".into()));
                }
                let size = size.ok_or_else(|| {
                    ContainerError::Malformed("an EBML header of unknown size".into())
                })?;
                let h = self.read_vec(size)?;
                let doc = elements(&h)
                    .find(|(i, _)| *i == DOC_TYPE)
                    .map(|(_, d)| String::from_utf8_lossy(d).trim_end_matches('\0').to_owned());
                match doc.as_deref() {
                    Some("matroska" | "webm") => {}
                    other => {
                        return Err(ContainerError::Malformed(format!(
                            "EBML DocType {other:?}, not matroska or webm"
                        )));
                    }
                }
                // the segment (Void and other top-level elements before it are skipped)
                loop {
                    let (id, size) = self.header()?.ok_or(ContainerError::Truncated)?;
                    if id == SEGMENT {
                        self.level = Level::Segment {
                            end: size.map(|s| self.pos + s),
                        };
                        return Ok(true);
                    }
                    let size = size.ok_or_else(|| {
                        ContainerError::Malformed("a top-level element of unknown size".into())
                    })?;
                    self.skip(size)?;
                }
            }
            Level::Segment { end } => {
                if end.is_some_and(|e| self.pos >= e) {
                    self.level = Level::Done;
                    return Ok(false);
                }
                let Some((id, size)) = self.header()? else {
                    self.level = Level::Done;
                    return Ok(false);
                };
                match id {
                    CLUSTER => {
                        self.announce();
                        self.cluster_time = 0;
                        self.level = Level::Cluster {
                            seg_end: end,
                            end: size.map(|s| self.pos + s),
                        };
                    }
                    INFO | TRACKS => {
                        let size = size.ok_or_else(|| {
                            ContainerError::Malformed("Info or Tracks of unknown size".into())
                        })?;
                        let b = self.read_vec(size)?;
                        if id == INFO {
                            if let Some((_, d)) = elements(&b).find(|(i, _)| *i == TIMESTAMP_SCALE)
                            {
                                let s = uint(d);
                                if s == 0 || s > u64::from(u32::MAX) {
                                    return Err(ContainerError::Malformed(format!(
                                        "TimestampScale {s}"
                                    )));
                                }
                                self.scale = s;
                            }
                        } else if !self.announced {
                            self.read_tracks(&b)?;
                        }
                    }
                    _ => {
                        let size = size.ok_or_else(|| {
                            ContainerError::Malformed(format!(
                                "element 0x{id:X} of unknown size in the segment"
                            ))
                        })?;
                        self.skip(size)?;
                    }
                }
                Ok(true)
            }
            Level::Cluster { seg_end, end } => {
                if end.is_some_and(|e| self.pos >= e) {
                    self.level = Level::Segment { end: seg_end };
                    return Ok(true);
                }
                let Some((id, size)) = self.header()? else {
                    self.level = Level::Done;
                    return Ok(false);
                };
                if end.is_none() && (SEGMENT_CHILDREN.contains(&id) || id == EBML) {
                    // the end of a cluster of unknown size
                    self.peeked = Some((id, size));
                    self.level = Level::Segment { end: seg_end };
                    return Ok(true);
                }
                let size = size.ok_or_else(|| {
                    ContainerError::Malformed(format!(
                        "element 0x{id:X} of unknown size in a cluster"
                    ))
                })?;
                if let Some(e) = end
                    && self.pos + size > e
                {
                    return Err(ContainerError::Malformed(format!(
                        "element 0x{id:X} runs past its cluster"
                    )));
                }
                match id {
                    CLUSTER_TIMESTAMP => {
                        let b = self.read_vec(size)?;
                        self.cluster_time = i64::try_from(uint(&b)).unwrap_or(i64::MAX);
                    }
                    SIMPLE_BLOCK => {
                        let b = self.read_vec(size)?;
                        self.block(&b, true, None, false);
                    }
                    BLOCK_GROUP => {
                        let g = self.read_vec(size)?;
                        let mut block = None;
                        let mut duration = None;
                        let mut referenced = false;
                        for (i, d) in elements(&g) {
                            match i {
                                BLOCK => block = Some(d),
                                BLOCK_DURATION => {
                                    duration = Some(i64::try_from(uint(d)).unwrap_or(i64::MAX));
                                }
                                REFERENCE_BLOCK => referenced = true,
                                _ => {}
                            }
                        }
                        if let Some(b) = block {
                            self.block(b, false, duration, !referenced);
                        }
                    }
                    _ => self.skip(size)?,
                }
                Ok(true)
            }
        }
    }

    /// `Streams` once, at the first cluster.
    fn announce(&mut self) {
        if !self.announced {
            self.announced = true;
            self.out.push_back(InputEvent::Streams(
                self.tracks.iter().map(|t| t.info.clone()).collect(),
            ));
        }
    }

    fn time_base(&self) -> Rational {
        let (mut n, mut d) = (self.scale, 1_000_000_000u64);
        let g = gcd(n, d);
        n /= g;
        d /= g;
        Rational::new(n as u32, d as u32).unwrap_or(Rational::MILLIS)
    }

    fn read_tracks(&mut self, b: &[u8]) -> Result<(), ContainerError> {
        let tb = self.time_base();
        for (id, e) in elements(b) {
            if id != TRACK_ENTRY {
                continue;
            }
            let mut number = None;
            let mut kind = 0u64;
            let mut codec = String::new();
            let mut private = Vec::new();
            let mut language = Some(*b"eng"); // the element's default (RFC 9559 §5.1.4.1.19)
            let mut default_duration = None;
            let (mut width, mut height) = (None, None);
            let (mut rate, mut channels) = (None, None);
            let mut prefix = Vec::new();
            let mut encoded: Option<String> = None;
            for (i, d) in elements(e) {
                match i {
                    TRACK_NUMBER => number = Some(uint(d)),
                    TRACK_TYPE => kind = uint(d),
                    CODEC_ID => codec = String::from_utf8_lossy(d).trim_end_matches('\0').into(),
                    CODEC_PRIVATE => private = d.to_vec(),
                    LANGUAGE => language = language_code(&String::from_utf8_lossy(d)),
                    DEFAULT_DURATION => default_duration = Some(uint(d)),
                    VIDEO => {
                        for (j, v) in elements(d) {
                            match j {
                                PIXEL_WIDTH => width = u32::try_from(uint(v)).ok(),
                                PIXEL_HEIGHT => height = u32::try_from(uint(v)).ok(),
                                _ => {}
                            }
                        }
                    }
                    AUDIO => {
                        for (j, v) in elements(d) {
                            match j {
                                SAMPLING_FREQUENCY => rate = float(v).map(|f| f.round() as u32),
                                CHANNELS => channels = u8::try_from(uint(v)).ok(),
                                _ => {}
                            }
                        }
                    }
                    CONTENT_ENCODINGS => {
                        for (_, enc) in elements(d).filter(|(j, _)| *j == CONTENT_ENCODING) {
                            for (j, v) in elements(enc) {
                                match j {
                                    CONTENT_COMPRESSION => {
                                        let mut algo = 0; // zlib, the default
                                        let mut settings = Vec::new();
                                        for (k, w) in elements(v) {
                                            match k {
                                                CONTENT_COMP_ALGO => algo = uint(w),
                                                CONTENT_COMP_SETTINGS => settings = w.to_vec(),
                                                _ => {}
                                            }
                                        }
                                        if algo == 3 {
                                            prefix = settings;
                                        } else {
                                            encoded =
                                                Some(format!("compressed (algorithm {algo})"));
                                        }
                                    }
                                    CONTENT_ENCRYPTION => encoded = Some("encrypted".into()),
                                    _ => {}
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            let Some(number) = number else { continue };
            let codec_kind = codec_of(&codec, kind, &private, rate, channels);
            let skip = |what: String, bitmap: bool| Skipped {
                track: number,
                what,
                language,
                bitmap,
            };
            let (c, extradata) = match (codec_kind, encoded) {
                (_, Some(why)) => {
                    self.skipped.push(skip(format!("{codec}, {why}"), false));
                    continue;
                }
                (Mapped::Codec(c, x), None) => (c, x),
                (Mapped::Bitmap, None) => {
                    self.skipped.push(skip(codec, true));
                    continue;
                }
                (Mapped::No, None) => {
                    self.skipped.push(skip(codec, false));
                    continue;
                }
            };
            if self.tracks.len() >= usize::from(u16::MAX) {
                break;
            }
            let dd = default_duration.and_then(|ns| i64::try_from(ns / self.scale).ok());
            self.tracks.push(Track {
                number,
                info: StreamInfo {
                    index: StreamIndex(self.tracks.len() as u16),
                    codec: c,
                    time_base: tb,
                    extradata,
                    video: VideoHint {
                        width,
                        height,
                        frame_rate: default_duration
                            .filter(|_| c.kind() == tb_media::MediaKind::Video)
                            .and_then(frame_rate_of_period),
                    },
                    audio: AudioHint {
                        sample_rate: rate,
                        channels,
                    },
                    language,
                },
                prefix,
                default_duration: dd.filter(|d| *d > 0),
            });
        }
        Ok(())
    }

    /// One `SimpleBlock` or `Block` (RFC 9559 §10.1, §10.2).
    fn block(&mut self, b: &[u8], simple: bool, duration: Option<i64>, group_key: bool) {
        if !self.announced {
            return;
        }
        let Some((number, n)) = vint(b) else { return };
        let Some(t) = self.tracks.iter().find(|t| t.number == number) else {
            return;
        };
        let Some(&[t0, t1, flags]) = b.get(n..n + 3).and_then(|s| s.first_chunk::<3>()) else {
            return;
        };
        let rel = i64::from(i16::from_be_bytes([t0, t1]));
        let pts = self.cluster_time.saturating_add(rel);
        let key = if simple { flags & 0x80 != 0 } else { group_key };
        let Some(frames) = lace(&b[n + 3..], flags) else {
            return;
        };
        let (stream, dd, prefix) = (t.info.index, t.default_duration, t.prefix.clone());
        let count = frames.len();
        for (k, f) in frames.into_iter().enumerate() {
            let mut data = prefix.clone();
            data.extend_from_slice(f);
            let pts = if k == 0 {
                Some(pts)
            } else {
                dd.map(|d| pts.saturating_add(d.saturating_mul(k as i64)))
            };
            self.out.push_back(InputEvent::Packet(Packet {
                stream,
                pts,
                dts: None,
                duration: if count == 1 { duration.or(dd) } else { dd },
                keyframe: key,
                data,
            }));
        }
    }
}

enum Mapped {
    Codec(CodecId, Vec<u8>),
    Bitmap,
    No,
}

fn codec_of(id: &str, kind: u64, private: &[u8], rate: Option<u32>, ch: Option<u8>) -> Mapped {
    let p = || private.to_vec();
    match id {
        "V_MPEG4/ISO/AVC" => Mapped::Codec(CodecId::H264, p()),
        "V_MPEGH/ISO/HEVC" => Mapped::Codec(CodecId::Hevc, p()),
        "V_MPEG2" | "V_MPEG1" => Mapped::Codec(CodecId::Mpeg2Video, Vec::new()),
        "V_AV1" => Mapped::Codec(CodecId::Av1, p()),
        "V_VP9" => Mapped::Codec(CodecId::Vp9, p()),
        "A_AC3" => Mapped::Codec(CodecId::Ac3, Vec::new()),
        "A_EAC3" => Mapped::Codec(CodecId::Eac3, Vec::new()),
        "A_MPEG/L2" | "A_MPEG/L3" => Mapped::Codec(CodecId::MpegAudio, Vec::new()),
        "A_OPUS" => Mapped::Codec(CodecId::Opus, p()),
        a if a == "A_AAC" || a.starts_with("A_AAC/") => {
            if !private.is_empty() {
                Mapped::Codec(CodecId::Aac, p())
            } else {
                match asc(a, rate, ch) {
                    Some(x) => Mapped::Codec(CodecId::Aac, x),
                    None => Mapped::No,
                }
            }
        }
        "S_TEXT/UTF8" => Mapped::Codec(CodecId::Text, Vec::new()),
        "S_TEXT/ASS" | "S_TEXT/SSA" | "S_ASS" | "S_SSA" => Mapped::Codec(CodecId::Text, p()),
        "S_TEXT/WEBVTT" => Mapped::Codec(
            CodecId::Text,
            if private.starts_with(b"WEBVTT") {
                p()
            } else {
                b"WEBVTT\n".to_vec()
            },
        ),
        "S_HDMV/PGS" | "S_VOBSUB" | "S_DVBSUB" | "S_HDMV/TEXTST" | "S_IMAGE/BMP" => Mapped::Bitmap,
        _ if kind == 17 && id.starts_with("S_IMAGE") => Mapped::Bitmap,
        _ => Mapped::No,
    }
}

/// An `AudioSpecificConfig` for the old `A_AAC/MPEG2/LC`-style IDs, which carry none.
fn asc(id: &str, rate: Option<u32>, ch: Option<u8>) -> Option<Vec<u8>> {
    const RATES: [u32; 12] = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000,
    ];
    let aot: u16 = if id.ends_with("/MAIN") {
        1
    } else if id.ends_with("/SSR") {
        3
    } else {
        2
    };
    let fi = RATES.iter().position(|r| Some(*r) == rate)? as u16;
    let ch = u16::from(ch?.min(7));
    let v = (aot << 11) | (fi << 7) | (ch << 3);
    Some(v.to_be_bytes().to_vec())
}

/// The frames of a block's data after its header, by its lacing (`flags` bits 1-2).
fn lace(d: &[u8], flags: u8) -> Option<Vec<&[u8]>> {
    let mode = (flags >> 1) & 3;
    if mode == 0 {
        return Some(vec![d]);
    }
    let (&count, mut rest) = d.split_first()?;
    let n = usize::from(count) + 1;
    let mut sizes: Vec<usize> = Vec::with_capacity(n);
    match mode {
        // Xiph
        1 => {
            for _ in 0..n - 1 {
                let mut s = 0usize;
                loop {
                    let (&b, r) = rest.split_first()?;
                    rest = r;
                    s += usize::from(b);
                    if b != 255 {
                        break;
                    }
                }
                sizes.push(s);
            }
        }
        // fixed
        2 => {
            if rest.len() % n != 0 {
                return None;
            }
            sizes.extend(std::iter::repeat_n(rest.len() / n, n - 1));
        }
        // EBML
        _ => {
            let (first, k) = vint(rest)?;
            rest = &rest[k..];
            let mut s = i64::try_from(first).ok()?;
            sizes.push(usize::try_from(s).ok()?);
            for _ in 1..n - 1 {
                let (raw, k) = vint(rest)?;
                rest = &rest[k..];
                let bias = (1i64 << (7 * k - 1)) - 1;
                s = s.checked_add(i64::try_from(raw).ok()? - bias)?;
                sizes.push(usize::try_from(s).ok()?);
            }
        }
    }
    let used: usize = sizes.iter().try_fold(0usize, |a, s| a.checked_add(*s))?;
    let last = rest.len().checked_sub(used)?;
    sizes.push(last);
    let mut out = Vec::with_capacity(n);
    for s in sizes {
        let (f, r) = rest.split_at_checked(s)?;
        out.push(f);
        rest = r;
    }
    Some(out)
}

/// A variable-length integer (marker removed) and its length.
fn vint(b: &[u8]) -> Option<(u64, usize)> {
    let first = *b.first()?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 {
        return None;
    }
    let mut v = u64::from(first) & (0xFF >> len);
    for &x in b.get(1..len)? {
        v = (v << 8) | u64::from(x);
    }
    Some((v, len))
}

/// The child elements of an element's data held in memory: (ID, data). Stops at the first
/// that cannot be read.
fn elements(b: &[u8]) -> impl Iterator<Item = (u32, &[u8])> {
    let mut rest = b;
    std::iter::from_fn(move || {
        let first = *rest.first()?;
        let n = first.leading_zeros() as usize + 1;
        if n > 4 {
            rest = &[];
            return None;
        }
        let id = rest
            .get(..n)?
            .iter()
            .fold(0u32, |a, &x| (a << 8) | u32::from(x));
        let Some((size, k)) = vint(rest.get(n..)?) else {
            rest = &[];
            return None;
        };
        let start = n + k;
        let Some(data) = usize::try_from(size)
            .ok()
            .and_then(|s| rest.get(start..start.checked_add(s)?))
        else {
            rest = &[];
            return None;
        };
        rest = &rest[start + data.len()..];
        Some((id, data))
    })
}

fn uint(d: &[u8]) -> u64 {
    d.iter().take(8).fold(0u64, |a, &x| (a << 8) | u64::from(x))
}

fn float(d: &[u8]) -> Option<f64> {
    match d.len() {
        4 => Some(f64::from(f32::from_be_bytes([d[0], d[1], d[2], d[3]]))),
        8 => Some(f64::from_be_bytes([
            d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7],
        ])),
        _ => None,
    }
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a.max(1)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An element: ID bytes, an 8-byte size, the data.
    pub(crate) fn el(id: u32, data: &[u8]) -> Vec<u8> {
        let mut v: Vec<u8> = id
            .to_be_bytes()
            .iter()
            .copied()
            .skip_while(|&b| b == 0)
            .collect();
        v.push(0x01);
        v.extend_from_slice(&(data.len() as u64).to_be_bytes()[1..]);
        v.extend_from_slice(data);
        v
    }

    pub(crate) fn uel(id: u32, x: u64) -> Vec<u8> {
        el(id, &x.to_be_bytes())
    }

    /// A file: two tracks (H.264 1, SubRip 2, ASS 3 in Spanish, PGS 4), one cluster.
    pub(crate) fn file(unknown_cluster: bool) -> Vec<u8> {
        let mut f = el(EBML, &el(DOC_TYPE, b"matroska"));
        let info = el(INFO, &uel(TIMESTAMP_SCALE, 1_000_000));
        let tracks = el(
            TRACKS,
            &[
                el(
                    TRACK_ENTRY,
                    &[
                        uel(TRACK_NUMBER, 1),
                        uel(TRACK_TYPE, 1),
                        el(CODEC_ID, b"V_MPEG4/ISO/AVC"),
                        el(CODEC_PRIVATE, &[1, 2, 3]),
                        el(LANGUAGE, b"und"),
                        uel(DEFAULT_DURATION, 33_366_667),
                        el(
                            VIDEO,
                            &[uel(PIXEL_WIDTH, 1280), uel(PIXEL_HEIGHT, 720)].concat(),
                        ),
                    ]
                    .concat(),
                ),
                el(
                    TRACK_ENTRY,
                    &[
                        uel(TRACK_NUMBER, 2),
                        uel(TRACK_TYPE, 17),
                        el(CODEC_ID, b"S_TEXT/UTF8"),
                    ]
                    .concat(),
                ),
                el(
                    TRACK_ENTRY,
                    &[
                        uel(TRACK_NUMBER, 3),
                        uel(TRACK_TYPE, 17),
                        el(CODEC_ID, b"S_TEXT/ASS"),
                        el(CODEC_PRIVATE, b"[Script Info]\nPlayResX: 640\n"),
                        el(LANGUAGE, b"spa"),
                    ]
                    .concat(),
                ),
                el(
                    TRACK_ENTRY,
                    &[
                        uel(TRACK_NUMBER, 4),
                        uel(TRACK_TYPE, 17),
                        el(CODEC_ID, b"S_HDMV/PGS"),
                    ]
                    .concat(),
                ),
            ]
            .concat(),
        );
        let block = |track: u8, rel: i16, flags: u8, data: &[u8]| {
            let mut b = vec![0x80 | track];
            b.extend_from_slice(&rel.to_be_bytes());
            b.push(flags);
            b.extend_from_slice(data);
            b
        };
        let cluster_body = [
            uel(CLUSTER_TIMESTAMP, 1000),
            el(SIMPLE_BLOCK, &block(1, 0, 0x80, b"key")),
            el(SIMPLE_BLOCK, &block(1, 33, 0x00, b"p")),
            el(
                BLOCK_GROUP,
                &[
                    el(BLOCK, &block(2, 500, 0, b"<i>Hello</i>")),
                    uel(BLOCK_DURATION, 1500),
                ]
                .concat(),
            ),
            el(
                BLOCK_GROUP,
                &[
                    el(
                        BLOCK,
                        &block(3, 600, 0, b"0,0,Default,,0,0,0,,Hola\\Nmundo"),
                    ),
                    uel(BLOCK_DURATION, 1000),
                ]
                .concat(),
            ),
            el(SIMPLE_BLOCK, &block(4, 0, 0x80, b"bitmap")),
        ]
        .concat();
        let cluster = if unknown_cluster {
            let mut c = CLUSTER.to_be_bytes().to_vec();
            c.push(0xFF);
            c.extend_from_slice(&cluster_body);
            c
        } else {
            el(CLUSTER, &cluster_body)
        };
        let seg = [info, tracks, cluster, el(0x1C53_BB6B, b"cues")].concat();
        f.extend_from_slice(&el(SEGMENT, &seg));
        f
    }

    fn all(b: &[u8]) -> (Vec<InputEvent>, Vec<Skipped>) {
        let mut m = Mkv::new(b);
        let mut v = Vec::new();
        while let Some(e) = m.next_event().unwrap() {
            v.push(e);
        }
        (v, m.skipped().to_vec())
    }

    #[test]
    fn tracks_blocks_and_skipped() {
        for unknown in [false, true] {
            let (ev, skipped) = all(&file(unknown));
            let InputEvent::Streams(s) = &ev[0] else {
                panic!("{ev:?}")
            };
            assert_eq!(s.len(), 3);
            assert_eq!(s[0].codec, CodecId::H264);
            assert_eq!(s[0].language, None);
            assert_eq!(s[0].video.width, Some(1280));
            assert_eq!(
                s[0].video.frame_rate,
                Some(Rational::new(30000, 1001).unwrap())
            );
            assert_eq!(s[0].time_base, Rational::MILLIS);
            assert_eq!((s[1].codec, s[1].language), (CodecId::Text, Some(*b"eng")));
            assert_eq!((s[2].codec, s[2].language), (CodecId::Text, Some(*b"spa")));
            assert!(s[2].extradata.starts_with(b"[Script Info]"));
            assert_eq!(skipped.len(), 1);
            assert!(skipped[0].bitmap && skipped[0].what == "S_HDMV/PGS");
            let p: Vec<&Packet> = ev
                .iter()
                .filter_map(|e| match e {
                    InputEvent::Packet(p) => Some(p),
                    _ => None,
                })
                .collect();
            assert_eq!(p.len(), 4);
            assert_eq!((p[0].pts, p[0].keyframe), (Some(1000), true));
            assert_eq!((p[1].pts, p[1].keyframe), (Some(1033), false));
            assert_eq!((p[2].pts, p[2].duration), (Some(1500), Some(1500)));
            assert_eq!(p[2].data, b"<i>Hello</i>");
            assert_eq!(p[3].stream, StreamIndex(2));
        }
    }

    #[test]
    fn lacing() {
        // Xiph: 3 frames of 2, 300, rest
        let mut d = vec![2u8, 2, 255, 45];
        d.extend(std::iter::repeat_n(7u8, 2 + 300 + 4));
        let f = lace(&d, 0x02).unwrap();
        assert_eq!(
            f.iter().map(|x| x.len()).collect::<Vec<_>>(),
            vec![2, 300, 4]
        );
        // fixed: 4 frames of 3
        let d = [3u8, 1, 1, 1, 2, 2, 2, 3, 3, 3, 4, 4, 4];
        assert_eq!(lace(&d, 0x04).unwrap().len(), 4);
        assert!(lace(&d[..12], 0x04).is_none());
        // EBML: 3 frames: 5, then 5 + (-2) = 3, rest 1
        let d = [2u8, 0x85, 0xBD, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            lace(&d, 0x06)
                .unwrap()
                .iter()
                .map(|x| x.len())
                .collect::<Vec<_>>(),
            vec![5, 3, 1]
        );
        // a size past the end
        assert!(lace(&[1u8, 200, 1], 0x02).is_none());
    }

    #[test]
    fn hostile_input_is_an_error_not_a_panic() {
        let f = file(false);
        for cut in 0..f.len() {
            let mut m = Mkv::new(&f[..cut]);
            for _ in 0..100 {
                match m.next_event() {
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
        }
        let mut x = 0x1234_5678u32;
        for _ in 0..2000 {
            let mut g = f.clone();
            for _ in 0..4 {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                let k = (x as usize) % g.len();
                g[k] = (x >> 8) as u8;
            }
            let mut m = Mkv::new(g.as_slice());
            for _ in 0..100 {
                match m.next_event() {
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
        }
        assert!(matches!(
            Mkv::new(&b"\x1A\x45\xDF\xA3\x84\x42\x82\x81x"[..]).next_event(),
            Err(ContainerError::Malformed(_))
        ));
    }
}
