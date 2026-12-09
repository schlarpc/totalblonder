//! A program's picture source (SPEC §5.4, §9.5): decoded frames of its live input, already on
//! the presentation timeline (the input's mapper runs in its decoder thread, `live.rs`), one
//! chosen per output tick by the frame clock, and the fallback chain deciding between them and
//! the slate. Both state machines are `tb-timeline`'s; this is the plumbing around them and the
//! frame store.
//!
//! Time domains: input timestamps are in 27 MHz ticks of the input (unwrapped by the
//! receiver); arrival and output times are process time. A frame is handed to the mapper as if
//! it had arrived `Δ` later than it did, so the mapper's jitter buffer `J` is measured on the
//! presentation timeline: a frame that arrives at `r` is shown at about `r + Δ + J`, and the
//! hub, which asks for the picture of presentation time `t` at `t − Δ`, always finds the frames
//! that arrived at least `J` before.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};

use tb_timeline::{Fallback, FrameClock, FrameId, Selection, Source, Ticks27};

use crate::metrics::{Counter, Gauge};
use crate::slate::Slate;
use crate::surface::DevicePicture;
use crate::video::{Chosen, FrameProvider, Scene};

/// What a live input delivers to its program.
pub enum LiveEvent {
    /// A decoded picture, as decoded (on the card or in host memory), already on the
    /// presentation timeline by the input's mapper (`live.rs`).
    Frame {
        /// Presentation time, process ticks.
        at: u64,
        /// The picture.
        pic: Arc<DevicePicture>,
    },
    /// The input's session ended (connection closed, decoder restarted).
    Closed,
    /// The input's decoder is given key frames only from here on (`true`: it is behind, the
    /// governor has it there, or it waits for a key frame after a move), or every packet
    /// again (`false`). Between the two its pictures come a key-frame interval apart, and a
    /// picture that stays is the input as it is, not an input that is gone.
    Sparse(bool),
    /// The input's video passes through and its decoder is idle (`true`), or the decoder is
    /// fed again (`false`; `crate::pass`). While idle no new picture comes and the last one
    /// stays: the input is there (its liveness is the passthrough gate's), not gone. Fed
    /// again, the input must bring pictures as any input, or the chain moves down after
    /// `hold` (SPEC §9.5).
    Paused(bool),
    /// The input has sent nothing for `live::AWAY`: the allowance of [`LiveEvent::Sparse`]
    /// ends (a picture that stays is no longer the input as it is), until the input's thread
    /// says it is sparse again, once packets come. Pictures still on their way are shown.
    Away,
}

/// Counters of a program's source.
#[derive(Debug, Clone, Default)]
pub struct SourceStats {
    /// 1 live, 2 standby, 3 slate (SPEC §11.3 `program_source`).
    pub source: Gauge,
    /// Source changes.
    pub switches: Counter,
    /// Frames repeated by the frame clock.
    pub repeats: Gauge,
    /// Frames dropped by the frame clock.
    pub drops: Gauge,
    /// Mapper sessions started.
    pub sessions: Counter,
    /// Frames received.
    pub frames: Counter,
    /// Where the live input's pictures are shown against their times on its map (the frame
    /// clock's placement), for the lip sync of passed sound (`crate::pass`).
    pub placement: Placement,
    /// The operator's force (`POST /api/program/<id>/source`, [`Force`]): 0 none (the
    /// fallback chain decides), 2 standby, 3 slate.
    pub force: Gauge,
    /// A reload gave the role (0 live, 1 standby) another input, or took its input away
    /// (SPEC §9.5, §13.4). While the program is on that role, the role counts as unavailable
    /// and its queue is not read: the program keeps its last pictures for `hold`, moves down
    /// the chain at the next GOP, and comes back up on the new input once that has delivered
    /// for `promote_after`. Set by the reload, cleared by the provider once the program is
    /// off the role.
    pub rewired: [Arc<std::sync::atomic::AtomicBool>; 2],
    /// The hub asks this program for pictures (it has joined the hub's programs): set at
    /// its first choice, never cleared. Until then its inputs' decoder threads queue no
    /// picture for it ([`crate::live::TapTarget::polled`]).
    pub polled: Arc<std::sync::atomic::AtomicBool>,
    /// Where its live input's decoder thread leaves the cues of the input's subtitle track
    /// the program captions (`crate::subtitles`), and the captioner takes them.
    pub cues: crate::subtitles::CueInbox,
}

/// What the operator forces a program's source to (`POST /api/program/<id>/source`, SPEC
/// §9.5): the control to reach for when a channel's input is bad. The chain still runs
/// below it: forced to standby, a program whose standby input fails shows the slate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Force {
    /// The fallback chain decides (live, standby, slate).
    Auto,
    /// Never the live input: the standby input, else the slate.
    Standby,
    /// The slate and silence.
    Slate,
}

impl Force {
    /// As kept in [`SourceStats::force`].
    pub fn code(self) -> u64 {
        match self {
            Force::Auto => 0,
            Force::Standby => 2,
            Force::Slate => 3,
        }
    }

    /// From [`SourceStats::force`].
    pub fn of(code: u64) -> Force {
        match code {
            2 => Force::Standby,
            3 => Force::Slate,
            _ => Force::Auto,
        }
    }

    /// Its name in the API: `auto`, `standby`, `slate`.
    pub fn name(self) -> &'static str {
        match self {
            Force::Auto => "auto",
            Force::Standby => "standby",
            Force::Slate => "slate",
        }
    }

    /// From its name.
    pub fn parse(s: &str) -> Option<Force> {
        [Force::Auto, Force::Standby, Force::Slate]
            .into_iter()
            .find(|f| f.name() == s)
    }
}

/// Where a program's frame clock shows its live input's new pictures against their output
/// times (`tb_timeline::FrameClock::placed`): the least and the greatest of the last second
/// or two, 27 MHz ticks, and when last updated (process time; 0: never). Written by the video
/// thread, read by the input's decoder thread.
#[derive(Debug, Clone, Default)]
pub struct Placement(Arc<PlacementCells>);

