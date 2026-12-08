//! The operator's alarms and the event log (SPEC §13.7): what the server raises from the
//! conditions it knows, how a person acknowledges it, and a bounded log of what happened.
//!
//! **Alarms** follow the alarm states of ANSI/ISA-18.2 (§11.5, the alarm state transition
//! diagram), the sequence a control room's annunciator shows:
//!
//! | State | The condition | Acknowledged | The lamp |
//! |---|---|---|---|
//! | `new` (unacknowledged) | stands | no | flashes fast |
//! | `acknowledged` | stands | yes | steady |
//! | `cleared` (returned to normal, unacknowledged) | gone | no | flashes slowly |
//! | (gone from the list) | gone | yes | off |
//!
//! A condition that stands raises its alarm `new`. Acknowledged it is `acknowledged`; when the
//! condition goes it leaves the list. A condition that goes before anyone acknowledged it
//! leaves the alarm `cleared`, so a person still sees that it happened, until it is
//! acknowledged; if the condition comes back first, the alarm is `new` again (raised anew,
//! its count one more). A condition that becomes worse (its severity rises: a program on its
//! standby input that goes to the slate) raises its alarm `new` again, acknowledged or not:
//! what was acknowledged is not what stands now. A condition that stands and does not worsen
//! changes only the alarm's detail.
//!
//! Each raise gives the alarm a new `seq`. An acknowledgement may name it: one that names an
//! older one is refused ([`AckError::Changed`]), so a person never acknowledges a raise they
//! have not seen (the alarm was raised again between the page's last read and the click).
//!
//! The alarms live in memory and are not kept across a restart (SPEC §13.7 says why): the
//! conditions are evaluated again at the start, and one that still stands is raised `new`.
//!
//! **Events** are a ring of the last [`EVENTS_KEPT`], each with an id that only grows, read
//! from a given id on (`GET /api/events?since=`). The server's log still goes to OpenTelemetry
//! as before; an alarm raised, cleared or acknowledged is also said there.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// How bad a condition is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// To know about: nothing on the air is wrong because of it.
    Info,
    /// Something on the air is not as configured, and still on the air (a program on its
    /// standby input, a format stepped down).
    Minor,
    /// Something is off the air or about to be (a program on its slate, no decoder worker can
    /// be started, the modulator unreachable).
    Major,
}

impl Severity {
    /// Its name in the API.
    pub fn name(self) -> &'static str {
        match self {
            Severity::Info => "info",
            Severity::Minor => "minor",
            Severity::Major => "major",
        }
    }
}

/// An alarm's state (ISA-18.2; the module's table).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// The condition stands and nobody has acknowledged it.
    New,
    /// The condition stands and a person has acknowledged it.
    Acknowledged,
    /// The condition went before anyone acknowledged it.
    Cleared,
}

impl State {
    /// Its name in the API.
    pub fn name(self) -> &'static str {
        match self {
            State::New => "new",
            State::Acknowledged => "acknowledged",
            State::Cleared => "cleared",
        }
    }
}

/// A condition the server sees now, which stands while it is given to [`Book::sync`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Condition {
    /// The alarm's key: what the condition is about (`source:news`, `gpu`, `modulator:rf2`).
    pub key: String,
    /// How bad it is now.
    pub severity: Severity,
    /// The part of the plant it comes from (`program`, `gpu`, `decoder`, `modulator`,
    /// `config`, `selfcheck`, `output`).
    pub origin: &'static str,
    /// One line, for a person.
    pub title: String,
    /// What stands now, in more words.
    pub detail: String,
}

/// One alarm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alarm {
    /// The condition's key.
    pub key: String,
    /// Its severity as last raised or seen.
    pub severity: Severity,
    /// Where it comes from.
    pub origin: &'static str,
    /// One line.
    pub title: String,
    /// The detail as last seen.
    pub detail: String,
    /// Its state.
    pub state: State,
    /// This raise's number (one more for each raise of any alarm).
    pub seq: u64,
    /// When this raise was, Unix milliseconds.
    pub raised_ms: i64,
    /// When it was acknowledged, if it was since this raise.
    pub acknowledged_ms: Option<i64>,
    /// When the condition went, if it has.
    pub cleared_ms: Option<i64>,
    /// How many times it was raised while it was on the list (1 at first).
    pub count: u64,
}

