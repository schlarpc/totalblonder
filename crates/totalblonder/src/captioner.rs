//! The captions the server makes for a program (GUIDE "Captions"): its caption services, each
//! from a text subtitle track of its live input, laid out and scheduled by `tb_captions` into
//! the `cc_data()` of its pictures ([`Subtitles`]).
//!
//! **The tracks.** A live input's text subtitle tracks are its subtitle files
//! (`[[input.file]] subtitles`, in their order), then those inside it (Matroska and MP4 text
//! tracks, which the input's decoder thread reads: `crate::subtitles`). Each of the program's
//! services takes one ([`crate::config::resolve`]). A subtitle file is read here, whole, when
//! the captioner is made; a track inside the input comes cue by cue through the program's
//! [`CueInbox`].
//!
//! **The clock.** A subtitle file's times and a track's are the live input's own: a cue at
//! 10 s is shown with the picture 10 s after the first one of the input's run
//! ([`crate::surface::MediaAt`]), so the text stays with the pictures it was written for when
//! the input starts late, stalls, or is a file that plays from its start again. Nothing is
//! shown over the standby input or the slate. The captioner's own clock is the program's grid
//! of field periods ([`crate::captions::Picture::field`]), not a count of the pictures it is
//! given: pictures of the stream it is not given (an encoder switch's gap, where the outgoing
//! encoder shows its last picture again) move it on as they move the pictures on, so it never
//! falls behind the input across a switch and has no cause to set itself anew there, which
//! would clear the screen.
//!
//! **What it sends** ([`Plan`]): the services whose tracks the input has now, each on its own
//! CEA-608 channel and CEA-708 service ([`track_of`]); or, where the one service takes a
//! subtitle file of caption bytes (SCC, MCC), those bytes as they are, on whatever channels
//! and services they carry. The caption feed (`crate::captions`) announces what a plan sends
//! before it starts it ([`Subtitles::start`]), and starts anew when the plan changes.

use std::path::PathBuf;

use tb_captions::schedule::{Aspect, CaptionerCfg, Cea708Track, Presentation, Track};
use tb_captions::switch::{Sent, Services};
use tb_subtitles::cue::{Cue, Millis};

use crate::config::{ProgramPlan, SubtitlePick};
use crate::subtitles::{CueInbox, Wish};

/// The most caption services a program makes: CEA-708's standard services, 1 to 6
/// (CTA-708-E §6.1: "6 Standard services (Service #1 through Service #6)"; services 7 to 63
/// need the extended service block header, §6.2.2, and are not in receivers' menus).
pub const MAX_SERVICES: usize = 6;

/// The caption track of a program's service `i` (from 0), pop-on, its CEA-708 windows on
/// `aspect`'s grid:
/// - service 1: CEA-608 CC1 and CEA-708 service 1, CTA-708-E §6.1's "Primary Caption
///   Service";
/// - service 2: CC3 and service 2, the "Secondary Language Service" (§6.1); CC3 is CTA-608-E
///   §4.1's "Secondary Synchronous Caption Service ... usually used for second language
///   captions", on field 2, so that each language has a field's whole 960 bit/s (CTA-708-E
///   §4.1: one pair per field a frame); CC2 and CC4 are "Special Non-Synchronous Use
///   Captions" (CTA-608-E Table 1) and share their field with CC1 and CC3;
/// - services 3 to 6: CEA-708 alone. CEA-608 has no other synchronous caption channel.
pub fn track_of(i: usize, aspect: Aspect) -> Option<Track> {
    let mut t = match i {
        0 => Track::primary(Presentation::PopOn),
        1 => Track::secondary(Presentation::PopOn),
        2..MAX_SERVICES => {
            let mut t = Track::primary(Presentation::PopOn);
            t.cea608 = None;
            t.cea708 = Some(Cea708Track {
                service: tb_captions::cea708::ServiceNumber::new(i as u8 + 1)?,
                presentation: Presentation::PopOn,
                aspect,
            });
            t
        }
        _ => return None,
    };
    if let Some(c) = t.cea708.as_mut() {
        c.aspect = aspect;
    }
    Some(t)
}

/// What service `i` (from 0) sends ([`track_of`]): its CEA-608 field and data channel, and
/// its CEA-708 service.
pub fn sent_of(i: usize) -> Sent {
    use tb_captions::cea608::Field;
    let services = Services::NONE.with_dtvcc(i as u8 + 1);
    match i {
        0 => Sent {
            services: services.with_608(Field::One),
            channels: [1, 0],
        },
        1 => Sent {
            services: services.with_608(Field::Two),
            channels: [0, 1],
        },
        _ => Sent {
            services,
            channels: [0, 0],
        },
    }
}

/// Where a service's text comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// The input's subtitle file of this index.
    File(usize),
    /// The input's own text subtitle track of this index (among its text tracks).
    Track(usize),
}

/// What the captioner sends: the services that have a track, with their origins; or a
/// subtitle file of caption bytes as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    /// (service index, origin), by service.
    pub services: Vec<(usize, Origin)>,
    /// The subtitle file of caption bytes the program's one service takes.
    pub bytes: Option<usize>,
}

impl Plan {
    /// Nothing to send.
    pub fn is_empty(&self) -> bool {
        self.services.is_empty() && self.bytes.is_none()
    }
}

/// A subtitle file as read.
enum Text {
    /// SubRip, WebVTT or ASS/SSA: its cues, in time order.
    Cues(Vec<Cue>),
    /// SCC or MCC: its items in time order, and what they send.
    Bytes {
        items: Vec<(Millis, tb_captions::bytes::Item)>,
        has_608: [bool; 2],
        has_dtvcc: bool,
        sent: Sent,
    },
    /// Not read (logged).
    Unread,
}

/// One subtitle file of the live input.
struct SubFile {
    path: PathBuf,
    language: Option<[u8; 3]>,
    text: Text,
}

/// Cues of a track held for the captioner at most (beyond them the oldest go).
const TRACK_PENDING_MAX: usize = 4096;

/// A program's captions from text subtitle tracks of its live input (the module
/// documentation).
pub struct Subtitles {
    /// The program's services, in order: what track each takes.
    services: Vec<SubtitlePick>,
    /// The live input's subtitle files.
    files: Vec<SubFile>,
    /// What it sends now.
    plan: Plan,
    cfg: CaptionerCfg,
    capt: tb_captions::Captioner,
    /// The frame is 16:9 (the CEA-708 grid).
    wide: bool,
    /// The run of the live input the captioner is on.
    run: Option<u32>,
    /// The time on the cues' clock of the captioner's first picture, ms.
    base: i64,
    /// The program's service id, for the log.
    service: String,
    /// For each service of the plan from a subtitle file: its cues before this index are
    /// with the captioner (or over).
    fed: Vec<usize>,
    /// The caption bytes before this index are with the captioner (or past).
    raw_fed: usize,
    /// The field period of the program's grid the captioner's next picture is at (none: a
    /// new captioner, at the next picture it is given).
    next: Option<u64>,
    /// The program's pictures since the last one given were not the server's
    /// ([`Subtitles::passed`]).
    foreign: bool,
    /// Where the input's decoder thread leaves the cues of its own tracks, and the generation
    /// of this captioner's wish there.
    inbox: Option<(CueInbox, u64)>,
    /// Cues of the input's own tracks taken, with their service and run, in arrival order.
    pending: Vec<(u8, u32, Cue)>,
    /// Cues of the input's own tracks given to the captioner that it may still show (their
    /// end is after its time), as `pending`: given again to a captioner that replaces it
    /// ([`Subtitles::restart`]), as a subtitle file's are.
    given: Vec<(u8, u32, Cue)>,
}

