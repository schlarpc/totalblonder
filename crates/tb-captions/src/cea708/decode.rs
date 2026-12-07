//! A CEA-708 decoder: packets from `cc_data()` constructs, the blocks of one service, its
//! commands interpreted on eight windows with the whole display state CTA-708-E gives them. It
//! reads our own output back in tests, monitors a channel, and is what the browser player
//! draws.
//!
//! What a window keeps (§8.4, §8.10.5.2, §8.10.5.8):
//! - its definition: anchor point and position, relative positioning, rows and columns, row
//!   and column lock, priority, visibility, and the predefined styles it was given;
//! - its attributes ([`WindowAttrs`]): justification, print and scroll direction, word wrap
//!   (reported; "decoders ... shall ignore this parameter", §8.4.8), display effect, its
//!   direction and speed, fill color and opacity, border type and color;
//! - its cells, each with the character and the pen it was written with ([`Pen`]: size, font
//!   style, text tag, offset, italics, underline, edge type; foreground, background and edge
//!   color and opacity, §8.10.5.9, §8.10.5.10), and the pen location.
//!
//! Rules taken from the standard:
//! - DefineWindow creates a window with window and pen style 1 for style 0 and the predefined
//!   style otherwise (Tables 26 and 27, p.68-69); repeated unchanged it is ignored; changed, it
//!   updates the window, keeping its text and pen location, and applies a style only where
//!   its number is not 0 (§8.10.5.2, p.65-66).
//! - The cursor moves after a character, and on CR, as Table 24 (p.50) says for each print
//!   and scroll direction; at the edge of the window a CR scrolls in the scroll direction. A
//!   combination the table does not list (a horizontal print with a horizontal scroll, a
//!   vertical one with a vertical scroll) scrolls bottom to top (horizontal print) or right to
//!   left (vertical print), the minimum a decoder supports (§9.9.3).
//! - A character at the last position of a line replaces the one there (§8.4.8).
//! - An SWA that changes the justification, print direction or scroll direction clears the
//!   window and puts the pen at (0, 0) (§9.9.1; §8.4.9.2.2 and §8.4.9.3.2, recommended).
//! - In a window not justified left, a character for a row that has text after a row
//!   completion indicator (CR, ETX, or any command but SPC, SPA and an SPL within the row)
//!   clears the row first (§9.9.1, p.89-90).
//! - G2's transparent spaces (TSP, NBTSP) are cells with no foreground or background
//!   ([`Pen::CLEAR`], §7.1.8.1); so are cells inside a row that nothing was written to: the
//!   window's fill shows there.
//! - Text tag 15, "text not to be displayed" (§8.5.9), is kept with its tag; a renderer does
//!   not draw it.
//!
//! Not modeled: Delay and DelayCancel (our encoder never sends them), the display effects'
//! fade and wipe (reported; a decoder may snap, §9.9.6), C2, C3 and P16 codes.

use super::packet::{Reassembler, blocks};
use super::{
    Anchor, Command, Direction, Justify, Opacity, PenAttrs, PenColor, WindowAttrs, WindowDef,
    element_len, predefined_pen,
};

/// The pen a character is written with: SetPenAttributes and SetPenColor (§8.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Pen {
    /// Size, font style, text tag, offset, italics, underline, edge type.
    pub attrs: PenAttrs,
    /// Foreground, background and edge colors and opacities.
    pub color: PenColor,
}

impl Pen {
    /// Predefined pen style 1 (Table 27).
    pub const DEFAULT: Self = Self {
        attrs: PenAttrs::plain(false, false),
        color: PenColor::NTSC,
    };

    /// A cell with nothing drawn: a transparent space ("no text foreground or background",
    /// §7.1.8.1), or a cell of a row that nothing was written to.
    pub const CLEAR: Self = Self {
        attrs: PenAttrs::plain(false, false),
        color: PenColor {
            fg_opacity: Opacity::Transparent,
            bg_opacity: Opacity::Transparent,
            ..PenColor::NTSC
        },
    };

    /// Text tag 15, "Text not to be displayed" (§8.5.9).
    pub const fn hidden(&self) -> bool {
        self.attrs.tag == 15
    }
}

/// A character of a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    /// The character.
    pub ch: char,
    /// The pen it was written with.
    pub pen: Pen,
}

/// One row of a window that holds something.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenRow {
    /// Row in the window, 0 the top one.
    pub row: u8,
    /// Column of the first cell that holds something.
    pub col: u8,
    /// The cells from there to the last one that holds something (empty cells inside are
    /// spaces with [`Pen::CLEAR`]).
    pub cells: Vec<Cell>,
}

impl ScreenRow {
    /// The characters, trailing spaces removed.
    pub fn text(&self) -> String {
        let s: String = self.cells.iter().map(|c| c.ch).collect();
        s.trim_end().to_owned()
    }
}

