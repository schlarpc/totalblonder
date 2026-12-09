//! What each carrier's self-check found lately (SPEC §11.2), in words for the operator's
//! alarm: which check failed, on which PID or program, and the clause it breaks. Each
//! carrier's thread records its checker's findings here as it drains them; the watcher
//! reads the recent ones of a carrier when its self-check alarm stands.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tb_ts_verify::{Finding, Rule};

/// The findings a carrier keeps: enough for the alarm's minute, not for a flood.
const KEPT: usize = 64;

/// One finding as the alarm says it.
#[derive(Debug, Clone, PartialEq)]
pub struct Note {
    /// When it was recorded.
    pub at: Instant,
    /// The check.
    pub rule: Rule,
    /// The PID it is about, when the check is about one.
    pub pid: Option<u16>,
    /// The checker's own words (`tb_ts_verify::Finding::message`).
    pub message: String,
}

/// The recent findings of every carrier, by carrier id.
#[derive(Debug, Clone, Default)]
pub struct Notes(Arc<Mutex<HashMap<u8, VecDeque<Note>>>>);

impl Notes {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u8, VecDeque<Note>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Records finding `f` of carrier `carrier` at `at` (the oldest kept is let go beyond
    /// [`KEPT`]).
    pub fn record(&self, carrier: crate::ids::CarrierId, f: &Finding, at: Instant) {
        let mut g = self.lock();
        let v = g.entry(carrier.get()).or_default();
        if v.len() >= KEPT {
            v.pop_front();
        }
        v.push_back(Note {
            at,
            rule: f.rule,
            pid: f.position.pid,
            message: f.message.clone(),
        });
    }

    /// Carrier `carrier`'s findings recorded at `since` or after, oldest first.
    pub fn since(&self, carrier: crate::ids::CarrierId, since: Instant) -> Vec<Note> {
        self.lock()
            .get(&carrier.get())
            .map(|v| v.iter().filter(|n| n.at >= since).cloned().collect())
            .unwrap_or_default()
    }
}

/// What a check found, about one PID, in plain words; `None`: the checker's own message
/// says it (a check about a program or a table rather than a PID).
fn plain(rule: Rule) -> Option<&'static str> {
    Some(match rule {
        Rule::PidMissing => "named in the tables but not sent",
        Rule::PtsRepetition => "without a time stamp for over 700 ms",
        Rule::PcrRepetition => "without a clock reference for over 100 ms",
        Rule::PcrMissing => "without a clock reference",
        Rule::PcrDiscontinuity => "clock reference jumps",
        Rule::PcrAccuracy => "clock reference off by over 500 ns",
        Rule::CcError => "packets lost or out of order",
        Rule::TstdEbUnderflow | Rule::TstdBUnderflow => {
            "a picture or sound frame late for its decoder"
        }
        Rule::TstdTbOverflow
        | Rule::TstdMbOverflow
        | Rule::TstdBOverflow
        | Rule::TstdTbsysOverflow
        | Rule::TstdBsysOverflow => "sent faster than the decoder's buffer takes",
        Rule::PatIntervalTr | Rule::PatInterval => "program list (PAT) late",
        Rule::PmtIntervalTr | Rule::PmtInterval => "program map (PMT) late",
        Rule::MgtInterval => "guide index (MGT) late",
        Rule::VctInterval => "channel list (CVCT) late",
        Rule::Eit0Interval => "current guide (EIT-0) late",
        Rule::EqamVideoDry => "video ran dry at the modulator",
        _ => return None,
    })
}

/// The clause a check breaks, short: "TR 101 290 1.6", "SCTE 54 7.8.1.2", "A/65 6.5".
fn clause(rule: Rule) -> String {
    let full = rule.info().clause;
    let first = full.split(';').next().unwrap_or(full).trim();
    if let Some((doc, item)) = first.split_once(" item ") {
        let doc = doc.split(" §").next().unwrap_or(doc);
        return format!("{doc} {item}");
    }
    let first = first.split(',').next().unwrap_or(first);
    first.replace('§', "")
}

