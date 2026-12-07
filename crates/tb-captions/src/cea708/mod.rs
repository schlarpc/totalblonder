//! CEA-708 (CTA-708-E S-2023): the DTVCC coding layer (commands and character sets) and the
//! packet and service layers that carry it in `cc_data()`.
//!
//! Page numbers are the printed ones of CTA-708-E (PDF page = printed + 9).
//!
//! - Code sets (§7.1, p.27-38): C0 controls (ETX 0x03, BS 0x08, FF 0x0C, CR 0x0D, HCR 0x0E,
//!   EXT1 0x10), C1 caption commands 0x80 to 0x9F, G0 (ASCII with the music note at 0x7F), G1
//!   (ISO 8859-1 at 0xA0 to 0xFF), G2 and G3 after EXT1 ([`Char708`]).
//! - Commands (§8.10.5, p.63-83), each with its bit layout: [`Command`]. The command
//!   examples of the standard are tests below; where the prose of an example disagrees with
//!   its own bytes (SetPenAttributes, p.78: the bytes 0x4A 0xCA give pen size LARGE and font
//!   style 2 by the coding table, the prose says SMALL and 4), the coding table is followed.
//! - Services (§6, p.23-26) and caption channel packets (§5, p.21-22): [`packet`].
//!
//! Typed parameters: a [`ServiceNumber`] is 1 to 63, a [`WindowId`] 0 to 7, colors have two
//! bits per component, and every other field is an enum of its legal values, so a command
//! that this module encodes is well formed by construction.

pub mod decode;
pub mod packet;

/// A caption service number, 1 to 63 (§6.1: "Service #0 shall not be used").
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ServiceNumber(u8);

impl ServiceNumber {
    /// Service `n`, 1 to 63.
    pub const fn new(n: u8) -> Option<Self> {
        if n >= 1 && n <= 63 {
            Some(Self(n))
        } else {
            None
        }
    }
    /// Service 1, the primary caption service (§6.1).
    pub const PRIMARY: Self = Self(1);
    /// Service 2, the secondary language service (§6.1).
    pub const SECONDARY: Self = Self(2);
    /// Its number.
    pub const fn get(self) -> u8 {
        self.0
    }
}

/// A window identifier, 0 to 7 (§8.4.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WindowId(u8);

impl WindowId {
    /// Window `n`, 0 to 7.
    pub const fn new(n: u8) -> Option<Self> {
        if n <= 7 { Some(Self(n)) } else { None }
    }
    /// Window 0.
    pub const ZERO: Self = Self(0);
    /// Its number.
    pub const fn get(self) -> u8 {
        self.0
    }
    /// The window map with only this window.
    pub const fn map(self) -> WindowMap {
        WindowMap(1 << self.0)
    }
}

/// A set of windows: bit `n` for window `n` (§8.10.5.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct WindowMap(pub u8);

/// A color: two bits each of red, green and blue (§8.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Color(u8);

impl Color {
    /// `(r, g, b)`, each 0 to 3.
    pub const fn new(r: u8, g: u8, b: u8) -> Option<Self> {
        if r > 3 || g > 3 || b > 3 {
            return None;
        }
        Some(Self((r << 4) | (g << 2) | b))
    }
    /// (0, 0, 0).
    pub const BLACK: Self = Self(0);
    /// (2, 2, 2): the white of the predefined pen styles (Table 27).
    pub const WHITE: Self = Self(0x2A);
    /// The six bits.
    pub const fn bits(self) -> u8 {
        self.0
    }
    /// The color of six received bits (the two above them ignored).
    pub const fn from_bits(b: u8) -> Self {
        Self(b & 0x3F)
    }
    /// `(r, g, b)`, each 0 to 3.
    pub const fn rgb(self) -> (u8, u8, u8) {
        (self.0 >> 4, (self.0 >> 2) & 3, self.0 & 3)
    }
}

/// The value of a received field among an enum's legal values, in code order; `None` for a
/// reserved value.
fn pick<T: Copy>(all: &[T], v: u8) -> Option<T> {
    all.get(usize::from(v)).copied()
}

/// Opacity of fills and pens (§8.10.5.8, §8.10.5.10).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Opacity {
    /// Solid.
    Solid = 0,
    /// Flashing.
    Flash = 1,
    /// Translucent.
    Translucent = 2,
    /// Transparent.
    Transparent = 3,
}

impl Opacity {
    /// The opacity of two received bits.
    pub const fn from_bits(b: u8) -> Self {
        match b & 3 {
            0 => Self::Solid,
            1 => Self::Flash,
            2 => Self::Translucent,
            _ => Self::Transparent,
        }
    }
}

/// Anchor point of a window (§8.4.4, Figure 13).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Anchor {
    /// Upper left.
    TopLeft = 0,
    /// Upper center.
    TopCenter = 1,
    /// Upper right.
    TopRight = 2,
    /// Middle left.
    MiddleLeft = 3,
    /// Center.
    Center = 4,
    /// Middle right.
    MiddleRight = 5,
    /// Lower left.
    BottomLeft = 6,
    /// Lower center.
    BottomCenter = 7,
    /// Lower right.
    BottomRight = 8,
}

impl Anchor {
    /// The nine, in code order.
    pub const ALL: [Self; 9] = [
        Self::TopLeft,
        Self::TopCenter,
        Self::TopRight,
        Self::MiddleLeft,
        Self::Center,
        Self::MiddleRight,
        Self::BottomLeft,
        Self::BottomCenter,
        Self::BottomRight,
    ];
    /// The anchor point of a received value; 9 to 15 are not defined (Figure 13) and are
    /// taken as 8, the last one.
    pub fn from_bits(b: u8) -> Self {
        Self::ALL[usize::from(b.min(8))]
    }
}

