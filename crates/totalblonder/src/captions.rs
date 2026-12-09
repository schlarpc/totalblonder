//! A program's captions in its running stream (GUIDE "Captions"): which source feeds the
//! `cc_data()` of its pictures, decided picture by picture, and every change of source made in
//! the running encoder session, with what the program announces following what it sends.
//!
//! **Sources.** The live input's own CEA-608/708 ([`Source::Input`]), or its text subtitle
//! tracks translated by the captioner ([`Source::InputSubtitles`]: a subtitle file of a file
//! input is one, `crate::captioner`). `captions.from` names one, `off` none, and `auto` (the
//! default) decides: the input's own while it carries captions
//! ([`tb_captions::switch::Presence`]: caption data, not padding, with the thresholds and
//! reasons given there), else the services made from its text tracks (each in its language,
//! `config::resolve`), else none. Only the live input counts: over the standby input or the
//! slate no captions are passed or made (the captioner shows nothing there).
//!
//! **A change of source** (`auto` deciding, the input's captions starting or stopping, a reload
//! of `captions.*`) is made in the running stream, the encoder session untouched:
//! The services made from text tracks change as the tracks the input has change (a file
//! input's new run with other tracks): that is a change of source too.
//! 1. The outgoing source stops: the DTVCC packet it is writing is finished, its other bytes
//!    are not sent, and what it may have left on a screen is erased (EDM and ENM on each
//!    CEA-608 data channel it used, DeleteWindows on each DTVCC service:
//!    [`tb_captions::switch::Splicer::erase`]).
//! 2. The PMT's caption_service_descriptor (and the EIT's) changes to the services of the
//!    incoming source (`on_air::CarrierTables::switch_captions`): a new version tied to the
//!    next access unit of the video. A service is withdrawn only once every access unit
//!    with bytes of the outgoing source (its erase among them) has gone to the carrier, so the
//!    mux sends the new PMT after their last byte (`tb_mux::Mux::pmt_at`).
//! 3. The incoming source starts, its first picture after that PMT in the carrier's queue:
//!    a service is announced before its first byte. The captioner starts anew with its own
//!    erase ([`crate::captioner::Subtitles::start`]); the input's
//!    captions pass with only the services announced ([`tb_captions::switch::Relay`]), and a
//!    service it begins to send later is announced (a PMT that adds it) before its bytes pass.
//!
//! Every DTVCC packet of the program takes the next sequence_number whichever source made it
//! (a discontinuity resets every service, CTA-708-E §5.1).

use std::collections::VecDeque;

use tb_captions::switch::{self, Dtvcc, Presence, PresenceCfg, Relay, Sent, Services, Splicer};
use tb_psip::text::Lang;

use crate::captioner::Subtitles;
use crate::config::{CaptionsFrom, Format, ProgramPlan};
use crate::subtitles::CueInbox;
use crate::video::Scene;

/// Where a program's captions come from now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The live input's own CEA-608/708.
    Input,
    /// Text subtitle tracks of the live input (its subtitle files among them).
    InputSubtitles,
}

impl Source {
    /// As the live document says it.
    pub fn name(self) -> &'static str {
        match self {
            Source::Input => "input",
            Source::InputSubtitles => "input_subtitles",
        }
    }

    /// Its code in the series `program_captions` (0: none).
    pub fn code(self) -> u64 {
        match self {
            Source::Input => 1,
            Source::InputSubtitles => 2,
        }
    }

    /// The source of a code of the series `program_captions`.
    pub fn of_code(code: u64) -> Option<Source> {
        match code {
            1 => Some(Source::Input),
            2 => Some(Source::InputSubtitles),
            _ => None,
        }
    }
}

/// How the input's captions of one picture are taken from its carrier
/// ([`tb_timeline::captions::CaptionCarrier`]).
#[derive(Debug, Clone, Copy)]
pub enum InputTake {
    /// A frame at the program's rate showing the input's frame `idx` (or one before it).
    Frame(i64),
    /// A picture of film mode: `units` field periods, up to the input's frame `up_to`.
    Shown {
        /// The newest input frame it shows.
        up_to: i64,
        /// Its field periods.
        units: u8,
        /// Its first field's parity, on an interlaced output.
        top_first: Option<bool>,
    },
}

/// The field period of the program's grid at process time `t` (27 MHz): field periods of
/// `format` (1001/60000 s, CTA-708-E §4.3.6's unit of the caption channel) from `p0`, the
/// presentation time of its frame 0, to the nearest.
pub fn grid_field(format: Format, p0: u64, t: u64) -> u64 {
    let (n, d) = format.fps();
    let per = if format.interlaced() { 2 } else { 1 };
    let fp = crate::time::HZ * u64::from(d) / (u64::from(n) * per);
    (t.saturating_sub(p0) + fp / 2) / fp.max(1)
}