impl Alarm {
    /// As the API gives it.
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "key": self.key,
            "severity": self.severity.name(),
            "origin": self.origin,
            "title": self.title,
            "detail": self.detail,
            "state": self.state.name(),
            "seq": self.seq,
            "raised_at_unix_ms": self.raised_ms,
            "acknowledged_at_unix_ms": self.acknowledged_ms,
            "cleared_at_unix_ms": self.cleared_ms,
            "count": self.count,
        })
    }
}

/// A change of an alarm, for the event log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// Raised: new on the list, raised again after it cleared, or worse than acknowledged.
    Raised(Alarm),
    /// The condition went (the alarm is `cleared`, or gone when it was acknowledged).
    Cleared(Alarm),
    /// A person acknowledged it (gone when it had cleared).
    Acknowledged(Alarm),
}

/// Why an acknowledgement was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AckError {
    /// No alarm has this key.
    NotFound,
    /// The alarm was raised again since the raise the acknowledgement names: its `seq` now.
    Changed(u64),
}

/// The alarms (the module's documentation has the rules).
#[derive(Debug, Clone, Default)]
pub struct Book {
    /// The alarms, the latest raise first.
    alarms: Vec<Alarm>,
    /// The last `seq` given.
    seq: u64,
}

impl Book {
    /// The alarms, the latest raise first.
    pub fn alarms(&self) -> &[Alarm] {
        &self.alarms
    }

    /// The alarm of `key`, if it is on the list.
    pub fn get(&self, key: &str) -> Option<&Alarm> {
        self.alarms.iter().find(|a| a.key == key)
    }

    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    /// The conditions that stand at `now_ms`, all of them: each raises or keeps its alarm,
    /// and an alarm whose condition is not among them clears. Returns what changed.
    pub fn sync(&mut self, standing: &[Condition], now_ms: i64) -> Vec<Change> {
        let mut out = Vec::new();
        for c in standing {
            out.extend(self.raise(c, now_ms));
        }
        for a in &mut self.alarms {
            if a.state != State::Cleared && !standing.iter().any(|c| c.key == a.key) {
                a.cleared_ms = Some(now_ms);
                let was = a.state;
                a.state = State::Cleared;
                out.push(Change::Cleared(a.clone()));
                if was == State::Acknowledged {
                    // (acknowledged and gone: off the list)
                    a.key.clear();
                }
            }
        }
        self.alarms.retain(|a| !a.key.is_empty());
        out
    }

    /// One condition that stands.
    fn raise(&mut self, c: &Condition, now_ms: i64) -> Option<Change> {
        let seq = self.seq + 1;
        let fresh = Alarm {
            key: c.key.clone(),
            severity: c.severity,
            origin: c.origin,
            title: c.title.clone(),
            detail: c.detail.clone(),
            state: State::New,
            seq,
            raised_ms: now_ms,
            acknowledged_ms: None,
            cleared_ms: None,
            count: 1,
        };
        let Some(i) = self.alarms.iter().position(|a| a.key == c.key) else {
            self.next_seq();
            self.alarms.insert(0, fresh.clone());
            return Some(Change::Raised(fresh));
        };
        let a = &mut self.alarms[i];
        let again = match a.state {
            // (back before anyone acknowledged that it went)
            State::Cleared => true,
            // (worse than what stands)
            State::New | State::Acknowledged => c.severity > a.severity,
        };
        a.title.clone_from(&c.title);
        a.detail.clone_from(&c.detail);
        a.origin = c.origin;
        if !again {
            // (better, or as bad: the detail changes, the state does not)
            a.severity = c.severity;
            return None;
        }
        let mut a = self.alarms.remove(i);
        a.severity = c.severity;
        a.state = State::New;
        a.seq = self.next_seq();
        a.raised_ms = now_ms;
        a.acknowledged_ms = None;
        a.cleared_ms = None;
        a.count += 1;
        self.alarms.insert(0, a.clone());
        Some(Change::Raised(a))
    }

