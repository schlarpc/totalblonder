//! The program guide as an XMLTV document (`GET /guide.xml`), for a media server's DVR (Plex,
//! Jellyfin, Emby, Channels) that tunes the plant's carriers with an HDHomeRun and reads its
//! guide from a file or a URL in place of a listings service.
//!
//! The document is made from the [`Guide`] the tables were last built from
//! (`crate::guide::GuideSlot`), so it lists what the TVs' guide has: the same programs and
//! placeholders, with the text whole and every detail, and the programs after the EIT's last
//! window (`Guide::listing`). The format is the XMLTV DTD's (`xmltv.dtd`, 0.6): a `channel`
//! for each channel shown in a guide, and a `programme` for each entry of its listing, its
//! children in the DTD's order.
//!
//! Channels: the `id` is the configuration's program id (unique in the plant, stable across
//! renumbering); the `display-name`s are `major.minor` with the short name, `major.minor`
//! alone, the short name, and the extended name if there is one. A DVR matches its tuner's
//! channels (the HDHomeRun's `GuideNumber`, `major.minor` from the CVCT) by them.
//!
//! Times are UTC (`YYYYMMDDhhmmss +0000`). Ratings: a US TV rating under `VCHIP` (`TV-14`;
//! the D, L, S, V and FV flags are not written, as listings services do not), an MPAA rating
//! under `MPAA`, a rating of a system of our own under the system's name (its values'
//! abbreviations, or its description when it has one).

use std::fmt::Write as _;

use tb_psip::gps::LeapSeconds;
use tb_psip::rating::{Advisory, Mpaa, RatingSystem, UsRating};

use crate::guide::{Channel, Guide, Listed};

/// The document's content type.
pub const CONTENT_TYPE: &str = "application/xml; charset=utf-8";

/// The whole document.
pub fn document(guide: &Guide) -> String {
    let mut out = String::with_capacity(64 * 1024);
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    out.push_str("<!DOCTYPE tv SYSTEM \"xmltv.dtd\">\n");
    out.push_str("<tv generator-info-name=\"totalblonder\" source-info-name=\"totalblonder\">\n");
    let shown: Vec<_> = guide
        .channels
        .iter()
        .filter(|c| c.channel.in_guide)
        .collect();
    for c in &shown {
        channel(&mut out, &c.channel);
    }
    for c in &shown {
        let id = escape(&c.channel.service);
        for entry in guide.listing(c) {
            programme(&mut out, guide, &id, &c.channel, entry);
        }
    }
    out.push_str("</tv>\n");
    out
}

fn channel(out: &mut String, c: &Channel) {
    let number = format!("{}.{}", c.number.major(), c.number.minor());
    let _ = writeln!(out, "  <channel id=\"{}\">", escape(&c.service));
    let mut names = vec![
        format!("{number} {}", c.short_name),
        number,
        c.short_name.clone(),
    ];
    if let Some(l) = &c.long_name
        && !names.contains(l)
    {
        names.push(l.clone());
    }
    for n in names {
        let _ = writeln!(out, "    <display-name>{}</display-name>", escape(&n));
    }
    out.push_str("  </channel>\n");
}

