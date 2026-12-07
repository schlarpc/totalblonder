//! The program's closed captions, decoded for the page: every CEA-608 channel (CC1 to CC4)
//! and every CEA-708 service the pictures' `cc_data()` carry, with `tb-captions`' decoders,
//! and the screen of the one the viewer chose, timed by the picture it changed with.
//!
//! - **Order.** `cc_data()` is taken in display order: "the decoder reorders cc_data() with
//!   the pictures before extracting" the caption channel packets (CTA-708-E §4.3.3 NOTE), and
//!   CEA-608 pairs are one per field in the order the fields are shown (CTA-608-E §4.1).
//!   MPEG-2 frames come out of the decoder in display order with their picture's constructs
//!   ([`Captions::shown`]). H.264 access units come in decoding order
//!   ([`Captions::coded`]): they wait, sorted by PTS, until no later access unit can be shown
//!   before them, which is when the DTS of the access unit being decoded is at or past their
//!   PTS (H.222.0 §2.4.3.7: a picture is decoded at its DTS and shown at its PTS, at or after
//!   it; DTS increase in decoding order); without DTS, when more than [`REORDER`] wait.
//! - **Time.** An update of the chosen service's screen ([`Update`]) carries the PTS of the
//!   picture whose captions made it: the page shows it with that picture, not when it
//!   arrived (the caption follows the frame displayed).
//! - **Which services are there.** A CEA-608 channel is present once a caption command of a
//!   caption style was sent on it (RCL, RU2 to RU4, RDC: CTA-608-E Table 52, §8.4; text mode
//!   and XDS are not captions). A CEA-708 service is present once a service block of it came
//!   (CTA-708-E §6.2). The PMT's `caption_service_descriptor` names the services it announces
//!   ([`crate::program`]); the list is both.
//! - **What is drawn** is what the decoders keep (`tb_captions::cea608::decode`,
//!   `tb_captions::cea708::decode`): CEA-608 rows 1 to 15 of 32 columns in pop-on, roll-up
//!   and paint-on, each character with its color, italics, underline, flash and background
//!   color and opacity; CEA-708's visible windows with their anchor, position, size,
//!   priority, justification, directions, fill and border, each character with its pen
//!   (colors and opacities, edge, font style, size, offset, italics, underline, text tag).
//!   The JSON is [`Captions::screen`]'s; `web/captions.js` draws it. Smooth scrolling and
//!   the display effects (fade, wipe) are not drawn.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;

use tb_captions::ccdata::Parser;
use tb_captions::cea608::decode::{Attrs as Attrs608, BgOpacity, Decoder as Decoder608};
use tb_captions::cea608::{Channel, Field, Pair};
use tb_captions::cea708::decode::{Pen, ServiceDecoder};
use tb_captions::cea708::packet::blocks;

/// Pictures waiting for their display order when no DTS says when to stop waiting: more than
/// the 16 frames an H.264 decoded picture buffer may hold (H.264 A.3.1 item h, `max_dec_frame_buffering`).
pub const REORDER: usize = 17;

/// The screen of no service.
const OFF: &str = r#"{"kind":"off"}"#;

/// Updates waiting for the page: one per picture at most; a page that does not take them
/// loses the oldest.
const MAX_UPDATES: usize = 256;

/// A caption service the viewer may choose.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Service {
    /// CEA-608 channel 1 to 4 (CC1 to CC4, CTA-608-E §4.1 Table 1).
    Cc(u8),
    /// CEA-708 service 1 to 63 (CTA-708-E §6.1).
    Dtvcc(u8),
}

impl Service {
    /// The name the page and the embedding window use: `cc1` to `cc4`, `s1` to `s63`.
    pub fn id(self) -> String {
        match self {
            Self::Cc(n) => format!("cc{n}"),
            Self::Dtvcc(n) => format!("s{n}"),
        }
    }

    /// A service from its name, if it names one.
    pub fn parse(id: &str) -> Option<Self> {
        if let Some(n) = id.strip_prefix("cc") {
            let n: u8 = n.parse().ok()?;
            (1..=4).contains(&n).then_some(Self::Cc(n))
        } else if let Some(n) = id.strip_prefix('s') {
            let n: u8 = n.parse().ok()?;
            (1..=63).contains(&n).then_some(Self::Dtvcc(n))
        } else {
            None
        }
    }