/// Text justification (§8.10.5.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Justify {
    /// Left.
    Left = 0,
    /// Right.
    Right = 1,
    /// Center.
    Center = 2,
    /// Full.
    Full = 3,
}

impl Justify {
    /// The justification of two received bits.
    pub fn from_bits(b: u8) -> Self {
        [Self::Left, Self::Right, Self::Center, Self::Full][usize::from(b & 3)]
    }
}

/// Print and scroll directions (§8.10.5.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Direction {
    /// Left to right.
    LeftToRight = 0,
    /// Right to left.
    RightToLeft = 1,
    /// Top to bottom.
    TopToBottom = 2,
    /// Bottom to top.
    BottomToTop = 3,
}

impl Direction {
    /// The direction of two received bits.
    pub fn from_bits(b: u8) -> Self {
        [
            Self::LeftToRight,
            Self::RightToLeft,
            Self::TopToBottom,
            Self::BottomToTop,
        ][usize::from(b & 3)]
    }
    /// Left to right or right to left.
    pub const fn is_horizontal(self) -> bool {
        matches!(self, Self::LeftToRight | Self::RightToLeft)
    }
}

/// Display effect (§8.10.5.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Effect {
    /// Snap on and off.
    Snap = 0,
    /// Fade.
    Fade = 1,
    /// Wipe.
    Wipe = 2,
}

impl Effect {
    /// The effect of a received value; 3 is not defined (§8.10.5.8), taken as SNAP, which
    /// every decoder implements (§9.9.6).
    pub fn from_bits(b: u8) -> Self {
        pick(&[Self::Snap, Self::Fade, Self::Wipe], b).unwrap_or(Self::Snap)
    }
}

/// Border type (§8.10.5.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Border {
    /// None.
    None = 0,
    /// Raised.
    Raised = 1,
    /// Depressed.
    Depressed = 2,
    /// Uniform.
    Uniform = 3,
    /// Shadow left.
    ShadowLeft = 4,
    /// Shadow right.
    ShadowRight = 5,
}

impl Border {
    /// The border of a received value; 6 and 7 are not defined (§8.10.5.8), taken as NONE
    /// (§9.10: the minimum decoder draws only borderless windows).
    pub fn from_bits(b: u8) -> Self {
        pick(
            &[
                Self::None,
                Self::Raised,
                Self::Depressed,
                Self::Uniform,
                Self::ShadowLeft,
                Self::ShadowRight,
            ],
            b,
        )
        .unwrap_or(Self::None)
    }
}

/// Pen size (§8.10.5.9).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PenSize {
    /// Small.
    Small = 0,
    /// Standard.
    Standard = 1,
    /// Large.
    Large = 2,
}

impl PenSize {
    /// The size of a received value; 3 is not defined (§8.10.5.9), taken as STANDARD.
    pub fn from_bits(b: u8) -> Self {
        pick(&[Self::Small, Self::Standard, Self::Large], b).unwrap_or(Self::Standard)
    }
}

/// Character offset (§8.10.5.9).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Offset {
    /// Subscript.
    Subscript = 0,
    /// Normal.
    Normal = 1,
    /// Superscript.
    Superscript = 2,
}

impl Offset {
    /// The offset of a received value; 3 is not defined (§8.10.5.9), taken as NORMAL.
    pub fn from_bits(b: u8) -> Self {
        pick(&[Self::Subscript, Self::Normal, Self::Superscript], b).unwrap_or(Self::Normal)
    }
}

/// Character edge type (§8.10.5.9).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Edge {
    /// None.
    None = 0,
    /// Raised.
    Raised = 1,
    /// Depressed.
    Depressed = 2,
    /// Uniform.
    Uniform = 3,
    /// Left drop shadow.
    LeftDropShadow = 4,
    /// Right drop shadow.
    RightDropShadow = 5,
}

impl Edge {
    /// The edge type of a received value; 6 and 7 are not defined (§8.10.5.9), taken as NONE.
    pub fn from_bits(b: u8) -> Self {
        pick(
            &[
                Self::None,
                Self::Raised,
                Self::Depressed,
                Self::Uniform,
                Self::LeftDropShadow,
                Self::RightDropShadow,
            ],
            b,
        )
        .unwrap_or(Self::None)
    }
}

/// The parameters of DefineWindow (§8.10.5.2, p.65-67).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WindowDef {
    /// The window.
    pub id: WindowId,
    /// Display priority, 0 (highest) to 7 (masked to 3 bits).
    pub priority: u8,
    /// Anchor point.
    pub anchor: Anchor,
    /// The anchor coordinates are percentages (0 to 99) rather than grid cells.
    pub relative: bool,
    /// Vertical anchor: 0 to 74 on the grid (masked to 7 bits).
    pub av: u8,
    /// Horizontal anchor: 0 to 209 (16:9) or 0 to 159 (4:3) on the grid.
    pub ah: u8,
    /// Rows, 1 to 12 (coded as rows - 1; §9.5: legacy decoders ignore more than 4).
    pub rows: u8,
    /// Columns, 1 to 42 (coded as columns - 1; 32 for captions meant for 4:3 too, §9.4).
    pub cols: u8,
    /// Row lock (§9.7: "should always set").
    pub row_lock: bool,
    /// Column lock.
    pub col_lock: bool,
    /// Visible when created.
    pub visible: bool,
    /// Predefined window style, 0 to 7 (0: style 1 on create, unchanged on update).
    pub window_style: u8,
    /// Predefined pen style, 0 to 7.
    pub pen_style: u8,
}

