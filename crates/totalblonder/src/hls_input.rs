//! An HLS / Low-Latency HLS pull input (SPEC §9.2): the HTTP side of `tb-hls`.
//!
//! The playlist URL may be a multivariant playlist: the variant with the highest `BANDWIDTH`
//! (within `max_bandwidth`, when given) is taken, with every audio rendition of its `AUDIO`
//! group that has a playlist of its own. Each playlist (the variant's and the renditions')
//! has a fetch thread with its own [`tb_hls::planner::Planner`] and demuxer: fragmented MP4
//! when the playlist has an `EXT-X-MAP` ([`tb_hls::fmp4`]), MPEG-TS otherwise (`tb-tsin`).
//! Stream `k` of playlist `r` is index `r · 0x2000 + k` (`k` the track_ID or the PID), so
//! indices never collide or change meaning in a session ([`index`]): a session has at most
//! eight playlists (renditions after the seventh are left out) and a stream numbered 0x2000
//! or more is not carried. A rendition's `LANGUAGE` labels its
//! audio streams that carry none of their own, so the program's tracks take them by language
//! (`crate::audio_routes`).
//!
//! The merger (the input's own thread) announces the union of the playlists' streams once
//! every playlist has given its own (or after five seconds), then hands the packets on paced by
//! their time stamps, like a file input: a segment arrives in one burst but leaves over its
//! duration, so the timeline mapper sees a live source. A playlist that fails, ends or meets a
//! discontinuity ends the session (`End`); the input starts again from the top after two
//! seconds, once the session's fetch threads have ended.
//!
//! What a session holds is bounded, whatever the origin lists and however fast it answers.
//! Each playlist has a lane of bounded bytes to the merger ([`lanes`]), and its fetch thread
//! waits while the lane is full. The merger takes from a lane only what is due within two
//! seconds, up to a budget of bytes ([`pace`]), so the fetching follows the playout. A packet
//! due more than a minute ahead is a jump in the time stamps and ends the session; no
//! arithmetic on a time stamp can panic.
//!
//! A fetch thread is a loop of turns, and it rests after every turn in which the planner
//! did not move on: a short rest when there was nothing new, a growing one (a quarter of a
//! second to eight seconds) after each failure in a row. A part or a segment that fails
//! three times is passed over; a playlist or an init segment that keeps failing ends the
//! session.
//!
//! Every request goes through [`http::Http::get`], which bounds the bytes and the time of
//! each response whatever the origin sends, and lets no URL of the origin's (a segment, a
//! map, a variant, a redirect) lead to an address further in than the configured URL's own:
//! an origin on the Internet cannot make the server request from its LAN or from itself.
//!
//! **Scheduled VOD** (a VOD playlist whose segments carry `EXT-X-PROGRAM-DATE-TIME`, as a
//! generated channel's does): the planner plays what airs now, and each packet is due at its
//! segment's air time plus its offset into the segment, so the channel runs on the playlist's
//! schedule across restarts; packets already in the past when they arrive are dropped (a start
//! in mid-segment). Discontinuities (between episodes) do not end the session: the timeline
//! mapper starts a new one at the jump. The variant playlist's `EXT-X-DATERANGE` spans of
//! class [`GUIDE_CLASS`] with an `X-TITLE` (and `X-DESCRIPTION`, `X-RATING`, `X-GUIDE`) become
//! the guide of every service this input feeds ([`crate::schedule::Feeds`]); other date ranges
//! (ad breaks, chapters, another vendor's metadata) are not read for the guide.
//!
//! **Film mode** (`speed`, `crate::speed`): a VOD playlist plays at the input's speed. A
//! scheduled one's air times are stretched about the playlist's first
//! `EXT-X-PROGRAM-DATE-TIME`, `A`: what the playlist dates `t` airs at `A + (t − A) / s`, and
//! so does its packets' time and its date ranges (their durations over `s`): the schedule and
//! the guide run slower or faster together with the media. A generator that keeps its first
//! date fixed keeps every air time where the server puts it. An undated VOD playlist has its
//! time stamps scaled, as a file's are. A live playlist (no `EXT-X-ENDLIST`) plays at its
//! producer's pace: it is refused, said once a minute.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tb_hls::fmp4;
use tb_hls::planner::{Advanced, Backoff, Failure, Fetch, Media, Planner};
use tb_hls::playlist::{Multivariant, Playlist, RenditionKind, parse};
use tb_hls::units::{Msn, PositiveSeconds};
use tb_media::{
    AudioHint, EndReason, InputEvent, Packet, Rational, StreamIndex, StreamInfo, VideoHint,
};
use url::Url;

use crate::ingest::{EventSink, InputStats};
use crate::time::Clock;

mod http;
mod index;
mod lanes;
mod pace;

use http::{Http, Limits};
use index::{Local, PLAYLISTS, Slot};
use lanes::{LaneTx, LanesRx, Weigh, lanes};
use pace::{Due, Held, Timeline};

/// A media playlist to fetch, and the language its audio is in.
type MediaList = (Url, Option<[u8; 3]>);

/// What a fetch thread tells the merger.
enum FromFetch {
    /// Playlist `.0`'s streams (again, when they change).
    Streams(Slot, Vec<StreamInfo>),
    /// A packet, its time in seconds, and (scheduled) its air time, seconds since the Unix
    /// epoch.
    Packet(Packet, f64, Option<f64>),
    /// The variant playlist's date ranges.
    Guide(Vec<tb_hls::playlist::DateRange>),
    /// The playlist cannot go on (the reason).
    Stop(String),
}

impl Weigh for FromFetch {
    fn weight(&self) -> usize {
        // (what the item holds, and something for the item itself)
        match self {
            FromFetch::Streams(_, v) => {
                256 + v.iter().map(|s| 128 + s.extradata.len()).sum::<usize>()
            }
            FromFetch::Packet(p, _, _) => 128 + p.data.len(),
            FromFetch::Guide(v) => {
                let text = |r: &tb_hls::playlist::DateRange| {
                    let x = r.attributes.iter().map(|(k, v)| 48 + k.len() + v.len());
                    r.id.len() + r.class.as_ref().map_or(0, String::len) + x.sum::<usize>()
                };
                128 + v.iter().map(|r| 96 + text(r)).sum::<usize>()
            }
            FromFetch::Stop(why) => 64 + why.len(),
        }
    }
}

