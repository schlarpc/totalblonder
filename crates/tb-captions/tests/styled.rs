//! Styled subtitles through the captioner, read back by our CEA-608 and CEA-708 decoders: the
//! colors, italics and placements a SubRip or WebVTT file gives come out as the attributes
//! each service can carry, and every picture's `cc_data()` is one the encoder accepts.

use tb_captions::ccdata;
use tb_captions::cea608::decode::{Attrs, BgOpacity, Decoder as Dec608, ScreenRow};
use tb_captions::cea608::{AttrColor, Channel};
use tb_captions::cea708::decode::{Decoder as Dec708, ScreenRow as Row708, Window};
use tb_captions::cea708::{Anchor, Color, Justify, Opacity, ServiceNumber};
use tb_captions::schedule::{Presentation, ServiceId};
use tb_captions::{Captioner, CaptionerCfg, Track};
use tb_subtitles::Cue;

/// What both services show at one time.
struct Shown {
    cc1: Vec<ScreenRow>,
    s1: Vec<(Window, Vec<Row708>)>,
}

/// The screens of CC1 and service 1 at each of `times` (ms), 29.97 Hz interlaced pictures.
fn shown_at(cues: &[Cue], times: &[i64]) -> (Vec<Shown>, tb_captions::schedule::Report) {
    let mut c = Captioner::new(CaptionerCfg::new(vec![Track::primary(Presentation::PopOn)]))
        .unwrap_or_else(|e| panic!("{e}"));
    let rep = c.add_cues(0, cues);
    let mut d1 = Dec608::new(Channel::Cc1);
    let mut s1 = Dec708::new(ServiceNumber::PRIMARY);
    let mut out = Vec::new();
    let mut got = Vec::new();
    let mut p = 0u64;
    for &t in times {
        let until = tb_captions::FieldRate::NTSC.field_periods(tb_subtitles::Millis(t)) as u64;
        while p < until {
            c.picture(2, Some(true), &mut out);
            if let Err(e) = tb_m2v_syntax::captions::validate_shown(&out, 4, 2, 2) {
                panic!("picture at field period {p}: {e}");
            }
            for x in ccdata::constructs(&out) {
                match x.ty {
                    0 if x.valid => {
                        d1.feed(x.data);
                    }
                    2 | 3 => {
                        s1.feed(x.valid, x.ty, x.data);
                    }
                    _ => {}
                }
            }
            p += 2;
        }
        assert_eq!(s1.svc.unknown + s1.svc.cut, 0);
        got.push(Shown {
            cc1: d1.screen(),
            s1: s1
                .svc
                .screen()
                .into_iter()
                .filter_map(|(id, rows)| s1.svc.window(id).map(|w| (w.clone(), rows)))
                .collect(),
        });
    }
    (got, rep)
}

fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color::new(r, g, b).unwrap_or_else(|| panic!("a color"))
}

/// The CEA-608 cell of character `ch` (the first such).
fn cell608(rows: &[ScreenRow], ch: char) -> Attrs {
    rows.iter()
        .flat_map(|r| &r.cells)
        .find(|c| c.ch == ch)
        .map(|c| c.style)
        .unwrap_or_else(|| panic!("{ch:?} not on CC1"))
}

/// The CEA-708 pen colors and italics of character `ch`.
fn cell708(s: &Shown, ch: char) -> (tb_captions::cea708::PenColor, bool) {
    s.s1.iter()
        .flat_map(|(_, rows)| rows.iter().flat_map(|r| &r.cells))
        .find(|c| c.ch == ch)
        .map(|c| (c.pen.color, c.pen.attrs.italics))
        .unwrap_or_else(|| panic!("{ch:?} not on service 1"))
}

fn text608(rows: &[ScreenRow]) -> Vec<(u8, String)> {
    rows.iter()
        .map(|r| (r.row, r.text().trim().to_owned()))
        .collect()
}

const SRT: &str = "1\n00:00:01,000 --> 00:00:03,000\n<font color=\"yellow\">Yellow</font> and <i>slanted</i>\n\n\
2\n00:00:04,000 --> 00:00:06,000\n{\\an8}<font color=\"#00ffff\">Top cyan</font>\n\n\
3\n00:00:07,000 --> 00:00:09,000\n{\\an3}Right <font color=red><i>red slanted</i></font>\n\n\
4\n00:00:10,000 --> 00:00:12,000\n<b>Bold</b> {\\c&H00FF00&}green{\\c} plain\n";

