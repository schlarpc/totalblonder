//! Mode control with hysteresis, shared by the video and audio gates, and the events and
//! status that say why a stream is transcoded.
//!
//! ```text
//!   Ineligible ──(eligible again)──► Transcoding ──(compliant for `hysteresis`)──► Passing
//!        ▲                              ▲  │                                          │
//!        └──(wrong codec or format)─────┘  └──◄──(a group refused or missing, a slip, ──┘
//!                                               the input ended or changed)
//! ```
//!
//! An event ([`ModeEvent`]) is made when the mode changes or when a rule joins the set of
//! reasons: a server logs one line per event, not one per group. The set is every rule that
//! refused the stream since it last passed or was last compliant for the hysteresis: a reason
//! that comes and goes within the hysteresis stays in it, with its count and where it was
//! first and last seen, so an input refused now and then says so once, not at every refusal
//! and every clearing. The set clears when the stream has been compliant for the hysteresis;
//! the line into passthrough says so (or a `cleared` line, when the stream then waits without
//! a line of its own). [`Status`] is the same picture at any moment, with every refusal
//! counted by rule, for a state API and metrics.

use tb_timeline::Ticks27;

use crate::rules::{Reason, RuleId};

/// Where a stream's pictures or frames come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mode {
    /// The input can never be passed through as it is (codec or format not the program's,
    /// or the program inserts its own captions). The encoder feeds the program.
    Ineligible,
    /// The encoder feeds the program; the gate verifies the input and counts how long it has
    /// been compliant.
    Transcoding,
    /// The input's access units go on air.
    Passing,
}

impl Mode {
    /// `ineligible`, `transcoding`, `passing`.
    pub fn name(self) -> &'static str {
        match self {
            Mode::Ineligible => "ineligible",
            Mode::Transcoding => "transcoding",
            Mode::Passing => "passing",
        }
    }

    /// A number for a gauge: 0 ineligible, 1 transcoding, 2 passing.
    pub fn gauge(self) -> u8 {
        match self {
            Mode::Ineligible => 0,
            Mode::Transcoding => 1,
            Mode::Passing => 2,
        }
    }
}

/// Why an event was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Cause {
    /// The input cannot be passed through (codec, format, captions).
    Ineligible,
    /// The input became eligible: verification starts.
    Eligible,
    /// A group (or frame) was refused: the reasons say why.
    Refused,
    /// The reasons cleared: the input is compliant and the hysteresis is running.
    Cleared,
    /// The input was compliant long enough: passthrough starts.
    Compliant,
    /// The hold left its bounds (the producer's clock): a short excursion through the encoder
    /// and a new anchor.
    Slip,
    /// The input ended.
    InputEnded,
    /// The input announced new streams.
    StreamChanged,
    /// The server holds passthrough off for a reason of its own (the program's source is not
    /// the live input, a switch could not be carried out in time, ...): the reason says which.
    Blocked,
    /// The stream is compliant frame by frame and waits for a check that needs time (its
    /// loudness measured long enough): the reason says how far it is.
    Waiting,
}

impl Cause {
    /// A short name for logs.
    pub fn name(self) -> &'static str {
        match self {
            Cause::Ineligible => "ineligible",
            Cause::Eligible => "eligible",
            Cause::Refused => "refused",
            Cause::Cleared => "cleared",
            Cause::Compliant => "compliant",
            Cause::Slip => "slip",
            Cause::InputEnded => "input_ended",
            Cause::StreamChanged => "stream_changed",
            Cause::Blocked => "blocked",
            Cause::Waiting => "waiting",
        }
    }
}

/// Counters of a gate since it was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stats {
    /// Groups (audio: syncframes) seen whole.
    pub units_seen: u64,
    /// … that passed every check.
    pub units_compliant: u64,
    /// … that were refused.
    pub units_refused: u64,
    /// … released toward the multiplexer.
    pub units_released: u64,
    /// Access units released (video).
    pub aus_released: u64,
    /// Slips.
    pub slips: u64,
    /// Changes of mode.
    pub mode_changes: u64,
}

