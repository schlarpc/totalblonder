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
//! An event ([`ModeEvent`]) is made when the mode changes or when the set of reasons changes
//! (which rules, not how often): a server logs one line per event, not one per group. The
//! reasons carry counts that grow while they stay the same. [`Status`] is the same picture at
//! any moment, for a state API and metrics.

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
    /// Audio: where the last frame verified in a run is against its place on the program's
    /// map (positive: the sound behind its pictures; negative: ahead). The lip-sync error of
    /// passed sound.
    pub sync: Option<Ticks27>,
}

/// The mode, the reasons and the hysteresis.
#[derive(Debug, Clone)]
pub(crate) struct ModeControl {
    label: String,
    mode: Mode,
    since: Ticks27,
    reasons: Vec<Reason>,
    /// Reasons that refuse nothing: the stream is compliant but cannot be switched now
    /// (waiting for a closed group, for the switch's room, or blocked by the server). They
    /// stay until the condition goes, so a stream that waits says so once, not every group.
    notes: Vec<Reason>,
    good: Ticks27,
    need: Ticks27,
    hysteresis: Ticks27,
    resume: Ticks27,
    max_reasons: usize,
    pub(crate) stats: Stats,
    /// (slack, drift) of the last unit verified in a run.
    pub(crate) depth: Option<(Ticks27, Ticks27)>,
    /// The sound's offset from the program's map at the last frame verified in a run.
    pub(crate) sync: Option<Ticks27>,
}

impl ModeControl {
    pub(crate) fn new(label: String, hysteresis: Ticks27, resume: Ticks27, max: usize) -> Self {
        Self {
            label,
            mode: Mode::Transcoding,
            since: Ticks27(0),
            reasons: Vec::new(),
            notes: Vec::new(),
            good: Ticks27(0),
            need: hysteresis,
            hysteresis,
            resume,
            max_reasons: max.max(1),
            stats: Stats::default(),
            depth: None,
            sync: None,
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
        Status {
            mode: self.mode,
            since: self.since,
            reasons: self.all(),
            compliant_for: self.good,
            needed: self.need,
            stats: self.stats,
            slack: self.depth.map(|d| d.0),
            drift: self.depth.map(|d| d.1),
            sync: self.sync,
        }
    }

    fn event(&mut self, now: Ticks27, to: Mode, cause: Cause) -> ModeEvent {
        let from = self.mode;
        if from != to {
            self.mode = to;
            self.since = now;
            self.stats.mode_changes += 1;
        }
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
        let mut merged: Vec<Reason> = Vec::new();
        for r in new {
            if let Some(m) = merged.iter_mut().find(|m| m.rule == r.rule) {
                m.count = m.count.saturating_add(r.count);
                continue;
            }
            if merged.len() >= self.max_reasons {
                continue;
            }
            match self.reasons.iter().find(|o| o.rule == r.rule) {
                Some(old) if !changed => merged.push(Reason {
                    count: old.count.saturating_add(r.count),
                    at: old.at,
                    ..r
                }),
                _ => merged.push(r),
            }
        }
        self.reasons = merged;
        changed
    }

    /// The input cannot be passed through. An event only when this is news.
    pub(crate) fn ineligible(&mut self, now: Ticks27, reasons: Vec<Reason>) -> Option<ModeEvent> {
        self.good = Ticks27(0);
        let changed = self.set_reasons(reasons);
        if self.mode == Mode::Ineligible && !changed {
            return None;
        }
        Some(self.event(now, Mode::Ineligible, Cause::Ineligible))
    }

    /// The server holds passthrough off: a passing stream leaves for `reason` (an event), a
    /// stream that is not passing notes it (an event when it is news). The hysteresis keeps
    /// counting: the stream itself is compliant.
    pub(crate) fn block(&mut self, now: Ticks27, reason: Reason) -> Option<ModeEvent> {
        if self.mode == Mode::Passing {
            self.notes.retain(|r| r.rule != reason.rule);
            self.notes.push(reason);
            return Some(self.event(now, Mode::Transcoding, Cause::Blocked));
        }
        self.note_with(now, reason, Cause::Blocked)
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
    /// starts again.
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
        let changed = self.set_reasons(reasons);
        let to = match self.mode {
            Mode::Ineligible => Mode::Ineligible,
            _ => Mode::Transcoding,
        };
        if to == self.mode && !changed {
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
        self.set_reasons(vec![reason]);
        let to = match self.mode {
            Mode::Ineligible => Mode::Ineligible,
            _ => Mode::Transcoding,
        };
        self.event(now, to, cause)
    }

    /// A unit of `duration` (stream time) passed every check. Returns an event if this cleared
    /// the reasons, and whether the stream has now been compliant long enough.
    pub(crate) fn compliant(
        &mut self,
        now: Ticks27,
        duration: Ticks27,
    ) -> (Option<ModeEvent>, bool) {
        self.stats.units_compliant += 1;
        self.good = Ticks27(self.good.0.saturating_add(duration.0.max(0)));
        let ev = if self.reasons.is_empty() {
            None
        } else {
            self.reasons.clear();
            Some(self.event(now, self.mode, Cause::Cleared))
        };
        (ev, self.good.0 >= self.need.0)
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
        for i in 0..19 {
            let (ev, ok) = c.compliant(t(i), half);
            assert!(ev.is_none() && !ok);
        }
        let (_, ok) = c.compliant(t(19), half);
        assert!(ok);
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
        // compliant again: the reasons clear once
        let (ev, _) = c.compliant(t(24), half);
        assert_eq!(ev.unwrap().cause, Cause::Cleared);
        let (ev, _) = c.compliant(t(25), half);
        assert!(ev.is_none());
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
