//! The program guide's time structure (A/65 §5, §6.5–6.6; SPEC §7.5).
//!
//! - Windows are three hours long and start at 00, 03, … 21 h UTC. Window `w` is counted from
//!   the GPS epoch in UTC seconds (1980-01-06 00:00 UTC is itself a boundary), so
//!   `w = (gps − leap) / 10800`.
//! - EIT-k is the window `now + k`. Window `w` always uses EIT PID `0x1D00 + (w mod 128)` and
//!   event ETT PID `0x1E00 + (w mod 128)`: at a boundary only the MGT changes, which is how
//!   the standard expects the roll (A/65 Annex D.9); version numbers are kept per PID.
//! - An event that spans windows appears in each with the same `event_id` (A/65 §6.5, p.40).
//! - An [`Event`] holds only what its fields of the EIT and the ETT can carry ([`Title`],
//!   [`Description`], [`EventLength`]), and a [`Schedule`] only events that an EIT can list:
//!   in start order, not overlapping, each `event_id` once in a window. So the guide's text and
//!   times, which come from outside (an HLS input's date ranges, the schedule file), cannot
//!   make a table that does not build.
//! - A [`Schedule`] also holds no more per window than a guide needs
//!   ([`EVENTS_PER_WINDOW`], [`DESCRIPTION_UNITS_PER_WINDOW`]), so one service's events cannot
//!   grow the tables without limit. The limit on what the tables may take of the carrier is the
//!   mux's (`tb_mux::carousel`); these keep a guide inside it.

use std::collections::BTreeMap;

use tb_ts::Pid;

use crate::descriptor::Descriptor;
use crate::gps::{GpsSeconds, LeapSeconds};
use crate::lineup::{EtmLocation, SourceId};
use crate::tables::{EitEvent, EtmId, EventId, EventLength};
use crate::text::{Description, Title};

/// Seconds in a guide window.
pub const WINDOW: u32 = 3 * 3600;

/// The most events of one service in one window: an average of five minutes each, which
/// covers a block of short programs. A guide of half-hour programs has six.
pub const EVENTS_PER_WINDOW: usize = 36;

/// The most description text of one service in one window, in UTF-16 code units: four
/// descriptions of the greatest length ([`crate::text::DESCRIPTION_UNITS`]), or one of 110
/// characters for each of [`EVENTS_PER_WINDOW`] events.
pub const DESCRIPTION_UNITS_PER_WINDOW: usize = 4000;

/// A three-hour window, counted from the GPS epoch in UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Window(pub u32);

impl Window {
    /// The window containing `t`.
    pub fn of(t: GpsSeconds, leap: LeapSeconds) -> Window {
        Window(t.0.saturating_sub(u32::from(leap.0)) / WINDOW)
    }

    /// Its first second, as GPS time.
    pub fn start(self, leap: LeapSeconds) -> GpsSeconds {
        GpsSeconds(self.0 * WINDOW + u32::from(leap.0))
    }

    /// The window `k` after this one.
    #[must_use]
    pub fn plus(self, k: u32) -> Window {
        Window(self.0 + k)
    }

    /// Its EIT PID.
    pub fn eit_pid(self) -> Pid {
        Pid::new(0x1D00 + (self.0 % 128) as u16).unwrap_or(Pid::NULL)
    }

    /// Its event ETT PID.
    pub fn ett_pid(self) -> Pid {
        Pid::new(0x1E00 + (self.0 % 128) as u16).unwrap_or(Pid::NULL)
    }
}

/// The channel ETT's PID (SPEC §7.1).
pub fn channel_ett_pid() -> Pid {
    Pid::new(0x1E80).unwrap_or(Pid::NULL)
}

/// One event of a service's schedule.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Event {
    /// Stable for the event's life.
    pub id: EventId,
    /// Start.
    pub start: GpsSeconds,
    /// Duration.
    pub length: EventLength,
    /// Title.
    pub title: Title,
    /// Description (sent as an event ETM), if any.
    pub description: Option<Description>,
    /// Event descriptors (caption service, AC-3, rating).
    pub descriptors: Vec<Descriptor>,
}

impl Event {
    /// Its end, GPS seconds (past 32 bits for an event at the end of time).
    pub fn end(&self) -> u64 {
        u64::from(self.start.0) + u64::from(self.length.get())
    }

    /// The windows it overlaps, first and last.
    fn windows(&self, leap: LeapSeconds) -> (u32, u32) {
        let leap = u64::from(leap.0);
        let w = |t: u64| (t.saturating_sub(leap) / u64::from(WINDOW)) as u32;
        // The length is at least one second, so the last second is not before the start.
        (w(u64::from(self.start.0)), w(self.end() - 1))
    }
}