    /// A person acknowledges the alarm of `key`; `seq`, when given, is the raise they saw.
    pub fn ack(
        &mut self,
        key: &str,
        seq: Option<u64>,
        now_ms: i64,
    ) -> Result<Vec<Change>, AckError> {
        let a = self.get(key).ok_or(AckError::NotFound)?;
        if let Some(s) = seq
            && s != a.seq
        {
            return Err(AckError::Changed(a.seq));
        }
        Ok(self.ack_where(|a| a.key == key, now_ms))
    }

    /// A person acknowledges every alarm, or those raised at or before `through` (a `seq`:
    /// what their page showed).
    pub fn ack_all(&mut self, through: Option<u64>, now_ms: i64) -> Vec<Change> {
        self.ack_where(|a| through.is_none_or(|t| a.seq <= t), now_ms)
    }

    fn ack_where(&mut self, which: impl Fn(&Alarm) -> bool, now_ms: i64) -> Vec<Change> {
        let mut out = Vec::new();
        for a in &mut self.alarms {
            if !which(a) {
                continue;
            }
            match a.state {
                State::New => {
                    a.state = State::Acknowledged;
                    a.acknowledged_ms = Some(now_ms);
                    out.push(Change::Acknowledged(a.clone()));
                }
                State::Cleared => {
                    a.acknowledged_ms = Some(now_ms);
                    out.push(Change::Acknowledged(a.clone()));
                    a.key.clear();
                }
                State::Acknowledged => {}
            }
        }
        self.alarms.retain(|a| !a.key.is_empty());
        out
    }
}

/// How many events the log keeps.
pub const EVENTS_KEPT: usize = 512;

/// What an event is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The server itself (its start).
    Server,
    /// An alarm raised, cleared or acknowledged.
    Alarm,
    /// A program's source changed (live, standby, slate).
    Source,
    /// The operator forced a program's source, or set it back to `auto`.
    Force,
    /// A program stepped to another format of its ladder.
    Format,
    /// An input came or went.
    Input,
    /// A reload or a write of the lineup.
    Reload,
    /// The modulator's supervisor: a write to the box, a pause.
    Modulator,
}

impl Kind {
    /// Its name in the API.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Server => "server",
            Kind::Alarm => "alarm",
            Kind::Source => "source",
            Kind::Force => "force",
            Kind::Format => "format",
            Kind::Input => "input",
            Kind::Reload => "reload",
            Kind::Modulator => "modulator",
        }
    }
}

/// How an event reads: `ok` is a return to how it should be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// Routine.
    Info,
    /// Back to normal.
    Ok,
    /// Something is not as configured.
    Minor,
    /// Something is off the air or about to be.
    Major,
}

impl Level {
    /// Its name in the API.
    pub fn name(self) -> &'static str {
        match self {
            Level::Info => "info",
            Level::Ok => "ok",
            Level::Minor => "minor",
            Level::Major => "major",
        }
    }

    fn of(s: Severity) -> Level {
        match s {
            Severity::Info => Level::Info,
            Severity::Minor => Level::Minor,
            Severity::Major => Level::Major,
        }
    }
}

/// One event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    /// 1, 2, … from the server's start.
    pub id: u64,
    /// When, Unix milliseconds.
    pub at_ms: i64,
    /// What it is about.
    pub kind: Kind,
    /// How it reads.
    pub level: Level,
    /// One line, for a person.
    pub text: String,
    /// The alarm's key, or the program or input it is about.
    pub key: Option<String>,
}

impl Event {
    /// As the API gives it.
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "at_unix_ms": self.at_ms,
            "kind": self.kind.name(),
            "level": self.level.name(),
            "text": self.text,
            "key": self.key,
        })
    }
}

/// The last [`EVENTS_KEPT`] events.
#[derive(Debug, Clone, Default)]
pub struct Events {
    ring: VecDeque<Event>,
    last: u64,
}

