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
//! Whether the facts meet the broadcast rules is a question for the `broadcast` module.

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
