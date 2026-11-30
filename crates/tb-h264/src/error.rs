//! Errors of the parsers. Every error says what was wrong and where; none of them panics.

use thiserror::Error;

/// A syntax structure could not be parsed.
///
/// `element` is the name of the H.264 syntax element (or structure) being read when the
/// problem was found, as printed in the syntax tables of H.264 clause 7.3 and Annexes D and E.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ParseError {
    /// The data ended inside a syntax element.
    #[error("{element}: the data ends inside this element")]
    Truncated {
        /// The element being read.
        element: &'static str,
    },
    /// An Exp-Golomb code has 32 or more leading zero bits (H.264 §9.1 allows values up to
    /// 2^32 − 2, which need at most 31).
    #[error("{element}: Exp-Golomb code with 32 or more leading zero bits")]
    ExpGolombTooLong {
        /// The element being read.
        element: &'static str,
    },
    /// A value is outside the range the semantics allow.
    #[error("{element} = {value}, allowed {min} to {max}")]
    OutOfRange {
        /// The element.
        element: &'static str,
        /// The value read (or derived).
        value: i64,
        /// Smallest allowed value.
        min: i64,
        /// Largest allowed value.
        max: i64,
    },
    /// A value that is fixed by the syntax (a marker or a fixed pattern) has another value.
    #[error("{element} = {value:#x}, required {required:#x}")]
    FixedValue {
        /// The element.
        element: &'static str,
        /// The value read.
        value: u64,
        /// The required value.
        required: u64,
    },
    /// rbsp_trailing_bits() is missing or wrong: no stop bit, non-zero alignment bits, or data
    /// after it (H.264 §7.3.2.11, §7.4.2.11).
    #[error("rbsp_trailing_bits of {structure}: {detail}")]
    TrailingBits {
        /// The structure that ends there.
        structure: &'static str,
        /// What was found.
        detail: &'static str,
    },
    /// The NAL unit has no bytes.
    #[error("empty NAL unit")]
    EmptyNal,
    /// forbidden_zero_bit is 1 (H.264 §7.4.1).
    #[error("forbidden_zero_bit is 1")]
    ForbiddenZeroBit,
    /// A three-byte sequence that H.264 §7.4.1 forbids inside a NAL unit.
    #[error(
        "byte sequence {sequence:06x} at byte {offset} of the NAL unit (H.264 §7.4.1 forbids it)"
    )]
    Emulation {
        /// Offset of the first byte of the sequence in the NAL unit.
        offset: usize,
        /// The three (or four) bytes as a number.
        sequence: u32,
    },
    /// A slice or SEI refers to a parameter set that was not received.
    #[error("{kind} with id {id} is referred to but was not received")]
    MissingParameterSet {
        /// "SPS" or "PPS".
        kind: &'static str,
        /// The id.
        id: u32,
    },
    /// A feature this parser does not support (it is outside every profile the server
    /// carries), so the structure cannot be parsed further.
    #[error("{element}: {what} is not supported")]
    Unsupported {
        /// The element.
        element: &'static str,
        /// What.
        what: &'static str,
    },
    /// A syntax structure repeats more often than any conforming stream needs.
    #[error("{element}: more than {limit} repetitions")]
    TooMany {
        /// The element.
        element: &'static str,
        /// The limit.
        limit: u32,
    },
}

/// The framing of NAL units could not be read.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FramingError {
    /// A length prefix says more bytes than are left.
    #[error("NAL unit length {length} at byte {offset} exceeds the {remaining} bytes left")]
    LengthOverrun {
        /// Offset of the length field.
        offset: usize,
        /// The length read.
        length: u64,
        /// Bytes left after the length field.
        remaining: usize,
    },
    /// A length prefix is cut off.
    #[error("length field at byte {offset} is cut off")]
    LengthTruncated {
        /// Offset of the length field.
        offset: usize,
    },
    /// A length prefix of zero.
    #[error("NAL unit of length zero at byte {offset}")]
    ZeroLength {
        /// Offset of the length field.
        offset: usize,
    },
    /// lengthSizeMinusOne gives a length field size other than 1, 2 or 4 bytes.
    #[error("NAL unit length field of {0} bytes (allowed 1, 2 or 4)")]
    LengthSize(u8),
    /// A NAL unit is larger than the limit set for the splitter.
    #[error("NAL unit larger than {limit} bytes")]
    NalTooLarge {
        /// The limit.
        limit: usize,
    },
    /// The AVCDecoderConfigurationRecord is malformed.
    #[error("AVCDecoderConfigurationRecord: {0}")]
    ConfigRecord(&'static str),
}
