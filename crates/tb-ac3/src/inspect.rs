//! Frame inspection for passthrough: framing, facts and CRCs of AC-3 and E-AC-3 syncframes
//! that arrive from the network.
//!
//! The input is untrusted. Nothing here panics, loops without bound or allocates: every read is
//! checked against the buffer, every loop is bounded by a field of a few bits, and the results
//! are plain values. Each refusal is an [`InspectError`] that says what was wrong, so that a
//! caller can log why a frame was not passed through.
//!
//! - [`frame_length`] reads the first [`HEAD_BYTES`] bytes of a buffer and says whether a
//!   syncframe starts there and how long it is. [`frames`] uses it to cut a PES payload into
//!   syncframes.
//! - [`read_info`] reads the facts of one frame ([`FrameInfo`]) from its header.
//! - [`check_crc`] checks a frame's length and CRCs: crc1 and crc2 for AC-3 (A/52 §7.10.1),
//!   the one CRC for E-AC-3 (A/52 §E3.2).
//! - [`inspect`] does all three.
//!
//! An E-AC-3 stream can hold several substreams, time-multiplexed frame by frame (A/52
//! §E2.3.1.2, p.160): independent substream 0, then the dependent substreams of it, then
//! independent substream 1 and its dependents, and so on. The frames of every substream that
//! together give 1536 samples per channel are an access unit (A/52 §G3.3, p.259). A 7.1 program
//! is the 5.1 of independent substream 0 with a dependent substream that replaces and extends
//! its channels (A/52 §E3.8.2, p.228).
//!
//! - [`access_units`] cuts a PES payload into access units: each starts at a frame of
//!   independent substream 0 and runs to the next one.
//! - [`inspect_access_unit`] checks the CRCs of every frame of one access unit, reads the facts
//!   of each, and checks the order of the substreams ([`AccessUnitInfo`]).
//! - [`Locations`] are the channel locations of a frame or a program, as the bits of chanmap
//!   (A/52 Table E2.5, p.162).
//!
//! Whether the facts meet the broadcast rules is [`crate::broadcast`]'s question.

use crate::bits::{BitReader, OutOfData};
use crate::config::Codec;
use crate::crc;
use crate::eac3::parse::{self as eac3_parse, StreamType};
use crate::parse::ParseError;
use crate::tables::{BIT_RATES_KBPS, SYNCWORD, words_five_eighths};

/// Bytes from the start of a syncframe up to and including bsid, which is in the same place in
/// both syntaxes (A/52 §E2.1, p.138): enough for [`frame_length`].
pub const HEAD_BYTES: usize = 6;