impl WindowDef {
    /// The parameters of a received DefineWindow (the six bytes after `0x98 + id`).
    pub fn parse(id: WindowId, p: [u8; 6]) -> Self {
        Self {
            id,
            priority: p[0] & 7,
            anchor: Anchor::from_bits(p[3] >> 4),
            relative: p[1] & 0x80 != 0,
            av: p[1] & 0x7F,
            ah: p[2],
            rows: (p[3] & 0x0F) + 1,
            cols: (p[4] & 0x3F) + 1,
            row_lock: p[0] & 0x10 != 0,
            col_lock: p[0] & 0x08 != 0,
            visible: p[0] & 0x20 != 0,
            window_style: (p[5] >> 3) & 7,
            pen_style: p[5] & 7,
        }
    }
}

/// The parameters of SetWindowAttributes (§8.10.5.8, p.75-76).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WindowAttrs {
    /// Justification.
    pub justify: Justify,
    /// Print direction.
    pub print: Direction,
    /// Scroll direction.
    pub scroll: Direction,
    /// Display effect.
    pub effect: Effect,
    /// Effect direction.
    pub effect_dir: Direction,
    /// Effect speed in half seconds, 0 to 15.
    pub effect_speed: u8,
    /// Fill color.
    pub fill: Color,
    /// Fill opacity.
    pub fill_opacity: Opacity,
    /// Border type.
    pub border: Border,
    /// Border color.
    pub border_color: Color,
    /// Word wrap. "Caption providers shall set the 'wordwrap' parameter to '0' in all
    /// windows" and decoders "shall ignore this parameter" (§8.4.8, p.48; §9.8): this crate
    /// never sets it; its decoder reports it and does not wrap.
    pub wordwrap: bool,
}

impl WindowAttrs {
    /// Predefined window style 2, "PopUp Captions w/o Black Background" (Table 26): left
    /// justified, left to right, scrolling bottom to top, snap, transparent fill, no border;
    /// "Translated captions from CEA-608 sources may look best" with it (p.67).
    pub const POP_ON: Self = Self {
        justify: Justify::Left,
        print: Direction::LeftToRight,
        scroll: Direction::BottomToTop,
        effect: Effect::Snap,
        effect_dir: Direction::LeftToRight,
        effect_speed: 0,
        fill: Color::BLACK,
        fill_opacity: Opacity::Transparent,
        border: Border::None,
        border_color: Color::BLACK,
        wordwrap: false,
    };

    /// Predefined window style 1 to 7 (§8.4.12, Table 26, p.68); `None` for another number.
    /// Where the table says "n/a" (the fill color of a transparent fill, the border color,
    /// the effect's direction and speed) the value is black, left to right, 0.
    pub fn predefined(style: u8) -> Option<Self> {
        let solid = Self {
            fill_opacity: Opacity::Solid,
            ..Self::POP_ON
        };
        Some(match style {
            1 => solid,
            2 => Self::POP_ON,
            3 => Self {
                justify: Justify::Center,
                ..solid
            },
            4 => Self {
                wordwrap: true,
                ..solid
            },
            5 => Self {
                wordwrap: true,
                ..Self::POP_ON
            },
            6 => Self {
                justify: Justify::Center,
                wordwrap: true,
                ..solid
            },
            7 => Self {
                print: Direction::TopToBottom,
                scroll: Direction::RightToLeft,
                ..solid
            },
            _ => return None,
        })
    }

    /// The parameters of a received SetWindowAttributes (the four bytes after 0x97).
    pub fn parse(p: [u8; 4]) -> Self {
        Self {
            justify: Justify::from_bits(p[2]),
            print: Direction::from_bits(p[2] >> 4),
            scroll: Direction::from_bits(p[2] >> 2),
            effect: Effect::from_bits(p[3] & 3),
            effect_dir: Direction::from_bits(p[3] >> 2),
            effect_speed: p[3] >> 4,
            fill: Color::from_bits(p[0]),
            fill_opacity: Opacity::from_bits(p[0] >> 6),
            border: Border::from_bits(((p[2] >> 7) << 2) | (p[1] >> 6)),
            border_color: Color::from_bits(p[1]),
            wordwrap: p[2] & 0x40 != 0,
        }
    }
}

/// The parameters of SetPenAttributes (§8.10.5.9, p.77-78).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PenAttrs {
    /// Pen size.
    pub size: PenSize,
    /// Font style 0 to 7.
    pub font: u8,
    /// Text tag 0 to 15.
    pub tag: u8,
    /// Offset.
    pub offset: Offset,
    /// Italics.
    pub italics: bool,
    /// Underline.
    pub underline: bool,
    /// Edge type.
    pub edge: Edge,
}

impl PenAttrs {
    /// Predefined pen style 1 (Table 27) with italics and underline as given.
    pub const fn plain(italics: bool, underline: bool) -> Self {
        Self {
            size: PenSize::Standard,
            font: 0,
            tag: 0,
            offset: Offset::Normal,
            italics,
            underline,
            edge: Edge::None,
        }
    }

    /// The parameters of a received SetPenAttributes (the two bytes after 0x90).
    pub fn parse(p: [u8; 2]) -> Self {
        Self {
            size: PenSize::from_bits(p[0] & 3),
            font: p[1] & 7,
            tag: p[0] >> 4,
            offset: Offset::from_bits((p[0] >> 2) & 3),
            italics: p[1] & 0x80 != 0,
            underline: p[1] & 0x40 != 0,
            edge: Edge::from_bits((p[1] >> 3) & 7),
        }
    }
}

/// Predefined pen style 1 to 7 (§8.4.12, Table 27, p.69): its attributes and colors; `None`
/// for another number. Where the table says "n/a" (the edge color of styles 1 to 5, the
/// background color of a transparent background) the color is black.
pub fn predefined_pen(style: u8) -> Option<(PenAttrs, PenColor)> {
    let plain = PenAttrs::plain(false, false);
    let font = |font| PenAttrs { font, ..plain };
    let bordered = |f| PenAttrs {
        font: f,
        edge: Edge::Uniform,
        ..plain
    };
    let no_bg = PenColor {
        bg_opacity: Opacity::Transparent,
        ..PenColor::NTSC
    };
    Some(match style {
        1 => (plain, PenColor::NTSC),
        2..=5 => (font(style - 1), PenColor::NTSC),
        6 => (bordered(3), no_bg),
        7 => (bordered(4), no_bg),
        _ => return None,
    })
}

