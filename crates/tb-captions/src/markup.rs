//! The inline markup of a cue's text: SubRip's HTML-like tags and `{\...}` overrides, WebVTT's
//! cue text tags, classes and `::cue` style sheets, and character references.
//!
//! **Styles.** `<i>` sets italics, `<u>` underline; `<font color=...>` (SubRip) the text color;
//! a WebVTT class sets what the default classes and the file's style sheet give it: the
//! colors `white lime cyan red yellow magenta blue black` and the backgrounds `bg_white` to
//! `bg_black` (W3C WebVTT §5.1, §5.2), and every `::cue(...)` rule of a `STYLE` block whose
//! selector is a tag, classes, or both (`::cue(.yellow)`, `::cue(v.loud)`, `::cue(b)`):
//! `color`, `background-color` (or a `background` that is a color), `font-style` and
//! `text-decoration` (underline). The plain `::cue` rule is the whole cue's. Tags nest; an
//! unclosed tag runs to the end of the cue, as players do; a closing tag ends the innermost
//! open tag of its name only. Later rules win over earlier ones (specificity is not
//! weighed). Bold has no code in either service ([`crate::cue::SpanStyle`]): `<b>` keeps its
//! text, styled only by the rules that name it. `<v>`, `<lang>`, `<ruby>` and timestamp tags
//! keep their text; `<rt>` (ruby annotations) is dropped with its text, a caption row has no
//! room for it. Selectors with attributes, pseudo-classes or combinators are not read.
//!
//! **SubRip overrides** (the ASS tags such files carry): `{\anN}` gives the placement (7 to
//! 9 top, 4 to 6 the middle line, 1 to 3 bottom; 1/4/7 left, 3/6/9 right), `{\c&HBBGGRR&}`
//! and `{\1c...}` the text color (`{\c}` back to the default), `{\i1}` `{\i0}` `{\u1}` `{\u0}`
//! italics and underline, `{\r}` all of these back; other tags, `\pos` among them (its
//! coordinates are on a script resolution SubRip does not give), are removed.
//!
//! A `<` that does not start a tag closed on the same line is text. Character references:
//! `&amp; &lt; &gt; &quot; &apos; &nbsp;` and numeric ones; `&lrm; &rlm;` are removed; an
//! unknown reference is text.

use crate::cue::{Align, CueStyle, Line, LinePos, Rgba, SpanStyle, Vertical};

/// Which format's rules apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dialect {
    /// SubRip: `{\...}` overrides are interpreted.
    Srt,
    /// WebVTT.
    Vtt,
}

/// What a rule or a tag sets; `None` leaves the value as it is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Decl {
    /// Italics.
    pub italic: Option<bool>,
    /// Underline.
    pub underline: Option<bool>,
    /// Text color.
    pub color: Option<Rgba>,
    /// Background color.
    pub background: Option<Rgba>,
}

impl Decl {
    fn apply(&self, s: &mut SpanStyle) {
        if let Some(v) = self.italic {
            s.italic = v;
        }
        if let Some(v) = self.underline {
            s.underline = v;
        }
        if self.color.is_some() {
            s.color = self.color;
        }
        if self.background.is_some() {
            s.background = self.background;
        }
    }

    fn merge(&mut self, o: &Self) {
        self.italic = o.italic.or(self.italic);
        self.underline = o.underline.or(self.underline);
        self.color = o.color.or(self.color);
        self.background = o.background.or(self.background);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Rule {
    /// `None` with no classes: the plain `::cue`.
    tag: Option<String>,
    classes: Vec<String>,
    decl: Decl,
}

/// The `::cue` rules of a WebVTT file's `STYLE` blocks (W3C WebVTT §8.2.1).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StyleSheet {
    rules: Vec<Rule>,
}

impl StyleSheet {
    /// Adds the rules of a `STYLE` block's CSS; what it cannot read is skipped.
    pub fn add(&mut self, css: &str) {
        let css = strip_comments(css);
        let mut rest = css.as_str();
        while let Some(open) = rest.find('{') {
            let Some(close) = rest[open..].find('}').map(|c| open + c) else {
                break;
            };
            let decl = declarations(&rest[open + 1..close]);
            for sel in rest[..open].split(',') {
                if let Some((tag, classes)) = selector(sel.trim()) {
                    self.rules.push(Rule { tag, classes, decl });
                }
            }
            rest = &rest[close + 1..];
        }
    }