/// Why a buffer is not a frame this module accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InspectError {
    /// The buffer ends before what was being read.
    #[error("need {need} bytes, have {have}")]
    Truncated {
        /// Bytes needed.
        need: usize,
        /// Bytes given.
        have: usize,
    },
    /// The first 16 bits are not the syncword 0x0B77 (A/52 §5.4.1.1).
    #[error("no syncword (0x0B77) at the start")]
    NoSync,
    /// bsid is neither AC-3 (0..=8) nor E-AC-3 (11..=16); decoders mute 9, 10 and above 16
    /// (A/52 §E2.3.1.6, p.162).
    #[error("bsid {0} is neither AC-3 (0–8) nor E-AC-3 (11–16) (A/52 §E2.3.1.6)")]
    UnknownBsid(u8),
    /// AC-3 fscod 3 is reserved (A/52 Table 5.6, p.37).
    #[error("AC-3 fscod 3 is reserved (A/52 Table 5.6)")]
    ReservedSampleRate,
    /// AC-3 frmsizecod above 37 is reserved (A/52 Table 5.18, p.51).
    #[error("AC-3 frmsizecod {0} is reserved (A/52 Table 5.18)")]
    ReservedFrameSize(u8),
    /// An E-AC-3 frmsiz too small to hold even the first bytes of a header.
    #[error("E-AC-3 frame of {words} words is too short")]
    FrameTooShort {
        /// The size the frame says, in 16-bit words.
        words: usize,
    },
    /// The buffer is not exactly one frame long.
    #[error("buffer is {got} bytes, the frame is {expected}")]
    Length {
        /// Bytes the header says.
        expected: usize,
        /// Bytes given.
        got: usize,
    },
    /// A header field holds a reserved or impossible value.
    #[error("header: {0}")]
    Header(&'static str),
    /// AC-3: the CRC register is not zero at the 5/8 point (A/52 §7.10.1, p.103).
    #[error("AC-3 crc1 check failed (A/52 §7.10.1)")]
    Crc1,
    /// AC-3: the CRC register is not zero at the end of the frame (A/52 §7.10.1, p.103).
    #[error("AC-3 crc2 check failed (A/52 §7.10.1)")]
    Crc2,
    /// E-AC-3: the CRC register is not zero at the end of the frame (A/52 §E3.2, p.184).
    #[error("E-AC-3 CRC check failed (A/52 §E3.2)")]
    Crc,
    /// The substreams of an access unit are not in the order A/52 §E2.3.1.2 (p.160) requires,
    /// or a dependent substream's channel map disagrees with its channels (§E2.3.1.8, p.163).
    #[error("access unit: {0} (A/52 §E2.3.1.2, §E2.3.1.8)")]
    Structure(&'static str),
    /// An access unit with more frames than [`MAX_ACCESS_UNIT_FRAMES`].
    #[error("access unit of more than {MAX_ACCESS_UNIT_FRAMES} syncframes")]
    TooManyFrames,
}

impl From<OutOfData> for InspectError {
    fn from(e: OutOfData) -> Self {
        InspectError::Truncated {
            need: (e.at + e.n).div_ceil(8),
            have: e.len / 8,
        }
    }
}

impl From<ParseError> for InspectError {
    fn from(e: ParseError) -> Self {
        match e {
            ParseError::OutOfData(o) => o.into(),
            ParseError::NoSync => InspectError::NoSync,
            ParseError::Length { expected, got } => InspectError::Length { expected, got },
            ParseError::Crc1 => InspectError::Crc1,
            ParseError::Crc2 => InspectError::Crc2,
            ParseError::SampleRate(_) => InspectError::ReservedSampleRate,
            ParseError::FrameSizeCode(c) => InspectError::ReservedFrameSize(c as u8),
            ParseError::Invalid { what, .. } => InspectError::Header(what),
        }
    }
}

/// Where a frame starts and how long it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameLength {
    /// The syntax, from bsid.
    pub codec: Codec,
    /// Bytes in the syncframe.
    pub bytes: usize,
}

/// Words of an AC-3 syncframe (A/52 Table 5.18, p.51–52): `kbps × 2` at 48 kHz, `kbps × 3`
/// at 32 kHz, and at 44.1 kHz `⌊kbps × 1536 / 44.1 / 16⌋` plus one for odd frmsizecod.
fn ac3_words(fscod: u8, frmsizecod: u8) -> Result<usize, InspectError> {
    let kbps = *BIT_RATES_KBPS
        .get(usize::from(frmsizecod >> 1))
        .ok_or(InspectError::ReservedFrameSize(frmsizecod))? as usize;
    match fscod {
        0 => Ok(kbps * 2),
        1 => Ok(kbps * 1536 * 10 / (441 * 16) + usize::from(frmsizecod & 1)),
        2 => Ok(kbps * 3),
        _ => Err(InspectError::ReservedSampleRate),
    }
}

/// Whether a syncframe starts at the head of `head`, and its length. Reads the first
/// [`HEAD_BYTES`] bytes only: the syncword, bsid (byte 5) for the syntax, then frmsizecod and
/// fscod (AC-3, A/52 Table 5.1) or frmsiz (E-AC-3, Table E1.2).
pub fn frame_length(head: &[u8]) -> Result<FrameLength, InspectError> {
    let Some(h) = head.get(..HEAD_BYTES) else {
        return Err(InspectError::Truncated {
            need: HEAD_BYTES,
            have: head.len(),
        });
    };
    if u16::from_be_bytes([h[0], h[1]]) != SYNCWORD {
        return Err(InspectError::NoSync);
    }
    let bsid = h[5] >> 3;
    match bsid {
        0..=8 => {
            let words = ac3_words(h[4] >> 6, h[4] & 0x3f)?;
            Ok(FrameLength {
                codec: Codec::Ac3,
                bytes: words * 2,
            })
        }
        11..=16 => {
            let words = (usize::from(h[2] & 0x07) << 8 | usize::from(h[3])) + 1;
            if words * 2 < HEAD_BYTES {
                return Err(InspectError::FrameTooShort { words });
            }
            Ok(FrameLength {
                codec: Codec::Eac3,
                bytes: words * 2,
            })
        }
        _ => Err(InspectError::UnknownBsid(bsid)),
    }
}