/// One picture, as the hub gives it to [`Feed::picture`].
#[derive(Debug, Clone, Copy)]
pub struct Picture {
    /// The live input's picture it shows, on the input's clock (none: the slate or the
    /// standby input).
    pub media: Option<crate::surface::MediaAt>,
    /// Its first field period on the program's grid ([`grid_field`]): the time it is shown
    /// at, whatever pictures the feed was not given before it (an encoder switch's gap).
    pub field: u64,
    /// Its field periods.
    pub fields: u8,
    /// Its first field's parity, on an interlaced output.
    pub top_first: Option<bool>,
    /// The frame is 16:9.
    pub wide: bool,
    /// The input's captions for it.
    pub input: InputTake,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Nothing sent.
    Idle,
    /// A source's bytes are sent.
    Sending(Source),
    /// A source has stopped: its last packet and its erase are being written.
    Ending(Source),
}

/// The pictures in flight with caption bytes, kept at most this long (90 kHz): an access unit
/// that never came out (an encoder lost) does not hold a withdrawal for ever.
const IN_FLIGHT_MAX: i64 = 10 * 90_000;

/// A program's captions (the module documentation).
pub struct Feed {
    from: CaptionsFrom,
    /// The languages of its services, by position (`ProgramPlan::caption_languages`).
    langs: Vec<Lang>,
    service: String,
    format: Format,
    /// The captioner of the input's text tracks.
    ours: Option<Subtitles>,
    /// A captioner replaced by a reload while it was sending: its last packet is finished
    /// from it.
    old_ours: Option<Subtitles>,
    /// Where the live input's decoder thread leaves the cues of its own text tracks.
    inbox: Option<CueInbox>,
    /// The live input's captions on their way into the program.
    carrier: Option<tb_timeline::captions::CaptionCarrier>,
    presence: Presence,
    relay: Relay,
    sp: Splicer,
    phase: Phase,
    /// What the PMT says (and in which languages).
    announced: (Services, Vec<Lang>),
    /// What the source sending (or ending) sent, for its erase.
    sent: Sent,
    /// The program's picture shows the live input, and did at the last picture.
    live: bool,
    was_live: bool,
    /// The field period of the program's grid of the picture it makes ([`Picture::field`]).
    abs: u64,
    /// Presentation times (90 kHz) of the pictures submitted with caption bytes whose access
    /// units have not come out of the encoder.
    in_flight: VecDeque<i64>,
    scratch: Vec<u8>,
    input_cc: Vec<u8>,
    template: Vec<u8>,
    /// The source sending, as the series `program_captions` has it ([`Source::code`]).
    gauge: crate::metrics::Gauge,
}

impl Feed {
    /// The feed of program `p`, with its captioner (`captioner::captioner`), announcing no
    /// service until it sends one.
    pub fn new(p: &ProgramPlan, ours: Option<Subtitles>, inbox: Option<CueInbox>) -> Self {
        let langs = p.caption_languages.clone();
        let mut f = Feed {
            from: p.captions_from,
            langs: langs.clone(),
            service: p.service.clone(),
            format: p.format,
            ours: None,
            old_ours: None,
            inbox: inbox.clone(),
            carrier: None,
            presence: Presence::new(PresenceCfg::default()),
            relay: Relay::new(),
            sp: Splicer::new(),
            phase: Phase::Idle,
            announced: (Services::NONE, langs),
            sent: Sent::default(),
            live: false,
            was_live: false,
            abs: 0,
            in_flight: VecDeque::new(),
            scratch: Vec::new(),
            input_cc: Vec::new(),
            template: Vec::new(),
            gauge: crate::metrics::Gauge::default(),
        };
        f.set_ours(ours);
        f
    }

    fn set_ours(&mut self, ours: Option<Subtitles>) {
        self.ours = ours.map(|mut c| {
            c.attach(self.inbox.clone());
            c
        });
    }

    /// A reload changed the program's captions (`reload::ProgramChange::captions`): its
    /// source setting, services, or its live input's subtitle files, with the new captioner. Made in place: the
    /// source sending ends (its erase) when it is not the one the new setting wants, or its
    /// captioner is replaced, and the next starts as any change of source does.
    pub fn reconfigure(&mut self, p: &ProgramPlan, ours: Option<Subtitles>) {
        self.from = p.captions_from;
        self.langs = p.caption_languages.clone();
        self.format = p.format;
        // (the old captioner finishes its packet; the new one starts clean)
        match self.phase {
            Phase::Sending(s) if s != Source::Input => {
                self.old_ours = self.ours.take();
                self.end(s);
            }
            Phase::Ending(s) if s != Source::Input && self.old_ours.is_none() => {
                self.old_ours = self.ours.take();
            }
            _ => {}
        }
        self.set_ours(ours);
    }

    /// The program's video passes its input's own stream from here (SPEC §12.1), whose
    /// pictures carry that stream's captions, not the feed's: what a receiver shows when the
    /// program's pictures are made again is not the captioner's, which then starts anew with
    /// its erase ([`Subtitles::passed`]).
    pub fn passed(&mut self) {
        for o in [self.ours.as_mut(), self.old_ours.as_mut()]
            .into_iter()
            .flatten()
        {
            o.passed();
        }
    }

