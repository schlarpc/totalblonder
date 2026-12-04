//! The program guide: one model, and every view of it made from that (SPEC §7.5).
//!
//! An airing is a [`Program`]: what its source said (the schedule file, an input's feed;
//! `crate::schedule`), checked and bounded, and not yet cut to what any one view carries.
//! At each table rebuild the table thread makes a [`Guide`]: every channel of the plant with
//! its programs. From it come
//!
//! - each carrier's EIT and ETT ([`Guide::eit_schedules`]: the A/65 view, with the title and
//!   the description cut to what the tables carry, the length to the EIT's 20-bit field and
//!   the event's id from its start minute; `tb_psip::guide`),
//! - each PMT's rating of the event on air ([`Guide::current_rating`], SCTE 54 §7.9.3.11),
//! - the XMLTV document (`crate::xmltv`), whose listings are [`Guide::listing`]: the same
//!   programs and the same placeholders the EIT has, with the text whole, and the programs
//!   after the EIT's last window too.
//!
//! The snapshot is published ([`GuideSlot`]) so a reader sees the guide the tables were last
//! built from.

use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};

use tb_psip::descriptor::Descriptor;
use tb_psip::genre::{Genre, Genres};
use tb_psip::gps::{GpsSeconds, LeapSeconds};
use tb_psip::guide::{Event, Schedule, Trimmed, WINDOW, Window};
use tb_psip::lineup::{ChannelNumber, Program as LineupProgram, SourceId};
use tb_psip::rating::Advisory;
use tb_psip::tables::{EventId, EventLength};
use tb_psip::text::{Description, Title};

/// The longest title a program keeps, in characters. The EIT carries 96 UTF-16 code units of
/// it (`tb_psip::text::TITLE_UNITS`); other views carry this much.
pub const TITLE_CHARS: usize = 400;

/// The longest description a program keeps, in characters. The ETT carries 1,000 UTF-16 code
/// units of it (`tb_psip::text::DESCRIPTION_UNITS`); other views carry this much.
pub const DESCRIPTION_CHARS: usize = 8000;

/// Text of a guide: no control character but line breaks (each other one, and each run of
/// spaces and tabs, is one space), no line break at all in a [`Text::line`], trimmed, and at
/// most a bounded number of characters, cut between characters.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Text(String);

impl Text {
    /// One line of `s`: every control character, line breaks too, is a space.
    pub fn line(s: &str, max: usize) -> Text {
        Text::clean(s, max, false)
    }

    /// `s` with its line breaks (CR LF and CR are LF; three or more in a row are two).
    pub fn paragraphs(s: &str, max: usize) -> Text {
        Text::clean(s, max, true)
    }

    fn clean(s: &str, max: usize, breaks: bool) -> Text {
        let s = s.replace("\r\n", "\n").replace('\r', "\n");
        let mut out = String::with_capacity(s.len().min(max * 4));
        let mut space = false;
        let mut newlines = 0usize;
        for c in s.chars() {
            if breaks && c == '\n' {
                // (spaces before a line break are not kept)
                while out.ends_with(' ') {
                    out.pop();
                }
                space = false;
                if newlines < 2 && !out.is_empty() {
                    out.push('\n');
                }
                newlines += 1;
                continue;
            }
            if c.is_control() || c.is_whitespace() || is_noncharacter(c) {
                space = true;
                continue;
            }
            if space && !out.is_empty() && !out.ends_with('\n') {
                out.push(' ');
            }
            space = false;
            newlines = 0;
            out.push(c);
        }
        while out.ends_with(['\n', ' ']) {
            out.pop();
        }
        if let Some((i, _)) = out.char_indices().nth(max) {
            out.truncate(i);
            while out.ends_with(['\n', ' ']) {
                out.pop();
            }
        }
        Text(out)
    }

    /// The text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Nothing is left.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// U+FFFE, U+FFFF and the other noncharacters: no text for a receiver or an XML reader.
fn is_noncharacter(c: char) -> bool {
    let u = u32::from(c);
    (0xFDD0..=0xFDEF).contains(&u) || (u & 0xFFFE) == 0xFFFE
}

/// The most categories a program keeps.
pub const CATEGORIES: usize = 8;

/// The longest category, episode title or image URL a program keeps, in characters.
pub const SHORT_CHARS: usize = 200;

/// The longest image URL, in bytes.
pub const URL_BYTES: usize = 2000;

/// A program's place in its series: a season, an episode, or both, each from 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Episode {
    /// The season (series), from 1.
    pub season: Option<NonZeroU32>,
    /// The episode in its season, from 1.
    pub episode: Option<NonZeroU32>,
}