/// What [`Schedule::new`] left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Trimmed {
    /// Events left out: overlapping an earlier one, with the `event_id` of another event of a
    /// window they share, or in a window that has [`EVENTS_PER_WINDOW`] events.
    pub events: u32,
    /// Descriptions left out, the event kept: a window the event is in has
    /// [`DESCRIPTION_UNITS_PER_WINDOW`] of text.
    pub descriptions: u32,
}

/// What the events taken so far use of one window.
#[derive(Default)]
struct WindowUse {
    ids: Vec<EventId>,
    description_units: usize,
}

/// A service's schedule: events in start order that do not overlap, and no two events of one
/// window with the same `event_id` (A/65 §6.5, p.40–43); in every window at most
/// [`EVENTS_PER_WINDOW`] events and [`DESCRIPTION_UNITS_PER_WINDOW`] of description text.
/// Valid by construction: every window of it makes an EIT instance, of a bounded size.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Schedule {
    source: SourceId,
    name: String,
    events: Vec<Event>,
}

impl Schedule {
    /// The schedule of `source` (named `name`, for placeholder events) from `events` in any
    /// order. Events are taken in start order, the longer first of two that start together;
    /// one that breaks a rule against the events already taken, or is in a window that is
    /// full, is left out and counted. An event keeps its description if every window it is in
    /// has room for the text; an event is in or out of every window alike, and so is its
    /// description (A/65 §6.5: an event that spans windows is in each). `leap` places the
    /// windows.
    pub fn new(
        source: SourceId,
        name: &str,
        mut events: Vec<Event>,
        leap: LeapSeconds,
    ) -> (Schedule, Trimmed) {
        let room = |u: Option<&WindowUse>, units: usize| {
            u.is_none_or(|u| u.description_units + units <= DESCRIPTION_UNITS_PER_WINDOW)
        };
        events.sort_by_key(|e| (e.start, std::cmp::Reverse(e.length)));
        let mut trimmed = Trimmed::default();
        let mut kept: Vec<Event> = Vec::with_capacity(events.len());
        let mut used: BTreeMap<u32, WindowUse> = BTreeMap::new();
        for mut e in events {
            let (first, last) = e.windows(leap);
            let overlaps = kept.last().is_some_and(|k| u64::from(e.start.0) < k.end());
            let refused = (first..=last).any(|w| {
                used.get(&w)
                    .is_some_and(|u| u.ids.contains(&e.id) || u.ids.len() >= EVENTS_PER_WINDOW)
            });
            if overlaps || refused {
                trimmed.events += 1;
                continue;
            }
            let mut units = e.description.as_ref().map_or(0, Description::units);
            if !(first..=last).all(|w| room(used.get(&w), units)) {
                e.description = None;
                trimmed.descriptions += 1;
                units = 0;
            }
            for w in first..=last {
                let u = used.entry(w).or_default();
                u.ids.push(e.id);
                u.description_units += units;
            }
            kept.push(e);
        }
        let schedule = Schedule {
            source,
            name: name.to_owned(),
            events: kept,
        };
        (schedule, trimmed)
    }

    /// A schedule with no events.
    pub fn empty(source: SourceId, name: &str) -> Schedule {
        Schedule {
            source,
            name: name.to_owned(),
            events: Vec::new(),
        }
    }

    /// The service.
    pub fn source(&self) -> SourceId {
        self.source
    }

    /// The service's name, for placeholder events.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The events, in start order.
    pub fn events(&self) -> &[Event] {
        &self.events
    }
}

/// Placeholder event for a window with no scheduled event (SPEC §7.5: the guide is never
/// blank): the whole window, titled with the service's name, id `w mod 2^14`.
pub fn placeholder(
    w: Window,
    name: &str,
    leap: LeapSeconds,
    descriptors: Vec<Descriptor>,
) -> Event {
    Event {
        id: EventId::wrapping(w.0),
        start: w.start(leap),
        length: EventLength::clamped(WINDOW),
        title: Title::new(name),
        description: None,
        descriptors,
    }
}