/// ISO 639-1 (two letters, as RFC 5646 language tags usually start) to ISO 639-2 for the
/// common ones; three-letter tags pass through.
fn language(tag: &str) -> Option<[u8; 3]> {
    let primary = tag.split(['-', '_']).next()?.to_ascii_lowercase();
    let three = match primary.as_str() {
        "en" => "eng",
        "es" => "spa",
        "fr" => "fra",
        "de" => "deu",
        "it" => "ita",
        "pt" => "por",
        "ja" => "jpn",
        "ko" => "kor",
        "zh" => "zho",
        "ru" => "rus",
        "ar" => "ara",
        "hi" => "hin",
        "vi" => "vie",
        "tl" => "tgl",
        "pl" => "pol",
        "nl" => "nld",
        s if s.len() == 3 => s,
        _ => return None,
    };
    let b = three.as_bytes();
    Some([b[0], b[1], b[2]])
}

/// The playlists of a session: the media playlist URLs and the language of each.
fn playlists(
    c: &Http,
    url: &Url,
    max_bandwidth: Option<u64>,
    stop: &dyn Fn() -> bool,
) -> Result<Vec<MediaList>, String> {
    let text = c.get(url, None, Limits::playlist(None), stop)?;
    let text = String::from_utf8_lossy(&text);
    match parse(&text, url).map_err(|e| format!("{url}: {e}"))? {
        Playlist::Media(_) => Ok(vec![(url.clone(), None)]),
        Playlist::Multivariant(m) => {
            let c = chosen(&m, max_bandwidth).ok_or_else(|| format!("{url}: no variants"))?;
            tracing::info!(
                %url,
                variant = %c.lists.first().map_or("", |l| l.0.as_str()),
                bandwidth = c.bandwidth,
                audio_renditions = c.lists.len().saturating_sub(1),
                "HLS input: variant chosen"
            );
            if c.left_out > 0 {
                tracing::warn!(
                    %url,
                    left_out = c.left_out,
                    "HLS input: more audio renditions than a session carries"
                );
            }
            Ok(c.lists)
        }
    }
}

/// What a session plays of a multivariant playlist.
struct Chosen {
    /// The variant's playlist, then its audio renditions': at most [`PLAYLISTS`].
    lists: Vec<MediaList>,
    /// The variant's `BANDWIDTH`.
    bandwidth: u64,
    /// Audio renditions of the group beyond those taken.
    left_out: usize,
}

/// The variant with the highest bandwidth within `max_bandwidth` (the lowest of all when
/// none is within it) and the first audio renditions of its group that have a playlist of
/// their own, as many as there are slots for.
fn chosen(m: &Multivariant, max_bandwidth: Option<u64>) -> Option<Chosen> {
    let v = m
        .variants
        .iter()
        .filter(|v| max_bandwidth.is_none_or(|b| v.bandwidth <= b))
        .max_by_key(|v| v.bandwidth)
        .or_else(|| m.variants.iter().min_by_key(|v| v.bandwidth))?;
    let mut renditions = m.renditions.iter().filter_map(|r| {
        (r.kind == RenditionKind::Audio && v.audio.as_ref() == Some(&r.group))
            .then_some(r.uri.as_ref()?)
            .map(|u| (u.clone(), r.language.as_deref().and_then(language)))
    });
    let mut lists = vec![(v.uri.clone(), None)];
    lists.extend(renditions.by_ref().take(PLAYLISTS - 1));
    Some(Chosen {
        lists,
        bandwidth: v.bandwidth,
        left_out: renditions.count(),
    })
}

/// The wall clock, seconds since the Unix epoch.
fn unix_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Sleeps `d` unless `stop` is set first.
fn nap(d: Duration, stop: &AtomicBool) -> bool {
    let end = Instant::now() + d;
    while Instant::now() < end {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        std::thread::sleep((end - Instant::now()).min(Duration::from_millis(50)));
    }
    !stop.load(Ordering::Relaxed)
}

/// The rest after a turn of a fetch loop that was neither an advance nor a failure.
const IDLE: Duration = Duration::from_millis(20);

/// The least time between two requests for a playlist, however fast it changes.
const RELOAD_FLOOR: Duration = Duration::from_millis(50);

/// What one turn of a fetch loop came to. Every path through [`Fetcher::turn`] ends in one
/// of these, and [`Fetcher::run`] rests after each except [`Turn::Advanced`], which needs an
/// [`Advanced`] and so cannot be made unless the planner moved. No turn can therefore
/// follow another at once without something having been done.
enum Turn {
    /// The planner moved on and the turn had something to show for it.
    Advanced(Advanced),
    /// Nothing wrong and nothing new (a wait, a playlist without news, media without
    /// packets): a short rest.
    Idle,
    /// A request failed or what it returned was bad: a rest that grows with each failure
    /// in a row.
    Failed,
    /// The loop ends, and with a reason the session does.
    End(Option<String>),
}

/// The fetch loop of one playlist: its planner, its demuxers and what they remember.
struct Fetcher {
    slot: Slot,
    url: Url,
    lang: Option<[u8; 3]>,
    c: Http,
    tx: LaneTx<FromFetch>,
    stop: Arc<AtomicBool>,
    st: InputStats,
    planner: Planner,
    mp4: fmp4::Demuxer,
    ts: Option<tb_tsin::Demuxer>,
    last_dts: HashMap<StreamIndex, i64>,
    fetched_media: bool,
    /// Scheduled: seconds added to media time to make it air time, set at the first segment
    /// and again after a discontinuity or a jump (not per segment: EXTINF durations are not
    /// exactly the media's, and re-anchoring each would nudge every segment).
    anchor: Option<f64>,
    /// Scheduled: the last segment fetched.
    prev_msn: Option<Msn>,
    /// When the playlist was last asked for.
    asked: Option<Instant>,
    /// Film mode: the input's speed.
    speed: Option<crate::speed::Speed>,
}

/// Why a session at a speed ends on a live playlist.
const LIVE_AT_SPEED: &str = "speed (film mode) needs a VOD playlist (EXT-X-ENDLIST): a live \
                             playlist plays at its producer's pace";

impl Fetcher {
    /// Film mode: plays a VOD playlist at `speed`.
    fn with_speed(mut self, speed: Option<crate::speed::Speed>) -> Self {
        self.speed = speed;
        self
    }