    /// The program moved to `format` (a step of its ladder): the input's carrier follows its
    /// rate.
    pub fn reformat(&mut self, format: Format) {
        if format != self.format {
            self.format = format;
            self.carrier = None;
        }
    }

    /// The source in use now, and the language it is announced in: what the live document
    /// says (none while no source is sending, also while one is being switched).
    pub fn status(&self) -> (Option<Source>, Option<Lang>) {
        match self.phase {
            Phase::Sending(s) => (Some(s), self.announced.1.first().copied()),
            _ => (None, None),
        }
    }

    /// The setting (`captions.from`).
    pub fn from(&self) -> CaptionsFrom {
        self.from
    }

    /// The series of the source sending ([`Source::code`]; 0: none), for the live document.
    pub fn gauge(&self) -> crate::metrics::Gauge {
        self.gauge.clone()
    }

    /// What the hub's scene of process time `t` (27 MHz) brought: the input's captions of
    /// its frames since the last one (the live input's only, feed 0).
    pub fn scene(&mut self, t: u64, scene: &Scene) {
        match scene {
            Scene::Live { now, cc, .. } if now.idx >> 48 == 0 => self.live_frames(t, cc),
            _ => self.not_live(t),
        }
    }

    /// The live input is on air at `t`, and these are its frames since the last time, with
    /// their `cc_data()`.
    fn live_frames(&mut self, t: u64, frames: &[(i64, Vec<u8>)]) {
        self.live = true;
        if matches!(self.from, CaptionsFrom::Input | CaptionsFrom::Auto) {
            let format = self.format;
            let carrier = self
                .carrier
                .get_or_insert_with(|| crate::video::caption_carrier(format));
            for (idx, bytes) in frames {
                carrier.push(*idx, bytes);
                self.presence.frame(t, bytes);
            }
            self.presence.at(t);
        }
    }

    /// The slate or the standby input is on air at `t`.
    fn not_live(&mut self, t: u64) {
        self.live = false;
        if matches!(self.from, CaptionsFrom::Input | CaptionsFrom::Auto) {
            self.presence.at(t);
        }
    }

    /// Whether the input has text subtitle tracks for some of the services.
    fn track(&self) -> bool {
        self.ours
            .as_ref()
            .and_then(Subtitles::planned)
            .is_some_and(|p| !p.is_empty())
    }

    /// The source wanted now.
    fn want(&self) -> Option<Source> {
        let input = self.presence.carrying();
        let track = self.track();
        match self.from {
            CaptionsFrom::Off => None,
            CaptionsFrom::Input => input.then_some(Source::Input),
            CaptionsFrom::InputSubtitles => track.then_some(Source::InputSubtitles),
            CaptionsFrom::Auto if input => Some(Source::Input),
            CaptionsFrom::Auto => track.then_some(Source::InputSubtitles),
        }
    }

    /// What source `s` would send now (and its erase needs).
    fn sent_by(&self, s: Source) -> Sent {
        match s {
            Source::Input => self.presence.sent(),
            Source::InputSubtitles => self
                .ours
                .as_ref()
                .map(|o| o.planned().map_or_else(Sent::default, |p| o.sent_by(&p)))
                .unwrap_or_default(),
        }
    }

    /// The captioner's tracks are no longer those it sends (the input's tracks changed).
    fn replanned(&self) -> bool {
        self.ours
            .as_ref()
            .is_some_and(|o| o.planned().is_some_and(|p| &p != o.in_use()))
    }

    /// Source `s` stops: its last packet, then its erase.
    fn end(&mut self, s: Source) {
        self.sp.drop_queued();
        self.sp.erase(self.sent);
        self.phase = Phase::Ending(s);
        tracing::info!(
            program = self.service,
            source = s.name(),
            "captions: source ends"
        );
    }

    /// The PMT should say `want`: asks `announce` (the carrier's tables) and takes it if made.
    fn announce(
        &mut self,
        want: (Services, Vec<Lang>),
        announce: &mut dyn FnMut(Services, &[Lang]) -> bool,
    ) {
        if want == self.announced {
            return;
        }
        // (the same entries, a field of CEA-608 more or less: the data stream is one entry,
        // `config::caption_services`; nothing to send)
        if crate::config::caption_services(want.0, &want.1)
            == crate::config::caption_services(self.announced.0, &self.announced.1)
        {
            self.announced = want;
            return;
        }
        // (a service withdrawn: once every picture with bytes has come out of the encoder)
        let withdraws = !want.0.contains(self.announced.0);
        if withdraws && (!self.in_flight.is_empty() || !self.sp.is_idle()) {
            return;
        }
        if announce(want.0, &want.1) {
            tracing::info!(
                program = self.service,
                cea608_field_1 = want.0.field[0],
                cea608_field_2 = want.0.field[1],
                dtvcc = want.0.dtvcc,
                "captions: services announced"
            );
            self.announced = want;
        }
    }