/// The EIT events of `schedule` that overlap window `w` (or a placeholder when none does and
/// `fill` is set), in start order.
pub fn events_in(
    schedule: &Schedule,
    w: Window,
    leap: LeapSeconds,
    fill: bool,
    placeholder_descriptors: &[Descriptor],
) -> Vec<(EitEvent, Option<Description>)> {
    let ws = u64::from(w.start(leap).0);
    let we = ws + u64::from(WINDOW);
    let mut ev: Vec<&Event> = schedule
        .events
        .iter()
        .filter(|e| u64::from(e.start.0) < we && e.end() > ws)
        .collect();
    let owned;
    if ev.is_empty() && fill {
        owned = placeholder(w, &schedule.name, leap, placeholder_descriptors.to_vec());
        ev.push(&owned);
    }
    ev.into_iter()
        .map(|e| {
            (
                EitEvent {
                    id: e.id,
                    start: e.start,
                    length: e.length,
                    etm: if e.description.is_some() {
                        EtmLocation::Here
                    } else {
                        EtmLocation::None
                    },
                    title: e.title.clone(),
                    descriptors: e.descriptors.clone(),
                },
                e.description.clone(),
            )
        })
        .collect()
}

/// The event ETMs of a window: (ETM id, text).
pub fn etms(
    source: SourceId,
    events: &[(EitEvent, Option<Description>)],
) -> Vec<(EtmId, Description)> {
    events
        .iter()
        .filter_map(|(e, d)| d.as_ref().map(|t| (EtmId::Event(source, e.id), t.clone())))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEAP: LeapSeconds = LeapSeconds(18);

    #[test]
    fn windows_on_utc_boundaries() {
        // 2026-11-26 01:30 UTC.
        let unix = 1_795_656_600i64 + 5400;
        let g = GpsSeconds::from_unix(unix, LEAP).unwrap();
        let w = Window::of(g, LEAP);
        let start_unix = w.start(LEAP).to_unix(LEAP);
        assert_eq!(start_unix % 10_800, 0);
        assert!(start_unix <= unix && unix < start_unix + 10_800);
        assert_eq!(w.eit_pid().get(), 0x1D00 + (w.0 % 128) as u16);
        assert_eq!(w.plus(128).eit_pid(), w.eit_pid());
    }

    fn event(id: u16, start: u32, length: u32) -> Event {
        Event {
            id: EventId::new(id).unwrap(),
            start: GpsSeconds(start),
            length: EventLength::clamped(length),
            title: Title::new("Late show"),
            description: Some(Description::new("Text")),
            descriptors: vec![],
        }
    }

    #[test]
    fn spanning_event_in_both_windows_and_placeholders() {
        let w = Window(100_000);
        let (s, trimmed) = Schedule::new(
            SourceId::new(1).unwrap(),
            "WALL",
            vec![event(7, w.start(LEAP).0 + WINDOW - 600, 1200)],
            LEAP,
        );
        assert_eq!(trimmed, Trimmed::default());
        let a = events_in(&s, w, LEAP, true, &[]);
        let b = events_in(&s, w.plus(1), LEAP, true, &[]);
        assert_eq!(a.len(), 1);
        assert_eq!(b.len(), 1);
        assert_eq!(a[0].0.id, b[0].0.id);
        assert_eq!(etms(s.source(), &a).len(), 1);
        let c = events_in(&s, w.plus(2), LEAP, true, &[]);
        assert_eq!(c[0].0.title, Title::new("WALL"));
        assert_eq!(c[0].0.length.get(), WINDOW);
        assert!(events_in(&s, w.plus(2), LEAP, false, &[]).is_empty());
    }

    /// The flood of the audit: one event a minute for two days, each with the longest title
    /// and description. No window of the schedule has more than [`EVENTS_PER_WINDOW`] events
    /// or [`DESCRIPTION_UNITS_PER_WINDOW`] of text, so the EIT instance and the ETMs of a
    /// window have a size that does not depend on how many events were sent.
    #[test]
    fn a_flood_of_events_is_cut_to_what_a_window_holds() {
        use crate::text::{DESCRIPTION_UNITS, TITLE_UNITS};
        let w0 = Window(100_000);
        let t = w0.start(LEAP).0;
        let flood: Vec<Event> = (0..2 * 24 * 60u32)
            .map(|i| Event {
                id: EventId::wrapping(i),
                start: GpsSeconds(t + i * 60),
                length: EventLength::clamped(60),
                title: Title::new(&"T".repeat(247)),
                description: Some(Description::new(&"D".repeat(4000))),
                descriptors: vec![],
            })
            .collect();
        let n = flood.len();
        let src = SourceId::new(1).unwrap();
        let (s, trimmed) = Schedule::new(src, "WALL", flood, LEAP);
        assert_eq!(s.events().len(), 16 * EVENTS_PER_WINDOW);
        assert_eq!(trimmed.events as usize, n - s.events().len());
        let with_text = DESCRIPTION_UNITS_PER_WINDOW / DESCRIPTION_UNITS;
        assert_eq!(
            trimmed.descriptions as usize,
            16 * (EVENTS_PER_WINDOW - with_text)
        );
        let v = tb_ts::section::Version::new(0);
        let mut most = (0, 0);
        for k in 0..16 {
            let evs = events_in(&s, w0.plus(k), LEAP, false, &[]);
            assert_eq!(evs.len(), EVENTS_PER_WINDOW);
            let etms = etms(src, &evs);
            assert_eq!(etms.len(), with_text);
            let evs: Vec<EitEvent> = evs.into_iter().map(|(e, _)| e).collect();
            let eit: usize = crate::tables::eit(src, v, &evs)
                .unwrap()
                .iter()
                .map(tb_ts::section::Section::len)
                .sum();
            let ett: usize = etms
                .iter()
                .map(|(id, text)| crate::tables::ett(0, v, *id, text).unwrap().len())
                .sum();
            most = (most.0.max(eit), most.1.max(ett));
        }
        // 36 events of 12 + 8 + 96 bytes in two sections of 14; four ETMs of 1,000 bytes of
        // text, 5 + 4 × 3 of structure and 17 of section.
        assert_eq!(
            most,
            (2 * 14 + 36 * (12 + 8 + TITLE_UNITS), 4 * (17 + 17 + 1000))
        );
        // A long event with a description counts in every window it is in.
        let long = |id: u16, start: u32, length: u32| Event {
            description: Some(Description::new(&"D".repeat(1000))),
            ..event(id, start, length)
        };
        let (s, trimmed) = Schedule::new(
            src,
            "WALL",
            vec![
                long(1, t, 2 * WINDOW),
                long(2, t + 2 * WINDOW, 600),
                long(3, t + 2 * WINDOW + 600, 600),
                long(4, t + 2 * WINDOW + 1200, 600),
                long(5, t + 2 * WINDOW + 1800, 600),
                // The fifth description of its window: the event stays, without it.
                long(6, t + 2 * WINDOW + 2400, 600),
                // Window 1 holds only event 1's text, so this spanning event keeps its own.
                long(7, t + 3 * WINDOW - 600, 1200),
            ],
            LEAP,
        );
        assert_eq!((trimmed.events, trimmed.descriptions), (0, 2));
        let kept: Vec<u16> = s
            .events()
            .iter()
            .filter(|e| e.description.is_some())
            .map(|e| e.id.get())
            .collect();
        assert_eq!(kept, [1, 2, 3, 4, 5]);
    }

    /// A schedule holds only what an EIT can list: an event that overlaps an earlier one, or
    /// that has the id of another event of a window it is in, is left out and counted.
    #[test]
    fn a_schedule_takes_only_events_an_eit_can_list() {
        let t = Window(100_000).start(LEAP).0;
        let (s, trimmed) = Schedule::new(
            SourceId::new(1).unwrap(),
            "WALL",
            vec![
                event(3, t + 3600, 600),
                event(1, t, 1800),
                // Starts inside event 1.
                event(2, t + 1799, 600),
                // Starts with event 1 and is shorter.
                event(9, t, 60),
                // The id of event 3, in its window.
                event(3, t + 7200, 600),
                // The id of event 3 again, two windows later: allowed.
                event(3, t + 2 * WINDOW, 600),
                // Twelve days past the 20-bit field: clamped, and it ends where it says.
                event(4, t + 3 * WINDOW, u32::MAX),
            ],
            LEAP,
        );
        assert_eq!(trimmed.events, 3);
        let got: Vec<(u16, u32)> = s
            .events()
            .iter()
            .map(|e| (e.id.get(), e.start.0 - t))
            .collect();
        assert_eq!(got, [(1, 0), (3, 3600), (3, 2 * WINDOW), (4, 3 * WINDOW)]);
        assert_eq!(s.events()[3].length, EventLength::MAX);
        for k in 0..110 {
            let evs = events_in(&s, Window(100_000 + k), LEAP, false, &[]);
            let evs: Vec<EitEvent> = evs.into_iter().map(|(e, _)| e).collect();
            let src = s.source();
            crate::tables::eit(src, tb_ts::section::Version::new(0), &evs).unwrap();
        }
        // An event at the end of GPS time does not wrap.
        let (s, _) = Schedule::new(s.source(), "WALL", vec![event(5, u32::MAX, u32::MAX)], LEAP);
        assert_eq!(s.events()[0].end(), u64::from(u32::MAX) + (1 << 20) - 1);
    }
}