/// What a window remembers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Window {
    /// Shown.
    pub visible: bool,
    /// Rows.
    pub rows: u8,
    /// Columns.
    pub cols: u8,
    /// Anchor point.
    pub anchor: Anchor,
    /// Vertical anchor position.
    pub av: u8,
    /// Horizontal anchor position.
    pub ah: u8,
    /// The anchor position is in percent of the screen (`relative_positioning`, §8.10.5.2):
    /// `av` and `ah` 0 to 99; else in the grid of 75 rows by 160 (4:3) or 210 (16:9)
    /// columns over the safe-title area (§8.2, §8.4.5).
    pub relative: bool,
    /// Its priority, 0 (highest) to 7: of overlapping windows, the one of higher priority is
    /// in front (§8.4.2).
    pub priority: u8,
    /// Row lock (§8.4.7).
    pub row_lock: bool,
    /// Column lock (§8.4.7).
    pub col_lock: bool,
    /// Its attributes: justification, directions, effect, fill, border (§8.10.5.8).
    pub attrs: WindowAttrs,
    cells: Vec<Vec<Option<Cell>>>,
    pen_row: u8,
    pen_col: u8,
    pen: Pen,
    def: WindowDef,
}

impl Window {
    fn new(d: WindowDef) -> Self {
        let (attrs, pen) = styles(d.window_style.max(1), d.pen_style.max(1));
        let mut w = Self {
            visible: d.visible,
            rows: d.rows,
            cols: d.cols,
            anchor: d.anchor,
            av: d.av,
            ah: d.ah,
            relative: d.relative,
            priority: d.priority,
            row_lock: d.row_lock,
            col_lock: d.col_lock,
            attrs: attrs.unwrap_or(WindowAttrs::POP_ON),
            cells: Vec::new(),
            pen_row: 0,
            pen_col: 0,
            pen: pen.unwrap_or(Pen::DEFAULT),
            def: d,
        };
        w.resize();
        w
    }

    /// The window's definition as last received.
    pub fn def(&self) -> &WindowDef {
        &self.def
    }

    /// The pen in effect: what the next character is written with.
    pub fn pen(&self) -> Pen {
        self.pen
    }

    /// The pen location: (row, column).
    pub fn pen_location(&self) -> (u8, u8) {
        (self.pen_row, self.pen_col)
    }

    /// The rows that hold something (row index 0 is the window's top row).
    pub fn text_rows(&self) -> Vec<ScreenRow> {
        let mut out = Vec::new();
        for (r, cells) in self.cells.iter().enumerate() {
            let Some(first) = cells.iter().position(Option::is_some) else {
                continue;
            };
            let last = cells.iter().rposition(Option::is_some).unwrap_or(first);
            out.push(ScreenRow {
                row: r as u8,
                col: first as u8,
                cells: cells[first..=last]
                    .iter()
                    .map(|c| {
                        c.unwrap_or(Cell {
                            ch: ' ',
                            pen: Pen::CLEAR,
                        })
                    })
                    .collect(),
            });
        }
        out
    }

    fn resize(&mut self) {
        self.cells.resize(usize::from(self.rows), Vec::new());
        for r in &mut self.cells {
            r.resize(usize::from(self.cols), None);
        }
        self.pen_row = self.pen_row.min(self.rows.saturating_sub(1));
        self.pen_col = self.pen_col.min(self.cols.saturating_sub(1));
    }

    fn clear(&mut self) {
        for r in &mut self.cells {
            r.fill(None);
        }
    }

    fn cell(&mut self, r: u8, c: u8) -> Option<&mut Option<Cell>> {
        self.cells
            .get_mut(usize::from(r))
            .and_then(|row| row.get_mut(usize::from(c)))
    }

    fn last_row(&self) -> u8 {
        self.rows.saturating_sub(1)
    }

    fn last_col(&self) -> u8 {
        self.cols.saturating_sub(1)
    }

    /// The cursor after a character (Table 24, "Cursor Movement"); at the end of a line it
    /// stays, and the next character replaces the last one (§8.4.8).
    fn advance(&mut self) {
        match self.attrs.print {
            Direction::LeftToRight => self.pen_col = (self.pen_col + 1).min(self.last_col()),
            Direction::RightToLeft => self.pen_col = self.pen_col.saturating_sub(1),
            Direction::TopToBottom => self.pen_row = (self.pen_row + 1).min(self.last_row()),
            Direction::BottomToTop => self.pen_row = self.pen_row.saturating_sub(1),
        }
    }