/// One change of mode or of the set of reasons: one log line.
#[derive(Debug, Clone, PartialEq)]
pub struct ModeEvent {
    /// The stream, as the gate was named (`video`, `audio.1`, …).
    pub stream: String,
    /// When, on the caller's clock.
    pub at: Ticks27,
    /// Mode before.
    pub from: Mode,
    /// Mode after (equal to `from` when only the reasons changed).
    pub to: Mode,
    /// Why.
    pub cause: Cause,
    /// Every current reason (empty when the stream is compliant).
    pub reasons: Vec<Reason>,
    /// How long the input has been compliant without a break, in stream time.
    pub compliant_for: Ticks27,
    /// How long it must be before it is passed through.
    pub needed: Ticks27,
    /// Counters.
    pub stats: Stats,
}

impl std::fmt::Display for ModeEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {} -> {} ({}), compliant for {} ms of {} ms",
            self.stream,
            self.from.name(),
            self.to.name(),
            self.cause.name(),
            self.compliant_for.0 / 27_000,
            self.needed.0 / 27_000
        )?;
        for r in &self.reasons {
            write!(f, "; {r}")?;
        }
        Ok(())
    }
}

/// A gate's state, for a state API and metrics.
#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    /// The mode.
    pub mode: Mode,
    /// Since when (caller's clock).
    pub since: Ticks27,
    /// The current reasons.
    pub reasons: Vec<Reason>,
    /// How long the input has been compliant without a break.
    pub compliant_for: Ticks27,
    /// How long it must be.
    pub needed: Ticks27,
    /// Counters.
    pub stats: Stats,
    /// The hold's slack at the last unit verified in a run: how long before its release
    /// deadline it was complete (a slip comes below `min_slack`).
    pub slack: Option<Ticks27>,
    /// How much deeper the hold is than at its run's start (a slip comes above `max_drift`;
    /// negative: shallower).
    pub drift: Option<Ticks27>,
    /// Audio: where the last frame verified in a run is against its pictures on air: against
    /// its place on the program's map, less the middle of where those pictures are shown
    /// (`placement`; positive: the sound behind its pictures; negative: ahead). The lip-sync
    /// error of passed sound.
    pub sync: Option<Ticks27>,
    /// Units refused by each rule (its id) since the gate was made, every one counted, also
    /// those no event said.
    pub refusals: Vec<(String, u64)>,
    /// Audio with a measured dialnorm policy: the measured loudness and the dialnorm it is
    /// judged against ([`crate::loudness`]).
    pub loudness: Option<crate::loudness::LoudnessStatus>,
    /// Audio: where the program's pictures are shown against their places on its map, the
    /// least and the greatest offset (`crate::AudioGate::set_placement`); `sync` is against
    /// the middle of it.
    pub placement: Option<(Ticks27, Ticks27)>,
}

/// The most rules a stream's refusal tally keeps apart; the rest count under the last.
const MAX_TALLY: usize = 128;

/// The mode, the reasons and the hysteresis.
#[derive(Debug, Clone)]
pub(crate) struct ModeControl {
    label: String,
    mode: Mode,
    since: Ticks27,
    /// Why the stream is not passing: every rule that refused it since it last passed or was
    /// last compliant for the hysteresis, each with its count and where it was first and last
    /// seen. A reason that comes and goes within the hysteresis stays in the set.
    reasons: Vec<Reason>,
    /// Reasons that refuse nothing: the stream is compliant but cannot be switched now
    /// (waiting for a closed group, for the switch's room, or held off by the server). They
    /// stay until the condition goes, so a stream that waits says so once, not every group.
    notes: Vec<Reason>,
    /// The server holds passthrough off for this reason (a block). It is said when it ends
    /// passthrough or when it is what keeps a compliant stream from passing, not before: a
    /// stream waiting at startup for its input to go on air is not news. The status shows
    /// it always.
    held: Option<Reason>,
    /// The reasons were cleared by the hysteresis running out, and no event has said so.
    cleared: bool,
    good: Ticks27,
    need: Ticks27,
    hysteresis: Ticks27,
    resume: Ticks27,
    max_reasons: usize,
    pub(crate) stats: Stats,
    /// (slack, drift) of the last unit verified in a run.
    pub(crate) depth: Option<(Ticks27, Ticks27)>,
    /// The sound's offset from its pictures on air at the last frame verified in a run.
    pub(crate) sync: Option<Ticks27>,
    /// Where the pictures were placed then.
    pub(crate) placement: Option<(Ticks27, Ticks27)>,
    /// Units refused by each rule since the gate was made.
    tally: Vec<(String, u64)>,
}