#[derive(Debug, Default)]
struct PlacementCells {
    lo: AtomicI64,
    hi: AtomicI64,
    at: AtomicU64,
}

impl Placement {
    /// The range now and when it was last updated: `None` before the first.
    pub fn get(&self) -> Option<(i64, i64, u64)> {
        let at = self.0.at.load(Ordering::Acquire);
        (at > 0).then(|| {
            (
                self.0.lo.load(Ordering::Relaxed),
                self.0.hi.load(Ordering::Relaxed),
                at,
            )
        })
    }

    fn set(&self, lo: i64, hi: i64, at: u64) {
        self.0.lo.store(lo, Ordering::Relaxed);
        self.0.hi.store(hi, Ordering::Relaxed);
        self.0.at.store(at.max(1), Ordering::Release);
    }
}

/// The placements of the last two seconds: this second's range and the one before.
#[derive(Debug, Default)]
struct PlacementWindow {
    second: u64,
    now: Option<(i64, i64)>,
    before: Option<(i64, i64)>,
}

impl PlacementWindow {
    /// A new frame shown `d` after its time at display time `t`: the range of this second and
    /// the last, published.
    fn add(&mut self, t: u64, d: i64, out: &Placement) {
        let s = t / crate::time::HZ;
        if s != self.second {
            self.before = if s == self.second + 1 { self.now } else { None };
            self.now = None;
            self.second = s;
        }
        let n = self.now.map_or((d, d), |(lo, hi)| (lo.min(d), hi.max(d)));
        self.now = Some(n);
        let (lo, hi) = self.before.map_or(n, |(a, b)| (a.min(n.0), b.max(n.1)));
        out.set(lo, hi, t);
    }
}

/// The fallback timings (SPEC §9.5).
#[derive(Debug, Clone, Copy)]
pub struct FallbackTimes {
    /// Repeats of the live source tolerated before moving down the chain.
    pub hold: u64,
    /// Health a source must show before it is cut to.
    pub promote_after: u64,
}

impl Default for FallbackTimes {
    fn default() -> Self {
        FallbackTimes {
            hold: 27_000_000,
            promote_after: 3 * 27_000_000,
        }
    }
}

/// The geometry of the program's output cadence, to know where GOPs start.
#[derive(Debug, Clone, Copy)]
pub struct Cadence {
    /// Presentation time of frame 0.
    pub p0: u64,
    /// Frame period, ticks.
    pub period: u64,
    /// Key frame distance.
    pub gop: u32,
    /// The session's `gop_phase`.
    pub phase: u32,
    /// Δ.
    pub delay: u64,
    /// Selections per frame period: 2 when film mode samples an interlaced output per field,
    /// else 1.
    pub units: u32,
}

/// One stored frame.
struct Stored {
    id: FrameId,
    /// Its place on the presentation timeline, as the input's mapper put it.
    at: Ticks27,
    pic: Arc<DevicePicture>,
    /// The cadence took it field by field: the frame clock has its two fields (clock ids
    /// `2·id` and `2·id + 1`), not the frame.
    fields: bool,
}

/// The cadence of frame-rate conversion for a program of `c` ([`tb_timeline::pulldown`]): its
/// display units on its grid from `c.p0`.
fn cadence_track(c: &Cadence) -> tb_timeline::pulldown::Track {
    use tb_timeline::pulldown::{Grid, Output, Rate, Track};
    let units = u64::from(c.units.max(1));
    let period = c.period.max(1);
    // the frame rate, 27 MHz / period in lowest terms (1001/30000 s: 30000/1001)
    let (mut a, mut b) = (crate::time::HZ, period);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    let g = a.max(1);
    let rate = Rate::new(
        u32::try_from(crate::time::HZ / g).unwrap_or(u32::MAX),
        u32::try_from(period / g).unwrap_or(u32::MAX),
    );
    Track::new(
        Output {
            rate,
            interlaced: units == 2,
            // (whether the stream says how long a picture is shown is the hub's to decide;
            // where a picture is shown is the same either way)
            repeats: false,
        },
        Grid {
            origin: i64::try_from(c.p0).unwrap_or(i64::MAX),
            unit: period / units,
        },
    )
}

/// One input feeding the program (live or standby): its queue, cadence, frame clock and
/// frames.
struct Feed {
    rx: Receiver<LiveEvent>,
    /// Where each frame (or field) is shown on the program's grid: the cadence of frame-rate
    /// conversion, locked to the frames' mapped times ([`tb_timeline::pulldown::Track`]).
    track: tb_timeline::pulldown::Track,
    /// The program's grid: unit 0's time and a unit's ticks.
    grid: (u64, u64),
    /// Chooses the frame (or field) of each display unit among those placed. Its ids are
    /// `2·id + field`.
    clock: FrameClock,
    frames: VecDeque<Stored>,
    next_id: u64,
    frames_in: Counter,
    /// Caption data of the frames received and not yet handed on, by frame, in order: of
    /// every frame, also of those the frame clock never shows.
    cc: VecDeque<(u64, Vec<u8>)>,
    /// The input's pictures are sparse ([`LiveEvent::Sparse`]) from when this is set, up to
    /// the frame of the second number if there is one (the first of every packet again).
    sparse: Option<Option<u64>>,
    /// The input's decoder is idle while it passes through ([`LiveEvent::Paused`]).
    paused: bool,
    /// The role's input was changed by a reload while on air ([`SourceStats::rewired`]): the
    /// queue is not read, so what the new input sends is not shown before the chain has
    /// moved down.
    parked: bool,
}

impl Feed {
    fn new(rx: Receiver<LiveEvent>, cadence: &Cadence, frames_in: Counter) -> Self {
        let unit = cadence.period / u64::from(cadence.units.max(1));
        Feed {
            rx,
            track: cadence_track(cadence),
            grid: (cadence.p0, unit),
            clock: FrameClock::new(Ticks27(unit as i64)),
            frames: VecDeque::new(),
            next_id: 0,
            frames_in,
            cc: VecDeque::new(),
            sparse: None,
            paused: false,
            parked: false,
        }
    }

