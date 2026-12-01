//! H.264 (AVC) elementary streams for cable: what the server needs to carry an input's coded
//! pictures on air untouched, and to know when it must not.
//!
//! The crate is sans-io and has no unsafe code. Input is untrusted network data: no parser
//! panics, loops or allocates without bound, and every error is a value that says what was
//! wrong ([`ParseError`], [`FramingError`]).
//!
//! # Parts
//!
//! - **Framing** ([`nal`]): Annex B start codes (one shot and streaming), length-prefixed NAL
//!   units with the AVCDecoderConfigurationRecord of FLV and MP4, emulation prevention, the
//!   NAL header.
//! - **Syntax** ([`sps`], [`pps`], [`slice`], [`sei`]): the SPS with VUI and HRD
//!   parameters, the PPS, the whole slice header, and the SEI messages the server uses:
//!   buffering period, picture timing, recovery point, and the ATSC user data (A/53
//!   captions, AFD, bar data).
//! - **Access units** ([`au`]): NAL units in, access units out with their facts (H.264
//!   §7.4.1.2.3, §7.4.1.2.4): IDR or not, frame, field or MBAFF, slice types, frame_num,
//!   picture order count (§8.2.1, [`poc`]), sizes, the parameter sets sent, the delimiter.
//! - **Picture order** ([`order`]): presentation order and reorder depth of a run of access
//!   units, and exact decoding and presentation times on a frame grid, without container
//!   timestamps.
//! - **Verifier** ([`verify`], [`rules`]): the rules of SCTE 128-1, SCTE 128-2, A/72 Part 1,
//!   H.222.0 §2.14 and H.264 itself that can be decided from headers, structure, timing and
//!   the CPB (Annex C leaky bucket, [`hrd`]), group of pictures by group of pictures. The
//!   catalog is in `docs/notes/h264-conformance-rules.md`.
//! - **Repeats** ([`repeat`]): an access unit of P_Skip macroblocks that shows the last
//!   picture again, valid after any access unit of the stream.
//! - **Writers** ([`write`]): Annex B framing, access unit delimiters, parameter sets at a
//!   random access point, and the SEI payloads for captions, AFD and bar data. The parsing
//!   and verifying modules do not use them.
//!
//! # Limits
//!
//! The verifier checks headers, structure, timing and buffer behavior. It does **not**
//! entropy-decode slice data (CAVLC or CABAC macroblocks), so it cannot see motion vector
//! ranges, macroblock sizes, the references a macroblock uses, or whether a slice covers the
//! macroblocks it should. The rules that need this are listed as not checked.
//!
//! # Example: verifying group by group
//!
//! ```
//! use tb_h264::au::Assembler;
//! use tb_h264::nal::split_annex_b;
//! use tb_h264::order::{OrderKey, PictureClock};
//! use tb_h264::verify::{AuTiming, Config, Verifier};
//!
//! # let stream: Vec<u8> = Vec::new();
//! let mut asm = Assembler::new();
//! let mut aus = Vec::new();
//! let (nals, _) = split_annex_b(&stream);
//! for nal in nals {
//!     if let Ok(nal) = tb_h264::nal::Nal::new(nal.to_vec()) {
//!         aus.extend(asm.push(nal));
//!     }
//! }
//! aus.extend(asm.finish());
//!
//! // 29.97 Hz: 450 450 ticks of 27 MHz per field; a delay of one frame for B-pictures.
//! let mut verifier = Verifier::new(Config { field_ticks: Some(450_450), ..Config::default() });
//! let mut clock = PictureClock::new(450_450, 2, 0);
//! // Groups start at random access points.
//! let mut groups: Vec<Vec<_>> = Vec::new();
//! for au in aus {
//!     if au.is_random_access_candidate() || groups.is_empty() {
//!         groups.push(Vec::new());
//!     }
//!     if let Some(g) = groups.last_mut() {
//!         g.push(au);
//!     }
//! }
//! for group in &groups {
//!     let keys: Vec<OrderKey> = group.iter().filter_map(OrderKey::of).collect();
//!     let Ok(stamps) = clock.stamp_run(&keys) else { break };
//!     for (au, s) in group.iter().zip(stamps) {
//!         verifier.push(au, AuTiming { dts: s.dts, pts: s.pts });
//!     }
//!     let verdict = verifier.end_group(Some(clock.next_dts()));
//!     if !verdict.passable() {
//!         for f in verdict.blocking() {
//!             let _ = (f.citation(), &f.message);
//!         }
//!     }
//! }
//! ```
#![forbid(unsafe_code)]

pub mod au;
pub(crate) mod bits;
pub mod error;
pub mod hrd;
pub mod levels;
pub mod nal;
pub mod order;
pub mod poc;
pub mod pps;
pub mod repeat;
pub mod rules;
pub mod sei;
pub mod slice;
pub mod sps;
pub mod verify;
pub mod write;

pub use error::{FramingError, ParseError};