impl ModeControl {
    pub(crate) fn new(label: String, hysteresis: Ticks27, resume: Ticks27, max: usize) -> Self {
        Self {
            label,
            mode: Mode::Transcoding,
            since: Ticks27(0),
            reasons: Vec::new(),
            notes: Vec::new(),
            held: None,
            cleared: false,
            good: Ticks27(0),
            need: hysteresis,
            hysteresis,
            resume,
            max_reasons: max.max(1),
            stats: Stats::default(),
            depth: None,
            sync: None,
            placement: None,
            tally: Vec::new(),
        }
    }

    pub(crate) fn mode(&self) -> Mode {
        self.mode
    }

    /// Every current reason: the refusals, then the notes.
    fn all(&self) -> Vec<Reason> {
        let mut v = self.reasons.clone();
        v.extend(self.notes.iter().cloned());
        v
    }

    pub(crate) fn status(&self) -> Status {
        let mut reasons = self.all();
        if let Some(h) = self.held.as_ref()
            && !reasons.iter().any(|r| r.rule == h.rule)
        {
            reasons.push(h.clone());
        }
        Status {
            mode: self.mode,
            since: self.since,
            reasons,
            compliant_for: self.good,
            needed: self.need,
            stats: self.stats,
            slack: self.depth.map(|d| d.0),
            drift: self.depth.map(|d| d.1),
            sync: self.sync,
            refusals: self.tally.clone(),
            loudness: None,
            placement: self.placement,
        }
    }

    fn event(&mut self, now: Ticks27, to: Mode, cause: Cause) -> ModeEvent {
        let from = self.mode;
        if from != to {
            self.mode = to;
            self.since = now;
            self.stats.mode_changes += 1;
        }
        // (an event says what is current: a clearing not yet said is in it)
        self.cleared = false;
        ModeEvent {
            stream: self.label.clone(),
            at: now,
            from,
            to,
            cause,
            reasons: self.all(),
            compliant_for: self.good,
            needed: self.need,
            stats: self.stats,
        }
    }

    /// Counts each reason's units against its rule.
    fn count(&mut self, reasons: &[Reason]) {
        for r in reasons {
            let n = r.count.max(1);
            if let Some(t) = self.tally.iter_mut().find(|t| t.0 == r.rule.id) {
                t.1 = t.1.saturating_add(n);
            } else if self.tally.len() < MAX_TALLY {
                self.tally.push((r.rule.id.clone(), n));
            } else if let Some(t) = self.tally.last_mut() {
                t.1 = t.1.saturating_add(n);
            }
        }
    }

    /// Replaces the reasons; true if the set of rules changed. Reasons already current keep
    /// where they were first seen and add to their count.
    fn set_reasons(&mut self, new: Vec<Reason>) -> bool {
        let ids = |v: &[Reason]| {
            let mut ids: Vec<RuleId> = v.iter().map(|r| r.rule.clone()).collect();
            ids.sort();
            ids.dedup();
            ids
        };
        let changed = ids(&self.reasons) != ids(&new);
        let old = std::mem::take(&mut self.reasons);
        if !changed {
            self.reasons = old;
        }
        self.add_reasons(new) || changed
    }

