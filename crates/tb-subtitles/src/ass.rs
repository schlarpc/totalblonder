//! Advanced SubStation Alpha (`.ass`) and SubStation Alpha (`.ssa`) input: whole scripts
//! ([`parse`]) and the events of an ASS track inside an input ([`Script::event`]).
//!
//! The references are the format's own documents, as the Aegisub manual and libass use them:
//! "Sub Station Alpha v4.00+ Script Format" (the specification that came with SubStation
//! Alpha, `ass-specs.doc`; cited below as *Spec* with its section names) for the sections,
//! the style fields and the events, and the Aegisub manual's "ASS Override Tags" page
//! (aegisub.org/docs/latest/ass_tags; *Tags*) for the override tags and the line breaks.
//!
//! **Read.**
//! - `[Script Info]` (*Spec* "Script Info"): `PlayResX`, `PlayResY` (the coordinates of
//!   `\pos` and of the margins; one missing is made from the other at 4:3, both missing are
//!   384 × 288, as libass does), `WrapStyle` (2: `\n` is a line break too).
//! - `[V4+ Styles]` and SSA's `[V4 Styles]` (*Spec* "Styles"), by their `Format:` line:
//!   `Name`, `PrimaryColour` (the text color, `&HAABBGGRR` with alpha 00 opaque, or a
//!   decimal number), `OutlineColour` (the box behind the text when `BorderStyle` is 3),
//!   `Italic`, `Underline` (-1 or any non-zero value is on), `Alignment` (numpad 1 to 9; in
//!   `[V4 Styles]` SSA's 1 to 3, +4 top, +8 middle), `MarginL`, `MarginR`, `MarginV`.
//! - `[Events]` (*Spec* "Events"), by their `Format:` line: `Dialogue` lines (`Start`, `End`
//!   as `H:MM:SS.cc`, `Style`, `MarginL`, `MarginR`, `MarginV` (0: the style's), `Effect`,
//!   `Text`, the last field, which may hold commas). `Comment` lines are skipped.
//! - In the text (*Tags*): `\N` a line break, `\n` a space (a line break with
//!   `WrapStyle: 2`), `\h` a non-breaking space; override blocks `{...}` with `\c` and `\1c`
//!   (the text color, `\c` alone the style's), `\i`, `\u` (`1` on, `0` off, nothing the
//!   style's), `\an` and SSA's `\a` (the alignment, the first in the event counts), `\pos(x,y)`
//!   (the alignment's point of the text at `x`, `y` of the script's resolution), `\r` and
//!   `\rStyle` (back to the event's style or to another). Text in braces that is no tag is a
//!   comment.
//!
//! **Onto the cue model** ([`crate::cue`]). Color, italics and underline go on the spans;
//! the alignment's row of the numpad is the cue's line (7 to 9 the top, 4 to 6 the middle
//! line, 1 to 3 the bottom, each moved in from the edge by `MarginV`), its column the lines'
//! alignment (left, center, right, held off the edges by `MarginL` and `MarginR`); `\pos`
//! places the alignment's point at `x / PlayResX` of the width and `y / PlayResY` of the
//! height. Bold is dropped as in every format (no counterpart in CEA-608 or CEA-708,
//! [`crate::cue::SpanStyle`]).
//!
//! **Dropped and counted** ([`Dropped`]): drawings (`\p1` and up to `\p0`, with their
//! commands), karaoke (`\k`, `\K`, `\kf`, `\ko`: the text stays, the timing goes), animation
//! (`\t(...)`, `\move(...)`, `\fad(...)`, `\fade(...)`, and an event's `Effect`). Dropped
//! without a count, because captions have no way to show them and the text is whole without
//! them: the font, its size, spacing, scaling and rotation, the outline, shadow and blur,
//! the secondary, outline and shadow colors, alpha, `\org`, `\clip`, `\q`, `\b`, `\s`, and
//! `Layer`.
//!
//! Nothing fails as a whole or panics; a line that cannot be read is reported with its line
//! number in [`crate::srt::Parsed::errors`].

use std::collections::HashMap;

#[cfg(test)]
use crate::cue::Millis;
use crate::cue::{Align, Cue, CueStyle, Line, LinePos, Position, Rgba, SpanStyle, Vertical};
use crate::srt::{ErrorKind, ParseError, Parsed, parse_timestamp, split_lines};