impl Drop for Subtitles {
    fn drop(&mut self) {
        // (the decoder thread stops reading the tracks, unless a captioner after this one
        // wants them)
        if let Some((i, g)) = &self.inbox {
            i.release(*g);
        }
    }
}

impl Subtitles {
    /// How far the captioner's time may be from the picture's before it is set again, ms: more
    /// than the frames a frame clock repeats or drops, less than a viewer would notice.
    const SLACK_MS: i64 = 250;

    /// How far ahead of the captioner's time cues are given to it, ms: more than the 15 s a
    /// caption may be sent before it appears.
    const AHEAD_MS: i64 = 20_000;

    fn new(
        service: String,
        services: Vec<SubtitlePick>,
        files: Vec<SubFile>,
        rate: tb_captions::FieldRate,
        wide: bool,
    ) -> Option<Self> {
        let mut cfg = CaptionerCfg::new(Vec::new());
        cfg.rate = rate;
        Some(Subtitles {
            capt: tb_captions::Captioner::new(cfg.clone()).ok()?,
            cfg,
            services,
            files,
            plan: Plan::default(),
            wide,
            run: None,
            base: 0,
            service,
            fed: Vec::new(),
            raw_fed: 0,
            next: None,
            foreign: false,
            inbox: None,
            pending: Vec::new(),
            given: Vec::new(),
        })
    }

    /// What it would send now: each service on the track it takes of the live input's
    /// (its subtitle files, then its own); none until the input has said which tracks it has.
    pub fn planned(&self) -> Option<Plan> {
        let (inbox, _) = self.inbox.as_ref()?;
        let own = inbox.tracks()?;
        let nf = self.files.len();
        let tracks: Vec<Option<[u8; 3]>> =
            self.files.iter().map(|f| f.language).chain(own).collect();
        let mut plan = Plan::default();
        for (i, r) in crate::config::resolve(&self.services, &tracks)
            .into_iter()
            .enumerate()
        {
            let Some((k, _)) = r else { continue };
            if k >= nf {
                plan.services.push((i, Origin::Track(k - nf)));
                continue;
            }
            match self.files[k].text {
                Text::Cues(_) => plan.services.push((i, Origin::File(k))),
                // (caption bytes carry their own channels and services: the program's one
                // service only, `config::load` refuses the rest)
                Text::Bytes { .. } if self.services.len() == 1 => plan.bytes = Some(k),
                Text::Bytes { .. } | Text::Unread => {}
            }
        }
        Some(plan)
    }

    /// What `plan` sends: its services and CEA-608 data channels.
    pub fn sent_by(&self, plan: &Plan) -> Sent {
        if let Some(Text::Bytes { sent, .. }) = plan.bytes.map(|k| &self.files[k].text) {
            return *sent;
        }
        plan.services
            .iter()
            .fold(Sent::default(), |a, (i, _)| a.union(sent_of(*i)))
    }

    /// The plan it sends now ([`Subtitles::start`]).
    pub fn in_use(&self) -> &Plan {
        &self.plan
    }

    /// What it sends now: its caption services and CEA-608 data channels.
    pub fn sent(&self) -> Sent {
        self.sent_by(&self.plan)
    }

    /// Sends `plan` from the next picture, as from a change of source (`crate::captions`):
    /// its own erase first, then the cues from the time it is at.
    pub fn start(&mut self, plan: Plan) {
        if plan != self.plan {
            for (i, o) in &plan.services {
                let from = match o {
                    Origin::File(k) => self.files[*k].path.display().to_string(),
                    Origin::Track(k) => format!("the input's text subtitle track {}", k + 1),
                };
                tracing::info!(
                    program = self.service,
                    service = i + 1,
                    "captions from {from}"
                );
            }
            if let Some(k) = plan.bytes {
                tracing::info!(
                    program = self.service,
                    path = %self.files[k].path.display(),
                    "caption bytes sent as they are"
                );
            }
        }
        self.plan = plan;
        self.configure();
        let at = self
            .run
            .is_some()
            .then(|| self.base + self.capt.position().0);
        self.restart(at, false);
    }

    /// The program's video passes its input's own stream (with its captions) until the next
    /// picture given: those pictures are not a gap of this captioner's, and what a receiver
    /// shows after them is not its own. It starts anew at the next picture, with its erase,
    /// as at a new run of the input.
    pub fn passed(&mut self) {
        self.next = None;
        self.foreign = true;
    }

    /// The captioner's tracks for the plan, on the grid of the frame's aspect.
    fn configure(&mut self) {
        let aspect = if self.wide {
            Aspect::Wide
        } else {
            Aspect::Standard
        };
        let tracks = match self.plan.bytes.map(|k| &self.files[k].text) {
            Some(Text::Bytes {
                has_608, has_dtvcc, ..
            }) => {
                let mut v = vec![Track::primary(Presentation::PopOn)];
                if has_608[1] {
                    v.push(Track::secondary(Presentation::PopOn));
                }
                for t in &mut v {
                    // (no CEA-708 in the file: the captioner sends none, not even its erasures)
                    if !has_dtvcc {
                        t.cea708 = None;
                    }
                    if let Some(c) = t.cea708.as_mut() {
                        c.aspect = aspect;
                    }
                }
                v
            }
            _ => self
                .plan
                .services
                .iter()
                .filter_map(|(i, _)| track_of(*i, aspect))
                .collect(),
        };
        self.cfg.tracks = tracks;
    }

