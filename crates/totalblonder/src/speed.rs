//! An input's speed (GUIDE §5.3; SPEC §5.4, "Film mode"): a factor on the clock of a file input
//! or an HLS VOD playlist, by which everything with a time slows down or speeds up together.
//!
//! Film made for 25 frames a second (European television and DVDs: film run 4 % fast) is
//! 24 frames a second of film, of 24000/1001 here. At `speed = "film"` (25 → 24000/1001,
//! `s = 960/1001`) such an input's pictures come at 23.976 a second, which the cadence of
//! frame-rate conversion shows as 3:2 pulldown (`tb_timeline::pulldown`), and its sound,
//! its subtitles and its schedule are as much longer: 4.3 % more time, the pitch of the
//! sound kept (`tb_audio::stretch`). The server cannot tell film from 25p video, so it is the
//! operator's choice, per input.
//!
//! The time of an input at speed `s` is its own time over `s`. Time stamps are scaled
//! exactly: a packet's time stamp is multiplied by `den` and its stream's time base divided
//! by `num`, so no time stamp is rounded ([`Speed::events`]).

use tb_media::{InputEvent, Rational};

/// A speed factor `num / den` in lowest terms, between 1/2 and 2 (not 1: an input at its own
/// speed has none).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Speed {
    num: u32,
    den: u32,
}

/// What a speed may be at most and at least (twice and half): beyond that the sound is more
/// stretched than squeezed, and no film standard is that far from another.
const MOST: u64 = 2;

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a.max(1)
}

impl Speed {
    /// Film run at 25 frames a second back to 24000/1001: `s = 24000 / 25025 = 960 / 1001`.
    pub const FILM: Speed = Speed {
        num: 960,
        den: 1001,
    };

    /// `num / den`, if it is a speed (between 1/2 and 2, not 1).
    pub fn new(num: u32, den: u32) -> Option<Speed> {
        let (n, d) = (u64::from(num), u64::from(den));
        if n == 0 || d == 0 || n == d || n > MOST * d || d > MOST * n {
            return None;
        }
        let g = gcd(n, d);
        Some(Speed {
            num: u32::try_from(n / g).ok()?,
            den: u32::try_from(d / g).ok()?,
        })
    }

    /// The configuration's value: `"film"`, or a ratio `"N/D"` of whole numbers
    /// (`"24000/25025"`). `Ok(None)`: the input's own speed (`"1"`, `"1/1"`).
    pub fn parse(s: &str) -> Result<Option<Speed>, String> {
        let t = s.trim();
        if t.eq_ignore_ascii_case("film") {
            return Ok(Some(Speed::FILM));
        }
        let (n, d) = t.split_once('/').unwrap_or((t, "1"));
        let (Ok(n), Ok(d)) = (n.trim().parse::<u32>(), d.trim().parse::<u32>()) else {
            return Err(format!(
                "{s:?} is not a speed: \"film\" (25 to 24000/1001 frames a second) or a ratio \
                 of whole numbers such as \"24000/25025\""
            ));
        };
        if n != 0 && n == d {
            return Ok(None);
        }
        Speed::new(n, d).map(Some).ok_or_else(|| {
            format!("{s:?}: a speed is a ratio from 1/2 to 2 (\"film\" is 24000/25025)")
        })
    }

    /// The numerator.
    pub const fn num(self) -> u32 {
        self.num
    }

    /// The denominator.
    pub const fn den(self) -> u32 {
        self.den
    }

    /// As the configuration says it: `"film"` or `"N/D"`.
    pub fn name(self) -> String {
        if self == Speed::FILM {
            "film".to_owned()
        } else {
            format!("{}/{}", self.num, self.den)
        }
    }

    /// A frame rate (`n / d` a second) at this speed: `n·num / (d·den)`, in lowest terms;
    /// `None` when it does not fit.
    pub fn rate(self, n: u32, d: u32) -> Option<(u32, u32)> {
        let a = u64::from(n) * u64::from(self.num);
        let b = u64::from(d) * u64::from(self.den);
        let g = gcd(a, b);
        Some((u32::try_from(a / g).ok()?, u32::try_from(b / g).ok()?))
    }

    /// A length of time at this speed: `t·den / num` (longer when slower), rounded to the
    /// nearest.
    pub fn stretch(self, t: i64) -> i64 {
        let (n, d) = (i128::from(self.num), i128::from(self.den));
        let v = (i128::from(t) * d * 2 + n).div_euclid(2 * n);
        i64::try_from(v).unwrap_or(if v < 0 { i64::MIN } else { i64::MAX })
    }

    /// A time base at this speed: time stamps are multiplied by `den` ([`Speed::stamp`]) and
    /// the base divided by `num`. `None` when it does not fit a `u32`.
    fn time_base(self, tb: Rational) -> Option<Rational> {
        let num = u64::from(tb.num());
        let den = u64::from(tb.den()) * u64::from(self.num);
        let g = gcd(num, den);
        Rational::new(u32::try_from(num / g).ok()?, u32::try_from(den / g).ok()?).ok()
    }