/// What was dropped from a script's events, counted per event that had it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Dropped {
    /// Drawings (`\p`).
    pub drawings: usize,
    /// Karaoke timing (`\k`, `\K`, `\kf`, `\ko`).
    pub karaoke: usize,
    /// Animation and effects (`\t`, `\move`, `\fad`, `\fade`, `Effect`).
    pub animations: usize,
}

impl Dropped {
    /// Nothing was dropped.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    fn add(&mut self, o: Self) {
        self.drawings += o.drawings;
        self.karaoke += o.karaoke;
        self.animations += o.animations;
    }
}

/// A style of `[V4+ Styles]` as far as the cues use it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Style {
    span: SpanStyle,
    /// Numpad alignment, 1 to 9.
    an: u8,
    margins: [i64; 3],
}

impl Default for Style {
    fn default() -> Self {
        Self {
            span: SpanStyle::default(),
            an: 2,
            margins: [10, 10, 10],
        }
    }
}

/// A script's header: its resolution and styles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Script {
    play_res: (i64, i64),
    wrap_newline: bool,
    styles: HashMap<String, Style>,
    /// The style of an event that names none the script has: `Default`, else the first.
    fallback: Style,
}

/// The sections a script has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
    Info,
    Styles { legacy: bool },
    Events,
    Other,
}

/// The default event `Format` (*Spec* "Events"); Matroska's events have `ReadOrder` first.
const EVENT_FORMAT: [&str; 10] = [
    "layer", "start", "end", "style", "name", "marginl", "marginr", "marginv", "effect", "text",
];
/// The fields of an event inside a Matroska block (Matroska codec mappings, `S_TEXT/ASS`).
const MKV_EVENT: [&str; 9] = [
    "readorder",
    "layer",
    "style",
    "name",
    "marginl",
    "marginr",
    "marginv",
    "effect",
    "text",
];
/// The default style `Format` of `[V4+ Styles]`.
const STYLE_FORMAT: [&str; 23] = [
    "name",
    "fontname",
    "fontsize",
    "primarycolour",
    "secondarycolour",
    "outlinecolour",
    "backcolour",
    "bold",
    "italic",
    "underline",
    "strikeout",
    "scalex",
    "scaley",
    "spacing",
    "angle",
    "borderstyle",
    "outline",
    "shadow",
    "alignment",
    "marginl",
    "marginr",
    "marginv",
    "encoding",
];

fn format_line(v: &str) -> Vec<String> {
    v.split(',')
        .map(|f| f.trim().to_ascii_lowercase())
        .collect()
}

/// `key: value` of a line, the key in lower case.
fn key_value(l: &str) -> Option<(String, &str)> {
    let (k, v) = l.split_once(':')?;
    Some((k.trim().to_ascii_lowercase(), v.trim_start()))
}

/// A color: `&HAABBGGRR` (or fewer digits, `&H` and `&` optional), or a decimal number (SSA).
fn color(v: &str) -> Option<Rgba> {
    let v = v.trim();
    let n = if let Some(h) = v
        .strip_prefix("&H")
        .or_else(|| v.strip_prefix("&h"))
        .or_else(|| v.strip_prefix('H'))
        .or_else(|| v.strip_prefix('h'))
    {
        u32::from_str_radix(h.trim_end_matches('&'), 16).ok()?
    } else {
        let d = v.parse::<i64>().ok()?;
        d as u32
    };
    let [r, g, b, a] = n.to_le_bytes();
    Some(Rgba {
        r,
        g,
        b,
        a: 255 - a,
    })
}

/// A color as a span carries it: opaque white is the service's default.
fn span_color(c: Rgba) -> Option<Rgba> {
    (c != Rgba::rgb(255, 255, 255)).then_some(c)
}

fn flag(v: &str) -> bool {
    v.trim().parse::<i64>().is_ok_and(|n| n != 0)
}

/// SSA's alignment (1 to 3 bottom, +4 top, +8 middle) as the numpad's.
fn legacy_an(a: i64) -> Option<u8> {
    match a {
        1..=3 => Some(a as u8),
        5..=7 => Some(a as u8 + 2),
        9..=11 => Some(a as u8 - 5),
        _ => None,
    }
}