impl Episode {
    /// `season` and `episode` (each from 1; 0 is refused); none if both are none.
    pub fn new(season: Option<u64>, episode: Option<u64>) -> Result<Option<Episode>, String> {
        let one = |v: Option<u64>, what: &str| match v {
            None => Ok(None),
            Some(n) => u32::try_from(n)
                .ok()
                .and_then(NonZeroU32::new)
                .map(Some)
                .ok_or_else(|| format!("{what} {n}: a number from 1")),
        };
        let (season, episode) = (one(season, "season")?, one(episode, "episode")?);
        Ok((season.is_some() || episode.is_some()).then_some(Episode { season, episode }))
    }

    /// As a person reads it: `S2 E5`, `S2`, `E5`.
    pub fn label(&self) -> String {
        match (self.season, self.episode) {
            (Some(s), Some(e)) => format!("S{s} E{e}"),
            (Some(s), None) => format!("S{s}"),
            (None, Some(e)) => format!("E{e}"),
            (None, None) => String::new(),
        }
    }
}

/// A date a program was made or first shown: a year, a month of it, or a day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AirDate {
    /// The year, 1800–9999.
    pub year: u16,
    /// The month, 1–12, and the day in it, 1–31 (`None`: the year or the month only).
    pub month: Option<(u8, Option<u8>)>,
}

impl AirDate {
    /// `YYYY`, `YYYY-MM` or `YYYY-MM-DD`, a date of the proleptic Gregorian calendar.
    pub fn parse(s: &str) -> Result<AirDate, String> {
        let bad = || format!("date {s:?}: YYYY, YYYY-MM or YYYY-MM-DD");
        let mut parts = s.trim().split('-');
        let num = |p: Option<&str>, n: usize| -> Result<Option<u16>, String> {
            match p {
                None => Ok(None),
                Some(p) if p.len() == n && p.bytes().all(|b| b.is_ascii_digit()) => {
                    Ok(Some(p.parse().map_err(|_| bad())?))
                }
                Some(_) => Err(bad()),
            }
        };
        let year = num(parts.next(), 4)?.ok_or_else(bad)?;
        let month = num(parts.next(), 2)?;
        let day = num(parts.next(), 2)?;
        if parts.next().is_some() || !(1800..=9999).contains(&year) {
            return Err(bad());
        }
        let month = match (month, day) {
            (None, _) => None,
            (Some(m), d) => {
                if !(1..=12).contains(&m) {
                    return Err(bad());
                }
                if let Some(d) = d {
                    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
                    let days = [
                        31,
                        if leap { 29 } else { 28 },
                        31,
                        30,
                        31,
                        30,
                        31,
                        31,
                        30,
                        31,
                        30,
                        31,
                    ];
                    if d == 0 || d > days[usize::from(m - 1)] {
                        return Err(bad());
                    }
                }
                Some((m as u8, d.map(|d| d as u8)))
            }
        };
        Ok(AirDate { year, month })
    }

    /// The digits XMLTV writes (`YYYY`, `YYYYMM`, `YYYYMMDD`).
    pub fn digits(&self) -> String {
        match self.month {
            None => format!("{:04}", self.year),
            Some((m, None)) => format!("{:04}{m:02}", self.year),
            Some((m, Some(d))) => format!("{:04}{m:02}{d:02}", self.year),
        }
    }
}

/// An image's URL: `http` or `https`, at most [`URL_BYTES`], with no space, control
/// character, quote or angle bracket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageUrl(String);

impl ImageUrl {
    /// `s` if it is such a URL.
    pub fn new(s: &str) -> Result<ImageUrl, String> {
        let s = s.trim();
        let scheme = s.starts_with("http://") || s.starts_with("https://");
        let clean = s
            .chars()
            .all(|c| c.is_ascii_graphic() && !matches!(c, '"' | '\'' | '<' | '>' | '\\' | '`'));
        if scheme && clean && s.len() <= URL_BYTES && s.len() > "https://".len() {
            Ok(ImageUrl(s.to_owned()))
        } else {
            Err(format!("image {s:?}: an http or https URL"))
        }
    }

