//! NAL units: the header (H.264 §7.3.1), emulation prevention (§7.4.1), the byte stream
//! format of Annex B, length-prefixed NAL units and the AVCDecoderConfigurationRecord of
//! ISO/IEC 14496-15 §5.3.3 (FLV and MP4 inputs).

use crate::error::{FramingError, ParseError};

/// nal_unit_type (H.264 Table 7-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NalType(pub u8);

impl NalType {
    /// Coded slice of a non-IDR picture.
    pub const SLICE: NalType = NalType(1);
    /// Coded slice data partition A.
    pub const PARTITION_A: NalType = NalType(2);
    /// Coded slice data partition B.
    pub const PARTITION_B: NalType = NalType(3);
    /// Coded slice data partition C.
    pub const PARTITION_C: NalType = NalType(4);
    /// Coded slice of an IDR picture.
    pub const IDR: NalType = NalType(5);
    /// Supplemental enhancement information.
    pub const SEI: NalType = NalType(6);
    /// Sequence parameter set.
    pub const SPS: NalType = NalType(7);
    /// Picture parameter set.
    pub const PPS: NalType = NalType(8);
    /// Access unit delimiter.
    pub const AUD: NalType = NalType(9);
    /// End of sequence.
    pub const END_OF_SEQUENCE: NalType = NalType(10);
    /// End of stream.
    pub const END_OF_STREAM: NalType = NalType(11);
    /// Filler data.
    pub const FILLER: NalType = NalType(12);
    /// Sequence parameter set extension.
    pub const SPS_EXTENSION: NalType = NalType(13);
    /// Prefix NAL unit (Annex F/G).
    pub const PREFIX: NalType = NalType(14);
    /// Subset sequence parameter set (Annex F/G/H).
    pub const SUBSET_SPS: NalType = NalType(15);
    /// Depth parameter set (Annex J).
    pub const DEPTH_PS: NalType = NalType(16);
    /// Coded slice of an auxiliary coded picture without partitioning.
    pub const AUX_SLICE: NalType = NalType(19);
    /// Coded slice extension (Annex F/G).
    pub const SLICE_EXTENSION: NalType = NalType(20);
    /// Coded slice extension for a depth view component (Annex J).
    pub const SLICE_EXTENSION_DEPTH: NalType = NalType(21);

    /// A VCL NAL unit of a primary or redundant coded picture for the profiles of Annex A
    /// (types 1 to 5).
    pub fn is_vcl(self) -> bool {
        (1..=5).contains(&self.0)
    }

    /// Type 0 or 24 to 31: unspecified.
    pub fn is_unspecified(self) -> bool {
        self.0 == 0 || self.0 >= 24
    }

    /// Types 17, 18, 22 and 23: reserved.
    pub fn is_reserved(self) -> bool {
        matches!(self.0, 17 | 18 | 22 | 23)
    }

    /// A short name.
    pub fn name(self) -> &'static str {
        match self.0 {
            1 => "slice",
            2 => "partition A",
            3 => "partition B",
            4 => "partition C",
            5 => "IDR slice",
            6 => "SEI",
            7 => "SPS",
            8 => "PPS",
            9 => "AUD",
            10 => "end of sequence",
            11 => "end of stream",
            12 => "filler",
            13 => "SPS extension",
            14 => "prefix NAL",
            15 => "subset SPS",
            16 => "depth parameter set",
            19 => "auxiliary slice",
            20 => "slice extension",
            21 => "depth slice extension",
            17 | 18 | 22 | 23 => "reserved",
            _ => "unspecified",
        }
    }
}

/// The one-byte NAL unit header (H.264 §7.3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NalHeader {
    /// forbidden_zero_bit (shall be 0).
    pub forbidden_zero_bit: bool,
    /// nal_ref_idc, 0 to 3.
    pub nal_ref_idc: u8,
    /// nal_unit_type.
    pub nal_unit_type: NalType,
}

impl NalHeader {
    /// Parses the first byte of a NAL unit.
    pub fn parse(byte: u8) -> Self {
        Self {
            forbidden_zero_bit: byte & 0x80 != 0,
            nal_ref_idc: (byte >> 5) & 3,
            nal_unit_type: NalType(byte & 0x1F),
        }
    }

    /// The header byte.
    pub fn byte(self) -> u8 {
        (u8::from(self.forbidden_zero_bit) << 7) | (self.nal_ref_idc << 5) | self.nal_unit_type.0
    }
}