/// The parameters of SetPenColor (§8.10.5.10, p.79).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PenColor {
    /// Foreground color.
    pub fg: Color,
    /// Foreground opacity.
    pub fg_opacity: Opacity,
    /// Background color.
    pub bg: Color,
    /// Background opacity.
    pub bg_opacity: Opacity,
    /// Edge color.
    pub edge: Color,
}

impl PenColor {
    /// Predefined pen style 1's colors: white on solid black (Table 27, "NTSC Style").
    pub const NTSC: Self = Self {
        fg: Color::WHITE,
        fg_opacity: Opacity::Solid,
        bg: Color::BLACK,
        bg_opacity: Opacity::Solid,
        edge: Color::BLACK,
    };

    /// The parameters of a received SetPenColor (the three bytes after 0x91).
    pub fn parse(p: [u8; 3]) -> Self {
        Self {
            fg: Color::from_bits(p[0]),
            fg_opacity: Opacity::from_bits(p[0] >> 6),
            bg: Color::from_bits(p[1]),
            bg_opacity: Opacity::from_bits(p[1] >> 6),
            edge: Color::from_bits(p[2]),
        }
    }
}

/// A character of the DTVCC code sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Char708(CharCode);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum CharCode {
    /// One byte of G0 (0x20 to 0x7F) or G1 (0xA0 to 0xFF).
    One(u8),
    /// EXT1 then a G2 (0x20 to 0x7F) or G3 (0xA0 to 0xFF) code.
    Ext(u8),
}

/// G2 (Table 17, p.35): the code and the character. The table's drawn glyphs (box drawing,
/// bullet) are in a symbol font in the PDF's text layer; they are the Unicode box-drawing
/// characters and U+2022.
const G2: [(u8, char); 26] = [
    (0x25, '…'),
    (0x2A, 'Š'),
    (0x2C, 'Œ'),
    (0x30, '█'),
    (0x31, '‘'),
    (0x32, '’'),
    (0x33, '“'),
    (0x34, '”'),
    (0x35, '•'),
    (0x39, '™'),
    (0x3A, 'š'),
    (0x3C, 'œ'),
    (0x3D, '℠'),
    (0x3F, 'Ÿ'),
    (0x76, '⅛'),
    (0x77, '⅜'),
    (0x78, '⅝'),
    (0x79, '⅞'),
    (0x7A, '│'),
    (0x7B, '┐'),
    (0x7C, '└'),
    (0x7D, '─'),
    (0x7E, '┘'),
    (0x7F, '┌'),
    // transparent spaces: no Unicode character; decoded as spaces
    (0x20, '\u{0}'),
    (0x21, '\u{0}'),
];

impl Char708 {
    /// The character for `c`, if the DTVCC sets have it (G0, G1, G2; the caption icon of G3
    /// has no Unicode character).
    pub fn from_char(c: char) -> Option<Self> {
        let u = u32::from(c);
        match u {
            0x20..=0x7E => Some(Self(CharCode::One(u as u8))),
            0xA0..=0xFF => Some(Self(CharCode::One(u as u8))),
            0x266A => Some(Self(CharCode::One(0x7F))),
            0 => None,
            _ => G2
                .iter()
                .find(|&&(_, g)| g == c)
                .map(|&(code, _)| Self(CharCode::Ext(code))),
        }
    }

    /// A near character for one the DTVCC sets lack (dashes and low quotes; the em dash of
    /// CEA-608's extended set is not in G2), or `None`.
    pub fn substitute(c: char) -> Option<Self> {
        let s = match c {
            '—' | '–' | '‐' | '‑' | '−' => '-',
            '‚' => ',',
            '„' | '″' => '"',
            '′' => '\'',
            '♫' | '♬' => '♪',
            '⏐' => '│',
            '■' => '█',
            '⎡' => '┌',
            '⎤' => '┐',
            '⎣' => '└',
            '⎦' => '┘',
            _ => return None,
        };
        Self::from_char(s)
    }

    /// The bytes of the character.
    pub fn push(self, out: &mut Vec<u8>) {
        match self.0 {
            CharCode::One(b) => out.push(b),
            CharCode::Ext(b) => out.extend([0x10, b]),
        }
    }

    /// The Unicode character of a G0 / G1 byte, or of EXT1 + a G2 / G3 byte (`ext`): `None`
    /// for codes without a character (G2 transparent spaces read as a space; undefined G2
    /// and G3 codes as `_`, §7.1.8.1 and §7.1.9).
    pub fn decode(b: u8, ext: bool) -> Option<char> {
        if !ext {
            return match b {
                0x20..=0x7E | 0xA0..=0xFF => char::from_u32(u32::from(b)),
                0x7F => Some('♪'),
                _ => None,
            };
        }
        match b {
            0x20 | 0x21 => Some(' '),
            0x20..=0x7F => Some(G2.iter().find(|g| g.0 == b).map_or('_', |g| g.1)),
            0xA0..=0xFF => Some('_'),
            _ => None,
        }
    }

    /// Every character with a Unicode form, for tests.
    pub fn all() -> impl Iterator<Item = char> {
        (0x20u8..=0x7E)
            .chain(0xA0..=0xFF)
            .map(char::from)
            .chain(std::iter::once('♪'))
            .chain(G2.iter().map(|g| g.1).filter(|&c| c != '\0'))
    }
}

