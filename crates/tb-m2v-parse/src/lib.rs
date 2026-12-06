//! MPEG-2 video syntax read from the bitstream (ITU-T H.262 (02/2000)), from the text of the
//! standard alone.
//!
//! This is the syntax layer that the conformance verifier (`tb-m2v-verify`) and the decoder
//! (`tb-m2v-decode`) share:
//!
//! - [`BitReader`]: bits of one start-code unit, most significant first;
//! - [`tables`]: the variable length code tables of Annex B, the scans and the default
//!   matrices, transcribed from the standard's text by `tools/gen_tables.py`;
//! - [`Tables`]: lookup tables built from them;
//! - [`slice`]: the slice, macroblock and block layers (6.2.4 to 6.2.6) with the decoding
//!   processes the syntax itself needs: variable length decoding (7.2), DC prediction
//!   (7.2.1), motion vector decoding and prediction (7.6.3), the predictor resets, and the
//!   skipped macroblocks' predictors (7.6.6). What a caller does with the result goes through
//!   [`slice::Visitor`]: the verifier judges it, the decoder reconstructs samples.
//!
//! Nothing here is taken from the encoder of this workspace (its syntax writer is
//! `tb-m2v-syntax`, with tables generated separately). The verifier's independence from the
//! encoder (it was written from the standard to check it) is kept: this crate was moved out
//! of the verifier unchanged in behavior, proven by the verifier's snapshot test.
#![forbid(unsafe_code)]

pub mod bits;
pub mod headers;
pub mod slice;
pub mod tables;
pub mod vlc;

pub use bits::BitReader;
pub use slice::{
    Aborted, At, Macroblock, MotionType, Problem, Skipped, SliceExtension, SliceParams, Visitor,
    parse_slice,
};
pub use vlc::{DctLut, DctSym, Lut, Tables};

/// picture_coding_type: intra-coded.
pub const I: u8 = 1;
/// picture_coding_type: predictive-coded.
pub const P: u8 = 2;
/// picture_coding_type: bidirectionally-predictive-coded.
pub const B: u8 = 3;
/// picture_structure: top field.
pub const TOP_FIELD: u8 = 1;
/// picture_structure: bottom field.
pub const BOTTOM_FIELD: u8 = 2;
/// picture_structure: frame picture.
pub const FRAME: u8 = 3;