    /// A time stamp in a time base made by [`Speed::time_base`].
    fn stamp(self, t: Option<i64>) -> Option<i64> {
        t.map(|t| t.saturating_mul(i64::from(self.den)))
    }

    /// The events of an input at this speed: each stream's time base divided by `num` and
    /// its frame rate times `num / den`, each packet's time stamps and duration times `den`.
    /// A stream whose time base would not fit keeps it, and its time stamps are rounded
    /// instead.
    pub fn events(self, events: &mut [(InputEvent, bool)], bases: &mut StreamBases) {
        for (e, _) in events {
            match e {
                InputEvent::Streams(list) => {
                    bases.0.clear();
                    for i in list.iter_mut() {
                        let exact = self.time_base(i.time_base);
                        bases.0.push((i.index, exact.is_some()));
                        if let Some(tb) = exact {
                            i.time_base = tb;
                        }
                        i.video.frame_rate = i.video.frame_rate.and_then(|r| {
                            let (n, d) = self.rate(r.num(), r.den())?;
                            Rational::new(n, d).ok()
                        });
                    }
                }
                InputEvent::Packet(p) => {
                    let exact = bases
                        .0
                        .iter()
                        .find(|(s, _)| *s == p.stream)
                        .is_none_or(|(_, e)| *e);
                    if exact {
                        p.pts = self.stamp(p.pts);
                        p.dts = self.stamp(p.dts);
                        p.duration = self.stamp(p.duration);
                    } else {
                        p.pts = p.pts.map(|t| self.stretch(t));
                        p.dts = p.dts.map(|t| self.stretch(t));
                        p.duration = p.duration.map(|t| self.stretch(t));
                    }
                }
                InputEvent::End(_) => {}
            }
        }
    }
}

/// Which streams of the session [`Speed::events`] gave an exact time base.
#[derive(Debug, Default, Clone)]
pub struct StreamBases(Vec<(tb_media::StreamIndex, bool)>);

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use super::*;
    use tb_media::{CodecId, Packet, StreamIndex, StreamInfo};

    #[test]
    fn the_configuration_s_values() {
        assert_eq!(Speed::parse("film"), Ok(Some(Speed::FILM)));
        assert_eq!(Speed::parse("24000/25025"), Ok(Some(Speed::FILM)));
        assert_eq!(Speed::parse("1"), Ok(None));
        assert_eq!(Speed::parse("25/25"), Ok(None));
        assert_eq!(Speed::parse("25025/24000").unwrap().unwrap().num(), 1001);
        assert!(Speed::parse("3").is_err());
        assert!(Speed::parse("1/3").is_err());
        assert!(Speed::parse("0.96").is_err());
        assert!(Speed::parse("0/1").is_err());
        assert_eq!(Speed::FILM.name(), "film");
        assert_eq!(Speed::new(24, 25).unwrap().name(), "24/25");
    }

    /// 25 frames a second at film speed are 24000/1001; a second is 1001/960 s.
    #[test]
    fn film_speed() {
        assert_eq!(Speed::FILM.rate(25, 1), Some((24_000, 1001)));
        assert_eq!(Speed::FILM.stretch(27_000_000), 28_153_125);
        assert_eq!(Speed::FILM.stretch(-960), -1001);
    }

    /// The events: exact time bases and stamps, the frame rate at the speed.
    #[test]
    fn events_at_a_speed() {
        let mut info = StreamInfo {
            index: StreamIndex(1),
            codec: CodecId::Mpeg2Video,
            time_base: Rational::MPEG_90K,
            extradata: Vec::new(),
            video: tb_media::VideoHint {
                width: None,
                height: None,
                frame_rate: Some(Rational::new(25, 1).unwrap()),
            },
            audio: tb_media::AudioHint::default(),
            language: None,
        };
        info.index = StreamIndex(1);
        let mut ev = vec![
            (InputEvent::Streams(vec![info]), false),
            (
                InputEvent::Packet(Packet {
                    stream: StreamIndex(1),
                    pts: Some(3600),
                    dts: Some(0),
                    duration: Some(3600),
                    keyframe: true,
                    data: Vec::new(),
                }),
                false,
            ),
        ];
        let mut bases = StreamBases::default();
        Speed::FILM.events(&mut ev, &mut bases);
        let InputEvent::Streams(s) = &ev[0].0 else {
            panic!()
        };
        assert_eq!(s[0].time_base, Rational::new(1, 86_400_000).unwrap());
        assert_eq!(s[0].video.frame_rate, Rational::new(24_000, 1001).ok());
        let InputEvent::Packet(p) = &ev[1].0 else {
            panic!()
        };
        // 40 ms at 25 a second: 41.7 ms, 3600 × 1001 of 1/86.4 MHz
        assert_eq!(p.pts, Some(3_603_600));
        let t = s[0].time_base.rescale(p.pts.unwrap(), Rational::MPEG_27M);
        assert_eq!(t, 1_126_125, "one picture period of 23.976");
    }
}