#[test]
fn subrip_colors_italics_and_placement() {
    let cues = tb_subtitles::srt::parse(SRT).cues;
    let (s, rep) = shown_at(&cues, &[2000, 5000, 8000, 11000]);
    assert!(rep.late.is_empty() && rep.stripped.is_empty(), "{rep:?}");
    // a yellow word and an italic one: CC1's yellow and white italics; service 1's nearest
    // levels (3,3,0) and the default white
    assert_eq!(cell608(&s[0].cc1, 'Y').fg, AttrColor::Yellow);
    assert!(!cell608(&s[0].cc1, 'Y').italic);
    let sl = cell608(&s[0].cc1, 's');
    assert_eq!((sl.fg, sl.italic), (AttrColor::White, true));
    assert_eq!(cell708(&s[0], 'Y').0.fg, rgb(3, 3, 0));
    assert_eq!(
        cell708(&s[0], 's'),
        (tb_captions::cea708::PenColor::NTSC, true)
    );
    assert_eq!(text608(&s[0].cc1), [(15, "Yellow and slanted".to_owned())]);
    // the top cue: row 1, its window on the first grid rows
    assert_eq!(text608(&s[1].cc1), [(1, "Top cyan".to_owned())]);
    assert_eq!(cell608(&s[1].cc1, 'T').fg, AttrColor::Cyan);
    assert_eq!(cell708(&s[1], 'T').0.fg, rgb(0, 3, 3));
    assert_eq!(s[1].s1.len(), 1);
    assert_eq!(s[1].s1[0].0.av, 4, "the bottom of row 1 on the 75-row grid");
    // the right-aligned cue: CC1's row ends in column 32; service 1's window is anchored at
    // its bottom right where the text ends, and right justified
    let r = &s[2].cc1;
    assert_eq!(r.len(), 1);
    assert_eq!(usize::from(r[0].col) + r[0].cells.len(), 32);
    let red = cell608(r, 'd');
    assert_eq!((red.fg, red.italic), (AttrColor::Red, true));
    assert_eq!(cell608(r, 'R').fg, AttrColor::White);
    let (w, rows) = &s[2].s1[0];
    assert_eq!(
        (w.anchor, w.attrs.justify),
        (Anchor::BottomRight, Justify::Right)
    );
    assert_eq!(w.ah, 184, "the right edge of column 32: 25 + 5 x 32 - 1");
    assert_eq!(usize::from(w.cols), r[0].cells.len());
    assert_eq!(rows[0].text(), "Right red slanted");
    assert_eq!(
        cell708(&s[2], 'd'),
        (
            tb_captions::cea708::PenColor {
                fg: rgb(3, 0, 0),
                ..tb_captions::cea708::PenColor::NTSC
            },
            true
        )
    );
    // bold has no code: its text plain; the ASS color override
    assert_eq!(cell608(&s[3].cc1, 'B'), Attrs::default());
    assert_eq!(cell608(&s[3].cc1, 'g').fg, AttrColor::Green);
    assert_eq!(cell608(&s[3].cc1, 'p').fg, AttrColor::White);
    assert_eq!(cell708(&s[3], 'g').0.fg, rgb(0, 3, 0));
}

const VTT: &str = "WEBVTT\n\nSTYLE\n::cue(.loud) { color: magenta; background-color: rgba(0, 0, 255, 0.5) }\n\n\
00:01.000 --> 00:03.000\n<c.yellow>Yellow</c> plain <c.loud>loud</c>\n\n\
00:04.000 --> 00:06.000 line:0\n<c.lime>top</c>\n\n\
00:07.000 --> 00:09.000 align:end position:90%\nright\n\n\
00:10.000 --> 00:12.000 line:50%,center position:20% align:start\n<i>left middle</i>\n\n\
00:13.000 --> 00:15.000 position:30%\nmid\n";