impl Events {
    /// Adds an event; returns its id.
    pub fn push(
        &mut self,
        at_ms: i64,
        kind: Kind,
        level: Level,
        text: String,
        key: Option<String>,
    ) -> u64 {
        self.last += 1;
        if self.ring.len() == EVENTS_KEPT {
            self.ring.pop_front();
        }
        self.ring.push_back(Event {
            id: self.last,
            at_ms,
            kind,
            level,
            text,
            key,
        });
        self.last
    }

    /// The id of the last event (0: none yet).
    pub fn last(&self) -> u64 {
        self.last
    }

    /// The events after `since`, the oldest first, and whether some after it are no longer
    /// kept.
    pub fn since(&self, since: u64) -> (Vec<&Event>, bool) {
        let lost = self.ring.front().is_some_and(|e| e.id > since + 1);
        (self.ring.iter().filter(|e| e.id > since).collect(), lost)
    }
}

/// The alarms and the events of a running server, shared by the threads that raise, log and
/// read them (the watcher, the modulator's supervisor, the control API).
#[derive(Debug, Clone, Default)]
pub struct Operator(Arc<Mutex<(Book, Events)>>);

/// The time now, Unix milliseconds.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

impl Operator {
    fn lock(&self) -> std::sync::MutexGuard<'_, (Book, Events)> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Logs an event now; returns its id.
    pub fn event(
        &self,
        kind: Kind,
        level: Level,
        text: impl Into<String>,
        key: Option<String>,
    ) -> u64 {
        self.lock().1.push(now_ms(), kind, level, text.into(), key)
    }

    /// The conditions that stand now ([`Book::sync`]); each change is logged, as an event and
    /// in the server's log.
    pub fn sync(&self, standing: &[Condition]) {
        self.sync_at(standing, now_ms());
    }

    /// [`Operator::sync`] at `now_ms`.
    pub fn sync_at(&self, standing: &[Condition], now_ms: i64) {
        let mut g = self.lock();
        let changes = g.0.sync(standing, now_ms);
        log(&mut g.1, &changes, now_ms);
    }

    /// `POST /api/alarms/{key}/ack[?seq=]`.
    pub fn ack(&self, key: &str, seq: Option<u64>) -> Result<(), AckError> {
        let now = now_ms();
        let mut g = self.lock();
        let changes = g.0.ack(key, seq, now)?;
        log(&mut g.1, &changes, now);
        Ok(())
    }

    /// `POST /api/alarms/ack[?through=]`: how many were acknowledged.
    pub fn ack_all(&self, through: Option<u64>) -> usize {
        let now = now_ms();
        let mut g = self.lock();
        let changes = g.0.ack_all(through, now);
        log(&mut g.1, &changes, now);
        changes.len()
    }

    /// The alarms now.
    pub fn alarms(&self) -> Vec<Alarm> {
        self.lock().0.alarms().to_vec()
    }

    /// The id of the last event.
    pub fn last_event(&self) -> u64 {
        self.lock().1.last()
    }

    /// `GET /api/alarms`: the list, the latest raise first, with the counts by state.
    pub fn alarms_json(&self) -> serde_json::Value {
        alarms_json(&self.lock().0)
    }

    /// `GET /api/events?since=`.
    pub fn events_json(&self, since: u64) -> serde_json::Value {
        let g = self.lock();
        let (events, lost) = g.1.since(since);
        serde_json::json!({
            "events": events.iter().map(|e| e.json()).collect::<Vec<_>>(),
            "last": g.1.last(),
            "lost": lost,
            "kept": EVENTS_KEPT,
        })
    }
}

/// The alarms document of `book`.
pub fn alarms_json(book: &Book) -> serde_json::Value {
    let count = |s: State| book.alarms().iter().filter(|a| a.state == s).count();
    serde_json::json!({
        "alarms": book.alarms().iter().map(Alarm::json).collect::<Vec<_>>(),
        "new": count(State::New),
        "acknowledged": count(State::Acknowledged),
        "cleared": count(State::Cleared),
    })
}

