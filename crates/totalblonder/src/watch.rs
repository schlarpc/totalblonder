//! The plant as the operator watches it (SPEC §13.7): a thread that, twice a second, reads
//! every series of the registry and the plan that runs, and from them
//!
//! - makes the live document (`GET /api/live`, [`Live`]): per carrier its rate, the statmux's
//!   pool and what it has committed, audio, tables and the null share; per program the rate
//!   granted and produced, the source in use as a word, the force, the format's rung and the
//!   statmux's complexity; per input whether it delivers; the GPU's ticks and the decoder
//!   card; `/healthz`'s reasons; the alarms. It is made here, once a tick, so a request only
//!   copies it: polling it twice a second costs the control API's thread nothing more than a
//!   connection (SPEC §13.7 says why polling and not a stream);
//! - gives the alarms the conditions that stand ([`crate::alarms::Operator::sync`]);
//! - logs what changed since the last tick as events: a program's source, its force, its
//!   format, an input that came or went, a reload.
//!
//! What a rate is: the difference of a counter over the last [`RATE_WINDOW`] (or over the
//! time the watcher has been running, when that is shorter), per second. A count that went
//! down (a program a reload took off and put back) is no rate.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value as Json, json};

use crate::alarms::{Condition, Kind, Level, Operator, Severity};
use crate::config::Plant;
use crate::control::{Health, Registry};

/// How often the watcher looks.
pub const PERIOD: Duration = Duration::from_millis(500);
/// The window of a rate shown: a statmux tick is half a second, so four of them.
pub const RATE_WINDOW: Duration = Duration::from_secs(2);
/// The window of the GPU's alarm: the overload governor's default window.
pub const GPU_WINDOW: Duration = Duration::from_secs(10);
/// An input delivers while one of its counters moved within this.
pub const PRESENT_WITHIN: Duration = Duration::from_secs(2);
/// An input that has delivered nothing this long after the watcher started is away.
pub const FIRST_DATA_GRACE: Duration = Duration::from_secs(10);
/// A program raises no source alarm, the encoder none, a carrier no self-check or output
/// alarm, this long after the watcher's start, a new plan (a reload: its programs and
/// carriers open), or the program's or carrier's first look: a program shows its slate until
/// its input has delivered for `promote_after` (3 s), the ticks give pictures up while
/// everything opens, and a carrier's first tables and PCRs are not yet in step. (10 s until
/// 2026-12-08, from the start only: the second walkthrough saw a major alarm at every start
/// and every new carrier.)
pub const SETTLE: Duration = Duration::from_secs(30);
/// The GPU's alarm stands this long after the last window that called for it, so a load that
/// gives a picture up now and then is one alarm, not one per picture.
pub const GPU_HOLD: Duration = Duration::from_secs(60);
/// A carrier's self-check finding keeps its alarm standing this long.
pub const SELFCHECK_HOLD: Duration = Duration::from_secs(60);
/// What is kept of the past: the longest window and a tick.
const HISTORY: Duration = Duration::from_millis(10_500);

/// The series the watcher reads (every other is left out of its history).
const READ: &[&str] = &[
    "video_ticks_total",
    "video_tick_microseconds_total",
    "video_ticks_reduced_total",
    "video_ticks_late_total",
    "video_tick_period_microseconds",
    "encoder_shed_total",
    "encoder_rate_bps",
    "encoder_bits_total",
    "decoder_card_use_percent",
    "program_source",
    "program_source_forced",
    "program_captions",
    "video_format_rung",
    "statmux_complexity",
    "statmux_pool_bps",
    "statmux_committed_bps",
    "audio_rate_bps",
    "mux_slots_total",
    "mux_null_packets_total",
    "mux_table_packets_total",
    "input_bytes_total",
    "decoded_pictures_total",
    "selfcheck_findings_total",
    "skipped_datagrams_total",
    "send_errors_total",
];

type Labels = Vec<(&'static str, String)>;

/// One look at the registry: the series [`READ`] names, by name.
#[derive(Debug, Clone, Default)]
struct Look {
    at: Option<Instant>,
    by_name: HashMap<&'static str, Vec<(Labels, u64)>>,
}

impl Look {
    fn of(reg: &Registry, at: Instant) -> Look {
        let mut by_name: HashMap<&'static str, Vec<(Labels, u64)>> = HashMap::new();
        for (s, v) in reg.samples() {
            if READ.contains(&s.name) {
                by_name.entry(s.name).or_default().push((s.labels, v));
            }
        }
        Look {
            at: Some(at),
            by_name,
        }
    }

    /// The sum of the series `name` whose labels include every pair of `with`; `None` when
    /// there is none.
    fn sum(&self, name: &str, with: &[(&str, &str)]) -> Option<u64> {
        let mut any = None;
        for (l, v) in self.by_name.get(name).into_iter().flatten() {
            if with
                .iter()
                .all(|(k, want)| l.iter().any(|(lk, lv)| lk == k && lv == want))
            {
                any = Some(any.unwrap_or(0u64).saturating_add(*v));
            }
        }
        any
    }
}

/// What the watcher reads beside the registry.
#[derive(Clone)]
pub struct Sources {
    /// Every series.
    pub registry: Arc<Registry>,
    /// The plan that runs.
    pub running: Arc<Mutex<Plant>>,
    /// The reloads' status.
    pub status: Option<crate::reload::SharedStatus>,
    /// The decoder pool's workers made ahead: whether starts keep failing.
    pub ready: Option<Arc<crate::ready::ReadyWorkers>>,
    /// The files on disk against what runs (`crate::lineup::health`).
    pub files: Option<Health>,
    /// The modulator's supervisor as it last saw the box: its conditions and its writes.
    pub modulator: Option<crate::device::view::ModulatorView>,
    /// What each carrier's self-check found lately, which its alarm names.
    pub selfcheck: Option<crate::selfcheck::Notes>,
}

/// The live document as the watcher last made it: its body and its tag.
#[derive(Debug, Clone, Default)]
pub struct Live(Arc<Mutex<Option<(String, String)>>>);

impl Live {
    /// The body and its `ETag`, once the watcher has made one.
    pub fn get(&self) -> Option<(String, String)> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set(&self, doc: &Json) {
        self.set_body(doc.to_string());
    }

    /// Sets the body as it is.
    pub(crate) fn set_body(&self, body: String) {
        let tag = crate::config::source::etag(&body);
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some((body, tag));
    }
}

/// The source a program airs: the gauge's code as a word.
pub fn source_name(code: u64) -> &'static str {
    match code {
        1 => "live",
        2 => "standby",
        3 => "slate",
        _ => "none",
    }
}