/// The substream of an E-AC-3 frame (A/52 §E2.3.1.1–§E2.3.1.2, p.160).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Substream {
    /// strmtyp.
    pub stream_type: StreamType,
    /// substreamid.
    pub id: u8,
}

/// The facts of one syncframe, from its header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameInfo {
    /// The syntax.
    pub codec: Codec,
    /// bsid.
    pub bsid: u8,
    /// Samples per second.
    pub sample_rate: u32,
    /// Bytes in the syncframe.
    pub frame_bytes: usize,
    /// Bit rate in bit/s. AC-3: the nominal rate of frmsizecod (Table 5.18). E-AC-3: the
    /// frame's bits over its duration.
    pub bit_rate: u32,
    /// acmod.
    pub acmod: u8,
    /// lfeon.
    pub lfeon: bool,
    /// dialnorm, 1..=31 dB below full scale; 0 is reserved (A/52 §5.4.2.8).
    pub dialnorm: u8,
    /// bsmod. E-AC-3 sends it only with informational metadata (infomdate); `None` there means
    /// not sent.
    pub bsmod: Option<u8>,
    /// dsurmod, in 2/0 (for E-AC-3, with informational metadata only).
    pub dsurmod: Option<u8>,
    /// Audio blocks per syncframe: 6 for AC-3; 1, 2, 3 or 6 for E-AC-3.
    pub blocks: u8,
    /// E-AC-3 only: strmtyp and substreamid.
    pub substream: Option<Substream>,
    /// E-AC-3 dependent substreams only: chanmap, when chanmape is 1 (A/52 §E2.3.1.8, p.162).
    pub chanmap: Option<u16>,
}

impl FrameInfo {
    /// Full-bandwidth channels (A/52 Table 5.8, p.39).
    pub fn nfchans(&self) -> usize {
        [2, 1, 2, 3, 3, 4, 4, 5][usize::from(self.acmod & 7)]
    }

    /// Channels including LFE.
    pub fn channels(&self) -> usize {
        self.nfchans() + usize::from(self.lfeon)
    }

    /// Samples per channel in the frame: 256 per block.
    pub fn samples(&self) -> usize {
        usize::from(self.blocks) * 256
    }

    /// Whether the frame starts an access unit: AC-3, or E-AC-3 independent substream 0 (A/52
    /// §E2.3.1.2, p.160: substream 0 comes first, and an AC-3 frame in an E-AC-3 stream is
    /// independent substream 0). strmtyp 2 (converted from AC-3) is independent too.
    pub fn starts_access_unit(&self) -> bool {
        match self.substream {
            None => true,
            Some(s) => s.stream_type != StreamType::Dependent && s.id == 0,
        }
    }

    /// The channel locations the frame codes: its chanmap if it has one, else those of acmod and
    /// lfeon (A/52 §E2.3.1.7, §E3.8.2, p.162, p.228).
    pub fn locations(&self) -> Locations {
        match self.chanmap {
            Some(m) => Locations(m),
            None => Locations::of_acmod(self.acmod, self.lfeon),
        }
    }
}

/// Channel locations as the bits of the 16-bit chanmap field (A/52 Table E2.5, p.162): bit 0 of
/// the table, Left, is the most significant bit of the field. A pair bit stands for two channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Locations(pub u16);