/// One NAL unit as it is in the stream: the header byte and the payload with its emulation
/// prevention bytes, without start code or length prefix.
///
/// The bytes are kept exactly as received, so a NAL unit can be written out again unaltered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nal {
    /// The header.
    pub header: NalHeader,
    /// The whole NAL unit, header byte included.
    pub bytes: Vec<u8>,
}

impl Nal {
    /// A NAL unit from its bytes. Fails only on an empty slice.
    pub fn new(bytes: Vec<u8>) -> Result<Self, ParseError> {
        let first = *bytes.first().ok_or(ParseError::EmptyNal)?;
        Ok(Self {
            header: NalHeader::parse(first),
            bytes,
        })
    }

    /// nal_unit_type.
    pub fn nal_type(&self) -> NalType {
        self.header.nal_unit_type
    }

    /// The RBSP (payload after the header with emulation prevention removed), written into
    /// `out` (cleared first). Fails on a sequence §7.4.1 forbids inside a NAL unit.
    pub fn rbsp_into(&self, out: &mut Vec<u8>) -> Result<(), ParseError> {
        unescape(self.bytes.get(1..).unwrap_or(&[]), out).map_err(|e| match e {
            ParseError::Emulation { offset, sequence } => ParseError::Emulation {
                offset: offset + 1,
                sequence,
            },
            other => other,
        })
    }

    /// The RBSP as a new vector.
    pub fn rbsp(&self) -> Result<Vec<u8>, ParseError> {
        let mut v = Vec::with_capacity(self.bytes.len());
        self.rbsp_into(&mut v)?;
        Ok(v)
    }
}

/// Removes emulation_prevention_three_byte (§7.3.1, §7.4.1) from a NAL unit payload.
///
/// Inside a NAL unit the sequences 0x000000, 0x000001 and 0x000002 shall not occur, and
/// 0x000003 shall be followed only by 0x00 to 0x03 (or end the NAL unit). Any of these is an
/// error; `out` then holds what was converted so far.
pub fn unescape(payload: &[u8], out: &mut Vec<u8>) -> Result<(), ParseError> {
    out.clear();
    out.reserve(payload.len());
    let mut zeros = 0usize;
    let mut i = 0;
    while i < payload.len() {
        let b = payload[i];
        if zeros >= 2 {
            match b {
                0..=2 => {
                    return Err(ParseError::Emulation {
                        offset: i - 2,
                        sequence: u32::from(b),
                    });
                }
                3 => {
                    if let Some(&next) = payload.get(i + 1)
                        && next > 3
                    {
                        return Err(ParseError::Emulation {
                            offset: i - 2,
                            sequence: 0x0300 | u32::from(next),
                        });
                    }
                    zeros = 0;
                    i += 1;
                    continue;
                }
                _ => {}
            }
        }
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
        out.push(b);
        i += 1;
    }
    Ok(())
}

/// Splits a complete Annex B byte stream into NAL units (§B.1, §B.2).
///
/// Leading zero bytes, `zero_byte` and `trailing_zero_8bits` are dropped; each item is the
/// NAL unit without its start code. Bytes before the first start code are not a NAL unit and
/// are skipped (their count is returned with the units). Empty NAL units (two start codes in
/// a row) are skipped.
pub fn split_annex_b(stream: &[u8]) -> (Vec<&[u8]>, usize) {
    let mut out = Vec::new();
    let starts = start_code_positions(stream);
    let skipped = starts.first().map_or(stream.len(), |&(sc, _)| sc);
    for (k, &(_, payload_start)) in starts.iter().enumerate() {
        let end = starts.get(k + 1).map_or(stream.len(), |&(sc, _)| sc);
        let nal = trim_trailing_zeros(stream.get(payload_start..end).unwrap_or(&[]));
        if !nal.is_empty() {
            out.push(nal);
        }
    }
    (out, skipped)
}

