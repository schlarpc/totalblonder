//! What to request next from one media playlist (RFC 8216bis §6.2.5 for Low-Latency HLS).
//!
//! - **Start.** At the live edge less `PART-HOLD-BACK` (with parts) or `HOLD-BACK` (three
//!   target durations when absent), moved back to a part (or segment) a decoder can start
//!   from: an `INDEPENDENT=YES` part, or a segment boundary.
//! - **Parts.** The next listed part; when the playlist does not list it yet, the
//!   `EXT-X-PRELOAD-HINT` if it is that part, else a blocking playlist reload for it
//!   (`_HLS_msn` / `_HLS_part`, when `CAN-BLOCK-RELOAD=YES`), else a plain reload after half a
//!   part target. When a segment is complete the next one starts at part 0.
//! - **Fallen behind.** A segment whose parts are no longer listed is fetched whole; one no
//!   longer listed at all restarts at the live edge.
//! - **Segments** (no parts): the next segment, or a reload after half a target duration.
//! - **Init.** An `EXT-X-MAP` not yet fetched comes first.
//! - **Scheduled** (a VOD playlist whose segments carry `EXT-X-PROGRAM-DATE-TIME`, as a
//!   generated channel's does): the segment airing now (or the next one to air), then segment
//!   after segment, each fetched at most [`LOOKAHEAD`] before its air time; one already more
//!   than a segment in the past makes the position start again from now. The playlist is read
//!   again every [`VOD_RELOAD`] (it is generated and may change); the position is kept by air
//!   time across reloads. Past the last segment the playlist is read again after
//!   [`VOD_RELOAD`] instead of ending. Needs [`Planner::set_now`].
//!
//! - **Failures.** After a request fails the playlist is read again before anything else.
//!   The same part or segment is tried [`MAX_TRIES`] times, then passed over for the next
//!   segment. An init segment that fails as often, or a playlist that fails
//!   [`MAX_PLAYLIST_TRIES`] times in a row, cannot be passed over: [`Failure::GiveUp`].
//!
//! The caller fetches what [`Planner::next_fetch`] says and reports back with [`Planner::fetched`]
//! (or [`Planner::failed`]); playlists it receives go to [`Planner::playlist`].
//!
//! The caller is a loop, and the planner tells it when the loop may go straight on: only
//! [`Planner::fetched`] and [`Planner::playlist`] make an [`Advanced`], and only when the
//! position or the playlist moved. A caller that rests after every turn without one (and
//! longer after each failure in a row, [`Backoff`]) cannot spin, whatever the origin sends.

use std::time::Duration;

use url::Url;

use crate::playlist::MediaPlaylist;
use crate::units::{ByteSpan, Msn, PositiveSeconds, Seconds};

/// How long before its air time a scheduled segment is fetched.
pub const LOOKAHEAD: f64 = 8.0;

/// How often a scheduled (VOD) playlist is read again.
pub const VOD_RELOAD: f64 = 60.0;

/// How often the same part, segment or init segment is requested before it is given up.
pub const MAX_TRIES: u32 = 3;

/// How many failures of the playlist in a row end the session.
pub const MAX_PLAYLIST_TRIES: u32 = 8;

/// Proof that the planner moved on: a request was answered and the position is past it, or a
/// playlist arrived that lists something the last one did not. Only the planner makes one.
#[derive(Debug)]
pub struct Advanced(());

/// What to do about a failed request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum Failure {
    /// It will be asked for again, after the playlist was read again.
    Retry,
    /// It failed [`MAX_TRIES`] times: the planner goes on with the next segment.
    Skipped,
    /// It failed too often and there is no going on without it.
    GiveUp,
}

/// The rests between failures in a row: [`Backoff::FIRST`], then twice as long each time, up
/// to [`Backoff::MAX`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Backoff {
    failures: u32,
}

impl Backoff {
    /// The rest after the first failure.
    pub const FIRST: Duration = Duration::from_millis(250);

    /// The longest rest.
    pub const MAX: Duration = Duration::from_secs(8);

    /// Another failure: how long to rest before the next request.
    pub fn rest(&mut self) -> Duration {
        let rest = Self::FIRST
            .saturating_mul(1u32.checked_shl(self.failures).unwrap_or(u32::MAX))
            .min(Self::MAX);
        self.failures = self.failures.saturating_add(1);
        rest
    }

    /// Something worked: the next failure is a first one again.
    pub fn reset(&mut self) {
        self.failures = 0;
    }
}

/// What a failure count is of.
#[derive(Debug, Clone, PartialEq)]
enum Item {
    Map(Url),
    Media(Msn, Option<usize>),
}

/// A request to make.
#[derive(Debug, Clone, PartialEq)]
pub enum Fetch {
    /// Nothing to do yet (a scheduled segment not yet due to be fetched).
    Wait(Duration),
    /// The playlist, after `wait`. `url` carries the blocking-reload query when the server can
    /// hold the request.
    Playlist {
        /// What to request.
        url: Url,
        /// How long to wait first.
        wait: Duration,
    },
    /// An init segment.
    Map(Url),
    /// Media: a part, a hinted part or a whole segment.
    Media(Media),
    /// The playlist has ended and everything in it was fetched.
    Ended,
}

