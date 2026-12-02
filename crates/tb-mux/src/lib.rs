//! The clock-driven multiplexer of one carrier (`docs/SPEC.md` §5.1, §6, §7.6).
//!
//! The output is a sequence of slots, one 188-byte packet each, at a constant rate; slot `n`
//! has a fixed STC ([`clock`]), so every PCR is exact by construction and the output never
//! stops or speeds up, whatever the inputs do: an empty slot is a null packet. Access units
//! arrive with PTS/DTS already on the carrier's STC; the mux decides only *when* their bytes
//! go, within the decoder buffer models ([`bucket`], with the parameters of [`tstd`] for
//! MPEG-2 and H.264 video, AC-3 and E-AC-3 audio) and the deadlines their time stamps imply.
//! Tables come from `tb-psip` and are repeated by the [`carousel`].
//!
//! Pure: time is the slot index; nothing here reads a clock or does I/O. A pacer (adapter)
//! sends slot `n` at `epoch + clock.nanos(n)`.
#![forbid(unsafe_code)]

/// The contracts the verified bodies are checked against (written from the standards before
/// the code was read; `contracts/blind.rs`).
#[path = "../contracts/blind.rs"]
#[allow(missing_docs)]
pub mod contracts;

pub mod bucket;
pub mod carousel;
pub mod clock;
pub mod dry;
mod mux;
mod repeat;
pub mod tstd;

pub use carousel::{Periods, SttConfig, TABLE_BUDGET_BPS, WallClock};
pub use clock::{QAM256_PAYLOAD, SlotClock, TsRate};
pub use dry::DryHistogram;
pub use mux::{
    AuDelivery, AudioAu, AudioConfig, AudioReconfig, ConfigError, LateAu, Mux, MuxConfig, MuxStats,
    ProgramConfig, ProgramKey, ProgramStats, PushError, RepeatCounts, START_BOUND,
    SWITCH_REPORT_AUS, StartOrder, Stream, SwitchReport, URGENT_WINDOW, VIDEO_DRY_MARGIN, VideoAu,
    VideoConfig, VideoReconfig, min_pcr_interval, ts_rate_for,
};
pub use tstd::{AvcHrd, Mpeg2Level, Multiplex, VideoCodec, VideoTstd, audio_ts_rate_for};