impl Default for Script {
    fn default() -> Self {
        Self {
            play_res: (384, 288),
            wrap_newline: false,
            styles: HashMap::new(),
            fallback: Style::default(),
        }
    }
}

impl Script {
    /// The header of a script (`[Script Info]` and the styles; any `[Events]` are not read):
    /// what an ASS track's extradata holds.
    pub fn header(text: &str) -> Self {
        let mut errors = Vec::new();
        Self::read(text, &mut errors, &mut |_, _, _| {})
    }

    /// Reads the sections, calling `event(line_number, kind, fields_value)` for each event
    /// line with the event format.
    fn read(
        text: &str,
        errors: &mut Vec<ParseError>,
        event: &mut dyn FnMut(usize, &[String], &str),
    ) -> Self {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut s = Self::default();
        let (mut res_x, mut res_y) = (None, None);
        let mut section = Section::Other;
        let mut style_format: Vec<String> = STYLE_FORMAT.iter().map(|x| (*x).to_owned()).collect();
        let mut event_format: Vec<String> = EVENT_FORMAT.iter().map(|x| (*x).to_owned()).collect();
        let mut first_style: Option<Style> = None;
        for (i, raw) in split_lines(text).into_iter().enumerate() {
            let l = raw.trim();
            if l.is_empty() || l.starts_with(';') || l.starts_with("!:") {
                continue;
            }
            if l.starts_with('[') && l.ends_with(']') {
                let name = l[1..l.len() - 1].trim().to_ascii_lowercase();
                section = match name.as_str() {
                    "script info" => Section::Info,
                    "v4+ styles" => Section::Styles { legacy: false },
                    "v4 styles" => Section::Styles { legacy: true },
                    "events" => Section::Events,
                    _ => Section::Other,
                };
                continue;
            }
            let Some((k, v)) = key_value(l) else {
                if section != Section::Other {
                    errors.push(ParseError {
                        line: i + 1,
                        kind: ErrorKind::Stray,
                    });
                }
                continue;
            };
            match section {
                Section::Info => match k.as_str() {
                    "playresx" => res_x = v.trim().parse::<i64>().ok().filter(|x| *x > 0),
                    "playresy" => res_y = v.trim().parse::<i64>().ok().filter(|x| *x > 0),
                    "wrapstyle" => s.wrap_newline = v.trim() == "2",
                    _ => {}
                },
                Section::Styles { legacy } => match k.as_str() {
                    "format" => style_format = format_line(v),
                    "style" => match style(&style_format, v, legacy) {
                        Some((name, st)) => {
                            if first_style.is_none() {
                                first_style = Some(st.clone());
                            }
                            s.styles.insert(name, st);
                        }
                        None => errors.push(ParseError {
                            line: i + 1,
                            kind: ErrorKind::Event(format!("cannot read the style {l:?}")),
                        }),
                    },
                    _ => {}
                },
                Section::Events => match k.as_str() {
                    "format" => event_format = format_line(v),
                    "dialogue" => event(i + 1, &event_format, v),
                    _ => {}
                },
                Section::Other => {}
            }
        }
        s.play_res = match (res_x, res_y) {
            (Some(x), Some(y)) => (x, y),
            (Some(x), None) => (x, if x == 1280 { 1024 } else { x * 3 / 4 }),
            (None, Some(y)) => (if y == 1024 { 1280 } else { y * 4 / 3 }, y),
            (None, None) => (384, 288),
        };
        s.fallback = s
            .styles
            .get("default")
            .cloned()
            .or(first_style)
            .unwrap_or_default();
        s
    }

    fn style_of(&self, name: &str) -> &Style {
        let n = name.trim().trim_start_matches('*').to_ascii_lowercase();
        self.styles.get(&n).unwrap_or(&self.fallback)
    }

    /// The lines and placement of one event of an ASS track inside an input (Matroska's form:
    /// `ReadOrder, Layer, Style, Name, MarginL, MarginR, MarginV, Effect, Text`), and what was
    /// dropped from it. `None` when it has too few fields.
    pub fn event(&self, block: &str) -> Option<(Vec<Line>, CueStyle, Dropped)> {
        let f: Vec<String> = MKV_EVENT.iter().map(|x| (*x).to_owned()).collect();
        let v = by_format(&f, block)?;
        Some(self.text(&v))
    }

