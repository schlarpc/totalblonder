//! A CEA-608 caption decoder for one channel: displayed and non-displayed memory, pop-on,
//! roll-up and paint-on styles, PACs, mid-row codes, tab offsets, special and extended
//! characters, backspace, the erase commands, and every display attribute of a cell. It is
//! written from CTA-608-E's receiver rules (C.7 PACs, C.10 style switching, C.12 acting on the
//! first of a redundant pair, C.13 the right margin, C.14 the default attributes; §6.4.2 the
//! extended characters' backspace; §6.2 the background and foreground attribute codes) and
//! the FCC's (47 CFR 79.101(h): the four attributes and their priorities). It reads our own
//! output back in tests, monitors a channel, and is what the browser player draws.
//!
//! **Attributes** ([`Attrs`]) are set by codes and kept by the cursor until a code changes
//! them or the row ends (79.101(h)(1)):
//! - a PAC sets the color (white for an indenting PAC, white italics for 0x4E/0x4F) and
//!   underline, italics as it says, flash off; it starts a row, so the background is the
//!   default again (§6.2 p.16: a background "shall remain in effect until the end of the
//!   row");
//! - a mid-row code is a space in its new attributes: a color turns italics off, italics keeps
//!   the color; both set underline from the last bit and turn flash off (79.101(h)(1)(ii),
//!   (iii));
//! - Flash On is a space with flash on, the rest kept (79.101(h)(1)(i), (iii));
//! - a background attribute code (Table 3) and BT set the background color and opacity, FA
//!   and FAU black characters (italics and flash off, underline from the last bit); each backs
//!   over the cell before it and shows there as a space in its attributes (§6.2 p.16, "an
//!   extended decoder shall also display the space, but upon receipt of the ... Code,
//!   backspace and then display a space");
//! - a transparent space (0x11 0x39) is a cell with nothing drawn, the attributes kept
//!   (79.101(h)(1)); a cell inside a row that nothing was written to is the same.
//!
//! Not modeled: C.7's rule that a character takes the attributes of a character already to
//! its left (for an indenting PAC into the middle of a row; this decoder keeps the PAC's),
//! smooth scrolling (C.3), Text mode and XDS.

use super::{AttrColor, Channel, Code, Field, MidRowAttr, Misc, OddByte, PacAttr, Pair};

/// The opacity of a cell's background (§6.2: opaque, the default, and the extended codes'
/// semi-transparent and transparent).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum BgOpacity {
    /// Opaque: the background box hides the picture.
    #[default]
    Opaque,
    /// Semi-transparent: the box and the picture mixed.
    SemiTransparent,
    /// Transparent: no box (BT, transparent spaces and cells never written).
    Transparent,
}

/// The display attributes of a cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Attrs {
    /// The character color: one of the seven of PACs and mid-row codes, or black (FA).
    pub fg: AttrColor,
    /// Italics.
    pub italic: bool,
    /// Underline (drawn in the character's color, 79.101(h)(2)).
    pub underline: bool,
    /// Flash: the character blinks "at least once per second" (79.101(h)(2)).
    pub flash: bool,
    /// The background color (black unless a background attribute code set another).
    pub bg: AttrColor,
    /// The background opacity.
    pub bg_opacity: BgOpacity,
}

impl Default for Attrs {
    /// "White, non-underlined, non-italicized, and non-flashing" (C.14) on opaque black.
    fn default() -> Self {
        Self {
            fg: AttrColor::White,
            italic: false,
            underline: false,
            flash: false,
            bg: AttrColor::Black,
            bg_opacity: BgOpacity::Opaque,
        }
    }
}

impl Attrs {
    /// A cell with nothing drawn: a transparent space, or a cell never written.
    pub const CLEAR: Self = Self {
        fg: AttrColor::White,
        italic: false,
        underline: false,
        flash: false,
        bg: AttrColor::Black,
        bg_opacity: BgOpacity::Transparent,
    };
}

/// A cell of caption memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    /// The character (a mid-row or attribute code shows as a space).
    pub ch: char,
    /// Its attributes.
    pub style: Attrs,
}

type Memory = [[Option<Cell>; 32]; 15];

/// The caption style in effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Pop-on: text goes to non-displayed memory until EOC.
    PopOn,
    /// Roll-up with this many rows.
    RollUp(u8),
    /// Paint-on: text goes to displayed memory.
    PaintOn,
    /// Text mode (TR, RTD): ignored.
    Text,
}