    /// Film mode, a scheduled playlist: the date its stretch is about (its first
    /// `EXT-X-PROGRAM-DATE-TIME`), and the speed as `num / den`.
    fn stretch(&self) -> Option<(f64, f64)> {
        let s = self.speed?;
        let pl = self.planner.current()?;
        let a = pl.segments.iter().find_map(|g| g.pdt)?;
        Some((a, f64::from(s.num()) / f64::from(s.den())))
    }
    fn new(
        slot: Slot,
        (url, lang): MediaList,
        c: Http,
        tx: LaneTx<FromFetch>,
        stop: Arc<AtomicBool>,
        st: InputStats,
    ) -> Self {
        Fetcher {
            slot,
            planner: Planner::new(url.clone()),
            url,
            lang,
            c,
            tx,
            stop,
            st,
            mp4: fmp4::Demuxer::new(),
            ts: None,
            last_dts: HashMap::new(),
            fetched_media: false,
            anchor: None,
            prev_msn: None,
            asked: None,
            speed: None,
        }
    }

    /// Turn after turn until the session stops or this playlist cannot go on.
    fn run(mut self) {
        let mut backoff = Backoff::default();
        while !self.stop.load(Ordering::Relaxed) {
            let rest = match self.turn() {
                Turn::Advanced(_) => {
                    backoff.reset();
                    continue;
                }
                Turn::Idle => IDLE,
                Turn::Failed => backoff.rest(),
                Turn::End(why) => {
                    if let Some(why) = why {
                        self.send(FromFetch::Stop(why));
                    }
                    return;
                }
            };
            if !nap(rest, &self.stop) {
                return;
            }
        }
    }

    /// Hands `m` to the merger, waiting while this playlist's lane is full: the fetching
    /// goes no faster than the merger takes what was fetched. `false` when the session is
    /// over.
    fn send(&self, m: FromFetch) -> bool {
        self.tx.push(m, &self.stop)
    }

    /// A stream of this playlist, numbered `k` in it, as a stream of the session; `None` for
    /// a number the session has no index for.
    fn label(&self, k: u32, mut s: StreamInfo) -> Option<StreamInfo> {
        s.index = self.slot.stream(Local::new(k)?);
        if s.codec.kind() == tb_media::MediaKind::Audio && s.language.is_none() {
            s.language = self.lang;
        }
        // (film mode: the frame rate it announces, at the speed)
        if let Some(sp) = self.speed {
            s.video.frame_rate = s.video.frame_rate.and_then(|r| {
                let (n, d) = sp.rate(r.num(), r.den())?;
                Rational::new(n, d).ok()
            });
        }
        Some(s)
    }

    /// `f` failed (it is counted and logged by the caller).
    fn failed(&mut self, f: &Fetch) -> Turn {
        self.st.errors.inc();
        match self.planner.failed(f) {
            Failure::Retry => Turn::Failed,
            Failure::Skipped => {
                tracing::warn!(
                    "HLS input: {}: a request failed too often, passed over",
                    self.url
                );
                Turn::Failed
            }
            Failure::GiveUp => Turn::End(Some(format!("{}: a request failed too often", self.url))),
        }
    }

    /// What the planner asks for next, done.
    fn turn(&mut self) -> Turn {
        // (film mode, scheduled: the playlist's own time of the air time now)
        let now = unix_now();
        self.planner
            .set_now(self.stretch().map_or(now, |(a, s)| a + (now - a) * s));
        let f = self.planner.next_fetch();
        let target = self.planner.current().map(|p| p.target_duration);
        match &f {
            Fetch::Wait(d) => {
                if nap(*d, &self.stop) {
                    Turn::Idle
                } else {
                    Turn::End(None)
                }
            }
            Fetch::Playlist { url, wait } => self.reload(&f, url, *wait, target),
            Fetch::Map(u) => self.init(&f, u, target),
            Fetch::Media(m) => self.media(&f, m, target),
            Fetch::Ended => Turn::End(Some(format!("{}: playlist ended", self.url))),
        }
    }