    /// Whether the feed has what a healthy source has at this tick: a new picture, or the
    /// picture of an input whose decoder is given key frames only (the next one is a
    /// key-frame interval away; an input that stops altogether ends its session, which ends
    /// this).
    fn ok(&mut self, sel: Selection) -> bool {
        if self.paused && matches!(sel, Selection::Repeat(_)) {
            return true;
        }
        match (sel, self.sparse) {
            (Selection::New(id), Some(Some(to))) if id.0 >= to => {
                self.sparse = None;
                true
            }
            (Selection::New(_), _) => true,
            (Selection::Repeat(_), Some(None)) => true,
            (Selection::Repeat(id), Some(Some(to))) => id.0 < to,
            _ => false,
        }
    }

    fn take_input(&mut self) {
        loop {
            match self.rx.try_recv() {
                Ok(LiveEvent::Frame { at, pic }) => {
                    self.frames_in.inc();
                    let id = FrameId(self.next_id);
                    self.next_id += 1;
                    let fields = self.place(id, at, &pic);
                    if !pic.cc.is_empty() {
                        self.cc.push_back((id.0, pic.cc.clone()));
                        while self.cc.len() > CC_QUEUE {
                            self.cc.pop_front();
                        }
                    }
                    self.frames.push_back(Stored {
                        id,
                        at: Ticks27(at as i64),
                        pic,
                        fields,
                    });
                    while self.frames.len() > STORE {
                        self.frames.pop_front();
                    }
                }
                Ok(LiveEvent::Sparse(true)) => self.sparse = Some(None),
                Ok(LiveEvent::Sparse(false)) => {
                    if self.sparse.is_some() {
                        self.sparse = Some(Some(self.next_id));
                    }
                }
                Ok(LiveEvent::Paused(p)) => self.paused = p,
                Ok(LiveEvent::Away) => self.sparse = None,
                Ok(LiveEvent::Closed) => {
                    self.sparse = None;
                    self.paused = false;
                    return;
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => return,
            }
        }
    }

    /// The frame of mapped time `at` to the frame clock, where the cadence shows it: the
    /// frame, or its two fields (returns true), at the display units the cadence gives, or
    /// at its own time when the cadence cannot place it (no rate the cadence knows).
    fn place(&mut self, id: FrameId, at: u64, pic: &DevicePicture) -> bool {
        use tb_timeline::pulldown::{Placed, Rate, Source};
        let said = pic.rate.map(|(n, d)| Source {
            rate: Rate::new(n, d),
            interlaced: pic.interlaced,
        });
        let (p0, unit) = self.grid;
        let on_grid = |u: i64| {
            let t = i128::from(p0) + i128::from(u) * i128::from(unit);
            Ticks27(i64::try_from(t.max(0)).unwrap_or(i64::MAX))
        };
        let (placed, _) = self.track.push(i64::try_from(at).unwrap_or(i64::MAX), said);
        match placed {
            Placed::Raw => {
                self.clock.on_ticks(false);
                self.clock.push(FrameId(2 * id.0), Ticks27(at as i64));
                false
            }
            Placed::Frame(u) => {
                self.clock.on_ticks(true);
                self.clock.push(FrameId(2 * id.0), on_grid(u));
                false
            }
            Placed::Fields(u0, u1) => {
                self.clock.on_ticks(true);
                self.clock.push(FrameId(2 * id.0), on_grid(u0));
                self.clock.push(FrameId(2 * id.0 + 1), on_grid(u1));
                true
            }
        }
    }

    /// The frame clock's choice at `t`, as a frame and the field of it when the cadence takes
    /// the input field by field (in the frame's own order: 0 first, 1 second); frames older
    /// than it released.
    fn tick(&mut self, t: Ticks27) -> (Selection, Option<u8>) {
        if !self.parked {
            self.take_input();
        }
        let (sel, cid) = match self.clock.tick(t) {
            Selection::New(c) => (Selection::New(FrameId(c.0 / 2)), Some(c.0)),
            Selection::Repeat(c) => (Selection::Repeat(FrameId(c.0 / 2)), Some(c.0)),
            Selection::Nothing => (Selection::Nothing, None),
        };
        let mut field = None;
        if let Some(c) = cid {
            while self.frames.front().is_some_and(|f| f.id.0 < c / 2) {
                self.frames.pop_front();
            }
            field = self
                .frame(FrameId(c / 2))
                .filter(|f| f.fields)
                .map(|_| (c % 2) as u8);
        }
        (sel, field)
    }

    fn frame(&self, id: FrameId) -> Option<&Stored> {
        self.frames.iter().find(|f| f.id == id)
    }
}

/// The picture source of a program with a live input, a standby input, or both, above the
/// slate.
pub struct LiveProvider {
    /// Live (index 0) and standby (index 1).
    feeds: [Option<Feed>; 2],
    fallback: Fallback,
    slate: Slate,
    cadence: Cadence,
    /// The picture chosen for the frame period before, and its source: what a progressive
    /// program's selection compares the next one with.
    before: Option<(Source, Chosen)>,
    stats: SourceStats,
    /// The program's context, for `source.switch` events.
    ctx: tracing::Span,
    /// When the source on air was cut to (process time).
    since: u64,
    /// The live feed's placements of the last two seconds.
    placed: PlacementWindow,
    /// The program's format changed and no picture has been asked for since
    /// ([`FrameProvider::reformat`]).
    stepped: bool,
}

/// Frames whose caption data waits at most for the hub to take it (a second's worth and
/// more; the hub takes it every frame period while the feed is on air).
const CC_QUEUE: usize = 256;

/// Frames kept for the frame clock (beyond this the oldest are dropped by the store). The
/// frames of about a second wait here (the timeline mapper's buffer, and what a file or HLS
/// input hands over ahead of time): 80 of a 59.94 Hz input. With 64, such an input's oldest
/// frame, the one about to be shown, was always the one dropped, and its program showed the
/// slate while its source read as live.
const STORE: usize = 192;

fn feed_index(s: Source) -> Option<usize> {
    match s {
        Source::Live => Some(0),
        Source::Standby => Some(1),
        Source::Slate => None,
    }
}

impl LiveProvider {
    /// A provider fed by `live` and `standby` (either may be absent), falling back to `slate`.
    pub fn new(
        live: Option<Receiver<LiveEvent>>,
        standby: Option<Receiver<LiveEvent>>,
        slate: Slate,
        cadence: Cadence,
        times: FallbackTimes,
        stats: SourceStats,
    ) -> Self {
        LiveProvider {
            feeds: [
                live.map(|rx| Feed::new(rx, &cadence, stats.frames.clone())),
                standby.map(|rx| Feed::new(rx, &cadence, stats.frames.clone())),
            ],
            fallback: Fallback::new(
                Ticks27(times.hold as i64),
                Ticks27(times.promote_after as i64),
            ),
            slate,
            cadence,
            before: None,
            stats,
            ctx: tracing::Span::none(),
            since: 0,
            placed: PlacementWindow::default(),
            stepped: false,
        }
    }