    /// Adds reasons to the set: a rule already in it adds to its count and moves its last
    /// place; true if a rule joined the set.
    fn add_reasons(&mut self, new: Vec<Reason>) -> bool {
        let mut grew = false;
        for r in new {
            if let Some(m) = self.reasons.iter_mut().find(|m| m.rule == r.rule) {
                m.count = m.count.saturating_add(r.count);
                m.last = r.last;
                continue;
            }
            if self.reasons.len() >= self.max_reasons {
                continue;
            }
            self.reasons.push(r);
            grew = true;
        }
        grew
    }

    /// The input cannot be passed through. An event only when this is news: the stream was
    /// not ineligible, or for other reasons or other observed values (a new format).
    pub(crate) fn ineligible(&mut self, now: Ticks27, reasons: Vec<Reason>) -> Option<ModeEvent> {
        self.good = Ticks27(0);
        self.count(&reasons);
        let same = self.mode == Mode::Ineligible
            && self.reasons.len() == reasons.len()
            && self
                .reasons
                .iter()
                .zip(&reasons)
                .all(|(a, b)| a.rule == b.rule && a.observed == b.observed);
        if same {
            for (a, b) in self.reasons.iter_mut().zip(&reasons) {
                a.count = a.count.saturating_add(b.count);
                a.last = b.last;
            }
            return None;
        }
        self.reasons = reasons;
        self.reasons.truncate(self.max_reasons);
        Some(self.event(now, Mode::Ineligible, Cause::Ineligible))
    }

    /// The server holds passthrough off: a passing stream leaves for `reason` (an event); a
    /// stream that is not passing keeps it, silently until it would otherwise pass
    /// ([`ModeControl::held_off`]). The hysteresis keeps counting: the stream itself is
    /// compliant.
    pub(crate) fn block(&mut self, now: Ticks27, reason: Reason) -> Option<ModeEvent> {
        self.held = Some(reason.clone());
        if self.mode == Mode::Passing {
            self.count(std::slice::from_ref(&reason));
            self.notes.retain(|r| r.rule != reason.rule);
            self.notes.push(reason);
            return Some(self.event(now, Mode::Transcoding, Cause::Blocked));
        }
        None
    }

    /// The block is lifted (silently: the next change says what is current).
    pub(crate) fn unblock(&mut self, rule: &RuleId) {
        if self.held.as_ref().is_some_and(|h| &h.rule == rule) {
            self.held = None;
        }
        self.unnote(rule);
    }

    /// The stream is compliant long enough to pass and the block is what keeps it off: said
    /// once (an event the first time).
    pub(crate) fn held_off(&mut self, now: Ticks27) -> Option<ModeEvent> {
        let r = self.held.clone()?;
        self.note_with(now, r, Cause::Blocked)
    }

    /// The stream is compliant frame by frame and waits for a check that needs time: said
    /// once (an event the first time), not counted as a refusal. The note stays until
    /// [`ModeControl::unnote`] or passthrough starts.
    pub(crate) fn wait(&mut self, now: Ticks27, reason: Reason) -> Option<ModeEvent> {
        if let Some(n) = self.notes.iter_mut().find(|r| r.rule == reason.rule) {
            n.count = n.count.saturating_add(1);
            n.observed = reason.observed;
            n.last = reason.last;
            return None;
        }
        if self.notes.len() >= self.max_reasons {
            return None;
        }
        self.notes.push(reason);
        Some(self.event(now, self.mode, Cause::Waiting))
    }

    /// The input is eligible again: back to verifying.
    pub(crate) fn eligible(&mut self, now: Ticks27) -> Option<ModeEvent> {
        if self.mode != Mode::Ineligible {
            return None;
        }
        self.reasons.clear();
        self.good = Ticks27(0);
        self.need = self.hysteresis;
        Some(self.event(now, Mode::Transcoding, Cause::Eligible))
    }

    /// A unit was refused (or the stream left passthrough for `cause`). The hysteresis
    /// starts again. The reasons join the set: an event when the mode changes or a rule
    /// joins it, not when one already in it is seen again.
    pub(crate) fn refused(
        &mut self,
        now: Ticks27,
        reasons: Vec<Reason>,
        cause: Cause,
    ) -> Option<ModeEvent> {
        self.stats.units_refused += 1;
        self.good = Ticks27(0);
        if cause == Cause::Slip {
            self.stats.slips += 1;
            self.need = self.resume;
        } else {
            self.need = self.hysteresis;
        }
        self.count(&reasons);
        let grew = self.add_reasons(reasons);
        let to = match self.mode {
            Mode::Ineligible => Mode::Ineligible,
            _ => Mode::Transcoding,
        };
        if to == self.mode && !grew {
            return None;
        }
        Some(self.event(now, to, cause))
    }