/// A DTVCC command or character: one syntactic element (§7.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Command {
    /// SetCurrentWindow, CW0 to CW7 (0x80 + id).
    SetCurrentWindow(WindowId),
    /// DefineWindow, DF0 to DF7 (0x98 + id), 7 bytes.
    DefineWindow(WindowDef),
    /// ClearWindows, CLW 0x88.
    ClearWindows(WindowMap),
    /// DisplayWindows, DSW 0x89.
    DisplayWindows(WindowMap),
    /// HideWindows, HDW 0x8A.
    HideWindows(WindowMap),
    /// ToggleWindows, TGW 0x8B.
    ToggleWindows(WindowMap),
    /// DeleteWindows, DLW 0x8C.
    DeleteWindows(WindowMap),
    /// Delay, DLY 0x8D, in tenths of a second.
    Delay(u8),
    /// DelayCancel, DLC 0x8E.
    DelayCancel,
    /// Reset, RST 0x8F.
    Reset,
    /// SetWindowAttributes, SWA 0x97, 5 bytes.
    SetWindowAttributes(WindowAttrs),
    /// SetPenAttributes, SPA 0x90, 3 bytes.
    SetPenAttributes(PenAttrs),
    /// SetPenColor, SPC 0x91, 4 bytes.
    SetPenColor(PenColor),
    /// SetPenLocation, SPL 0x92: row 0 to 14, column 0 to 41 (masked to 4 and 6 bits).
    SetPenLocation {
        /// Row.
        row: u8,
        /// Column.
        col: u8,
    },
    /// End of text, ETX 0x03.
    Etx,
    /// Carriage return, CR 0x0D.
    Cr,
    /// Horizontal carriage return, HCR 0x0E.
    Hcr,
    /// Form feed, FF 0x0C.
    Ff,
    /// Backspace, BS 0x08.
    Bs,
    /// A character.
    Char(Char708),
}

impl Command {
    /// Appends the bytes of the command.
    pub fn push(&self, out: &mut Vec<u8>) {
        match *self {
            Self::SetCurrentWindow(w) => out.push(0x80 | w.0),
            Self::DefineWindow(d) => out.extend([
                0x98 | d.id.0,
                (u8::from(d.visible) << 5)
                    | (u8::from(d.row_lock) << 4)
                    | (u8::from(d.col_lock) << 3)
                    | (d.priority & 7),
                (u8::from(d.relative) << 7) | (d.av & 0x7F),
                d.ah,
                ((d.anchor as u8) << 4) | (d.rows.clamp(1, 16) - 1),
                d.cols.clamp(1, 64) - 1,
                ((d.window_style & 7) << 3) | (d.pen_style & 7),
            ]),
            Self::ClearWindows(m) => out.extend([0x88, m.0]),
            Self::DisplayWindows(m) => out.extend([0x89, m.0]),
            Self::HideWindows(m) => out.extend([0x8A, m.0]),
            Self::ToggleWindows(m) => out.extend([0x8B, m.0]),
            Self::DeleteWindows(m) => out.extend([0x8C, m.0]),
            Self::Delay(t) => out.extend([0x8D, t]),
            Self::DelayCancel => out.push(0x8E),
            Self::Reset => out.push(0x8F),
            Self::SetWindowAttributes(a) => {
                let bt = a.border as u8;
                out.extend([
                    0x97,
                    ((a.fill_opacity as u8) << 6) | a.fill.0,
                    ((bt & 3) << 6) | a.border_color.0,
                    ((bt >> 2) << 7)
                        | (u8::from(a.wordwrap) << 6)
                        | ((a.print as u8) << 4)
                        | ((a.scroll as u8) << 2)
                        | (a.justify as u8),
                    ((a.effect_speed & 0xF) << 4) | ((a.effect_dir as u8) << 2) | (a.effect as u8),
                ]);
            }
            Self::SetPenAttributes(p) => out.extend([
                0x90,
                ((p.tag & 0xF) << 4) | ((p.offset as u8) << 2) | (p.size as u8),
                (u8::from(p.italics) << 7)
                    | (u8::from(p.underline) << 6)
                    | ((p.edge as u8) << 3)
                    | (p.font & 7),
            ]),
            Self::SetPenColor(c) => out.extend([
                0x91,
                ((c.fg_opacity as u8) << 6) | c.fg.0,
                ((c.bg_opacity as u8) << 6) | c.bg.0,
                c.edge.0,
            ]),
            Self::SetPenLocation { row, col } => out.extend([0x92, row & 0x0F, col & 0x3F]),
            Self::Etx => out.push(0x03),
            Self::Cr => out.push(0x0D),
            Self::Hcr => out.push(0x0E),
            Self::Ff => out.push(0x0C),
            Self::Bs => out.push(0x08),
            Self::Char(c) => c.push(out),
        }
    }

    /// The bytes of the command.
    pub fn bytes(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(7);
        self.push(&mut v);
        v
    }