/// An input's state as the watcher follows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Presence {
    /// Not decided yet (within [`FIRST_DATA_GRACE`] of the watcher first seeing it, nothing yet).
    Unknown,
    Present,
    Away,
}

/// The watcher's memory between two looks.
#[derive(Debug)]
pub struct Watch {
    started: Instant,
    /// The same, Unix milliseconds: a client sees a restart by it (the event ids start again).
    started_ms: i64,
    history: VecDeque<Look>,
    /// Per input: the sum of its counters, when it last moved, what was decided, and when the
    /// watcher first saw it (its grace for a first datagram runs from then: an input added by
    /// a reload is not away the moment it is added).
    inputs: HashMap<String, (u64, Option<Instant>, Presence, Instant)>,
    /// Per program (service): its source, force and rung at the last look.
    programs: HashMap<String, (u64, u64, u64)>,
    /// Per program (service): when the watcher first saw it.
    first_seen: HashMap<String, Instant>,
    /// [`SETTLE`] (a test's may be shorter).
    settle: Duration,
    /// Looks in a row that found the files on disk not what runs (`lineup::health`): it is
    /// a condition from the second, since an API write replaces the file a moment before the
    /// lineup that runs follows it.
    files_off: u32,
    /// The GPU's condition as last seen standing: when, how bad, and its detail.
    gpu_hot: Option<(Instant, Severity, String)>,
    /// Per reload id: its result at the last look.
    reloads: BTreeMap<u64, &'static str>,
    /// Per carrier: its self-check findings by severity, and when they last rose.
    findings: HashMap<(String, String), (u64, Option<Instant>)>,
    /// The plan's generation at the last look, and since when it is so.
    generation: (Option<u64>, Instant),
    /// Per carrier: when the watcher first saw it.
    carrier_seen: HashMap<String, Instant>,
}

impl Watch {
    /// A watcher starting at `now`.
    pub fn new(now: Instant) -> Self {
        Watch {
            started: now,
            started_ms: crate::alarms::now_ms(),
            history: VecDeque::new(),
            inputs: HashMap::new(),
            programs: HashMap::new(),
            first_seen: HashMap::new(),
            settle: SETTLE,
            gpu_hot: None,
            files_off: 0,
            reloads: BTreeMap::new(),
            findings: HashMap::new(),
            generation: (None, now),
            carrier_seen: HashMap::new(),
        }
    }

    /// The newest look, and the oldest one at least `window` before it (else the oldest).
    fn span(&self, window: Duration) -> Option<(&Look, &Look)> {
        let new = self.history.back()?;
        let t = new.at?;
        let old = self
            .history
            .iter()
            .rev()
            .find(|l| {
                l.at.is_some_and(|a| t.saturating_duration_since(a) >= window)
            })
            .or_else(|| self.history.front())?;
        Some((new, old))
    }

    /// The difference of `name` (series with `with`) over `window`, and the seconds it took.
    fn delta(&self, name: &str, with: &[(&str, &str)], window: Duration) -> Option<(u64, f64)> {
        let (new, old) = self.span(window)?;
        let secs = new.at?.saturating_duration_since(old.at?).as_secs_f64();
        if secs <= 0.0 {
            return None;
        }
        let (a, b) = (old.sum(name, with)?, new.sum(name, with)?);
        b.checked_sub(a).map(|d| (d, secs))
    }

    /// `name`'s rate per second over [`RATE_WINDOW`].
    fn rate(&self, name: &str, with: &[(&str, &str)]) -> Option<f64> {
        self.delta(name, with, RATE_WINDOW)
            .map(|(d, s)| d as f64 / s)
    }

    fn now(&self, name: &str, with: &[(&str, &str)]) -> Option<u64> {
        self.history.back()?.sum(name, with)
    }

    /// One look: the live document, the conditions that stand, and the events since the last
    /// look, which go to `op`. `health` is `/healthz`'s reasons now.
    pub fn step(
        &mut self,
        src: &Sources,
        op: &Operator,
        now: Instant,
        health: Vec<String>,
    ) -> Json {
        self.history.push_back(Look::of(&src.registry, now));
        while self
            .history
            .front()
            .and_then(|l| l.at)
            .is_some_and(|a| now.saturating_duration_since(a) > HISTORY)
        {
            self.history.pop_front();
        }
        let plant = src
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut standing = Vec::new();
        let inputs = self.inputs_now(&plant, op, now);
        let carriers = self.carriers(&plant, &inputs, op, now, &mut standing);
        // (settled: since the start and since the plan last changed)
        let generation = src
            .status
            .as_ref()
            .map(|s| s.lock().unwrap_or_else(|e| e.into_inner()).generation);
        if generation != self.generation.0 {
            self.generation = (generation, now);
        }
        let settled = now.saturating_duration_since(self.started) >= self.settle
            && now.saturating_duration_since(self.generation.1) >= self.settle;
        let gpu = self.gpu(&plant, (settled, now), &mut standing);
        self.reload_events(src, op, &mut standing);
        self.selfcheck(
            &plant,
            src.selfcheck.as_ref(),
            (settled, now),
            &mut standing,
        );
        self.output(&plant, (settled, now), &mut standing);
        if let Some(r) = &src.ready
            && let Some(why) = r.health()
        {
            standing.push(Condition {
                key: "decoder:workers".into(),
                severity: Severity::Major,
                origin: "decoder",
                title: "Decoder workers cannot be started".into(),
                detail: why,
            });
        }
        let files = src.files.as_ref().and_then(|f| f());
        self.files_off = if files.is_some() {
            self.files_off.saturating_add(1)
        } else {
            0
        };
        if let Some(why) = files
            && self.files_off >= 2
        {
            standing.push(Condition {
                key: "config:files".into(),
                severity: Severity::Minor,
                origin: "config",
                title: "Files on disk differ from what runs".into(),
                detail: why,
            });
        }
        // (a program whose audio follows its input, carrying less of it than it has)
        let left_out = src.status.as_ref().map(|s| {
            s.lock()
                .unwrap_or_else(|e| e.into_inner())
                .audio_left_out
                .clone()
        });
        for (svc, why) in left_out.into_iter().flatten() {
            let Some(p) = plant
                .carriers
                .iter()
                .flat_map(|c| &c.programs)
                .find(|p| p.service == svc)
            else {
                continue;
            };
            standing.push(Condition {
                key: format!("audio:{svc}"),
                severity: Severity::Minor,
                origin: "program",
                title: format!(
                    "{} {}: input audio left out",
                    p.psip.channel.short_name.text(),
                    format_args!(
                        "{}.{}",
                        p.psip.channel.number.major(),
                        p.psip.channel.number.minor()
                    )
                ),
                detail: why,
            });
        }
        if let Some(m) = &src.modulator {
            standing.extend(m.conditions());
            for (level, text) in m.take_notes() {
                op.event(Kind::Modulator, level, text, None);
            }
        }
        op.sync(&standing);
        let status = src
            .status
            .as_ref()
            .map(|s| s.lock().unwrap_or_else(|e| e.into_inner()).generation);
        json!({
            "at_unix_ms": crate::alarms::now_ms(),
            "started_at_unix_ms": self.started_ms,
            "generation": status,
            "health": { "ok": health.is_empty(), "reasons": health },
            "gpu": gpu,
            "carriers": carriers,
            "inputs": inputs.iter().map(|(id, kind, p)| json!({
                "id": id,
                "kind": kind,
                "present": match p {
                    Some(Presence::Present) => Some(true),
                    Some(Presence::Away) => Some(false),
                    Some(Presence::Unknown) | None => None,
                },
            })).collect::<Vec<_>>(),
            "alarms": op.alarms_json(),
            "events_last": op.last_event(),
        })
    }