    /// Passthrough ends without a refused unit (a slip after a released group, the input
    /// ended): the reason says why.
    pub(crate) fn leave(&mut self, now: Ticks27, reason: Reason, cause: Cause) -> ModeEvent {
        self.good = Ticks27(0);
        if cause == Cause::Slip {
            self.stats.slips += 1;
            self.need = self.resume;
        } else {
            self.need = self.hysteresis;
        }
        self.count(std::slice::from_ref(&reason));
        self.set_reasons(vec![reason]);
        let to = match self.mode {
            Mode::Ineligible => Mode::Ineligible,
            _ => Mode::Transcoding,
        };
        self.event(now, to, cause)
    }

    /// A unit of `duration` (stream time) passed every check. True once the stream has been
    /// compliant long enough; then the reasons are cleared (silently: the line that follows,
    /// into passthrough or why it waits, says so; else [`ModeControl::settle`]).
    pub(crate) fn compliant(&mut self, duration: Ticks27) -> bool {
        self.stats.units_compliant += 1;
        self.good = Ticks27(self.good.0.saturating_add(duration.0.max(0)));
        let enough = self.good.0 >= self.need.0;
        if enough && !self.reasons.is_empty() {
            self.reasons.clear();
            self.cleared = true;
        }
        enough
    }

    /// After a unit: if the reasons were cleared and no event said so (the stream did not go
    /// into passthrough and did not say why it waits), one `cleared` event.
    pub(crate) fn settle(&mut self, now: Ticks27) -> Option<ModeEvent> {
        self.cleared
            .then(|| self.event(now, self.mode, Cause::Cleared))
    }

    /// Passthrough starts.
    pub(crate) fn enter(&mut self, now: Ticks27) -> ModeEvent {
        self.reasons.clear();
        self.notes.clear();
        self.event(now, Mode::Passing, Cause::Compliant)
    }

    /// Notes a unit released toward the multiplexer.
    pub(crate) fn released(&mut self, aus: u64) {
        self.stats.units_released += 1;
        self.stats.aus_released = self.stats.aus_released.saturating_add(aus);
    }

    /// Adds a reason that does not refuse anything (the stream is compliant but cannot be
    /// switched yet): the hysteresis keeps counting. An event only when the set of notes
    /// changes; the note stays until [`ModeControl::unnote`] or passthrough starts.
    pub(crate) fn note(&mut self, now: Ticks27, reason: Reason) -> Option<ModeEvent> {
        self.note_with(now, reason, Cause::Refused)
    }

    /// [`ModeControl::note`], with the cause the event gives.
    fn note_with(&mut self, now: Ticks27, reason: Reason, cause: Cause) -> Option<ModeEvent> {
        if let Some(n) = self.notes.iter_mut().find(|r| r.rule == reason.rule) {
            n.count = n.count.saturating_add(1);
            return None;
        }
        if self.notes.len() >= self.max_reasons {
            return None;
        }
        self.count(std::slice::from_ref(&reason));
        self.notes.push(reason);
        Some(self.event(now, self.mode, cause))
    }

    /// The condition of a note went away (silently: the next change says what is current).
    pub(crate) fn unnote(&mut self, rule: &RuleId) {
        self.notes.retain(|r| &r.rule != rule);
    }