    /// An event's text, with its style and margins, onto the cue model.
    fn text(&self, v: &HashMap<String, String>) -> (Vec<Line>, CueStyle, Dropped) {
        let get = |k: &str| v.get(k).map_or("", String::as_str);
        let style = self.style_of(get("style"));
        let mut margins = style.margins;
        for (k, name) in ["marginl", "marginr", "marginv"].iter().enumerate() {
            if let Ok(m) = get(name).trim().parse::<i64>()
                && m != 0
            {
                margins[k] = m;
            }
        }
        let mut dropped = Dropped::default();
        if !get("effect").trim().is_empty() {
            dropped.animations += 1;
        }
        let mut st = TextState {
            script: self,
            event_style: style,
            span: style.span,
            an: None,
            pos: None,
            drawing: false,
            dropped: Dropped::default(),
        };
        let lines = st.lines(get("text"));
        let an = st.an.unwrap_or(style.an);
        let cue_style = self.placement(an, st.pos, margins);
        let mut seen = st.dropped;
        // (counted once per event)
        seen.drawings = seen.drawings.min(1);
        seen.karaoke = seen.karaoke.min(1);
        seen.animations = seen.animations.min(1);
        dropped.add(seen);
        dropped.animations = dropped.animations.min(1);
        (lines, cue_style, dropped)
    }

    /// The placement of an event with numpad alignment `an`, `\pos` and margins.
    fn placement(&self, an: u8, pos: Option<(i64, i64)>, m: [i64; 3]) -> CueStyle {
        let (w, h) = self.play_res;
        let permille = |v: i64, of: i64| (v.clamp(0, of) * 1000 / of) as u16;
        let align = match an % 3 {
            1 => Align::Left,
            0 => Align::Right,
            _ => Align::Center,
        };
        // the box's edge the line is at: top (Left), middle, bottom (Right)
        let edge = match an {
            7..=9 => Align::Left,
            4..=6 => Align::Center,
            _ => Align::Right,
        };
        if let Some((x, y)) = pos {
            return CueStyle {
                vertical: Vertical::At(LinePos::Percent {
                    permille: permille(y, h),
                    anchor: edge,
                }),
                align,
                position: Some(Position {
                    permille: permille(x, w),
                    anchor: align,
                }),
            };
        }
        let [ml, mr, mv] = m;
        let vertical = match an {
            7..=9 => Vertical::At(LinePos::Percent {
                permille: permille(mv, h),
                anchor: Align::Left,
            }),
            4..=6 => Vertical::At(LinePos::Percent {
                permille: 500,
                anchor: Align::Center,
            }),
            _ => Vertical::At(LinePos::Percent {
                permille: permille(h - mv, h),
                anchor: Align::Right,
            }),
        };
        let position = match align {
            Align::Left => Some(Position {
                permille: permille(ml, w),
                anchor: Align::Left,
            }),
            Align::Right => Some(Position {
                permille: permille(w - mr, w),
                anchor: Align::Right,
            }),
            Align::Center => (ml != mr).then(|| Position {
                permille: permille((ml + w - mr) / 2, w),
                anchor: Align::Center,
            }),
        };
        CueStyle {
            vertical,
            align,
            position,
        }
    }
}

/// The fields of an event or style line by `format`, keyed by lower-case field name.
fn by_format(format: &[String], v: &str) -> Option<HashMap<String, String>> {
    let parts: Vec<&str> = v.splitn(format.len(), ',').collect();
    if parts.len() < format.len() {
        return None;
    }
    Some(
        format
            .iter()
            .zip(parts)
            .map(|(k, p)| (k.clone(), p.to_owned()))
            .collect(),
    )
}