    /// Reads the playlist again.
    fn reload(
        &mut self,
        f: &Fetch,
        u: &Url,
        wait: Duration,
        target: Option<PositiveSeconds>,
    ) -> Turn {
        let since = self.asked.map_or(RELOAD_FLOOR, |t| t.elapsed());
        if !nap(wait.max(RELOAD_FLOOR.saturating_sub(since)), &self.stop) {
            return Turn::End(None);
        }
        self.asked = Some(Instant::now());
        let stop = self.stop.clone();
        let stopped = || stop.load(Ordering::Relaxed);
        let text = match self.c.get(u, None, Limits::playlist(target), &stopped) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!("HLS playlist: {e}");
                return self.failed(f);
            }
        };
        match parse(&String::from_utf8_lossy(&text), &self.url) {
            Ok(Playlist::Media(p)) => {
                if self.speed.is_some() && !p.ended {
                    return Turn::End(Some(format!("{}: {LIVE_AT_SPEED}", self.url)));
                }
                // (film mode, scheduled: the date ranges on the stretched schedule)
                let mut ranges = p.dateranges.clone();
                if let (Some(sp), Some(a)) = (self.speed, p.segments.iter().find_map(|g| g.pdt)) {
                    let k = f64::from(sp.den()) / f64::from(sp.num());
                    for r in &mut ranges {
                        r.start = a + (r.start - a) * k;
                        r.duration = r.duration.map(|d| d * k);
                    }
                }
                if !self.slot.is_rendition()
                    && !ranges.is_empty()
                    && !self.send(FromFetch::Guide(ranges))
                {
                    return Turn::End(None);
                }
                match self.planner.playlist(p) {
                    Some(a) => Turn::Advanced(a),
                    None => Turn::Idle,
                }
            }
            Ok(Playlist::Multivariant(_)) => Turn::End(Some(format!(
                "{}: a multivariant playlist where media was expected",
                self.url
            ))),
            Err(e) => {
                tracing::warn!("HLS playlist {}: {e}", self.url);
                self.failed(f)
            }
        }
    }

    /// Fetches an init segment and announces its tracks.
    fn init(&mut self, f: &Fetch, u: &Url, target: Option<PositiveSeconds>) -> Turn {
        let stop = self.stop.clone();
        let stopped = || stop.load(Ordering::Relaxed);
        let b = match self.c.get(u, None, Limits::init(target), &stopped) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!("HLS init: {e}");
                return self.failed(f);
            }
        };
        self.st.bytes.add(b.len() as u64);
        let tracks = match self.mp4.init(&b) {
            Ok(t) => t,
            Err(e) => return Turn::End(Some(format!("{u}: {e}"))),
        };
        let streams: Vec<StreamInfo> = tracks
            .iter()
            .filter_map(|t| {
                let Some(codec) = t.codec else {
                    tracing::warn!(
                        track = t.id,
                        "HLS input: track not carried: {}",
                        t.unsupported.as_deref().unwrap_or("?")
                    );
                    return None;
                };
                if Local::new(t.id).is_none() {
                    tracing::warn!(
                        track = t.id,
                        "HLS input: track not carried: its ID is too large"
                    );
                }
                self.label(
                    t.id,
                    StreamInfo {
                        index: StreamIndex(0),
                        codec,
                        time_base: Rational::new(1, t.timescale).ok()?,
                        extradata: t.extradata.clone(),
                        video: VideoHint {
                            width: t.size.map(|s| s.0),
                            height: t.size.map(|s| s.1),
                            frame_rate: None,
                        },
                        audio: AudioHint {
                            sample_rate: t.audio.map(|a| a.1),
                            channels: t.audio.map(|a| a.0),
                        },
                        language: t.language,
                    },
                )
            })
            .collect();
        if !self.send(FromFetch::Streams(self.slot, streams)) {
            return Turn::End(None);
        }
        match self.planner.fetched(f, b.len() as u64) {
            Some(a) => Turn::Advanced(a),
            None => Turn::Idle,
        }
    }

    /// Fetches a part or a segment and hands on its packets.
    fn media(&mut self, f: &Fetch, m: &Media, target: Option<PositiveSeconds>) -> Turn {
        // A discontinuity after the start: the time stamps start over.
        let starts_segment = m.part.is_none_or(|p| p == 0);
        if self.fetched_media
            && starts_segment
            && !self.planner.scheduled()
            && self
                .planner
                .current()
                .and_then(|p| p.segment(m.msn))
                .is_some_and(|s| s.discontinuity)
        {
            return Turn::End(Some(format!(
                "{}: discontinuity at segment {}",
                self.url, m.msn
            )));
        }
        let stop = self.stop.clone();
        let stopped = || stop.load(Ordering::Relaxed);
        let limits = Limits::media(target, self.slot.is_rendition());
        let bytes = match self.c.get(&m.url, m.range, limits, &stopped) {
            Ok(b) => b,
            Err(e) => {
                tracing::debug!("HLS media: {e}");
                return self.failed(f);
            }
        };
        self.st.bytes.add(bytes.len() as u64);
        self.fetched_media = true;
        // (packet, time in seconds, ticks per second of its stream)
        let mut out: Vec<(Packet, f64, u32)> = Vec::new();
        if self.mp4.tracks().next().is_some() {
            let samples = match self.mp4.fragment(&bytes) {
                Ok(s) => s,
                Err(e) => {
                    // not asked for again: on with what follows it, after a rest
                    tracing::warn!("HLS {}: {e}", m.url);
                    self.st.errors.inc();
                    let _ = self.planner.fetched(f, bytes.len() as u64);
                    return Turn::Failed;
                }
            };
            let scale: HashMap<u32, u32> = self.mp4.tracks().map(|t| (t.id, t.timescale)).collect();
            for s in samples {
                let (Some(&ts), Some(k)) = (scale.get(&s.track), Local::new(s.track)) else {
                    continue;
                };
                out.push((
                    Packet {
                        stream: self.slot.stream(k),
                        pts: Some(s.pts),
                        dts: Some(s.dts),
                        duration: None,
                        keyframe: s.key,
                        data: s.data.to_vec(),
                    },
                    s.dts as f64 / f64::from(ts),
                    ts,
                ));
            }
        } else {
            let d = self
                .ts
                .get_or_insert_with(|| tb_tsin::Demuxer::new(tb_tsin::DemuxConfig::default()));
            d.push_bytes(&bytes);
            for e in d.take_events() {
                match e.event {
                    InputEvent::Streams(list) => {
                        let streams = list
                            .into_iter()
                            .filter_map(|s| self.label(u32::from(s.index.0), s))
                            .collect();
                        if !self.send(FromFetch::Streams(self.slot, streams)) {
                            return Turn::End(None);
                        }
                    }
                    InputEvent::Packet(mut p) => {
                        let Some(k) = Local::new(u32::from(p.stream.0)) else {
                            continue;
                        };
                        p.stream = self.slot.stream(k);
                        let t = p.dts.or(p.pts).unwrap_or(0) as f64 / 90_000.0;
                        out.push((p, t, 90_000));
                    }
                    InputEvent::End(_) => {}
                }
            }
        }
        // Scheduled: media time to air time.
        let seg = self
            .planner
            .scheduled()
            .then(|| self.planner.current()?.segment(m.msn))
            .flatten();
        let t_first = out.iter().map(|(_, t, _)| *t).fold(f64::INFINITY, f64::min);
        let air = match seg.and_then(|s| Some((s.pdt?, s.discontinuity))) {
            Some((pdt, disc)) if t_first.is_finite() => {
                let jumped = self.prev_msn.is_none_or(|p| !m.msn.follows(p));
                if self.anchor.is_none() || disc || jumped {
                    self.anchor = Some(pdt - t_first);
                }
                self.anchor
            }
            _ => None,
        };
        if m.part.is_none() {
            self.prev_msn = Some(m.msn);
        }
        // Film mode: a scheduled playlist's air times stretched about its first date; an
        // undated one's time stamps scaled.
        let stretch = self.stretch().filter(|_| air.is_some());
        let speed = self.speed;
        let mut sent = 0usize;
        for (mut p, mut t, scale) in out {
            if let (Some(sp), None) = (speed, air) {
                p.pts = p.pts.map(|x| sp.stretch(x));
                p.dts = p.dts.map(|x| sp.stretch(x));
                t = t * f64::from(sp.den()) / f64::from(sp.num());
            }
            // Scheduled: restamped onto the air-time clock, so that time stamps run on
            // across a discontinuity (a new episode starting again from zero) and the
            // timeline mapper sees one continuous session.
            if let Some(shift) = air {
                // (a float to an integer saturates; the sums are checked)
                let units = (shift * f64::from(scale)).round() as i64;
                let moved = |x: Option<i64>| match x {
                    Some(x) => x.checked_add(units).map(Some),
                    None => Some(None),
                };
                let (Some(dts), Some(pts)) = (moved(p.dts), moved(p.pts)) else {
                    return Turn::End(Some(format!("{}: time stamp out of range", m.url)));
                };
                p.dts = dts;
                p.pts = pts;
                t += shift;
                if let Some((a, s)) = stretch {
                    let sc = f64::from(scale);
                    // (seconds since 1970 at 90 kHz are under 2^53: exact as f64)
                    let on = |x: Option<i64>| {
                        x.map(|x| ((a + (x as f64 / sc - a) / s) * sc).round() as i64)
                    };
                    p.dts = on(p.dts);
                    p.pts = on(p.pts);
                    t = a + (t - a) / s;
                }
            }
            let dts = p.dts.or(p.pts).unwrap_or(i64::MIN);
            // a whole segment after some of its parts: what came already is skipped
            if m.overlaps && self.last_dts.get(&p.stream).is_some_and(|&l| dts <= l) {
                continue;
            }
            self.last_dts.insert(p.stream, dts);
            // (restamped, the time is the air time itself)
            let due = air.map(|_| t);
            if !self.send(FromFetch::Packet(p, t, due)) {
                return Turn::End(None);
            }
            sent += 1;
        }
        match self.planner.fetched(f, bytes.len() as u64) {
            // media without a packet is not worth going straight on for
            Some(a) if sent > 0 => Turn::Advanced(a),
            _ => Turn::Idle,
        }
    }
}