/// The alarm's detail for `notes` (a carrier's findings of the last minute): each check
/// once, the worst first, with the PIDs or what it is about and its clause; at most three
/// checks, then how many more.
pub fn describe(notes: &[Note]) -> String {
    // (by severity, then by the order first seen)
    let mut by: BTreeMap<(tb_ts_verify::Severity, usize), (Rule, Vec<&Note>)> = BTreeMap::new();
    let mut order: Vec<Rule> = Vec::new();
    for n in notes {
        let k = match order.iter().position(|r| *r == n.rule) {
            Some(k) => k,
            None => {
                order.push(n.rule);
                order.len() - 1
            }
        };
        by.entry((n.rule.info().severity, k))
            .or_insert_with(|| (n.rule, Vec::new()))
            .1
            .push(n);
    }
    let mut parts: Vec<String> = Vec::new();
    for (rule, ns) in by.values().take(3) {
        let what = match (plain(*rule), ns.iter().all(|n| n.pid.is_some())) {
            (Some(words), true) => {
                let mut pids: Vec<u16> = ns.iter().filter_map(|n| n.pid).collect();
                pids.sort_unstable();
                pids.dedup();
                format!("{} {words}", pid_list(&pids))
            }
            _ => {
                let mut msgs: Vec<&str> = ns.iter().map(|n| n.message.as_str()).collect();
                msgs.dedup();
                let more = msgs.len() - 1;
                if more > 0 {
                    format!("{}, and {more} more", msgs[0])
                } else {
                    msgs[0].to_owned()
                }
            }
        };
        parts.push(format!("{what} ({})", clause(*rule)));
    }
    let rest = by.len().saturating_sub(3);
    if rest > 0 {
        parts.push(format!("{rest} more checks"));
    }
    parts.join("; ")
}

/// "PID 0x1D18", "PIDs 0x0034 and 0x0044", "PIDs 0x1D18, 0x1D19 and 6 more".
fn pid_list(pids: &[u16]) -> String {
    let hex = |p: &u16| format!("0x{p:04X}");
    match pids {
        [] => "a PID".to_owned(),
        [a] => format!("PID {}", hex(a)),
        [a, b] => format!("PIDs {} and {}", hex(a), hex(b)),
        [a, b, rest @ ..] => format!("PIDs {}, {} and {} more", hex(a), hex(b), rest.len()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests")]
mod tests {
    use super::*;

    fn note(rule: Rule, pid: Option<u16>, message: &str) -> Note {
        Note {
            at: Instant::now(),
            rule,
            pid,
            message: message.to_owned(),
        }
    }

    /// The production alarm of 2026-12-09 said "counts since the start: S1 8". It names the
    /// check, its PIDs and its clause now, the worst check first.
    #[test]
    fn the_detail_names_the_check_and_its_pids() {
        let missing: Vec<Note> = (0x1D18..=0x1D1F)
            .map(|p| note(Rule::PidMissing, Some(p), "no packet for 60.02 s"))
            .collect();
        assert_eq!(
            describe(&missing),
            "PIDs 0x1D18, 0x1D19 and 6 more named in the tables but not sent (TR 101 290 1.6)"
        );
        let one = [note(Rule::PidMissing, Some(0x1D18), "x")];
        assert_eq!(
            describe(&one),
            "PID 0x1D18 named in the tables but not sent (TR 101 290 1.6)"
        );
        let mixed = [
            note(Rule::Eit0Interval, Some(0x1D19), "EIT-0 source 20 ..."),
            note(
                Rule::VctCoverage,
                Some(0x1FFB),
                "program 2 of the PAT has no virtual channel",
            ),
            note(Rule::PtsRepetition, Some(0x45), "none for 712 ms"),
            note(Rule::PtsRepetition, Some(0x34), "none for 712 ms"),
        ];
        assert_eq!(
            describe(&mixed),
            "PIDs 0x0034 and 0x0045 without a time stamp for over 700 ms (TR 101 290 2.5); \
             program 2 of the PAT has no virtual channel (SCTE 54 7.8.1.1); \
             PID 0x1D19 current guide (EIT-0) late (SCTE 54 7.8.1.2)"
        );
    }

    /// A carrier keeps its recent findings, the oldest let go; another carrier's are its own.
    #[test]
    fn notes_are_kept_per_carrier() {
        let n = Notes::default();
        let (a, b) = (crate::ids::CarrierId::new(1), crate::ids::CarrierId::new(2));
        let t0 = Instant::now();
        let f = |pid| Finding {
            rule: Rule::PidMissing,
            position: tb_ts_verify::Position {
                byte: 0,
                packet: 0,
                pid: Some(pid),
            },
            time: None,
            message: "m".into(),
        };
        for p in 0..(KEPT as u16 + 5) {
            n.record(a, &f(p), t0);
        }
        n.record(b, &f(7), t0);
        let got = n.since(a, t0);
        assert_eq!(got.len(), KEPT);
        assert_eq!(got[0].pid, Some(5));
        assert_eq!(n.since(b, t0).len(), 1);
        assert!(
            n.since(a, t0 + std::time::Duration::from_secs(1))
                .is_empty()
        );
    }
}
