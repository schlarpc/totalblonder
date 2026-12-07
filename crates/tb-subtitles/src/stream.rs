//! The cues of a timed-text stream inside an input: [`tb_media::CodecId::Text`] packets,
//! read by the format the stream's extradata names.
//!
//! The container readers (`tb-container`, from Matroska's codec mappings and MP4's sample
//! entries) give every text subtitle track as `CodecId::Text`, one cue per packet, and say
//! which text it is by the extradata:
//!
//! - **empty**: SubRip cue text with its markup (Matroska `S_TEXT/UTF8`, MP4 `tx3g` turned into
//!   SubRip markup by the reader), as [`crate::cue::Cue::from_text_packet`] reads it;
//! - **`WEBVTT` first**: WebVTT cue text, styled by the header's `STYLE` blocks (Matroska
//!   `S_TEXT/WEBVTT`'s `CodecPrivate`, MP4 `wvtt`'s `vttC`);
//! - **`[Script Info]` first** (after a byte order mark or blank lines): an ASS or SSA
//!   script's header, each packet one event in Matroska's form (Matroska codec mappings,
//!   `S_TEXT/ASS`: `ReadOrder, Layer, Style, Name, MarginL, MarginR, MarginV, Effect, Text`).
//!
//! The packet's presentation time and duration are the cue's start and length.

use tb_media::{Packet, Rational};

use crate::cue::{Cue, Millis, PacketError};
use crate::markup::{Dialect, StyleSheet, parse_payload, parse_payload_with};

/// Which text a stream carries (see the module documentation).
#[derive(Clone, Debug)]
pub enum TextFormat {
    /// SubRip cue text.
    SubRip,
    /// WebVTT cue text, with the header's style sheet.
    WebVtt(StyleSheet),
    /// ASS / SSA events, read with the script's header (`crate::ass`).
    Ass(crate::ass::Script),
}

impl TextFormat {
    /// A short name for logs.
    pub fn name(&self) -> &'static str {
        match self {
            Self::SubRip => "SubRip",
            Self::WebVtt(_) => "WebVTT",
            Self::Ass(_) => "ASS",
        }
    }
}

/// A text stream's reader.
#[derive(Clone, Debug)]
pub struct TextStream {
    format: TextFormat,
    time_base: Rational,
}

impl TextStream {
    /// The reader of a stream with this extradata and time base.
    pub fn new(extradata: &[u8], time_base: Rational) -> Self {
        let head = String::from_utf8_lossy(extradata);
        let head = head.trim_start_matches('\u{feff}');
        let format = if head.trim_start().starts_with("[Script Info]") {
            TextFormat::Ass(crate::ass::Script::header(head))
        } else if head.starts_with("WEBVTT") {
            let mut sheet = StyleSheet::default();
            for block in head.split("\n\n").map(str::trim) {
                if let Some(css) = block.strip_prefix("STYLE") {
                    sheet.add(css);
                }
            }
            TextFormat::WebVtt(sheet)
        } else {
            TextFormat::SubRip
        };
        Self { format, time_base }
    }

    /// The format.
    pub fn format(&self) -> &TextFormat {
        &self.format
    }

    /// The cue of one packet.
    pub fn cue(&self, p: &Packet) -> Result<Cue, PacketError> {
        let pts = p.pts.ok_or(PacketError::NoPts)?;
        let dur = p.duration.ok_or(PacketError::NoDuration)?;
        let text = std::str::from_utf8(&p.data).map_err(|_| PacketError::NotUtf8)?;
        let start = Millis(self.time_base.rescale(pts, Rational::MILLIS));
        let end = Millis(
            self.time_base
                .rescale(pts.saturating_add(dur), Rational::MILLIS),
        );
        let (lines, style) = match &self.format {
            TextFormat::SubRip => parse_payload(text, Dialect::Srt),
            TextFormat::WebVtt(sheet) => parse_payload_with(text, Dialect::Vtt, sheet),
            TextFormat::Ass(script) => {
                let (lines, style, _dropped) = script.event(text).ok_or(PacketError::Event)?;
                (lines, style)
            }
        };
        Ok(Cue {
            start,
            end,
            lines,
            style,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cue::Vertical;
    use tb_media::StreamIndex;

    fn packet(text: &str, pts: i64, dur: i64) -> Packet {
        Packet {
            stream: StreamIndex(2),
            pts: Some(pts),
            dts: None,
            duration: Some(dur),
            keyframe: true,
            data: text.as_bytes().to_vec(),
        }
    }

    #[test]
    fn each_format_by_its_extradata() {
        // SubRip (Matroska S_TEXT/UTF8, MP4 tx3g as made by tb-container)
        let s = TextStream::new(b"", Rational::MILLIS);
        assert!(matches!(s.format(), TextFormat::SubRip));
        let c = s.cue(&packet("<i>Hi</i>\nthere", 1000, 1500)).unwrap();
        assert_eq!((c.start, c.end), (Millis(1000), Millis(2500)));
        assert_eq!(c.text(), "Hi\nthere");
        assert!(c.lines[0].spans[0].style.italic);
        // WebVTT, with the header's style sheet
        let s = TextStream::new(
            b"WEBVTT\n\nSTYLE\n::cue(.loud) { color: yellow }\n",
            Rational::MPEG_90K,
        );
        assert!(matches!(s.format(), TextFormat::WebVtt(_)));
        let c = s.cue(&packet("<c.loud>Hey</c>", 90_000, 45_000)).unwrap();
        assert_eq!((c.start, c.end), (Millis(1000), Millis(1500)));
        assert_eq!(
            c.lines[0].spans[0].style.color,
            Some(crate::cue::Rgba::rgb(255, 255, 0))
        );
        // ASS events in Matroska's form
        let s = TextStream::new(
            "\u{feff}[Script Info]\nPlayResX: 640\n".as_bytes(),
            Rational::MILLIS,
        );
        assert!(matches!(s.format(), TextFormat::Ass(_)));
        let c = s
            .cue(&packet(
                "0,0,Default,,0,0,0,,{\\an8}Two\\Nlines, with commas",
                0,
                10,
            ))
            .unwrap();
        assert_eq!(c.text(), "Two\nlines, with commas");
        // (`\an8`, 10 px of the 480 that PlayResX 640 implies from the top: the top row)
        assert_eq!(
            c.style.vertical,
            Vertical::At(crate::cue::LinePos::Percent {
                permille: 20,
                anchor: crate::cue::Align::Left
            })
        );
        assert_eq!(
            s.cue(&packet("0,0,Default", 0, 10)),
            Err(PacketError::Event)
        );
        // no time, no duration, not UTF-8
        let mut p = packet("x", 0, 1);
        p.pts = None;
        assert_eq!(s.cue(&p), Err(PacketError::NoPts));
        let mut p = packet("x", 0, 1);
        p.duration = None;
        assert_eq!(s.cue(&p), Err(PacketError::NoDuration));
        let mut p = packet("x", 0, 1);
        p.data = vec![0xFF];
        assert_eq!(s.cue(&p), Err(PacketError::NotUtf8));
    }
}