/// A packet the merger holds until it is due.
struct Pending {
    due: Instant,
    seq: u64,
    /// The lane it came by, and what it counts against that lane's held budget.
    lane: usize,
    weight: usize,
    packet: Packet,
}

impl PartialEq for Pending {
    fn eq(&self, o: &Self) -> bool {
        (self.due, self.seq) == (o.due, o.seq)
    }
}
impl Eq for Pending {}
impl PartialOrd for Pending {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Pending {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        (self.due, self.seq).cmp(&(o.due, o.seq))
    }
}

/// The `CLASS` of the date ranges that are guide events (RFC 8216bis §4.4.5.1: the class
/// says how a range's `X-` attributes are to be read).
pub const GUIDE_CLASS: &str = "totalblonder.program";

/// Date ranges shorter than this, seconds, are not guide events (bumpers, promos).
const GUIDE_MIN: f64 = 60.0;

/// A gap between guide events up to this long, seconds, is closed by the event before it.
const GUIDE_BRIDGE: f64 = 300.0;

/// A guide date range's program (its title and duration already read): `X-SUBTITLE`,
/// `X-DESCRIPTION`, `X-SEASON` and `X-EPISODE` (whole numbers from 1), `X-CATEGORY` (a list
/// separated by commas, the main one first), `X-DATE` (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`),
/// `X-NEW` (`YES`: a first showing, `NO`: a repeat), `X-IMAGE` (an http URL). A number or a
/// `X-NEW` that is not one refuses the range.
fn guide_draft<'a>(
    r: &'a tb_hls::playlist::DateRange,
    title: &'a str,
    seconds: f64,
) -> Result<crate::guide::Draft<'a>, String> {
    let number = |k: &str| -> Result<Option<u64>, String> {
        match r.attr(k) {
            None => Ok(None),
            Some(v) => v
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|n| n.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(n))
                .map(|n| Some(n as u64))
                .ok_or_else(|| format!("{k} {v:?} is not a whole number")),
        }
    };
    let new = match r.attr("X-NEW") {
        None => None,
        Some(v) if v.eq_ignore_ascii_case("yes") => Some(true),
        Some(v) if v.eq_ignore_ascii_case("no") => Some(false),
        Some(v) => return Err(format!("X-NEW {v:?} is not YES or NO")),
    };
    Ok(crate::guide::Draft {
        start_unix: r.start.floor() as i64,
        seconds: seconds.round().max(1.0) as u64,
        title,
        subtitle: r.attr("X-SUBTITLE"),
        description: r.attr("X-DESCRIPTION"),
        season: number("X-SEASON")?,
        episode: number("X-EPISODE")?,
        categories: r
            .attr("X-CATEGORY")
            .map(|c| c.split(',').collect())
            .unwrap_or_default(),
        date: r.attr("X-DATE"),
        new,
        image: r.attr("X-IMAGE"),
        rating: tb_psip::rating::Advisory::default(),
    })
}

/// Where an HLS input's date ranges go: the guide of the services it feeds.
#[derive(Clone)]
pub struct GuideTarget {
    /// The shared guide events.
    pub feeds: crate::schedule::Feeds,
    /// The services airing this input (a reload changes them, `crate::inputs`).
    pub services: Arc<std::sync::Mutex<Vec<String>>>,
    /// For the guide's GPS times.
    pub leap: tb_psip::gps::LeapSeconds,
}

impl GuideTarget {
    /// The date ranges of class [`GUIDE_CLASS`] with an `X-TITLE` that end after six hours ago
    /// and start within 16 days, as guide events of every service. Left out: ranges marked `X-GUIDE="NO"` and
    /// anything shorter than [`GUIDE_MIN`] (bumpers, promos). An event is stretched to the
    /// next one across a gap of up to [`GUIDE_BRIDGE`], so a skipped bumper leaves no hole.
    fn publish(&self, ranges: &[tb_hls::playlist::DateRange]) {
        let now = unix_now();
        let mut entries = Vec::new();
        for r in ranges {
            if r.class.as_deref() != Some(GUIDE_CLASS) {
                continue;
            }
            let (Some(title), Some(d)) = (r.attr("X-TITLE"), r.duration) else {
                continue;
            };
            if r.attr("X-GUIDE")
                .is_some_and(|g| g.eq_ignore_ascii_case("no"))
                || d < GUIDE_MIN
            {
                continue;
            }
            if r.start + d < now - 6.0 * 3600.0 || r.start > now + 16.0 * 86_400.0 {
                continue;
            }
            match guide_draft(r, title, d)
                .and_then(|draft| crate::schedule::entry(draft, r.attr("X-RATING"), self.leap))
            {
                Ok(e) => entries.push(e),
                Err(e) => tracing::warn!(id = r.id, "HLS input: date range not in the guide: {e}"),
            }
        }
        entries.sort_by_key(crate::guide::Program::start);
        // Overlaps are not allowed in a guide: a later event starts after the earlier ends.
        entries.dedup_by(|b, a| u64::from(b.start().0) < a.end());
        // Event ids come from the start minute (`guide::Program::eit_event`), so two events
        // may not start in the same minute (a bumper next to an episode): the longer one
        // stays.
        let mut kept: Vec<crate::guide::Program> = Vec::with_capacity(entries.len());
        for e in entries {
            match kept.last_mut() {
                Some(last) if last.start().0 / 60 == e.start().0 / 60 => {
                    if e.seconds() > last.seconds() {
                        *last = e;
                    }
                }
                _ => kept.push(e),
            }
        }
        // Bridge short gaps (what was skipped): the event before runs on to the next. (The
        // EIT cuts a length past its 20-bit field: `guide::Program::eit_event`.)
        for i in 1..kept.len() {
            let next = kept[i].start().0;
            let prev = &mut kept[i - 1];
            let end = prev.end();
            if end < u64::from(next) && (u64::from(next) - end) as f64 <= GUIDE_BRIDGE {
                prev.set_end(next);
            }
        }
        let entries = kept;
        let services = self
            .services
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Ok(mut f) = self.feeds.lock() {
            for s in &services {
                f.insert(s.clone(), entries.clone());
            }
        }
    }
}