/// Logs `changes` as events and in the server's log.
fn log(events: &mut Events, changes: &[Change], now_ms: i64) {
    for c in changes {
        let (a, level, text) = match c {
            Change::Raised(a) => (
                a,
                Level::of(a.severity),
                format!("alarm: {}: {}", a.title, a.detail),
            ),
            Change::Cleared(a) => (a, Level::Ok, format!("alarm cleared: {}", a.title)),
            Change::Acknowledged(a) => (a, Level::Info, format!("alarm acknowledged: {}", a.title)),
        };
        match c {
            Change::Raised(_) if a.severity != Severity::Info => {
                tracing::warn!(key = a.key, severity = a.severity.name(), "{text}")
            }
            _ => tracing::info!(key = a.key, "{text}"),
        }
        events.push(now_ms, Kind::Alarm, level, text, Some(a.key.clone()));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]
mod tests {
    use super::*;

    fn cond(key: &str, severity: Severity) -> Condition {
        Condition {
            key: key.into(),
            severity,
            origin: "program",
            title: format!("{key} title"),
            detail: format!("{key} detail"),
        }
    }

    fn state(b: &Book, key: &str) -> Option<State> {
        b.get(key).map(|a| a.state)
    }

    /// Every transition of the module's table, in both directions: a condition raises its
    /// alarm new; it stays new while it stands; acknowledged it is steady and leaves the list
    /// when the condition goes; gone before an acknowledgement it is cleared (ringback) until
    /// acknowledged, and new again if the condition comes back first; an acknowledged alarm
    /// whose condition comes back after it left is new again with a count of 1.
    #[test]
    fn raise_ack_clear_ringback_reraise() {
        let mut b = Book::default();
        let c = cond("source:news", Severity::Minor);
        // raise
        let ch = b.sync(std::slice::from_ref(&c), 10);
        assert!(matches!(&ch[..], [Change::Raised(a)] if a.state == State::New && a.seq == 1));
        // it stands: nothing changes, the seq stays
        assert!(b.sync(std::slice::from_ref(&c), 20).is_empty());
        assert_eq!(
            (state(&b, "source:news"), b.alarms()[0].seq),
            (Some(State::New), 1)
        );
        // acknowledged: steady
        let ch = b.ack("source:news", Some(1), 30).unwrap();
        assert!(matches!(&ch[..], [Change::Acknowledged(_)]));
        assert_eq!(state(&b, "source:news"), Some(State::Acknowledged));
        assert_eq!(b.alarms()[0].acknowledged_ms, Some(30));
        // a second acknowledgement changes nothing
        assert!(b.ack("source:news", None, 31).unwrap().is_empty());
        // it stands, acknowledged: nothing
        assert!(b.sync(std::slice::from_ref(&c), 40).is_empty());
        // the condition goes: off the list (acknowledged)
        let ch = b.sync(&[], 50);
        assert!(matches!(&ch[..], [Change::Cleared(a)] if a.cleared_ms == Some(50)));
        assert!(b.alarms().is_empty());
        // raised again: new, a new seq, counted from 1 again (it had left the list)
        let ch = b.sync(std::slice::from_ref(&c), 60);
        assert!(matches!(&ch[..], [Change::Raised(a)] if a.seq == 2 && a.count == 1));
        // gone before anyone acknowledged it: cleared (ringback), still on the list
        let ch = b.sync(&[], 70);
        assert!(matches!(&ch[..], [Change::Cleared(_)]));
        assert_eq!(state(&b, "source:news"), Some(State::Cleared));
        // a cleared alarm stays cleared while the condition stays away
        assert!(b.sync(&[], 80).is_empty());
        // back before the acknowledgement: new again, raised anew, counted
        let ch = b.sync(std::slice::from_ref(&c), 90);
        assert!(
            matches!(&ch[..], [Change::Raised(a)] if a.state == State::New && a.seq == 3 && a.count == 2 && a.raised_ms == 90 && a.cleared_ms.is_none())
        );
        // gone again, then acknowledged: off the list
        b.sync(&[], 100);
        let ch = b.ack("source:news", None, 110).unwrap();
        assert!(matches!(&ch[..], [Change::Acknowledged(_)]));
        assert!(b.alarms().is_empty());
        // no alarm: not found
        assert_eq!(b.ack("source:news", None, 120), Err(AckError::NotFound));
    }

    /// A condition that worsens raises its alarm anew, acknowledged or not; one that eases or
    /// stays as bad changes only its detail and severity, never the state.
    #[test]
    fn worse_raises_again_and_better_does_not() {
        let mut b = Book::default();
        b.sync(&[cond("source:news", Severity::Minor)], 1);
        b.ack("source:news", None, 2).unwrap();
        let mut worse = cond("source:news", Severity::Major);
        worse.detail = "on the slate".into();
        let ch = b.sync(std::slice::from_ref(&worse), 3);
        assert!(
            matches!(&ch[..], [Change::Raised(a)] if a.state == State::New && a.severity == Severity::Major && a.count == 2)
        );
        b.ack("source:news", None, 4).unwrap();
        // better: acknowledged still, the severity and detail follow
        let mut better = cond("source:news", Severity::Minor);
        better.detail = "on standby".into();
        assert!(b.sync(std::slice::from_ref(&better), 5).is_empty());
        let a = b.get("source:news").unwrap();
        assert_eq!(
            (a.state, a.severity, a.detail.as_str()),
            (State::Acknowledged, Severity::Minor, "on standby")
        );
    }

    /// An acknowledgement that names a raise the alarm has moved past is refused, and changes
    /// nothing; acknowledging all through a seq leaves the later raises new.
    #[test]
    fn an_acknowledgement_names_the_raise_it_saw() {
        let mut b = Book::default();
        b.sync(&[cond("a", Severity::Minor)], 1);
        b.sync(&[], 2);
        b.sync(&[cond("a", Severity::Minor)], 3);
        assert_eq!(b.ack("a", Some(1), 4), Err(AckError::Changed(2)));
        assert_eq!(state(&b, "a"), Some(State::New));
        b.sync(&[cond("a", Severity::Minor), cond("b", Severity::Major)], 5);
        // through seq 2: a (seq 2) acknowledged, b (seq 3) not
        let ch = b.ack_all(Some(2), 6);
        assert_eq!(ch.len(), 1);
        assert_eq!(
            (state(&b, "a"), state(&b, "b")),
            (Some(State::Acknowledged), Some(State::New))
        );
        // all
        b.ack_all(None, 7);
        assert_eq!(state(&b, "b"), Some(State::Acknowledged));
        // the latest raise first
        assert_eq!(b.alarms()[0].key, "b");
    }

    /// The ring keeps the last events, reads after an id, and says when some are lost.
    #[test]
    fn the_event_ring() {
        let mut e = Events::default();
        assert_eq!(e.since(0), (vec![], false));
        for i in 0..EVENTS_KEPT + 10 {
            e.push(i as i64, Kind::Server, Level::Info, format!("{i}"), None);
        }
        assert_eq!(e.last(), (EVENTS_KEPT + 10) as u64);
        let (got, lost) = e.since(0);
        assert!(lost);
        assert_eq!(got.len(), EVENTS_KEPT);
        assert_eq!(got[0].id, 11);
        let (got, lost) = e.since(10);
        assert!(!lost && got.len() == EVENTS_KEPT);
        let (got, lost) = e.since(e.last() - 2);
        assert!(!lost);
        assert_eq!(
            got.iter().map(|x| x.id).collect::<Vec<_>>(),
            [e.last() - 1, e.last()]
        );
        assert!(e.since(e.last()).0.is_empty());
    }

    /// The operator logs each change of an alarm as an event.
    #[test]
    fn changes_are_events() {
        let op = Operator::default();
        op.sync_at(&[cond("gpu", Severity::Major)], 1);
        op.ack("gpu", None).unwrap();
        op.sync_at(&[], 3);
        let ev = op.events_json(0);
        let kinds: Vec<&str> = ev["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["level"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["major", "info", "ok"]);
        assert_eq!(ev["last"], 3);
        assert_eq!(op.alarms_json()["alarms"], serde_json::json!([]));
    }
}