/// One `Style:` line: its name (lower case) and style.
fn style(format: &[String], v: &str, legacy: bool) -> Option<(String, Style)> {
    let f = by_format(format, v)?;
    let get = |k: &str| f.get(k).map(|s| s.trim());
    let name = get("name")?.trim_start_matches('*').to_ascii_lowercase();
    let mut st = Style::default();
    if let Some(c) = get("primarycolour").and_then(color) {
        st.span.color = span_color(c);
    }
    st.span.italic = get("italic").is_some_and(flag);
    st.span.underline = get("underline").is_some_and(flag);
    if get("borderstyle") == Some("3") {
        st.span.background = get("outlinecolour").and_then(color);
    }
    if let Some(a) = get("alignment").and_then(|a| a.parse::<i64>().ok()) {
        let an = if legacy {
            legacy_an(a)
        } else {
            u8::try_from(a).ok().filter(|a| (1..=9).contains(a))
        };
        if let Some(an) = an {
            st.an = an;
        }
    }
    for (k, n) in ["marginl", "marginr", "marginv"].iter().enumerate() {
        if let Some(m) = get(n).and_then(|m| m.parse::<i64>().ok()) {
            st.margins[k] = m.max(0);
        }
    }
    Some((name, st))
}

struct TextState<'a> {
    script: &'a Script,
    event_style: &'a Style,
    span: SpanStyle,
    an: Option<u8>,
    pos: Option<(i64, i64)>,
    drawing: bool,
    dropped: Dropped,
}