    /// BS: the cursor back one position in the print direction, erasing the character there;
    /// nothing at the start of a line.
    fn backspace(&mut self) {
        let moved = match self.attrs.print {
            Direction::LeftToRight if self.pen_col > 0 => {
                self.pen_col -= 1;
                true
            }
            Direction::RightToLeft if self.pen_col < self.last_col() => {
                self.pen_col += 1;
                true
            }
            Direction::TopToBottom if self.pen_row > 0 => {
                self.pen_row -= 1;
                true
            }
            Direction::BottomToTop if self.pen_row < self.last_row() => {
                self.pen_row += 1;
                true
            }
            _ => false,
        };
        if moved && let Some(c) = self.cell(self.pen_row, self.pen_col) {
            *c = None;
        }
    }

    /// The scroll direction in effect: the window's, or for a combination Table 24 does not
    /// list, bottom to top (horizontal print) or right to left (vertical print).
    fn scroll(&self) -> Direction {
        let (p, s) = (self.attrs.print, self.attrs.scroll);
        match (p.is_horizontal(), s.is_horizontal()) {
            (true, false) | (false, true) => s,
            (true, true) => Direction::BottomToTop,
            (false, false) => Direction::RightToLeft,
        }
    }

    /// Where a line starts in the print direction: the column (horizontal print) or row.
    fn line_start(&self) -> u8 {
        match self.attrs.print {
            Direction::LeftToRight | Direction::TopToBottom => 0,
            Direction::RightToLeft => self.last_col(),
            Direction::BottomToTop => self.last_row(),
        }
    }

    /// CR (Table 24, "Carriage Return Behavior"): the next line in the scroll's opposite
    /// direction, scrolling the window's text when the cursor is on the last one.
    fn carriage_return(&mut self) {
        let (rows, cols) = (usize::from(self.rows), usize::from(self.cols));
        let start = self.line_start();
        match self.scroll() {
            Direction::BottomToTop => {
                if self.pen_row >= self.last_row() {
                    if rows > 0 {
                        self.cells.remove(0);
                        self.cells.push(vec![None; cols]);
                    }
                } else {
                    self.pen_row += 1;
                }
                self.pen_col = start;
            }
            Direction::TopToBottom => {
                if self.pen_row == 0 {
                    if rows > 0 {
                        self.cells.pop();
                        self.cells.insert(0, vec![None; cols]);
                    }
                } else {
                    self.pen_row -= 1;
                }
                self.pen_col = start;
            }
            Direction::RightToLeft => {
                if self.pen_col >= self.last_col() {
                    for r in &mut self.cells {
                        if !r.is_empty() {
                            r.remove(0);
                            r.push(None);
                        }
                    }
                } else {
                    self.pen_col += 1;
                }
                self.pen_row = start;
            }
            Direction::LeftToRight => {
                if self.pen_col == 0 {
                    for r in &mut self.cells {
                        if !r.is_empty() {
                            r.pop();
                            r.insert(0, None);
                        }
                    }
                } else {
                    self.pen_col -= 1;
                }
                self.pen_row = start;
            }
        }
    }

    /// HCR: the current line erased, the cursor at its start (§7.1.4).
    fn horizontal_carriage_return(&mut self) {
        let start = self.line_start();
        if self.attrs.print.is_horizontal() {
            if let Some(row) = self.cells.get_mut(usize::from(self.pen_row)) {
                row.fill(None);
            }
            self.pen_col = start;
        } else {
            let c = usize::from(self.pen_col);
            for r in &mut self.cells {
                if let Some(x) = r.get_mut(c) {
                    *x = None;
                }
            }
            self.pen_row = start;
        }
    }

    /// The line the cursor is on holds a character.
    fn line_has_text(&self) -> bool {
        if self.attrs.print.is_horizontal() {
            self.cells
                .get(usize::from(self.pen_row))
                .is_some_and(|r| r.iter().any(Option::is_some))
        } else {
            let c = usize::from(self.pen_col);
            self.cells
                .iter()
                .any(|r| r.get(c).is_some_and(Option::is_some))
        }
    }
}

/// The window and pen styles of a definition: `None` for a number that is 0 (or not defined),
/// which on an update leaves the window's as they are.
fn styles(window_style: u8, pen_style: u8) -> (Option<WindowAttrs>, Option<Pen>) {
    (
        WindowAttrs::predefined(window_style),
        predefined_pen(pen_style).map(|(attrs, color)| Pen { attrs, color }),
    )
}

/// One service's windows.
#[derive(Clone, Debug, Default)]
pub struct ServiceDecoder {
    windows: [Option<Window>; 8],
    current: Option<usize>,
    carry: Vec<u8>,
    /// A row completion indicator came after the last character (§9.9.1).
    completed: bool,
    /// Codes this decoder does not interpret (C2, C3, P16, reserved C1 codes, C0 codes other
    /// than NUL, ETX, BS, FF, CR and HCR).
    pub unknown: u64,
    /// Syntactic elements cut by the end of a packet (§6.3 says they shall not be).
    pub cut: u64,
}