/// The bytes that may wait in a playlist's lane between its fetch thread and the merger.
const LANE_BUDGET: usize = 8 << 20;

/// Packets go out this far ahead of their time (the mapper absorbs it as arrival jitter).
const LEAD: Duration = Duration::from_millis(300);

/// Packets held this long past their time with no streams announced end the session.
const STUCK: Duration = Duration::from_secs(30);

/// The most items the merger takes from one lane before it looks at the others and at the
/// clock again.
const TAKE: usize = 256;

/// The fetch threads of a session.
struct Crew(Vec<std::thread::JoinHandle<()>>);

impl Crew {
    /// Waits until every thread has ended, or the server is stopping. A session's threads
    /// end soon after its stop flag is set: at their next look at it, at the latest when
    /// the request they are in reaches its deadline. Waiting for that before the next
    /// session starts means there is one session's worth of fetch threads, not one more
    /// for every restart.
    fn wait(self, clock: &dyn Clock) {
        for h in self.0 {
            while !h.is_finished() {
                if clock.stopping() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            if h.join().is_err() {
                tracing::error!("HLS input: a fetch thread panicked");
            }
        }
    }
}

/// One session: fetch threads for every playlist, merged and paced, until one stops or the
/// clock does. Returns whether to go on.
#[cfg(test)]
fn session(
    c: &Http,
    guide: Option<&GuideTarget>,
    lists: Vec<MediaList>,
    sink: &mut dyn EventSink,
    st: &InputStats,
    clock: &dyn Clock,
) -> bool {
    session_at(c, guide, lists, sink, st, clock, None)
}

/// [`session`] at a speed (film mode).
#[allow(clippy::too_many_arguments, reason = "a session's setup")]
fn session_at(
    c: &Http,
    guide: Option<&GuideTarget>,
    lists: Vec<MediaList>,
    sink: &mut dyn EventSink,
    st: &InputStats,
    clock: &dyn Clock,
    speed: Option<crate::speed::Speed>,
) -> bool {
    let stop = Arc::new(AtomicBool::new(false));
    // A playlist for each slot, as far as the slots go: no more threads than slots.
    let n = lists.len().min(PLAYLISTS);
    let (txs, mut rx) = lanes::<FromFetch>(n, LANE_BUDGET);
    let mut crew = Crew(Vec::new());
    let mut reason = None;
    for ((slot, list), tx) in Slot::all().zip(lists).zip(txs) {
        let fetcher =
            Fetcher::new(slot, list, c.clone(), tx, stop.clone(), st.clone()).with_speed(speed);
        let spawned = std::thread::Builder::new()
            .name(format!("hls-{}", slot.index()))
            .spawn(move || fetcher.run());
        match spawned {
            Ok(h) => crew.0.push(h),
            Err(e) => {
                tracing::error!("HLS input: {e}");
                reason = Some("no thread for a playlist".to_owned());
                break;
            }
        }
    }
    if reason.is_none() {
        reason = merge(&mut rx, n, guide, sink, st, clock);
    }
    stop.store(true, Ordering::Relaxed);
    // (a fetch thread waiting to put something in its lane is let go)
    drop(rx);
    crew.wait(clock);
    match reason {
        // (refused, said once a minute: the playlist may become a VOD one)
        Some(why) if why.contains(LIVE_AT_SPEED) => {
            tracing::error!("HLS input: {why}");
            st.errors.inc();
            pause(Duration::from_secs(58), clock);
            true
        }
        Some(why) => {
            tracing::warn!("HLS input: session ended: {why}");
            true
        }
        None => false,
    }
}

/// The merger of a session: takes what the fetch threads put in their `n` lanes, announces
/// the streams, and hands each packet on when it is due. Returns why the session ended;
/// `None` when the server is stopping.
///
/// It holds a bounded amount ([`Held`]): a lane is taken from only while the last packet
/// taken from it is due within the window and its held packets are within the budget. A
/// packet due beyond the horizon is not held at all; it ends the session.
fn merge(
    rx: &mut LanesRx<FromFetch>,
    n: usize,
    guide: Option<&GuideTarget>,
    sink: &mut dyn EventSink,
    st: &InputStats,
    clock: &dyn Clock,
) -> Option<String> {
    let t0 = Instant::now();
    let mut streams: Vec<Option<Vec<StreamInfo>>> = vec![None; n];
    let mut announced = false;
    let mut timeline = Timeline::default();
    let mut held = Held::new(n);
    let mut heap: BinaryHeap<Reverse<Pending>> = BinaryHeap::new();
    let mut seq = 0u64;
    let mut need_key: std::collections::HashSet<StreamIndex> = Default::default();
    let announce = |streams: &[Option<Vec<StreamInfo>>], sink: &mut dyn EventSink| {
        let all: Vec<StreamInfo> = streams.iter().flatten().flatten().cloned().collect();
        if !all.is_empty() {
            sink.event(InputEvent::Streams(all));
        }
    };
    let reason = 'session: loop {
        if clock.stopping() {
            break None;
        }
        let now = Instant::now();
        // whether a lane was left with more to take at once
        let mut more = false;
        for lane in 0..n {
            let mut taken = 0;
            while held.takes(lane, now) {
                if taken == TAKE {
                    more = true;
                    break;
                }
                let Some(m) = rx.pop(lane) else { break };
                taken += 1;
                let weight = m.weight();
                match m {
                    FromFetch::Streams(slot, s) => {
                        if let Some(mine) = streams.get_mut(slot.index())
                            && mine.as_ref() != Some(&s)
                        {
                            *mine = Some(s);
                            if announced {
                                announce(&streams, sink);
                            }
                        }
                    }
                    FromFetch::Packet(p, t, air) => {
                        let due = match air {
                            // scheduled: its air time; one already past is not shown late,
                            // and a video stream joined that way starts again at its next
                            // key frame
                            Some(a) => match Timeline::scheduled(now, a, unix_now()) {
                                Due::Late => {
                                    st.late.inc();
                                    let video = streams.iter().flatten().flatten().any(|s| {
                                        s.index == p.stream
                                            && s.codec.kind() == tb_media::MediaKind::Video
                                    });
                                    if video {
                                        need_key.insert(p.stream);
                                    }
                                    continue;
                                }
                                due => {
                                    if need_key.contains(&p.stream) {
                                        if !p.keyframe {
                                            st.late.inc();
                                            continue;
                                        }
                                        need_key.remove(&p.stream);
                                    }
                                    due
                                }
                            },
                            None => timeline.live(now, t),
                        };
                        match due {
                            Due::At(due) => {
                                seq += 1;
                                held.add(lane, weight, due);
                                heap.push(Reverse(Pending {
                                    due,
                                    seq,
                                    lane,
                                    weight,
                                    packet: p,
                                }));
                            }
                            Due::Beyond(secs) => {
                                break 'session Some(format!(
                                    "a packet due {secs:.0} s from now: the time stamps jumped"
                                ));
                            }
                            Due::Starved(secs) => {
                                break 'session Some(format!(
                                    "the origin is {secs:.1} s behind where its packets can be \
                                     handed on in time: \
                                     starting again behind the live edge"
                                ));
                            }
                            Due::Late => {}
                        }
                    }
                    FromFetch::Guide(ranges) => {
                        if let Some(g) = guide {
                            g.publish(&ranges);
                        }
                    }
                    FromFetch::Stop(why) => break 'session Some(why),
                }
            }
        }
        if !announced
            && (streams.iter().all(Option::is_some)
                || (t0.elapsed() > Duration::from_secs(5) && streams.iter().any(Option::is_some)))
        {
            announce(&streams, sink);
            announced = true;
        }
        if announced {
            while heap.peek().is_some_and(|h| h.0.due <= now + LEAD) {
                let Some(Reverse(h)) = heap.pop() else { break };
                held.remove(h.lane, h.weight);
                st.packets.inc();
                sink.event(InputEvent::Packet(h.packet));
            }
        } else if heap
            .peek()
            .is_some_and(|h| now.saturating_duration_since(h.0.due) > STUCK)
        {
            break Some("packets, and no streams to announce them with".into());
        }
        if rx.finished() {
            break Some("every playlist stopped".into());
        }
        if !more {
            rx.wait(Duration::from_millis(20));
        }
    };
    if announced {
        sink.event(InputEvent::End(EndReason::Closed));
    }
    reason
}