    /// Each input of the plan, its kind and whether it delivers (`None`: no program uses it,
    /// so it is not opened); an input that comes or goes is an event.
    fn inputs_now(
        &mut self,
        plant: &Plant,
        op: &Operator,
        now: Instant,
    ) -> Vec<(String, &'static str, Option<Presence>)> {
        let mut out = Vec::new();
        for i in &plant.inputs {
            let id = i.id().to_owned();
            let with = [("input", id.as_str())];
            let moved = match (
                self.now("input_bytes_total", &with),
                self.now("decoded_pictures_total", &with),
            ) {
                (None, None) => None,
                (a, b) => Some(a.unwrap_or(0).saturating_add(b.unwrap_or(0))),
            };
            let Some(total) = moved else {
                self.inputs.remove(&id);
                out.push((id, i.kind(), None));
                continue;
            };
            let e = self
                .inputs
                .entry(id.clone())
                .or_insert((total, None, Presence::Unknown, now));
            if total != e.0 {
                e.0 = total;
                e.1 = Some(now);
            }
            let fresh =
                e.1.is_some_and(|t| now.saturating_duration_since(t) < PRESENT_WITHIN);
            let decided = if fresh {
                Presence::Present
            } else if e.1.is_some() || now.saturating_duration_since(e.3) >= FIRST_DATA_GRACE {
                Presence::Away
            } else {
                Presence::Unknown
            };
            if decided != e.2 {
                match (e.2, decided) {
                    (Presence::Away, Presence::Present) => {
                        op.event(
                            Kind::Input,
                            Level::Ok,
                            format!("input {id}: delivering again"),
                            Some(id.clone()),
                        );
                    }
                    (_, Presence::Away) => {
                        op.event(
                            Kind::Input,
                            Level::Minor,
                            format!("input {id}: away"),
                            Some(id.clone()),
                        );
                    }
                    _ => {}
                }
                e.2 = decided;
            }
            out.push((id, i.kind(), Some(decided)));
        }
        out
    }