#[test]
fn webvtt_classes_style_sheet_and_cue_settings() {
    let cues = tb_subtitles::vtt::parse(VTT).cues;
    let (s, rep) = shown_at(&cues, &[2000, 5000, 8000, 11000, 14000]);
    assert!(rep.late.is_empty() && rep.stripped.is_empty(), "{rep:?}");
    // centered on 30 %: column 8 of 32 the middle, a centered window there
    assert_eq!((s[4].cc1[0].col, s[4].cc1[0].text()), (6, "mid".to_owned()));
    let w = &s[4].s1[0].0;
    assert_eq!(
        (w.anchor, w.attrs.justify, w.ah, w.cols),
        (Anchor::BottomCenter, Justify::Center, 61, 3)
    );
    // the default class yellow; the style sheet's magenta on translucent blue: CC1 carries the
    // text color, service 1 both
    assert_eq!(cell608(&s[0].cc1, 'Y').fg, AttrColor::Yellow);
    assert_eq!(cell608(&s[0].cc1, 'p').fg, AttrColor::White);
    let loud = cell608(&s[0].cc1, 'd');
    assert_eq!(
        (loud.fg, loud.bg, loud.bg_opacity),
        (AttrColor::Magenta, AttrColor::Black, BgOpacity::Opaque)
    );
    let (pc, _) = cell708(&s[0], 'd');
    assert_eq!((pc.fg, pc.fg_opacity), (rgb(3, 0, 3), Opacity::Solid));
    assert_eq!((pc.bg, pc.bg_opacity), (rgb(0, 0, 3), Opacity::Translucent));
    // line:0 is the top row; lime is CC1's green
    assert_eq!(text608(&s[1].cc1), [(1, "top".to_owned())]);
    assert_eq!(cell608(&s[1].cc1, 't').fg, AttrColor::Green);
    // align:end at 90 %: the right edge of the 32 columns
    let r = &s[2].cc1[0];
    assert_eq!(usize::from(r.col) + r.cells.len(), 32);
    assert_eq!(
        (s[2].s1[0].0.anchor, s[2].s1[0].0.attrs.justify),
        (Anchor::BottomRight, Justify::Right)
    );
    // line 50 % centered: row 8 of 15; position 20 % line-left: column (20 - 10) x 32 / 80 =
    // 4, the italics code in column 3 before it
    let r = &s[3].cc1[0];
    assert_eq!((r.row, r.text().trim()), (8, "left middle"));
    let first = r.cells.iter().position(|c| c.ch == 'l').unwrap_or(0);
    assert_eq!(usize::from(r.col) + first, 4);
    let (w, rows) = &s[3].s1[0];
    assert_eq!(
        (w.anchor, w.attrs.justify, w.ah),
        (Anchor::BottomLeft, Justify::Left, 45)
    );
    assert_eq!(w.av, 39, "the bottom of row 8");
    assert_eq!(rows[0].text(), "left middle");
    assert!(cell708(&s[3], 'l').1);
}

/// A colored screen whose load does not fit on CC1 before its start but fits without its
/// colors is sent without them there, and the report says so; service 1 has the room and
/// keeps them.
#[test]
fn colors_that_do_not_fit_are_dropped_and_reported() {
    const N: usize = 12;
    let words = |n: usize| -> String {
        (0..n)
            .map(|k| {
                let c = ["red", "lime", "blue", "yellow"][k % 4];
                format!("<font color={c}>w{k}</font>")
            })
            .collect::<Vec<_>>()
            .join(" ")
    };
    let srt = format!(
        "1\n00:00:00,500 --> 00:00:01,600\nfirst\n\n2\n00:00:01,600 --> 00:00:04,000\n{}\n",
        words(N)
    );
    let cues = tb_subtitles::srt::parse(&srt).cues;
    let (s, rep) = shown_at(&cues, &[3000]);
    assert!(rep.late.is_empty(), "{rep:?}");
    assert_eq!(rep.stripped.len(), 1, "{rep:?}");
    assert_eq!(rep.stripped[0].service, ServiceId::Cea608(Channel::Cc1));
    let all: String = s[0]
        .cc1
        .iter()
        .map(|r| r.text())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        all.contains("w0") && all.contains(&format!("w{}", N - 1)),
        "{all}"
    );
    for r in &s[0].cc1 {
        for c in &r.cells {
            assert_eq!(c.style.fg, AttrColor::White, "sent without its colors");
        }
    }
    assert_eq!(
        cell708(&s[0], '0').0.fg,
        rgb(3, 0, 0),
        "service 1 keeps them"
    );
}