impl Locations {
    /// Left.
    pub const L: u16 = 1 << 15;
    /// Center.
    pub const C: u16 = 1 << 14;
    /// Right.
    pub const R: u16 = 1 << 13;
    /// Left surround.
    pub const LS: u16 = 1 << 12;
    /// Right surround.
    pub const RS: u16 = 1 << 11;
    /// Left center / right center pair.
    pub const LC_RC: u16 = 1 << 10;
    /// Left rear surround / right rear surround pair (the back surrounds of home 7.1).
    pub const LRS_RRS: u16 = 1 << 9;
    /// Center surround.
    pub const CS: u16 = 1 << 8;
    /// Top surround.
    pub const TS: u16 = 1 << 7;
    /// Left / right surround direct pair.
    pub const LSD_RSD: u16 = 1 << 6;
    /// Left / right wide pair.
    pub const LW_RW: u16 = 1 << 5;
    /// Left / right vertical height pair.
    pub const VHL_VHR: u16 = 1 << 4;
    /// Vertical height center.
    pub const VHC: u16 = 1 << 3;
    /// Left / right top surround pair.
    pub const LTS_RTS: u16 = 1 << 2;
    /// Second LFE.
    pub const LFE2: u16 = 1 << 1;
    /// LFE.
    pub const LFE: u16 = 1;
    /// The bits that stand for two channels.
    pub const PAIRS: u16 =
        Self::LC_RC | Self::LRS_RRS | Self::LSD_RSD | Self::LW_RW | Self::VHL_VHR | Self::LTS_RTS;

    /// The locations of an audio coding mode (A/52 Table 5.8, p.39), with LFE if `lfeon`. The
    /// one surround of 2/1 and 3/1 is the center surround; the two channels of 1+1 are taken
    /// as left and right.
    pub fn of_acmod(acmod: u8, lfeon: bool) -> Self {
        let m = match acmod & 7 {
            0 | 2 => Self::L | Self::R,
            1 => Self::C,
            3 => Self::L | Self::C | Self::R,
            4 => Self::L | Self::R | Self::CS,
            5 => Self::L | Self::C | Self::R | Self::CS,
            6 => Self::L | Self::R | Self::LS | Self::RS,
            _ => Self::L | Self::C | Self::R | Self::LS | Self::RS,
        };
        Self(m | if lfeon { Self::LFE } else { 0 })
    }

    /// The channels at these locations: one per bit, two per pair bit.
    pub fn channels(self) -> usize {
        (self.0.count_ones() + (self.0 & Self::PAIRS).count_ones()) as usize
    }

    /// Whether every location of `other` is here.
    pub fn contains(self, other: u16) -> bool {
        self.0 & other == other
    }