    /// Reports its switches in `ctx` (the program's span).
    pub fn with_context(mut self, ctx: tracing::Span) -> Self {
        self.ctx = ctx;
        self
    }

    /// The source and frame to show at display time `t` (`None` frame: the slate).
    fn choose(&mut self, t: u64) -> (Source, Option<(FrameId, Option<u8>)>) {
        let tt = Ticks27(t as i64);
        if !self.stats.polled.load(Ordering::Relaxed) {
            self.stats.polled.store(true, Ordering::Relaxed);
        }
        if std::mem::take(&mut self.stepped) {
            self.fallback.resume(tt);
        }
        // (a role a reload rewired while on air is parked until the chain has left it)
        let on = self.stats.source.get();
        let mut parked = [false; 2];
        for (r, p) in parked.iter_mut().enumerate() {
            let flag = &self.stats.rewired[r];
            let flagged = flag.load(Ordering::Relaxed);
            *p = flagged && on == r as u64 + 1;
            if flagged && !*p {
                flag.store(false, Ordering::Relaxed);
            }
            if let Some(f) = self.feeds[r].as_mut() {
                f.parked = *p;
            }
        }
        let picks: [(Selection, Option<u8>); 2] = [0, 1].map(|i| {
            self.feeds[i]
                .as_mut()
                .map_or((Selection::Nothing, None), |f| f.tick(tt))
        });
        let sel = picks.map(|p| p.0);
        // (where a new picture is shown against where the input's map put it: the cadence
        // places it on a display unit near there)
        if let (Some(f), Selection::New(id)) = (&self.feeds[0], sel[0])
            && let Some(s) = f.frame(id)
        {
            self.placed
                .add(t, (t as i64).saturating_sub(s.at.0), &self.stats.placement);
        }
        if let Some(f) = &self.feeds[0] {
            self.stats.repeats.set(f.clock.repeats);
            let before = self.stats.drops.get();
            if f.clock.drops > before {
                // A picture of the input that is never shown: one now and then is an input
                // that runs faster than the output (or a session that starts); many are an
                // input in trouble. Either way it is said, not only seen.
                tb_telemetry::Wide::child_of(&self.ctx, "source.dropped")
                    .with("pictures", f.clock.drops - before)
                    .with("total", f.clock.drops)
                    .emit();
            }
            self.stats.drops.set(f.clock.drops);
        }
        let c = self.cadence;
        let k = t.saturating_sub(c.p0) / c.period.max(1);
        // A cut is taken at the first unit of a frame period that starts an output GOP.
        let first_unit =
            t.saturating_sub(c.p0) % c.period.max(1) < c.period / u64::from(c.units.max(1));
        let gop_start =
            first_unit && (k + u64::from(c.phase)).is_multiple_of(u64::from(c.gop.max(1)));
        let mut ok: [bool; 2] =
            [0, 1].map(|i| self.feeds[i].as_mut().is_some_and(|f| f.ok(sel[i])));
        // (the operator's force: the sources above it count as unavailable, so the chain
        // moves down at the next GOP and stays there)
        match Force::of(self.stats.force.get()) {
            Force::Auto => {}
            Force::Standby => ok[0] = false,
            Force::Slate => ok = [false, false],
        }
        for (o, p) in ok.iter_mut().zip(parked) {
            *o &= !p;
        }
        let src = self.fallback.tick(tt, ok[0], ok[1], gop_start);
        let code = match src {
            Source::Live => 1,
            Source::Standby => 2,
            Source::Slate => 3,
        };
        let was = self.stats.source.get();
        if was != code {
            if was != 0 {
                self.stats.switches.inc();
                let name = |c: u64| match c {
                    1 => "live",
                    2 => "standby",
                    _ => "slate",
                };
                // Down the chain is a fault somewhere upstream; back up is recovery.
                let level = if code > was {
                    tracing::Level::WARN
                } else {
                    tracing::Level::INFO
                };
                let ev = tb_telemetry::Wide::child_of(&self.ctx, "source.switch")
                    .with("from", name(was))
                    .with("to", name(code))
                    .with(
                        "held_s",
                        t.saturating_sub(self.since) as f64 / crate::time::HZ as f64,
                    )
                    .with("live.ok", ok[0])
                    .with("standby.ok", ok[1]);
                ev.level(level);
                ev.emit();
            }
            self.since = t;
            self.stats.source.set(code);
        }
        let frame = feed_index(src).and_then(|i| match picks[i] {
            (Selection::New(id) | Selection::Repeat(id), field) => Some((id, field)),
            (Selection::Nothing, _) => None,
        });
        (src, frame)
    }