    /// A service from its number in the module's interface (`tb_select_captions`): 1 to 4
    /// CC1 to CC4, 0x100 + n CEA-708 service n.
    pub fn from_code(code: u32) -> Option<Self> {
        match code {
            1..=4 => Some(Self::Cc(code as u8)),
            0x101..=0x13F => Some(Self::Dtvcc((code - 0x100) as u8)),
            _ => None,
        }
    }
}

/// A change of the chosen service's screen, for the page.
#[derive(Clone, Debug, PartialEq)]
pub struct Update {
    /// The PTS of the picture it comes with (90 kHz), or -1 when not known.
    pub pts: f64,
    /// The choice it belongs to (a new choice makes the earlier updates stale).
    pub generation: u32,
    /// The screen, as JSON (see [`Captions::screen`]).
    pub screen: String,
}

/// The program's caption decoders.
#[derive(Debug)]
pub struct Captions {
    /// H.264 pictures waiting for display order: (pts, constructs).
    waiting: Vec<(f64, Vec<u8>)>,
    parser: Parser,
    cc: [Decoder608; 4],
    services: BTreeMap<u8, ServiceDecoder>,
    /// CC1 to CC4 seen.
    seen_608: [bool; 4],
    /// CEA-708 services seen, bit n for service n.
    seen_708: u64,
    chosen: Option<Service>,
    generation: u32,
    /// The chosen service's last screen sent.
    last: String,
    /// The PTS of the last picture taken.
    last_pts: f64,
    /// Updates for the page.
    pub out: VecDeque<Update>,
    /// The services seen changed since the session last looked.
    pub seen_changed: bool,
}

impl Default for Captions {
    fn default() -> Self {
        Self::new()
    }
}

impl Captions {
    /// Nothing decoded, captions off.
    pub fn new() -> Self {
        Self {
            waiting: Vec::new(),
            parser: Parser::new(),
            cc: [Channel::Cc1, Channel::Cc2, Channel::Cc3, Channel::Cc4].map(Decoder608::new),
            services: BTreeMap::new(),
            seen_608: [false; 4],
            seen_708: 0,
            chosen: None,
            generation: 0,
            last: OFF.to_owned(),
            last_pts: -1.0,
            out: VecDeque::new(),
            seen_changed: false,
        }
    }

    /// Forgets the captions decoded (a jump in the stream), keeping the choice and the
    /// services seen; an empty screen goes to the page.
    pub fn reset(&mut self) {
        let chosen = self.chosen;
        let (seen_608, seen_708, generation) = (self.seen_608, self.seen_708, self.generation);
        *self = Self::new();
        self.seen_608 = seen_608;
        self.seen_708 = seen_708;
        self.generation = generation;
        self.chosen = chosen;
        self.emit(-1.0);
    }

    /// The service chosen, if any.
    pub fn chosen(&self) -> Option<Service> {
        self.chosen
    }

    /// The services seen in the pictures so far, CEA-608 channels first.
    pub fn seen(&self) -> Vec<Service> {
        let mut v: Vec<Service> = (0..4u8)
            .filter(|&i| self.seen_608[usize::from(i)])
            .map(|i| Service::Cc(i + 1))
            .collect();
        v.extend(
            (1..=63u8)
                .filter(|&n| self.seen_708 & (1 << n) != 0)
                .map(Service::Dtvcc),
        );
        v
    }

    /// Chooses a service (None: off). Its screen as it stands goes to the page at once, with
    /// the time of the last picture taken: what that picture shows.
    pub fn choose(&mut self, s: Option<Service>) {
        if s == self.chosen {
            return;
        }
        self.chosen = s;
        self.generation = self.generation.wrapping_add(1);
        self.last.clear();
        self.out.clear();
        self.emit(self.last_pts);
    }

    /// A frame shown, in display order (MPEG-2), with its picture's constructs.
    pub fn shown(&mut self, pts: f64, cc: &[u8]) {
        self.take(pts, cc);
    }

    /// An access unit in decoding order (H.264), with its PTS, the DTS of its PES packet if
    /// it had one, and its constructs.
    pub fn coded(&mut self, pts: f64, dts: Option<i64>, cc: Vec<u8>) {
        self.waiting.push((pts, cc));
        // (stable: equal times keep their decoding order)
        self.waiting.sort_by(|a, b| a.0.total_cmp(&b.0));
        let ready = match dts {
            Some(d) => self.waiting.partition_point(|w| w.0 <= d as f64),
            None => 0,
        };
        let ready = ready.max(self.waiting.len().saturating_sub(REORDER));
        let now: Vec<(f64, Vec<u8>)> = self.waiting.drain(..ready).collect();
        for (pts, cc) in now {
            self.take(pts, &cc);
        }
    }

