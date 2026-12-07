//! An ASS script through the captioner and back through the CEA-608 and CEA-708 decoders: the
//! styles' colors and italics, the override tags, the alignment and margins, and `\pos`
//! placed through the script's resolution, as the receivers show them.
#![allow(missing_docs, clippy::unwrap_used)]

use tb_captions::ccdata;
use tb_captions::cea608::decode::{Decoder as Dec608, ScreenRow};
use tb_captions::cea608::{AttrColor, Channel};
use tb_captions::cea708::decode::{Decoder as Dec708, ScreenRow as Row708, Window};
use tb_captions::cea708::{Anchor, Justify, ServiceNumber};
use tb_captions::schedule::Presentation;
use tb_captions::{Captioner, CaptionerCfg, FieldRate, Track};
use tb_subtitles::{Cue, Millis};

struct Shown {
    cc1: Vec<ScreenRow>,
    s1: Vec<(Window, Vec<Row708>)>,
}

fn shown_at(cues: &[Cue], times: &[i64]) -> Vec<Shown> {
    let mut c =
        Captioner::new(CaptionerCfg::new(vec![Track::primary(Presentation::PopOn)])).unwrap();
    let rep = c.add_cues(0, cues);
    assert!(rep.late.is_empty(), "{rep:?}");
    let mut d1 = Dec608::new(Channel::Cc1);
    let mut s1 = Dec708::new(ServiceNumber::PRIMARY);
    let mut out = Vec::new();
    let mut got = Vec::new();
    let mut p = 0u64;
    for &t in times {
        let until = FieldRate::NTSC.field_periods(Millis(t)) as u64;
        while p < until {
            c.picture(2, Some(true), &mut out);
            tb_m2v_syntax::captions::validate_shown(&out, 4, 2, 2).unwrap();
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
    got
}

const ASS: &str = "[Script Info]
ScriptType: v4.00+
PlayResX: 640
PlayResY: 360

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,24,&H00FFFFFF,&H000000FF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,0,2,20,20,20,1
Style: Sign,Arial,20,&H0000FFFF,&H000000FF,&H00000000,&H80000000,0,-1,0,0,100,100,0,0,1,2,0,8,20,20,20,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:04.00,Default,,0,0,0,,plain white\\Nsecond line
Dialogue: 0,0:00:05.00,0:00:08.00,Sign,,0,0,0,,Yellow sign
Dialogue: 0,0:00:09.00,0:00:12.00,Default,,0,0,0,,{\\c&H00FF00&}green{\\r} and {\\u1}under{\\u0}
Dialogue: 0,0:00:13.00,0:00:16.00,Default,,0,0,0,,{\\an7}top left
Dialogue: 0,0:00:17.00,0:00:20.00,Default,,0,0,0,,{\\pos(480,180)}placed{\\p1}m 0 0 l 10 10{\\p0}
";

fn text(rows: &[ScreenRow]) -> Vec<(u8, u8, String)> {
    rows.iter().map(|r| (r.row, r.col, r.text())).collect()
}

#[test]
fn an_ass_script_as_the_receivers_show_it() {
    let p = tb_subtitles::parse(ASS);
    assert_eq!(p.errors, vec![]);
    assert_eq!(p.dropped.drawings, 1);
    let s = shown_at(&p.cues, &[2000, 6000, 10000, 14000, 18000]);
    // the bottom, two rows
    let t = text(&s[0].cc1);
    assert_eq!(
        t.iter().map(|x| (x.0, x.2.trim())).collect::<Vec<_>>(),
        vec![(14, "plain white"), (15, "second line")]
    );
    // the Sign style: yellow italics at the top
    assert_eq!(s[1].cc1[0].row, 1);
    let y = s[1].cc1[0].cells.iter().find(|c| c.ch == 'Y').unwrap();
    assert_eq!(y.style.fg, AttrColor::Yellow);
    assert!(y.style.italic);
    // \c and \r, \u
    let row = &s[2].cc1[0];
    let g = row.cells.iter().find(|c| c.ch == 'g').unwrap();
    assert_eq!(g.style.fg, AttrColor::Green);
    let a = row.cells.iter().find(|c| c.ch == 'a').unwrap();
    assert_eq!(a.style.fg, AttrColor::White);
    let u = row.cells.iter().find(|c| c.ch == 'u').unwrap();
    assert!(u.style.underline);
    // \an7: the top row, the left edge; CEA-708 anchors its window there
    assert_eq!(
        (s[3].cc1[0].row, s[3].cc1[0].text().trim()),
        (1, "top left")
    );
    assert_eq!(s[3].cc1[0].col, 0);
    let (w, _) = &s[3].s1[0];
    assert_eq!(
        (w.anchor, w.attrs.justify),
        (Anchor::BottomLeft, Justify::Left)
    );
    // \pos(480, 180) of 640 x 360, alignment 2: the bottom center of the text at 75 % of
    // the width and half the height: row 8 (its bottom at 50 %), centered on column
    // (75 - 10) x 32 / 80 = 26; the drawing dropped
    let r = &s[4].cc1[0];
    assert_eq!((r.row, r.text().trim()), (8, "placed"));
    let first = r.cells.iter().position(|c| c.ch == 'p').unwrap();
    assert_eq!(usize::from(r.col) + first, 26 - 3);
    let (w, rows) = &s[4].s1[0];
    assert_eq!(rows[0].text(), "placed");
    assert_eq!(
        (w.anchor, w.attrs.justify),
        (Anchor::BottomCenter, Justify::Center)
    );
}