/// One displayed row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenRow {
    /// Row 1 to 15.
    pub row: u8,
    /// Column of the first cell that holds something.
    pub col: u8,
    /// The cells from there to the last one that holds something (empty cells inside are
    /// spaces with [`Attrs::CLEAR`]).
    pub cells: Vec<Cell>,
}

impl ScreenRow {
    /// The characters, trailing spaces removed.
    pub fn text(&self) -> String {
        let s: String = self.cells.iter().map(|c| c.ch).collect();
        s.trim_end().to_owned()
    }
}

/// A CEA-608 decoder of one channel.
#[derive(Clone, Debug)]
pub struct Decoder {
    ch: Channel,
    mode: Mode,
    mem: [Memory; 2],
    /// Index of the displayed memory in `mem`.
    shown: usize,
    row: u8,
    col: u8,
    base: u8,
    style: Attrs,
    last_code: Option<Pair>,
    ours: bool,
    /// Bytes with even parity seen (their pairs are dropped).
    pub parity_errors: u64,
    /// Control codes this decoder does not know (XDS, reserved).
    pub unknown: u64,
}

impl Decoder {
    /// A decoder of `ch` with empty memories.
    pub fn new(ch: Channel) -> Self {
        Self {
            ch,
            mode: Mode::PopOn,
            mem: [[[None; 32]; 15]; 2],
            shown: 0,
            row: 15,
            col: 0,
            base: 15,
            style: Attrs::default(),
            last_code: None,
            ours: !ch.second_data_channel(),
            parity_errors: 0,
            unknown: 0,
        }
    }

    /// The style in effect.
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Feeds the pair of this decoder's field in one frame (bytes as received). Returns
    /// whether the displayed memory changed.
    pub fn feed(&mut self, raw: [u8; 2]) -> bool {
        let Ok(pair) = Pair::check(raw) else {
            self.parity_errors += 1;
            self.last_code = None;
            return false;
        };
        let before = self.screen();
        self.step(pair);
        self.screen() != before
    }

    fn step(&mut self, pair: Pair) {
        if pair.is_null() {
            self.last_code = None;
            return;
        }
        let [a, b] = pair.values();
        if a < 0x10 {
            // XDS on field 2, or bytes that never belong on field 1 (D.2)
            self.last_code = None;
            if a != 0 {
                self.unknown += 1;
            }
            return;
        }
        if pair.is_control() {
            // the copy of the code before: ignored, and the next equal code acts (C.12)
            if self.last_code == Some(pair) {
                self.last_code = None;
                return;
            }
            self.last_code = Some(pair);
            let Some((dc2, code)) = Code::parse([a, b]) else {
                self.unknown += 1;
                return;
            };
            if let Code::Misc(_) = code {
                // field 2's miscellaneous codes are 0x15 / 0x1D (B.11.6)
                let field2_form = a & 0x01 == 1;
                if field2_form != (self.ch.field() == Field::Two) {
                    self.unknown += 1;
                }
            }
            self.ours = dc2 == self.ch.second_data_channel();
            if self.ours {
                self.code(code);
            }
            return;
        }
        self.last_code = None;
        if !self.ours || self.mode == Mode::Text {
            return;
        }
        for v in [a, b] {
            if v >= 0x20
                && let Some(c) = super::Char608::from_code([v, 0])
            {
                self.put(c.to_char());
            }
        }
    }

    fn target(&mut self) -> &mut Memory {
        let i = match self.mode {
            Mode::PopOn => 1 - self.shown,
            _ => self.shown,
        };
        &mut self.mem[i]
    }

    fn put(&mut self, ch: char) {
        let (r, c, style) = (usize::from(self.row - 1), usize::from(self.col), self.style);
        self.target()[r][c] = Some(Cell { ch, style });
        if self.col < 31 {
            self.col += 1;
        }
    }

    fn clear(m: &mut Memory) {
        *m = [[None; 32]; 15];
    }