    /// The URL.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One airing of a channel's guide. Valid by construction ([`Program::new`]): it lasts at
/// least a second, its title is not empty, its rating can be written, and every other part
/// is bounded and checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    start: GpsSeconds,
    seconds: NonZeroU32,
    title: Text,
    subtitle: Option<Text>,
    description: Option<Text>,
    episode: Option<Episode>,
    categories: Vec<Text>,
    date: Option<AirDate>,
    new: Option<bool>,
    image: Option<ImageUrl>,
    rating: Option<Advisory>,
}

/// What a source says of one airing, before it is checked ([`Program::new`]).
#[derive(Debug, Clone, Default)]
pub struct Draft<'a> {
    /// Its start, Unix seconds.
    pub start_unix: i64,
    /// Its length, seconds.
    pub seconds: u64,
    /// The title.
    pub title: &'a str,
    /// The episode's own title.
    pub subtitle: Option<&'a str>,
    /// A description.
    pub description: Option<&'a str>,
    /// The season, from 1.
    pub season: Option<u64>,
    /// The episode in its season, from 1.
    pub episode: Option<u64>,
    /// Categories (`Movie`, `Series`, `News`, `Sports`, `Children`, …), the first the main
    /// one.
    pub categories: Vec<&'a str>,
    /// When it was made or first shown: `YYYY`, `YYYY-MM` or `YYYY-MM-DD`.
    pub date: Option<&'a str>,
    /// A first showing (`true`) or a repeat (`false`).
    pub new: Option<bool>,
    /// An image's URL (http or https).
    pub image: Option<&'a str>,
    /// Its rating (the US rating and those of our own); empty if it is not rated.
    pub rating: Advisory,
}

impl Program {
    /// The program `d` says. Refused: a start the guide's clock cannot hold, a length of
    /// zero, a title with no text, a rating that cannot be written, a season or an episode of
    /// 0, a date that is not one ([`AirDate::parse`]), an image that is not an http URL
    /// ([`ImageUrl`]). A length past `u32::MAX` seconds is cut to that; the text to
    /// [`TITLE_CHARS`], [`DESCRIPTION_CHARS`] and [`SHORT_CHARS`] ([`Text`]); the categories
    /// to the first [`CATEGORIES`] with text, each once. Text that is empty once cleaned is
    /// none.
    pub fn new(d: Draft<'_>, leap: LeapSeconds) -> Result<Program, String> {
        let start = GpsSeconds::from_unix(d.start_unix, leap).ok_or("start out of range")?;
        let seconds = NonZeroU32::new(u32::try_from(d.seconds).unwrap_or(u32::MAX))
            .ok_or("length must be at least 1 s")?;
        let title = Text::line(d.title, TITLE_CHARS);
        if title.is_empty() {
            return Err("the title has no text".into());
        }
        d.rating.check().map_err(|e| e.to_string())?;
        let mut categories: Vec<Text> = Vec::new();
        for c in &d.categories {
            let t = Text::line(c, SHORT_CHARS);
            if !t.is_empty() && !categories.contains(&t) && categories.len() < CATEGORIES {
                categories.push(t);
            }
        }
        Ok(Program {
            start,
            seconds,
            title,
            subtitle: d
                .subtitle
                .map(|s| Text::line(s, SHORT_CHARS))
                .filter(|t| !t.is_empty()),
            description: d
                .description
                .map(|s| Text::paragraphs(s, DESCRIPTION_CHARS))
                .filter(|t| !t.is_empty()),
            episode: Episode::new(d.season, d.episode)?,
            categories,
            date: d.date.map(AirDate::parse).transpose()?,
            new: d.new,
            image: d.image.map(ImageUrl::new).transpose()?,
            rating: (!d.rating.is_empty()).then_some(d.rating),
        })
    }

    /// Its start.
    pub fn start(&self) -> GpsSeconds {
        self.start
    }

    /// Its length, seconds.
    pub fn seconds(&self) -> u32 {
        self.seconds.get()
    }

    /// Its end, GPS seconds.
    pub fn end(&self) -> u64 {
        u64::from(self.start.0) + u64::from(self.seconds.get())
    }

    /// Makes it end at `end` (GPS seconds), if that is after its start: an input's guide
    /// stretches a program across a short gap (`crate::hls_input`).
    pub fn set_end(&mut self, end: u32) {
        if let Some(s) = end.checked_sub(self.start.0).and_then(NonZeroU32::new) {
            self.seconds = s;
        }
    }

    /// The title.
    pub fn title(&self) -> &Text {
        &self.title
    }

