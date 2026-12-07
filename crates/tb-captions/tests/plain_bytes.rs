//! Plain input keeps its bytes: the `cc_data()` of every picture made from subtitles without
//! colors or explicit horizontal placement (text, italics, underline, top and bottom cues,
//! overlaps, wrapping, the four-row split) is pinned by a digest taken before caption styling
//! was carried through. A change of these bytes is a change of what every existing subtitle
//! file puts on the air, and needs its own reason.

use tb_captions::schedule::{Aspect, Presentation, RollUpRows};
use tb_captions::{Captioner, CaptionerCfg, Track};

const SRT: &str = "1\n00:00:00,500 --> 00:00:02,000\nHello, <i>world</i>!\n\n\
2\n00:00:02,000 --> 00:00:04,500\n<u>Underlined</u> and plain\nsecond line\n\n\
3\n00:00:03,000 --> 00:00:06,000\n{\\an8}A sign at the top\n\n\
4\n00:00:06,500 --> 00:00:09,000\nThe quick brown fox jumps over the lazy dog and keeps on running far away\n\n\
5\n00:00:09,000 --> 00:00:12,000\n<i>Italic from the start</i> then <u>under</u>\n\n\
6\n00:00:12,500 --> 00:00:16,000\n<b>Bold</b> text, ♪ notes ♪, café, “quotes” — and…\n\n\
7\n00:00:16,000 --> 00:00:19,000\nword word word word word word word word word word word word word word word word word word word word word word word word word word word word word word word word word word word\n";

const VTT: &str = "WEBVTT\n\n00:00:00.300 --> 00:00:02.000 line:0\n<i>top</i> line\n\n\
00:00:02.200 --> 00:00:04.000 line:-1\nbottom <v Ann>voice</v>\n\n\
00:00:04.000 --> 00:00:06.000 line:10%\nten percent\n\n\
00:00:06.000 --> 00:00:08.000\n<ruby>漢<rt>kan</rt></ruby> &amp; more\n";

/// FNV-1a, 64 bits: a digest that does not change with the toolchain.
fn fnv(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= u64::from(b);
        *h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
}

fn digest(tracks: Vec<Track>, cues: &[Vec<tb_subtitles::Cue>], pictures: usize) -> u64 {
    let Ok(mut c) = Captioner::new(CaptionerCfg::new(tracks)) else {
        panic!("the tracks are a valid configuration");
    };
    for (i, cs) in cues.iter().enumerate() {
        let _ = c.add_cues(i, cs);
    }
    let mut h = 0xCBF2_9CE4_8422_2325;
    let mut out = Vec::new();
    for k in 0..pictures {
        // interlaced 29.97 Hz with a film picture of three fields now and then
        let fields = if k % 7 == 3 { 3 } else { 2 };
        c.picture(fields, Some(k % 2 == 0), &mut out);
        fnv(&mut h, &out);
    }
    h
}

#[test]
fn plain_subtitles_keep_their_bytes() {
    let srt = tb_subtitles::srt::parse(SRT).cues;
    let vtt = tb_subtitles::vtt::parse(VTT).cues;
    let pop = digest(
        vec![
            Track::primary(Presentation::PopOn),
            Track::secondary(Presentation::PopOn),
        ],
        &[srt.clone(), vtt.clone()],
        700,
    );
    let mut narrow = Track::primary(Presentation::RollUp(RollUpRows::Three));
    if let Some(t) = narrow.cea708.as_mut() {
        t.aspect = Aspect::Standard;
    }
    let roll = digest(
        vec![
            narrow,
            Track::secondary(Presentation::RollUp(RollUpRows::Two)),
        ],
        &[srt, vtt],
        700,
    );
    assert_eq!(
        (pop, roll),
        (12_006_616_089_824_160_560, 14_522_140_103_997_268_372),
        "the bytes of plain subtitles changed"
    );
}