/// A media request.
#[derive(Debug, Clone, PartialEq)]
pub struct Media {
    /// The resource.
    pub url: Url,
    /// The bytes of it; all of it when `None`.
    pub range: Option<ByteSpan>,
    /// Its segment.
    pub msn: Msn,
    /// Its part within the segment; `None` for a whole segment.
    pub part: Option<usize>,
    /// A whole segment fetched after some of its parts were: samples already delivered come
    /// again and must be skipped.
    pub overlaps: bool,
}

/// Where the next request is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Position {
    msn: Msn,
    /// The next part of `msn` (0 at a segment start).
    part: usize,
}

/// The planner of one media playlist.
#[derive(Debug, Clone)]
pub struct Planner {
    url: Url,
    pl: Option<MediaPlaylist>,
    at: Option<Position>,
    map_have: Option<Url>,
    /// The resource of the last byte range fetched and the byte after it, where a range
    /// without an offset continues (RFC 8216bis §4.4.4.2: only when it follows a range of
    /// the same resource, so one resource is all there is to remember).
    range_end: Option<(Url, u64)>,
    /// The last request was a reload that came back without what it waited for.
    stalled: bool,
    /// A request failed: the playlist is read again before anything else is asked for.
    reload_first: bool,
    /// The part, segment or init segment that last failed, and how often in a row.
    item_fails: Option<(Item, u32)>,
    /// Failures of the playlist in a row.
    playlist_fails: u32,
    /// The wall clock, seconds since the Unix epoch (scheduled playlists).
    now: Option<f64>,
    /// When the playlist was last read.
    loaded_at: Option<f64>,
}

/// The index of the item (a part or a segment; `durations` oldest first) to start from so
/// that at least `hold` of media lies between it and the live edge: the newest item when
/// that one alone is enough, the oldest when all of them together are not. `None` only when
/// there are no items; an index it gives is always one of theirs.
fn back_from_edge(
    durations: impl DoubleEndedIterator<Item = Seconds> + ExactSizeIterator,
    hold: PositiveSeconds,
) -> Option<usize> {
    let mut acc = 0.0;
    let mut first = None;
    for (k, d) in durations.enumerate().rev() {
        first = Some(k);
        acc += d.get();
        if acc >= hold.get() {
            break;
        }
    }
    first
}

fn with_query(url: &Url, msn: Msn, part: Option<usize>) -> Url {
    let mut u = url.clone();
    {
        let mut q = u.query_pairs_mut();
        q.append_pair("_HLS_msn", &msn.to_string());
        if let Some(p) = part {
            q.append_pair("_HLS_part", &p.to_string());
        }
    }
    u
}

impl Planner {
    /// A planner for the media playlist at `url`.
    pub fn new(url: Url) -> Self {
        Planner {
            url,
            pl: None,
            at: None,
            map_have: None,
            range_end: None,
            stalled: false,
            reload_first: false,
            item_fails: None,
            playlist_fails: 0,
            now: None,
            loaded_at: None,
        }
    }

    /// The wall clock, seconds since the Unix epoch; scheduled playlists need it before each
    /// [`Planner::next_fetch`].
    pub fn set_now(&mut self, t: f64) {
        self.now = Some(t);
    }

    /// Whether the playlist is scheduled: VOD with wall-clock times.
    pub fn scheduled(&self) -> bool {
        self.pl.as_ref().is_some_and(|p| p.ended && p.dated()) && self.now.is_some()
    }

    /// A new copy of the playlist arrived. [`Advanced`] when it is the first, or when it
    /// lists a segment or a part the last one did not, or has ended.
    pub fn playlist(&mut self, pl: MediaPlaylist) -> Option<Advanced> {
        let edge =
            |p: &MediaPlaylist| (p.media_sequence, p.next_msn(), p.open_parts.len(), p.ended);
        let moved = self.pl.as_ref().map(edge) != Some(edge(&pl));
        // Scheduled: keep the position by air time (a regenerated playlist may number its
        // segments differently).
        let air = self.at.and_then(|a| self.pl.as_ref()?.segment(a.msn)?.pdt);
        if let (Some(t), true) = (air, pl.ended && pl.dated()) {
            self.at = pl
                .segments
                .iter()
                .find(|s| s.pdt.is_some_and(|p| (p - t).abs() < 0.05))
                .map(|s| Position {
                    msn: s.msn,
                    part: 0,
                });
        }
        self.pl = Some(pl);
        // a held request that came back with nothing new is not repeated at once
        self.stalled = !moved;
        self.reload_first = false;
        self.playlist_fails = 0;
        self.loaded_at = self.now;
        moved.then_some(Advanced(()))
    }

