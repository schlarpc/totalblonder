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

/// One airing of a channel's guide. Valid by construction ([`Program::new`]): it lasts at
/// least a second, its title is not empty, its rating can be written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    start: GpsSeconds,
    seconds: NonZeroU32,
    title: Text,
    description: Option<Text>,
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
    /// A description.
    pub description: Option<&'a str>,
    /// Its rating (the US rating and those of our own); empty if it is not rated.
    pub rating: Advisory,
}

impl Program {
    /// The program `d` says. Refused: a start the guide's clock cannot hold, a length of
    /// zero, a title with no text, a rating that cannot be written. A length past
    /// `u32::MAX` seconds is cut to that; the text to [`TITLE_CHARS`] and
    /// [`DESCRIPTION_CHARS`] ([`Text`]). A description with no text is none.
    pub fn new(d: Draft<'_>, leap: LeapSeconds) -> Result<Program, String> {
        let start = GpsSeconds::from_unix(d.start_unix, leap).ok_or("start out of range")?;
        let seconds = NonZeroU32::new(u32::try_from(d.seconds).unwrap_or(u32::MAX))
            .ok_or("length must be at least 1 s")?;
        let title = Text::line(d.title, TITLE_CHARS);
        if title.is_empty() {
            return Err("the title has no text".into());
        }
        d.rating.check().map_err(|e| e.to_string())?;
        Ok(Program {
            start,
            seconds,
            title,
            description: d
                .description
                .map(|s| Text::paragraphs(s, DESCRIPTION_CHARS))
                .filter(|t| !t.is_empty()),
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

    /// The description.
    pub fn description(&self) -> Option<&Text> {
        self.description.as_ref()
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
    /// cut to the 20-bit field, the title and the description cut to what the tables carry
    /// (`tb_psip::text`), the rating as a content advisory descriptor.
    pub fn eit_event(&self) -> Event {
        Event {
            id: EventId::wrapping(self.start.0 / 60),
            start: self.start,
            length: EventLength::clamped(self.seconds.get()),
            title: Title::new(self.title.as_str()),
            description: self
                .description
                .as_ref()
                .map(|d| Description::new(d.as_str())),
            descriptors: self
                .rating
                .iter()
                .map(|r| Descriptor::ContentAdvisory(r.clone()))
                .collect(),
        }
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
}

/// The guide the tables were last built from, for its readers (the XMLTV document).
pub type GuideSlot = Arc<Mutex<Option<Arc<Guide>>>>;

impl Guide {
    /// The guide at `now` of `channels`, each with the programs its sources give.
    pub fn new(
        now: GpsSeconds,
        leap: LeapSeconds,
        guide: &tb_psip::build::GuideConfig,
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
