//! The sans-io core of the sandboxed H.264 encoder.
//!
//! ```text
//!  server thread ── tb-encoder-client ──(SOCK_SEQPACKET: wire messages)──► tb-encworker
//!                       │   ▲                                               (libx264, sandboxed
//!                       │   └──── output ring (memfd, access units) ◄──────── child process)
//!                       └──────► frame pool (memfd, fixed slots of pictures) ──►
//! ```
//!
//! The encoder is a copy of the decoder's design (`docs/ARCHITECTURE.md` §5.5) in the other
//! direction: pictures go to the worker in slots of shared memory, access units come back in
//! a byte ring. Everything both sides must agree on, and every decision that can be made
//! without I/O, is here:
//!
//! - [`params`]: what a session is (size, frame rate, scan, rate cap, preset), checked against
//!   SCTE 128-1's tables before a worker sees it.
//! - [`wire`]: the versioned, length-checked messages of the control channel.
//! - [`session`]: the parent's accounting of one program (slots, the output ring, pictures in
//!   flight, the IDR cadence, rate tickets, decoding times) and the validation of every
//!   message the worker sends. Anything that does not validate is a [`session::Violation`].
//! - [`annexb`]: a check of an access unit's NAL structure before the server muxes it.
//!
//! What the decoder's core already has and is generic is used from there, not copied: the
//! byte ring's accounting ([`tb_decoder_proto::ring::InputRing`], here the parent's mirror of
//! the ring the worker writes), the restart policy and the watchdog
//! ([`tb_decoder_proto::supervise`]) and the flood limits ([`tb_decoder_proto::flood`]).
#![forbid(unsafe_code)]

pub mod annexb;
pub mod params;
pub mod session;
pub mod wire;

pub use tb_decoder_proto::flood;
pub use tb_decoder_proto::ring;
pub use tb_decoder_proto::supervise;

/// Exit code of a worker whose encoder failed: it could not open, a rate change was refused,
/// or an access unit was larger than the ring takes.
pub const EXIT_ENCODER: i32 = 89;