impl ServiceDecoder {
    /// No windows.
    pub fn new() -> Self {
        Self::default()
    }

    /// The window with this id, if defined.
    pub fn window(&self, id: u8) -> Option<&Window> {
        self.windows.get(usize::from(id)).and_then(Option::as_ref)
    }

    /// The data of one service block of this service.
    pub fn feed(&mut self, data: &[u8]) {
        self.carry.extend_from_slice(data);
        let buf = std::mem::take(&mut self.carry);
        let mut i = 0;
        while i < buf.len() {
            let Some(n) = element_len(buf[i], buf.get(i + 1).copied()) else {
                break;
            };
            if i + n > buf.len() {
                break;
            }
            self.element(&buf[i..i + n]);
            i += n;
        }
        self.carry = buf[i..].to_vec();
    }

    /// The end of a packet: a partial element is discarded (§4.3.3).
    pub fn end_of_packet(&mut self) {
        if !self.carry.is_empty() {
            self.cut += 1;
            self.carry.clear();
        }
    }

    fn cur(&mut self) -> Option<&mut Window> {
        let c = self.current?;
        self.windows[c].as_mut()
    }

    fn each(&mut self, map: u8, f: impl Fn(&mut Option<Window>)) {
        for (i, w) in self.windows.iter_mut().enumerate() {
            if map & (1 << i) != 0 {
                f(w);
            }
        }
    }

    fn element(&mut self, e: &[u8]) {
        let Some(cmd) = Command::parse(e) else {
            if e[0] != 0x00 {
                self.unknown += 1;
            }
            return;
        };
        // a row completion indicator: anything but a character, SPC, SPA and an SPL within
        // the row (§9.9.1)
        match cmd {
            Command::Char(_) | Command::SetPenColor(_) | Command::SetPenAttributes(_) => {}
            Command::SetPenLocation { row, .. } => {
                if self.cur().is_some_and(|w| w.pen_row != row) {
                    self.completed = true;
                }
            }
            _ => self.completed = true,
        }
        match cmd {
            Command::Char(c) => {
                if c.is_transparent_space() {
                    self.put(' ', Some(Pen::CLEAR));
                } else if let Some(ch) = c.to_char() {
                    self.put(ch, None);
                }
            }
            Command::Etx => {}
            Command::Bs => {
                if let Some(w) = self.cur() {
                    w.backspace();
                }
            }
            Command::Ff => {
                if let Some(w) = self.cur() {
                    w.clear();
                    w.pen_row = 0;
                    w.pen_col = 0;
                }
            }
            Command::Cr => {
                if let Some(w) = self.cur() {
                    w.carriage_return();
                }
            }
            Command::Hcr => {
                if let Some(w) = self.cur() {
                    w.horizontal_carriage_return();
                }
            }
            Command::SetCurrentWindow(id) => {
                let id = usize::from(id.get());
                if self.windows[id].is_some() {
                    self.current = Some(id);
                }
            }
            Command::ClearWindows(m) => self.each(m.0, |w| {
                if let Some(w) = w {
                    w.clear();
                    w.pen_row = 0;
                    w.pen_col = 0;
                }
            }),
            Command::DisplayWindows(m) => self.each(m.0, |w| {
                if let Some(w) = w {
                    w.visible = true;
                }
            }),
            Command::HideWindows(m) => self.each(m.0, |w| {
                if let Some(w) = w {
                    w.visible = false;
                }
            }),
            Command::ToggleWindows(m) => self.each(m.0, |w| {
                if let Some(w) = w {
                    w.visible = !w.visible;
                }
            }),
            Command::DeleteWindows(m) => {
                if self.current.is_some_and(|c| m.0 & (1 << c) != 0) {
                    self.current = None;
                }
                self.each(m.0, |w| *w = None);
            }
            Command::Delay(_) | Command::DelayCancel => {}
            Command::Reset => {
                self.windows = Default::default();
                self.current = None;
            }
            Command::SetPenAttributes(p) => {
                if let Some(w) = self.cur() {
                    w.pen.attrs = p;
                }
            }
            Command::SetPenColor(c) => {
                if let Some(w) = self.cur() {
                    w.pen.color = c;
                }
            }
            Command::SetWindowAttributes(a) => {
                if let Some(w) = self.cur() {
                    let old = w.attrs;
                    w.attrs = a;
                    if (old.justify, old.print, old.scroll) != (a.justify, a.print, a.scroll) {
                        w.clear();
                        w.pen_row = 0;
                        w.pen_col = 0;
                    }
                }
            }
            Command::SetPenLocation { row, col } => {
                if let Some(w) = self.cur() {
                    w.pen_row = row.min(w.last_row());
                    w.pen_col = col.min(w.last_col());
                }
            }
            Command::DefineWindow(d) => self.define(d),
        }
    }