    /// The episode's own title.
    pub fn subtitle(&self) -> Option<&Text> {
        self.subtitle.as_ref()
    }

    /// The description.
    pub fn description(&self) -> Option<&Text> {
        self.description.as_ref()
    }

    /// Its place in its series.
    pub fn episode(&self) -> Option<Episode> {
        self.episode
    }

    /// Its categories, the main one first.
    pub fn categories(&self) -> &[Text] {
        &self.categories
    }

    /// When it was made or first shown.
    pub fn date(&self) -> Option<AirDate> {
        self.date
    }

    /// A first showing (`Some(true)`) or a repeat (`Some(false)`).
    pub fn new_showing(&self) -> Option<bool> {
        self.new
    }

    /// An image of it.
    pub fn image(&self) -> Option<&ImageUrl> {
        self.image.as_ref()
    }

    /// The text of its event ETM (A/65 §6.6): the episode (`S2 E5 · Its Title`) on the
    /// description's first line, as A/65 has no field of its own for it; either alone when
    /// the other is not given.
    pub fn eit_text(&self) -> Option<String> {
        let head: Vec<String> = self
            .episode
            .map(|e| e.label())
            .into_iter()
            .chain(self.subtitle.iter().map(|s| s.as_str().to_owned()))
            .collect();
        let head = head.join(" \u{b7} ");
        match (head.is_empty(), &self.description) {
            (true, None) => None,
            (true, Some(d)) => Some(d.as_str().to_owned()),
            (false, None) => Some(head),
            (false, Some(d)) => Some(format!("{head}: {}", d.as_str())),
        }
    }

    /// The rating.
    pub fn rating(&self) -> Option<&Advisory> {
        self.rating.as_ref()
    }

    /// Airs at `t`.
    pub fn airs_at(&self, t: GpsSeconds) -> bool {
        self.start.0 <= t.0 && u64::from(t.0) < self.end()
    }

    /// The EIT's event (A/65 §6.5): the id from the start minute (`(start / 60) mod 2^14`,
    /// stable for the program's life and unique in a channel's window, since programs do not
    /// overlap and a channel's guide keeps one of two that start in one minute), the length
    /// cut to the 20-bit field, the title and the description ([`Program::eit_text`]) cut to
    /// what the tables carry (`tb_psip::text`), the rating as a content advisory descriptor.
    pub fn eit_event(&self) -> Event {
        Event {
            id: EventId::wrapping(self.start.0 / 60),
            start: self.start,
            length: EventLength::clamped(self.seconds.get()),
            title: Title::new(self.title.as_str()),
            description: self.eit_text().map(|d| Description::new(&d)),
            descriptors: self
                .rating
                .iter()
                .map(|r| Descriptor::ContentAdvisory(r.clone()))
                .chain(self.genres().map(Descriptor::Genre))
                .collect(),
        }
    }

    /// Its genres for the EIT's genre descriptor (A/65 §6.9.13): each category that names a
    /// genre of Table 6.20 ([`genre_of`]), and a basic genre first when none of them is one,
    /// as the descriptor should have (p.78): [`basic_for`]. None when no category names one.
    pub fn genres(&self) -> Option<Genres> {
        let named: Vec<Genre> = self
            .categories
            .iter()
            .filter_map(|c| genre_of(c.as_str()))
            .collect();
        if named.is_empty() {
            return None;
        }
        let basic = (!named.iter().any(|g| g.is_basic())).then(|| basic_for(&named));
        Genres::new(basic.into_iter().chain(named))
    }
}

/// The genre of Table 6.20 a category names: by the table's own name (`Sci-Fi`, `Game/Quiz`),
/// or by a few names listings services use for one (`Animation`, `Kids`, `Science Fiction`,
/// `Game Show`, `Talk Show`, `Soap`, `Sport`, `Film`, …). Others (`Reality`) name none.
pub fn genre_of(category: &str) -> Option<Genre> {
    Genre::named(category).or_else(|| {
        let c = category.trim().to_ascii_lowercase();
        let name = match c.as_str() {
            "animation" | "anime" => "Animated",
            "kids" | "children's" | "childrens" => "Children",
            "science fiction" | "sci fi" | "scifi" => "Sci-Fi",
            "game show" | "quiz" => "Game/Quiz",
            "talk show" => "Talk",
            "soap" => "Soap Opera",
            "sport" => "Sports",
            "film" | "feature film" => "Movie",
            "documentaries" => "Documentary",
            "music video" => "Music",
            _ => return None,
        };
        Genre::named(name)
    })
}