/// (offset of the 0x000001, offset after it) for every start code prefix.
fn start_code_positions(stream: &[u8]) -> Vec<(usize, usize)> {
    let mut v = Vec::new();
    let mut i = 0;
    while i + 2 < stream.len() {
        if stream[i] == 0 && stream[i + 1] == 0 && stream[i + 2] == 1 {
            v.push((i, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    v
}

fn trim_trailing_zeros(nal: &[u8]) -> &[u8] {
    let end = nal.iter().rposition(|&b| b != 0).map_or(0, |p| p + 1);
    nal.get(..end).unwrap_or(&[])
}

/// A streaming Annex B splitter: bytes in, whole NAL units out.
///
/// A NAL unit is complete when the next start code arrives (or at [`AnnexBSplitter::finish`]).
/// The buffer is bounded: a NAL unit longer than the limit is dropped with an error and the
/// splitter resynchronizes at the next start code.
#[derive(Debug, Clone)]
pub struct AnnexBSplitter {
    buf: Vec<u8>,
    /// True once a start code was seen (bytes before the first one are discarded).
    synced: bool,
    /// Dropping bytes of an oversized NAL unit until the next start code.
    dropping: bool,
    limit: usize,
    /// Position in `buf` from which to look for the next start code.
    scan: usize,
}

/// The default largest NAL unit accepted by [`AnnexBSplitter`]: 16 MiB, twice the largest
/// CPB of level 4.2 (62 500 × 1500 bits ≈ 11.2 MiB, H.264 Table A-1, Table A-2).
pub const DEFAULT_MAX_NAL: usize = 16 << 20;

impl Default for AnnexBSplitter {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_NAL)
    }
}

impl AnnexBSplitter {
    /// A splitter that accepts NAL units of at most `limit` bytes.
    pub fn new(limit: usize) -> Self {
        Self {
            buf: Vec::new(),
            synced: false,
            dropping: false,
            limit,
            scan: 0,
        }
    }

    /// Adds bytes. Complete NAL units are appended to `out`; errors (oversized NAL units,
    /// which are dropped) to `errors`.
    pub fn push(&mut self, data: &[u8], out: &mut Vec<Nal>, errors: &mut Vec<FramingError>) {
        let mut data = data;
        while !data.is_empty() {
            // Bound the buffer: take at most what fits under the limit (plus a start code).
            let room = self
                .limit
                .saturating_add(4)
                .saturating_sub(self.buf.len())
                .max(4);
            let take = room.min(data.len());
            self.buf.extend_from_slice(data.get(..take).unwrap_or(&[]));
            data = data.get(take..).unwrap_or(&[]);
            self.drain(out, errors, false);
        }
    }

    /// Ends the stream: the last NAL unit is complete.
    pub fn finish(&mut self, out: &mut Vec<Nal>, errors: &mut Vec<FramingError>) {
        self.drain(out, errors, true);
        self.buf.clear();
        self.scan = 0;
        self.synced = false;
        self.dropping = false;
    }

    /// Discards everything buffered (for a discontinuity in the input).
    pub fn reset(&mut self) {
        self.buf.clear();
        self.scan = 0;
        self.synced = false;
        self.dropping = false;
    }

    fn drain(&mut self, out: &mut Vec<Nal>, errors: &mut Vec<FramingError>, end: bool) {
        loop {
            // Find the next start code at or after `scan`.
            let found = find_start_code(&self.buf, self.scan);
            match found {
                Some(sc) => {
                    if self.synced && !self.dropping {
                        let nal = trim_trailing_zeros(self.buf.get(..sc).unwrap_or(&[]));
                        if !nal.is_empty()
                            && let Ok(n) = Nal::new(nal.to_vec())
                        {
                            out.push(n);
                        }
                    }
                    self.synced = true;
                    self.dropping = false;
                    self.buf.drain(..sc + 3);
                    self.scan = 0;
                }
                None => {
                    if end {
                        if self.synced && !self.dropping {
                            let nal = trim_trailing_zeros(&self.buf);
                            if !nal.is_empty()
                                && let Ok(n) = Nal::new(nal.to_vec())
                            {
                                out.push(n);
                            }
                        }
                        return;
                    }
                    // Keep the last two bytes: they may begin a start code.
                    self.scan = self.buf.len().saturating_sub(2);
                    if !self.synced {
                        let keep = self.buf.len().saturating_sub(2);
                        self.buf.drain(..keep);
                        self.scan = 0;
                    } else if self.buf.len() > self.limit {
                        if !self.dropping {
                            errors.push(FramingError::NalTooLarge { limit: self.limit });
                        }
                        self.dropping = true;
                        let keep = self.buf.len().saturating_sub(2);
                        self.buf.drain(..keep);
                        self.scan = 0;
                    }
                    return;
                }
            }
        }
    }
}

fn find_start_code(buf: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    while i + 2 < buf.len() {
        if buf[i + 2] > 1 {
            i += 3;
        } else if buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 1 {
            return Some(i);
        } else {
            i += 1;
        }
    }
    None
}

/// Splits length-prefixed NAL units (ISO/IEC 14496-15 §5.3.4.2: each NAL unit preceded by its
/// length in `length_size` bytes, big-endian, as in FLV and MP4 samples).
pub fn split_length_prefixed(data: &[u8], length_size: u8) -> Result<Vec<&[u8]>, FramingError> {
    if !matches!(length_size, 1 | 2 | 4) {
        return Err(FramingError::LengthSize(length_size));
    }
    let n = usize::from(length_size);
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let field = data
            .get(pos..pos + n)
            .ok_or(FramingError::LengthTruncated { offset: pos })?;
        let length = field.iter().fold(0u64, |a, &b| (a << 8) | u64::from(b));
        let remaining = data.len() - pos - n;
        if length == 0 {
            return Err(FramingError::ZeroLength { offset: pos });
        }
        if length > remaining as u64 {
            return Err(FramingError::LengthOverrun {
                offset: pos,
                length,
                remaining,
            });
        }
        let len = usize::try_from(length).unwrap_or(usize::MAX);
        let start = pos + n;
        if let Some(nal) = data.get(start..start + len) {
            out.push(nal);
        }
        pos = start + len;
    }
    Ok(out)
}

/// The AVCDecoderConfigurationRecord (ISO/IEC 14496-15 §5.3.3.1), as carried in an MP4
/// `avcC` box or an FLV AVC sequence header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvcConfig {
    /// AVCProfileIndication (profile_idc of the SPS).
    pub profile_indication: u8,
    /// profile_compatibility (the constraint flag byte of the SPS).
    pub profile_compatibility: u8,
    /// AVCLevelIndication (level_idc).
    pub level_indication: u8,
    /// Size of the NAL unit length fields of the samples: 1, 2 or 4.
    pub length_size: u8,
    /// The sequence parameter set NAL units.
    pub sps: Vec<Vec<u8>>,
    /// The picture parameter set NAL units.
    pub pps: Vec<Vec<u8>>,
}