    /// The `cc_data()` of the program's next picture into `out` (empty: none). `announce`
    /// makes the PMT and EIT say the services given, as the module documentation says, and
    /// returns whether it did.
    pub fn picture(
        &mut self,
        p: &Picture,
        announce: &mut dyn FnMut(Services, &[Lang]) -> bool,
        out: &mut Vec<u8>,
    ) {
        out.clear();
        let fields = p.fields.clamp(1, 3);
        let n = usize::from(fields);
        self.abs = p.field;
        let want = self.want();
        // what the sources have for this picture (each runs, used or not, so that its clock
        // and queue stay current)
        let mut ours_cc = std::mem::take(&mut self.scratch);
        ours_cc.clear();
        if let Some(o) = self.ours.as_mut() {
            o.picture(p.media, p.field, fields, p.top_first, p.wide, &mut ours_cc);
        }
        let mut old_cc = Vec::new();
        if let Some(o) = self.old_ours.as_mut() {
            o.picture(p.media, p.field, fields, p.top_first, p.wide, &mut old_cc);
        }
        self.input_cc.clear();
        if let Some(c) = self.carrier.as_mut() {
            match p.input {
                InputTake::Frame(idx) => c.take(idx, &mut self.input_cc),
                InputTake::Shown {
                    up_to,
                    units,
                    top_first,
                } => c.take_shown(up_to, units, top_first, &mut self.input_cc),
            }
            if self.input_cc.len() != 30 * n {
                self.input_cc.clear();
            }
        }
        // the phase
        match self.phase {
            Phase::Sending(s) if want != Some(s) => self.end(s),
            Phase::Sending(s @ Source::InputSubtitles) if self.replanned() => self.end(s),
            Phase::Sending(Source::Input) => {
                // over the slate or the standby input: what the input left is erased
                if !self.live && self.was_live {
                    self.sp.drop_queued();
                    self.sp.erase(self.sent);
                }
                // a service it began to send: announced, then passed
                self.sent = self.sent.union(self.presence.sent());
                let w = (
                    self.announced.0.union(self.presence.sent().services),
                    self.langs.clone(),
                );
                self.announce(w, announce);
            }
            _ => {}
        }
        if let Phase::Ending(_) = self.phase
            && self.sp.is_idle()
        {
            self.phase = Phase::Idle;
            self.old_ours = None;
            self.sent = Sent::default();
        }
        if self.phase == Phase::Idle {
            // (one look at the input's tracks: what is announced is what starts)
            let plan = self.ours.as_ref().and_then(Subtitles::planned);
            let sent = match (want, &plan, &self.ours) {
                (Some(Source::InputSubtitles), Some(plan), Some(o)) => o.sent_by(plan),
                (Some(s), _, _) => self.sent_by(s),
                (None, _, _) => Sent::default(),
            };
            let target = sent.services;
            self.announce((target, self.langs.clone()), announce);
            if let Some(s) = want
                && self.announced == (target, self.langs.clone())
            {
                self.sent = sent;
                self.phase = Phase::Sending(s);
                tracing::info!(
                    program = self.service,
                    source = s.name(),
                    "captions: source starts"
                );
                if s == Source::InputSubtitles
                    && let (Some(o), Some(plan)) = (self.ours.as_mut(), plan)
                {
                    // (clean: its own erase first, then its cues from the picture's time)
                    o.start(plan);
                    ours_cc.clear();
                    o.picture(p.media, p.field, fields, p.top_first, p.wide, &mut ours_cc);
                }
                if s == Source::Input {
                    self.relay = Relay::new();
                }
            }
        }
        // the bytes
        match self.phase {
            Phase::Sending(Source::Input) => {
                self.template_of(p, n);
                let allow = self.announced.0;
                let src = std::mem::take(&mut self.template);
                let mut t = Vec::new();
                self.relay.picture(&src, n, allow, &mut self.sp, &mut t);
                self.sp.write(&t, n, Dtvcc::Queued, out);
                self.template = src;
            }
            Phase::Sending(_) if ours_cc.len() == 30 * n => {
                self.sp.write(&ours_cc, n, Dtvcc::Direct, out);
            }
            Phase::Ending(s) => {
                let src: &[u8] = match s {
                    Source::Input => &[],
                    _ if self.old_ours.is_some() => &old_cc,
                    _ => &ours_cc,
                };
                let mut t = if src.len() == 30 * n {
                    src.to_vec()
                } else {
                    let mut v = Vec::new();
                    switch::padding(self.abs, fields, p.top_first, &mut v);
                    v
                };
                // (none of the source's CEA-608 pairs: padding on their fields)
                for k in 0..n {
                    let f = usize::from(t[3 * k] & 0x01);
                    t[3 * k..3 * k + 3].copy_from_slice(&tb_captions::ccdata::PAD_608[f]);
                }
                let mode = if s == Source::Input {
                    Dtvcc::Queued
                } else {
                    Dtvcc::Tail
                };
                self.sp.write(&t, n, mode, out);
            }
            _ => {}
        }
        self.scratch = ours_cc;
        self.gauge.set(self.status().0.map_or(0, Source::code));
        self.was_live = self.live;
    }