    /// The `cc_data()` of the next picture, which shows the input's picture at `media` (none:
    /// the slate or the standby input) from field period `at` of the program's grid
    /// ([`crate::captions::Picture::field`]) for `fields` field periods, in a frame that is
    /// 16:9 when `wide` (else 4:3).
    pub fn picture(
        &mut self,
        media: Option<crate::surface::MediaAt>,
        at: u64,
        fields: u8,
        top_first: Option<bool>,
        wide: bool,
        out: &mut Vec<u8>,
    ) {
        // The field periods since its last picture that it was not given (an encoder switch's
        // gap): its clock goes on by them, what was due in them goes from this picture on,
        // and what is on the screen stays.
        if let Some(n) = self.next
            && at > n
        {
            self.capt.skip(at - n);
        }
        // A captioner starts on a CEA-608 field 1. Where the pictures do not say which field
        // is first (progressive), field 1 is every other field period from the program's
        // first: a new captioner waits for one, so the fields keep their turns.
        let on_field_1 = top_first.is_some() || at.is_multiple_of(2);
        // CEA-708 places windows on the grid of the display's aspect, 210 columns at 16:9 and
        // 160 at 4:3 (CTA-708-E §8.2, §8.4.5). A 480-line program's frame changes aspect with
        // its input (SPEC §8.2 "The display aspect"), in a new stream: a new captioner on the
        // other grid goes on from the same point of the cues' clock, and from the screen the
        // one before shows (the source is the same: GUIDE §4 clears for a change of source
        // only), its first screen replacing that one without a clear. (Caption bytes from an
        // SCC or MCC file place their own windows: nothing to move.)
        if on_field_1 && wide != self.wide {
            self.wide = wide;
            if self.plan.bytes.is_none() && !self.plan.services.is_empty() {
                tracing::info!(
                    program = self.service,
                    wide,
                    "subtitles: the CEA-708 grid follows the frame's aspect"
                );
                self.configure();
                let at = self
                    .run
                    .is_some()
                    .then(|| self.base + self.capt.position().0);
                self.restart(at, true);
            }
        }
        // (the cues of the input's own tracks that came since)
        self.take_track();
        self.feed();
        match media {
            Some(_) | None if !on_field_1 => {}
            Some(m) => {
                let off = self.base + self.capt.position().0 - m.ms;
                if self.run != Some(m.run) || off.abs() > Self::SLACK_MS || self.foreign {
                    // (said when it starts a run, or when there is text to place; a program
                    // whose input has sent no cue resyncs unheard: the second walkthrough saw
                    // 12 lines a second of it, its offset swinging between -801 and 267 ms on
                    // an RTMP input with no subtitles)
                    let new_run = self.run != Some(m.run) || self.foreign;
                    let text = !self.plan.is_empty();
                    if new_run || text {
                        tracing::info!(
                            program = self.service,
                            run = m.run,
                            at_ms = m.ms,
                            off_ms = off,
                            new_run,
                            "subtitles: set to the input's time"
                        );
                    } else {
                        tracing::debug!(
                            program = self.service,
                            run = m.run,
                            at_ms = m.ms,
                            off_ms = off,
                            "subtitles: set to the input's time"
                        );
                    }
                    self.run = Some(m.run);
                    self.foreign = false;
                    self.restart(Some(m.ms), false);
                }
            }
            None => {
                if self.run.take().is_some() || std::mem::take(&mut self.foreign) {
                    self.restart(None, false);
                }
            }
        }
        self.capt.picture(fields, top_first, out);
        self.next = Some(at + u64::from(fields));
    }

    /// A new captioner whose first picture is at `at` of the cues' clock (none: no cues),
    /// after a clear of what the one before left on the screen; or, when it `follows` that
    /// one (the same cues on other CEA-708 windows), from the screen it shows, which its own
    /// first screen replaces ([`tb_captions::Captioner::follow`]).
    fn restart(&mut self, at: Option<i64>, follows: bool) {
        let Ok(mut c) = tb_captions::Captioner::new(self.cfg.clone()) else {
            return;
        };
        if follows {
            c.follow(&self.capt);
        } else {
            c.erase();
        }
        self.capt = c;
        self.next = None;
        // (the cues of the input's own tracks it may still show, given again)
        let given = std::mem::take(&mut self.given);
        if let Some(t0) = at {
            let back: Vec<_> = given.into_iter().filter(|(_, _, c)| c.end.0 > t0).collect();
            self.pending.splice(0..0, back);
        }
        let cues_of = |files: &[SubFile], o: &Origin| match o {
            Origin::File(k) => match &files[*k].text {
                Text::Cues(c) => c.len(),
                _ => 0,
            },
            Origin::Track(_) => 0,
        };
        match at {
            Some(t0) => {
                self.base = t0;
                self.fed = self
                    .plan
                    .services
                    .iter()
                    .map(|(_, o)| match o {
                        Origin::File(k) => match &self.files[*k].text {
                            Text::Cues(c) => c.partition_point(|c| c.end.0 <= t0),
                            _ => 0,
                        },
                        Origin::Track(_) => 0,
                    })
                    .collect();
                self.raw_fed = match self.plan.bytes.map(|k| &self.files[k].text) {
                    Some(Text::Bytes { items, .. }) => items.partition_point(|(t, _)| t.0 < t0),
                    _ => 0,
                };
                self.feed();
            }
            None => {
                self.base = 0;
                self.fed = self
                    .plan
                    .services
                    .iter()
                    .map(|(_, o)| cues_of(&self.files, o))
                    .collect();
                self.raw_fed = match self.plan.bytes.map(|k| &self.files[k].text) {
                    Some(Text::Bytes { items, .. }) => items.len(),
                    _ => 0,
                };
            }
        }
    }

    /// The captioner takes the input's own text subtitle tracks from `inbox` (its live
    /// provider's, `FrameProvider::cues`), and tells the input's decoder thread there which
    /// it wants. Without an inbox (no live input) it sends nothing.
    pub fn attach(&mut self, inbox: Option<CueInbox>) {
        if let Some((old, g)) = self.inbox.take() {
            old.release(g);
        }
        let wish = Wish {
            services: self.services.clone(),
            files: self.files.iter().map(|f| f.language).collect(),
        };
        self.inbox = inbox.map(|i| {
            let g = i.want(Some(wish));
            (i, g)
        });
    }

    /// Takes the cues of the input's own tracks that came since the last picture.
    fn take_track(&mut self) {
        if let Some((i, _)) = &self.inbox {
            self.pending.extend(i.take());
        }
        if self.pending.len() > TRACK_PENDING_MAX {
            let n = self.pending.len() - TRACK_PENDING_MAX;
            self.pending.drain(..n);
        }
    }

    /// Gives the captioner the cues that start within [`Self::AHEAD_MS`] of its time. A file
    /// has hundreds of cues and this runs between two pictures: placing them all at once,
    /// each time the input starts, made every program of the server late for its tick.
    fn feed(&mut self) {
        let Some(run) = self.run else {
            return;
        };
        let until = self.base + self.capt.position().0 + Self::AHEAD_MS;
        let t0 = self.base;
        let shift = |c: &Cue| {
            let mut c = c.clone();
            c.start = Millis((c.start.0 - t0).max(0));
            c.end = Millis(c.end.0 - t0);
            c
        };
        if let Some(Text::Bytes { items, .. }) = self.plan.bytes.map(|k| &self.files[k].text) {
            // an SCC or MCC file's bytes, as they are
            let n = items[self.raw_fed..].partition_point(|(t, _)| t.0 < until);
            let mut late = 0;
            for (at, item) in &items[self.raw_fed..self.raw_fed + n] {
                late = late.max(give_raw(&mut self.capt, Millis(at.0 - t0), item));
            }
            if late > 0 {
                tracing::debug!(program = self.service, frames = late, "caption bytes late");
            }
            self.raw_fed += n;
            return;
        }
        // (the input's own tracks: cues of the run the captioner is on, older runs' dropped;
        // those over are no longer kept for a captioner after this one)
        self.pending.retain(|(_, r, _)| *r >= run);
        let now = self.base + self.capt.position().0;
        self.given.retain(|(_, r, c)| *r == run && c.end.0 > now);
        for (t, (svc, origin)) in self.plan.services.iter().enumerate() {
            let give: Vec<Cue> = match origin {
                Origin::File(k) => {
                    let Text::Cues(cues) = &self.files[*k].text else {
                        continue;
                    };
                    let from = self.fed.get(t).copied().unwrap_or(cues.len());
                    let n = cues[from..].partition_point(|c| c.start.0 < until);
                    if let Some(f) = self.fed.get_mut(t) {
                        *f += n;
                    }
                    cues[from..from + n].iter().map(shift).collect()
                }
                Origin::Track(_) => {
                    let mut give: Vec<Cue> = Vec::new();
                    let s = *svc as u8;
                    let given = &mut self.given;
                    self.pending.retain(|(v, r, c)| {
                        let now = *v == s && *r == run && c.start.0 < until;
                        if now {
                            give.push(shift(c));
                            given.push((*v, *r, c.clone()));
                        }
                        !now
                    });
                    give.sort_by_key(|c| (c.start, c.end));
                    give
                }
            };
            if give.is_empty() {
                continue;
            }
            let rep = self.capt.add_cues(t, &give);
            for l in &rep.late {
                tracing::debug!(program = self.service, "subtitle cue late: {l:?}");
            }
            for l in &rep.stripped {
                tracing::debug!(
                    program = self.service,
                    "subtitle cue sent without its colors: {l:?}"
                );
            }
        }
    }
}