    /// Both sets of locations.
    pub fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// AC-3 syncinfo and bsi up to dialnorm (A/52 Tables 5.1, 5.2, p.30–31), at any sample rate.
fn read_ac3(frame: &[u8], length: FrameLength) -> Result<FrameInfo, InspectError> {
    let mut r = BitReader::new(frame);
    r.skip(32)?; // syncword, crc1
    let fscod = r.get(2)? as u8;
    let frmsizecod = r.get(6)? as u8;
    let bsid = r.get(5)? as u8;
    let bsmod = r.get(3)? as u8;
    let acmod = r.get(3)?;
    if acmod & 1 != 0 && acmod != 1 {
        r.skip(2)?; // cmixlev
    }
    if acmod & 4 != 0 {
        r.skip(2)?; // surmixlev
    }
    let dsurmod = if acmod == 2 {
        Some(r.get(2)? as u8)
    } else {
        None
    };
    let lfeon = r.flag()?;
    let dialnorm = r.get(5)? as u8;
    let kbps = BIT_RATES_KBPS
        .get(usize::from(frmsizecod >> 1))
        .ok_or(InspectError::ReservedFrameSize(frmsizecod))?;
    Ok(FrameInfo {
        codec: Codec::Ac3,
        bsid,
        sample_rate: [48_000, 44_100, 32_000, 0][usize::from(fscod & 3)],
        frame_bytes: length.bytes,
        bit_rate: kbps * 1000,
        acmod: acmod as u8,
        lfeon,
        dialnorm,
        bsmod: Some(bsmod),
        dsurmod,
        blocks: 6,
        substream: None,
        chanmap: None,
    })
}

/// E-AC-3 bsi (A/52 Table E1.2), by [`eac3_parse::parse_header`].
fn read_eac3(frame: &[u8], length: FrameLength) -> Result<FrameInfo, InspectError> {
    let b = eac3_parse::parse_header(frame)?.bsi;
    let info = b.info;
    Ok(FrameInfo {
        codec: Codec::Eac3,
        bsid: b.bsid as u8,
        sample_rate: b.sample_rate(),
        frame_bytes: length.bytes,
        bit_rate: b.bit_rate(),
        acmod: b.acmod as u8,
        lfeon: b.lfeon,
        dialnorm: b.dialnorm as u8,
        bsmod: info.map(|i| i.bsmod as u8),
        dsurmod: info.and_then(|i| i.dsurmod).map(|d| d as u8),
        blocks: b.blocks() as u8,
        substream: Some(Substream {
            stream_type: b.strmtyp,
            id: b.substreamid as u8,
        }),
        chanmap: b.chanmap.map(|m| m as u16),
    })
}

/// The facts of the frame at the head of `frame`, from its header. The buffer must hold the
/// header; it may be shorter or longer than the frame. Does not check the CRCs.
pub fn read_info(frame: &[u8]) -> Result<FrameInfo, InspectError> {
    let length = frame_length(frame)?;
    match length.codec {
        Codec::Ac3 => read_ac3(frame, length),
        Codec::Eac3 => read_eac3(frame, length),
    }
}

/// Checks that `frame` is exactly one syncframe and that its CRCs hold, with the decoder's
/// bitwise LFSR (A/52 §7.10.1, p.103–104): for AC-3 the register is zero at the 5/8 point
/// (crc1) and at the end (crc2); for E-AC-3, whose one CRC covers the whole frame, at the end
/// (§E3.2, p.184).
pub fn check_crc(frame: &[u8]) -> Result<(), InspectError> {
    let length = frame_length(frame)?;
    if frame.len() != length.bytes {
        return Err(InspectError::Length {
            expected: length.bytes,
            got: frame.len(),
        });
    }
    let after_sync = frame.get(2..).unwrap_or_default();
    match length.codec {
        Codec::Ac3 => {
            let p58 = words_five_eighths((length.bytes / 2) as u32) as usize * 2;
            let first = frame.get(2..p58).unwrap_or_default();
            if crc::lfsr_register(first) != 0 {
                return Err(InspectError::Crc1);
            }
            if crc::lfsr_register(after_sync) != 0 {
                return Err(InspectError::Crc2);
            }
        }
        Codec::Eac3 => {
            if crc::lfsr_register(after_sync) != 0 {
                return Err(InspectError::Crc);
            }
        }
    }
    Ok(())
}

/// [`check_crc`], then [`read_info`]: the facts of exactly one syncframe whose CRCs hold.
pub fn inspect(frame: &[u8]) -> Result<FrameInfo, InspectError> {
    check_crc(frame)?;
    read_info(frame)
}

/// The syncframes of a buffer, in order: see [`frames`].
#[derive(Debug, Clone)]
pub struct Frames<'a> {
    rest: &'a [u8],
    done: bool,
}

impl<'a> Iterator for Frames<'a> {
    type Item = Result<&'a [u8], InspectError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done || self.rest.is_empty() {
            return None;
        }
        let r = frame_length(self.rest).and_then(|l| {
            if l.bytes <= self.rest.len() {
                Ok(l.bytes)
            } else {
                Err(InspectError::Truncated {
                    need: l.bytes,
                    have: self.rest.len(),
                })
            }
        });
        match r {
            Ok(n) => {
                let (frame, rest) = self.rest.split_at(n);
                self.rest = rest;
                Some(Ok(frame))
            }
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}

/// Cuts `payload` (a PES payload of AC-3 or E-AC-3) into syncframes by their length fields. Each
/// item is one frame, not yet checked ([`inspect`] checks it). The first error (no syncword
/// where a frame should start, a frame that runs past the end) is the last item. Every step
/// consumes at least [`HEAD_BYTES`] bytes, so the iteration ends.
pub fn frames(payload: &[u8]) -> Frames<'_> {
    Frames {
        rest: payload,
        done: false,
    }
}

/// The most syncframes [`inspect_access_unit`] takes in one access unit. A/52 allows eight
/// independent substreams with up to eight dependent substreams each (§E2.3.1.2, p.160); ATSC
/// allows at most four independent and one dependent (A/53 Part 6:2013 §7.2.8, p.13). Sixteen
/// is more than any stream on air may use, and keeps the work per access unit bounded.
pub const MAX_ACCESS_UNIT_FRAMES: usize = 16;