impl TextState<'_> {
    fn lines(&mut self, text: &str) -> Vec<Line> {
        let mut lines = vec![Line::default()];
        let mut buf = String::new();
        let mut rest = text;
        let flush = |lines: &mut Vec<Line>, buf: &mut String, span: SpanStyle, drawing: bool| {
            if !drawing && let Some(l) = lines.last_mut() {
                l.push(buf, span);
            }
            buf.clear();
        };
        while let Some(c) = rest.chars().next() {
            match c {
                '{' => match rest.find('}') {
                    Some(end) => {
                        flush(&mut lines, &mut buf, self.span, self.drawing);
                        self.block(&rest[1..end]);
                        rest = &rest[end + 1..];
                    }
                    None => {
                        buf.push('{');
                        rest = &rest[1..];
                    }
                },
                '\\' if rest.len() > 1 => {
                    let n = rest.as_bytes()[1];
                    match n {
                        b'N' => {
                            flush(&mut lines, &mut buf, self.span, self.drawing);
                            lines.push(Line::default());
                        }
                        b'n' if self.script.wrap_newline => {
                            flush(&mut lines, &mut buf, self.span, self.drawing);
                            lines.push(Line::default());
                        }
                        b'n' => buf.push(' '),
                        b'h' => buf.push('\u{a0}'),
                        _ => {
                            buf.push('\\');
                            rest = &rest[1..];
                            continue;
                        }
                    }
                    rest = &rest[2..];
                }
                c => {
                    if !c.is_control() {
                        buf.push(c);
                    }
                    rest = &rest[c.len_utf8()..];
                }
            }
        }
        flush(&mut lines, &mut buf, self.span, self.drawing);
        // trim the ends of each line, drop blank lines at the ends
        for l in &mut lines {
            if let Some(s) = l.spans.first_mut() {
                s.text = s.text.trim_start().to_owned();
            }
            if let Some(s) = l.spans.last_mut() {
                s.text = s.text.trim_end().to_owned();
            }
            l.spans.retain(|s| !s.text.is_empty());
        }
        while lines.first().is_some_and(Line::is_blank) {
            lines.remove(0);
        }
        while lines.last().is_some_and(Line::is_blank) {
            lines.pop();
        }
        lines
    }

    /// One override block's tags (*Tags*).
    fn block(&mut self, body: &str) {
        let mut rest = body;
        while let Some(k) = rest.find('\\') {
            rest = &rest[k + 1..];
            // the tag runs to the next backslash, unless it has parentheses
            let name_len = rest
                .find(|c: char| !c.is_ascii_alphabetic())
                .unwrap_or(rest.len());
            let after_name = &rest[name_len..];
            let (arg, used) = if after_name.trim_start().starts_with('(') {
                let open = rest.find('(').unwrap_or(name_len);
                let mut depth = 0;
                let mut close = rest.len();
                for (i, ch) in rest[open..].char_indices() {
                    match ch {
                        '(' => depth += 1,
                        ')' => {
                            depth -= 1;
                            if depth == 0 {
                                close = open + i;
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                (
                    rest.get(open + 1..close).unwrap_or(""),
                    (close + 1).min(rest.len()),
                )
            } else {
                let end = rest.find('\\').unwrap_or(rest.len());
                (&rest[name_len..end], end)
            };
            self.tag(
                &rest[..name_len],
                arg.trim(),
                after_name.trim_start().starts_with('('),
            );
            rest = &rest[used..];
        }
    }

    fn tag(&mut self, name: &str, arg: &str, parens: bool) {
        let es = self.event_style;
        match name {
            // `\1c` and `\c`: the name is read as letters, so `1c` comes as "" + "1c..."
            "c" => {
                self.span.color = if arg.is_empty() {
                    es.span.color
                } else {
                    color(arg).and_then(span_color)
                }
            }
            "" if arg.starts_with("1c") => {
                let v = &arg[2..];
                self.span.color = if v.trim().is_empty() {
                    es.span.color
                } else {
                    color(v).and_then(span_color)
                };
            }
            "i" => {
                self.span.italic = if arg.is_empty() {
                    es.span.italic
                } else {
                    flag(arg)
                }
            }
            "u" => {
                self.span.underline = if arg.is_empty() {
                    es.span.underline
                } else {
                    flag(arg)
                }
            }
            "an" => {
                if self.an.is_none()
                    && let Some(n) = arg.parse::<u8>().ok().filter(|n| (1..=9).contains(n))
                {
                    self.an = Some(n);
                }
            }
            "a" => {
                if self.an.is_none()
                    && let Some(n) = arg.parse::<i64>().ok().and_then(legacy_an)
                {
                    self.an = Some(n);
                }
            }
            "pos" if parens => {
                if self.pos.is_none() {
                    let xy: Vec<f64> = arg
                        .split(',')
                        .filter_map(|v| v.trim().parse::<f64>().ok())
                        .collect();
                    if let [x, y] = xy[..] {
                        self.pos = Some((x.round() as i64, y.round() as i64));
                    }
                }
            }
            "r" => {
                let to = if arg.is_empty() {
                    es
                } else {
                    self.script.style_of(arg)
                };
                self.span = to.span;
            }
            "p" => {
                let n = arg.parse::<i64>().unwrap_or(0);
                self.drawing = n > 0;
                if n > 0 {
                    self.dropped.drawings += 1;
                }
            }
            "k" | "K" | "kf" | "ko" => self.dropped.karaoke += 1,
            "t" | "move" | "fad" | "fade" => self.dropped.animations += 1,
            _ => {}
        }
    }
}

/// Parses an ASS or SSA script (see the module documentation).
pub fn parse(text: &str) -> Parsed {
    let mut out = Parsed::default();
    let mut events: Vec<(usize, HashMap<String, String>)> = Vec::new();
    let mut errors = Vec::new();
    let mut short = Vec::new();
    let script = Script::read(
        text,
        &mut errors,
        &mut |line, format, v| match by_format(format, v) {
            Some(f) => events.push((line, f)),
            None => short.push(ParseError {
                line,
                kind: ErrorKind::Event(format!("an event with fewer than {} fields", format.len())),
            }),
        },
    );
    errors.extend(short);
    for (line, f) in events {
        let t = |k: &str| f.get(k).map(|s| s.trim()).and_then(parse_timestamp);
        let (Some(start), Some(end)) = (t("start"), t("end")) else {
            errors.push(ParseError {
                line,
                kind: ErrorKind::Timing(format!(
                    "{} --> {}",
                    f.get("start").map_or("", String::as_str).trim(),
                    f.get("end").map_or("", String::as_str).trim()
                )),
            });
            continue;
        };
        if end <= start {
            errors.push(ParseError {
                line,
                kind: ErrorKind::Order { start, end },
            });
            continue;
        }
        let (lines, style, dropped) = script.text(&f);
        out.dropped.add(dropped);
        if lines.iter().all(Line::is_blank) {
            continue;
        }
        out.cues.push(Cue {
            start,
            end,
            lines,
            style,
        });
    }
    errors.sort_by_key(|e| e.line);
    out.errors = errors;
    out
}

/// The script's time of a cue, for tests.
#[cfg(test)]
fn ms(t: &str) -> Millis {
    parse_timestamp(t).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The example script of the specification (*Spec* "Example script"), trimmed to its
    /// first styles and events.
    const SPEC: &str = "[Script Info]
; This is a Sub Station Alpha v4 script.
Title: Neon Genesis Evangelion - Episode 26 (neutral Spanish)
ScriptType: v4.00+
PlayResY: 600
PlayDepth: 0
Timer: 100,0000

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: DefaultVCD, Arial,28,&H00B4FCFC,&H00B4FCFC,&H00000008,&H80000008,-1,0,0,0,100,100,0.00,0.00,1,1.00,2.00,2,30,30,30,0
Style: Sign,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H80000000,0,-1,-1,0,100,100,0,0,3,2,0,8,20,20,60,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.18,0:00:06.85,DefaultVCD, NTP,0000,0000,0000,,{\\pos(400,570)}Like an angel with pity on nobody
Dialogue: 0,0:00:07.00,0:00:09.50,Sign,,0,0,0,,The second line\\Nis here
Comment: 0,0:00:10.00,0:00:12.00,Sign,,0,0,0,,not shown
Dialogue: 0,0:00:10.00,0:00:12.00,DefaultVCD,,0,0,0,,{\\c&H00FF00&\\i1}green{\\r} plain {\\u1}under
Dialogue: 0,0:00:13.00,0:00:14.00,DefaultVCD,,0,0,0,,{\\an7}top{\\an3} left
Dialogue: 0,0:00:15.00,0:00:16.00,DefaultVCD,,0,0,0,Scroll up;10;20,{\\p1}m 0 0 l 100 0 100 100{\\p0}{\\k20}Ka{\\kf30}ra{\\t(0,500,\\c&HFF&)}oke{\\move(1,2,3,4)}
Dialogue: 0,0:00:17.00,bad,DefaultVCD,,0,0,0,,broken
Dialogue: 0,0:00:18.00,0:00:17.00,DefaultVCD,,0,0,0,,backwards
Dialogue: 0,0:00:19.00
";

    #[test]
    fn the_spec_example() {
        let p = parse(SPEC);
        assert_eq!(p.cues.len(), 5, "{:?}", p.errors);
        // PlayResY 600 alone: PlayResX 800
        let c = &p.cues[0];
        assert_eq!((c.start, c.end), (ms("0:00:01.18"), ms("0:00:06.85")));
        assert_eq!(c.text(), "Like an angel with pity on nobody");
        // &H00B4FCFC: blue B4, green FC, red FC
        assert_eq!(
            c.lines[0].spans[0].style.color,
            Some(Rgba::rgb(0xFC, 0xFC, 0xB4))
        );
        // bold is dropped; \pos(400,570) of 800 x 600, alignment 2: the bottom center there
        assert_eq!(
            c.style,
            CueStyle {
                vertical: Vertical::At(LinePos::Percent {
                    permille: 950,
                    anchor: Align::Right
                }),
                align: Align::Center,
                position: Some(Position {
                    permille: 500,
                    anchor: Align::Center
                }),
            }
        );
        // the Sign style: italic, underline, top center 60 px down, a box in OutlineColour
        let c = &p.cues[1];
        assert_eq!(c.lines.len(), 2);
        let s = c.lines[0].spans[0].style;
        assert!(s.italic && s.underline);
        assert_eq!(s.color, None);
        assert_eq!(s.background, Some(Rgba::rgb(0, 0, 0)));
        assert_eq!(
            c.style.vertical,
            Vertical::At(LinePos::Percent {
                permille: 100,
                anchor: Align::Left
            })
        );
        // overrides, and \r back to the style
        let c = &p.cues[2];
        let sp = &c.lines[0].spans;
        assert_eq!(sp[0].text, "green");
        assert_eq!(sp[0].style.color, Some(Rgba::rgb(0, 0xFF, 0)));
        assert!(sp[0].style.italic);
        assert_eq!(sp[1].text, " plain ");
        assert!(!sp[1].style.italic);
        assert!(sp[2].style.underline);
        // the first \an counts; left aligned, 30 px of 800 from the edge
        let c = &p.cues[3];
        assert_eq!(c.text(), "top left");
        assert_eq!(c.style.align, Align::Left);
        assert_eq!(
            c.style.position,
            Some(Position {
                permille: 37,
                anchor: Align::Left
            })
        );
        // drawing, karaoke, animation and the effect dropped, the text kept
        assert_eq!(p.cues[4].text(), "Karaoke");
        assert_eq!(
            p.dropped,
            Dropped {
                drawings: 1,
                karaoke: 1,
                animations: 1
            }
        );
        // the bad events, by line
        let kinds: Vec<(usize, &ErrorKind)> = p.errors.iter().map(|e| (e.line, &e.kind)).collect();
        assert_eq!(kinds.len(), 3, "{kinds:?}");
        assert!(matches!(kinds[0], (22, ErrorKind::Timing(_))), "{kinds:?}");
        assert!(matches!(kinds[1], (23, ErrorKind::Order { .. })));
        assert!(matches!(kinds[2], (24, ErrorKind::Event(_))));
    }

    #[test]
    fn ssa_styles_and_legacy_alignment() {
        let ssa = "[Script Info]\nScriptType: v4.00\nPlayResX: 640\nPlayResY: 480\n\n\
            [V4 Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, TertiaryColour, BackColour, Bold, Italic, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, AlphaLevel, Encoding\n\
            Style: Default,Arial,20,65535,255,0,0,0,1,1,2,0,6,10,10,10,0,0\n\n\
            [Events]\nFormat: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
            Dialogue: Marked=0,0:00:01.00,0:00:02.00,Default,,0000,0000,0000,,yellow top\\nsame line {\\a1}x\n";
        let p = parse(ssa);
        assert_eq!(p.errors, vec![]);
        let c = &p.cues[0];
        // 65535 = 0x0000FFFF: red FF, green FF: yellow
        assert_eq!(
            c.lines[0].spans[0].style.color,
            Some(Rgba::rgb(255, 255, 0))
        );
        assert!(c.lines[0].spans[0].style.italic);
        // SSA alignment 6: top center (the override \a1 comes after a style's: the first
        // override counts, and the style's is no override)
        assert_eq!(c.style.align, Align::Left);
        assert_eq!(c.lines.len(), 1);
        assert_eq!(c.text(), "yellow top same line x");
    }

    #[test]
    fn matroska_events() {
        let s = Script::header(
            "[Script Info]\nPlayResX: 640\nPlayResY: 360\n\n[V4+ Styles]\n\
             Format: Name, PrimaryColour, Italic, Alignment, MarginL, MarginR, MarginV\n\
             Style: Default,&H0000FFFF,0,2,20,20,20\nStyle: Top,&H00FFFFFF,-1,8,20,20,20\n",
        );
        let (l, st, d) = s
            .event("3,0,Top,,0,0,0,,{\\pos(480,180)}right of {\\fad(10,10)}center\\h!")
            .unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].text(), "right of center\u{a0}!");
        assert!(l[0].spans[0].style.italic);
        assert_eq!(l[0].spans[0].style.color, None);
        assert_eq!(
            st.position,
            Some(Position {
                permille: 750,
                anchor: Align::Center
            })
        );
        assert_eq!(
            st.vertical,
            Vertical::At(LinePos::Percent {
                permille: 500,
                anchor: Align::Left
            })
        );
        assert_eq!(d.animations, 1);
        // an unknown style takes Default; too few fields is no event
        let (l, _, _) = s.event("1,0,Nope,,0,0,0,,x").unwrap();
        assert_eq!(l[0].spans[0].style.color, Some(Rgba::rgb(255, 255, 0)));
        assert!(s.event("1,0,Default").is_none());
    }

    #[test]
    fn never_panics() {
        let mut x = 0x2545_F491u32;
        let base = SPEC.as_bytes().to_vec();
        for _ in 0..3000 {
            let mut b = base.clone();
            for _ in 0..6 {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                let k = (x as usize) % b.len();
                b[k] = b"{}\\(),:&H0123456789aknp\nN"[(x >> 8) as usize % 25];
            }
            let s = String::from_utf8_lossy(&b);
            let _ = parse(&s);
            let _ = Script::header(&s).event(&s);
        }
    }
}