    /// The carriers and their programs; the programs' conditions and events.
    fn carriers(
        &mut self,
        plant: &Plant,
        inputs: &[(String, &'static str, Option<Presence>)],
        op: &Operator,
        now: Instant,
        standing: &mut Vec<Condition>,
    ) -> Vec<Json> {
        let presence = |id: &Option<String>| -> &'static str {
            match id {
                None => "none",
                Some(id) => match inputs.iter().find(|(i, _, _)| i == id).and_then(|x| x.2) {
                    Some(Presence::Present) => "delivering",
                    Some(Presence::Away) => "away",
                    _ => "not known",
                },
            }
        };
        let mut out = Vec::new();
        for c in &plant.carriers {
            let cid = c.id.get().to_string();
            let with = [("carrier", cid.as_str())];
            let null_share = match (
                self.delta("mux_null_packets_total", &with, RATE_WINDOW),
                self.delta("mux_slots_total", &with, RATE_WINDOW),
            ) {
                (Some((n, _)), Some((s, _))) if s > 0 => Some(n as f64 / s as f64),
                _ => None,
            };
            let tables = self
                .rate("mux_table_packets_total", &with)
                .map(|p| (p * 188.0 * 8.0).round() as u64);
            let rf_channel = plant.device.as_ref().and_then(|d| {
                tb_eqam::types::Slot::new(c.id.get())
                    .ok()
                    .map(|s| d.desired.rf.channel_of(s).get())
            });
            let mut programs = Vec::new();
            for p in &c.programs {
                let svc = p.service.as_str();
                let pw = [("service", svc)];
                let name = p.psip.channel.short_name.text();
                let vc = format!(
                    "{}.{}",
                    p.psip.channel.number.major(),
                    p.psip.channel.number.minor()
                );
                let source = self.now("program_source", &pw);
                let forced = self.now("program_source_forced", &pw).unwrap_or(0);
                let captions = self
                    .now("program_captions", &pw)
                    .and_then(crate::captions::Source::of_code);
                // (its services' languages, by service: "eng, spa")
                let caption_lang = (!p.caption_languages.is_empty()).then(|| {
                    p.caption_languages
                        .iter()
                        .map(|l| String::from_utf8_lossy(&l.bytes()).into_owned())
                        .collect::<Vec<_>>()
                        .join(", ")
                });
                let rung = p.rung.get().min(p.ladder.len().saturating_sub(1));
                let fmt = |r: usize| p.ladder.get(r).map_or("?", |f| f.name());
                // (a program with no input shows the slate: that is its plan)
                let code = source.unwrap_or(3);
                self.program_events(op, svc, &name, &vc, (code, forced, rung as u64), &|r| {
                    fmt(r).to_owned()
                });
                let best = if p.live.is_some() {
                    1
                } else if p.standby.is_some() {
                    2
                } else {
                    3
                };
                let seen = *self.first_seen.entry(svc.to_owned()).or_insert(now);
                let settled = now.saturating_duration_since(seen) >= self.settle;
                if code > best && code <= 3 && settled {
                    let why = if forced != 0 {
                        format!("forced to {} by the operator", source_name(forced))
                    } else {
                        // (the program leaves a live input that stalls within about 1 s, the
                        // watcher calls it away after 2 s of nothing, and the program takes it
                        // again once it has delivered cleanly for a while: until 2026-12-08
                        // the event log said "on standby: live input delivering" as it went)
                        let live = p.live.as_ref().map(|i| match presence(&p.live) {
                            "delivering" => format!("live input {i}: no usable pictures"),
                            x => format!("live input {i} {x}"),
                        });
                        let standby = p
                            .standby
                            .as_ref()
                            .map(|i| format!("standby input {i} {}", presence(&p.standby)));
                        [live, standby]
                            .into_iter()
                            .flatten()
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    standing.push(Condition {
                        key: format!("source:{svc}"),
                        severity: if code == 2 {
                            Severity::Minor
                        } else {
                            Severity::Major
                        },
                        origin: "program",
                        title: format!(
                            "{name} {vc} on {}",
                            if code == 2 { "standby" } else { "the slate" }
                        ),
                        detail: why,
                    });
                }
                if rung > 0 {
                    standing.push(Condition {
                        key: format!("format:{svc}"),
                        severity: Severity::Minor,
                        origin: "program",
                        title: format!("{name} {vc} stepped down"),
                        detail: format!("{} → {}, GPU load", fmt(0), fmt(rung)),
                    });
                }
                programs.push(json!({
                    "id": svc,
                    "number": p.psip.number.get(),
                    "virtual_channel": vc,
                    "short_name": name,
                    "codec": p.codec.codec().name(),
                    "format": fmt(rung),
                    "formats": p.ladder.iter().map(|f| f.name()).collect::<Vec<_>>(),
                    "rung": rung,
                    "max_bps": p.max_bps,
                    "min_bps": p.min_bps,
                    "granted_bps": self.now("encoder_rate_bps", &pw),
                    "produced_bps": self.rate("encoder_bits_total", &pw).map(|r| r.round() as u64),
                    "complexity": self.now("statmux_complexity", &pw),
                    "source": source_name(code),
                    "forced": crate::source::Force::of(forced).name(),
                    // the caption source sending now (none: no captions are sent, also
                    // while a source is being switched), its language, and the setting
                    "captions": captions.map(crate::captions::Source::name),
                    "captions_language": captions.and(caption_lang),
                    "captions_from": p.captions_from.name(),
                    "live_input": p.live,
                    "standby_input": p.standby,
                }));
            }
            out.push(json!({
                "id": c.id.get(),
                "tsid": c.lineup.tsid(),
                "destination": match &c.destination {
                    crate::config::Destination::Udp(a) => format!("udp://{a}"),
                    crate::config::Destination::Rtp(a) => format!("rtp://{a}"),
                    crate::config::Destination::File(p) => format!("file:{}", p.display()),
                },
                "rf_channel": rf_channel,
                "rate_bps": c.rate.bps(),
                "statmux": plant.statmux.is_some(),
                "pool_bps": self.now("statmux_pool_bps", &with),
                "committed_bps": self.now("statmux_committed_bps", &with),
                "audio_bps": self.now("audio_rate_bps", &with),
                "tables_bps": tables,
                "null_share": null_share.map(|s| (s * 10_000.0).round() / 10_000.0),
                "programs": programs,
            }));
        }
        // (what is no longer in the plan is forgotten)
        let svcs: Vec<&str> = plant
            .carriers
            .iter()
            .flat_map(|c| c.programs.iter().map(|p| p.service.as_str()))
            .collect();
        self.first_seen.retain(|k, _| svcs.contains(&k.as_str()));
        self.programs.retain(|k, _| svcs.contains(&k.as_str()));
        out
    }

    /// The events of a program since the last look: its source, its force, its rung.
    fn program_events(
        &mut self,
        op: &Operator,
        svc: &str,
        name: &str,
        vc: &str,
        now: (u64, u64, u64),
        fmt: &dyn Fn(usize) -> String,
    ) {
        let Some(&(src, forced, rung)) = self.programs.get(svc) else {
            self.programs.insert(svc.to_owned(), now);
            return;
        };
        let key = Some(svc.to_owned());
        if now.1 != forced {
            op.event(
                Kind::Force,
                Level::Info,
                format!(
                    "{name} {vc}: source forced {} (was {})",
                    crate::source::Force::of(now.1).name(),
                    crate::source::Force::of(forced).name()
                ),
                key.clone(),
            );
        }
        // (a program's first decision, from none, is its start: not an event)
        if now.0 != src && now.0 != 0 && src != 0 {
            op.event(
                Kind::Source,
                match now.0 {
                    1 => Level::Ok,
                    2 => Level::Minor,
                    _ => Level::Major,
                },
                format!("{name} {vc}: {} → {}", source_name(src), source_name(now.0)),
                key.clone(),
            );
        }
        if now.2 != rung {
            let down = now.2 > rung;
            op.event(
                Kind::Format,
                if down { Level::Minor } else { Level::Ok },
                format!(
                    "{name} {vc}: {} → {}{}",
                    fmt(rung as usize),
                    fmt(now.2 as usize),
                    if down { ", GPU load" } else { "" }
                ),
                key,
            );
        }
        self.programs.insert(svc.to_owned(), now);
    }

    /// The GPU's ticks: their use of the time, the shares reduced and late, the pictures
    /// given up, and the decoder card's use; its condition.
    fn gpu(
        &mut self,
        plant: &Plant,
        (settled, now): (bool, Instant),
        standing: &mut Vec<Condition>,
    ) -> Json {
        let share = |name: &str, window| match (
            self.delta(name, &[], window),
            self.delta("video_ticks_total", &[], window),
        ) {
            (Some((n, _)), Some((t, _))) if t > 0 => Some(n as f64 / t as f64),
            _ => None,
        };
        let busy = self
            .delta("video_tick_microseconds_total", &[], RATE_WINDOW)
            .map(|(us, s)| us as f64 / (s * 1e6));
        let reduced = share("video_ticks_reduced_total", RATE_WINDOW);
        let late = share("video_ticks_late_total", RATE_WINDOW);
        let given_up = self
            .delta("encoder_shed_total", &[], RATE_WINDOW)
            .map(|(n, _)| n);
        // the alarm: over the governor's window
        let reduced_w = share("video_ticks_reduced_total", GPU_WINDOW);
        let shed_w = self
            .delta("encoder_shed_total", &[], GPU_WINDOW)
            .map_or(0, |(n, _)| n);
        let half = reduced_w.is_some_and(|r| r >= 0.5);
        if settled && (half || shed_w > 0) {
            let severity = if shed_w > 0 {
                Severity::Major
            } else {
                Severity::Minor
            };
            // (a worse look raises it, a milder one within the hold keeps the worse)
            let severity = match &self.gpu_hot {
                Some((t, s, _)) if now.saturating_duration_since(*t) < GPU_HOLD => severity.max(*s),
                _ => severity,
            };
            let detail = format!(
                "last {} s: {:.0} % of ticks at reduced effort, {shed_w} pictures given up",
                GPU_WINDOW.as_secs(),
                reduced_w.unwrap_or(0.0) * 100.0
            );
            self.gpu_hot = Some((now, severity, detail));
        }
        if let Some((t, severity, detail)) = &self.gpu_hot {
            if now.saturating_duration_since(*t) < GPU_HOLD {
                standing.push(Condition {
                    key: "gpu".into(),
                    severity: *severity,
                    origin: "gpu",
                    // (the ticks are late, or coded with reduced effort: the card's load, or
                    // the host's, whose CPU and scheduling wake the hub; until 2026-12-08 "GPU
                    // at its limit", which the walkthrough saw with the card a fifth busy and
                    // the CPU the limit)
                    title: "Encoder at its limit".into(),
                    detail: format!(
                        "{detail} (seen {} s ago)",
                        now.saturating_duration_since(*t).as_secs()
                    ),
                });
            } else {
                self.gpu_hot = None;
            }
        }
        let r4 = |x: Option<f64>| x.map(|s| (s * 10_000.0).round() / 10_000.0);
        json!({
            "device": match plant.video {
                crate::config::VideoDevice::Cuda(i) => format!("cuda {i}"),
                crate::config::VideoDevice::Hip(i) => format!("hip {i}"),
                crate::config::VideoDevice::Ref => "ref".to_owned(),
            },
            "tick_use": r4(busy),
            "tick_period_us": self.now("video_tick_period_microseconds", &[]),
            "late_at": 0.85,
            "reduced_share": r4(reduced),
            "late_share": r4(late),
            "given_up": given_up,
            "decoder_card_use_percent": self.now("decoder_card_use_percent", &[]),
        })
    }

    /// Each reload that is new, or whose result changed, is an event; the newest reload of
    /// the files that was refused, invalid or failed is a condition until a reload after it
    /// applies.
    fn reload_events(&mut self, src: &Sources, op: &Operator, standing: &mut Vec<Condition>) {
        let Some(status) = &src.status else {
            return;
        };
        let (kept, last_file) = {
            let s = status.lock().unwrap_or_else(|e| e.into_inner());
            (s.kept.clone(), s.last_file.clone())
        };
        for r in kept.iter().rev() {
            let Some(id) = r.id else { continue };
            let name = r.result.name();
            if self.reloads.get(&id) == Some(&name) {
                continue;
            }
            self.reloads.insert(id, name);
            use crate::reload::Outcome as O;
            let level = match r.result {
                O::Applied | O::Unchanged => Level::Ok,
                O::Started | O::Planned => Level::Info,
                O::Refused | O::Invalid | O::Failed => Level::Minor,
            };
            let mut text = format!("reload {id} {name}");
            if !r.changes.is_empty() {
                let words: Vec<String> = r.changes.iter().map(|c| c.words()).collect();
                text += &format!(": {}", words.join("; "));
            }
            if let Some(e) = &r.error {
                text += &format!(": {e}");
            }
            if !r.refused.is_empty() {
                text += &format!(": {}", r.refused.join("; "));
            }
            op.event(Kind::Reload, level, text, Some(id.to_string()));
        }
        // (the ids kept: the map does not grow past them)
        let ids: Vec<u64> = kept.iter().filter_map(|r| r.id).collect();
        self.reloads.retain(|id, _| ids.contains(id));
        use crate::reload::Outcome as O;
        if let Some(f) = last_file
            && let Some(fid) = f.id
            && matches!(f.result, O::Refused | O::Invalid | O::Failed)
            && !kept.iter().any(|r| {
                r.id.is_some_and(|i| i > fid)
                    && matches!(r.result, O::Applied | O::Unchanged | O::Started)
            })
        {
            standing.push(Condition {
                key: "reload".into(),
                severity: Severity::Minor,
                origin: "config",
                title: format!("File reload {}", f.result.name()),
                detail: f.error.clone().unwrap_or_else(|| f.refused.join("; ")),
            });
        }
    }

    /// The carriers' self-check findings: a severity whose count rose within
    /// [`SELFCHECK_HOLD`] is a condition (S1 and S2 major, S3 and S4 minor).
    /// A carrier whose sender lost datagrams (skipped them, late, or could not send them) in
    /// the last [`SELFCHECK_HOLD`] is a major condition: the stream on the cable has gaps,
    /// which the self-check, reading the mux's output before it is sent, does not see. (The
    /// end-to-end walkthrough of 2026-12-08: about 3,000 datagrams skipped per carrier, the
    /// captures failing tb-ts-verify, and no alarm.)
    /// Losses while the plant settles after the start are not counted.
    fn output(
        &mut self,
        plant: &Plant,
        (settled, now): (bool, Instant),
        standing: &mut Vec<Condition>,
    ) {
        for c in &plant.carriers {
            let cid = c.id.get().to_string();
            let mut rose: Vec<(&str, u64)> = Vec::new();
            for (series, word) in [
                ("skipped_datagrams_total", "skipped late"),
                ("send_errors_total", "not sent"),
            ] {
                let Some(n) = self.now(series, &[("carrier", cid.as_str())]) else {
                    continue;
                };
                let e = self
                    .findings
                    .entry((cid.clone(), series.to_owned()))
                    .or_insert((n, None));
                if n > e.0 && settled {
                    e.1 = Some(now);
                }
                e.0 = n;
                if e.1
                    .is_some_and(|t| now.saturating_duration_since(t) < SELFCHECK_HOLD)
                {
                    rose.push((word, n));
                }
            }
            if !rose.is_empty() {
                standing.push(Condition {
                    key: format!("output:{cid}"),
                    severity: Severity::Major,
                    origin: "output",
                    title: format!("Carrier {cid}: stream has gaps"),
                    detail: format!(
                        "datagrams lost in the last {} s; since the start: {}{}",
                        SELFCHECK_HOLD.as_secs(),
                        rose.iter()
                            .map(|(w, n)| format!("{n} {w}"))
                            .collect::<Vec<_>>()
                            .join(", "),
                        if crate::crew::NOT_REALTIME.load(std::sync::atomic::Ordering::Relaxed) {
                            "; the server has no real-time scheduling"
                        } else {
                            "; the host is overloaded"
                        }
                    ),
                });
            }
        }
    }

    fn selfcheck(
        &mut self,
        plant: &Plant,
        notes: Option<&crate::selfcheck::Notes>,
        (settled, now): (bool, Instant),
        standing: &mut Vec<Condition>,
    ) {
        if !plant.output.self_check {
            return;
        }
        for c in &plant.carriers {
            let cid = c.id.get().to_string();
            // (a carrier's first tables and PCRs: not yet in step; findings then are counted
            // in the baseline, not raised)
            let seen = *self.carrier_seen.entry(cid.clone()).or_insert(now);
            let settled = settled && now.saturating_duration_since(seen) >= self.settle;
            let mut rose: Vec<(&str, u64)> = Vec::new();
            for sev in ["S1", "S2", "S3", "S4"] {
                let Some(n) = self.now(
                    "selfcheck_findings_total",
                    &[("carrier", cid.as_str()), ("severity", sev)],
                ) else {
                    continue;
                };
                let e = self
                    .findings
                    .entry((cid.clone(), sev.to_owned()))
                    .or_insert((n, None));
                if n > e.0 && settled {
                    e.1 = Some(now);
                }
                e.0 = n;
                if e.1
                    .is_some_and(|t| now.saturating_duration_since(t) < SELFCHECK_HOLD)
                {
                    rose.push((sev, n));
                }
            }
            if let Some((worst, _)) = rose.first() {
                // (which checks failed, on which PIDs, and their clauses; the counts by
                // severity when the findings themselves are not at hand)
                let found = notes
                    .zip(now.checked_sub(SELFCHECK_HOLD))
                    .map(|(n, since)| n.since(c.id, since))
                    .unwrap_or_default();
                let detail = if found.is_empty() {
                    format!(
                        "findings in the last {} s; since the start: {}",
                        SELFCHECK_HOLD.as_secs(),
                        rose.iter()
                            .map(|(s, n)| format!("{s} {n}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                } else {
                    crate::selfcheck::describe(&found)
                };
                standing.push(Condition {
                    key: format!("selfcheck:{cid}"),
                    severity: if matches!(*worst, "S1" | "S2") {
                        Severity::Major
                    } else {
                        Severity::Minor
                    },
                    origin: "selfcheck",
                    title: format!("Carrier {cid}: self-check faults"),
                    detail,
                });
            }
        }
    }
}

/// Runs the watcher until `stop`: every [`PERIOD`] a look, its document into `live`.
pub fn run(src: Sources, op: Operator, live: Live, stop: Arc<AtomicBool>) {
    let mut w = Watch::new(Instant::now());
    while !stop.load(Ordering::Relaxed) {
        let t = Instant::now();
        let doc = w.step(&src, &op, t, src.registry.health_reasons());
        live.set(&doc);
        std::thread::sleep(PERIOD.saturating_sub(t.elapsed()));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]
mod tests {
    use super::*;
    use crate::control::Value;
    use crate::metrics::{Counter, Gauge};

    /// A registry with a program's series as the runtime registers them, and the plan.
    struct Bench {
        src: Sources,
        source: Gauge,
        forced: Gauge,
        bits: Counter,
        rate: Gauge,
        input: Counter,
        ticks: Counter,
        reduced: Counter,
        shed: Counter,
        busy: Counter,
        skipped: Gauge,
        s1: Gauge,
    }

    const PLAN: &str = r#"
[[input.udp]]
id = "cam"
bind = "127.0.0.1:5004"
[[input.file]]
id = "loop"
path = "/dev/null"
[[carrier]]
id = 1
destination = "udp://127.0.0.1:5000"
[[carrier.program]]
number = 1
id = "news"
short_name = "NEWS"
virtual_channel = "20.1"
source_id = 1
live_input = "cam"
standby_input = "loop"
video = { format = "720p", max_kbps = 12000 }
"#;

    fn bench() -> Bench {
        let plant = crate::config::load(PLAN).unwrap();
        let mut reg = Registry::default();
        let svc = || vec![("service", "news".to_owned())];
        let source = reg.gauge("program_source", svc());
        let forced = reg.gauge("program_source_forced", svc());
        let mut wc = svc();
        wc.push(("codec", "mpeg2".into()));
        let bits = reg.counter("encoder_bits_total", wc.clone());
        let rate = reg.gauge("encoder_rate_bps", wc);
        let input = reg.counter("input_bytes_total", vec![("input", "cam".into())]);
        let ticks = reg.counter("video_ticks_total", vec![]);
        let reduced = reg.counter("video_ticks_reduced_total", vec![]);
        let busy = reg.counter("video_tick_microseconds_total", vec![]);
        let shed = Counter::default();
        reg.add("encoder_shed_total", svc(), Value::Counter(shed.clone()));
        let skipped = reg.gauge("skipped_datagrams_total", vec![("carrier", "1".into())]);
        let s1 = reg.gauge(
            "selfcheck_findings_total",
            vec![("carrier", "1".into()), ("severity", "S1".into())],
        );
        Bench {
            src: Sources {
                registry: Arc::new(reg),
                running: Arc::new(Mutex::new(plant)),
                status: None,
                ready: None,
                files: None,
                modulator: None,
                selfcheck: None,
            },
            source,
            forced,
            bits,
            rate,
            input,
            ticks,
            reduced,
            shed,
            busy,
            skipped,
            s1,
        }
    }

    fn alarm<'a>(doc: &'a Json, key: &str) -> Option<&'a Json> {
        doc["alarms"]["alarms"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["key"] == key)
    }

    /// The live document: a program's rates, source and force as words; an input that
    /// delivers and then goes away; the GPU's shares; and the document meets the OpenAPI
    /// schema of `GET /api/live`.
    #[test]
    fn the_live_document() {
        let b = bench();
        let op = Operator::default();
        let t0 = Instant::now();
        let mut w = Watch::new(t0);
        w.settle = Duration::ZERO;
        b.source.set(1);
        b.rate.set(8_000_000);
        let doc = w.step(&b.src, &op, t0, vec![]);
        let p = &doc["carriers"][0]["programs"][0];
        assert_eq!(p["source"], "live");
        assert_eq!(p["forced"], "auto");
        assert_eq!(p["granted_bps"], 8_000_000);
        assert_eq!(p["format"], "720p");
        assert_eq!(doc["inputs"][0]["present"], Json::Null, "nothing yet");
        assert_eq!(
            doc["inputs"][1]["present"],
            Json::Null,
            "no series: not opened"
        );
        // two seconds of data
        for k in 1..=4u64 {
            b.bits.add(4_000_000);
            b.input.add(1000);
            b.ticks.add(30);
            b.busy.add(30 * 10_000);
            b.reduced.add(if k % 2 == 0 { 30 } else { 0 });
            let doc = w.step(&b.src, &op, t0 + PERIOD * k as u32, vec![]);
            if k == 4 {
                let p = &doc["carriers"][0]["programs"][0];
                assert_eq!(p["produced_bps"], 8_000_000);
                assert_eq!(doc["inputs"][0]["present"], true);
                assert_eq!(doc["gpu"]["tick_use"], 0.6);
                assert_eq!(doc["gpu"]["reduced_share"], 0.5);
                crate::openapi_check::check_answer(
                    "GET",
                    "/api/live",
                    "200 OK",
                    "application/json",
                    &doc.to_string(),
                );
            }
        }
        // the input stops: away after PRESENT_WITHIN, an event each way
        let t = t0 + PERIOD * 4 + PRESENT_WITHIN;
        let doc = w.step(&b.src, &op, t, vec![]);
        assert_eq!(doc["inputs"][0]["present"], false);
        b.input.add(1);
        let doc = w.step(&b.src, &op, t + PERIOD, vec![]);
        assert_eq!(doc["inputs"][0]["present"], true);
        let texts: Vec<String> = op.events_json(0)["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["text"].as_str().unwrap().to_owned())
            .collect();
        assert!(
            texts.iter().any(|t| t.contains("input cam: away"))
                && texts
                    .iter()
                    .any(|t| t.contains("input cam: delivering again")),
            "{texts:?}"
        );
    }

    /// A program on standby is a minor alarm, on the slate a major one, forced or not, and
    /// none while it airs its live input; each change of source and force is an event. The
    /// alarm goes through its states with the conditions: raised, acknowledged, cleared off
    /// the list; raised, cleared unacknowledged (ringback), raised again.
    #[test]
    fn a_program_s_source_alarm() {
        let b = bench();
        let op = Operator::default();
        let t0 = Instant::now();
        let mut w = Watch::new(t0);
        w.settle = Duration::ZERO;
        b.source.set(1);
        let doc = w.step(&b.src, &op, t0, vec![]);
        assert!(alarm(&doc, "source:news").is_none());
        // forced to the slate
        b.forced.set(3);
        b.source.set(3);
        let doc = w.step(&b.src, &op, t0 + PERIOD, vec![]);
        let a = alarm(&doc, "source:news").unwrap();
        assert_eq!(
            (&a["state"], &a["severity"]),
            (&json!("new"), &json!("major"))
        );
        assert!(
            a["detail"].as_str().unwrap().contains("forced to slate"),
            "{a}"
        );
        op.ack("source:news", a["seq"].as_u64()).unwrap();
        // auto, standby while live is not back yet: minor, acknowledged (it eased)
        b.forced.set(0);
        b.source.set(2);
        let doc = w.step(&b.src, &op, t0 + PERIOD * 2, vec![]);
        let a = alarm(&doc, "source:news").unwrap();
        assert_eq!(
            (&a["state"], &a["severity"]),
            (&json!("acknowledged"), &json!("minor"))
        );
        // live again: off the list
        b.source.set(1);
        let doc = w.step(&b.src, &op, t0 + PERIOD * 3, vec![]);
        assert!(alarm(&doc, "source:news").is_none());
        // standby, then live before anyone acknowledged: cleared (ringback), then raised again
        b.source.set(2);
        w.step(&b.src, &op, t0 + PERIOD * 4, vec![]);
        b.source.set(1);
        let doc = w.step(&b.src, &op, t0 + PERIOD * 5, vec![]);
        assert_eq!(alarm(&doc, "source:news").unwrap()["state"], "cleared");
        b.source.set(2);
        let doc = w.step(&b.src, &op, t0 + PERIOD * 6, vec![]);
        let a = alarm(&doc, "source:news").unwrap();
        assert_eq!((&a["state"], &a["count"]), (&json!("new"), &json!(2)));
        let texts: Vec<String> = op.events_json(0)["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["text"].as_str().unwrap().to_owned())
            .collect();
        for want in [
            "NEWS 20.1: source forced slate (was auto)",
            "NEWS 20.1: live → slate",
            "NEWS 20.1: slate → standby",
            "NEWS 20.1: standby → live",
            "alarm cleared: NEWS 20.1 on standby",
        ] {
            assert!(texts.iter().any(|t| t == want), "{want}: {texts:#?}");
        }
    }

    /// The files on disk not what runs is a condition from the second look in a row that
    /// finds it (an API write replaces the file a moment before the lineup that runs follows);
    /// one look raises nothing, and it clears with the first look that finds them the same.
    #[test]
    fn the_files_alarm_needs_two_looks() {
        let mut b = bench();
        let off = Arc::new(AtomicBool::new(false));
        let o = off.clone();
        b.src.files = Some(Arc::new(move || {
            o.load(Ordering::Relaxed)
                .then(|| "the lineup file was edited".to_owned())
        }));
        let op = Operator::default();
        let t0 = Instant::now();
        let mut w = Watch::new(t0);
        off.store(true, Ordering::Relaxed);
        let doc = w.step(&b.src, &op, t0, vec![]);
        assert!(alarm(&doc, "config:files").is_none(), "one look");
        off.store(false, Ordering::Relaxed);
        let doc = w.step(&b.src, &op, t0 + PERIOD, vec![]);
        assert!(alarm(&doc, "config:files").is_none());
        off.store(true, Ordering::Relaxed);
        w.step(&b.src, &op, t0 + PERIOD * 2, vec![]);
        let doc = w.step(&b.src, &op, t0 + PERIOD * 3, vec![]);
        assert_eq!(alarm(&doc, "config:files").unwrap()["state"], "new");
        off.store(false, Ordering::Relaxed);
        let doc = w.step(&b.src, &op, t0 + PERIOD * 4, vec![]);
        assert_eq!(alarm(&doc, "config:files").unwrap()["state"], "cleared");
    }

    /// The first [`SETTLE`] after a program is first seen raise no source alarm (it shows its
    /// slate until its input has delivered for 3 s), and the first after the start no GPU
    /// alarm; after it, both do.
    #[test]
    fn nothing_is_raised_while_the_plant_settles() {
        let b = bench();
        let op = Operator::default();
        let t0 = Instant::now();
        let mut w = Watch::new(t0);
        b.source.set(3);
        b.ticks.add(30);
        b.shed.add(5);
        let doc = w.step(&b.src, &op, t0, vec![]);
        assert!(alarm(&doc, "source:news").is_none() && alarm(&doc, "gpu").is_none());
        b.ticks.add(30);
        b.shed.add(5);
        let doc = w.step(&b.src, &op, t0 + SETTLE - PERIOD, vec![]);
        assert!(alarm(&doc, "source:news").is_none() && alarm(&doc, "gpu").is_none());
        b.ticks.add(30);
        b.shed.add(5);
        let doc = w.step(&b.src, &op, t0 + SETTLE, vec![]);
        assert_eq!(alarm(&doc, "source:news").unwrap()["severity"], "major");
        assert_eq!(alarm(&doc, "gpu").unwrap()["severity"], "major");
    }

    /// The GPU's alarm: half the ticks of the window at reduced effort is minor, a picture
    /// given up is major; it stands for [`GPU_HOLD`] after the last window that called for it
    /// (one alarm for a load that gives a picture up now and then), then clears.
    #[test]
    fn the_gpu_alarm() {
        let b = bench();
        let op = Operator::default();
        let t0 = Instant::now();
        let mut w = Watch::new(t0);
        w.settle = Duration::ZERO;
        let mut t = t0;
        let mut look = |w: &mut Watch, reduced: u64, shed: u64| {
            b.ticks.add(30);
            b.reduced.add(reduced);
            b.shed.add(shed);
            t += PERIOD;
            w.step(&b.src, &op, t, vec![])
        };
        let mut doc = Json::Null;
        for _ in 0..21 {
            doc = look(&mut w, 10, 0);
        }
        assert!(alarm(&doc, "gpu").is_none(), "a third reduced: no alarm");
        for _ in 0..21 {
            doc = look(&mut w, 15, 0);
        }
        assert_eq!(alarm(&doc, "gpu").unwrap()["severity"], "minor");
        doc = look(&mut w, 15, 1);
        assert_eq!(alarm(&doc, "gpu").unwrap()["severity"], "major");
        // held for GPU_HOLD after the last window that called for it, then cleared
        for _ in 0..(GPU_HOLD.as_millis() / PERIOD.as_millis()) - 1 {
            doc = look(&mut w, 0, 0);
        }
        assert_eq!(alarm(&doc, "gpu").unwrap()["state"], "new", "held");
        // (the window still holds the picture given up for GPU_WINDOW: the hold runs from then)
        for _ in 0..(GPU_WINDOW.as_millis() / PERIOD.as_millis()) + 2 {
            doc = look(&mut w, 0, 0);
        }
        assert_eq!(alarm(&doc, "gpu").unwrap()["state"], "cleared");
    }

    /// A carrier's sender that loses datagrams is a major alarm, which the self-check (before
    /// the sender) does not raise: not while the plant settles, raised by a loss, cleared
    /// [`SELFCHECK_HOLD`] after the last.
    #[test]
    fn a_carrier_whose_stream_has_gaps() {
        let b = bench();
        let op = Operator::default();
        let t0 = Instant::now();
        let mut w = Watch::new(t0);
        let mut t = t0;
        let mut look = |w: &mut Watch, skipped: u64| {
            b.skipped.set(skipped);
            t += PERIOD;
            w.step(&b.src, &op, t, vec![])
        };
        // (settling: lost then, not raised)
        let doc = look(&mut w, 8);
        assert!(alarm(&doc, "output:1").is_none(), "{doc}");
        w.settle = Duration::ZERO;
        let doc = look(&mut w, 8);
        assert!(alarm(&doc, "output:1").is_none(), "no new loss");
        let doc = look(&mut w, 40);
        let a = alarm(&doc, "output:1").unwrap();
        assert_eq!(
            (a["severity"].as_str(), a["origin"].as_str()),
            (Some("major"), Some("output"))
        );
        assert!(
            a["detail"].as_str().unwrap().contains("40 skipped late"),
            "{a}"
        );
        let mut doc = doc;
        for _ in 0..(SELFCHECK_HOLD.as_millis() / PERIOD.as_millis()) + 1 {
            doc = look(&mut w, 40);
        }
        assert_eq!(alarm(&doc, "output:1").unwrap()["state"], "cleared");
    }

    /// A carrier's self-check findings while it settles (its first tables and PCRs, after
    /// the start or when a reload adds it) are not raised; one after is, major for S1.
    #[test]
    fn a_carrier_s_first_findings_are_not_alarms() {
        let b = bench();
        let op = Operator::default();
        let t0 = Instant::now();
        let mut w = Watch::new(t0);
        let mut t = t0;
        let mut look = |w: &mut Watch, s1: u64| {
            b.s1.set(s1);
            t += PERIOD;
            w.step(&b.src, &op, t, vec![])
        };
        let mut doc = look(&mut w, 0);
        for _ in 0..4 {
            doc = look(&mut w, 8);
        }
        assert!(alarm(&doc, "selfcheck:1").is_none(), "settling: {doc}");
        for _ in 0..(SETTLE.as_millis() / PERIOD.as_millis()) {
            doc = look(&mut w, 8);
        }
        assert!(alarm(&doc, "selfcheck:1").is_none(), "no finding since");
        doc = look(&mut w, 9);
        assert_eq!(alarm(&doc, "selfcheck:1").unwrap()["severity"], "major");
    }

    /// The self-check's alarm says what failed: the check in words, its PIDs and its clause
    /// (production, 2026-12-09: "counts since the start: S1 8" told the operator nothing).
    #[test]
    fn the_self_check_alarm_names_what_failed() {
        let mut b = bench();
        let notes = crate::selfcheck::Notes::default();
        b.src.selfcheck = Some(notes.clone());
        let op = Operator::default();
        let t0 = Instant::now();
        let mut w = Watch::new(t0);
        let mut t = t0;
        for _ in 0..=(SETTLE.as_millis() / PERIOD.as_millis()) {
            b.s1.set(0);
            t += PERIOD;
            w.step(&b.src, &op, t, vec![]);
        }
        for pid in [0x0044u16, 0x0034] {
            let f = tb_ts_verify::Finding {
                rule: tb_ts_verify::Rule::PidMissing,
                position: tb_ts_verify::Position {
                    byte: 0,
                    packet: 0,
                    pid: Some(pid),
                },
                time: None,
                message: "no packet for 1.03 s on a PID the tables reference (limit 1 s)".into(),
            };
            notes.record(crate::ids::CarrierId::new(1), &f, t);
        }
        b.s1.set(2);
        t += PERIOD;
        let doc = w.step(&b.src, &op, t, vec![]);
        let a = alarm(&doc, "selfcheck:1").unwrap();
        assert_eq!(
            a["detail"], "PIDs 0x0034 and 0x0044 named in the tables but not sent (TR 101 290 1.6)",
            "{a}"
        );
    }
}