/// Gives one item of an SCC or MCC file to the captioner at `at` of its clock; how late it
/// went (frames for CEA-608, DTVCC slots for a packet).
fn give_raw(c: &mut tb_captions::Captioner, at: Millis, item: &tb_captions::bytes::Item) -> u64 {
    use tb_captions::bytes::Item;
    use tb_captions::cea608::Field;
    match item {
        Item::Pairs { field, pairs } => {
            let f = if *field == 0 { Field::One } else { Field::Two };
            c.add_608(f, at, pairs)
        }
        Item::Dtvcc(k) => c.add_dtvcc(at, k.clone()) / 9,
    }
}

/// Reads a subtitle file of a program's live input: caption bytes (SCC, MCC) or text
/// (SubRip, WebVTT, ASS/SSA), told by the content. What cannot be carried and what cannot be
/// read is logged.
fn read(f: &crate::config::SubtitleFile) -> SubFile {
    let path = &f.path;
    let text = match std::fs::read_to_string(path) {
        Err(e) => {
            tracing::error!(path = %path.display(), "subtitles: {e}");
            Text::Unread
        }
        Ok(t) => match tb_captions::bytes::parse(&t) {
            Some(b) => {
                for e in &b.errors {
                    tracing::warn!(path = %path.display(), "captions: {e}");
                }
                tracing::info!(
                    path = %path.display(),
                    items = b.items.len(),
                    cea608_field_1 = b.has_608[0],
                    cea608_field_2 = b.has_608[1],
                    cea708 = b.has_dtvcc,
                    "caption bytes loaded"
                );
                let sent = b.sent();
                let mut items = b.items;
                // (film mode: the file's times at its input's speed, as the input's are)
                if let Some(s) = f.speed {
                    for (t, _) in &mut items {
                        *t = Millis(s.stretch(t.0));
                    }
                }
                items.sort_by_key(|(t, _)| *t);
                Text::Bytes {
                    items,
                    has_608: b.has_608,
                    has_dtvcc: b.has_dtvcc,
                    sent,
                }
            }
            None => {
                let parsed = tb_subtitles::parse(&t);
                let d = parsed.dropped;
                if !d.is_empty() {
                    tracing::info!(
                        path = %path.display(),
                        drawings = d.drawings,
                        karaoke = d.karaoke,
                        animations = d.animations,
                        "subtitles: ASS features captions cannot carry were dropped (events \
                         with each)"
                    );
                }
                for e in &parsed.errors {
                    tracing::warn!(path = %path.display(), "subtitles: {e}");
                }
                tracing::info!(path = %path.display(), cues = parsed.cues.len(), "subtitles loaded");
                let mut cues = parsed.cues;
                // (film mode: the file's times at its input's speed, as the input's are)
                if let Some(s) = f.speed {
                    for c in &mut cues {
                        c.start = Millis(s.stretch(c.start.0));
                        c.end = Millis(s.stretch(c.end.0));
                    }
                }
                cues.sort_by_key(|c| (c.start, c.end));
                Text::Cues(cues)
            }
        },
    };
    SubFile {
        path: path.clone(),
        language: f.language,
        text,
    }
}