    /// The plain `::cue` rule: the style of the whole cue.
    fn root(&self) -> Decl {
        let mut d = Decl::default();
        for r in self
            .rules
            .iter()
            .filter(|r| r.tag.is_none() && r.classes.is_empty())
        {
            d.merge(&r.decl);
        }
        d
    }

    /// What an element of `tag` with `classes` gets from the default classes and the rules.
    fn element(&self, tag: &str, classes: &[String]) -> Decl {
        let mut d = Decl::default();
        for c in classes {
            if let Some(bg) = c.strip_prefix("bg_") {
                if let Some(x) = class_color(bg) {
                    d.background = Some(x);
                }
            } else if let Some(x) = class_color(c) {
                d.color = Some(x);
            }
        }
        for r in &self.rules {
            let plain = r.tag.is_none() && r.classes.is_empty();
            let tag_ok = r.tag.as_deref().is_none_or(|t| t == tag);
            let classes_ok = r.classes.iter().all(|c| classes.contains(c));
            if !plain && tag_ok && classes_ok {
                d.merge(&r.decl);
            }
        }
        d
    }
}

/// The default text color classes of W3C WebVTT §5.1 (and, with `bg_`, §5.2).
fn class_color(name: &str) -> Option<Rgba> {
    Some(match name {
        "white" => Rgba::rgb(255, 255, 255),
        "lime" => Rgba::rgb(0, 255, 0),
        "cyan" => Rgba::rgb(0, 255, 255),
        "red" => Rgba::rgb(255, 0, 0),
        "yellow" => Rgba::rgb(255, 255, 0),
        "magenta" => Rgba::rgb(255, 0, 255),
        "blue" => Rgba::rgb(0, 0, 255),
        "black" => Rgba::rgb(0, 0, 0),
        _ => return None,
    })
}

fn strip_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(a) = rest.find("/*") {
        out.push_str(&rest[..a]);
        match rest[a + 2..].find("*/") {
            Some(b) => rest = &rest[a + 2 + b + 2..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// `::cue`, `::cue(tag)`, `::cue(.a.b)`, `::cue(tag.a)`: the tag and the classes.
fn selector(sel: &str) -> Option<(Option<String>, Vec<String>)> {
    let rest = sel.strip_prefix("::cue")?.trim();
    if rest.is_empty() {
        return Some((None, Vec::new()));
    }
    let inner = rest.strip_prefix('(')?.strip_suffix(')')?.trim();
    let ok = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let mut parts = inner.split('.');
    let tag = parts.next().unwrap_or("");
    if !tag.chars().all(ok) {
        return None;
    }
    let classes: Vec<String> = parts.map(str::to_owned).collect();
    if classes.iter().any(|c| c.is_empty() || !c.chars().all(ok)) {
        return None;
    }
    let tag = (!tag.is_empty()).then(|| tag.to_ascii_lowercase());
    if tag.is_none() && classes.is_empty() {
        return None;
    }
    Some((tag, classes))
}

fn declarations(body: &str) -> Decl {
    let mut d = Decl::default();
    for item in body.split(';') {
        let Some((k, v)) = item.split_once(':') else {
            continue;
        };
        let (k, v) = (k.trim().to_ascii_lowercase(), v.trim().to_ascii_lowercase());
        let v = v.trim_end_matches("!important").trim();
        match k.as_str() {
            "color" => d.color = parse_color(v).or(d.color),
            "background-color" | "background" => d.background = parse_color(v).or(d.background),
            "font-style" => {
                d.italic = match v {
                    "italic" | "oblique" => Some(true),
                    "normal" => Some(false),
                    _ => d.italic,
                }
            }
            "text-decoration" | "text-decoration-line" => {
                if v.split_whitespace().any(|w| w == "underline") {
                    d.underline = Some(true);
                } else if v == "none" {
                    d.underline = Some(false);
                }
            }
            _ => {}
        }
    }
    d
}

/// A CSS color: `#rgb`, `#rgba`, `#rrggbb`, `#rrggbbaa`, `rgb()`, `rgba()`, `transparent`,
/// or a name of CSS Color Level 4's basic set and a few common others.
pub fn parse_color(v: &str) -> Option<Rgba> {
    let v = v.trim().to_ascii_lowercase();
    if let Some(h) = v.strip_prefix('#') {
        let nib = |i: usize| u8::from_str_radix(h.get(i..i + 1)?, 16).ok();
        let byte = |i: usize| u8::from_str_radix(h.get(i..i + 2)?, 16).ok();
        return match h.len() {
            3 | 4 => Some(Rgba {
                r: nib(0)? * 17,
                g: nib(1)? * 17,
                b: nib(2)? * 17,
                a: if h.len() == 4 { nib(3)? * 17 } else { 255 },
            }),
            6 | 8 => Some(Rgba {
                r: byte(0)?,
                g: byte(2)?,
                b: byte(4)?,
                a: if h.len() == 8 { byte(6)? } else { 255 },
            }),
            _ => None,
        };
    }
    if let Some(args) = v
        .strip_prefix("rgba(")
        .or_else(|| v.strip_prefix("rgb("))
        .and_then(|r| r.strip_suffix(')'))
    {
        let parts: Vec<&str> = args
            .split([',', ' ', '/'])
            .filter(|p| !p.is_empty())
            .collect();
        let chan = |p: &str| -> Option<u8> {
            match p.strip_suffix('%') {
                Some(q) => Some((q.parse::<f64>().ok()?.clamp(0.0, 100.0) * 2.55).round() as u8),
                None => Some(p.parse::<f64>().ok()?.clamp(0.0, 255.0).round() as u8),
            }
        };
        let alpha = |p: &str| -> Option<u8> {
            match p.strip_suffix('%') {
                Some(q) => Some((q.parse::<f64>().ok()?.clamp(0.0, 100.0) * 2.55).round() as u8),
                None => Some((p.parse::<f64>().ok()?.clamp(0.0, 1.0) * 255.0).round() as u8),
            }
        };
        return match parts.as_slice() {
            [r, g, b] => Some(Rgba::rgb(chan(r)?, chan(g)?, chan(b)?)),
            [r, g, b, a] => Some(Rgba {
                r: chan(r)?,
                g: chan(g)?,
                b: chan(b)?,
                a: alpha(a)?,
            }),
            _ => None,
        };
    }
    Some(match v.as_str() {
        "transparent" => Rgba {
            r: 0,
            g: 0,
            b: 0,
            a: 0,
        },
        "black" => Rgba::rgb(0, 0, 0),
        "silver" => Rgba::rgb(192, 192, 192),
        "gray" | "grey" => Rgba::rgb(128, 128, 128),
        "white" => Rgba::rgb(255, 255, 255),
        "maroon" => Rgba::rgb(128, 0, 0),
        "red" => Rgba::rgb(255, 0, 0),
        "purple" => Rgba::rgb(128, 0, 128),
        "fuchsia" | "magenta" => Rgba::rgb(255, 0, 255),
        "green" => Rgba::rgb(0, 128, 0),
        "lime" => Rgba::rgb(0, 255, 0),
        "olive" => Rgba::rgb(128, 128, 0),
        "yellow" => Rgba::rgb(255, 255, 0),
        "navy" => Rgba::rgb(0, 0, 128),
        "blue" => Rgba::rgb(0, 0, 255),
        "teal" => Rgba::rgb(0, 128, 128),
        "aqua" | "cyan" => Rgba::rgb(0, 255, 255),
        "orange" => Rgba::rgb(255, 165, 0),
        "gold" => Rgba::rgb(255, 215, 0),
        "pink" => Rgba::rgb(255, 192, 203),
        "brown" => Rgba::rgb(165, 42, 42),
        "violet" => Rgba::rgb(238, 130, 238),
        "darkgray" | "darkgrey" => Rgba::rgb(169, 169, 169),
        "lightgray" | "lightgrey" => Rgba::rgb(211, 211, 211),
        _ => return None,
    })
}

/// Lines and placement hints of a cue payload (lines separated by `\n`, `\r\n` or `\r`), with
/// no style sheet. Leading and trailing blank lines are removed; white space at the ends of
/// each line is trimmed.
pub fn parse_payload(text: &str, dialect: Dialect) -> (Vec<Line>, CueStyle) {
    parse_payload_with(text, dialect, &StyleSheet::default())
}

/// [`parse_payload`] with a WebVTT file's style sheet.
pub fn parse_payload_with(
    text: &str,
    dialect: Dialect,
    sheet: &StyleSheet,
) -> (Vec<Line>, CueStyle) {
    let mut style = CueStyle::default();
    let mut st = State {
        root: sheet.root(),
        ..State::default()
    };
    let mut lines = Vec::new();
    for raw in text.split('\n') {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        for raw in raw.split('\r') {
            lines.push(parse_line(raw, dialect, sheet, &mut st, &mut style));
        }
    }
    while lines.first().is_some_and(Line::is_blank) {
        lines.remove(0);
    }
    while lines.last().is_some_and(Line::is_blank) {
        lines.pop();
    }
    (lines, style)
}

/// An open tag.
#[derive(Clone, Debug)]
struct Frame {
    name: String,
    decl: Decl,
    hidden: bool,
}

#[derive(Default)]
struct State {
    root: Decl,
    open: Vec<Frame>,
    /// SubRip override tags in effect.
    ovr: Decl,
}

impl State {
    fn style(&self) -> SpanStyle {
        let mut s = SpanStyle::default();
        self.root.apply(&mut s);
        for f in &self.open {
            f.decl.apply(&mut s);
        }
        self.ovr.apply(&mut s);
        s
    }

    fn hidden(&self) -> bool {
        self.open.iter().any(|f| f.hidden)
    }
}

fn parse_line(
    raw: &str,
    dialect: Dialect,
    sheet: &StyleSheet,
    st: &mut State,
    style: &mut CueStyle,
) -> Line {
    let mut line = Line::default();
    let mut text = String::new();
    let mut rest = raw;
    let flush = |line: &mut Line, text: &mut String, st: &State| {
        if !st.hidden() {
            line.push(text, st.style());
        }
        text.clear();
    };
    while let Some(c) = rest.chars().next() {
        match c {
            '<' => {
                if let Some(end) = rest.find('>') {
                    let tag = &rest[1..end];
                    if is_tag(tag) {
                        flush(&mut line, &mut text, st);
                        apply_tag(tag, sheet, st);
                        rest = &rest[end + 1..];
                        continue;
                    }
                }
                text.push('<');
                rest = &rest[1..];
            }
            '{' if dialect == Dialect::Srt && rest.starts_with("{\\") => match rest.find('}') {
                Some(end) => {
                    flush(&mut line, &mut text, st);
                    apply_override(&rest[2..end], style, st);
                    rest = &rest[end + 1..];
                }
                None => {
                    text.push('{');
                    rest = &rest[1..];
                }
            },
            '&' => {
                let (s, n) = reference(rest);
                text.push_str(s);
                rest = &rest[n..];
            }
            '\t' => {
                text.push(' ');
                rest = &rest[1..];
            }
            c => {
                text.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    flush(&mut line, &mut text, st);
    trim_line(line)
}

/// A tag: a name of letters (possibly after `/`), or a WebVTT timestamp.
fn is_tag(tag: &str) -> bool {
    let t = tag.strip_prefix('/').unwrap_or(tag);
    let first = t.chars().next();
    match first {
        Some(c) if c.is_ascii_alphabetic() => true,
        Some(c) if c.is_ascii_digit() => t
            .chars()
            .all(|c| c.is_ascii_digit() || c == ':' || c == '.'),
        _ => false,
    }
}

fn apply_tag(tag: &str, sheet: &StyleSheet, st: &mut State) {
    let (close, t) = match tag.strip_prefix('/') {
        Some(t) => (true, t),
        None => (false, tag),
    };
    // the name ends at white space or a class dot
    let name: String = t
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) {
        // a timestamp
        return;
    }
    if close {
        if let Some(i) = st.open.iter().rposition(|f| f.name == name) {
            st.open.remove(i);
        }
        return;
    }
    let after = &t[name.len()..];
    let class_part = after
        .split_whitespace()
        .next()
        .filter(|p| p.starts_with('.'));
    let classes: Vec<String> = class_part
        .map(|p| {
            p.split('.')
                .filter(|c| !c.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut decl = match name.as_str() {
        "i" => Decl {
            italic: Some(true),
            ..Decl::default()
        },
        "u" => Decl {
            underline: Some(true),
            ..Decl::default()
        },
        "font" => Decl {
            color: attribute(after, "color").and_then(|c| parse_color(&c)),
            ..Decl::default()
        },
        _ => Decl::default(),
    };
    decl.merge(&sheet.element(&name, &classes));
    st.open.push(Frame {
        hidden: name == "rt",
        name,
        decl,
    });
}

/// The value of `name=value`, `name="value"` or `name='value'` in a tag's attributes.
fn attribute(attrs: &str, name: &str) -> Option<String> {
    let lower = attrs.to_ascii_lowercase();
    let mut from = 0;
    while let Some(i) = lower[from..].find(name).map(|i| from + i) {
        from = i + name.len();
        let before_ok = i == 0 || lower[..i].ends_with(|c: char| c.is_whitespace());
        let rest = attrs[from..].trim_start();
        let Some(v) = rest.strip_prefix('=') else {
            continue;
        };
        if !before_ok {
            continue;
        }
        let v = v.trim_start();
        return Some(match v.chars().next() {
            Some(q @ ('"' | '\'')) => v[1..].split(q).next().unwrap_or("").to_owned(),
            _ => v
                .split(|c: char| c.is_whitespace())
                .next()
                .unwrap_or("")
                .to_owned(),
        });
    }
    None
}

/// An ASS color `&HBBGGRR&` or `&HAABBGGRR&` (alpha 0 opaque).
fn ass_color(v: &str) -> Option<Rgba> {
    let h = v
        .trim()
        .trim_start_matches('&')
        .trim_start_matches(['H', 'h'])
        .trim_end_matches('&');
    let n = u32::from_str_radix(h, 16).ok()?;
    let [b0, b1, b2, b3] = n.to_le_bytes();
    Some(Rgba {
        r: b0,
        g: b1,
        b: b2,
        a: 255 - b3,
    })
}

fn apply_override(body: &str, style: &mut CueStyle, st: &mut State) {
    for part in body.split('\\') {
        let part = part.trim();
        if let Some(n) = part
            .strip_prefix("an")
            .and_then(|d| d.trim().parse::<u8>().ok())
            && (1..=9).contains(&n)
        {
            style.vertical = match n {
                7..=9 => Vertical::Top,
                4..=6 => Vertical::At(LinePos::Percent {
                    permille: 500,
                    anchor: Align::Center,
                }),
                _ => Vertical::Bottom,
            };
            style.align = match n % 3 {
                1 => Align::Left,
                0 => Align::Right,
                _ => Align::Center,
            };
        } else if let Some(v) = part
            .strip_prefix("1c")
            .or_else(|| part.strip_prefix('c'))
            .filter(|v| v.is_empty() || v.starts_with('&'))
        {
            st.ovr.color = ass_color(v);
        } else if let Some(v) = part.strip_prefix('i').filter(|v| *v == "0" || *v == "1") {
            st.ovr.italic = Some(v == "1");
        } else if let Some(v) = part.strip_prefix('u').filter(|v| *v == "0" || *v == "1") {
            st.ovr.underline = Some(v == "1");
        } else if part == "r" {
            st.ovr = Decl::default();
        }
    }
}

/// The text of a character reference at the start of `s` and the bytes it takes; `("&", 1)`
/// when it is not one.
fn reference(s: &str) -> (&'static str, usize) {
    const NAMED: [(&str, &str); 8] = [
        ("&amp;", "&"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&apos;", "'"),
        ("&nbsp;", "\u{a0}"),
        ("&lrm;", ""),
        ("&rlm;", ""),
    ];
    for (name, text) in NAMED {
        if s.get(..name.len())
            .is_some_and(|h| h.eq_ignore_ascii_case(name))
        {
            return (text, name.len());
        }
    }
    // numeric references are rare in captions; the common printable ones are mapped
    if let Some(end) = s.find(';').filter(|&e| e <= 10) {
        let body = &s[1..end];
        let n = if let Some(h) = body.strip_prefix("#x").or_else(|| body.strip_prefix("#X")) {
            u32::from_str_radix(h, 16).ok()
        } else {
            body.strip_prefix('#').and_then(|d| d.parse::<u32>().ok())
        };
        if let Some(t) = n.and_then(numeric) {
            return (t, end + 1);
        }
    }
    ("&", 1)
}

/// A static string for a numeric character reference of a character the encoders know.
fn numeric(n: u32) -> Option<&'static str> {
    // Every character of the CEA-608 and CEA-708 sets is in the Basic Multilingual Plane;
    // keep a small table rather than allocate.
    Some(match n {
        0x20..=0x7E => {
            const ASCII: &str = " !\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`abcdefghijklmnopqrstuvwxyz{|}~";
            let i = (n - 0x20) as usize;
            &ASCII[i..i + 1]
        }
        0xA0 => "\u{a0}",
        0x266A => "\u{266a}",
        0x2014 => "\u{2014}",
        0x2018 => "\u{2018}",
        0x2019 => "\u{2019}",
        0x201C => "\u{201c}",
        0x201D => "\u{201d}",
        0x2026 => "\u{2026}",
        _ => return None,
    })
}

fn trim_line(mut line: Line) -> Line {
    if let Some(first) = line.spans.first_mut() {
        let t = first.text.trim_start().to_owned();
        first.text = t;
    }
    if let Some(last) = line.spans.last_mut() {
        let t = last.text.trim_end().to_owned();
        last.text = t;
    }
    line.spans.retain(|s| !s.text.is_empty());
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    fn styled(l: &Line) -> Vec<(String, bool, bool)> {
        l.spans
            .iter()
            .map(|s| (s.text.clone(), s.style.italic, s.style.underline))
            .collect()
    }

    #[test]
    fn tags() {
        let (l, _) = parse_payload("A <i>b <u>c</u></i> d", Dialect::Srt);
        assert_eq!(
            styled(&l[0]),
            [
                ("A ".into(), false, false),
                ("b ".into(), true, false),
                ("c".into(), true, true),
                (" d".into(), false, false)
            ]
        );
        // unclosed italics run to the end of the cue, over line breaks
        let (l, _) = parse_payload("<i>one\ntwo", Dialect::Srt);
        assert!(l[1].spans[0].style.italic);
        // bold, font, classes and voices keep their text
        let (l, _) = parse_payload(
            "<b>B</b> <font color=\"red\">R</font> <c.yellow>Y</c> <v Bob>hi</v>",
            Dialect::Vtt,
        );
        assert_eq!(l[0].text(), "B R Y hi");
        // ruby text is dropped, timestamps are not text
        let (l, _) = parse_payload("<ruby>漢<rt>kan</rt></ruby> <00:01.500>x", Dialect::Vtt);
        assert_eq!(l[0].text(), "漢 x");
        // not tags
        let (l, _) = parse_payload("1 < 2 and 3 > 2, <3, a<", Dialect::Vtt);
        assert_eq!(l[0].text(), "1 < 2 and 3 > 2, <3, a<");
        // a closing tag never seen opened does not underflow
        let (l, _) = parse_payload("</i>x<i>y", Dialect::Srt);
        assert_eq!(
            styled(&l[0]),
            [("x".into(), false, false), ("y".into(), true, false)]
        );
    }

    #[test]
    fn references_and_overrides() {
        let (l, _) = parse_payload(
            "a &amp; b &lt;c&gt; &#9834; &#x2014; &bogus; &",
            Dialect::Vtt,
        );
        assert_eq!(l[0].text(), "a & b <c> \u{266a} \u{2014} &bogus; &");
        let (l, s) = parse_payload("{\\an8}Top line", Dialect::Srt);
        assert_eq!(l[0].text(), "Top line");
        assert_eq!(s.vertical, Vertical::Top);
        assert_eq!(s.align, Align::Center);
        let (_, s) = parse_payload("{\\an1}x", Dialect::Srt);
        assert_eq!((s.vertical, s.align), (Vertical::Bottom, Align::Left));
        let (l, s) = parse_payload("{\\pos(10,20)}{\\an9}x{", Dialect::Srt);
        assert_eq!((l[0].text(), s.align), ("x{".into(), Align::Right));
        // WebVTT does not know the overrides
        let (l, _) = parse_payload("{\\an8}x", Dialect::Vtt);
        assert_eq!(l[0].text(), "{\\an8}x");
    }

    #[test]
    fn colors() {
        let c = |v: &str| parse_color(v);
        assert_eq!(c("#f00"), Some(Rgba::rgb(255, 0, 0)));
        assert_eq!(
            c("#00FF0080"),
            Some(Rgba {
                r: 0,
                g: 255,
                b: 0,
                a: 128
            })
        );
        assert_eq!(c("rgb(1, 2, 3)"), Some(Rgba::rgb(1, 2, 3)));
        assert_eq!(
            c("rgba(0,0,255,0.5)"),
            Some(Rgba {
                r: 0,
                g: 0,
                b: 255,
                a: 128
            })
        );
        assert_eq!(c("Yellow"), Some(Rgba::rgb(255, 255, 0)));
        assert_eq!(c("transparent").map(|x| x.a), Some(0));
        assert_eq!(c("nonsense"), None);
        let color = |l: &Line, i: usize| l.spans[i].style.color;
        // SubRip <font color>, nested in italics, and closed
        let (l, _) = parse_payload("<i>a <font color=\"red\">b</font></i> c", Dialect::Srt);
        assert_eq!(l[0].spans.len(), 3);
        assert_eq!(color(&l[0], 1), Some(Rgba::rgb(255, 0, 0)));
        assert!(l[0].spans[1].style.italic);
        assert_eq!(color(&l[0], 2), None);
        let (l, _) = parse_payload("<font color=#00ff00 face=x>g</font>", Dialect::Srt);
        assert_eq!(color(&l[0], 0), Some(Rgba::rgb(0, 255, 0)));
        // WebVTT default classes, background classes, and a style sheet
        let mut sheet = StyleSheet::default();
        sheet.add(
            "/* c */ ::cue { color: white } ::cue(.loud), ::cue(b) { color: #ff0000; \
             text-decoration: underline } ::cue(v.whisper) { font-style: italic } \
             ::cue(v[voice=x]) { color: blue }",
        );
        let (l, _) = parse_payload_with(
            "<c.yellow.bg_blue>y</c> <c.loud>l</c> <b>b</b> <v.whisper Ann>w</v> n",
            Dialect::Vtt,
            &sheet,
        );
        let st: Vec<SpanStyle> = l[0].spans.iter().map(|s| s.style).collect();
        assert_eq!(st[0].color, Some(Rgba::rgb(255, 255, 0)));
        assert_eq!(st[0].background, Some(Rgba::rgb(0, 0, 255)));
        let loud = l[0].spans.iter().find(|s| s.text == "l").unwrap().style;
        assert_eq!(
            (loud.color, loud.underline),
            (Some(Rgba::rgb(255, 0, 0)), true)
        );
        let b = l[0].spans.iter().find(|s| s.text == "b").unwrap().style;
        assert_eq!(b, loud, "bold only as the rules give it");
        let w = l[0].spans.iter().find(|s| s.text == "w").unwrap().style;
        assert!(w.italic);
        assert_eq!(
            w.color,
            Some(Rgba::rgb(255, 255, 255)),
            "the plain ::cue rule"
        );
        // ASS overrides in SubRip
        let (l, s) = parse_payload("{\\an5}a{\\c&H0000FF&\\i1}b{\\r}c", Dialect::Srt);
        assert_eq!(
            s.vertical,
            Vertical::At(LinePos::Percent {
                permille: 500,
                anchor: Align::Center
            })
        );
        assert_eq!(l[0].spans[1].style.color, Some(Rgba::rgb(255, 0, 0)));
        assert!(l[0].spans[1].style.italic);
        assert_eq!(l[0].spans[2].style, SpanStyle::default());
    }

    #[test]
    fn lines() {
        let (l, _) = parse_payload("\r\n  one  \r\ntwo\rthree\n\n", Dialect::Srt);
        let t: Vec<String> = l.iter().map(Line::text).collect();
        assert_eq!(t, ["one", "two", "three"]);
        let (l, _) = parse_payload("", Dialect::Srt);
        assert!(l.is_empty());
        let (l, _) = parse_payload("a\tb", Dialect::Srt);
        assert_eq!(l[0].text(), "a b");
    }
}
