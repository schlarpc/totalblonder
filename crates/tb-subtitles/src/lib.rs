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
//! - [`srt`], [`vtt`], [`markup`], [`ass`]: parsers into [`Cue`]s (times in milliseconds,
//!   [`Millis`]); malformed input is reported per block or line, never a panic.
//! - [`parse`]: a subtitle file of any of the three formats, by its content.
//! - [`cue`]: the model: [`Cue`], [`Line`], [`Span`] and their styles, and
//!   [`Cue::from_text_packet`] for a [`tb_media::CodecId::Text`] packet.
//! - [`stream`]: a text subtitle track inside an input ([`TextStream`]): its packets read as
//!   SubRip, WebVTT or ASS by what its extradata says.
#![forbid(unsafe_code)]

pub mod ass;
pub mod cue;
pub mod markup;
pub mod srt;
pub mod stream;
pub mod vtt;

pub use cue::{
    Align, Cue, CueStyle, Line, LinePos, Millis, Position, Rgba, Span, SpanStyle, Vertical,
};
pub use stream::{TextFormat, TextStream};

/// Which subtitle format a file is, by its content: ASS or SSA when its first line that is
/// not blank is `[Script Info]`, WebVTT when it begins with `WEBVTT`, SubRip otherwise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// SubRip.
    SubRip,
    /// WebVTT.
    WebVtt,
    /// ASS or SSA.
    Ass,
}

impl Format {
    /// The format of a file that begins with `text`.
    pub fn sniff(text: &str) -> Self {
        let t = text.trim_start_matches('\u{feff}');
        if t.trim_start().starts_with("[Script Info]") {
            Self::Ass
        } else if t.starts_with("WEBVTT") {
            Self::WebVtt
        } else {
            Self::SubRip
        }
    }
}

/// Parses a subtitle file in the format its content says ([`Format::sniff`]).
pub fn parse(text: &str) -> srt::Parsed {
    match Format::sniff(text) {
        Format::SubRip => srt::parse(text),
        Format::WebVtt => vtt::parse(text),
        Format::Ass => ass::parse(text),
    }
}