fn programme(out: &mut String, guide: &Guide, id: &str, c: &Channel, entry: Listed<'_>) {
    let leap = guide.leap;
    let _ = writeln!(
        out,
        "  <programme start=\"{}\" stop=\"{}\" channel=\"{id}\">",
        time(i64::from(entry.start().0), leap),
        time(entry.end() as i64, leap),
    );
    let p = match entry {
        Listed::Placeholder { .. } => {
            let _ = writeln!(
                out,
                "    <title lang=\"en\">{}</title>",
                escape(c.placeholder_title())
            );
            out.push_str("  </programme>\n");
            return;
        }
        Listed::Program(p) => p,
    };
    let el = |out: &mut String, name: &str, text: &str| {
        let _ = writeln!(out, "    <{name} lang=\"en\">{}</{name}>", escape(text));
    };
    el(out, "title", p.title().as_str());
    if let Some(s) = p.subtitle() {
        el(out, "sub-title", s.as_str());
    }
    if let Some(d) = p.description() {
        el(out, "desc", d.as_str());
    }
    if let Some(d) = p.date() {
        let _ = writeln!(out, "    <date>{}</date>", d.digits());
    }
    for k in p.categories() {
        el(out, "category", k.as_str());
    }
    if let Some(i) = p.image() {
        let _ = writeln!(out, "    <icon src=\"{}\" />", escape(i.as_str()));
    }
    if let Some(e) = p.episode() {
        // xmltv_ns counts from 0: `season.episode.part`, either part may be empty.
        let n = |v: Option<std::num::NonZeroU32>| {
            v.map_or(String::new(), |v| (v.get() - 1).to_string())
        };
        let _ = writeln!(
            out,
            "    <episode-num system=\"xmltv_ns\">{}.{}.</episode-num>",
            n(e.season),
            n(e.episode)
        );
        let _ = writeln!(
            out,
            "    <episode-num system=\"onscreen\">{}</episode-num>",
            e.label()
        );
    }
    match p.new_showing() {
        Some(false) => out.push_str("    <previously-shown />\n"),
        Some(true) => out.push_str("    <new />\n"),
        None => {}
    }
    if let Some(r) = p.rating() {
        for (system, value) in ratings(r, &guide.ratings) {
            let _ = writeln!(
                out,
                "    <rating system=\"{}\">\n      <value>{}</value>\n    </rating>",
                escape(&system),
                escape(&value)
            );
        }
    }
    out.push_str("  </programme>\n");
}

/// The ratings of `a` as (system, value).
fn ratings(a: &Advisory, systems: &[RatingSystem]) -> Vec<(String, String)> {
    let mut v = Vec::new();
    if let Some(us) = a.us {
        let tv = |s: &str| Some(("VCHIP".to_owned(), s.to_owned()));
        let r = match us {
            UsRating::TvNone => None,
            UsRating::TvY => tv("TV-Y"),
            UsRating::TvY7 { .. } => tv("TV-Y7"),
            UsRating::TvG => tv("TV-G"),
            UsRating::TvPg(_) => tv("TV-PG"),
            UsRating::Tv14(_) => tv("TV-14"),
            UsRating::TvMa(_) => tv("TV-MA"),
            UsRating::Mpaa(m) => match m {
                Mpaa::NotApplicable => None,
                Mpaa::G => Some("G"),
                Mpaa::Pg => Some("PG"),
                Mpaa::Pg13 => Some("PG-13"),
                Mpaa::R => Some("R"),
                Mpaa::Nc17 => Some("NC-17"),
                Mpaa::X => Some("X"),
                Mpaa::NotRated => Some("NR"),
            }
            .map(|s| ("MPAA".to_owned(), s.to_owned())),
        };
        v.extend(r);
    }
    for rr in &a.regions {
        let Some(sys) = systems.iter().find(|s| s.region() == rr.region) else {
            continue;
        };
        let value = if rr.description.is_empty() {
            rr.values
                .iter()
                .filter_map(|&(d, val)| {
                    let dim = sys.dimensions().get(usize::from(d))?;
                    let x = dim.values.get(usize::from(val).checked_sub(1)?)?;
                    Some(x.abbrev.clone())
                })
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            rr.description.clone()
        };
        if !value.is_empty() {
            v.push((sys.name().to_owned(), value));
        }
    }
    v
}

/// GPS seconds `gps` as XMLTV's UTC time.
fn time(gps: i64, leap: LeapSeconds) -> String {
    let unix = gps + tb_psip::gps::GPS_EPOCH_UNIX - i64::from(leap.0);
    let days = unix.div_euclid(86_400);
    let secs = unix.rem_euclid(86_400);
    // civil from days (proleptic Gregorian)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}{m:02}{d:02}{:02}{:02}{:02} +0000",
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    )
}