    /// One picture's constructs, in display order.
    fn take(&mut self, pts: f64, cc: &[u8]) {
        if pts >= 0.0 {
            self.last_pts = pts;
        }
        if cc.is_empty() {
            return;
        }
        let parsed = self.parser.picture(cc);
        for (field, raw) in parsed.cea608 {
            if let Some(ch) = caption_style_command(field, raw)
                && !self.seen_608[ch]
            {
                self.seen_608[ch] = true;
                self.seen_changed = true;
            }
            let k = field.index() * 2;
            for d in &mut self.cc[k..k + 2] {
                d.feed(raw);
            }
        }
        for packet in &parsed.dtvcc {
            for b in blocks(packet) {
                if !(1..=63).contains(&b.service) || b.data.is_empty() {
                    continue;
                }
                if self.seen_708 & (1 << b.service) == 0 {
                    self.seen_708 |= 1 << b.service;
                    self.seen_changed = true;
                }
                self.services.entry(b.service).or_default().feed(b.data);
            }
            // a partial element is discarded at the end of a packet (§4.3.3)
            for d in self.services.values_mut() {
                d.end_of_packet();
            }
        }
        self.emit(pts);
    }

    /// Sends the chosen service's screen if it changed.
    fn emit(&mut self, pts: f64) {
        let screen = self.screen();
        if screen == self.last {
            return;
        }
        self.last.clone_from(&screen);
        self.out.push_back(Update {
            pts,
            generation: self.generation,
            screen,
        });
        while self.out.len() > MAX_UPDATES {
            self.out.pop_front();
        }
    }