/// Whether the syncframe of `length` at the head of `head` starts an access unit (see
/// [`FrameInfo::starts_access_unit`]). Reads strmtyp and substreamid from byte 2 only.
fn head_starts_access_unit(head: &[u8], length: FrameLength) -> bool {
    match length.codec {
        Codec::Ac3 => true,
        Codec::Eac3 => {
            let b = head.get(2).copied().unwrap_or(0);
            let strmtyp = b >> 6;
            let substreamid = (b >> 3) & 7;
            u32::from(strmtyp) != StreamType::Dependent.code() && substreamid == 0
        }
    }
}

/// Whether the syncframe at the head of `head` starts an access unit: AC-3, or E-AC-3
/// independent substream 0 (A/52 §E2.3.1.2). Reads the first [`HEAD_BYTES`] bytes only, so a
/// reader of a stream knows that the access unit before is whole as soon as the next one
/// begins.
pub fn starts_access_unit(head: &[u8]) -> Result<bool, InspectError> {
    let length = frame_length(head)?;
    Ok(head_starts_access_unit(head, length))
}

/// The access units of a buffer, in order: see [`access_units`].
#[derive(Debug, Clone)]
pub struct AccessUnits<'a> {
    rest: &'a [u8],
    done: bool,
}

impl AccessUnits<'_> {
    /// The length of the access unit at the head of `self.rest`.
    fn cut(&self) -> Result<usize, InspectError> {
        let buf = self.rest;
        let mut length = frame_length(buf)?;
        if !head_starts_access_unit(buf, length) {
            return Err(InspectError::Structure(
                "an access unit must start with independent substream 0",
            ));
        }
        let mut pos = 0;
        let mut n = 0;
        loop {
            let end = pos + length.bytes;
            if end > buf.len() {
                return Err(InspectError::Truncated {
                    need: end,
                    have: buf.len(),
                });
            }
            n += 1;
            pos = end;
            let Some(next) = buf.get(pos..).filter(|r| !r.is_empty()) else {
                return Ok(pos);
            };
            length = frame_length(next)?;
            if head_starts_access_unit(next, length) {
                return Ok(pos);
            }
            if n == MAX_ACCESS_UNIT_FRAMES {
                return Err(InspectError::TooManyFrames);
            }
        }
    }
}

impl<'a> Iterator for AccessUnits<'a> {
    type Item = Result<&'a [u8], InspectError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done || self.rest.is_empty() {
            return None;
        }
        match self.cut() {
            Ok(n) => {
                let (au, rest) = self.rest.split_at(n);
                self.rest = rest;
                Some(Ok(au))
            }
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}

/// Cuts `payload` (a PES payload of AC-3 or E-AC-3) into access units by the frames' length and
/// substream fields: each access unit starts at a frame of independent substream 0 (or an
/// AC-3 frame) and runs up to the next one or the end of the payload. A/52 §G3.3 (p.259–260)
/// requires the PES payload to start with independent substream 0 and to hold whole access
/// units, so the end of the payload ends the last one. Each item is one access unit, not yet
/// checked ([`inspect_access_unit`] checks it). The first error is the last item. An access
/// unit holds at most [`MAX_ACCESS_UNIT_FRAMES`] frames, and every step consumes at least
/// [`HEAD_BYTES`] bytes, so the iteration ends.
///
/// For a stream of six-block syncframes, the only kind ATSC allows (A/53 Part 6 §5.1), an
/// access unit cut this way is the access unit of §G3.3. A stream of shorter syncframes needs
/// several frames of independent substream 0 for 1536 samples; they come out here as one
/// access unit each.
pub fn access_units(payload: &[u8]) -> AccessUnits<'_> {
    AccessUnits {
        rest: payload,
        done: false,
    }
}

/// One program of an access unit: an independent substream and the dependent substreams that
/// follow it (A/52 §E3.8.2, §E3.8.4, p.228–229).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgramInfo {
    /// The frame of the independent substream.
    pub independent: FrameInfo,
    /// How many dependent substreams follow it.
    pub dependents: usize,
    /// The channel locations a decoder of the whole program outputs: those of the independent
    /// substream with those of its dependent substreams added. A dependent channel at a
    /// location the independent substream has replaces it (A/52 §E3.8.2, p.228).
    pub locations: Locations,
}

impl ProgramInfo {
    /// The channels a decoder of the whole program outputs, LFE included: 8 for 7.1.
    pub fn channels(&self) -> usize {
        self.locations.channels()
    }
}

