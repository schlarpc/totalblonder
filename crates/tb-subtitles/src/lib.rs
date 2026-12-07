//! Timed text read into styled cues: what subtitles say, when, and how they would like to look.
//!
//! Pure (docs/ARCHITECTURE.md §1): no clock, file or thread; the parsers take text and return
//! cues. Turning cues into CEA-608 and CEA-708 caption bytes is `tb-captions`' job.
//!
//! ```text
//!  SubRip / WebVTT files, tb_media Text packets ──► Cue (lines of styled spans, placement)
//!               (srt, vtt, markup, cue)                     │
//!                                                           ▼
//!                                         tb_captions: layout, Captioner
//! ```
//!
//! - [`srt`], [`vtt`], [`markup`]: parsers into [`Cue`]s (times in milliseconds,
//!   [`Millis`]); malformed input is reported per block, never a panic.
//! - [`cue`]: the model: [`Cue`], [`Line`], [`Span`] and their styles, and
//!   [`Cue::from_text_packet`] for a [`tb_media::CodecId::Text`] packet.
//! - [`stream`]: a text subtitle track inside an input ([`TextStream`]): its packets read as
//!   SubRip, WebVTT or ASS by what its extradata says.
#![forbid(unsafe_code)]

pub mod cue;
pub mod markup;
pub mod srt;
pub mod stream;
pub mod vtt;

pub use cue::{
    Align, Cue, CueStyle, Line, LinePos, Millis, Position, Rgba, Span, SpanStyle, Vertical,
};
pub use stream::{TextFormat, TextStream};