/// The captioner of program `p`, if it makes captions (`captions.from` `auto` or
/// `input_subtitles`): its services, each on the track it takes of its live input (its
/// subtitle files, read now, and its own tracks, once it is attached to the input:
/// [`Subtitles::attach`]).
pub fn captioner(p: &ProgramPlan) -> Option<Subtitles> {
    if !p.makes_captions() {
        return None;
    }
    let (n, d) = p.format.fps();
    let rate = tb_m2v_syntax::profile::frame_rate_code(n, d)
        .and_then(tb_captions::FieldRate::of_frame_rate_code)?;
    let wide = p.format.aspect() != crate::config::DisplayAspect::FourByThree;
    Subtitles::new(
        p.service.clone(),
        p.caption_services.clone(),
        p.subtitle_files.iter().map(read).collect(),
        rate,
        wide,
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use super::*;
    use crate::surface::MediaAt;

    const ENG: SubtitlePick = SubtitlePick {
        language: *b"eng",
        input_track: None,
    };

    /// A captioner of one service on a subtitle file of `cues`, started.
    fn subs(cues: Vec<Cue>) -> Subtitles {
        let file = SubFile {
            path: PathBuf::from("/t.srt"),
            language: Some(*b"eng"),
            text: Text::Cues(cues),
        };
        started(vec![ENG], vec![file], true)
    }

    /// A captioner of `services` on `files`, attached to an input without tracks of its own,
    /// started on what it plans.
    fn started(services: Vec<SubtitlePick>, files: Vec<SubFile>, wide: bool) -> Subtitles {
        let mut s = Subtitles::new(
            "t".into(),
            services,
            files,
            tb_captions::FieldRate::NTSC,
            wide,
        )
        .unwrap();
        let inbox = CueInbox::default();
        inbox.set_tracks(Vec::new());
        s.attach(Some(inbox));
        let plan = s.planned().unwrap();
        s.start(plan);
        s
    }

    /// Field periods (from the first picture) at which CC1 shows a caption (an EOC pair),
    /// with pictures of `fields` field periods.
    fn shown(
        s: &mut Subtitles,
        fields: u8,
        media: impl Fn(u64) -> Option<MediaAt>,
        pictures: u64,
    ) -> Vec<u64> {
        let mut out = Vec::new();
        let mut at: Vec<u64> = Vec::new();
        for k in 0..pictures {
            out.clear();
            s.picture(
                media(k),
                k * u64::from(fields),
                fields,
                (fields == 2).then_some(true),
                true,
                &mut out,
            );
            // the encoder's check of what it is given
            let (code, per_frame) = if fields == 2 { (4, 2) } else { (7, 1) };
            tb_m2v_syntax::captions::validate_shown(&out, code, fields, per_frame)
                .unwrap_or_else(|e| panic!("picture {k}: {e}"));
            // progressive: the CEA-608 fields take turns, also where a captioner starts anew
            if fields == 1 {
                let ty = tb_captions::ccdata::constructs(&out).next().map(|c| c.ty);
                assert_eq!(ty, Some((k % 2) as u8), "picture {k}");
            }
            for c in tb_captions::ccdata::constructs(&out) {
                if c.valid
                    && c.ty == 0
                    && (c.data[0] & 0x7F, c.data[1] & 0x7F) == (0x14, 0x2F)
                    && at.last().is_none_or(|l| k * u64::from(fields) - l > 4)
                {
                    at.push(k * u64::from(fields));
                }
            }
        }
        at
    }

    /// SPEC §8.2 "The display aspect": with `aspect = "input"` a 480i program's frame is 16:9
    /// while its input is, and CEA-708 places windows on the grid of the display's aspect, 210
    /// columns at 16:9 and 160 at 4:3 (CTA-708-E §8.2, §8.4.5). Here the program was planned
    /// 4:3 (the captioner's grid from the configured format) and its frame is 16:9: a centered
    /// caption must be anchored at the 16:9 grid's center (104), not the 4:3 one's (79).
    #[test]
    fn the_708_grid_follows_the_frame_s_aspect() {
        use tb_captions::cea708::ServiceNumber;
        use tb_captions::cea708::decode::Decoder;
        let cues = vec![Cue::plain(Millis(1000), Millis(3000), &["centered"])];
        let file = SubFile {
            path: PathBuf::from("/t.srt"),
            language: None,
            text: Text::Cues(cues),
        };
        // as `captioner` makes it for a program planned at 480i 4:3
        let mut s = started(vec![ENG], vec![file], false);
        let mut d = Decoder::new(ServiceNumber::PRIMARY);
        let mut out = Vec::new();
        let mut anchors = Vec::new();
        // 2 s of 480i pictures of a 16:9 frame, the input's from its first
        for k in 0..120u64 {
            out.clear();
            let media = Some(MediaAt {
                run: 1,
                ms: (k * 1001 / 30) as i64,
            });
            s.picture(media, 2 * k, 2, Some(true), true, &mut out);
            for c in tb_captions::ccdata::constructs(&out) {
                if matches!(c.ty, 2 | 3) {
                    d.feed(c.valid, c.ty, c.data);
                }
            }
            for (id, rows) in d.svc.screen() {
                if !rows.is_empty()
                    && let Some(w) = d.svc.window(id)
                {
                    anchors.push((w.relative, w.ah));
                }
            }
        }
        assert!(
            !anchors.is_empty(),
            "the caption was never shown on service 1"
        );
        assert!(
            anchors.iter().all(|&a| a == (false, 104)),
            "anchors: {anchors:?}"
        );
    }

    #[test]
    fn cues_follow_the_input_and_start_again_with_it() {
        // a cue every 2 s for 100 s
        let cues: Vec<Cue> = (1..50)
            .map(|n| Cue::plain(Millis(n * 2000), Millis(n * 2000 + 1000), &["text"]))
            .collect();
        for fields in [2u8, 1] {
            // pictures of `fields` field periods of 1001/60 s
            let per = u64::from(fields);
            let ms = |k: u64| (k * per * 1001 / 60) as i64;
            // the input's first picture comes 1 s after the program's; 13 s later it starts
            // again (run 2)
            // (odd numbers of pictures: a progressive program is then on a field 2)
            let (a, b, end) = (60 / per + 1, 840 / per + 1, 1500 / per);
            let media = |k: u64| {
                if k < a {
                    None
                } else if k < b {
                    Some(MediaAt {
                        run: 1,
                        ms: ms(k - a),
                    })
                } else {
                    Some(MediaAt {
                        run: 2,
                        ms: ms(k - b),
                    })
                }
            };
            let mut s = subs(cues.clone());
            let at = shown(&mut s, fields, media, end);
            // the cues at 2, 4, .. 12 s of run 1, and at 2, .. 10 s of run 2
            let fp = |ms: u64| ms * 60 / 1001;
            let want: Vec<u64> = (1..=6)
                .map(|n| a * per + fp(n * 2000))
                .chain((1..=5).map(|n| b * per + fp(n * 2000)))
                .collect();
            assert_eq!(at.len(), want.len(), "{fields}: {at:?} {want:?}");
            for (g, w) in at.iter().zip(&want) {
                assert!(g.abs_diff(*w) <= 4, "{fields}: {at:?} {want:?}");
            }
        }
    }

    /// Pictures the captioner is not given (an encoder switch's gap: the outgoing encoder
    /// shows its last picture again, the input goes on) do not put it behind the input: the
    /// caption on the screen stays through them on CC1 and CEA-708 service 1 (no EDM, no
    /// DeleteWindows: GUIDE §4 clears for a change of source only), and the next comes at its
    /// time on the input's clock.
    #[test]
    fn a_gap_in_the_pictures_keeps_the_caption() {
        use tb_captions::cea608::decode::Decoder as Dec608;
        use tb_captions::cea708::ServiceNumber;
        use tb_captions::cea708::decode::Decoder as Dec708;
        let mut s = subs(vec![
            Cue::plain(Millis(1000), Millis(5000), &["steady"]),
            Cue::plain(Millis(6000), Millis(7000), &["next"]),
        ]);
        let mut d1 = Dec608::new(tb_captions::cea608::Channel::Cc1);
        let mut d7 = Dec708::new(ServiceNumber::PRIMARY);
        let (mut t1, mut t7) = (Vec::new(), Vec::new());
        let push = |v: &mut Vec<(u64, String)>, k: u64, t: String| {
            if v.last().map_or(!t.is_empty(), |(_, l)| *l != t) {
                v.push((k, t));
            }
        };
        let mut out = Vec::new();
        // 8 s of 480i pictures, the input's from the first; pictures 75 to 89 (2.5 to 3 s)
        // not given
        for k in (0..240u64).filter(|k| !(75..90).contains(k)) {
            let media = Some(MediaAt {
                run: 1,
                ms: (k * 1001 / 30) as i64,
            });
            s.picture(media, 2 * k, 2, Some(true), true, &mut out);
            for c in tb_captions::ccdata::constructs(&out) {
                match c.ty {
                    0 if c.valid && d1.feed(c.data) => push(&mut t1, k, d1.text().trim().into()),
                    2 | 3 if d7.feed(c.valid, c.ty, c.data) => {
                        push(&mut t7, k, d7.svc.text().trim().into())
                    }
                    _ => {}
                }
            }
        }
        // (frames: 1 s is 30, within one)
        for (what, seen) in [("CC1", &t1), ("service 1", &t7)] {
            let texts: Vec<&str> = seen.iter().map(|(_, t)| t.as_str()).collect();
            assert_eq!(texts, ["steady", "", "next", ""], "{what}: {seen:?}");
            for ((k, _), want) in seen.iter().zip([30u64, 150, 180, 210]) {
                assert!(k.abs_diff(want) <= 1, "{what}: {seen:?}");
            }
        }
    }

    /// Pictures of a passthrough (the input's own stream, with its own captions:
    /// [`Subtitles::passed`]) are not a gap of the captioner's: after them what a receiver
    /// shows is not its own, so it clears it (GUIDE §4, a change of caption source) and shows
    /// the cue of the input's time again; nothing of what was due during the passthrough is
    /// sent late.
    #[test]
    fn a_passthrough_is_a_change_of_source() {
        use tb_captions::cea608::decode::Decoder as Dec608;
        let mut s = subs(vec![
            Cue::plain(Millis(1000), Millis(2000), &["during"]),
            Cue::plain(Millis(2500), Millis(6000), &["steady"]),
        ]);
        let mut d1 = Dec608::new(tb_captions::cea608::Channel::Cc1);
        let mut t1: Vec<(u64, String)> = Vec::new();
        let mut out = Vec::new();
        let mut edm = 0;
        // 7 s of 480i pictures; a passthrough from 0.5 to 3 s (pictures 15 to 89)
        for k in (0..210u64).filter(|k| !(15..90).contains(k)) {
            if k == 90 {
                s.passed();
            }
            let media = Some(MediaAt {
                run: 1,
                ms: (k * 1001 / 30) as i64,
            });
            s.picture(media, 2 * k, 2, Some(true), true, &mut out);
            for c in tb_captions::ccdata::constructs(&out) {
                if c.ty == 0 && c.valid {
                    edm += usize::from((c.data[0] & 0x7F, c.data[1] & 0x7F) == (0x14, 0x2C));
                    if d1.feed(c.data) {
                        let t: String = d1.text().trim().into();
                        if t1.last().map_or(!t.is_empty(), |(_, l)| *l != t) {
                            t1.push((k, t));
                        }
                    }
                }
            }
        }
        let texts: Vec<&str> = t1.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(texts, ["steady", ""], "{t1:?}");
        // (EDM, twice each: the start's erase, the erase at the first picture after the
        // passthrough, the cue's end)
        assert_eq!(edm, 6, "{t1:?}");
        // shown again with the first picture after it (3 s), its load taking 13 frames
        assert!(t1[0].0 >= 90 && t1[0].0 < 90 + 20, "{t1:?}");
    }

    /// The frame's aspect changes while a cue of the input's own track is shown: the caption
    /// stays on CC1 and moves to the 16:9 grid on service 1 without a break, and goes at its
    /// end (the captioner on the new grid is given the cues the one before was given that are
    /// not over).
    #[test]
    fn an_aspect_change_keeps_a_track_s_caption() {
        use tb_captions::cea608::decode::Decoder as Dec608;
        use tb_captions::cea708::ServiceNumber;
        use tb_captions::cea708::decode::Decoder as Dec708;
        let mut s = Subtitles::new(
            "t".into(),
            vec![ENG],
            Vec::new(),
            tb_captions::FieldRate::NTSC,
            false,
        )
        .unwrap();
        let inbox = CueInbox::default();
        inbox.set_tracks(vec![Some(*b"eng")]);
        s.attach(Some(inbox.clone()));
        let plan = s.planned().unwrap();
        s.start(plan);
        let g = inbox.wanted().1;
        inbox.push(
            g,
            0,
            1,
            Cue::plain(Millis(1000), Millis(4000), &["from the track"]),
        );
        let mut d1 = Dec608::new(tb_captions::cea608::Channel::Cc1);
        let mut d7 = Dec708::new(ServiceNumber::PRIMARY);
        let (mut t1, mut t7) = (Vec::new(), Vec::new());
        let push = |v: &mut Vec<(u64, String)>, k: u64, t: String| {
            if v.last().map_or(!t.is_empty(), |(_, l)| *l != t) {
                v.push((k, t));
            }
        };
        let mut out = Vec::new();
        // 5 s of 480i pictures, 4:3 to 2 s, then 16:9
        for k in 0..150u64 {
            let media = Some(MediaAt {
                run: 1,
                ms: (k * 1001 / 30) as i64,
            });
            s.picture(media, 2 * k, 2, Some(true), k >= 60, &mut out);
            for c in tb_captions::ccdata::constructs(&out) {
                match c.ty {
                    0 if c.valid && d1.feed(c.data) => push(&mut t1, k, d1.text().trim().into()),
                    2 | 3 if d7.feed(c.valid, c.ty, c.data) => {
                        let mut t: String = d7.svc.text().trim().into();
                        for (id, rows) in d7.svc.screen() {
                            if let (false, Some(w)) = (rows.is_empty(), d7.svc.window(id)) {
                                t.push_str(&format!(" @{}", w.ah));
                            }
                        }
                        push(&mut t7, k, t)
                    }
                    _ => {}
                }
            }
        }
        let texts = |v: &[(u64, String)]| v.iter().map(|(_, t)| t.clone()).collect::<Vec<_>>();
        assert_eq!(texts(&t1), ["from the track", ""], "{t1:?}");
        assert_eq!(
            texts(&t7),
            ["from the track @79", "from the track @104", ""],
            "{t7:?}"
        );
        // (frames: 1 s is 30; the end at 4 s)
        assert!(t1[1].0.abs_diff(120) <= 1 && t7[2].0.abs_diff(120) <= 1);
    }

    /// An SCC subtitle file of a file input through the server's captioner: its pairs go as
    /// they are at their time codes on the live input's clock (a pop-on caption at 2 s of the
    /// input, shown again on the input's next run), and the program announces CC1 alone.
    #[test]
    fn an_scc_file_follows_the_input() {
        use tb_captions::cea608::Pair;
        let w = |v: &[(u8, u8)]| {
            v.iter()
                .map(|&(a, b)| {
                    let [x, y] = Pair::new(a, b).bytes();
                    format!("{x:02x}{y:02x}")
                })
                .collect::<Vec<_>>()
                .join(" ")
        };
        let load = w(&[
            (0x14, 0x20),
            (0x14, 0x20),
            (0x14, 0x70),
            (0x14, 0x70),
            (b'H', b'I'),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("show.cap");
        std::fs::write(
            &path,
            format!(
                "Scenarist_SCC V1.0\n\n00:00:01;00\t{load}\n\n00:00:02;00\t{}\n\n\
                 00:00:03;00\t{}\n",
                w(&[(0x14, 0x2F), (0x14, 0x2F)]),
                w(&[(0x14, 0x2C), (0x14, 0x2C)])
            ),
        )
        .unwrap();
        let t = crate::config::tests::plant(
            &format!(
                "[[input.file]]\nid = \"in\"\npath = \"/x.ts\"\n\
                 subtitles = [ {{ path = \"{}\" }} ]\n",
                path.display()
            ),
            &[
                "live_input = \"in\"\nvideo = { format = \"480i\", max_kbps = 4000 }\n\
               audio = [ { language = \"eng\" } ]\n\
               captions = { from = \"input_subtitles\" }",
            ],
            "",
        );
        let plant = crate::config::load(&t).unwrap();
        let p = &plant.carriers[0].programs[0];
        let mut s = captioner(p).unwrap();
        let inbox = CueInbox::default();
        inbox.set_tracks(Vec::new());
        s.attach(Some(inbox));
        let plan = s.planned().unwrap();
        assert_eq!(plan.bytes, Some(0));
        assert_eq!(
            s.sent_by(&plan).services,
            Services::NONE.with_608(tb_captions::cea608::Field::One)
        );
        s.start(plan);
        // run 1 from picture 30, run 2 from picture 200
        let media = |k: u64| match k {
            0..30 => None,
            30..200 => Some(MediaAt {
                run: 1,
                ms: ((k - 30) * 2 * 1001 / 60) as i64,
            }),
            _ => Some(MediaAt {
                run: 2,
                ms: ((k - 200) * 2 * 1001 / 60) as i64,
            }),
        };
        let mut dec = tb_captions::cea608::decode::Decoder::new(tb_captions::cea608::Channel::Cc1);
        let mut out = Vec::new();
        let mut seen = Vec::new();
        for k in 0..320u64 {
            s.picture(media(k), 2 * k, 2, Some(true), true, &mut out);
            tb_m2v_syntax::captions::validate_shown(&out, 4, 2, 2).unwrap();
            for c in tb_captions::ccdata::constructs(&out) {
                if c.valid && c.ty == 0 {
                    dec.feed(c.data);
                }
            }
            let shown = dec.text().trim() == "HI";
            if seen.last().is_none_or(|(_, v)| *v != shown) {
                seen.push((k, shown));
            }
        }
        // shown at 2.002 s of each run (60 pictures), cleared at 3.003 s (90)
        let at: Vec<(u64, bool)> = seen.into_iter().skip(1).collect();
        assert_eq!(
            at,
            vec![(90, true), (120, false), (260, true), (290, false)],
            "picture, shown"
        );
    }

    /// The input's subtitle files are its first text tracks: a program's service takes the
    /// one in its language (or by number) before those inside the input, and a track inside
    /// the input where no file has its language.
    #[test]
    fn subtitle_files_come_before_the_input_s_own_tracks() {
        let file = |l: &[u8; 3]| SubFile {
            path: PathBuf::from(format!("/{}.srt", String::from_utf8_lossy(l))),
            language: Some(*l),
            text: Text::Cues(Vec::new()),
        };
        let pick = |l: &[u8; 3], n: Option<u8>| SubtitlePick {
            language: *l,
            input_track: n,
        };
        let plan_of = |services: Vec<SubtitlePick>, own: Vec<Option<[u8; 3]>>| {
            let mut s = Subtitles::new(
                "t".into(),
                services,
                vec![file(b"eng"), file(b"fra")],
                tb_captions::FieldRate::NTSC,
                true,
            )
            .unwrap();
            let inbox = CueInbox::default();
            s.attach(Some(inbox.clone()));
            assert_eq!(s.planned(), None, "before the input says its tracks");
            inbox.set_tracks(own);
            s.planned().unwrap()
        };
        let p = |v: Vec<(usize, Origin)>| Plan {
            services: v,
            bytes: None,
        };
        let own = vec![Some(*b"spa"), Some(*b"eng")];
        assert_eq!(
            plan_of(vec![pick(b"eng", None)], own.clone()),
            p(vec![(0, Origin::File(0))])
        );
        assert_eq!(
            plan_of(vec![pick(b"fra", None)], own.clone()),
            p(vec![(0, Origin::File(1))])
        );
        assert_eq!(
            plan_of(vec![pick(b"spa", None)], own.clone()),
            p(vec![(0, Origin::Track(0))])
        );
        // by number: the files first
        assert_eq!(
            plan_of(vec![pick(b"eng", Some(2))], own.clone()),
            p(vec![(0, Origin::File(1))])
        );
        assert_eq!(
            plan_of(vec![pick(b"eng", Some(4))], own.clone()),
            p(vec![(0, Origin::Track(1))])
        );
        // the one service: no track of its language, the first
        assert_eq!(
            plan_of(vec![pick(b"deu", None)], own),
            p(vec![(0, Origin::File(0))])
        );
    }

    /// A subtitle track's cues come as the input's packets arrive, a second or so before
    /// their pictures, each with its run: shown with their pictures; a cue of an earlier run
    /// that comes late is not shown in the next run.
    #[test]
    fn track_cues_come_with_their_runs() {
        let mut s = Subtitles::new(
            "t".into(),
            vec![ENG],
            Vec::new(),
            tb_captions::FieldRate::NTSC,
            true,
        )
        .unwrap();
        let inbox = CueInbox::default();
        inbox.set_tracks(vec![Some(*b"eng")]);
        s.attach(Some(inbox.clone()));
        let plan = s.planned().unwrap();
        s.start(plan);
        let (a, b, end) = (61u64, 841u64, 1500u64);
        let ms = |k: u64| (k * 2 * 1001 / 60) as i64;
        let media = |k: u64| {
            if k < a {
                None
            } else if k < b {
                Some(MediaAt {
                    run: 1,
                    ms: ms(k - a),
                })
            } else {
                Some(MediaAt {
                    run: 2,
                    ms: ms(k - b),
                })
            }
        };
        let mut out = Vec::new();
        let mut at = Vec::new();
        for k in 0..end {
            // each cue arrives 1.2 s before it is due on its run's clock; a stale cue of run
            // 1 arrives during run 2
            for (run, first) in [(1u32, a), (2, b)] {
                for n in 1..6i64 {
                    let due = first as i64 * 2 * 1001 / 60 + n * 2000;
                    let now = (k * 2 * 1001 / 60) as i64;
                    if now <= due - 1200 && due - 1200 < now + 34 {
                        let c = Cue::plain(Millis(n * 2000), Millis(n * 2000 + 1000), &["t"]);
                        // (as the decoder thread does: through the inbox's generation)
                        let g = inbox.wanted().1;
                        inbox.push(g, 0, run, c);
                    }
                }
            }
            if k == b + 100 {
                let g = inbox.wanted().1;
                inbox.push(
                    g,
                    0,
                    1,
                    Cue::plain(Millis(20_000), Millis(21_000), &["stale"]),
                );
            }
            out.clear();
            s.picture(media(k), 2 * k, 2, Some(true), true, &mut out);
            for c in tb_captions::ccdata::constructs(&out) {
                if c.valid
                    && c.ty == 0
                    && (c.data[0] & 0x7F, c.data[1] & 0x7F) == (0x14, 0x2F)
                    && at.last().is_none_or(|l| k * 2 - l > 4)
                {
                    at.push(k * 2);
                }
            }
        }
        let fp = |ms: u64| ms * 60 / 1001;
        let want: Vec<u64> = (1..=5)
            .map(|n| a * 2 + fp(n * 2000))
            .chain((1..=5).map(|n| b * 2 + fp(n * 2000)))
            .collect();
        assert_eq!(at.len(), want.len(), "{at:?} {want:?}");
        for (g, w) in at.iter().zip(&want) {
            assert!(g.abs_diff(*w) <= 4, "{at:?} {want:?}");
        }
        // the captioner gone, the decoder thread is told no track is wanted
        drop(s);
        assert_eq!(inbox.wanted().0, None);
    }

    /// What each CEA-608 channel and CEA-708 service showed, by picture.
    #[derive(Default)]
    struct Shown {
        cc1: Vec<String>,
        cc3: Vec<String>,
        /// CEA-708 services 1 to 6.
        svc: [Vec<String>; 6],
    }

    /// `services` on subtitle files of `cues` each (in order), run on a 480i input's pictures
    /// for `pictures`: every picture checked as the encoder checks it, its CEA-608 constructs
    /// one per field period (the budget of CTA-708-E §4.3.6: one pair a field a frame, 960
    /// bit/s of each field), every channel and service decoded as a receiver does.
    fn multiplexed(services: &[&[u8; 3]], cues: &[&str], pictures: u64) -> Shown {
        use tb_captions::cea608::Channel;
        use tb_captions::cea608::decode::Decoder as Dec608;
        use tb_captions::cea708::ServiceNumber;
        use tb_captions::cea708::decode::Decoder as Dec708;
        let files = services
            .iter()
            .zip(cues)
            .map(|(l, t)| SubFile {
                path: PathBuf::from(format!("/{}.srt", String::from_utf8_lossy(*l))),
                language: Some(**l),
                text: Text::Cues(vec![Cue::plain(Millis(1000), Millis(4000), &[t])]),
            })
            .collect();
        let picks = services
            .iter()
            .map(|l| SubtitlePick {
                language: **l,
                input_track: None,
            })
            .collect();
        let mut s = started(picks, files, true);
        let mut d1 = Dec608::new(Channel::Cc1);
        let mut d3 = Dec608::new(Channel::Cc3);
        let mut d708: Vec<Dec708> = (1..=6)
            .map(|n| Dec708::new(ServiceNumber::new(n).unwrap()))
            .collect();
        let mut seen = Shown::default();
        let mut out = Vec::new();
        for k in 0..pictures {
            let media = Some(MediaAt {
                run: 1,
                ms: (k * 1001 / 30) as i64,
            });
            s.picture(media, 2 * k, 2, Some(true), true, &mut out);
            tb_m2v_syntax::captions::validate_shown(&out, 4, 2, 2)
                .unwrap_or_else(|e| panic!("picture {k}: {e}"));
            let cons: Vec<_> = tb_captions::ccdata::constructs(&out).collect();
            // the CEA-608 budget: one construct of each field a frame, never more
            assert_eq!(cons.iter().filter(|c| c.ty == 0).count(), 1, "picture {k}");
            assert_eq!(cons.iter().filter(|c| c.ty == 1).count(), 1, "picture {k}");
            assert_eq!(cons.len(), 20);
            for c in &cons {
                match c.ty {
                    0 if c.valid && d1.feed(c.data) => seen.cc1.push(d1.text()),
                    1 if c.valid && d3.feed(c.data) => seen.cc3.push(d3.text()),
                    0 | 1 => {}
                    _ => {
                        for (n, d) in d708.iter_mut().enumerate() {
                            if d.feed(c.valid, c.ty, c.data) {
                                seen.svc[n].push(d.svc.text());
                            }
                        }
                    }
                }
            }
            assert_eq!(d1.parity_errors + d3.parity_errors, 0);
            for d in &d708 {
                assert_eq!(d.reassembler().seq_breaks, 0, "one sequence of packets");
                assert_eq!(d.reassembler().shortened + d.reassembler().orphans, 0);
                assert_eq!(d.svc.cut + d.svc.unknown, 0);
            }
        }
        seen
    }

    /// Two languages (GUIDE "Captions"): English on CC1 and CEA-708 service 1, Spanish on CC3
    /// and service 2 (CTA-608-E §4.1: CC3 "usually used for second language captions";
    /// CTA-708-E §6.1: service 2 "the Secondary Language Service"), in one `cc_data()` a
    /// picture, each channel and service decodable alone and showing its own language only.
    #[test]
    fn two_languages_on_cc1_and_cc3_and_two_cea708_services() {
        let seen = multiplexed(&[b"eng", b"spa"], &["Hello", "Hola"], 180);
        let has = |v: &[String], t: &str| v.iter().any(|x| x.trim() == t);
        assert!(
            has(&seen.cc1, "Hello") && !has(&seen.cc1, "Hola"),
            "{:?}",
            seen.cc1
        );
        assert!(
            has(&seen.cc3, "Hola") && !has(&seen.cc3, "Hello"),
            "{:?}",
            seen.cc3
        );
        assert!(
            has(&seen.svc[0], "Hello") && !has(&seen.svc[0], "Hola"),
            "{:?}",
            seen.svc[0]
        );
        assert!(
            has(&seen.svc[1], "Hola") && !has(&seen.svc[1], "Hello"),
            "{:?}",
            seen.svc[1]
        );
        assert!(seen.svc[2..].iter().all(Vec::is_empty));
        // and each is cleared at the cue's end
        assert_eq!(seen.cc1.last().map(|t| t.trim()), Some(""));
        assert_eq!(seen.cc3.last().map(|t| t.trim()), Some(""));
    }

    /// Six languages: the third to sixth on CEA-708 services 3 to 6 alone (CEA-608 has two
    /// synchronous caption channels, CC1 and CC3; CC2 and CC4 share their fields), all in the
    /// DTVCC channel's 8640 bit/s, each service decodable; CEA-608 carries the first two.
    #[test]
    fn six_languages_take_cea708_services_3_to_6() {
        let langs: [&[u8; 3]; 6] = [b"eng", b"spa", b"fra", b"deu", b"ita", b"por"];
        let texts = ["One", "Dos", "Trois", "Vier", "Cinque", "Seis"];
        let seen = multiplexed(&langs, &texts, 180);
        let has = |v: &[String], t: &str| v.iter().any(|x| x.trim() == t);
        assert!(has(&seen.cc1, "One") && has(&seen.cc3, "Dos"));
        for (n, t) in texts.iter().enumerate() {
            assert!(has(&seen.svc[n], t), "service {}: {:?}", n + 1, seen.svc[n]);
            for (m, u) in texts.iter().enumerate() {
                assert!(
                    m == n || !has(&seen.svc[n], u),
                    "service {} shows {u}",
                    n + 1
                );
            }
        }
        assert!(
            texts[2..]
                .iter()
                .all(|t| !has(&seen.cc1, t) && !has(&seen.cc3, t))
        );
    }

    /// Services by position: with services [eng, spa] and only a Spanish track, Spanish keeps
    /// CC3 and service 2 (what each service is on never moves); a track a service names that
    /// the input does not have leaves that service out (no fallback with several services).
    #[test]
    fn a_service_keeps_its_place_when_another_has_no_track() {
        let pick = |l: &[u8; 3]| SubtitlePick {
            language: *l,
            input_track: None,
        };
        let mut s = Subtitles::new(
            "t".into(),
            vec![pick(b"eng"), pick(b"spa")],
            Vec::new(),
            tb_captions::FieldRate::NTSC,
            true,
        )
        .unwrap();
        let inbox = CueInbox::default();
        inbox.set_tracks(vec![Some(*b"spa"), Some(*b"fra")]);
        s.attach(Some(inbox.clone()));
        let plan = s.planned().unwrap();
        assert_eq!(plan.services, [(1, Origin::Track(0))]);
        assert_eq!(s.sent_by(&plan), sent_of(1));
        assert_eq!(
            sent_of(1).services,
            Services::NONE
                .with_608(tb_captions::cea608::Field::Two)
                .with_dtvcc(2)
        );
        inbox.set_tracks(vec![Some(*b"spa"), Some(*b"eng")]);
        let plan = s.planned().unwrap();
        assert_eq!(
            plan.services,
            [(0, Origin::Track(1)), (1, Origin::Track(0))]
        );
        assert_eq!(s.sent_by(&plan), sent_of(0).union(sent_of(1)));
    }
}