/// The facts of one access unit: every syncframe's [`FrameInfo`], in stream order. Made by
/// [`inspect_access_unit`], which has checked the CRCs and the order of the substreams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccessUnitInfo {
    frames: [FrameInfo; MAX_ACCESS_UNIT_FRAMES],
    n: usize,
    bytes: usize,
}

impl AccessUnitInfo {
    /// The frames, in stream order. The first is independent substream 0 (or AC-3).
    pub fn frames(&self) -> &[FrameInfo] {
        &self.frames[..self.n]
    }

    /// The frame of independent substream 0: the main audio service (A/53 Part 3:2013
    /// §5.8.1.3; A/52 §G3.5, p.265).
    pub fn main(&self) -> &FrameInfo {
        &self.frames[0]
    }

    /// Bytes in the access unit: the sum of its frames.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Samples per channel: those of independent substream 0's frame.
    pub fn samples(&self) -> usize {
        self.main().samples()
    }

    /// The bit rate of all substreams together, in bit/s: the access unit's bits over the
    /// duration of independent substream 0's frame. This is the rate A/53 Part 6 §5.1 limits
    /// "regardless of the substream configurations".
    pub fn bit_rate(&self) -> u32 {
        let m = self.main();
        let samples = m.samples().max(1) as u64;
        (self.bytes as u64 * 8 * u64::from(m.sample_rate) / samples) as u32
    }

    /// How many independent substreams (AC-3 counts as one).
    pub fn independent_substreams(&self) -> usize {
        self.frames()
            .iter()
            .filter(|f| {
                f.substream
                    .is_none_or(|s| s.stream_type != StreamType::Dependent)
            })
            .count()
    }

    /// How many dependent substreams, of every program.
    pub fn dependent_substreams(&self) -> usize {
        self.n - self.independent_substreams()
    }

    /// The program of independent substream `id`, if the access unit has it.
    pub fn program(&self, id: u8) -> Option<ProgramInfo> {
        let frames = self.frames();
        let start = frames.iter().position(|f| {
            f.substream.map_or(id == 0, |s| {
                s.stream_type != StreamType::Dependent && s.id == id
            })
        })?;
        let independent = frames[start];
        let mut locations = independent.locations();
        let mut dependents = 0;
        for f in &frames[start + 1..] {
            match f.substream {
                Some(s) if s.stream_type == StreamType::Dependent => {
                    dependents += 1;
                    locations = locations.union(f.locations());
                }
                _ => break,
            }
        }
        Some(ProgramInfo {
            independent,
            dependents,
            locations,
        })
    }
}