    fn code(&mut self, code: Code) {
        match code {
            Code::Misc(m) => self.misc(m),
            Code::Pac {
                row,
                attr,
                underline,
            } => {
                let mut r = row.get();
                if let Mode::RollUp(n) = self.mode {
                    // a PAC moves the roll-up window to a new base row (C.7); a base row
                    // above the depth gives way to the depth (C.4)
                    r = r.max(n);
                    if r != self.base {
                        let shown = self.shown;
                        let old = self.mem[shown];
                        Self::clear(&mut self.mem[shown]);
                        for k in 0..n {
                            let (from, to) = (
                                i32::from(self.base) - i32::from(k),
                                i32::from(r) - i32::from(k),
                            );
                            if from >= 1 && to >= 1 {
                                self.mem[shown][(to - 1) as usize] = old[(from - 1) as usize];
                            }
                        }
                        self.base = r;
                    }
                }
                self.row = r;
                self.col = match attr {
                    PacAttr::Indent(n) => 4 * n,
                    _ => 0,
                };
                self.style = Attrs {
                    fg: match attr {
                        PacAttr::Color(c) => c.into(),
                        _ => AttrColor::White,
                    },
                    italic: attr == PacAttr::Italics,
                    underline,
                    ..Attrs::default()
                };
            }
            Code::MidRow { attr, underline } => {
                match attr {
                    MidRowAttr::Color(c) => {
                        self.style.fg = c.into();
                        self.style.italic = false;
                    }
                    MidRowAttr::Italics => self.style.italic = true,
                }
                self.style.underline = underline;
                self.style.flash = false;
                self.put(' ');
            }
            Code::Tab(n) => self.col = (self.col + n).min(31),
            Code::Background { color, semi } => {
                self.style.bg = color;
                self.style.bg_opacity = if semi {
                    BgOpacity::SemiTransparent
                } else {
                    BgOpacity::Opaque
                };
                self.attribute_space();
            }
            Code::BackgroundTransparent => {
                self.style.bg_opacity = BgOpacity::Transparent;
                self.attribute_space();
            }
            Code::ForegroundBlack { underline } => {
                self.style.fg = AttrColor::Black;
                self.style.italic = false;
                self.style.flash = false;
                self.style.underline = underline;
                self.attribute_space();
            }
            Code::Char(c) => {
                if self.mode == Mode::Text {
                    return;
                }
                if c == super::Char608::TRANSPARENT_SPACE {
                    let (r, k) = (usize::from(self.row - 1), usize::from(self.col));
                    self.target()[r][k] = Some(Cell {
                        ch: ' ',
                        style: Attrs::CLEAR,
                    });
                    if self.col < 31 {
                        self.col += 1;
                    }
                    return;
                }
                if c.is_extended() && self.col > 0 {
                    // the automatic backspace (§6.4.2)
                    self.col -= 1;
                    let (r, k) = (usize::from(self.row - 1), usize::from(self.col));
                    self.target()[r][k] = None;
                }
                self.put(c.to_char());
            }
        }
    }

    /// The space of a background or foreground attribute code: over the cell before the
    /// cursor (the code's automatic backspace, §6.2), in the attributes just set.
    fn attribute_space(&mut self) {
        if self.mode == Mode::Text {
            return;
        }
        self.col = self.col.saturating_sub(1);
        self.put(' ');
    }

    fn misc(&mut self, m: Misc) {
        match m {
            Misc::Rcl => self.mode = Mode::PopOn,
            Misc::Rdc => self.mode = Mode::PaintOn,
            Misc::Tr | Misc::Rtd => self.mode = Mode::Text,
            Misc::Ru2 | Misc::Ru3 | Misc::Ru4 => {
                let n = m as u8 - Misc::Ru2 as u8 + 2;
                if !matches!(self.mode, Mode::RollUp(_)) {
                    // C.10: pop-on or paint-on captions in either memory are erased
                    Self::clear(&mut self.mem[0]);
                    Self::clear(&mut self.mem[1]);
                    self.base = 15;
                }
                self.mode = Mode::RollUp(n);
                self.base = self.base.max(n);
                self.row = self.base;
                self.col = 0;
            }
            Misc::Edm => {
                let s = self.shown;
                Self::clear(&mut self.mem[s]);
            }
            Misc::Enm => {
                let s = 1 - self.shown;
                Self::clear(&mut self.mem[s]);
            }
            Misc::Eoc => {
                self.shown = 1 - self.shown;
                self.mode = Mode::PopOn;
            }
            Misc::Cr => {
                if let Mode::RollUp(n) = self.mode {
                    let s = self.shown;
                    let top = usize::from(self.base.saturating_sub(n));
                    let base = usize::from(self.base - 1);
                    for r in top..base {
                        self.mem[s][r] = self.mem[s][r + 1];
                    }
                    self.mem[s][base] = [None; 32];
                    // rows above the window are not part of a roll-up caption
                    if top > 0 {
                        self.mem[s][top - 1] = [None; 32];
                    }
                    self.row = self.base;
                    self.col = 0;
                    self.style = Attrs::default();
                }
            }
            Misc::Bs => {
                if self.col > 0 {
                    self.col -= 1;
                    let (r, c) = (usize::from(self.row - 1), usize::from(self.col));
                    self.target()[r][c] = None;
                }
            }
            Misc::Der => {
                let (r, c) = (usize::from(self.row - 1), usize::from(self.col));
                for k in c..32 {
                    self.target()[r][k] = None;
                }
            }
            Misc::Fon => {
                // a spacing attribute: a space, then flashing (79.101(h)(1)(i), (iii))
                if self.mode != Mode::Text {
                    self.style.flash = true;
                    self.put(' ');
                }
            }
        }
    }