    /// The command of one received syntactic element (its bytes as [`element_len`] cut
    /// them), or `None` for an element this crate does not interpret: C0 codes other than
    /// NUL's neighbors listed here, EXT1 codes of C2 and C3, P16, and the reserved C1 codes
    /// 0x93 to 0x96 (§7.1.4 to §7.1.11). NUL (0x00) is `None` too: it does nothing.
    pub fn parse(e: &[u8]) -> Option<Self> {
        let b = *e.first()?;
        let byte = |i: usize| e.get(i).copied();
        Some(match b {
            0x03 => Self::Etx,
            0x08 => Self::Bs,
            0x0C => Self::Ff,
            0x0D => Self::Cr,
            0x0E => Self::Hcr,
            0x10 => match byte(1)? {
                c @ (0x20..=0x7F | 0xA0..=0xFF) => Self::Char(Char708(CharCode::Ext(c))),
                _ => return None,
            },
            0x20..=0x7F | 0xA0..=0xFF => Self::Char(Char708(CharCode::One(b))),
            0x80..=0x87 => Self::SetCurrentWindow(WindowId(b & 7)),
            0x88 => Self::ClearWindows(WindowMap(byte(1)?)),
            0x89 => Self::DisplayWindows(WindowMap(byte(1)?)),
            0x8A => Self::HideWindows(WindowMap(byte(1)?)),
            0x8B => Self::ToggleWindows(WindowMap(byte(1)?)),
            0x8C => Self::DeleteWindows(WindowMap(byte(1)?)),
            0x8D => Self::Delay(byte(1)?),
            0x8E => Self::DelayCancel,
            0x8F => Self::Reset,
            0x90 => Self::SetPenAttributes(PenAttrs::parse([byte(1)?, byte(2)?])),
            0x91 => Self::SetPenColor(PenColor::parse([byte(1)?, byte(2)?, byte(3)?])),
            0x92 => Self::SetPenLocation {
                row: byte(1)? & 0x0F,
                col: byte(2)? & 0x3F,
            },
            0x97 => Self::SetWindowAttributes(WindowAttrs::parse([
                byte(1)?,
                byte(2)?,
                byte(3)?,
                byte(4)?,
            ])),
            0x98..=0x9F => Self::DefineWindow(WindowDef::parse(
                WindowId(b & 7),
                [byte(1)?, byte(2)?, byte(3)?, byte(4)?, byte(5)?, byte(6)?],
            )),
            _ => return None,
        })
    }
}

impl Char708 {
    /// The Unicode character this code shows, as [`Char708::decode`] reads it.
    pub fn to_char(self) -> Option<char> {
        match self.0 {
            CharCode::One(b) => Self::decode(b, false),
            CharCode::Ext(b) => Self::decode(b, true),
        }
    }

    /// A G2 transparent space (TSP 0x20 or NBTSP 0x21, §7.1.8.1): a cell with no
    /// foreground or background.
    pub const fn is_transparent_space(self) -> bool {
        matches!(self.0, CharCode::Ext(0x20 | 0x21))
    }
}