    /// The chosen service's screen as JSON:
    /// - off: `{"kind":"off"}`;
    /// - CEA-608: `{"kind":"608","rows":[{"row":1-15,"col":0-31,"spans":[...]}]}`;
    /// - CEA-708: `{"kind":"708","windows":[{"id":0-7,"priority":0-7,"anchor":0-8,"av":..,
    ///   "ah":..,"relative":bool,"rows":n,"cols":n,"justify":0-3,"print":0-3,"scroll":0-3,
    ///   "ww":bool,"effect":0-2,"ed":0-3,"es":0-15,"fill":"#rrggbb","fo":0-3,"border":0-5,
    ///   "bc":"#rrggbb","lines":[{"row":..,"col":..,"spans":[...]}]}]}` (the values are
    ///   CTA-708-E's codes, §8.10.5.8);
    ///
    /// a span being `{"t":"text","i":italic,"u":underline,"fg":"#rrggbb","fo":0-3,
    /// "bg":"#rrggbb","bo":0-3,"edge":0-5,"ec":"#rrggbb","font":0-7,"size":0-2,"off":0-2,
    /// "tag":0-15}`: opacities as CTA-708-E codes them (0 solid, 1 flash, 2 translucent, 3
    /// transparent; §8.10.5.10), edge type, font style, pen size and offset likewise
    /// (§8.10.5.9). A CEA-608 span has its color (Table 30's for the eight names, so the two
    /// services look alike), flash as opacity 1, its background's color and opacity
    /// (semi-transparent as translucent), and the rest at pen style 1's values.
    pub fn screen(&self) -> String {
        let mut s = String::new();
        match self.chosen {
            None => s.push_str(OFF),
            Some(Service::Cc(n)) => {
                s.push_str(r#"{"kind":"608","rows":["#);
                let rows: Vec<Row> = self.cc[usize::from(n - 1)]
                    .screen()
                    .iter()
                    .map(|r| Row {
                        row: r.row,
                        col: r.col,
                        cells: r
                            .cells
                            .iter()
                            .map(|c| (c.ch, SpanStyle::of_608(&c.style)))
                            .collect(),
                    })
                    .collect();
                rows_json(&mut s, &rows);
                s.push_str("]}");
            }
            Some(Service::Dtvcc(n)) => {
                s.push_str(r#"{"kind":"708","windows":["#);
                if let Some(d) = self.services.get(&n) {
                    for (k, (id, rows)) in d.screen().iter().enumerate() {
                        let Some(w) = d.window(*id) else { continue };
                        if k > 0 {
                            s.push(',');
                        }
                        let a = &w.attrs;
                        let _ = write!(
                            s,
                            r#"{{"id":{id},"priority":{},"anchor":{},"av":{},"ah":{},"relative":{},"rows":{},"cols":{},"justify":{},"print":{},"scroll":{},"ww":{},"effect":{},"ed":{},"es":{},"fill":"{}","fo":{},"border":{},"bc":"{}","lines":["#,
                            w.priority,
                            w.anchor as u8,
                            w.av,
                            w.ah,
                            w.relative,
                            w.rows,
                            w.cols,
                            a.justify as u8,
                            a.print as u8,
                            a.scroll as u8,
                            a.wordwrap,
                            a.effect as u8,
                            a.effect_dir as u8,
                            a.effect_speed,
                            css(a.fill.rgb()),
                            a.fill_opacity as u8,
                            a.border as u8,
                            css(a.border_color.rgb()),
                        );
                        let rows: Vec<Row> = rows
                            .iter()
                            .map(|r| Row {
                                row: r.row,
                                col: r.col,
                                cells: r
                                    .cells
                                    .iter()
                                    .map(|c| (c.ch, SpanStyle::of_708(&c.pen)))
                                    .collect(),
                            })
                            .collect();
                        rows_json(&mut s, &rows);
                        s.push_str("]}");
                    }
                }
                s.push_str("]}");
            }
        }
        s
    }
}

/// The CSS color of a CTA-708-E color (§8.8): each two-bit level to 8 bits. Table 31 names the
/// levels: 1 "dark" (Gray is (1,1,1)), 2 the color itself (White, Red, ... of Table 30, the
/// colors of CEA-608 and of predefined pen style 1), 3 "bright"; so 2 is drawn near full
/// intensity (0xE0) for white to read as white, 3 at full, 1 at half.
fn css((r, g, b): (u8, u8, u8)) -> String {
    const LEVEL: [u8; 4] = [0x00, 0x80, 0xE0, 0xFF];
    let l = |v: u8| LEVEL[usize::from(v & 3)];
    format!("#{:02x}{:02x}{:02x}", l(r), l(g), l(b))
}

/// How a run of characters is drawn (see [`Captions::screen`]).
#[derive(Clone, Debug, PartialEq, Eq)]
struct SpanStyle {
    italic: bool,
    underline: bool,
    fg: String,
    fg_opacity: u8,
    bg: String,
    bg_opacity: u8,
    edge: u8,
    edge_color: String,
    font: u8,
    size: u8,
    offset: u8,
    tag: u8,
}

impl SpanStyle {
    fn of_608(a: &Attrs608) -> Self {
        Self {
            italic: a.italic,
            underline: a.underline,
            fg: css(a.fg.rgb2()),
            fg_opacity: u8::from(a.flash),
            bg: css(a.bg.rgb2()),
            bg_opacity: match a.bg_opacity {
                BgOpacity::Opaque => 0,
                BgOpacity::SemiTransparent => 2,
                BgOpacity::Transparent => 3,
            },
            edge: 0,
            edge_color: css((0, 0, 0)),
            font: 0,
            size: 1,
            offset: 1,
            tag: 0,
        }
    }

    fn of_708(p: &Pen) -> Self {
        Self {
            italic: p.attrs.italics,
            underline: p.attrs.underline,
            fg: css(p.color.fg.rgb()),
            fg_opacity: p.color.fg_opacity as u8,
            bg: css(p.color.bg.rgb()),
            bg_opacity: p.color.bg_opacity as u8,
            edge: p.attrs.edge as u8,
            edge_color: css(p.color.edge.rgb()),
            font: p.attrs.font,
            size: p.attrs.size as u8,
            offset: p.attrs.offset as u8,
            tag: p.attrs.tag,
        }
    }
}

/// A row of either service with each character's style.
struct Row {
    row: u8,
    col: u8,
    cells: Vec<(char, SpanStyle)>,
}

/// The channel (0 to 3: CC1 to CC4) a CEA-608 pair addresses, if it is a command that starts
/// a caption style: RCL, RU2, RU3, RU4 or RDC (CTA-608-E Table 52; on field 2 with the first
/// byte 0x15 / 0x1D, §8.4 and B.11.6). Text mode (TR, RTD) and XDS are not captions.
fn caption_style_command(field: Field, raw: [u8; 2]) -> Option<usize> {
    let pair = Pair::check(raw).ok()?;
    let [a, b] = pair.values();
    let misc = match field {
        Field::One => [0x14, 0x1C],
        Field::Two => [0x15, 0x1D],
    };
    let second = a == misc[1];
    (misc.contains(&a) && matches!(b, 0x20 | 0x25 | 0x26 | 0x27 | 0x29))
        .then(|| field.index() * 2 + usize::from(second))
}

fn rows_json(s: &mut String, rows: &[Row]) {
    for (k, r) in rows.iter().enumerate() {
        if k > 0 {
            s.push(',');
        }
        let _ = write!(s, r#"{{"row":{},"col":{},"spans":["#, r.row, r.col);
        let mut i = 0;
        while i < r.cells.len() {
            let style = &r.cells[i].1;
            let mut j = i;
            let mut text = String::new();
            while j < r.cells.len() && r.cells[j].1 == *style {
                text.push(r.cells[j].0);
                j += 1;
            }
            if i > 0 {
                s.push(',');
            }
            s.push_str(r#"{"t":"#);
            json_string(s, &text);
            let _ = write!(
                s,
                r#","i":{},"u":{},"fg":"{}","fo":{},"bg":"{}","bo":{},"edge":{},"ec":"{}","font":{},"size":{},"off":{},"tag":{}}}"#,
                style.italic,
                style.underline,
                style.fg,
                style.fg_opacity,
                style.bg,
                style.bg_opacity,
                style.edge,
                style.edge_color,
                style.font,
                style.size,
                style.offset,
                style.tag
            );
            i = j;
        }
        s.push_str("]}");
    }
}

/// `text` as a JSON string (RFC 8259 §7).
pub fn json_string(s: &mut String, text: &str) {
    s.push('"');
    for c in text.chars() {
        match c {
            '"' => s.push_str("\\\""),
            '\\' => s.push_str("\\\\"),
            c if u32::from(c) < 0x20 => {
                let _ = write!(s, "\\u{:04x}", u32::from(c));
            }
            c => s.push(c),
        }
    }
    s.push('"');
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]
mod tests {
    use super::*;
    use tb_captions::ccdata::construct_608;
    use tb_captions::cea608::{Char608, Code, Misc, Redundancy, Row, Units, push_row};
    use tb_captions::schedule::{Presentation, RollUpRows};
    use tb_captions::{Captioner, CaptionerCfg, Track};
    use tb_subtitles::{Cue, Millis, SpanStyle};

    /// 29.97 Hz: a frame period in 90 kHz ticks.
    const FRAME: f64 = 3003.0;
    const T0: f64 = 90_000.0;

    /// The `cc_data()` of `n` interlaced pictures (two fields each, top first) from the
    /// server's own captioner: track 0 (CC1 and service 1) pop-on, track 1 (CC3 and service
    /// 2) roll-up of two rows.
    fn pictures(n: usize) -> Vec<Vec<u8>> {
        let mut c = Captioner::new(CaptionerCfg::new(vec![
            Track::primary(Presentation::PopOn),
            Track::secondary(Presentation::RollUp(RollUpRows::Two)),
        ]))
        .unwrap();
        c.add_cues(
            0,
            &[
                Cue::plain(Millis(1000), Millis(2000), &["Hello", "world"]),
                Cue::plain(Millis(2500), Millis(3000), &["Bye"]),
            ],
        );
        c.add_cues(
            1,
            &[
                Cue::plain(Millis(500), Millis(1500), &["uno"]),
                Cue::plain(Millis(1500), Millis(2500), &["dos"]),
            ],
        );
        let mut out = Vec::new();
        (0..n)
            .map(|_| {
                c.picture(2, Some(true), &mut out);
                out.clone()
            })
            .collect()
    }

    /// The text of a screen's JSON: rows (CEA-608) or windows' lines (CEA-708) joined with
    /// `\n`, spans concatenated, trailing spaces dropped.
    fn text(screen: &str) -> String {
        let mut lines = Vec::new();
        for row in screen.split(r#"{"row":"#).skip(1) {
            let mut line = String::new();
            for span in row.split(r#"{"t":""#).skip(1) {
                line.push_str(&span[..span.find('"').unwrap()]);
            }
            lines.push(line.trim_end().to_owned());
        }
        lines.join("\n")
    }

    /// (picture, text) of each update, the picture by its PTS.
    fn changes(c: &mut Captions) -> Vec<(usize, String)> {
        c.out
            .drain(..)
            .map(|u| (((u.pts - T0) / FRAME).round() as usize, text(&u.screen)))
            .collect()
    }

    fn run_shown(service: Service, pics: &[Vec<u8>]) -> Vec<(usize, String)> {
        let mut c = Captions::new();
        c.choose(Some(service));
        c.out.clear();
        for (k, cc) in pics.iter().enumerate() {
            c.shown(T0 + FRAME * k as f64, cc);
        }
        changes(&mut c)
    }

    /// The picture a cue time falls in.
    fn at(ms: f64) -> usize {
        (ms * 90.0 / FRAME).floor() as usize
    }

    /// Each service's screen changes with the picture whose captions change it: CC1 and
    /// service 1 pop on at the cue's start and go at its end (CTA-608-E B.11.2: the EOC on
    /// the frame the caption appears), CC3 and service 2 roll up a row at each cue. Every
    /// update carries that picture's PTS. The tolerance is one picture: a CEA-608 command
    /// goes in one of the picture's fields and a CEA-708 packet may end in the next picture.
    #[test]
    fn each_service_changes_with_the_picture_that_carries_it() {
        let pics = pictures(at(3500.0));
        let near = |got: &[(usize, String)], want: &[(f64, &str)], what: &str| {
            let g: Vec<&str> = got.iter().map(|(_, t)| t.as_str()).collect();
            let w: Vec<&str> = want.iter().map(|(_, t)| *t).collect();
            assert_eq!(g, w, "{what}");
            for ((p, t), (ms, _)) in got.iter().zip(want) {
                assert!(
                    p.abs_diff(at(*ms)) <= 1,
                    "{what}: {t:?} with picture {p}, cue at {}",
                    at(*ms)
                );
            }
        };
        let pop = [
            (1000.0, "Hello\nworld"),
            (2000.0, ""),
            (2500.0, "Bye"),
            (3000.0, ""),
        ];
        near(&run_shown(Service::Cc(1), &pics), &pop, "CC1");
        near(&run_shown(Service::Dtvcc(1), &pics), &pop, "service 1");
        // roll-up: each row shows as its characters come (CTA-608-E §9.1, CTA-708-E §8.11.1);
        // the first change of each cue is with the picture of its time, the row complete a
        // few pictures later
        for (service, what) in [(Service::Cc(3), "CC3"), (Service::Dtvcc(2), "service 2")] {
            let got = run_shown(service, &pics);
            for (ms, line) in [(500.0, "uno"), (1500.0, "uno\ndos")] {
                let (p, _) = got.iter().find(|(p, _)| *p + 1 >= at(ms)).unwrap();
                assert!(
                    p.abs_diff(at(ms)) <= 1,
                    "{what}: {ms} ms at picture {p}: {got:?}"
                );
                let (q, _) = got.iter().find(|(_, t)| t == line).unwrap();
                assert!(
                    *q >= *p && *q <= p + 3,
                    "{what}: {line:?} at picture {q}: {got:?}"
                );
            }
        }
        // nothing on the channels and services not carried
        assert!(run_shown(Service::Cc(2), &pics).is_empty());
        assert!(run_shown(Service::Cc(4), &pics).is_empty());
        assert!(run_shown(Service::Dtvcc(3), &pics).is_empty());
    }

    /// The services the pictures carry are found, and only those: CC1 and CC3 by their
    /// caption-style commands (CTA-608-E Table 52), services 1 and 2 by their blocks.
    #[test]
    fn the_services_carried_are_seen() {
        let mut c = Captions::new();
        for (k, cc) in pictures(at(3500.0)).iter().enumerate() {
            c.shown(T0 + FRAME * k as f64, cc);
        }
        assert!(c.seen_changed);
        assert_eq!(
            c.seen(),
            [
                Service::Cc(1),
                Service::Cc(3),
                Service::Dtvcc(1),
                Service::Dtvcc(2)
            ]
        );
        // off by default: nothing for the page
        assert!(c.out.is_empty());
        assert_eq!(c.screen(), r#"{"kind":"off"}"#);
    }

    /// H.264 access units in decoding order (I0 P3 B1 B2 P6 B4 B5 ...: B-pictures shown
    /// before the P-picture decoded ahead of them) give the very updates the pictures give in
    /// display order (CTA-708-E §4.3.3 NOTE: cc_data() is reordered with its pictures), with
    /// a DTS on every access unit and without any.
    #[test]
    fn decoding_order_is_put_in_display_order() {
        let pics = pictures(at(3500.0) / 3 * 3 + 1);
        let n = pics.len();
        let mut order = vec![0usize];
        let mut k = 3;
        while k < n {
            order.extend([k, k - 2, k - 1]);
            k += 3;
        }
        assert_eq!(order.len(), n);
        for service in [
            Service::Cc(1),
            Service::Cc(3),
            Service::Dtvcc(1),
            Service::Dtvcc(2),
        ] {
            let want = run_shown(service, &pics);
            for with_dts in [true, false] {
                let mut c = Captions::new();
                c.choose(Some(service));
                c.out.clear();
                for (d, &i) in order.iter().enumerate() {
                    let dts = with_dts.then_some((T0 + FRAME * (d as f64 - 1.0)) as i64);
                    c.coded(T0 + FRAME * i as f64, dts, pics[i].clone());
                }
                // the last pictures wait for the access units that would follow
                for _ in 0..REORDER {
                    c.coded(f64::MAX, Some(i64::MAX), Vec::new());
                }
                assert_eq!(changes(&mut c), want, "{service:?} DTS {with_dts}");
            }
        }
    }

    /// A picture waits while an access unit decoded after it could still be shown before it;
    /// once the DTS of the access unit being decoded is at or past its PTS it waits no longer
    /// (H.222.0 §2.4.3.7: a picture is shown at or after its DTS, and DTS increase).
    #[test]
    fn a_picture_waits_until_nothing_can_come_before_it() {
        let pics = pictures(at(1200.0));
        // the first picture that changes CC1
        let first = (0..pics.len())
            .find(|&k| {
                let mut c = Captions::new();
                c.choose(Some(Service::Cc(1)));
                c.out.clear();
                for (j, cc) in pics[..=k].iter().enumerate() {
                    c.shown(T0 + FRAME * j as f64, cc);
                }
                !c.out.is_empty()
            })
            .unwrap();
        let mut c = Captions::new();
        c.choose(Some(Service::Cc(1)));
        c.out.clear();
        for (j, cc) in pics[..first].iter().enumerate() {
            c.shown(T0 + FRAME * j as f64, cc);
        }
        let pts = T0 + FRAME * first as f64;
        c.coded(pts, Some((pts - 2.0 * FRAME) as i64), pics[first].clone());
        assert!(
            c.out.is_empty(),
            "an access unit decoded later may be shown before it"
        );
        c.coded(pts + 3.0 * FRAME, Some(pts as i64), Vec::new());
        assert_eq!(
            c.out.len(),
            1,
            "DTS at its PTS: nothing can come before it now"
        );
        assert_eq!(c.out[0].pts, pts);
    }

    /// Choosing a service sends its screen as it stands, with the time of the last picture;
    /// choosing off sends the empty screen; the updates of the earlier choice are dropped and
    /// the generation tells the page so.
    #[test]
    fn a_choice_shows_what_stands() {
        let pics = pictures(at(1500.0));
        let mut c = Captions::new();
        for (k, cc) in pics.iter().enumerate() {
            c.shown(T0 + FRAME * k as f64, cc);
        }
        let last = T0 + FRAME * (pics.len() - 1) as f64;
        c.choose(Some(Service::Cc(1)));
        assert_eq!(c.out.len(), 1);
        assert_eq!((c.out[0].pts, c.out[0].generation), (last, 1));
        assert_eq!(text(&c.out[0].screen), "Hello\nworld");
        assert!(
            c.out[0]
                .screen
                .starts_with(r#"{"kind":"608","rows":[{"row":14,"#)
        );
        c.choose(Some(Service::Cc(1)));
        assert_eq!(c.out.len(), 1, "the same choice again changes nothing");
        c.choose(Some(Service::Dtvcc(1)));
        assert_eq!(c.out.len(), 1, "the earlier choice's updates are dropped");
        assert_eq!(c.out[0].generation, 2);
        assert_eq!(text(&c.out[0].screen), "Hello\nworld");
        let s = &c.out[0].screen;
        assert!(s.starts_with(r#"{"kind":"708","windows":[{"id":"#), "{s}");
        // the server's captioner places its windows at the bottom center of the 16:9 grid
        assert!(
            s.contains(r#""anchor":7,"#) && s.contains(r#""ah":104,"#),
            "{s}"
        );
        c.choose(None);
        assert_eq!(c.out.back().unwrap().screen, r#"{"kind":"off"}"#);
        assert_eq!(Service::from_code(0x102), Some(Service::Dtvcc(2)));
        assert_eq!(Service::from_code(5), None);
        assert_eq!(Service::parse("s63"), Some(Service::Dtvcc(63)));
        assert_eq!(Service::parse("cc5"), None);
    }

    /// A styled subtitle through the server's captioner reaches the page with its styles: on
    /// CC1 the yellow of CEA-608 (Table 30's (2,2,0)) and italics, each after the space of its
    /// mid-row code; on service 1 the nearest
    /// two-bit levels (bright yellow (3,3,0)), and a right-aligned cue's window anchored at its
    /// bottom right and right justified.
    #[test]
    fn styles_reach_the_page() {
        let mut c =
            Captioner::new(CaptionerCfg::new(vec![Track::primary(Presentation::PopOn)])).unwrap();
        let cues = tb_subtitles::srt::parse(
            "1\n00:00:01,000 --> 00:00:02,000\n{\\an3}<font color=yellow>Gold</font> <i>it</i>\n",
        )
        .cues;
        c.add_cues(0, &cues);
        let mut out = Vec::new();
        let pics: Vec<Vec<u8>> = (0..at(1500.0))
            .map(|_| {
                c.picture(2, Some(true), &mut out);
                out.clone()
            })
            .collect();
        let last = |service| {
            let mut k = Captions::new();
            k.choose(Some(service));
            for (i, cc) in pics.iter().enumerate() {
                k.shown(T0 + FRAME * i as f64, cc);
            }
            k.out.back().unwrap().screen.clone()
        };
        let cc1 = last(Service::Cc(1));
        assert!(
            cc1.contains(r##"{"t":" Gold","i":false,"u":false,"fg":"#e0e000","fo":0,"##),
            "{cc1}"
        );
        assert!(
            cc1.contains(r##"{"t":" it","i":true,"u":false,"fg":"#e0e0e0","##),
            "{cc1}"
        );
        let s1 = last(Service::Dtvcc(1));
        assert!(
            s1.contains(r#""anchor":8,"#) && s1.contains(r#""justify":1,"#),
            "{s1}"
        );
        assert!(s1.contains(r##""fill":"#000000","fo":3,"##), "{s1}");
        assert!(
            s1.contains(r##"{"t":"Gold ","i":false,"u":false,"fg":"#ffff00","fo":0,"bg":"#000000","bo":0,"edge":0,"ec":"#000000","font":0,"size":1,"off":1,"tag":0}"##),
            "{s1}"
        );
    }

    /// Paint-on (RDC) on CC2, data channel 2 of field 1, a caption channel of its own: its
    /// text shows as its pairs come, styles kept per span (the mid-row code that starts the
    /// italics takes a cell, the space before them, and shows as a space in the new style,
    /// as `tb_captions::cea608::decode` keeps it). Text mode (TR) on CC4 is not a caption service (CTA-608-E §4.1
    /// Table 1: T1 to T4 are text services).
    #[test]
    fn paint_on_and_the_second_data_channel() {
        let mut u = Units::new(Channel::Cc2, Redundancy::Doubled);
        u.code(Code::Misc(Misc::Rdc));
        let cells: Vec<_> = "Hi there"
            .chars()
            .enumerate()
            .map(|(k, ch)| {
                (
                    Char608::from_char(ch).unwrap(),
                    SpanStyle {
                        italic: k >= 3,
                        ..SpanStyle::default()
                    },
                )
            })
            .collect();
        push_row(&mut u, Row::new(2).unwrap(), 4, &cells);
        let mut t = Units::new(Channel::Cc4, Redundancy::Single);
        t.code(Code::Misc(Misc::Tr));
        let pairs = |u: Units| -> Vec<Pair> {
            let mut v = Vec::new();
            for unit in u.finish() {
                for _ in 0..unit.slots() {
                    v.push(unit.pair());
                }
            }
            v
        };
        let (field1, field2) = (pairs(u), pairs(t));
        let mut c = Captions::new();
        c.choose(Some(Service::Cc(2)));
        c.out.clear();
        for k in 0..field1.len().max(field2.len()) {
            let mut cc = Vec::new();
            cc.extend(construct_608(Field::One, field1.get(k).copied()));
            cc.extend(construct_608(Field::Two, field2.get(k).copied()));
            c.shown(T0 + FRAME * k as f64, &cc);
        }
        assert_eq!(c.seen(), [Service::Cc(2)]);
        let updates: Vec<String> = c.out.iter().map(|u| text(&u.screen)).collect();
        assert!(updates.len() > 2, "shown as it comes: {updates:?}");
        assert_eq!(updates.last().unwrap(), "Hi there");
        let last = &c.out.back().unwrap().screen;
        assert!(
            last.contains(r##"{"row":2,"col":4,"spans":[{"t":"Hi","i":false,"u":false,"fg":"#e0e0e0","fo":0,"bg":"#000000","bo":0,"##),
            "{last}"
        );
        assert!(
            last.contains(r#"{"t":" there","i":true,"u":false,"#),
            "{last}"
        );
    }
}