impl AvcConfig {
    /// Parses the record. Extra bytes after the parameter sets (the High profile extension,
    /// or padding) are accepted and ignored.
    pub fn parse(data: &[u8]) -> Result<Self, FramingError> {
        let byte = |i: usize| {
            data.get(i)
                .copied()
                .ok_or(FramingError::ConfigRecord("truncated"))
        };
        if byte(0)? != 1 {
            return Err(FramingError::ConfigRecord("configurationVersion is not 1"));
        }
        let profile_indication = byte(1)?;
        let profile_compatibility = byte(2)?;
        let level_indication = byte(3)?;
        let length_size = (byte(4)? & 3) + 1;
        if length_size == 3 {
            return Err(FramingError::LengthSize(3));
        }
        let mut pos = 5;
        let sets = |count: usize, pos: &mut usize| -> Result<Vec<Vec<u8>>, FramingError> {
            let mut v = Vec::with_capacity(count);
            for _ in 0..count {
                let hi = byte(*pos)?;
                let lo = byte(*pos + 1)?;
                let len = usize::from(u16::from_be_bytes([hi, lo]));
                let start = *pos + 2;
                let nal = data
                    .get(start..start + len)
                    .ok_or(FramingError::ConfigRecord(
                        "parameter set overruns the record",
                    ))?;
                if nal.is_empty() {
                    return Err(FramingError::ConfigRecord("empty parameter set"));
                }
                v.push(nal.to_vec());
                *pos = start + len;
            }
            Ok(v)
        };
        let num_sps = usize::from(byte(pos)? & 0x1F);
        pos += 1;
        let sps = sets(num_sps, &mut pos)?;
        let num_pps = usize::from(byte(pos)?);
        pos += 1;
        let pps = sets(num_pps, &mut pos)?;
        Ok(Self {
            profile_indication,
            profile_compatibility,
            level_indication,
            length_size,
            sps,
            pps,
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]
    use super::*;

    #[test]
    fn header_round_trip() {
        let h = NalHeader::parse(0x67);
        assert_eq!(h.nal_ref_idc, 3);
        assert_eq!(h.nal_unit_type, NalType::SPS);
        assert!(!h.forbidden_zero_bit);
        assert_eq!(h.byte(), 0x67);
        assert!(NalHeader::parse(0x80).forbidden_zero_bit);
    }

    #[test]
    fn unescape_rules() {
        let mut out = Vec::new();
        unescape(&[0, 0, 3, 1, 0, 0, 3], &mut out).unwrap();
        assert_eq!(out, [0, 0, 1, 0, 0]);
        assert!(matches!(
            unescape(&[5, 0, 0, 1], &mut out),
            Err(ParseError::Emulation { offset: 1, .. })
        ));
        assert!(unescape(&[0, 0, 0], &mut out).is_err());
        assert!(unescape(&[0, 0, 2], &mut out).is_err());
        assert!(unescape(&[0, 0, 3, 4], &mut out).is_err());
        unescape(&[0, 0, 3, 0, 0, 3, 3], &mut out).unwrap();
        assert_eq!(out, [0, 0, 0, 0, 3]);
    }

    #[test]
    fn annex_b_one_shot() {
        let s = [
            9, 9, 0, 0, 0, 1, 0x09, 0xF0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 0, 1, 0x68, 5,
        ];
        let (nals, skipped) = split_annex_b(&s);
        assert_eq!(skipped, 3);
        assert_eq!(nals, vec![&[0x09, 0xF0][..], &[0x67, 1, 2], &[0x68, 5]]);
    }

    #[test]
    fn annex_b_streaming_matches_one_shot() {
        let s: Vec<u8> = [
            &[0u8, 0, 0, 1, 0x09, 0xF0, 0, 0, 1, 0x67][..],
            &[
                1, 2, 3, 0, 0, 0, 1, 0x68, 5, 6, 0, 0, 1, 0x65, 0, 0, 3, 1, 7,
            ],
        ]
        .concat();
        let (want, _) = split_annex_b(&s);
        for chunk in 1..s.len() {
            let mut sp = AnnexBSplitter::default();
            let mut out = Vec::new();
            let mut errs = Vec::new();
            for c in s.chunks(chunk) {
                sp.push(c, &mut out, &mut errs);
            }
            sp.finish(&mut out, &mut errs);
            let got: Vec<&[u8]> = out.iter().map(|n| n.bytes.as_slice()).collect();
            assert_eq!(got, want, "chunk {chunk}");
            assert!(errs.is_empty());
        }
    }

    #[test]
    fn annex_b_streaming_bounds_buffer() {
        let mut sp = AnnexBSplitter::new(100);
        let mut out = Vec::new();
        let mut errs = Vec::new();
        sp.push(&[0, 0, 1, 0x65], &mut out, &mut errs);
        for _ in 0..50 {
            sp.push(&[0x55; 64], &mut out, &mut errs);
            assert!(sp.buf.len() <= 110);
        }
        sp.push(&[0, 0, 1, 0x09, 0x10], &mut out, &mut errs);
        sp.finish(&mut out, &mut errs);
        assert_eq!(errs, vec![FramingError::NalTooLarge { limit: 100 }]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].bytes, [0x09, 0x10]);
    }

    #[test]
    fn length_prefixed() {
        let d = [0, 2, 0x09, 0xF0, 0, 1, 0x0A];
        assert_eq!(
            split_length_prefixed(&d, 2).unwrap(),
            vec![&[0x09, 0xF0][..], &[0x0A]]
        );
        assert!(matches!(
            split_length_prefixed(&[0, 9, 1], 2),
            Err(FramingError::LengthOverrun { .. })
        ));
        assert!(matches!(
            split_length_prefixed(&[0, 0, 0, 0], 4),
            Err(FramingError::ZeroLength { .. })
        ));
        assert!(matches!(
            split_length_prefixed(&[0xFF, 0xFF, 0xFF, 0xFF, 1], 4),
            Err(FramingError::LengthOverrun { .. })
        ));
        assert!(matches!(
            split_length_prefixed(&[0], 2),
            Err(FramingError::LengthTruncated { .. })
        ));
        assert_eq!(
            split_length_prefixed(&[], 3),
            Err(FramingError::LengthSize(3))
        );
    }

    #[test]
    fn avc_config() {
        let rec = [
            1, 100, 0, 40, 0xFF, 0xE1, 0, 3, 0x67, 100, 0, 1, 0, 2, 0x68, 0xEE,
        ];
        let c = AvcConfig::parse(&rec).unwrap();
        assert_eq!(c.length_size, 4);
        assert_eq!(c.sps, vec![vec![0x67, 100, 0]]);
        assert_eq!(c.pps, vec![vec![0x68, 0xEE]]);
        for n in 0..rec.len() {
            assert!(AvcConfig::parse(&rec[..n]).is_err(), "prefix {n}");
        }
    }
}