    /// The picture chosen at display time `t`, with its source (`None`: the slate, or a
    /// frame the store no longer has).
    fn chosen(&mut self, t: u64) -> Option<(Source, Chosen)> {
        let (src, id) = self.choose(t);
        let (id, field) = id?;
        let k = feed_index(src)?;
        let pic = self.feeds[k]
            .as_ref()?
            .frame(id)
            .map(|f| Arc::clone(&f.pic))?;
        Some((
            src,
            Chosen {
                idx: index(k, id.0),
                pic,
                field,
            },
        ))
    }
}

/// A frame's index as the hub sees it, with the feed in it: frames of the live and the standby
/// input never count as the same one.
fn index(feed: usize, id: u64) -> i64 {
    ((feed as i64) << 48) | (id as i64 & ((1 << 48) - 1))
}

/// The frame rate selection goes by when a picture's bitstream gives none: a second of frames
/// is too many to guess from, so the output's own (selection then takes one picture a frame).
fn rate_of(pic: &DevicePicture, cadence: &Cadence) -> f64 {
    match pic.rate {
        Some((n, d)) if n > 0 && d > 0 => f64::from(n) / f64::from(d),
        _ => crate::time::HZ as f64 / cadence.period.max(1) as f64,
    }
}

impl FrameProvider for LiveProvider {
    fn on_slate(&self) -> bool {
        self.stats.source.get() == 3
    }

    fn cues(&self) -> Option<crate::subtitles::CueInbox> {
        Some(self.stats.cues.clone())
    }

    fn retitle(&mut self, text: &str) {
        self.slate = self.slate.retitled(text);
    }

    fn reformat(&mut self, w: u32, h: u32, cadence: Cadence) {
        // The frame clock starts over on the new format's unit, with the frames it had still
        // to show: the new session starts after a gap that may be shorter than they cover.
        // (Until 2026-12-03 they were dropped. A session that began inside their time then
        // had no picture of the input for its first frames, and with a gap of the chain's
        // `hold` or more the input counted as lost: the slate for 3.5 s after about one
        // step in four, STATUS §1.6m.)
        // (the cadence too: the new format's grid and display units)
        let unit = cadence.period / u64::from(cadence.units.max(1));
        for f in self.feeds.iter_mut().flatten() {
            f.clock = FrameClock::new(Ticks27(unit as i64));
            f.track = cadence_track(&cadence);
            f.grid = (cadence.p0, unit);
            let frames = std::mem::take(&mut f.frames);
            for mut s in frames {
                s.fields = f.place(s.id, s.at.0.max(0) as u64, &s.pic);
                f.frames.push_back(s);
            }
        }
        // (and the time in which the hub asks for no picture is not time without the input)
        self.stepped = true;
        self.slate = self.slate.resized(w, h);
        self.cadence = cadence;
        self.before = None;
    }

    fn scene(&mut self, t: u64) -> Scene {
        // One choice per display unit: the two fields of an interlaced program's frame, or
        // the frame of a progressive one.
        let two = self.cadence.units >= 2;
        let first = self.chosen(t);
        let second = if two {
            self.chosen(t + self.cadence.period / 2)
        } else {
            first.clone()
        };
        let Some((src, now)) = second else {
            self.before = None;
            return Scene::Slate;
        };
        // the picture one unit earlier, if it is of the same source
        let earlier = if two { first } else { self.before.take() };
        let prev = earlier.filter(|(s, _)| *s == src).map(|(_, c)| c);
        self.before = Some((src, now.clone()));
        let fps = rate_of(&now.pic, &self.cadence);
        // The captions of the feed on air, of every frame since the last frame period; what
        // the other feed queued meanwhile is of no program.
        let mut cc = Vec::new();
        for (k, feed) in self.feeds.iter_mut().enumerate() {
            let Some(feed) = feed else { continue };
            if feed_index(src) == Some(k) {
                cc.extend(feed.cc.drain(..).map(|(id, bytes)| (index(k, id), bytes)));
            } else {
                feed.cc.clear();
            }
        }
        Scene::Live { now, prev, fps, cc }
    }