/// `s` as XML character data or an attribute's value. The guide's text has no character XML
/// 1.0 refuses (`guide::Text`); any other control character is dropped here all the same.
fn escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&apos;"),
            '\n' => o.push('\n'),
            c if c.is_control() => {}
            c => o.push(c),
        }
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guide::{Channel, Draft, Program};
    use tb_psip::gps::GpsSeconds;
    use tb_psip::lineup::{ChannelNumber, SourceId};
    use tb_psip::rating::Dlsv;

    const LEAP: LeapSeconds = LeapSeconds(18);

    #[test]
    fn times_are_utc() {
        let g = |unix: i64| GpsSeconds::from_unix(unix, LEAP).unwrap().0;
        assert_eq!(
            time(i64::from(g(316_051_200)), LEAP),
            "19800107000000 +0000"
        );
        // 2026-12-04 20:30:15 UTC; 2024-02-29 23:59:59 UTC
        assert_eq!(
            time(i64::from(g(1_796_416_215)), LEAP),
            "20261204203015 +0000"
        );
        assert_eq!(
            time(i64::from(g(1_709_251_199)), LEAP),
            "20240229235959 +0000"
        );
    }

    fn channel(service: &str, minor: u16, in_guide: bool) -> Channel {
        Channel {
            service: service.into(),
            tsid: 1,
            number: ChannelNumber::new(20, minor).unwrap(),
            short_name: "WALL".into(),
            long_name: Some("Wall & Co".into()),
            source: SourceId::new(minor).unwrap(),
            in_guide,
        }
    }

    #[test]
    fn a_document() {
        let now_unix = 1_796_415_600; // 2026-12-04 20:20 UTC: window 18:00–21:00
        let now = GpsSeconds::from_unix(now_unix, LEAP).unwrap();
        let p = Program::new(
            Draft {
                start_unix: now_unix - 1200,
                seconds: 3600,
                title: "Tom & Jerry <Live>",
                subtitle: Some("Pilot"),
                description: Some("Line one\nline \"two\""),
                season: Some(2),
                episode: Some(5),
                categories: vec!["Series", "Animation"],
                date: Some("1999-05-03"),
                new: Some(false),
                image: Some("https://example.com/a.jpg?x=1&y=2"),
                rating: Advisory {
                    us: Some(UsRating::Tv14(Dlsv {
                        l: true,
                        ..Dlsv::default()
                    })),
                    regions: Vec::new(),
                },
            },
            LEAP,
        )
        .unwrap();
        let cfg = tb_psip::build::GuideConfig {
            windows: 2,
            ..Default::default()
        };
        let guide = Guide::new(
            now,
            LEAP,
            &cfg,
            &[],
            [
                (channel("wall", 1, true), vec![p]),
                (channel("secret", 2, false), Vec::new()),
            ],
        );
        let doc = document(&guide);
        let want = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE tv SYSTEM "xmltv.dtd">
<tv generator-info-name="totalblonder" source-info-name="totalblonder">
  <channel id="wall">
    <display-name>20.1 WALL</display-name>
    <display-name>20.1</display-name>
    <display-name>WALL</display-name>
    <display-name>Wall &amp; Co</display-name>
  </channel>
  <programme start="20261204200000 +0000" stop="20261204210000 +0000" channel="wall">
    <title lang="en">Tom &amp; Jerry &lt;Live&gt;</title>
    <sub-title lang="en">Pilot</sub-title>
    <desc lang="en">Line one
line &quot;two&quot;</desc>
    <date>19990503</date>
    <category lang="en">Series</category>
    <category lang="en">Animation</category>
    <icon src="https://example.com/a.jpg?x=1&amp;y=2" />
    <episode-num system="xmltv_ns">1.4.</episode-num>
    <episode-num system="onscreen">S2 E5</episode-num>
    <previously-shown />
    <rating system="VCHIP">
      <value>TV-14</value>
    </rating>
  </programme>
  <programme start="20261204210000 +0000" stop="20261205000000 +0000" channel="wall">
    <title lang="en">WALL</title>
  </programme>
</tv>
"#;
        assert_eq!(doc, want);
    }

    #[test]
    fn ratings_of_our_own_by_name() {
        use tb_psip::rating::{RatingDimension, RatingValue, RegionRating};
        let v = |a: &str| RatingValue {
            abbrev: a.into(),
            text: a.into(),
        };
        let sys = RatingSystem::new(
            16,
            "Japan",
            vec![RatingDimension {
                name: "Eirin".into(),
                graduated: true,
                values: vec![v("G"), v("PG12"), v("R15+")],
            }],
        )
        .unwrap();
        let a = Advisory {
            us: Some(UsRating::Mpaa(Mpaa::Pg13)),
            regions: vec![RegionRating {
                region: 16,
                values: vec![(0, 3)],
                description: String::new(),
            }],
        };
        assert_eq!(
            ratings(&a, &[sys]),
            [
                ("MPAA".to_owned(), "PG-13".to_owned()),
                ("Japan".to_owned(), "R15+".to_owned())
            ]
        );
    }
}