/// Pulls `url` (a multivariant or media playlist, HLS or LL-HLS) until the clock stops.
pub fn run_hls(
    url: Url,
    max_bandwidth: Option<u64>,
    speed: Option<crate::speed::Speed>,
    guide: Option<GuideTarget>,
    mut sink: Box<dyn EventSink>,
    st: InputStats,
    clock: &dyn Clock,
) {
    // The client is made once: where its requests may go is settled by where the
    // configured URL is now, not by what its name resolves to later.
    let c = loop {
        if clock.stopping() {
            return;
        }
        match Http::new(&url) {
            Ok(c) => break c,
            Err(e) => {
                tracing::warn!("HLS input: {e}");
                st.errors.inc();
                pause(Duration::from_secs(2), clock);
            }
        }
    };
    tracing::info!(%url, reach = ?c.ceiling().zone(), "HLS input: client made");
    while !clock.stopping() {
        match playlists(&c, &url, max_bandwidth, &|| clock.stopping()) {
            Ok(lists) => {
                st.connections.inc();
                if !session_at(&c, guide.as_ref(), lists, sink.as_mut(), &st, clock, speed) {
                    return;
                }
            }
            Err(e) => {
                tracing::warn!("HLS input: {e}");
                st.errors.inc();
            }
        }
        pause(Duration::from_secs(2), clock);
    }
}