    fn slate(&mut self, t: u64, out: &mut [u8], whole: bool) -> bool {
        if whole {
            self.slate.invalidate();
        }
        self.slate.render(t, out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    const P: u64 = 900_900;

    fn picture(n: u8) -> Arc<DevicePicture> {
        let d = crate::surface::tests::nv12(64, 32, 64);
        Arc::new(DevicePicture::from_bytes(&d, vec![n; 64 * 48]).unwrap())
    }

    /// A format step (SPEC §12.1): the program's new session starts after a gap in which the
    /// hub asks for no picture, the input going on all the while. The gap is not the input
    /// failing, whatever its length: the program stays on its input.
    #[test]
    fn a_format_step_is_not_a_lost_input() {
        for gap in [20u64, 29, 31, 36, 45] {
            let (tx, rx) = channel();
            let cad = Cadence {
                p0: 0,
                period: P,
                gop: 15,
                phase: 0,
                delay: 27_000_000,
                units: 1,
            };
            let stats = SourceStats::default();
            let mut p = LiveProvider::new(
                Some(rx),
                None,
                Slate::new(64, 32, "T"),
                cad,
                FallbackTimes::default(),
                stats.clone(),
            );
            // (a program the hub has not asked yet takes no pictures: its inputs' decoder
            // threads queue none for it, `SourceStats::polled`; the first choice says so)
            assert!(!stats.polled.load(Ordering::Relaxed));
            let _ = p.scene(0);
            assert!(stats.polled.load(Ordering::Relaxed));
            let step = 300u64;
            for k in 0..600u64 {
                let t = k * P;
                tx.send(LiveEvent::Frame {
                    at: t + 27_000_000,
                    pic: picture((k % 200) as u8 + 20),
                })
                .unwrap();
                if k == step {
                    p.reformat(64, 32, cad);
                }
                // (the frame periods of the switch: the old session has ended, the new one
                // has not begun)
                if (step..step + gap).contains(&k) {
                    continue;
                }
                let scene = p.scene(t);
                if k > step {
                    assert_eq!(
                        stats.source.get(),
                        1,
                        "a gap of {gap} frame periods: the chain left the input at frame {k}"
                    );
                }
                // (the new session's first picture is the input's, not the slate's)
                if k == step + gap {
                    assert!(
                        matches!(scene, Scene::Live { .. }),
                        "a gap of {gap} frame periods: no picture of the input at frame {k}"
                    );
                }
            }
            assert_eq!(stats.switches.get(), 1, "a gap of {gap} frame periods");
        }
    }

    #[test]
    fn slate_then_live_then_slate() {
        let (tx, rx) = channel();
        let cad = Cadence {
            p0: 0,
            period: P,
            gop: 15,
            phase: 0,
            delay: 27_000_000,
            units: 1,
        };
        let stats = SourceStats::default();
        let mut p = LiveProvider::new(
            Some(rx),
            None,
            Slate::new(64, 32, "T"),
            cad,
            FallbackTimes::default(),
            stats.clone(),
        );
        let mut live_seen = false;
        let mut last: Option<i64> = None;
        // 20 s: input from second 2 to second 10 at 29.97, then nothing.
        for k in 0..600u64 {
            let t = k * P;
            // The hub asks at t − Δ; frames arriving then.
            let now = t.saturating_sub(cad.delay);
            if (60..300).contains(&k) {
                // Mapped one second after arrival, on the presentation timeline.
                let at = now + cad.delay + 27_000_000;
                tx.send(LiveEvent::Frame {
                    at,
                    pic: picture((k % 200) as u8 + 20),
                })
                .unwrap();
            }
            match p.scene(t) {
                Scene::Live { now, prev, fps, .. } => {
                    assert_eq!(stats.source.get(), 1);
                    live_seen = true;
                    assert!((fps - 29.97).abs() < 0.01, "the cadence's rate: {fps}");
                    // the picture before is the one chosen a frame period earlier
                    assert_eq!(prev.map(|c| c.idx), last);
                    assert!(last.is_none_or(|l| now.idx >= l), "frames in order");
                    last = Some(now.idx);
                }
                Scene::Slate => last = None,
            }
        }
        assert!(live_seen, "live was promoted");
        // Back on the slate after the input stopped (hold + one GOP).
        assert_eq!(stats.source.get(), 3);
        assert!(stats.switches.get() >= 2);
    }

    /// The operator's force (`POST /api/program/<id>/source`): a program on its live input
    /// goes to the slate within `hold` and a GOP of `force=slate` and stays there while the
    /// input still delivers; back to `auto`, live returns once it has delivered for
    /// `promote_after`.
    #[test]
    fn a_forced_program_leaves_its_live_input_and_comes_back() {
        let (tx, rx) = channel();
        let cad = Cadence {
            p0: 0,
            period: P,
            gop: 15,
            phase: 0,
            delay: 27_000_000,
            units: 1,
        };
        let stats = SourceStats::default();
        let mut p = LiveProvider::new(
            Some(rx),
            None,
            Slate::new(64, 32, "T"),
            cad,
            FallbackTimes::default(),
            stats.clone(),
        );
        let mut seen: Vec<(u64, u64)> = Vec::new();
        for k in 0..900u64 {
            let t = k * P;
            let now = t.saturating_sub(cad.delay);
            let at = now + cad.delay + 27_000_000;
            tx.send(LiveEvent::Frame {
                at,
                pic: picture((k % 200) as u8 + 20),
            })
            .unwrap();
            if k == 300 {
                stats.force.set(Force::Slate.code());
            }
            if k == 600 {
                stats.force.set(Force::Auto.code());
            }
            let _ = p.scene(t);
            if seen.last().is_none_or(|l| l.1 != stats.source.get()) {
                seen.push((k, stats.source.get()));
            }
        }
        let codes: Vec<u64> = seen.iter().map(|s| s.1).collect();
        assert_eq!(codes, vec![3, 1, 3, 1], "{seen:?}");
        // the slate within hold (1 s) and a GOP (0.5 s) of the force; live back within
        // promote_after (3 s) and a GOP of auto
        assert!(seen[2].0 > 300 && seen[2].0 <= 300 + 46, "{seen:?}");
        assert!(seen[3].0 > 600 && seen[3].0 <= 600 + 106, "{seen:?}");
    }

    /// A reload gives the live role another input (SPEC §9.5, §13.4): the program keeps
    /// its old input's pictures (none of the new input's) until the chain has moved down,
    /// within `hold` and a GOP, shows the slate, and comes back up on the new input once it
    /// has delivered for `promote_after`.
    #[test]
    fn a_rewired_input_goes_down_the_chain_and_comes_back() {
        let (tx, rx) = channel();
        let cad = Cadence {
            p0: 0,
            period: P,
            gop: 15,
            phase: 0,
            delay: 27_000_000,
            units: 1,
        };
        let stats = SourceStats::default();
        let mut p = LiveProvider::new(
            Some(rx),
            None,
            Slate::new(64, 32, "T"),
            cad,
            FallbackTimes::default(),
            stats.clone(),
        );
        let mut on: Vec<(u64, u64, Option<u8>)> = Vec::new();
        for k in 0..900u64 {
            let t = k * P;
            let now = t.saturating_sub(cad.delay);
            let at = now + cad.delay + 27_000_000;
            // the old input (pictures of 1) until 300, the new one (2) from 300
            if k == 300 {
                stats.rewired[0].store(true, Ordering::Relaxed);
            }
            let n = if k < 300 { 1 } else { 2 };
            tx.send(LiveEvent::Frame {
                at,
                pic: picture(n),
            })
            .unwrap();
            let shown = match p.scene(t) {
                Scene::Live { now, .. } => now.pic.host_bytes().and_then(|b| b.first().copied()),
                Scene::Slate => None,
            };
            on.push((k, stats.source.get(), shown));
        }
        // live on the old input up to the move down, which is within hold and a GOP
        let down = on
            .iter()
            .position(|(k, s, _)| *k > 300 && *s == 3)
            .expect("the chain moved down");
        assert!(down <= 300 + 46, "{down}");
        assert!(
            on[..down].iter().all(|(_, _, pic)| *pic != Some(2)),
            "a picture of the new input was shown before the chain moved down"
        );
        // back up on the new input after promote_after and a GOP, showing it
        let up = on[down..]
            .iter()
            .position(|(_, s, _)| *s == 1)
            .map(|i| i + down)
            .expect("the new input came up");
        assert!(up <= down + 90 + 16, "{down} {up}");
        assert_eq!(on[up].2, Some(2));
        assert!(!stats.rewired[0].load(Ordering::Relaxed));
    }

    /// An input whose video passes through with its decoder idle stays the program's
    /// picture with its last frame for as long as it is idle (here 8 s, far beyond `hold`);
    /// fed again, it must bring pictures as any input, and without them the program goes to
    /// the slate after `hold`.
    #[test]
    fn an_idle_decoder_of_a_passing_input_is_no_lost_input() {
        let (tx, rx) = channel();
        let cad = Cadence {
            p0: 0,
            period: P,
            gop: 15,
            phase: 0,
            delay: 27_000_000,
            units: 1,
        };
        let stats = SourceStats::default();
        let mut p = LiveProvider::new(
            Some(rx),
            None,
            Slate::new(64, 32, "T"),
            cad,
            FallbackTimes::default(),
            stats.clone(),
        );
        let mut on = Vec::new();
        // pictures from 2 s to 8 s, idle from 8 s to 16 s, fed again from 16 s with nothing
        for k in 0..720u64 {
            let t = k * P;
            let now = t.saturating_sub(cad.delay);
            if (60..240).contains(&k) {
                let at = now + cad.delay + 27_000_000;
                tx.send(LiveEvent::Frame {
                    at,
                    pic: picture((k % 200) as u8 + 20),
                })
                .unwrap();
            }
            if k == 240 {
                tx.send(LiveEvent::Paused(true)).unwrap();
            }
            if k == 480 {
                tx.send(LiveEvent::Paused(false)).unwrap();
            }
            let _ = p.scene(t);
            on.push(stats.source.get());
        }
        // live through the idle time (the last picture is at about 9 s)
        assert!(on[260..480].iter().all(|&s| s == 1), "{:?}", &on[260..480]);
        // after it: the slate, once `hold` and a GOP have passed
        assert_eq!(on[480], 1);
        assert_eq!(*on.last().unwrap(), 3);
        let down = on.iter().rposition(|&s| s == 1).unwrap();
        assert!(down < 480 + 60, "{down}");
    }

    /// An input whose decoder is given key frames only (two seconds apart here) stays on the
    /// air with the picture it has; the same pictures without that word are an input that
    /// keeps going away, and the slate is shown. An input that ends is gone either way.
    #[test]
    fn an_input_at_key_frames_only_is_not_an_input_that_is_gone() {
        let run = |told: bool| {
            let (tx, rx) = channel();
            let cad = Cadence {
                p0: 0,
                period: P,
                gop: 15,
                phase: 0,
                delay: 0,
                units: 1,
            };
            let stats = SourceStats::default();
            let mut p = LiveProvider::new(
                Some(rx),
                None,
                Slate::new(64, 32, "T"),
                cad,
                FallbackTimes::default(),
                stats.clone(),
            );
            let frame = |k: u64| LiveEvent::Frame {
                at: k * P + 27_000_000,
                pic: picture(1),
            };
            let mut on_slate = 0;
            // 10 s of every picture, 20 s of one in sixty, 10 s of every picture, then the
            // input ends
            for k in 0..1500u64 {
                if k == 300 && told {
                    tx.send(LiveEvent::Sparse(true)).unwrap();
                }
                if k == 900 && told {
                    tx.send(LiveEvent::Sparse(false)).unwrap();
                }
                if k == 1200 {
                    tx.send(LiveEvent::Closed).unwrap();
                }
                if k < 300 || (300..900).contains(&k) && k % 60 == 0 || (900..1200).contains(&k) {
                    tx.send(frame(k)).unwrap();
                }
                p.scene(k * P);
                // (from the fifth second: the input has been promoted)
                if (150..1200).contains(&k) && stats.source.get() == 3 {
                    on_slate += 1;
                }
            }
            (on_slate, stats.source.get())
        };
        assert_eq!(run(true), (0, 3));
        let (on_slate, at_end) = run(false);
        assert!(on_slate > 300, "{on_slate}");
        assert_eq!(at_end, 3);
    }

    /// SPEC §9.5 and §10.7: an input at key frames only stays on the air with the picture it
    /// has, but only while it is there. When it stops altogether, its program moves to its
    /// standby within `hold` and a GOP of the input's last picture, as for any input. Here
    /// the decoder thread's words as they come for a UDP input whose sender stops while it is
    /// given key frames only: the pictures end, the thread says the input is away once it
    /// has sent nothing for `live::AWAY` (0.6 s), and the session's end (`Closed`) follows
    /// after the transport's idle timeout (5 s) and the packet hold (0.6 s). (Seen on bagel,
    /// 2026-12-06, before `Away`: a relay stopped under load; its program stayed on the
    /// frozen picture for 7 s before it moved down.)
    #[test]
    fn an_input_at_key_frames_only_that_stops_gives_way_within_hold() {
        let (live_tx, live_rx) = channel();
        let (standby_tx, standby_rx) = channel();
        let cad = Cadence {
            p0: 0,
            period: P,
            gop: 15,
            phase: 0,
            delay: 0,
            units: 1,
        };
        let stats = SourceStats::default();
        let mut p = LiveProvider::new(
            Some(live_rx),
            Some(standby_rx),
            Slate::new(64, 32, "T"),
            cad,
            FallbackTimes::default(),
            stats.clone(),
        );
        // pictures are shown a second after they come (the map's depth)
        let frame = |k: u64, n: u8| LiveEvent::Frame {
            at: k * P + 27_000_000,
            pic: picture(n),
        };
        // the input stops at frame period 600: away 0.6 s later, the session's end 5.6 s later
        let stop = 600u64;
        let away = stop + 18;
        let closed = stop + 168;
        let mut on = Vec::new();
        for k in 0..1200u64 {
            // every picture for 10 s, then key frames only, 2 s apart
            if k == 300 {
                live_tx.send(LiveEvent::Sparse(true)).unwrap();
            }
            if k < 300 || (300..stop).contains(&k) && k % 60 == 0 {
                live_tx.send(frame(k, 1)).unwrap();
            }
            if k == away {
                live_tx.send(LiveEvent::Away).unwrap();
            }
            if k == closed {
                live_tx.send(LiveEvent::Closed).unwrap();
            }
            standby_tx.send(frame(k, 2)).unwrap();
            p.scene(k * P);
            on.push(stats.source.get());
        }
        // on its live input through the key frames
        assert!(on[150..stop as usize].iter().all(|&s| s == 1));
        // then the standby, never the slate: within the map's second, `hold` and a GOP
        let down = (stop as usize..on.len())
            .find(|&k| on[k] != 1)
            .expect("the program left its input");
        assert_eq!(on[down], 2, "the standby delivers");
        assert!(
            down <= stop as usize + 30 + 30 + 15,
            "on the input that stopped until frame period {down} (it stopped at {stop})"
        );
    }

    /// An interlaced program's frame has a choice per field: of a 59.94 Hz input, two
    /// pictures one after the other.
    #[test]
    fn an_interlaced_program_gets_a_picture_per_field() {
        let (tx, rx) = channel();
        let cad = Cadence {
            p0: 0,
            period: P,
            gop: 15,
            phase: 0,
            delay: 0,
            units: 2,
        };
        let mut p = LiveProvider::new(
            Some(rx),
            None,
            Slate::new(64, 32, "T"),
            cad,
            FallbackTimes {
                hold: 27_000_000,
                promote_after: 0,
            },
            SourceStats::default(),
        );
        let mut pairs = 0;
        for k in 0..400u64 {
            // two pictures per frame period, each due at its field's time a second on
            for f in 0..2 {
                tx.send(LiveEvent::Frame {
                    at: k * P + f * P / 2 + 27_000_000,
                    pic: picture(1),
                })
                .unwrap();
            }
            if let Scene::Live { now, prev, .. } = p.scene(k * P) {
                let prev = prev.expect("the first field's picture");
                assert_eq!(now.idx, prev.idx + 1, "frame period {k}");
                pairs += 1;
            }
        }
        assert!(pairs > 300, "{pairs}");
    }

    /// A picture of a source that says its rate and scan.
    fn rated(rate: (u32, u32), interlaced: bool) -> Arc<DevicePicture> {
        let d = crate::surface::tests::nv12(64, 32, 64);
        let mut p = DevicePicture::from_bytes(&d, vec![1; 64 * 48]).unwrap();
        p.rate = Some(rate);
        p.interlaced = interlaced;
        p.top_field_first = interlaced;
        Arc::new(p)
    }

    /// The (picture, field) each display unit of an interlaced program shows over `periods`
    /// frame periods, of an input whose frame `k` is due at `at(k)`.
    fn units_shown(
        pic: &Arc<DevicePicture>,
        periods: u64,
        at: impl Fn(u64) -> u64,
    ) -> Vec<(i64, Option<u8>)> {
        let (tx, rx) = channel();
        let cad = Cadence {
            p0: 0,
            period: P,
            gop: 15,
            phase: 0,
            delay: 0,
            units: 2,
        };
        let mut p = LiveProvider::new(
            Some(rx),
            None,
            Slate::new(64, 32, "T"),
            cad,
            FallbackTimes {
                hold: 27_000_000,
                promote_after: 0,
            },
            SourceStats::default(),
        );
        let mut next = 0;
        let mut out = Vec::new();
        for k in 0..periods {
            // (frames up to a second ahead, as the mapper's buffer has them)
            while at(next) < k * P + 27_000_000 {
                tx.send(LiveEvent::Frame {
                    at: at(next),
                    pic: Arc::clone(pic),
                })
                .unwrap();
                next += 1;
            }
            if let Scene::Live { now, prev, .. } = p.scene(k * P) {
                let prev = prev.unwrap_or_else(|| now.clone());
                out.push((prev.idx, prev.field));
                out.push((now.idx, now.field));
            }
        }
        out
    }

    /// Run lengths of what the units show.
    fn runs<T: PartialEq + Copy>(v: &[T]) -> Vec<(T, usize)> {
        let mut r: Vec<(T, usize)> = Vec::new();
        for &x in v {
            match r.last_mut() {
                Some((y, n)) if *y == x => *n += 1,
                _ => r.push((x, 1)),
            }
        }
        r
    }

    /// A 25 frames/s input on a 29.97 Hz interlaced program (SPEC §5.4, "Frame-rate
    /// conversion"): each picture is shown for two or three fields, in order, none left out
    /// (2400 fields every 1001 pictures). Until the cadence engine, a program chose its
    /// picture per frame period and showed one picture in five for two frame periods.
    #[test]
    fn a_25p_input_is_shown_for_two_and_three_fields() {
        let shown = units_shown(&rated((25, 1), false), 1500, |k| 13_500_000 + k * 1_080_000);
        let r = runs(&shown);
        let body = &r[1..r.len() - 1];
        assert!(body.len() > 1000, "{}", body.len());
        for w in body.windows(2) {
            assert_eq!(w[1].0.0, w[0].0.0 + 1, "the next picture, none left out");
        }
        assert!(
            body.iter().all(|(_, n)| *n == 2 || *n == 3),
            "2 or 3 fields each"
        );
        let fields: usize = body[..1001].iter().map(|(_, n)| n).sum();
        assert!(
            (2399..=2401).contains(&fields),
            "{fields} fields for 1001 pictures"
        );
    }

    /// A 25 Hz interlaced input (50 fields a second) is taken field by field: each of its
    /// fields is shown on one or two fields of the program, in order. Until the cadence
    /// engine the program showed its frames whole, one frame in five again: its two fields
    /// again after the next, a step back in time five times a second.
    #[test]
    fn a_50i_input_is_shown_field_by_field() {
        let shown = units_shown(&rated((25, 1), true), 1500, |k| 13_500_000 + k * 1_080_000);
        let r = runs(&shown);
        let body = &r[1..r.len() - 1];
        assert!(body.len() > 2000, "{}", body.len());
        for ((idx, field), n) in body {
            assert!(field.is_some(), "a field of picture {idx}");
            assert!(
                *n == 1 || *n == 2,
                "picture {idx} field {field:?}: {n} units"
            );
        }
        let order = |x: &(i64, Option<u8>)| 2 * x.0 + i64::from(x.1.unwrap_or(0));
        for w in body.windows(2) {
            assert_eq!(order(&w[1].0), order(&w[0].0) + 1, "the next field");
        }
    }
}