/// Bytes of the syntactic element that starts with `b` (§7.1.4 to §7.1.11), or `None` when
/// it depends on the next byte (EXT1) and that is not given. `next` is the byte after `b`.
pub fn element_len(b: u8, next: Option<u8>) -> Option<usize> {
    Some(match b {
        0x00..=0x0F => 1,
        0x10 => {
            let n = next?;
            match n {
                // C2: 0x00-0x07 one byte more, 0x08-0x0F two, 0x10-0x17 three, 0x18-0x1F four
                0x00..=0x07 => 2,
                0x08..=0x0F => 3,
                0x10..=0x17 => 4,
                0x18..=0x1F => 5,
                // C3: 0x80-0x87 five more bytes, 0x88-0x8F six; 0x90-0x9F variable (not
                // supported: treated as the two bytes)
                0x80..=0x87 => 6,
                0x88..=0x8F => 7,
                _ => 2,
            }
        }
        0x11..=0x17 => 2,
        0x18..=0x1F => 3,
        0x20..=0x7F | 0xA0..=0xFF => 1,
        0x80..=0x87 | 0x8E | 0x8F | 0x93..=0x96 => 1,
        0x88..=0x8D => 2,
        0x90 | 0x92 => 3,
        0x91 => 4,
        0x97 => 5,
        0x98..=0x9F => 7,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The examples of §8.10.5 (p.64-81).
    #[test]
    fn examples_of_the_standard() {
        // SetCurrentWindow: "0x84 sets the window ID to window number four"
        assert_eq!(Command::SetCurrentWindow(WindowId(4)).bytes(), [0x84]);
        // DefineWindow: "0x9A, 0x38, 0x4A, 0xD1, 0x8B, 0x0F, 0x11"
        let d = WindowDef {
            id: WindowId(2),
            priority: 0,
            anchor: Anchor::BottomRight,
            relative: false,
            av: 74,
            ah: 209,
            rows: 12,
            cols: 16,
            row_lock: true,
            col_lock: true,
            visible: true,
            window_style: 2,
            pen_style: 1,
        };
        assert_eq!(
            Command::DefineWindow(d).bytes(),
            [0x9A, 0x38, 0x4A, 0xD1, 0x8B, 0x0F, 0x11]
        );
        // ClearWindows "0x88, 0x13" (windows 0, 1, 4); DeleteWindows "0x8C, 0xFE";
        // DisplayWindows "0x89, 0x80"; HideWindows "0x8A, 0x7E"; ToggleWindows "0x8B, 0xF6"
        assert_eq!(Command::ClearWindows(WindowMap(0x13)).bytes(), [0x88, 0x13]);
        assert_eq!(
            Command::DeleteWindows(WindowMap(0xFE)).bytes(),
            [0x8C, 0xFE]
        );
        assert_eq!(
            Command::DisplayWindows(WindowId(7).map()).bytes(),
            [0x89, 0x80]
        );
        assert_eq!(Command::HideWindows(WindowMap(0x7E)).bytes(), [0x8A, 0x7E]);
        assert_eq!(
            Command::ToggleWindows(WindowMap(0xF6)).bytes(),
            [0x8B, 0xF6]
        );
        // SetWindowAttributes "0x97, 0x64, 0x53, 0x88, 0x22"
        let a = WindowAttrs {
            justify: Justify::Left,
            print: Direction::LeftToRight,
            scroll: Direction::TopToBottom,
            effect: Effect::Wipe,
            effect_dir: Direction::LeftToRight,
            effect_speed: 2,
            fill: Color::new(2, 1, 0).unwrap(),
            fill_opacity: Opacity::Flash,
            border: Border::ShadowRight,
            border_color: Color::new(1, 0, 3).unwrap(),
            wordwrap: false,
        };
        assert_eq!(
            Command::SetWindowAttributes(a).bytes(),
            [0x97, 0x64, 0x53, 0x88, 0x22]
        );
        // SetPenAttributes "0x90, 0x4A, 0xCA" by the coding table: tag 4, offset superscript,
        // size large; italics, underline, edge raised, font 2
        let p = PenAttrs {
            size: PenSize::Large,
            font: 2,
            tag: 4,
            offset: Offset::Superscript,
            italics: true,
            underline: true,
            edge: Edge::Raised,
        };
        assert_eq!(Command::SetPenAttributes(p).bytes(), [0x90, 0x4A, 0xCA]);
        // SetPenColor "0x91,0x3F,0xC0,0x15"
        let c = PenColor {
            fg: Color::new(3, 3, 3).unwrap(),
            fg_opacity: Opacity::Solid,
            bg: Color::BLACK,
            bg_opacity: Opacity::Transparent,
            edge: Color::new(1, 1, 1).unwrap(),
        };
        assert_eq!(Command::SetPenColor(c).bytes(), [0x91, 0x3F, 0xC0, 0x15]);
        // SetPenLocation "0x92, 0x05, 0x08"; Delay "0x8D, 0x0B"; DLC 0x8E; RST 0x8F
        assert_eq!(
            Command::SetPenLocation { row: 5, col: 8 }.bytes(),
            [0x92, 0x05, 0x08]
        );
        assert_eq!(Command::Delay(11).bytes(), [0x8D, 0x0B]);
        assert_eq!(Command::DelayCancel.bytes(), [0x8E]);
        assert_eq!(Command::Reset.bytes(), [0x8F]);
        // every command's length is what the parser expects
        for cmd in [
            Command::DefineWindow(d),
            Command::SetWindowAttributes(a),
            Command::SetPenAttributes(p),
            Command::SetPenColor(c),
            Command::SetPenLocation { row: 1, col: 2 },
            Command::ClearWindows(WindowMap(1)),
            Command::Etx,
            Command::Char(Char708::from_char('Š').unwrap()),
            Command::Char(Char708::from_char('é').unwrap()),
        ] {
            let b = cmd.bytes();
            assert_eq!(
                element_len(b[0], b.get(1).copied()),
                Some(b.len()),
                "{cmd:?}"
            );
            assert_eq!(Command::parse(&b), Some(cmd), "{cmd:?} parses back");
        }
        // the parsers read the examples as the standard's prose reads them
        assert_eq!(
            Command::parse(&[0x9A, 0x38, 0x4A, 0xD1, 0x8B, 0x0F, 0x11]),
            Some(Command::DefineWindow(d))
        );
        assert_eq!(
            Command::parse(&[0x97, 0x64, 0x53, 0x88, 0x22]),
            Some(Command::SetWindowAttributes(a))
        );
        assert_eq!(
            Command::parse(&[0x91, 0x3F, 0xC0, 0x15]),
            Some(Command::SetPenColor(c))
        );
    }

    /// Every field of SWA, SPA and SPC at every legal value encodes and parses back; the
    /// values the standard leaves undefined read as the documented fallback.
    #[test]
    fn attribute_commands_round_trip() {
        let dirs = [
            Direction::LeftToRight,
            Direction::RightToLeft,
            Direction::TopToBottom,
            Direction::BottomToTop,
        ];
        let opac = [
            Opacity::Solid,
            Opacity::Flash,
            Opacity::Translucent,
            Opacity::Transparent,
        ];
        let borders = [
            Border::None,
            Border::Raised,
            Border::Depressed,
            Border::Uniform,
            Border::ShadowLeft,
            Border::ShadowRight,
        ];
        let mut n = 0;
        for (k, &border) in borders.iter().enumerate() {
            for (j, justify) in [
                Justify::Left,
                Justify::Right,
                Justify::Center,
                Justify::Full,
            ]
            .into_iter()
            .enumerate()
            {
                for &fill_opacity in &opac {
                    for effect in [Effect::Snap, Effect::Fade, Effect::Wipe] {
                        let a = WindowAttrs {
                            justify,
                            print: dirs[(j + k) % 4],
                            scroll: dirs[(j + 2 * k + 1) % 4],
                            effect,
                            effect_dir: dirs[k % 4],
                            effect_speed: (j * 4 + k) as u8 % 16,
                            fill: Color::from_bits((k * 11 + j * 7) as u8),
                            fill_opacity,
                            border,
                            border_color: Color::from_bits((k * 5 + j * 13 + 1) as u8),
                            wordwrap: k % 2 == 1,
                        };
                        let b = Command::SetWindowAttributes(a).bytes();
                        assert_eq!(Command::parse(&b), Some(Command::SetWindowAttributes(a)));
                        n += 1;
                    }
                }
            }
        }
        assert_eq!(n, 6 * 4 * 4 * 3);
        let edges = [
            Edge::None,
            Edge::Raised,
            Edge::Depressed,
            Edge::Uniform,
            Edge::LeftDropShadow,
            Edge::RightDropShadow,
        ];
        for (k, &edge) in edges.iter().enumerate() {
            for size in [PenSize::Small, PenSize::Standard, PenSize::Large] {
                for offset in [Offset::Subscript, Offset::Normal, Offset::Superscript] {
                    for font in 0..8 {
                        for tag in 0..16 {
                            let p = PenAttrs {
                                size,
                                font,
                                tag,
                                offset,
                                italics: tag % 2 == 1,
                                underline: (tag / 2) % 2 == 1,
                                edge,
                            };
                            let b = Command::SetPenAttributes(p).bytes();
                            assert_eq!(Command::parse(&b), Some(Command::SetPenAttributes(p)));
                        }
                    }
                }
            }
            for &fo in &opac {
                for &bo in &opac {
                    let c = PenColor {
                        fg: Color::from_bits(k as u8 * 9),
                        fg_opacity: fo,
                        bg: Color::from_bits(63 - k as u8),
                        bg_opacity: bo,
                        edge: Color::from_bits(k as u8 * 3 + 2),
                    };
                    let b = Command::SetPenColor(c).bytes();
                    assert_eq!(Command::parse(&b), Some(Command::SetPenColor(c)));
                }
            }
        }
        // undefined values: effect 3, border 6 and 7, size 3, offset 3, edge 6 and 7
        let a = WindowAttrs::parse([0, 0xC0, 0x80, 0x03]);
        assert_eq!((a.effect, a.border), (Effect::Snap, Border::None));
        let p = PenAttrs::parse([0x0F, 0x38]);
        assert_eq!(
            (p.size, p.offset, p.edge),
            (PenSize::Standard, Offset::Normal, Edge::None)
        );
        assert_eq!(Color::new(1, 2, 3).unwrap().rgb(), (1, 2, 3));
    }

    /// Tables 26 and 27, row by row.
    #[test]
    fn predefined_styles_are_the_tables() {
        use Direction::{
            BottomToTop as Btt, LeftToRight as Ltr, RightToLeft as Rtl, TopToBottom as Ttb,
        };
        // style: justify, print, scroll, wordwrap, fill opacity (fill black), border none
        let t26 = [
            (1, Justify::Left, Ltr, Btt, false, Opacity::Solid),
            (2, Justify::Left, Ltr, Btt, false, Opacity::Transparent),
            (3, Justify::Center, Ltr, Btt, false, Opacity::Solid),
            (4, Justify::Left, Ltr, Btt, true, Opacity::Solid),
            (5, Justify::Left, Ltr, Btt, true, Opacity::Transparent),
            (6, Justify::Center, Ltr, Btt, true, Opacity::Solid),
            (7, Justify::Left, Ttb, Rtl, false, Opacity::Solid),
        ];
        for (id, justify, print, scroll, wordwrap, fill_opacity) in t26 {
            let a = WindowAttrs::predefined(id).unwrap();
            assert_eq!(
                (a.justify, a.print, a.scroll, a.wordwrap, a.fill_opacity),
                (justify, print, scroll, wordwrap, fill_opacity),
                "window style {id}"
            );
            assert_eq!(
                (a.effect, a.fill, a.border),
                (Effect::Snap, Color::BLACK, Border::None)
            );
        }
        assert_eq!(WindowAttrs::predefined(2), Some(WindowAttrs::POP_ON));
        assert_eq!(WindowAttrs::predefined(0), None);
        assert_eq!(WindowAttrs::predefined(8), None);
        // style: font, edge, background opacity; all standard size, normal offset, no
        // italics or underline, (2,2,2) solid foreground, black background and edge
        let t27 = [
            (1, 0, Edge::None, Opacity::Solid),
            (2, 1, Edge::None, Opacity::Solid),
            (3, 2, Edge::None, Opacity::Solid),
            (4, 3, Edge::None, Opacity::Solid),
            (5, 4, Edge::None, Opacity::Solid),
            (6, 3, Edge::Uniform, Opacity::Transparent),
            (7, 4, Edge::Uniform, Opacity::Transparent),
        ];
        for (id, font, edge, bo) in t27 {
            let (p, c) = predefined_pen(id).unwrap();
            assert_eq!(
                (p.font, p.edge, c.bg_opacity),
                (font, edge, bo),
                "pen style {id}"
            );
            assert_eq!(
                (p.size, p.offset, p.italics, p.underline, p.tag),
                (PenSize::Standard, Offset::Normal, false, false, 0)
            );
            assert_eq!(
                (c.fg, c.fg_opacity, c.bg, c.edge),
                (Color::WHITE, Opacity::Solid, Color::BLACK, Color::BLACK)
            );
        }
        assert_eq!(
            predefined_pen(1),
            Some((PenAttrs::plain(false, false), PenColor::NTSC))
        );
        assert_eq!(predefined_pen(0), None);
    }

    #[test]
    fn characters() {
        let mut n = 0;
        for c in Char708::all() {
            let ch = Char708::from_char(c).unwrap();
            let mut v = Vec::new();
            ch.push(&mut v);
            let back = match v.as_slice() {
                [b] => Char708::decode(*b, false),
                [0x10, b] => Char708::decode(*b, true),
                _ => None,
            };
            assert_eq!(back, Some(c), "{c:?} {v:02x?}");
            n += 1;
        }
        // 95 of G0, the note, 96 of G1, 24 of G2
        assert_eq!(n, 95 + 1 + 96 + 24);
        assert_eq!(
            Char708::from_char('♪').map(|c| Command::Char(c).bytes()),
            Some(vec![0x7F])
        );
        assert_eq!(
            Char708::from_char('é').map(|c| Command::Char(c).bytes()),
            Some(vec![0xE9])
        );
        assert_eq!(
            Char708::from_char('…').map(|c| Command::Char(c).bytes()),
            Some(vec![0x10, 0x25])
        );
        assert_eq!(Char708::from_char('漢'), None);
        assert_eq!(Char708::from_char('\u{1}'), None);
        assert_eq!(Char708::decode(0x22, true), Some('_'));
        assert_eq!(Char708::decode(0xA0, true), Some('_'));
        assert_eq!(ServiceNumber::new(0), None);
        assert_eq!(ServiceNumber::new(64), None);
        assert_eq!(WindowId::new(8), None);
        assert_eq!(Color::new(4, 0, 0), None);
    }
}