    /// The hysteresis counts from zero (a new anchor, a new run) without a reason.
    pub(crate) fn restart_count(&mut self) {
        self.good = Ticks27(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::Rule;

    fn ctl() -> ModeControl {
        ModeControl::new(
            "video".into(),
            Ticks27::from_secs(10),
            Ticks27::from_secs(3),
            8,
        )
    }

    #[test]
    fn hysteresis_then_passing_then_one_event_per_change() {
        let mut c = ctl();
        let t = Ticks27::from_secs;
        let half = Ticks27::from_ms(500);
        // compliant for 9.5 s: not yet
        for _ in 0..19 {
            assert!(!c.compliant(half));
        }
        assert!(c.compliant(half));
        let ev = c.enter(t(20));
        assert_eq!(
            (ev.from, ev.to, ev.cause),
            (Mode::Transcoding, Mode::Passing, Cause::Compliant)
        );
        // a refusal: one event; the same rule again: none; another rule: one
        let r = || Reason::gate(Rule::RateCeiling, "9 Mbit/s", "8 Mbit/s");
        let ev = c.refused(t(21), vec![r()], Cause::Refused).unwrap();
        assert_eq!(ev.to, Mode::Transcoding);
        assert!(c.refused(t(22), vec![r()], Cause::Refused).is_none());
        assert_eq!(c.status().reasons[0].count, 2);
        let ev = c.refused(
            t(23),
            vec![Reason::gate(Rule::Loss, "x", "y")],
            Cause::Refused,
        );
        assert!(ev.is_some());
        // compliant again: the reasons stay for the hysteresis, then clear, said once
        for i in 0..19 {
            assert!(!c.compliant(half));
            assert!(c.settle(t(24 + i)).is_none());
        }
        assert_eq!(c.status().reasons.len(), 2);
        assert!(c.compliant(half));
        assert!(c.status().reasons.is_empty());
        assert_eq!(c.settle(t(44)).unwrap().cause, Cause::Cleared);
        assert!(c.compliant(half));
        assert!(c.settle(t(45)).is_none());
        // every refusal counted by rule
        assert_eq!(
            c.status().refusals,
            vec![
                ("PT-RATE-CEILING".to_string(), 2),
                ("PT-LOSS".to_string(), 1)
            ]
        );
    }

    /// A reason that comes and goes within the hysteresis (a refused frame now and then) is
    /// one line, with its count and where it was first and last seen, not a refused line and
    /// a cleared line each time.
    #[test]
    fn a_reason_that_comes_and_goes_is_said_once() {
        let mut c = ctl();
        let frame = Ticks27::from_ms(32);
        let mut events = Vec::new();
        for k in 0..6_000u64 {
            let at = Ticks27(k as i64 * frame.0);
            // a continuity refusal every 4 s
            if k % 125 == 0 {
                let r = Reason::gate(Rule::AudioContinuity, "a gap", "none").at(crate::At {
                    group: Some(k),
                    au: None,
                });
                events.extend(c.refused(at, vec![r], Cause::Refused));
            } else {
                c.compliant(frame);
            }
            events.extend(c.settle(at));
        }
        assert_eq!(events.len(), 1, "{events:?}");
        let st = c.status();
        assert_eq!(st.reasons[0].count, 48);
        assert_eq!(st.reasons[0].at.group, Some(0));
        assert_eq!(st.reasons[0].last.group, Some(5875));
        assert_eq!(st.stats.units_refused, 48);
    }

    #[test]
    fn ineligible_is_said_once() {
        let mut c = ctl();
        let r = || Reason::gate(Rule::Codec, "H.264", "MPEG-2");
        assert!(c.ineligible(Ticks27(0), vec![r()]).is_some());
        assert!(c.ineligible(Ticks27(1), vec![r()]).is_none());
        assert_eq!(c.mode(), Mode::Ineligible);
        assert_eq!(c.eligible(Ticks27(2)).unwrap().to, Mode::Transcoding);
    }

    #[test]
    fn a_slip_needs_only_the_short_resume() {
        let mut c = ctl();
        c.enter(Ticks27(0));
        let ev = c.leave(
            Ticks27(1),
            Reason::gate(Rule::SlipDeep, "a", "b"),
            Cause::Slip,
        );
        assert_eq!(ev.needed, Ticks27::from_secs(3));
        assert_eq!(c.status().stats.slips, 1);
    }
}