/// The basic genre of a program whose genres are all of the detail group: Sports for a
/// sport, News for news, Movie for a classic film, Entertainment for anything else.
pub fn basic_for(details: &[Genre]) -> Genre {
    const SPORTS: [&str; 22] = [
        "Auto Racing",
        "Baseball",
        "Basketball",
        "Bowling",
        "Boxing",
        "Extreme Sports",
        "Football",
        "Golf",
        "Gymnastics",
        "Hockey",
        "Horse Racing",
        "Motorcycle Racing",
        "Olympics",
        "Racing",
        "Skating",
        "Skiing",
        "Soccer",
        "Tennis",
        "Track/Field",
        "Volleyball",
        "Wrestling",
        "Combat",
    ];
    const NEWS: [&str; 7] = [
        "Headlines",
        "News-International",
        "News-Local",
        "News-National",
        "News-Regional",
        "Weather",
        "Bulletin",
    ];
    let any = |names: &[&str]| details.iter().any(|g| names.contains(&g.name()));
    if any(&SPORTS) {
        Genre::SPORTS
    } else if any(&NEWS) {
        Genre::NEWS
    } else if any(&["Classic Film"]) {
        Genre::MOVIE
    } else {
        Genre::ENTERTAINMENT
    }
}

/// A channel of the plant, as the guide names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Channel {
    /// The program's id in the configuration (`[[carrier.program]] id`).
    pub service: String,
    /// The carrier's transport_stream_id.
    pub tsid: u16,
    /// The number the viewer tunes.
    pub number: ChannelNumber,
    /// The CVCT's short_name.
    pub short_name: String,
    /// The extended channel name, if any.
    pub long_name: Option<String>,
    /// Its source_id.
    pub source: SourceId,
    /// Shown in a guide (A/65 §6.3.1: `hide_guide` clear, or the channel not hidden).
    pub in_guide: bool,
}

impl Channel {
    /// The channel of `p`, the configuration's `service`, on carrier `tsid`.
    pub fn of(service: &str, tsid: u16, p: &LineupProgram) -> Channel {
        let c = &p.channel;
        Channel {
            service: service.to_owned(),
            tsid,
            number: c.number,
            short_name: c.short_name.text(),
            long_name: c
                .long_name
                .as_ref()
                .and_then(|m| m.0.first())
                .map(|s| s.text.clone()),
            source: c.source_id,
            in_guide: !c.hidden || !c.hide_guide,
        }
    }

    /// The title of its placeholder events (SPEC §7.5): its short name.
    pub fn placeholder_title(&self) -> &str {
        &self.short_name
    }
}

/// A channel and its programs: in start order, none overlapping another, none starting in the
/// minute another starts in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelGuide {
    /// The channel.
    pub channel: Channel,
    programs: Vec<Program>,
}

impl ChannelGuide {
    /// The guide of `channel` from `programs` in any order: taken in start order, the longer
    /// first of two that start together; one that starts before the one taken last ends, or
    /// in the minute it started, is left out (and counted).
    pub fn new(channel: Channel, mut programs: Vec<Program>) -> (ChannelGuide, u32) {
        programs.sort_by_key(|p| (p.start, std::cmp::Reverse(p.seconds)));
        let mut kept: Vec<Program> = Vec::with_capacity(programs.len());
        let mut left = 0;
        for p in programs {
            if kept
                .last()
                .is_some_and(|k| u64::from(p.start.0) < k.end() || p.start.0 / 60 == k.start.0 / 60)
            {
                left += 1;
                continue;
            }
            kept.push(p);
        }
        (
            ChannelGuide {
                channel,
                programs: kept,
            },
            left,
        )
    }

    /// The programs, in start order.
    pub fn programs(&self) -> &[Program] {
        &self.programs
    }
}

/// An entry of a channel's listing ([`Guide::listing`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Listed<'a> {
    /// A program.
    Program(&'a Program),
    /// A window of the EIT with no program (SPEC §7.5): titled
    /// [`Channel::placeholder_title`], from `start` for [`WINDOW`] seconds.
    Placeholder {
        /// Its start.
        start: GpsSeconds,
    },
}

impl Listed<'_> {
    /// Its start.
    pub fn start(&self) -> GpsSeconds {
        match self {
            Listed::Program(p) => p.start,
            Listed::Placeholder { start } => *start,
        }
    }

    /// Its end, GPS seconds.
    pub fn end(&self) -> u64 {
        match self {
            Listed::Program(p) => p.end(),
            Listed::Placeholder { start } => u64::from(start.0) + u64::from(WINDOW),
        }
    }
}