    fn define(&mut self, d: WindowDef) {
        let id = usize::from(d.id.get());
        match &mut self.windows[id] {
            Some(w) => {
                // unchanged: ignored; changed: updated, text and pen location kept, a style
                // applied where its number is not 0 (p.65-66)
                if w.def != d {
                    let (attrs, pen) = styles(d.window_style, d.pen_style);
                    w.def = d;
                    w.rows = d.rows;
                    w.cols = d.cols;
                    w.visible = d.visible;
                    w.anchor = d.anchor;
                    w.av = d.av;
                    w.ah = d.ah;
                    w.relative = d.relative;
                    w.priority = d.priority;
                    w.row_lock = d.row_lock;
                    w.col_lock = d.col_lock;
                    if let Some(a) = attrs {
                        w.attrs = a;
                    }
                    if let Some(p) = pen {
                        w.pen = p;
                    }
                    w.resize();
                }
            }
            slot @ None => *slot = Some(Window::new(d)),
        }
        self.current = Some(id);
    }

    /// A character at the pen location, with the window's pen (or `pen`), then the cursor
    /// moved.
    fn put(&mut self, ch: char, pen: Option<Pen>) {
        let completed = std::mem::take(&mut self.completed);
        let Some(w) = self.cur() else {
            return;
        };
        if completed && w.attrs.justify != Justify::Left && w.line_has_text() {
            // §9.9.1: a justified row is cleared when new text comes for it
            w.horizontal_carriage_return_keep_cursor();
        }
        let pen = pen.unwrap_or(w.pen);
        if let Some(c) = w.cell(w.pen_row, w.pen_col) {
            *c = Some(Cell { ch, pen });
        }
        w.advance();
    }

    /// The visible windows that show something (text, or a fill that is not transparent),
    /// in id order: `(window id, rows)`.
    pub fn screen(&self) -> Vec<(u8, Vec<ScreenRow>)> {
        self.windows
            .iter()
            .enumerate()
            .filter_map(|(i, w)| {
                let w = w.as_ref()?;
                if !w.visible {
                    return None;
                }
                let rows = w.text_rows();
                (!rows.is_empty() || w.attrs.fill_opacity != Opacity::Transparent)
                    .then_some((i as u8, rows))
            })
            .collect()
    }