    /// The next step of a scheduled playlist.
    fn next_scheduled(&mut self, now: f64) -> Fetch {
        let reload = |wait: f64| Fetch::Playlist {
            url: self.url.clone(),
            wait: Seconds::clamped(wait).to_duration(),
        };
        if self.reload_first || self.loaded_at.is_none_or(|t| now - t >= VOD_RELOAD) {
            return reload(0.0);
        }
        let Some(pl) = self.pl.as_ref() else {
            return reload(0.0);
        };
        // Behind by more than the segment, or no position: from what airs now.
        let stale = self.at.is_some_and(|a| {
            pl.segment(a.msn)
                .and_then(|s| Some(s.pdt? + s.duration.get()))
                .is_some_and(|end| end < now - 1.0)
        });
        if self.at.is_none() || stale {
            self.at = pl
                .segment_at(now)
                .or_else(|| pl.segments.iter().find(|s| s.pdt.is_some_and(|p| p > now)))
                .map(|s| Position {
                    msn: s.msn,
                    part: 0,
                });
        }
        let Some(at) = self.at else {
            // everything has aired: the generator may add more
            return reload(VOD_RELOAD);
        };
        let Some(s) = pl.segment(at.msn) else {
            return reload(VOD_RELOAD);
        };
        if let Some(m) = &s.map
            && self.map_have.as_ref() != Some(m)
        {
            return Fetch::Map(m.clone());
        }
        let early = s.pdt.map_or(0.0, |p| p - now - LOOKAHEAD);
        if early > 0.0 {
            return Fetch::Wait(Seconds::clamped(early.min(1.0)).to_duration());
        }
        Fetch::Media(Media {
            url: s.uri.clone(),
            range: s
                .range
                .map(|r| ByteSpan::new(r.offset.unwrap_or(0), Some(r.len))),
            msn: at.msn,
            part: None,
            overlaps: false,
        })
    }

    /// The last playlist.
    pub fn current(&self) -> Option<&MediaPlaylist> {
        self.pl.as_ref()
    }

    /// Start over at the live edge (after an error, or a discontinuity the caller handled).
    pub fn restart(&mut self) {
        self.at = None;
    }

    /// The start position at the live edge.
    fn start(pl: &MediaPlaylist) -> Option<Position> {
        if let Some(part_target) = pl.part_target
            && pl.low_latency()
        {
            let hold = pl.part_hold_back.unwrap_or(part_target.times(3.0));
            // Every part, oldest first, with its segment and index.
            let mut all: Vec<(Msn, usize, Seconds, bool)> = Vec::new();
            for s in &pl.segments {
                for (i, p) in s.parts.iter().enumerate() {
                    all.push((s.msn, i, p.duration, p.independent || i == 0));
                }
            }
            for (i, p) in pl.open_parts.iter().enumerate() {
                all.push((pl.next_msn(), i, p.duration, p.independent || i == 0));
            }
            if let Some(mut k) = back_from_edge(all.iter().map(|p| p.2), hold) {
                while k > 0 && !all.get(k).is_some_and(|p| p.3) {
                    k -= 1;
                }
                return all.get(k).map(|p| Position {
                    msn: p.0,
                    part: p.1,
                });
            }
        }
        let hold = pl.hold_back.unwrap_or(pl.target_duration.times(3.0));
        let k = back_from_edge(pl.segments.iter().map(|s| s.duration), hold)?;
        pl.segments.get(k).map(|s| Position {
            msn: s.msn,
            part: 0,
        })
    }

    fn reload(&self, at: Option<Position>, pl: &MediaPlaylist) -> Fetch {
        let half = |s: PositiveSeconds| Seconds::clamped((s.get() / 2.0).clamp(0.05, 5.0));
        let half = half(pl.part_target.unwrap_or(pl.target_duration)).to_duration();
        match at {
            Some(p) if pl.can_block_reload => Fetch::Playlist {
                url: with_query(&self.url, p.msn, pl.low_latency().then_some(p.part)),
                // a held request that came back early is not repeated at once
                wait: if self.stalled { half } else { Duration::ZERO },
            },
            _ => Fetch::Playlist {
                url: self.url.clone(),
                wait: half,
            },
        }
    }

    /// What to request now.
    pub fn next_fetch(&mut self) -> Fetch {
        if self.scheduled()
            && let Some(now) = self.now
        {
            return self.next_scheduled(now);
        }
        let Some(pl) = self.pl.as_ref() else {
            return Fetch::Playlist {
                url: self.url.clone(),
                wait: Duration::ZERO,
            };
        };
        if self.reload_first {
            return self.reload(None, pl);
        }
        if self.at.is_none() {
            self.at = Self::start(pl);
        }
        let Some(mut at) = self.at else {
            return self.reload(None, pl);
        };
        // A segment no longer listed: start again at the live edge.
        if at.msn < pl.media_sequence {
            self.at = Self::start(pl);
            match self.at {
                Some(p) => at = p,
                None => return self.reload(None, pl),
            }
        }
        // Its init segment first.
        let map = pl
            .segment(at.msn)
            .map_or(pl.map.as_ref(), |s| s.map.as_ref());
        if let Some(m) = map
            && self.map_have.as_ref() != Some(m)
        {
            return Fetch::Map(m.clone());
        }
        if pl.low_latency() {
            loop {
                match pl.parts_of(at.msn) {
                    Some((parts, complete)) => {
                        if let Some(p) = parts.get(at.part) {
                            let range = p.range.map(|r| {
                                let start = r.offset.unwrap_or_else(|| match &self.range_end {
                                    Some((u, end)) if *u == p.uri => *end,
                                    _ => 0,
                                });
                                ByteSpan::new(start, Some(r.len))
                            });
                            self.at = Some(at);
                            return Fetch::Media(Media {
                                url: p.uri.clone(),
                                range,
                                msn: at.msn,
                                part: Some(at.part),
                                overlaps: false,
                            });
                        }
                        if complete
                            && parts.is_empty()
                            && let Some(s) = pl.segment(at.msn)
                        {
                            // the parts are gone: the whole segment
                            self.at = Some(at);
                            return Fetch::Media(Media {
                                url: s.uri.clone(),
                                range: s
                                    .range
                                    .map(|r| ByteSpan::new(r.offset.unwrap_or(0), Some(r.len))),
                                msn: at.msn,
                                part: None,
                                overlaps: at.part > 0,
                            });
                        }
                        if complete {
                            at = Position {
                                msn: at.msn.next(),
                                part: 0,
                            };
                            continue;
                        }
                        // The part is not listed yet: the hint, if it is this part.
                        self.at = Some(at);
                        if at.part == parts.len()
                            && let Some(h) = &pl.preload_hint
                        {
                            return Fetch::Media(Media {
                                url: h.uri.clone(),
                                range: h.start.map(|s| ByteSpan::new(s, h.len)),
                                msn: at.msn,
                                part: Some(at.part),
                                overlaps: false,
                            });
                        }
                        return self.reload(Some(at), pl);
                    }
                    None => {
                        self.at = Some(at);
                        if pl.ended {
                            return Fetch::Ended;
                        }
                        return self.reload(Some(at), pl);
                    }
                }
            }
        }
        self.at = Some(at);
        match pl.segment(at.msn) {
            Some(s) => Fetch::Media(Media {
                url: s.uri.clone(),
                range: s
                    .range
                    .map(|r| ByteSpan::new(r.offset.unwrap_or(0), Some(r.len))),
                msn: at.msn,
                part: None,
                overlaps: false,
            }),
            None if pl.ended => Fetch::Ended,
            None => self.reload(Some(at), pl),
        }
    }