    /// The displayed rows, top to bottom (rows with nothing in them are left out).
    pub fn screen(&self) -> Vec<ScreenRow> {
        let m = &self.mem[self.shown];
        let mut out = Vec::new();
        for (r, cells) in m.iter().enumerate() {
            let Some(first) = cells.iter().position(Option::is_some) else {
                continue;
            };
            let last = cells.iter().rposition(Option::is_some).unwrap_or(first);
            out.push(ScreenRow {
                row: r as u8 + 1,
                col: first as u8,
                cells: cells[first..=last]
                    .iter()
                    .map(|c| {
                        c.unwrap_or(Cell {
                            ch: ' ',
                            style: Attrs::CLEAR,
                        })
                    })
                    .collect(),
            });
        }
        out
    }

    /// The displayed text: the rows' texts joined with `\n`.
    pub fn text(&self) -> String {
        self.screen()
            .iter()
            .map(ScreenRow::text)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Whether a raw byte has odd parity (for counters on received data).
pub fn has_odd_parity(b: u8) -> bool {
    OddByte::check(b).is_ok()
}

#[cfg(test)]
mod tests {
    use super::super::{Char608, Color, Redundancy, Row, Units, push_row};
    use super::*;
    use tb_subtitles::cue::SpanStyle;

    fn feed_units(d: &mut Decoder, units: &[super::super::Unit]) {
        for u in units {
            for _ in 0..u.slots() {
                d.feed(u.pair().bytes());
            }
        }
    }

    #[test]
    fn pop_on_round_trip_with_every_character() {
        // every character of the repertoire, in rows of at most 31, with the styles
        let all: Vec<Char608> = Char608::all().collect();
        for (k, chunk) in all.chunks(28).enumerate() {
            let ch = [Channel::Cc1, Channel::Cc2, Channel::Cc3, Channel::Cc4][k % 4];
            let style = SpanStyle {
                italic: k % 2 == 1,
                underline: k % 3 == 1,
                ..SpanStyle::default()
            };
            let cells: Vec<_> = chunk.iter().map(|&c| (c, style)).collect();
            let mut u = Units::new(ch, ch.default_redundancy());
            u.code(Code::Misc(Misc::Rcl));
            u.code(Code::Misc(Misc::Enm));
            push_row(&mut u, Row::new(14).unwrap(), 2, &cells);
            let load = u.finish();
            let mut d = Decoder::new(ch);
            feed_units(&mut d, &load);
            assert_eq!(d.text(), "", "nothing shown before EOC");
            let mut u = Units::new(ch, ch.default_redundancy());
            u.code(Code::Misc(Misc::Eoc));
            feed_units(&mut d, &u.finish());
            let s = d.screen();
            assert_eq!(s.len(), 1);
            let want: String = chunk.iter().map(|c| c.to_char()).collect();
            let start = if style.italic { 1 } else { 0 };
            let got: String = s[0].cells[start..].iter().map(|c| c.ch).collect();
            assert_eq!(got, want, "chunk {k} on {ch:?}");
            assert_eq!(s[0].row, 14);
            assert_eq!(s[0].col + start as u8, 2);
            for c in &s[0].cells[start..] {
                assert_eq!(
                    c.style,
                    Attrs {
                        italic: style.italic,
                        underline: style.underline,
                        ..Attrs::default()
                    }
                );
            }
            assert_eq!(d.parity_errors, 0);
        }
    }

    /// Paint-on codes and characters on CC1, each code once (a null pair after it, so the
    /// next equal code is not taken for its copy); the row as displayed.
    fn paint(items: &[Result<Code, &str>]) -> Vec<Cell> {
        let mut d = Decoder::new(Channel::Cc1);
        let mut feed = |p: Pair| {
            d.feed(p.bytes());
            d.feed(Pair::NULL.bytes());
        };
        feed(Code::Misc(Misc::Rdc).pair(Channel::Cc1));
        for it in items {
            match it {
                Ok(c) => feed(c.pair(Channel::Cc1)),
                Err(t) => {
                    for ch in t.bytes() {
                        feed(Pair::new(ch, 0));
                    }
                }
            }
        }
        d.screen().into_iter().flat_map(|r| r.cells).collect()
    }

    /// The attributes of Tables 51 and 53 and of 47 CFR 79.101(h)(1): a PAC sets color,
    /// italics and underline (an indenting PAC white); a color mid-row code turns italics off,
    /// an italics one keeps the color; Flash On is a space and keeps the rest; any mid-row code
    /// turns flash off.
    #[test]
    fn pacs_mid_row_codes_and_flash() {
        let row = Row::new(5).unwrap();
        let pac = |attr, underline| Code::Pac {
            row,
            attr,
            underline,
        };
        let mrc = |attr, underline| Code::MidRow { attr, underline };
        let a = |fg: AttrColor, italic, underline, flash| Attrs {
            fg,
            italic,
            underline,
            flash,
            ..Attrs::default()
        };
        // every PAC attribute of Table 53
        for (attr, fg, italic) in Color::ALL
            .iter()
            .map(|&c| (PacAttr::Color(c), AttrColor::from(c), false))
            .chain([(PacAttr::Italics, AttrColor::White, true)])
            .chain((0..8).map(|n| (PacAttr::Indent(n), AttrColor::White, false)))
        {
            for underline in [false, true] {
                let cells = paint(&[Ok(pac(attr, underline)), Err("x")]);
                let x = cells.iter().find(|c| c.ch == 'x').unwrap();
                assert_eq!(x.style, a(fg, italic, underline, false), "{attr:?}");
            }
        }
        // every mid-row code of Table 51, after a red PAC and Flash On
        for (attr, fg, italic) in Color::ALL
            .iter()
            .map(|&c| (MidRowAttr::Color(c), AttrColor::from(c), false))
            .chain([(MidRowAttr::Italics, AttrColor::Red, true)])
        {
            for underline in [false, true] {
                let cells = paint(&[
                    Ok(pac(PacAttr::Color(Color::Red), false)),
                    Ok(Code::Misc(Misc::Fon)),
                    Err("f"),
                    Ok(mrc(attr, underline)),
                    Err("x"),
                ]);
                let t: String = cells.iter().map(|c| c.ch).collect();
                assert_eq!(t, " f x", "Flash On and the mid-row code are spaces");
                assert_eq!(cells[1].style, a(AttrColor::Red, false, false, true));
                assert_eq!(cells[3].style, a(fg, italic, underline, false), "{attr:?}");
                assert_eq!(cells[2].style, cells[3].style, "the code's space");
            }
        }
        // red, then italics with underline, then flash: "a red, italicized, underlined,
        // flashing character" (79.101(h)(1)(iv))
        let cells = paint(&[
            Ok(pac(PacAttr::Color(Color::Red), false)),
            Ok(mrc(MidRowAttr::Italics, true)),
            Ok(Code::Misc(Misc::Fon)),
            Err("x"),
        ]);
        assert_eq!(cells[2].style, a(AttrColor::Red, true, true, true));
    }

    /// Table 3 (§6.2): each background code backs over the space before it and shows a space
    /// in its color and opacity, kept to the end of the row and reset by the next PAC; BT is
    /// a transparent background; FA and FAU are black characters, italics and flash off; a
    /// transparent space draws nothing and changes no attribute.
    #[test]
    fn background_and_foreground_attribute_codes() {
        let pac = |r| Code::Pac {
            row: Row::new(r).unwrap(),
            attr: PacAttr::Color(Color::Green),
            underline: false,
        };
        for color in AttrColor::ALL {
            for semi in [false, true] {
                let cells = paint(&[
                    Ok(pac(3)),
                    Err("a "),
                    Ok(Code::Background { color, semi }),
                    Err("b"),
                    Ok(pac(4)),
                    Err("c"),
                ]);
                let t: String = cells.iter().map(|c| c.ch).collect();
                assert_eq!(t, "a bc", "one space for the standard space and the code");
                let want = if semi {
                    BgOpacity::SemiTransparent
                } else {
                    BgOpacity::Opaque
                };
                assert_eq!(
                    (cells[0].style.bg, cells[0].style.bg_opacity),
                    (AttrColor::Black, BgOpacity::Opaque)
                );
                for c in &cells[1..3] {
                    assert_eq!((c.style.bg, c.style.bg_opacity), (color, want), "{color:?}");
                    assert_eq!(c.style.fg, AttrColor::Green);
                }
                assert_eq!(
                    cells[3].style,
                    Attrs {
                        fg: AttrColor::Green,
                        ..Attrs::default()
                    },
                    "a new row"
                );
            }
        }
        let cells = paint(&[
            Ok(pac(3)),
            Ok(Code::MidRow {
                attr: MidRowAttr::Italics,
                underline: false,
            }),
            Ok(Code::Misc(Misc::Fon)),
            Err("a "),
            Ok(Code::BackgroundTransparent),
            Err(" "),
            Ok(Code::ForegroundBlack { underline: true }),
            Err("b"),
            Ok(Code::Char(Char608::TRANSPARENT_SPACE)),
            Err("c"),
        ]);
        let t: String = cells.iter().map(|c| c.ch).collect();
        assert_eq!(t, "  a  b c");
        assert_eq!(cells[3].style.bg_opacity, BgOpacity::Transparent);
        let black = Attrs {
            fg: AttrColor::Black,
            underline: true,
            bg_opacity: BgOpacity::Transparent,
            ..Attrs::default()
        };
        assert_eq!(
            cells[5].style, black,
            "FAU: black, underlined, italics and flash off"
        );
        assert_eq!(cells[6].style, Attrs::CLEAR, "the transparent space");
        assert_eq!(cells[7].style, black, "attributes not affected by it");
    }

    #[test]
    fn redundant_codes_act_once() {
        let mut d = Decoder::new(Channel::Cc1);
        let p = |c: Code| c.pair(Channel::Cc1).bytes();
        let cr = p(Code::Misc(Misc::Cr));
        d.feed(p(Code::Misc(Misc::Ru2)));
        d.feed(p(Code::Misc(Misc::Ru2)));
        d.feed(Pair::new(b'a', b'b').bytes());
        // three CRs to get two (§8.3, B.14)
        d.feed(cr);
        d.feed(cr);
        d.feed(cr);
        d.feed(Pair::new(b'c', b'd').bytes());
        assert_eq!(
            d.text(),
            "cd",
            "two CRs rolled 'ab' out of the two-row window"
        );
        // a null pair between equal codes makes both act
        let note = p(Code::Char(Char608::from_char('♪').unwrap()));
        d.feed(note);
        d.feed(note);
        d.feed(Pair::NULL.bytes());
        d.feed(note);
        d.feed(note);
        assert_eq!(d.text(), "cd♪♪");
        // parity errors are counted and dropped
        d.feed([0x00, 0x80]);
        assert_eq!(d.parity_errors, 1);
    }

    #[test]
    fn data_channels_and_fields_are_kept_apart() {
        let mut u = Units::new(Channel::Cc2, Redundancy::Doubled);
        u.code(Code::Misc(Misc::Rcl));
        push_row(
            &mut u,
            Row::BOTTOM,
            0,
            &[(Char608::from_char('x').unwrap(), SpanStyle::default())],
        );
        u.code(Code::Misc(Misc::Eoc));
        let units = u.finish();
        let mut d1 = Decoder::new(Channel::Cc1);
        let mut d2 = Decoder::new(Channel::Cc2);
        feed_units(&mut d1, &units);
        feed_units(&mut d2, &units);
        assert_eq!(d1.text(), "");
        assert_eq!(d2.text(), "x");
    }
}