/// Sleeps `d`, or until the server is stopping.
fn pause(d: Duration, clock: &dyn Clock) {
    let until = Instant::now() + d;
    while Instant::now() < until && !clock.stopping() {
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod session_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// Date ranges with a title become the guide of every service the input feeds; one
    /// without a title, one overlapping the previous, and one long past are left out.
    #[test]
    fn date_ranges_become_the_guide() {
        use tb_hls::playlist::DateRange;
        // on a GPS minute (GPS runs 18 s ahead of Unix time here), so the bumper and the
        // episode after it share a minute
        let now = (((unix_now() + 18.0) / 60.0).floor() * 60.0) - 18.0;
        let r = |id: &str, start: f64, d: f64, x: &[(&str, &str)]| DateRange {
            id: id.into(),
            class: Some(GUIDE_CLASS.into()),
            start,
            duration: Some(d),
            attributes: x.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect(),
        };
        let g = GuideTarget {
            feeds: crate::schedule::Feeds::default(),
            services: Arc::new(std::sync::Mutex::new(vec![
                "toonami".into(),
                "toonami-hd".into(),
            ])),
            leap: tb_psip::gps::LeapSeconds(18),
        };
        g.publish(&[
            r(
                "a",
                now,
                1320.0,
                &[
                    ("X-TITLE", "Cowboy Bebop"),
                    ("X-DESCRIPTION", "Asteroid Blues"),
                    ("X-RATING", "TV-14"),
                ],
            ),
            r("b", now + 1320.0, 1320.0, &[("X-DESCRIPTION", "no title")]),
            r("c", now + 600.0, 600.0, &[("X-TITLE", "overlaps a")]),
            r("d", now + 1320.0, 1320.0, &[("X-TITLE", "Outlaw Star")]),
            r("e", now - 86_400.0, 1320.0, &[("X-TITLE", "yesterday")]),
            // a 20-second bumper: too short for the guide, whatever it is marked
            r("f", now + 2640.0, 20.0, &[("X-TITLE", "bumper")]),
            r("g", now + 2660.0, 1320.0, &[("X-TITLE", "Gundam Wing")]),
            // a 90-second promo, long enough but marked out of the guide
            r(
                "h",
                now + 3980.0,
                90.0,
                &[("X-TITLE", "promo"), ("X-GUIDE", "no")],
            ),
            r("i", now + 4070.0, 1320.0, &[("X-TITLE", "Tenchi Muyo")]),
            // after a ten-minute hole: not bridged
            r("j", now + 6000.0, 1320.0, &[("X-TITLE", "Dragon Ball Z")]),
            // another class (someone else's metadata) or none: not read for the guide
            DateRange {
                class: Some("com.example.ad".into()),
                ..r("k", now + 7500.0, 1320.0, &[("X-TITLE", "an ad break")])
            },
            DateRange {
                class: None,
                ..r("l", now + 9000.0, 1320.0, &[("X-TITLE", "unclassed")])
            },
        ]);
        let f = g.feeds.lock().unwrap();
        let titles: Vec<String> = f["toonami"]
            .iter()
            .map(|e| e.title().as_str().to_owned())
            .collect();
        assert_eq!(titles.len(), 5, "{titles:?}");
        for (t, want) in titles.iter().zip([
            "Cowboy Bebop",
            "Outlaw Star",
            "Gundam Wing",
            "Tenchi Muyo",
            "Dragon Ball Z",
        ]) {
            assert!(t.contains(want), "{titles:?}");
        }
        let ev = &f["toonami"];
        assert!(ev[0].rating().is_some());
        assert_eq!(ev[0].seconds(), 1320);
        // the bumper's 20 s and the promo's 90 s are bridged by the episode before them
        assert_eq!(ev[1].seconds(), 1340);
        assert_eq!(ev[2].seconds(), 1410);
        // the ten-minute hole is left
        assert_eq!(ev[3].seconds(), 1320);
        assert_eq!(f["toonami-hd"].len(), 5);
        let mut minutes: Vec<u32> = ev.iter().map(|e| e.start().0 / 60).collect();
        minutes.dedup();
        assert_eq!(minutes.len(), 5, "one event per start minute");
    }

    /// A guide date range's details reach the program; a number that is not one refuses the
    /// range alone.
    #[test]
    fn guide_details_from_date_ranges() {
        use tb_hls::playlist::DateRange;
        let now = unix_now().floor();
        let r = |id: &str, start: f64, attrs: &[(&str, &str)]| DateRange {
            id: id.into(),
            class: Some(GUIDE_CLASS.into()),
            start,
            duration: Some(1800.0),
            attributes: attrs
                .iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect(),
        };
        let g = GuideTarget {
            feeds: crate::schedule::Feeds::default(),
            services: Arc::new(std::sync::Mutex::new(vec!["s".into()])),
            leap: tb_psip::gps::LeapSeconds(18),
        };
        g.publish(&[
            r(
                "a",
                now,
                &[
                    ("X-TITLE", "Show"),
                    ("X-SUBTITLE", "Pilot"),
                    ("X-SEASON", "3"),
                    ("X-EPISODE", "1"),
                    ("X-CATEGORY", "Series, Animation"),
                    ("X-DATE", "1998-04-03"),
                    ("X-NEW", "NO"),
                    ("X-IMAGE", "https://example.com/a.jpg"),
                ],
            ),
            r(
                "b",
                now + 1800.0,
                &[("X-TITLE", "Bad"), ("X-SEASON", "two")],
            ),
            r("c", now + 3600.0, &[("X-TITLE", "Next")]),
        ]);
        let f = g.feeds.lock().unwrap();
        let titles: Vec<&str> = f["s"].iter().map(|p| p.title().as_str()).collect();
        assert_eq!(titles, ["Show", "Next"]);
        let p = &f["s"][0];
        assert_eq!(p.subtitle().unwrap().as_str(), "Pilot");
        assert_eq!(p.episode().unwrap().label(), "S3 E1");
        let cats: Vec<&str> = p.categories().iter().map(|c| c.as_str()).collect();
        assert_eq!(cats, ["Series", "Animation"]);
        assert_eq!(p.date().unwrap().digits(), "19980403");
        assert_eq!(p.new_showing(), Some(false));
        assert!(p.image().is_some());
    }

    /// An event almost as long as the EIT's 20-bit length field holds, with a short gap
    /// after it: bridging the gap takes it past the field. The program is bridged; its EIT
    /// event stops at the field's end.
    #[test]
    fn a_bridged_event_stays_in_the_length_field() {
        use tb_hls::playlist::DateRange;
        use tb_psip::tables::EventLength;
        let now = unix_now().floor();
        let r = |id: &str, start: f64, d: f64| DateRange {
            id: id.into(),
            class: Some(GUIDE_CLASS.into()),
            start,
            duration: Some(d),
            attributes: vec![("X-TITLE".into(), id.into())],
        };
        let g = GuideTarget {
            feeds: crate::schedule::Feeds::default(),
            services: Arc::new(std::sync::Mutex::new(vec!["s".into()])),
            leap: tb_psip::gps::LeapSeconds(18),
        };
        let long = f64::from(EventLength::MAX.get() - 100);
        g.publish(&[
            r("long", now - 3600.0, long),
            r("next", now - 3600.0 + long + 250.0, 600.0),
        ]);
        let f = g.feeds.lock().unwrap();
        assert_eq!(f["s"].len(), 2);
        assert_eq!(f["s"][0].end(), u64::from(f["s"][1].start().0));
        let e = f["s"][0].eit_event();
        assert_eq!(e.length, EventLength::MAX);
        assert!(e.end() < u64::from(f["s"][1].start().0));
    }

    /// A multivariant playlist with hundreds of audio renditions (a thread each, and
    /// `0x2000 * r as u16` wrapping at the ninth): a session takes the variant and seven.
    #[test]
    fn renditions_are_capped_at_selection() {
        let mut text = String::from("#EXTM3U\n");
        for i in 0..300 {
            text += &format!(
                "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",LANGUAGE=\"en\",NAME=\"a{i}\",URI=\"a{i}.m3u8\"\n"
            );
        }
        text += "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"other\",NAME=\"o\",URI=\"o.m3u8\"\n";
        text += "#EXT-X-STREAM-INF:BANDWIDTH=2500000,AUDIO=\"aud\"\nv.m3u8\n";
        let base = Url::parse("https://example.com/live/master.m3u8").unwrap();
        let Playlist::Multivariant(m) = parse(&text, &base).unwrap() else {
            panic!()
        };
        let c = chosen(&m, None).unwrap();
        assert_eq!(c.lists.len(), PLAYLISTS);
        assert_eq!(c.left_out, 293);
        assert_eq!(c.lists[0].0.path(), "/live/v.m3u8");
        assert_eq!(c.lists[7].0.path(), "/live/a6.m3u8");
        assert_eq!(c.lists[7].1, Some(*b"eng"));
        // and a session gives a slot to no more playlists than there are slots
        let more: Vec<MediaList> = (0..20).map(|_| (base.clone(), None)).collect();
        assert_eq!(Slot::all().zip(more).count(), PLAYLISTS);
    }

    #[test]
    fn languages() {
        assert_eq!(language("en"), Some(*b"eng"));
        assert_eq!(language("es-419"), Some(*b"spa"));
        assert_eq!(language("fra"), Some(*b"fra"));
        assert_eq!(language("x-klingon"), None);
    }
}