    /// `f` (from [`Planner::next_fetch`]) arrived: `len` bytes. [`Advanced`] for an init
    /// segment or media: the position is past it.
    pub fn fetched(&mut self, f: &Fetch, len: u64) -> Option<Advanced> {
        match f {
            Fetch::Map(u) => self.map_have = Some(u.clone()),
            Fetch::Media(m) => {
                if let Some(span) = m.range {
                    self.range_end = Some((m.url.clone(), span.end_after(len)));
                }
                self.at = Some(match m.part {
                    Some(p) => Position {
                        msn: m.msn,
                        part: p.saturating_add(1),
                    },
                    None => Position {
                        msn: m.msn.next(),
                        part: 0,
                    },
                });
            }
            Fetch::Playlist { .. } | Fetch::Ended | Fetch::Wait(_) => return None,
        }
        self.item_fails = None;
        Some(Advanced(()))
    }

    /// `f` failed (an HTTP error, a hinted part that never came, a playlist that does not
    /// parse). The playlist is read again before anything else is asked for; the caller
    /// rests first ([`Backoff`]). What becomes of `f` is the [`Failure`].
    pub fn failed(&mut self, f: &Fetch) -> Failure {
        self.stalled = true;
        self.reload_first = true;
        if let Some(pl) = self.pl.as_mut() {
            // forget the hint: it is what failed, or it is stale
            pl.preload_hint = None;
        }
        let item = match f {
            Fetch::Playlist { .. } => {
                self.playlist_fails = self.playlist_fails.saturating_add(1);
                return if self.playlist_fails >= MAX_PLAYLIST_TRIES {
                    Failure::GiveUp
                } else {
                    Failure::Retry
                };
            }
            Fetch::Map(u) => Item::Map(u.clone()),
            Fetch::Media(m) => Item::Media(m.msn, m.part),
            Fetch::Wait(_) | Fetch::Ended => return Failure::Retry,
        };
        let tries = match &self.item_fails {
            Some((last, n)) if *last == item => n.saturating_add(1),
            _ => 1,
        };
        if tries < MAX_TRIES {
            if let Item::Map(_) = item {
                self.map_have = None;
            }
            self.item_fails = Some((item, tries));
            return Failure::Retry;
        }
        self.item_fails = None;
        match item {
            Item::Map(_) => Failure::GiveUp,
            Item::Media(msn, _) => {
                // on with the next segment: the rest of this one's parts may depend on
                // the part that is missing
                self.at = Some(Position {
                    msn: msn.next(),
                    part: 0,
                });
                self.range_end = None;
                Failure::Skipped
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playlist::{Playlist, parse};

    fn base() -> Url {
        Url::parse("https://h/live/a.m3u8").unwrap()
    }

    fn msn(n: u64) -> Msn {
        Msn::new(n).unwrap()
    }

    fn media(text: &str) -> MediaPlaylist {
        match parse(text, &base()).unwrap() {
            Playlist::Media(m) => m,
            Playlist::Multivariant(_) => panic!(),
        }
    }

    /// Parts of 0.5 s, four to a segment; segments 10 and 11 complete, 12 open with two parts.
    fn ll(seq: u64, open: usize, hint: bool) -> String {
        let mut s = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.5\n#EXT-X-PART-INF:PART-TARGET=0.5\n#EXT-X-MEDIA-SEQUENCE:{seq}\n#EXT-X-MAP:URI=\"init.mp4\"\n"
        );
        for m in seq..seq + 2 {
            for p in 0..4 {
                let ind = if p == 0 { ",INDEPENDENT=YES" } else { "" };
                s += &format!("#EXT-X-PART:DURATION=0.5,URI=\"p{m}.{p}.mp4\"{ind}\n");
            }
            s += &format!("#EXTINF:2.0,\ns{m}.mp4\n");
        }
        for p in 0..open {
            let ind = if p == 0 { ",INDEPENDENT=YES" } else { "" };
            s += &format!(
                "#EXT-X-PART:DURATION=0.5,URI=\"p{}.{p}.mp4\"{ind}\n",
                seq + 2
            );
        }
        if hint {
            s += &format!(
                "#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"p{}.{open}.mp4\"\n",
                seq + 2
            );
        }
        s
    }

    fn uri(f: &Fetch) -> String {
        match f {
            Fetch::Media(m) => m.url.path().rsplit('/').next().unwrap().to_owned(),
            Fetch::Map(u) => format!("map:{}", u.path().rsplit('/').next().unwrap()),
            Fetch::Playlist { url, .. } => format!("playlist?{}", url.query().unwrap_or("")),
            Fetch::Ended => "ended".into(),
            Fetch::Wait(d) => format!("wait {d:?}"),
        }
    }

    /// Start 1.5 s (PART-HOLD-BACK) before the edge, moved back to an independent part; then
    /// part after part, the hint, a blocking reload; a new playlist goes on.
    #[test]
    fn low_latency_walk() {
        let mut p = Planner::new(base());
        assert_eq!(uri(&p.next_fetch()), "playlist?");
        let _ = p.playlist(media(&ll(10, 2, true)));
        let f = p.next_fetch();
        assert_eq!(uri(&f), "map:init.mp4");
        let _ = p.fetched(&f, 100);
        // Edge after p12.1; 1.5 s back is p11.3, back to independent p11.0.
        let mut got = Vec::new();
        for _ in 0..7 {
            let f = p.next_fetch();
            got.push(uri(&f));
            if matches!(f, Fetch::Media(_)) {
                let _ = p.fetched(&f, 10);
            } else {
                break;
            }
        }
        assert_eq!(
            got,
            [
                "p11.0.mp4",
                "p11.1.mp4",
                "p11.2.mp4",
                "p11.3.mp4",
                "p12.0.mp4",
                "p12.1.mp4",
                "p12.2.mp4"
            ],
            "the hint is the part after the last listed"
        );
        // Nothing more listed and no hint for p12.3: a blocking reload for it.
        assert_eq!(uri(&p.next_fetch()), "playlist?_HLS_msn=12&_HLS_part=3");
        let _ = p.playlist(media(&ll(10, 4, false)));
        assert_eq!(uri(&p.next_fetch()), "p12.3.mp4");
    }

    /// Fallen behind: the playlist has moved on; the position restarts at the live edge.
    #[test]
    fn fallen_behind_restarts_at_the_edge() {
        let mut p = Planner::new(base());
        let _ = p.playlist(media(&ll(10, 2, false)));
        let f = p.next_fetch();
        let _ = p.fetched(&f, 1);
        let f = p.next_fetch();
        assert_eq!(uri(&f), "p11.0.mp4");
        let _ = p.playlist(media(&ll(20, 1, false)));
        let f = p.next_fetch();
        assert_eq!(uri(&f), "p21.0.mp4", "{f:?}");
    }

    /// A complete segment whose parts are no longer listed is fetched whole.
    #[test]
    fn whole_segment_when_parts_are_gone() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-PART-INF:PART-TARGET=0.5\n#EXT-X-SERVER-CONTROL:PART-HOLD-BACK=10\n#EXT-X-MEDIA-SEQUENCE:5\n#EXTINF:2,\ns5.ts\n#EXTINF:2,\ns6.ts\n#EXT-X-PART:DURATION=0.5,URI=\"p7.0.ts\",INDEPENDENT=YES\n";
        let mut p = Planner::new(base());
        let _ = p.playlist(media(text));
        // Hold-back 10 s reaches back past everything: the first part listed is p7.0, the
        // only one; segments 5 and 6 have no parts listed and come whole once reached.
        let f = p.next_fetch();
        assert_eq!(uri(&f), "p7.0.mp4".replace("mp4", "ts"));
        let mut q = Planner::new(base());
        let _ = q.playlist(media(text));
        q.at = Some(Position {
            msn: msn(5),
            part: 0,
        });
        let f = q.next_fetch();
        assert_eq!(uri(&f), "s5.ts");
        assert!(matches!(
            f,
            Fetch::Media(Media {
                part: None,
                overlaps: false,
                ..
            })
        ));
        let _ = q.fetched(&f, 1);
        assert_eq!(uri(&q.next_fetch()), "s6.ts");
    }

    /// Plain HLS: three target durations back, segment after segment, then a plain reload.
    #[test]
    fn segments_without_parts() {
        let mut s = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:100\n".to_owned();
        for m in 100..106 {
            s += &format!("#EXTINF:6,\n{m}.ts\n");
        }
        let mut p = Planner::new(base());
        let _ = p.playlist(media(&s));
        let mut got = Vec::new();
        loop {
            let f = p.next_fetch();
            got.push(uri(&f));
            match f {
                Fetch::Media(_) => {
                    let _ = p.fetched(&f, 1);
                }
                _ => break,
            }
        }
        assert_eq!(got, ["103.ts", "104.ts", "105.ts", "playlist?"]);
        let Fetch::Playlist { wait, .. } = p.next_fetch() else {
            panic!()
        };
        assert_eq!(wait, Duration::from_secs(3));
        let _ = p.playlist(media(&(s + "#EXT-X-ENDLIST\n")));
        assert_eq!(uri(&p.next_fetch()), "ended");
    }

    /// A generated VOD channel: segments at 03:00:00, :06 and :12.5 (a gap before it).
    fn vod(seq: u64) -> MediaPlaylist {
        media(&format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:{seq}\n#EXT-X-PROGRAM-DATE-TIME:2026-11-28T03:00:00Z\n#EXTINF:6,\na0.ts\n#EXTINF:6,\na1.ts\n#EXT-X-DISCONTINUITY\n#EXT-X-PROGRAM-DATE-TIME:2026-11-28T03:00:12.5Z\n#EXTINF:6,\nb0.ts\n#EXT-X-ENDLIST\n"
        ))
    }