/// Checks one access unit (as [`access_units`] cuts them) and returns its facts: every frame's
/// length and CRCs ([`check_crc`]) and header ([`read_info`]), and the substream structure of
/// A/52 §E2.3.1.2 (p.160–161):
///
/// - the first frame is independent substream 0, or AC-3, and no other frame is either;
/// - independent substreams are numbered 0, 1, 2, … in the order they come;
/// - the dependent substreams of an independent substream follow it at once, numbered 0, 1, …;
/// - every substream has the blocks per frame and sample rate of independent substream 0;
/// - a dependent substream's chanmap counts as many channels as its acmod and lfeon
///   (§E2.3.1.8, p.163).
///
/// At most [`MAX_ACCESS_UNIT_FRAMES`] frames are read. Nothing allocates.
pub fn inspect_access_unit(au: &[u8]) -> Result<AccessUnitInfo, InspectError> {
    let structure = |what| Err(InspectError::Structure(what));
    let mut out: Option<AccessUnitInfo> = None;
    let mut next_independent = 0u8;
    let mut next_dependent = 0u8;
    for (k, frame) in frames(au).enumerate() {
        if k >= MAX_ACCESS_UNIT_FRAMES {
            return Err(InspectError::TooManyFrames);
        }
        let info = inspect(frame?)?;
        let acc = match &mut out {
            Some(acc) => acc,
            None => {
                if !info.starts_access_unit() {
                    return structure("the first frame is not independent substream 0");
                }
                out.insert(AccessUnitInfo {
                    frames: [info; MAX_ACCESS_UNIT_FRAMES],
                    n: 0,
                    bytes: 0,
                })
            }
        };
        let first = acc.frames[0];
        if k > 0 && (info.blocks != first.blocks || info.sample_rate != first.sample_rate) {
            return structure("a substream differs from substream 0 in blocks or sample rate");
        }
        match info.substream {
            None if k > 0 => return structure("an AC-3 frame after the first frame"),
            None => {
                next_independent = 1;
                next_dependent = 0;
            }
            Some(s) if s.stream_type == StreamType::Dependent => {
                if s.id != next_dependent {
                    return structure("dependent substreams out of order");
                }
                next_dependent += 1;
                if let Some(m) = info.chanmap
                    && Locations(m).channels() != info.channels()
                {
                    return structure("chanmap and acmod/lfeon count different channels");
                }
            }
            Some(s) => {
                if s.id != next_independent {
                    return structure("independent substreams out of order");
                }
                next_independent += 1;
                next_dependent = 0;
            }
        }
        acc.frames[k] = info;
        acc.n = k + 1;
        acc.bytes += info.frame_bytes;
    }
    out.ok_or(InspectError::Truncated {
        need: HEAD_BYTES,
        have: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ac3_frame_sizes_match_table_5_18() {
        // Spot values from A/52 Table 5.18 (p.51–52): (frmsizecod, 32 kHz, 44.1 kHz, 48 kHz).
        for (code, w32, w44, w48) in [
            (0u8, 96, 69, 64),
            (1, 96, 70, 64),
            (11, 240, 175, 160),
            (20, 576, 417, 384),
            (31, 1344, 976, 896),
            (36, 1920, 1393, 1280),
            (37, 1920, 1394, 1280),
        ] {
            assert_eq!(ac3_words(2, code), Ok(w32), "{code}");
            assert_eq!(ac3_words(1, code), Ok(w44), "{code}");
            assert_eq!(ac3_words(0, code), Ok(w48), "{code}");
        }
        assert_eq!(ac3_words(0, 38), Err(InspectError::ReservedFrameSize(38)));
        assert_eq!(ac3_words(3, 0), Err(InspectError::ReservedSampleRate));
    }

    #[test]
    fn framing_of_heads() {
        assert!(matches!(
            frame_length(&[0x0B, 0x77, 0, 0]),
            Err(InspectError::Truncated { need: 6, have: 4 })
        ));
        assert_eq!(frame_length(&[0, 0, 0, 0, 0, 0]), Err(InspectError::NoSync));
        // AC-3: 48 kHz, frmsizecod 20, bsid 8.
        let ac3 = [0x0B, 0x77, 0, 0, 20, 8 << 3];
        assert_eq!(
            frame_length(&ac3),
            Ok(FrameLength {
                codec: Codec::Ac3,
                bytes: 768
            })
        );
        // E-AC-3: frmsiz 383, bsid 16.
        let eac3 = [0x0B, 0x77, 0x01, 0x7F, 0x30, 16 << 3];
        assert_eq!(
            frame_length(&eac3),
            Ok(FrameLength {
                codec: Codec::Eac3,
                bytes: 768
            })
        );
        assert_eq!(
            frame_length(&[0x0B, 0x77, 0, 0, 0, 10 << 3]),
            Err(InspectError::UnknownBsid(10))
        );
        assert_eq!(
            frame_length(&[0x0B, 0x77, 0, 1, 0, 16 << 3]),
            Err(InspectError::FrameTooShort { words: 2 })
        );
    }

    #[test]
    fn frames_stop_at_the_first_error() {
        let ac3 = {
            let mut f = vec![0u8; 768];
            f[..6].copy_from_slice(&[0x0B, 0x77, 0, 0, 20, 8 << 3]);
            f
        };
        let mut buf = ac3.clone();
        buf.extend_from_slice(&ac3);
        buf.extend_from_slice(&ac3[..100]);
        let items: Vec<_> = frames(&buf).collect();
        assert_eq!(items.len(), 3);
        assert!(items[0].is_ok() && items[1].is_ok());
        assert_eq!(
            items[2],
            Err(InspectError::Truncated {
                need: 768,
                have: 100
            })
        );
        assert_eq!(frames(&[]).count(), 0);
        assert_eq!(frames(&[1, 2, 3]).count(), 1);
    }
}