/// The guide of the plant at one rebuild.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Guide {
    /// When it was made.
    pub now: GpsSeconds,
    /// GPS − UTC.
    pub leap: LeapSeconds,
    /// The EIT's windows (`[guide] length_h` / 3).
    pub windows: u8,
    /// Windows with no program have a placeholder (`[tuning.guide] placeholders`).
    pub placeholders: bool,
    /// Every channel, carrier by carrier in lineup order.
    pub channels: Vec<ChannelGuide>,
    /// Programs the sources gave that a channel's guide left out (overlapping one before, or
    /// starting in its minute).
    pub left_out: u32,
    /// The rating systems of our own, for their names.
    pub ratings: Vec<tb_psip::rating::RatingSystem>,
}

/// The guide the tables were last built from, for its readers (the XMLTV document).
pub type GuideSlot = Arc<Mutex<Option<Arc<Guide>>>>;

impl Guide {
    /// The guide at `now` of `channels`, each with the programs its sources give.
    pub fn new(
        now: GpsSeconds,
        leap: LeapSeconds,
        guide: &tb_psip::build::GuideConfig,
        ratings: &[tb_psip::rating::RatingSystem],
        channels: impl IntoIterator<Item = (Channel, Vec<Program>)>,
    ) -> Guide {
        let mut left_out = 0;
        let channels = channels
            .into_iter()
            .map(|(c, p)| {
                let (g, left) = ChannelGuide::new(c, p);
                left_out += left;
                g
            })
            .collect();
        Guide {
            now,
            leap,
            windows: guide.windows.max(1),
            placeholders: guide.placeholders,
            channels,
            left_out,
            ratings: ratings.to_vec(),
        }
    }

    /// The channel of `service` on carrier `tsid`.
    pub fn channel(&self, tsid: u16, service: &str) -> Option<&ChannelGuide> {
        self.channels
            .iter()
            .find(|c| c.channel.tsid == tsid && c.channel.service == service)
    }

    /// The EIT schedules of carrier `tsid`'s channels, and what they left out
    /// (`tb_psip::guide::Schedule::new`: what a window of the tables holds). Placeholders are
    /// made by `tb_psip::build` for the windows with no event, titled with each schedule's
    /// name, [`Channel::placeholder_title`].
    pub fn eit_schedules(&self, tsid: u16) -> (Vec<Schedule>, Trimmed) {
        let mut all = Trimmed::default();
        let schedules = self
            .channels
            .iter()
            .filter(|c| c.channel.tsid == tsid)
            .map(|c| {
                let events = c.programs.iter().map(Program::eit_event).collect();
                let (s, t) = Schedule::new(
                    c.channel.source,
                    c.channel.placeholder_title(),
                    events,
                    self.leap,
                );
                all.events += t.events;
                all.descriptions += t.descriptions;
                s
            })
            .collect();
        (schedules, all)
    }

    /// The rating of the program of `service` (carrier `tsid`) airing at `now`, if it is
    /// rated.
    pub fn current_rating(&self, tsid: u16, service: &str, now: GpsSeconds) -> Option<Advisory> {
        self.channel(tsid, service)?
            .programs
            .iter()
            .find(|p| p.airs_at(now))
            .and_then(|p| p.rating.clone())
    }

    /// The EIT's first window: the one `now` is in.
    pub fn first_window(&self) -> Window {
        Window::of(self.now, self.leap)
    }