    fn template_of(&mut self, p: &Picture, n: usize) {
        self.template.clear();
        if self.input_cc.len() == 30 * n {
            self.template.extend_from_slice(&self.input_cc);
        } else {
            switch::padding(
                self.abs,
                p.fields.clamp(1, 3),
                p.top_first,
                &mut self.template,
            );
        }
    }

    /// The picture of presentation time `pts` (90 kHz) was submitted with `cc`.
    pub fn submitted(&mut self, pts: i64, cc: &[u8]) {
        while self
            .in_flight
            .front()
            .is_some_and(|f| pts.saturating_sub(*f) > IN_FLIGHT_MAX)
        {
            self.in_flight.pop_front();
        }
        if tb_captions::ccdata::constructs(cc).any(|c| c.valid) {
            self.in_flight.push_back(pts);
        }
    }

    /// The access unit of the picture of presentation time `pts` came out of the encoder
    /// (and goes to the carrier now).
    pub fn coded(&mut self, pts: i64) {
        if let Some(k) = self.in_flight.iter().position(|p| *p == pts) {
            self.in_flight.remove(k);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use super::*;
    use tb_captions::ccdata::{self, construct_608, construct_dtvcc};
    use tb_captions::cea608::{Channel, Code, Field, Misc, Pair};
    use tb_captions::cea708::packet::{Reassembler, blocks};

    /// A frame period of the 480i programs here, 27 MHz.
    const FP: u64 = 900_900;

    /// A program of 480i with `captions` (a TOML table), on a live file input.
    fn plan(captions: &str) -> ProgramPlan {
        plan_with("", captions)
    }

    /// [`plan`], the file input with `input` (its other keys).
    fn plan_with(input: &str, captions: &str) -> ProgramPlan {
        let text = format!(
            "[[input.file]]\nid = \"in\"\npath = \"/x.ts\"\n{input}\
             [[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n\
             [[carrier.program]]\nnumber = 1\nid = \"p\"\nshort_name = \"P\"\n\
             virtual_channel = \"20.1\"\nsource_id = 1\nlive_input = \"in\"\n\
             video = {{ format = \"480i\", max_kbps = 4000 }}\ncaptions = {captions}\n"
        );
        crate::config::load(&text).unwrap().carriers[0].programs[0].clone()
    }

    /// The services whose bytes a picture's constructs carry: CEA-608 by field (any
    /// construct with `cc_valid`, the null pair too), DTVCC by the blocks of the packets
    /// completed.
    fn sent_in(cc: &[u8], r: &mut Reassembler) -> Services {
        let mut s = Services::NONE;
        let mut packets = Vec::new();
        for c in ccdata::constructs(cc) {
            match c.ty {
                0 if c.valid => s = s.with_608(Field::One),
                1 if c.valid => s = s.with_608(Field::Two),
                0 | 1 => {}
                _ => r.feed(c.valid, c.ty, c.data, &mut packets),
            }
        }
        for p in packets {
            for b in blocks(&p) {
                s = s.with_dtvcc(b.service);
            }
        }
        s
    }

    /// A frame of the input with CC1 `pair` and field 2 padding (cc_count 20).
    fn frame(pair: Pair) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend(construct_608(Field::One, Some(pair)));
        v.extend(construct_608(Field::Two, None));
        while v.len() < 60 {
            v.extend(ccdata::PAD_DTVCC);
        }
        v
    }

    /// A run of the feed: one picture a frame period, the encoder giving each access unit
    /// back at once; what each picture carried and every announcement, by picture.
    struct Run {
        feed: Feed,
        k: u64,
        idx: i64,
        announced: Services,
        /// (picture, services announced from it on)
        log: Vec<(u64, Services)>,
        /// The languages of each announcement of `log`.
        langs: Vec<Vec<Lang>>,
        /// Each picture's constructs.
        out: Vec<Vec<u8>>,
        reasm: Reassembler,
    }

    impl Run {
        fn new(p: &ProgramPlan, inbox: Option<CueInbox>) -> Self {
            let feed = Feed::new(p, crate::captioner::captioner(p), inbox);
            let announced = feed.announced.0;
            Run {
                feed,
                k: 0,
                idx: 0,
                announced,
                log: Vec::new(),
                langs: Vec::new(),
                out: Vec::new(),
                reasm: Reassembler::new(),
            }
        }

        /// One picture of the live input whose frame carries `cc` (none: no cc_data), or of
        /// the slate (`live` false). Checks that it sends nothing not announced.
        fn picture(&mut self, live: bool, cc: Option<Vec<u8>>) -> Vec<u8> {
            let t = self.k * FP;
            self.idx += 1;
            if live {
                let frames: Vec<(i64, Vec<u8>)> = cc.into_iter().map(|c| (self.idx, c)).collect();
                self.feed.live_frames(t, &frames);
            } else {
                self.feed.not_live(t);
            }
            let pic = Picture {
                media: live.then_some(crate::surface::MediaAt {
                    run: 1,
                    ms: (self.k * 1001 / 30) as i64,
                }),
                field: 2 * self.k,
                fields: 2,
                top_first: Some(true),
                wide: true,
                input: InputTake::Frame(if live { self.idx } else { i64::MAX }),
            };
            let mut out = Vec::new();
            let mut got: Option<(Services, Vec<Lang>)> = None;
            let mut announce = |s: Services, l: &[Lang]| {
                got = Some((s, l.to_vec()));
                true
            };
            self.feed.picture(&pic, &mut announce, &mut out);
            if let Some((s, l)) = got {
                self.langs.push(l);
                self.announced = s;
                self.log.push((self.k, s));
            }
            let sent = sent_in(&out, &mut self.reasm);
            assert!(
                self.announced.contains(sent),
                "picture {}: sends {sent:?}, announced {:?}",
                self.k,
                self.announced
            );
            let pts = (self.k * 3003) as i64;
            self.feed.submitted(pts, &out);
            self.feed.coded(pts);
            self.out.push(out.clone());
            self.k += 1;
            out
        }
    }

    fn inbox_with(tracks: Vec<Option<[u8; 3]>>) -> CueInbox {
        let i = CueInbox::default();
        i.set_tracks(tracks);
        i
    }

    fn text() -> Pair {
        Pair::new(b'H', b'I')
    }

    fn cc1() -> Services {
        Services::NONE.with_608(Field::One)
    }

    fn cc1_svc1() -> Services {
        cc1().with_dtvcc(1)
    }

    /// `auto`: the input's own CEA-608 over a text track, a text track over nothing; and each
    /// source with exactly its services announced.
    #[test]
    fn auto_prefers_the_inputs_captions_then_its_text_track() {
        let p = plan("{ from = \"auto\", services = [ { language = \"spa\" } ] }");
        assert_eq!(p.captions_from, CaptionsFrom::Auto);
        // no track, no captions: nothing, nothing announced
        let mut r = Run::new(&p, Some(CueInbox::default()));
        for _ in 0..60 {
            assert!(r.picture(true, Some(frame(Pair::NULL))).is_empty());
        }
        assert_eq!(r.feed.status().0, None);
        assert!(r.log.is_empty());
        // a text track (in another language: the first is taken): translated, CC1 and
        // service 1 announced in Spanish
        let mut r = Run::new(&p, Some(inbox_with(vec![Some(*b"eng")])));
        r.picture(true, None);
        assert_eq!(
            r.feed.status(),
            (Some(Source::InputSubtitles), Lang::new("spa").ok())
        );
        assert_eq!(r.log, [(0, cc1_svc1())]);
        // the input's own captions begin: after two frames with caption data, they win
        for _ in 0..10 {
            r.picture(true, Some(frame(Pair::NULL)));
        }
        assert_eq!(r.feed.status().0, Some(Source::InputSubtitles));
        r.picture(true, Some(frame(text())));
        assert_eq!(r.feed.status().0, Some(Source::InputSubtitles));
        for _ in 0..30 {
            r.picture(true, Some(frame(text())));
        }
        assert_eq!(r.feed.status().0, Some(Source::Input));
        // CC1 alone now: service 1 withdrawn, after the track's last bytes
        assert_eq!(r.log.last().unwrap().1, cc1());
        // with the input's captions and no track: the input's
        let p = plan("{ from = \"auto\" }");
        let mut r = Run::new(&p, Some(CueInbox::default()));
        for _ in 0..3 {
            r.picture(true, Some(frame(text())));
        }
        assert_eq!(r.feed.status().0, Some(Source::Input));
        assert_eq!(r.log, [(1, cc1())]);
    }

    /// The input's captions are followed as they start and stop: two frames of caption data
    /// within a second start them, one does not; padding keeps them; 30 s without any
    /// caption construct ends them (erased, then withdrawn).
    #[test]
    fn the_inputs_captions_are_followed_with_hysteresis() {
        let p = plan("{ from = \"input\" }");
        let mut r = Run::new(&p, None);
        r.picture(true, Some(frame(text())));
        for _ in 0..40 {
            r.picture(true, Some(frame(Pair::NULL)));
        }
        assert_eq!(r.feed.status().0, None, "one frame of captions in a second");
        r.picture(true, Some(frame(text())));
        r.picture(true, Some(frame(text())));
        assert_eq!(r.feed.status().0, Some(Source::Input));
        // a minute of padding: still the input's
        for _ in 0..1800 {
            r.picture(true, Some(frame(Pair::NULL)));
        }
        assert_eq!(r.feed.status().0, Some(Source::Input));
        // no cc_data at all: kept for 30 s, then ended
        let from = r.k;
        while r.feed.status().0.is_some() {
            r.picture(true, None);
        }
        let held = (r.k - from) as f64 * 1001.0 / 30_000.0;
        assert!((30.0..30.2).contains(&held), "{held} s");
        while !r.log.last().is_some_and(|(_, s)| s.is_empty()) {
            r.picture(true, None);
            assert!(r.k < from + 2000);
        }
        // and back: the first caption data after it starts them again
        r.picture(true, Some(frame(text())));
        r.picture(true, Some(frame(text())));
        assert_eq!(r.feed.status().0, Some(Source::Input));
        assert_eq!(r.log.last().unwrap().1, cc1());
    }

    /// A change of source: the outgoing source's erase (EDM and ENM on CC1, twice each;
    /// DeleteWindows on service 1), then the PMT, then the incoming source's first byte.
    #[test]
    fn a_change_of_source_erases_then_announces_then_sends() {
        let p = plan("{ from = \"auto\" }");
        let mut r = Run::new(&p, Some(inbox_with(vec![None])));
        for _ in 0..30 {
            r.picture(true, Some(frame(Pair::NULL)));
        }
        assert_eq!(r.feed.status().0, Some(Source::InputSubtitles));
        let switched = r.k;
        // the input's own: a caption with a distinct text
        let theirs = Pair::new(b'Q', b'Z');
        while r.feed.status().0 != Some(Source::Input) {
            r.picture(true, Some(frame(theirs)));
            assert!(r.k < switched + 120);
        }
        for _ in 0..10 {
            r.picture(true, Some(frame(theirs)));
        }
        let pairs: Vec<(u64, [u8; 2])> = r.out[switched as usize..]
            .iter()
            .enumerate()
            .flat_map(|(k, cc)| {
                ccdata::constructs(cc)
                    .take(2)
                    .filter(|c| c.valid && c.ty == 0)
                    .map(move |c| (switched + k as u64, c.data))
                    .collect::<Vec<_>>()
            })
            .collect();
        let edm = Code::Misc(Misc::Edm).pair(Channel::Cc1).bytes();
        let enm = Code::Misc(Misc::Enm).pair(Channel::Cc1).bytes();
        let at = |w: [u8; 2]| pairs.iter().filter(move |(_, d)| *d == w).map(|(k, _)| *k);
        let edms: Vec<u64> = at(edm).collect();
        let enms: Vec<u64> = at(enm).collect();
        let first_theirs = at(theirs.bytes()).next().unwrap();
        assert_eq!(edms.len(), 2, "{pairs:?}");
        assert_eq!(enms.len(), 2, "{pairs:?}");
        assert!(edms[1] == edms[0] + 1 && enms[0] == edms[1] + 1 && enms[1] == enms[0] + 1);
        // service 1's DeleteWindows (a block of service 1: 0x8C 0xFF) among the erase
        let dlw = r.out[switched as usize..first_theirs as usize]
            .iter()
            .any(|cc| {
                cc.windows(6)
                    .any(|w| w[1..3] == [0x22, 0x8C] || w[4..6] == [0x8C, 0xFF])
            });
        assert!(dlw, "DeleteWindows of service 1");
        // the PMT without service 1 after the erase, and before the input's first pair
        let (withdrawn, s) = *r.log.last().unwrap();
        assert_eq!(s, cc1());
        assert!(
            withdrawn > enms[1] && withdrawn <= first_theirs,
            "{withdrawn}"
        );
        // nothing of the track after its erase: every field 1 pair between is padding
        for (k, d) in &pairs {
            if *k > enms[1] && *k < first_theirs {
                assert!(Pair::check(*d).unwrap().is_null(), "{k}: {d:?}");
            }
        }
    }

    /// A service the input begins to send after its captions were taken is announced (a PMT
    /// that adds it) before any of its bytes pass, and then passes; the services announced
    /// are never fewer than those sent (the run checks it at every picture).
    #[test]
    fn a_new_service_of_the_input_is_announced_before_it_passes() {
        let p = plan("{ from = \"input\" }");
        let mut r = Run::new(&p, None);
        for _ in 0..5 {
            r.picture(true, Some(frame(text())));
        }
        assert_eq!(r.log, [(1, cc1())]);
        // service 2 begins: a packet of it in each frame, with CC1
        let with_708 = || {
            let mut v = frame(text());
            v[6..9].copy_from_slice(&construct_dtvcc(true, [0x02, 0x42]));
            v[9..12].copy_from_slice(&construct_dtvcc(false, *b"ab"));
            v
        };
        let from = r.k;
        for _ in 0..10 {
            r.picture(true, Some(with_708()));
        }
        let (added, s) = *r.log.last().unwrap();
        assert_eq!(s, cc1().with_dtvcc(2));
        assert!(added >= from);
        let passed: Vec<u64> = (from..r.k)
            .filter(|k| r.out[*k as usize].windows(2).any(|w| w == *b"ab"))
            .collect();
        assert!(
            !passed.is_empty() && passed[0] >= added,
            "{passed:?} {added}"
        );
    }

    /// Over the slate the input's captions stop and what they left is erased; the services
    /// stay announced while the input carries captions, and its bytes come back with it.
    #[test]
    fn the_slate_erases_the_inputs_captions() {
        let p = plan("{ from = \"input\" }");
        let mut r = Run::new(&p, None);
        for _ in 0..5 {
            r.picture(true, Some(frame(text())));
        }
        assert_eq!(r.feed.status().0, Some(Source::Input));
        let slate = r.k;
        for _ in 0..30 {
            r.picture(false, None);
        }
        let edm = Code::Misc(Misc::Edm).pair(Channel::Cc1).bytes();
        let erased = r.out[slate as usize..]
            .iter()
            .any(|cc| ccdata::constructs(cc).any(|c| c.valid && c.ty == 0 && c.data == edm));
        assert!(erased);
        assert_eq!(r.feed.status().0, Some(Source::Input));
        assert_eq!(r.log.len(), 1);
    }

    /// A reload turning captions off and on again: the erase of the input's subtitle file,
    /// the PMT without them, then with them, and the file's bytes again; the feed is the
    /// same (no new session). The file's services are announced at its first picture, before
    /// its first byte.
    #[test]
    fn a_reload_turns_captions_off_and_on_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let srt = dir.path().join("a.srt");
        std::fs::write(&srt, "1\n00:00:00,500 --> 00:00:30,000\nhello\n").unwrap();
        let subs = format!("subtitles = [ {{ path = \"{}\" }} ]\n", srt.display());
        let on = plan_with(&subs, "{ from = \"input_subtitles\" }");
        let off = plan_with(&subs, "{ from = \"off\" }");
        let mut r = Run::new(&on, Some(inbox_with(Vec::new())));
        assert_eq!(r.announced, Services::NONE);
        r.picture(true, None);
        assert_eq!(r.log, [(0, cc1_svc1())], "announced with the first picture");
        for _ in 0..60 {
            r.picture(true, None);
        }
        assert_eq!(r.feed.status().0, Some(Source::InputSubtitles));
        r.feed.reconfigure(&off, crate::captioner::captioner(&off));
        let k0 = r.k;
        while !r.log.last().is_some_and(|(_, s)| s.is_empty()) {
            r.picture(true, None);
            assert!(r.k < k0 + 120);
        }
        assert_eq!(r.feed.status().0, None);
        let edm = Code::Misc(Misc::Edm).pair(Channel::Cc1).bytes();
        assert!(
            r.out[k0 as usize..]
                .iter()
                .any(|cc| ccdata::constructs(cc).any(|c| c.valid && c.ty == 0 && c.data == edm))
        );
        assert!(r.out.last().unwrap().is_empty());
        r.feed.reconfigure(&on, crate::captioner::captioner(&on));
        r.picture(true, None);
        assert_eq!(r.feed.status().0, Some(Source::InputSubtitles));
        assert_eq!(r.log.last().unwrap().1, cc1_svc1());
        assert!(!r.out.last().unwrap().is_empty());
    }