    /// Scheduled: what airs now, the next within the lookahead, a wait before one too far
    /// ahead, a reload past the end and every VOD_RELOAD, the position kept by air time.
    #[test]
    fn scheduled_vod() {
        let t0 = crate::playlist::parse_date("2026-11-28T03:00:00Z").unwrap();
        let mut p = Planner::new(base());
        p.set_now(t0 + 7.0);
        let _ = p.playlist(vod(0));
        assert!(p.scheduled());
        let f = p.next_fetch();
        assert_eq!(uri(&f), "a1.ts", "airing now");
        let _ = p.fetched(&f, 1);
        let f = p.next_fetch();
        assert_eq!(uri(&f), "b0.ts", "within the lookahead");
        let _ = p.fetched(&f, 1);
        let Fetch::Playlist { wait, .. } = p.next_fetch() else {
            panic!("past the end: read again later")
        };
        assert_eq!(wait, Duration::from_secs_f64(VOD_RELOAD));
        // Before the first segment airs: wait until it is within the lookahead.
        let mut q = Planner::new(base());
        q.set_now(t0 - 20.0);
        let _ = q.playlist(vod(0));
        assert_eq!(q.next_fetch(), Fetch::Wait(Duration::from_secs(1)));
        q.set_now(t0 - 7.0);
        assert_eq!(uri(&q.next_fetch()), "a0.ts");
        // A minute later the playlist is read again; regenerated with other numbers, the
        // position follows the air time.
        let mut r = Planner::new(base());
        r.set_now(t0 + 1.0);
        let _ = r.playlist(vod(0));
        let f = r.next_fetch();
        assert_eq!(uri(&f), "a0.ts");
        let _ = r.fetched(&f, 1);
        r.set_now(t0 + 1.0 + VOD_RELOAD);
        assert!(matches!(r.next_fetch(), Fetch::Playlist { .. }));
        let _ = r.playlist(vod(500));
        r.set_now(t0 + 3.0);
        let Fetch::Media(m) = r.next_fetch() else {
            panic!()
        };
        assert_eq!((m.msn, m.url.path()), (msn(501), "/live/a1.ts"));
        // Far behind (the box was off): from what airs now.
        r.set_now(t0 + 14.0);
        assert_eq!(uri(&r.next_fetch()), "b0.ts");
    }