    /// The visible text: every visible window's rows joined with `\n`, windows in id order.
    pub fn text(&self) -> String {
        self.screen()
            .iter()
            .flat_map(|(_, rows)| rows.iter().map(ScreenRow::text))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl Window {
    /// The current line erased, the cursor where it is (a justified row cleared for new
    /// text).
    fn horizontal_carriage_return_keep_cursor(&mut self) {
        let (r, c) = (self.pen_row, self.pen_col);
        self.horizontal_carriage_return();
        self.pen_row = r;
        self.pen_col = c;
    }
}

/// Decodes one service of a DTVCC stream fed construct by construct.
#[derive(Clone, Debug)]
pub struct Decoder {
    service: u8,
    reasm: Reassembler,
    /// The service's windows.
    pub svc: ServiceDecoder,
    packets: Vec<Vec<u8>>,
    /// Packets received.
    pub packets_in: u64,
}

impl Decoder {
    /// A decoder of `service`.
    pub fn new(service: super::ServiceNumber) -> Self {
        Self {
            service: service.get(),
            reasm: Reassembler::new(),
            svc: ServiceDecoder::new(),
            packets: Vec::new(),
            packets_in: 0,
        }
    }

    /// The reassembler's counters.
    pub fn reassembler(&self) -> &Reassembler {
        &self.reasm
    }

    /// One `cc_data()` construct of `cc_type` 2 or 3 (others are ignored). Returns whether the
    /// visible text changed.
    pub fn feed(&mut self, valid: bool, ty: u8, data: [u8; 2]) -> bool {
        self.reasm.feed(valid, ty, data, &mut self.packets);
        if self.packets.is_empty() {
            return false;
        }
        let before = self.svc.screen();
        for p in std::mem::take(&mut self.packets) {
            self.packets_in += 1;
            for b in blocks(&p) {
                if b.service == self.service {
                    self.svc.feed(b.data);
                }
            }
            self.svc.end_of_packet();
        }
        self.svc.screen() != before
    }
}

#[cfg(test)]
mod tests {
    use super::super::packet::Packer;
    use super::super::*;
    use super::*;

    fn run(elements: Vec<Vec<u8>>, d: &mut Decoder, seq: &mut u8) {
        let mut p = Packer::new(ServiceNumber::PRIMARY, elements);
        while let Some(k) = p.next_packet(64) {
            for (i, pair) in k.pairs(*seq).enumerate() {
                d.feed(true, if i == 0 { 3 } else { 2 }, pair);
            }
            *seq = (*seq + 1) & 3;
        }
    }

    fn text(s: &str, out: &mut Vec<Vec<u8>>) {
        for c in s.chars() {
            out.push(Command::Char(Char708::from_char(c).unwrap()).bytes());
        }
    }

    fn def(id: u8, visible: bool) -> WindowDef {
        WindowDef {
            id: WindowId::new(id).unwrap(),
            priority: 0,
            anchor: Anchor::BottomCenter,
            relative: false,
            av: 74,
            ah: 104,
            rows: 2,
            cols: 32,
            row_lock: true,
            col_lock: true,
            visible,
            window_style: 2,
            pen_style: 1,
        }
    }

    /// The commands given straight to a service decoder.
    fn service(cmds: &[Command]) -> ServiceDecoder {
        let mut s = ServiceDecoder::new();
        for c in cmds {
            s.feed(&c.bytes());
        }
        s
    }

    fn chars(s: &str) -> Vec<Command> {
        s.chars()
            .map(|c| Command::Char(Char708::from_char(c).unwrap()))
            .collect()
    }

    #[test]
    fn pop_on_with_two_windows() {
        let mut d = Decoder::new(ServiceNumber::PRIMARY);
        let mut seq = 0;
        let mut load = vec![
            Command::DeleteWindows(WindowId::new(1).unwrap().map()).bytes(),
            Command::DefineWindow(def(1, false)).bytes(),
            Command::SetPenLocation { row: 1, col: 3 }.bytes(),
            Command::SetPenAttributes(PenAttrs::plain(true, false)).bytes(),
        ];
        text("Šé…♪", &mut load);
        load.push(Command::Etx.bytes());
        run(load, &mut d, &mut seq);
        assert_eq!(d.svc.text(), "", "hidden");
        let w = d.svc.window(1).unwrap();
        assert_eq!((w.av, w.ah, w.relative, w.priority), (74, 104, false, 0));
        assert_eq!(w.text_rows()[0].text(), "Šé…♪");
        assert_eq!((w.text_rows()[0].row, w.text_rows()[0].col), (1, 3));
        assert!(w.text_rows()[0].cells[0].pen.attrs.italics);
        // window style 2 and pen style 1 of the definition
        assert_eq!(w.attrs, WindowAttrs::POP_ON);
        assert_eq!(w.text_rows()[0].cells[0].pen.color, PenColor::NTSC);
        run(
            vec![
                Command::DeleteWindows(WindowId::new(0).unwrap().map()).bytes(),
                Command::DisplayWindows(WindowId::new(1).unwrap().map()).bytes(),
            ],
            &mut d,
            &mut seq,
        );
        assert_eq!(d.svc.text(), "Šé…♪");
        run(
            vec![Command::DeleteWindows(WindowId::new(1).unwrap().map()).bytes()],
            &mut d,
            &mut seq,
        );
        assert_eq!(d.svc.text(), "");
        assert_eq!(d.reassembler().seq_breaks, 0);
        assert_eq!(d.svc.unknown, 0);
    }

    #[test]
    fn roll_up_and_other_services() {
        let mut d = Decoder::new(ServiceNumber::PRIMARY);
        let mut seq = 0;
        let def = WindowDef {
            anchor: Anchor::BottomLeft,
            ah: 0,
            visible: true,
            window_style: 5,
            id: WindowId::ZERO,
            ..def(0, true)
        };
        for line in ["one", "two", "three"] {
            let mut e = vec![
                Command::DefineWindow(def).bytes(),
                Command::SetPenLocation { row: 1, col: 0 }.bytes(),
                Command::Cr.bytes(),
            ];
            text(line, &mut e);
            run(e, &mut d, &mut seq);
        }
        assert_eq!(d.svc.text(), "two\nthree");
        // window style 5: word wrap on in the table, reported, not acted on (§8.4.8)
        assert!(d.svc.window(0).unwrap().attrs.wordwrap);
        // another service's blocks are not ours
        let mut p = Packer::new(ServiceNumber::new(2).unwrap(), vec![Command::Ff.bytes()]);
        let k = p.next_packet(64).unwrap();
        for (i, pair) in k.pairs(seq).enumerate() {
            d.feed(true, if i == 0 { 3 } else { 2 }, pair);
        }
        assert_eq!(d.svc.text(), "two\nthree");
    }

    /// Window styles and pen styles: 0 on create is style 1 (black fill, white on black),
    /// a style number on an update replaces the attributes, 0 on an update keeps them, and a
    /// repeated definition is ignored (§8.10.5.2, Tables 26 and 27).
    #[test]
    fn definitions_and_predefined_styles() {
        let d0 = WindowDef {
            window_style: 0,
            pen_style: 0,
            ..def(3, true)
        };
        let mut s = service(&[Command::DefineWindow(d0)]);
        let w = s.window(3).unwrap();
        assert_eq!(w.attrs, WindowAttrs::predefined(1).unwrap());
        assert_eq!(w.pen(), Pen::DEFAULT);
        // a solid fill shows with no text in it
        assert_eq!(s.screen(), [(3, vec![])]);
        let red = PenColor {
            fg: Color::new(3, 0, 0).unwrap(),
            ..PenColor::NTSC
        };
        for c in [
            Command::SetPenColor(red),
            Command::SetPenLocation { row: 1, col: 4 },
        ] {
            s.feed(&c.bytes());
        }
        // an update with styles 0: attributes, pen and pen location kept
        let moved = WindowDef { av: 50, ..d0 };
        s.feed(&Command::DefineWindow(moved).bytes());
        let w = s.window(3).unwrap();
        assert_eq!((w.av, w.pen().color, w.pen_location()), (50, red, (1, 4)));
        assert_eq!(w.attrs, WindowAttrs::predefined(1).unwrap());
        // an update with window style 7 and pen style 6
        let styled = WindowDef {
            window_style: 7,
            pen_style: 6,
            ..moved
        };
        s.feed(&Command::DefineWindow(styled).bytes());
        let w = s.window(3).unwrap();
        assert_eq!(w.attrs, WindowAttrs::predefined(7).unwrap());
        let (pa, pc) = predefined_pen(6).unwrap();
        assert_eq!(
            w.pen(),
            Pen {
                attrs: pa,
                color: pc
            }
        );
        // the same definition again changes nothing, even after an SWA
        s.feed(&Command::SetWindowAttributes(WindowAttrs::POP_ON).bytes());
        s.feed(&Command::DefineWindow(styled).bytes());
        assert_eq!(s.window(3).unwrap().attrs, WindowAttrs::POP_ON);
    }

    /// Each character takes the pen in effect: every SPA and SPC field is kept per cell.
    #[test]
    fn every_pen_field_is_kept_per_cell() {
        let p1 = PenAttrs {
            size: PenSize::Large,
            font: 6,
            tag: 8,
            offset: Offset::Superscript,
            italics: true,
            underline: true,
            edge: Edge::RightDropShadow,
        };
        let c1 = PenColor {
            fg: Color::new(3, 3, 0).unwrap(),
            fg_opacity: Opacity::Flash,
            bg: Color::new(0, 0, 1).unwrap(),
            bg_opacity: Opacity::Translucent,
            edge: Color::new(1, 1, 1).unwrap(),
        };
        let mut cmds = vec![
            Command::DefineWindow(def(0, true)),
            Command::SetPenLocation { row: 0, col: 0 },
        ];
        cmds.extend(chars("a"));
        cmds.push(Command::SetPenAttributes(p1));
        cmds.push(Command::SetPenColor(c1));
        cmds.extend(chars("b"));
        // a transparent space: no foreground or background
        cmds.push(Command::Char(Char708(CharCode::Ext(0x20))));
        cmds.extend(chars("c"));
        let s = service(&cmds);
        let rows = s.window(0).unwrap().text_rows();
        let cells = &rows[0].cells;
        assert_eq!(rows[0].text(), "ab c");
        assert_eq!(cells[0].pen, Pen::DEFAULT);
        assert_eq!(
            cells[1].pen,
            Pen {
                attrs: p1,
                color: c1
            }
        );
        assert_eq!(cells[2].pen, Pen::CLEAR);
        assert_eq!(
            cells[3].pen,
            Pen {
                attrs: p1,
                color: c1
            }
        );
    }

    /// Table 24: where each print direction writes and where a CR goes, with the scroll at
    /// the last line.
    #[test]
    fn print_and_scroll_directions() {
        use Direction::*;
        let win = WindowDef {
            rows: 3,
            cols: 4,
            ..def(0, true)
        };
        let grid = |s: &ServiceDecoder| -> Vec<String> {
            let w = s.window(0).unwrap();
            (0..w.rows)
                .map(|r| {
                    (0..w.cols)
                        .map(|c| w.cells[usize::from(r)][usize::from(c)].map_or('.', |x| x.ch))
                        .collect()
                })
                .collect()
        };
        let attrs = |print, scroll| WindowAttrs {
            print,
            scroll,
            ..WindowAttrs::POP_ON
        };
        // (print, scroll, start (row, col), text with CRs, grid)
        type Case = (
            Direction,
            Direction,
            (u8, u8),
            &'static str,
            [&'static str; 3],
        );
        let cases: [Case; 8] = [
            (
                LeftToRight,
                BottomToTop,
                (0, 0),
                "ab\rcd\ref\rg",
                ["cd..", "ef..", "g..."],
            ),
            (
                LeftToRight,
                TopToBottom,
                (2, 0),
                "ab\rcd\ref\rg",
                ["g...", "ef..", "cd.."],
            ),
            (
                RightToLeft,
                BottomToTop,
                (0, 3),
                "ab\rcd",
                ["..ba", "..dc", "...."],
            ),
            (
                RightToLeft,
                TopToBottom,
                (2, 3),
                "ab\rcd",
                ["....", "..dc", "..ba"],
            ),
            (
                TopToBottom,
                LeftToRight,
                (0, 3),
                "ab\rcd",
                ["..ca", "..db", "...."],
            ),
            (
                TopToBottom,
                RightToLeft,
                (0, 0),
                "ab\rcd",
                ["ac..", "bd..", "...."],
            ),
            (
                BottomToTop,
                LeftToRight,
                (2, 3),
                "ab\rcd",
                ["....", "..db", "..ca"],
            ),
            (
                BottomToTop,
                RightToLeft,
                (2, 0),
                "ab\rcd\rxy\rz\rq",
                ["....", "dy..", "cxzq"],
            ),
        ];
        for (print, scroll, (r, c), t, want) in cases {
            let mut cmds = vec![
                Command::DefineWindow(win),
                Command::SetWindowAttributes(attrs(print, scroll)),
                Command::SetPenLocation { row: r, col: c },
            ];
            for ch in t.chars() {
                cmds.push(if ch == '\r' {
                    Command::Cr
                } else {
                    Command::Char(Char708::from_char(ch).unwrap())
                });
            }
            let s = service(&cmds);
            assert_eq!(grid(&s), want, "{print:?} / {scroll:?}");
        }
        // HCR erases the line, BS the character before the cursor
        let mut cmds = vec![Command::DefineWindow(win)];
        cmds.extend(chars("abc"));
        cmds.push(Command::Bs);
        let s = service(&cmds);
        assert_eq!(grid(&s), ["ab..", "....", "...."]);
        let mut cmds = vec![Command::DefineWindow(win)];
        cmds.extend(chars("abc"));
        cmds.push(Command::Hcr);
        cmds.extend(chars("x"));
        assert_eq!(grid(&service(&cmds)), ["x...", "....", "...."]);
    }

    /// §9.9.1: a new justification clears the window; in a centered window new text for a row
    /// that has text after a row completion indicator replaces it, and an SPA or SPC within
    /// the row does not complete it.
    #[test]
    fn justified_rows() {
        let centered = WindowAttrs {
            justify: Justify::Center,
            ..WindowAttrs::POP_ON
        };
        let mut cmds = vec![Command::DefineWindow(def(0, true))];
        cmds.extend(chars("left"));
        cmds.push(Command::SetWindowAttributes(centered));
        let s = service(&cmds);
        assert_eq!(s.text(), "", "a new justification clears the window");
        let mut cmds = vec![
            Command::DefineWindow(def(0, true)),
            Command::SetWindowAttributes(centered),
        ];
        cmds.extend(chars("ab"));
        cmds.push(Command::SetPenAttributes(PenAttrs::plain(true, false)));
        cmds.extend(chars("cd"));
        let s = service(&cmds);
        assert_eq!(s.text(), "abcd", "SPA within the row");
        let mut cmds = cmds.clone();
        cmds.push(Command::Etx);
        cmds.push(Command::SetPenLocation { row: 0, col: 0 });
        cmds.extend(chars("xy"));
        assert_eq!(
            service(&cmds).text(),
            "xy",
            "new text after ETX replaces the row"
        );
        // a left-justified window keeps it
        let mut cmds = vec![Command::DefineWindow(def(0, true))];
        cmds.extend(chars("ab"));
        cmds.push(Command::Etx);
        cmds.push(Command::SetPenLocation { row: 0, col: 1 });
        cmds.extend(chars("x"));
        assert_eq!(service(&cmds).text(), "ax");
    }

    /// Text tag 15 is kept with its tag, for a renderer to leave out.
    #[test]
    fn text_not_to_be_displayed() {
        let mut cmds = vec![Command::DefineWindow(def(0, true))];
        cmds.extend(chars("a"));
        cmds.push(Command::SetPenAttributes(PenAttrs {
            tag: 15,
            ..PenAttrs::plain(false, false)
        }));
        cmds.extend(chars("b"));
        let s = service(&cmds);
        let rows = s.window(0).unwrap().text_rows();
        assert!(!rows[0].cells[0].pen.hidden());
        assert!(rows[0].cells[1].pen.hidden());
    }
}