    /// Two services: each announced in its own language as it comes (A/65 §6.9.2), the
    /// services sent never more than those announced (the run checks every picture); when
    /// the input's tracks change, the services made change in the running stream.
    #[test]
    fn two_services_follow_the_input_s_tracks() {
        use tb_psip::descriptor::{CaptionKind, ServiceNumber};
        let p = plan(
            "{ from = \"input_subtitles\", services = [ { language = \"eng\" }, \
             { language = \"spa\" } ] }",
        );
        let inbox = inbox_with(vec![Some(*b"spa")]);
        let mut r = Run::new(&p, Some(inbox.clone()));
        let spa = Lang::new("spa").unwrap();
        let cc3_svc2 = Services::NONE.with_608(Field::Two).with_dtvcc(2);
        for _ in 0..30 {
            r.picture(true, None);
        }
        // Spanish alone: on CC3 and service 2, its place, announced in its language
        assert_eq!(r.log, [(0, cc3_svc2)]);
        assert_eq!(r.langs, [vec![Lang::ENG, spa]]);
        let entries = |s: Services| -> Vec<(CaptionKind, Lang)> {
            crate::config::caption_services(s, &[Lang::ENG, spa])
                .into_iter()
                .map(|c| (c.kind, c.lang))
                .collect()
        };
        let n = |k| CaptionKind::Digital(ServiceNumber::new(k).unwrap());
        assert_eq!(
            entries(cc3_svc2),
            [
                (CaptionKind::Line21 { field2: true }, Lang::ENG),
                (n(2), spa)
            ]
        );
        // the English track comes: both, each in its language
        inbox.set_tracks(vec![Some(*b"spa"), Some(*b"eng")]);
        let k0 = r.k;
        let both = cc3_svc2.union(cc1_svc1());
        while r.log.last().map(|(_, s)| *s) != Some(both) {
            r.picture(true, None);
            assert!(r.k < k0 + 120, "{:?}", r.log);
        }
        r.picture(true, None);
        assert_eq!(r.feed.status().0, Some(Source::InputSubtitles));
        assert_eq!(
            entries(both),
            [
                (CaptionKind::Line21 { field2: false }, Lang::ENG),
                (n(1), Lang::ENG),
                (n(2), spa)
            ]
        );
    }
}