    /// The hostile values of the audit: none of them panics, indexes past the parts or
    /// makes a wait that is not a time.
    #[test]
    fn hostile_hold_backs_and_targets() {
        let walk = |text: &str| {
            let mut p = Planner::new(base());
            let _ = p.playlist(media(text));
            let mut out = Vec::new();
            for _ in 0..4 {
                let f = p.next_fetch();
                let _ = p.fetched(&f, 100);
                out.push(f);
            }
            out
        };
        // PART-HOLD-BACK=0 indexed one past the last part
        for bad in ["0", "-1", "NaN", "1e-300", "1e300", "inf"] {
            let got = walk(&format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PART-INF:PART-TARGET=1\n#EXT-X-SERVER-CONTROL:PART-HOLD-BACK={bad}\n#EXT-X-PART:DURATION=1,URI=\"p0.ts\"\n"
            ));
            assert_eq!(uri(&got[0]), "p0.ts", "PART-HOLD-BACK={bad}");
        }
        // PART-TARGET=NaN went through `clamp` into `Duration::from_secs_f64`
        for bad in ["NaN", "0", "-1", "1e300", "inf"] {
            let got = walk(&format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PART-INF:PART-TARGET={bad}\n#EXTINF:4,\ns0.ts\n"
            ));
            assert_eq!(uri(&got[0]), "s0.ts", "PART-TARGET={bad}");
            for f in &got[1..] {
                let Fetch::Playlist { wait, .. } = f else {
                    panic!("{f:?}")
                };
                assert!(
                    (Duration::from_millis(50)..=Duration::from_secs(5)).contains(wait),
                    "PART-TARGET={bad}: {wait:?}"
                );
            }
        }
        // HOLD-BACK beyond everything listed starts at the oldest segment, not past it
        for bad in ["1e12", "1e300"] {
            let got = walk(&format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-SERVER-CONTROL:HOLD-BACK={bad}\n#EXTINF:4,\ns0.ts\n#EXTINF:4,\ns1.ts\n"
            ));
            assert_eq!(uri(&got[0]), "s0.ts", "HOLD-BACK={bad}");
        }
        // zero-length items never reach the hold-back: the oldest, not an index before it
        let got = walk("#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:0,\ns0.ts\n#EXTINF:0,\ns1.ts\n");
        assert_eq!(uri(&got[0]), "s0.ts");
    }

    /// The start index is always one of the items.
    #[test]
    fn back_from_edge_stays_inside() {
        let from = |v: &[f64], hold: f64| {
            let d: Vec<Seconds> = v.iter().map(|x| Seconds::clamped(*x)).collect();
            back_from_edge(d.into_iter(), PositiveSeconds::new(hold).unwrap())
        };
        assert_eq!(from(&[], 1.0), None);
        assert_eq!(from(&[2.0, 2.0, 2.0], 0.001), Some(2));
        assert_eq!(from(&[2.0, 2.0, 2.0], 2.0), Some(2));
        assert_eq!(from(&[2.0, 2.0, 2.0], 2.5), Some(1));
        assert_eq!(from(&[2.0, 2.0, 2.0], 3600.0), Some(0));
        assert_eq!(from(&[0.0, 0.0], 1.0), Some(0));
    }

    /// Byte ranges without an offset continue after the previous range of the resource.
    #[test]
    fn byte_ranges_continue() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-PART-INF:PART-TARGET=1\n#EXT-X-SERVER-CONTROL:PART-HOLD-BACK=3\n#EXT-X-MEDIA-SEQUENCE:1\n#EXT-X-PART:DURATION=1,URI=\"s1.mp4\",BYTERANGE=\"100@0\",INDEPENDENT=YES\n#EXT-X-PART:DURATION=1,URI=\"s1.mp4\",BYTERANGE=\"50\"\n#EXTINF:2,\ns1.mp4\n#EXT-X-PART:DURATION=1,URI=\"s2.mp4\",BYTERANGE=\"70@0\",INDEPENDENT=YES\n";
        let mut p = Planner::new(base());
        let _ = p.playlist(media(text));
        let f = p.next_fetch();
        let Fetch::Media(m) = &f else { panic!() };
        assert_eq!(m.range, Some(ByteSpan::new(0, Some(100))));
        let _ = p.fetched(&f, 100);
        let Fetch::Media(m) = p.next_fetch() else {
            panic!()
        };
        assert_eq!(m.range, Some(ByteSpan::new(100, Some(50))));
    }

    /// The audit's loop: a media request that fails was asked for again at once, forever.
    /// Now the playlist is read first, the request is made three times, and then the
    /// planner is past it.
    #[test]
    fn a_failing_request_is_retried_a_few_times_then_passed_over() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-SERVER-CONTROL:HOLD-BACK=100\n#EXTINF:4,\ns0.ts\n#EXTINF:4,\ns1.ts\n";
        let mut p = Planner::new(base());
        assert!(p.playlist(media(text)).is_some());
        let first = p.next_fetch();
        assert_eq!(uri(&first), "s0.ts");
        let mut asked = 1;
        let mut verdicts = Vec::new();
        for _ in 0..1000 {
            verdicts.push(p.failed(&first));
            // nothing but the playlist until it has been read again
            for _ in 0..3 {
                let f = p.next_fetch();
                let Fetch::Playlist { url, wait } = &f else {
                    panic!("{f:?}")
                };
                assert_eq!(url.query(), None);
                assert!(*wait >= Duration::from_millis(50));
            }
            assert!(p.playlist(media(text)).is_none(), "nothing new in it");
            let f = p.next_fetch();
            if f != first {
                assert_eq!(uri(&f), "s1.ts");
                break;
            }
            asked += 1;
        }
        assert_eq!(asked, MAX_TRIES);
        assert_eq!(verdicts, [Failure::Retry, Failure::Retry, Failure::Skipped]);
        // a success between failures starts the count again
        let mut p = Planner::new(base());
        let _ = p.playlist(media(text));
        let s0 = p.next_fetch();
        assert_eq!(p.failed(&s0), Failure::Retry);
        assert_eq!(p.failed(&s0), Failure::Retry);
        let _ = p.playlist(media(text));
        assert!(p.fetched(&s0, 1).is_some());
        let s1 = p.next_fetch();
        assert_eq!(uri(&s1), "s1.ts");
        assert_eq!(p.failed(&s1), Failure::Retry);
        assert_eq!(p.failed(&s1), Failure::Retry);
        assert_eq!(p.failed(&s1), Failure::Skipped);
    }

    /// A part that fails: the playlist first, and after three tries the next segment.
    #[test]
    fn a_failing_part_is_passed_over_with_its_segment() {
        let mut p = Planner::new(base());
        let _ = p.playlist(media(&ll(10, 2, true)));
        let f = p.next_fetch();
        let _ = p.fetched(&f, 100);
        let part = p.next_fetch();
        assert_eq!(uri(&part), "p11.0.mp4");
        assert_eq!(p.failed(&part), Failure::Retry);
        assert_eq!(
            uri(&p.next_fetch()),
            "playlist?",
            "a plain reload, not a held one"
        );
        let _ = p.playlist(media(&ll(10, 2, true)));
        assert_eq!(p.next_fetch(), part);
        assert_eq!(p.failed(&part), Failure::Retry);
        assert_eq!(p.failed(&part), Failure::Skipped);
        let _ = p.playlist(media(&ll(10, 2, true)));
        assert_eq!(uri(&p.next_fetch()), "p12.0.mp4");
    }

    /// A playlist or an init segment that keeps failing cannot be passed over.
    #[test]
    fn a_failing_playlist_or_init_gives_up() {
        let mut p = Planner::new(base());
        let reload = p.next_fetch();
        assert!(matches!(reload, Fetch::Playlist { .. }));
        for _ in 1..MAX_PLAYLIST_TRIES {
            assert_eq!(p.failed(&reload), Failure::Retry);
            assert_eq!(p.next_fetch(), reload);
        }
        assert_eq!(p.failed(&reload), Failure::GiveUp);
        // one that arrives starts the count again
        let _ = p.playlist(media(&ll(10, 2, true)));
        assert_eq!(p.failed(&reload), Failure::Retry);
        let _ = p.playlist(media(&ll(10, 2, true)));
        let map = p.next_fetch();
        assert_eq!(uri(&map), "map:init.mp4");
        assert_eq!(p.failed(&map), Failure::Retry);
        assert_eq!(uri(&p.next_fetch()), "playlist?");
        let _ = p.playlist(media(&ll(10, 2, true)));
        assert_eq!(p.next_fetch(), map);
        assert_eq!(p.failed(&map), Failure::Retry);
        assert_eq!(p.failed(&map), Failure::GiveUp);
        // scheduled: the playlist is read again first there too
        let t0 = crate::playlist::parse_date("2026-11-28T03:00:00Z").unwrap();
        let mut q = Planner::new(base());
        q.set_now(t0 + 1.0);
        let _ = q.playlist(vod(0));
        let f = q.next_fetch();
        assert_eq!(uri(&f), "a0.ts");
        assert_eq!(q.failed(&f), Failure::Retry);
        assert!(matches!(q.next_fetch(), Fetch::Playlist { .. }));
        let _ = q.playlist(vod(0));
        assert_eq!(q.next_fetch(), f);
        assert_eq!(q.failed(&f), Failure::Retry);
        assert_eq!(q.failed(&f), Failure::Skipped);
        let _ = q.playlist(vod(0));
        assert_eq!(uri(&q.next_fetch()), "a1.ts");
    }

    /// Only a playlist that lists something new is an advance.
    #[test]
    fn an_unchanged_playlist_is_no_advance() {
        let mut p = Planner::new(base());
        assert!(p.playlist(media(&ll(10, 2, true))).is_some(), "the first");
        assert!(p.playlist(media(&ll(10, 2, true))).is_none());
        assert!(
            p.playlist(media(&ll(10, 2, false))).is_none(),
            "only the hint differs"
        );
        assert!(
            p.playlist(media(&ll(10, 3, false))).is_some(),
            "a part more"
        );
        assert!(
            p.playlist(media(&ll(11, 0, false))).is_some(),
            "a segment more"
        );
        assert!(p.playlist(media(&ll(11, 0, false))).is_none());
        let ended = ll(11, 0, false) + "#EXT-X-ENDLIST\n";
        assert!(p.playlist(media(&ended)).is_some());
        assert!(p.playlist(media(&ended)).is_none());
        assert!(p.fetched(&Fetch::Ended, 0).is_none());
        assert!(p.fetched(&Fetch::Wait(Duration::ZERO), 0).is_none());
    }

    #[test]
    fn backoff_doubles_up_to_its_limit() {
        let mut b = Backoff::default();
        let ms: Vec<u128> = (0..8).map(|_| b.rest().as_millis()).collect();
        assert_eq!(ms, [250, 500, 1000, 2000, 4000, 8000, 8000, 8000]);
        for _ in 0..100 {
            assert_eq!(
                b.rest(),
                Backoff::MAX,
                "no overflow however long it goes on"
            );
        }
        b.reset();
        assert_eq!(b.rest(), Backoff::FIRST);
    }

    /// The planner remembers the end of one byte range, not of every resource it ever
    /// fetched a range of (a map that gained an entry per URL and was never pruned).
    #[test]
    fn one_range_end_is_remembered() {
        let mut p = Planner::new(base());
        for k in 0..1000u64 {
            let text = format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-PART-INF:PART-TARGET=1\n#EXT-X-SERVER-CONTROL:PART-HOLD-BACK=1\n#EXT-X-MEDIA-SEQUENCE:{k}\n#EXT-X-PART:DURATION=1,URI=\"r{k}.mp4\",BYTERANGE=\"10@0\",INDEPENDENT=YES\n#EXT-X-PART:DURATION=1,URI=\"r{k}.mp4\",BYTERANGE=\"5\"\n"
            );
            let _ = p.playlist(media(&text));
            p.restart();
            let f = p.next_fetch();
            let _ = p.fetched(&f, 10);
            let f = p.next_fetch();
            let Fetch::Media(m) = &f else { panic!("{f:?}") };
            assert_eq!(m.range, Some(ByteSpan::new(10, Some(5))), "after part 0");
            let _ = p.fetched(&f, 5);
            assert_eq!(
                p.range_end.as_ref().map(|(u, e)| (u.path().to_owned(), *e)),
                Some((format!("/live/r{k}.mp4"), 15))
            );
        }
    }
}