    /// A channel's listing: from the start of the EIT's first window on, every program that
    /// ends after it, and (with placeholders) one placeholder for each of the EIT's windows
    /// that no program overlaps: what the EIT has, and every program after its last window.
    /// In start order, none overlapping.
    pub fn listing<'a>(&self, c: &'a ChannelGuide) -> Vec<Listed<'a>> {
        let w0 = self.first_window();
        let from = u64::from(w0.start(self.leap).0);
        let mut out: Vec<Listed<'a>> = c
            .programs
            .iter()
            .filter(|p| p.end() > from)
            .map(Listed::Program)
            .collect();
        if self.placeholders {
            for k in 0..u32::from(self.windows) {
                let w = w0.plus(k);
                let ws = u64::from(w.start(self.leap).0);
                let we = ws + u64::from(WINDOW);
                let empty = !c
                    .programs
                    .iter()
                    .any(|p| u64::from(p.start.0) < we && p.end() > ws);
                if empty {
                    out.push(Listed::Placeholder {
                        start: w.start(self.leap),
                    });
                }
            }
            out.sort_by_key(Listed::start);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEAP: LeapSeconds = LeapSeconds(18);

    fn program(start_unix: i64, seconds: u64, title: &str) -> Program {
        Program::new(
            Draft {
                start_unix,
                seconds,
                title,
                ..Draft::default()
            },
            LEAP,
        )
        .unwrap()
    }

    #[test]
    fn text_is_cleaned_and_bounded() {
        assert_eq!(Text::line(" a\tb\r\nc\u{7}  d ", 100).as_str(), "a b c d");
        assert_eq!(
            Text::paragraphs("one  \r\ntwo\n\n\n\nthree\u{FFFE}\n", 100).as_str(),
            "one\ntwo\n\nthree"
        );
        assert_eq!(
            Text::line("\u{65e5}\u{672c}\u{8a9e}", 2).as_str(),
            "\u{65e5}\u{672c}"
        );
        assert_eq!(Text::line("ab cd", 3).as_str(), "ab");
        assert!(Text::line("\u{0}\u{1}  ", 9).is_empty());
    }

    #[test]
    fn programs_are_refused_or_bounded() {
        let d = |seconds, title| Draft {
            start_unix: 1_795_000_000,
            seconds,
            title,
            ..Draft::default()
        };
        assert!(Program::new(d(0, "x"), LEAP).is_err());
        assert!(Program::new(d(60, " \t "), LEAP).is_err());
        let p = Program::new(d(u64::MAX, &"x".repeat(1000)), LEAP).unwrap();
        assert_eq!(p.seconds(), u32::MAX);
        assert_eq!(p.title().as_str().len(), TITLE_CHARS);
        let e = p.eit_event();
        assert_eq!(e.length, EventLength::MAX);
        assert_eq!(e.title.as_str().len(), tb_psip::text::TITLE_UNITS);
    }

    #[test]
    fn the_details_are_checked_and_the_eit_carries_the_episode() {
        let d = || Draft {
            start_unix: 1_795_000_000,
            seconds: 1800,
            title: "Show",
            ..Draft::default()
        };
        let p = Program::new(
            Draft {
                subtitle: Some(" The\nPilot "),
                season: Some(2),
                episode: Some(5),
                description: Some("It begins."),
                categories: vec!["Series", "", "Drama", "Series"],
                date: Some("2019-02-28"),
                new: Some(true),
                image: Some("https://example.com/a.jpg"),
                ..d()
            },
            LEAP,
        )
        .unwrap();
        assert_eq!(p.subtitle().unwrap().as_str(), "The Pilot");
        let cats: Vec<&str> = p.categories().iter().map(Text::as_str).collect();
        assert_eq!(cats, ["Series", "Drama"]);
        assert_eq!(p.date().unwrap().digits(), "20190228");
        assert_eq!(p.eit_text().unwrap(), "S2 E5 \u{b7} The Pilot: It begins.");
        assert_eq!(
            p.eit_event().description.unwrap().as_str(),
            "S2 E5 \u{b7} The Pilot: It begins."
        );
        let e = |x: Draft<'static>| Program::new(x, LEAP).is_err();
        assert!(e(Draft {
            season: Some(0),
            ..d()
        }));
        assert!(e(Draft {
            date: Some("2019-02-29"),
            ..d()
        }));
        assert!(e(Draft {
            date: Some("19"),
            ..d()
        }));
        assert!(e(Draft {
            image: Some("file:///etc/passwd"),
            ..d()
        }));
        assert!(e(Draft {
            image: Some("https://a/\"><x>"),
            ..d()
        }));
        assert_eq!(AirDate::parse("2000-02-29").unwrap().digits(), "20000229");
        assert_eq!(AirDate::parse("1999").unwrap().digits(), "1999");
        assert_eq!(AirDate::parse("1999-07").unwrap().digits(), "199907");
        assert!(AirDate::parse("1900-02-29").is_err());
        let only = Program::new(
            Draft {
                episode: Some(3),
                ..d()
            },
            LEAP,
        )
        .unwrap();
        assert_eq!(only.eit_text().unwrap(), "E3");
        assert_eq!(Program::new(d(), LEAP).unwrap().eit_text(), None);
    }

    /// The EIT's genre descriptor from the categories: by Table 6.20's names and a few
    /// aliases, a basic genre first when none is given, none when nothing names one.
    #[test]
    fn genres_from_categories() {
        let g = |cats: Vec<&'static str>| {
            Program::new(
                Draft {
                    start_unix: 1_795_000_000,
                    seconds: 60,
                    title: "x",
                    categories: cats,
                    ..Draft::default()
                },
                LEAP,
            )
            .unwrap()
            .genres()
            .map(|g| g.genres().iter().map(|x| x.name()).collect::<Vec<_>>())
        };
        assert_eq!(
            g(vec!["Series", "Animation", "Reality"]),
            Some(vec!["Entertainment", "Series", "Animated"])
        );
        assert_eq!(g(vec!["Movie", "Western"]), Some(vec!["Movie", "Western"]));
        assert_eq!(g(vec!["soccer"]), Some(vec!["Sports", "Soccer"]));
        assert_eq!(g(vec!["Weather"]), Some(vec!["News", "Weather"]));
        assert_eq!(g(vec!["Reality", "Unknown"]), None);
        assert_eq!(g(vec![]), None);
        let p = Program::new(
            Draft {
                start_unix: 1_795_000_000,
                seconds: 60,
                title: "x",
                categories: vec!["News"],
                ..Draft::default()
            },
            LEAP,
        )
        .unwrap();
        assert!(matches!(
            &p.eit_event().descriptors[..],
            [Descriptor::Genre(g)] if g.genres() == [Genre::NEWS]
        ));
    }

    #[test]
    fn a_channel_keeps_programs_that_do_not_overlap_or_share_a_minute() {
        let ch = Channel {
            service: "s".into(),
            tsid: 1,
            number: ChannelNumber::new(2, 1).unwrap(),
            short_name: "S".into(),
            long_name: None,
            source: SourceId::new(1).unwrap(),
            in_guide: true,
        };
        let t = 1_795_000_200; // a minute's start
        let (g, left) = ChannelGuide::new(
            ch,
            vec![
                program(t + 3600, 60, "late"),
                program(t, 1800, "a"),
                program(t, 3600, "longer"),
                program(t + 3600 + 10, 60, "same minute"),
                program(t + 1800, 60, "inside"),
            ],
        );
        let titles: Vec<&str> = g.programs().iter().map(|p| p.title().as_str()).collect();
        assert_eq!(titles, ["longer", "late"]);
        assert_eq!(left, 3);
    }

    #[test]
    fn the_listing_is_what_the_eit_has_and_what_comes_after() {
        let now_unix = 1_795_656_600 + 5400; // 2026-11-26 01:30 UTC
        let now = GpsSeconds::from_unix(now_unix, LEAP).unwrap();
        let w0 = Window::of(now, LEAP).start(LEAP).to_unix(LEAP);
        let ch = Channel {
            service: "s".into(),
            tsid: 1,
            number: ChannelNumber::new(2, 1).unwrap(),
            short_name: "S".into(),
            long_name: None,
            source: SourceId::new(1).unwrap(),
            in_guide: true,
        };
        let cfg = tb_psip::build::GuideConfig {
            windows: 4,
            ..Default::default()
        };
        let guide = Guide::new(
            now,
            LEAP,
            &cfg,
            &[],
            [(
                ch,
                vec![
                    program(w0 - 7200, 3600, "ended before the window"),
                    program(w0 - 600, 1200, "into the first window"),
                    program(w0 + 3 * 3 * 3600, 600, "in the fourth window"),
                    program(w0 + 30 * 3600, 600, "after the last window"),
                ],
            )],
        );
        let c = &guide.channels[0];
        let l = guide.listing(c);
        let names: Vec<String> = l
            .iter()
            .map(|x| match x {
                Listed::Program(p) => p.title().as_str().to_owned(),
                Listed::Placeholder { start } => {
                    format!("placeholder {}", (start.to_unix(LEAP) - w0) / 3600)
                }
            })
            .collect();
        assert_eq!(
            names,
            [
                "into the first window",
                "placeholder 3",
                "placeholder 6",
                "in the fourth window",
                "after the last window"
            ]
        );
        // The EIT has the same events, and the same windows empty.
        let (s, t) = guide.eit_schedules(1);
        assert_eq!(t, Trimmed::default());
        assert_eq!(s[0].events().len(), 4);
        assert_eq!(s[0].name(), "S");
        assert!(guide.eit_schedules(2).0.is_empty());
    }
}
