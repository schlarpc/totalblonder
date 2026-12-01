//! From the running plan and a new one to what a reload does (SPEC §13.4): one function,
//! [`plan`], from a plan diff to a list of actions, or to the reasons it is refused.
//!
//! It is correct by construction in one way: it starts from a copy of the running plan, copies
//! in from the new plan only what an action applies, and then compares the copy with the new
//! plan. Whatever is still different, a key it does not apply or a value derived from one, is
//! a refusal. So a change the server cannot make live is never half made: the reload is
//! refused whole.

use std::collections::BTreeMap;

use crate::config::{
    CarrierPlan, CodecPlan, Format, OverloadPlan, Plant, ProgramPlan, StatmuxPlan,
};
use crate::time::HZ;

/// What the hub was built for at start, which a reload must fit in: its tick, the formats
/// its arenas have room for, the H.264 picture memory it took.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Limits {
    /// The hub's tick, 27 MHz ticks: the shortest frame period of every format at start
    /// (`video::hub_tick`). A format must be a whole number of ticks.
    pub tick: u64,
    /// Per service, the formats of the MPEG-2 sessions the arenas were sized for: its ladder
    /// and the rasters it was given room for (`ProgramPlan::reserved_rasters`).
    pub mpeg2_formats: BTreeMap<String, Vec<Format>>,
    /// Per service, the bytes of picture memory an H.264 program was given
    /// (`video::h264_picture_bytes_of`).
    pub h264_bytes: BTreeMap<String, u64>,
}

impl Limits {
    /// The limits of the hub made for `plant`.
    pub fn of(plant: &Plant) -> Limits {
        let plans: Vec<&ProgramPlan> = plant.carriers.iter().flat_map(|c| &c.programs).collect();
        let mut l = Limits {
            tick: crate::video::hub_tick(&plans),
            ..Limits::default()
        };
        for p in plans {
            match p.codec {
                CodecPlan::Mpeg2 => {
                    let mut f: Vec<Format> = p.ladder.clone();
                    f.extend(p.reserved_rasters());
                    l.mpeg2_formats.insert(p.service.clone(), f);
                }
                CodecPlan::H264 { .. } => {
                    l.h264_bytes
                        .insert(p.service.clone(), crate::video::h264_picture_bytes_of(p));
                }
            }
        }
        l
    }
}

/// The tables' part of a reload: what the table thread builds from now on.
#[derive(Debug, Clone, PartialEq)]
pub struct TablesChange {
    /// Each carrier's lineup, by carrier id (names changed in it).
    pub lineups: Vec<(crate::ids::CarrierId, tb_psip::lineup::Carrier)>,
    /// The guide's settings.
    pub guide: tb_psip::build::GuideConfig,
    /// The rating systems of our own.
    pub ratings: Vec<tb_psip::rating::RatingSystem>,
    /// The schedule file.
    pub schedule: Option<std::path::PathBuf>,
}

/// One program's part of a reload, for the video hub (which finds the program by its service
/// id, not by a place in a list).
#[derive(Debug, Clone, PartialEq)]
pub struct ProgramChange {
    /// The program's service id.
    pub service: String,
    /// The program as the new plan has it.
    pub plan: ProgramPlan,
    /// Its encoder's stream changes (format, ceiling, film, raster, ladder, x264's settings):
    /// the hub switches it to the new plan at its rung, through the step-down's machinery.
    pub video: bool,
    /// Its statmux floor or weight changes (and nothing that needs a switch).
    pub limits: bool,
    /// Its importance changes.
    pub priority: bool,
    /// Its subtitle file changes.
    pub captions: bool,
}

/// What a reload applies, in the order it is applied: the hub (programs, statmux, overload),
/// then the tables.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Plan {
    /// The programs that change.
    pub programs: Vec<ProgramChange>,
    /// The statmux's settings, when they change.
    pub statmux: Option<StatmuxPlan>,
    /// The overload governor's settings, when they change.
    pub overload: Option<OverloadPlan>,
    /// The tables, when what they are built from changes.
    pub tables: Option<TablesChange>,
}

impl Plan {
    /// Nothing to apply.
    pub fn is_empty(&self) -> bool {
        self.programs.is_empty()
            && self.statmux.is_none()
            && self.overload.is_none()
            && self.tables.is_none()
    }

    /// One line per action, for the reload's report.
    pub fn describe(&self) -> Vec<String> {
        let mut v = Vec::new();
        for p in &self.programs {
            let mut what = Vec::new();
            if p.video {
                what.push("video (encoder switch)");
            }
            if p.limits {
                what.push("statmux floor or weight");
            }
            if p.priority {
                what.push("importance");
            }
            if p.captions {
                what.push("subtitle file");
            }
            if what.is_empty() {
                what.push("names");
            }
            v.push(format!("{}: {}", p.service, what.join(", ")));
        }
        if self.statmux.is_some() {
            v.push("statmux settings".into());
        }
        if self.overload.is_some() {
            v.push("overload settings".into());
        }
        if self.tables.is_some() {
            v.push("tables (names, guide, ratings)".into());
        }
        v
    }
}

/// Why something of a reload cannot be applied live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// What: a key, or a part of the plan.
    pub what: String,
    /// Why a restart is needed for it.
    pub why: String,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.what, self.why)
    }
}

fn refuse(what: impl Into<String>, why: impl Into<String>) -> Refusal {
    Refusal {
        what: what.into(),
        why: why.into(),
    }
}

/// The period of a format, 27 MHz ticks.
fn period(f: Format) -> u64 {
    let (n, d) = f.fps();
    HZ * u64::from(d) / u64::from(n)
}

/// The program's part: its change and its plan as the change leaves it (the running plan with
/// what the change applies), or why its video cannot change live.
fn program(
    old: &ProgramPlan,
    new: &ProgramPlan,
    limits: &Limits,
) -> Result<(Option<ProgramChange>, ProgramPlan), Refusal> {
    let mut m = old.clone();
    let mut c = ProgramChange {
        service: old.service.clone(),
        plan: new.clone(),
        video: false,
        limits: false,
        priority: false,
        captions: false,
    };
    // names: only in the tables (the CVCT, the EIT, a PMT's component names)
    m.psip.channel.short_name = new.psip.channel.short_name.clone();
    m.psip.channel.long_name = new.psip.channel.long_name.clone();
    if m.psip.audio.len() == new.psip.audio.len() {
        for (a, b) in m.psip.audio.iter_mut().zip(&new.psip.audio) {
            a.component_name = b.component_name.clone();
        }
    }
    let names = m.psip != old.psip;
    // the video
    let video = old.format != new.format
        || old.max_bps != new.max_bps
        || old.vbv_bits != new.vbv_bits
        || old.film != new.film
        || old.ladder != new.ladder
        || old.raster_source != new.raster_source
        || old.codec != new.codec;
    if video {
        let what = format!("service {:?}: video", old.service);
        if std::mem::discriminant(&old.codec) != std::mem::discriminant(&new.codec) {
            return Err(refuse(
                what,
                "the codec changes: the PMT's stream_type changes with it, which needs a PMT \
                 switch of the video at a frame (not built)",
            ));
        }
        if old.passthrough.is_some() || new.passthrough.is_some() {
            return Err(refuse(
                what,
                "the program passes its input through: its gates were made for its format at \
                 start",
            ));
        }
        if let Some(f) = new
            .ladder
            .iter()
            .chain(&[new.format])
            .find(|f| !period(**f).is_multiple_of(limits.tick.max(1)))
        {
            return Err(refuse(
                what,
                format!(
                    "the video hub's tick was set at start from the formats then ({:.2} Hz); \
                     {} needs a shorter one",
                    HZ as f64 / limits.tick.max(1) as f64,
                    f.name()
                ),
            ));
        }
        match new.codec {
            CodecPlan::Mpeg2 => {
                let room = limits.mpeg2_formats.get(&old.service);
                let need: Vec<Format> = new
                    .ladder
                    .iter()
                    .copied()
                    .chain(new.reserved_rasters())
                    .collect();
                if let Some(f) = need.iter().find(|f| room.is_none_or(|r| !r.contains(f))) {
                    return Err(refuse(
                        what,
                        format!(
                            "the GPU's arenas were sized at start for this program's formats \
                             ({}); {} has no room",
                            room.map_or(String::new(), |r| r
                                .iter()
                                .map(|f| f.name())
                                .collect::<Vec<_>>()
                                .join(", ")),
                            f.name()
                        ),
                    ));
                }
            }
            CodecPlan::H264 { .. } => {
                let had = limits.h264_bytes.get(&old.service).copied().unwrap_or(0);
                let need = crate::video::h264_picture_bytes_of(new);
                if need > had {
                    return Err(refuse(
                        what,
                        format!(
                            "the H.264 picture memory was sized at start ({had} bytes); the new \
                             formats need {need}"
                        ),
                    ));
                }
            }
        }
        m.format = new.format;
        m.max_bps = new.max_bps;
        m.vbv_bits = new.vbv_bits;
        m.film = new.film;
        m.ladder = new.ladder.clone();
        m.raster_source = new.raster_source;
        m.codec = new.codec;
        c.video = true;
    }
    if old.min_bps != new.min_bps || old.weight != new.weight {
        m.min_bps = new.min_bps;
        m.weight = new.weight;
        c.limits = !c.video;
    }
    if old.priority != new.priority {
        m.priority = new.priority;
        c.priority = true;
    }
    if old.subtitles != new.subtitles && old.subtitles.is_some() && new.subtitles.is_some() {
        m.subtitles = new.subtitles.clone();
        c.captions = true;
    }
    let any = names || c.video || c.limits || c.priority || c.captions;
    Ok((any.then_some(c), m))
}

/// What a reload from `old` to `new` applies, or every reason it is refused. `limits` are
/// those of the hub as it was built ([`Limits::of`] the plan at start).
pub fn plan(old: &Plant, new: &Plant, limits: &Limits) -> Result<Plan, Vec<Refusal>> {
    let mut m = old.clone();
    let mut out = Plan::default();
    let mut refused = Vec::new();
    // the statmux's and the governor's settings
    if let (Some(a), Some(b)) = (old.statmux, new.statmux)
        && a != b
    {
        m.statmux = Some(b);
        out.statmux = Some(b);
    }
    if old.overload != new.overload {
        m.overload = new.overload;
        out.overload = Some(new.overload);
    }
    // the programs, carrier by carrier, matched by carrier id and service id
    for mc in m.carriers.iter_mut() {
        let Some(nc) = new.carriers.iter().find(|c| c.id == mc.id) else {
            continue;
        };
        if mc.programs.len() != nc.programs.len() {
            continue;
        }
        for (mp, np) in mc.programs.iter_mut().zip(&nc.programs) {
            if mp.service != np.service {
                continue;
            }
            match program(mp, np, limits) {
                Ok((c, p)) => {
                    out.programs.extend(c);
                    *mp = p;
                }
                Err(r) => {
                    refused.push(r);
                    // (taken as is, so what else differs is named once, below)
                    *mp = np.clone();
                }
            }
        }
        // the lineup is the programs' PSIP; the budget lines are an explanation
        let psip: Vec<_> = mc.programs.iter().map(|p| p.psip.clone()).collect();
        if let Ok(l) = tb_psip::lineup::Carrier::new(mc.lineup.tsid(), psip) {
            mc.lineup = l;
        }
        mc.budget = nc.budget.clone();
    }
    // the tables: what they are built from
    let lineups_changed = m
        .carriers
        .iter()
        .zip(&old.carriers)
        .any(|(a, b)| a.lineup != b.lineup);
    if lineups_changed
        || old.guide != new.guide
        || old.ratings != new.ratings
        || old.schedule != new.schedule
    {
        m.guide = new.guide;
        m.ratings = new.ratings.clone();
        m.schedule = new.schedule.clone();
        out.tables = Some(TablesChange {
            lineups: m
                .carriers
                .iter()
                .map(|c| (c.id, c.lineup.clone()))
                .collect(),
            guide: new.guide,
            ratings: new.ratings.clone(),
            schedule: new.schedule.clone(),
        });
    }
    // whatever is still different cannot be applied live
    m.warnings.clone_from(&new.warnings);
    m.notes.clone_from(&new.notes);
    if m != *new {
        let more = differences(&m, new);
        if more.is_empty() && refused.is_empty() {
            refused.push(refuse("the plan", "a difference no rule names"));
        }
        refused.extend(more);
    }
    if refused.is_empty() {
        Ok(out)
    } else {
        Err(refused)
    }
}

/// The parts of two plans that differ, named, each with why it needs a restart.
pub fn differences(a: &Plant, b: &Plant) -> Vec<Refusal> {
    let mut v = Vec::new();
    macro_rules! field {
        ($f:ident, $what:expr, $why:expr) => {
            if a.$f != b.$f {
                v.push(refuse($what, $why));
            }
        };
    }
    field!(
        output,
        "[output]",
        "it moves the output's time base, sockets or pacing"
    );
    field!(
        leap,
        "GPS − UTC",
        "the STT's fields are in each mux's configuration"
    );
    field!(
        dst,
        "daylight saving",
        "the STT's fields are in each mux's configuration"
    );
    field!(guide, "[guide]", "the guide's settings");
    field!(video, "the video device", "the GPU is set up at start");
    field!(
        transform_blocks,
        "transform blocks",
        "the GPU is set up at start"
    );
    field!(
        decode,
        "[input] decode",
        "the decoder pool is set up at start"
    );
    field!(
        card,
        "decoded pictures on the card",
        "the decoder pool is set up at start"
    );
    field!(
        inputs_per_worker,
        "inputs per worker",
        "the decoder pool is set up at start"
    );
    field!(
        spare_cpu_cores,
        "spare CPU cores",
        "the decoder placement is set up at start"
    );
    field!(
        input_clock_locked,
        "[input] clock",
        "inputs' mappers are made at start"
    );
    field!(
        control,
        "[control]",
        "the control API's listener is made at start"
    );
    field!(
        state,
        "[state] file",
        "versions and source ids stay in the file started with"
    );
    field!(
        device,
        "[modulator]",
        "a reload never changes what the modulator is given"
    );
    field!(schedule, "the schedule file", "the guide's settings");
    field!(
        statmux,
        "[statmux]",
        "turning the statmux on or off changes every rate model"
    );
    field!(inputs, "inputs", "inputs are made at start");
    field!(ratings, "rating systems", "the guide's settings");
    field!(overload, "[overload]", "the governor's settings");
    field!(
        telemetry,
        "[telemetry]",
        "the exporters are set up at start"
    );
    field!(
        passthrough,
        "[passthrough]",
        "passthrough's gates are made at start"
    );
    field!(
        experiment,
        "[experiment]",
        "`[experiment]` is never applied live"
    );
    for c in &a.carriers {
        match b.carriers.iter().find(|x| x.id == c.id) {
            None => v.push(refuse(format!("carrier {}", c.id), "a carrier is removed")),
            Some(d) => carrier(c, d, &mut v),
        }
    }
    for d in b
        .carriers
        .iter()
        .filter(|d| a.carriers.iter().all(|c| c.id != d.id))
    {
        v.push(refuse(format!("carrier {}", d.id), "a carrier is added"));
    }
    v
}

fn carrier(a: &CarrierPlan, b: &CarrierPlan, v: &mut Vec<Refusal>) {
    let at = |s: &str| format!("carrier {}: {s}", a.id);
    let why = "carriers are changed only at start (mux, pacer, sockets, the modulator)";
    if a.destination != b.destination {
        v.push(refuse(at("destination"), why));
    }
    if a.interface != b.interface {
        v.push(refuse(at("interface"), why));
    }
    if a.rate != b.rate {
        v.push(refuse(at("rate"), why));
    }
    if a.video_pool_ts != b.video_pool_ts {
        v.push(refuse(
            at("video pool"),
            "the statmux's pool changes (audio, tables or the rate changed)",
        ));
    }
    if a.lineup.tsid() != b.lineup.tsid() {
        v.push(refuse(at("tsid"), why));
    }
    let services = |c: &CarrierPlan| {
        c.programs
            .iter()
            .map(|p| p.service.clone())
            .collect::<Vec<_>>()
    };
    if services(a) != services(b) {
        v.push(refuse(
            at("programs"),
            "programs are added, removed or moved only at start",
        ));
        return;
    }
    for (p, q) in a.programs.iter().zip(&b.programs) {
        let before = v.len();
        let at = |s: &str| format!("service {:?}: {s}", p.service);
        macro_rules! field {
            ($f:ident, $what:expr, $why:expr) => {
                if p.$f != q.$f {
                    v.push(refuse(at($what), $why));
                }
            };
        }
        field!(
            id,
            "the program",
            "a program added, moved or given another number is a new program"
        );
        field!(audio, "audio", "a program's audio tracks are made at start");
        field!(live, "live input", "a program's inputs are wired at start");
        field!(
            standby,
            "standby input",
            "a program's inputs are wired at start"
        );
        field!(
            passthrough,
            "passthrough",
            "passthrough's gates are made at start"
        );
        field!(
            source_captions,
            "captions",
            "the PMT's caption service descriptor changes (a PMT switch at a frame)"
        );
        field!(
            subtitles,
            "captions",
            "captions on or off change the PMT's caption service descriptor"
        );
        if p.psip.channel != q.psip.channel {
            v.push(refuse(
                at("channel"),
                "the channel number, source_id and service_type are its identity on air",
            ));
        }
        if p.psip.video != q.psip.video {
            v.push(refuse(
                at("the PMT's video entry"),
                "its codec or caption service descriptor changes, which needs a PMT switch of \
                 the video at a frame (not built)",
            ));
        }
        if p.psip.audio != q.psip.audio {
            v.push(refuse(
                at("the PMT's audio entries"),
                "audio tracks are made at start",
            ));
        }
        if p.psip.number != q.psip.number || p.psip.pmt_pid != q.psip.pmt_pid {
            v.push(refuse(at("program number"), "PIDs follow it"));
        }
        let rest = ProgramPlan {
            psip: q.psip.clone(),
            ..p.clone()
        };
        if rest != *q && v.len() == before {
            v.push(refuse(
                at("the program"),
                "a change of its plan no rule names",
            ));
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]
mod tests {
    use super::*;
    use crate::config::tests::plant as text;

    /// The running plan: statmux on, two 480i programs, the first on a live input with a
    /// subtitle file and a labeled track.
    /// `a` and `b` are added to the programs' video tables, or replace their format and
    /// ceiling when they name a format.
    fn base(a: &str, b: &str) -> String {
        let v = |x: &str| {
            if x.contains("format") {
                x.trim_start_matches(", ").to_owned()
            } else {
                format!("format = \"480i\", max_kbps = 4000{x}")
            }
        };
        text(
            "[statmux]\nenabled = true\n",
            &[
                &format!(
                    "live_input = \"in\"\nvideo = {{ {} }}\n\
                     captions = {{ from = \"file\", file = \"/x.srt\" }}\n\
                     audio = [ {{ language = \"eng\", label = \"Main\" }} ]",
                    v(a)
                ),
                &format!("video = {{ {} }}", v(b)),
            ],
            "[[input.udp]]\nid = \"in\"\nbind = \"127.0.0.1:5000\"\n\
             [[input.udp]]\nid = \"in2\"\nbind = \"127.0.0.1:5002\"\n",
        )
    }

    fn run(old: &str, new: &str) -> Result<Plan, Vec<Refusal>> {
        let a = crate::config::load(old).unwrap();
        let b = crate::config::load(new).unwrap();
        plan(&a, &b, &Limits::of(&a))
    }

    fn refused(old: &str, new: &str) -> String {
        run(old, new)
            .unwrap_err()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_same_plan_is_nothing() {
        let a = base("", "");
        assert!(run(&a, &a).unwrap().is_empty());
    }

    /// Floors, weights and importance are in place; a ceiling or film mode is a switch;
    /// names, labels and the guide are the tables'.
    #[test]
    fn what_applies_live() {
        let a = base("", "");
        let p = run(&a, &base(", min_kbps = 2000, weight = 2.0", "")).unwrap();
        assert_eq!(p.programs.len(), 1);
        assert!(p.programs[0].limits && !p.programs[0].video, "{p:?}");
        assert!(p.tables.is_none());
        let p = run(&a, &base("", ", format = \"480i\", max_kbps = 3000")).unwrap();
        assert_eq!(p.programs[0].service, "t");
        assert!(p.programs[0].video && !p.programs[0].limits, "{p:?}");
        let p = run(
            &a,
            &a.replace("short_name = \"P1\"", "short_name = \"NEW\""),
        )
        .unwrap();
        let t = p.tables.expect("names are the tables'");
        assert_ne!(
            t.lineups[0].1.programs()[0].channel,
            crate::config::load(&a).unwrap().carriers[0]
                .lineup
                .programs()[0]
                .channel
        );
        let p = run(&a, &a.replace("label = \"Main\"", "label = \"Other\"")).unwrap();
        assert!(p.tables.is_some());
        let p = run(
            &a,
            &a.replace("[statmux]", "[guide]\nlength_h = 12\n[statmux]"),
        )
        .unwrap();
        assert!(p.tables.is_some() && p.programs.is_empty());
        let p = run(&a, &format!("{a}\n[tuning.statmux]\nalpha = 0.5\n")).unwrap();
        assert!(p.statmux.is_some());
        let p = run(
            &a,
            &a.replace("[statmux]", "[overload]\nenabled = false\n[statmux]"),
        )
        .unwrap();
        assert!(p.overload.is_some());
        let p = run(
            &a,
            &a.replace("number = 2\n", "number = 2\nimportance = 3\n"),
        )
        .unwrap();
        assert!(p.programs[0].priority);
        let p = run(&a, &a.replace("/x.srt", "/y.srt")).unwrap();
        assert!(p.programs[0].captions);
        let p = run(&a, &base("", ", film = true")).unwrap();
        assert!(p.programs[0].video);
    }

    /// What needs a restart is refused whole, each part with its reason.
    #[test]
    fn what_needs_a_restart() {
        let a = base("", "");
        let r = refused(&a, &base("", ", codec = \"h264\""));
        assert!(r.contains("codec"), "{r}");
        // (and with it a name change, which alone would apply: refused whole)
        let both =
            base("", ", codec = \"h264\"").replace("short_name = \"P1\"", "short_name = \"X\"");
        assert!(run(&a, &both).is_err());
        let r = refused(
            &a,
            &base("", ", format = \"720p\", max_kbps = 8000, ladder = []"),
        );
        assert!(r.contains("tick") || r.contains("arenas"), "{r}");
        let r = refused(
            &a,
            &base("", ", format = \"1080i\", max_kbps = 8000, ladder = []"),
        );
        assert!(r.contains("arenas"), "{r}");
        let r = refused(
            &a,
            &a.replace("live_input = \"in\"", "live_input = \"in2\""),
        );
        assert!(r.contains("live input"), "{r}");
        let r = refused(
            &a,
            &a.replace("[statmux]", "[output]\ndelay_ms = 1500\n[statmux]"),
        );
        assert!(r.contains("[output]"), "{r}");
        let r = refused(
            &a,
            &a.replace("[statmux]\nenabled = true", "[statmux]\nenabled = false"),
        );
        assert!(r.contains("[statmux]"), "{r}");
        let r = refused(
            &a,
            &a.replace("virtual_channel = \"20.2\"", "virtual_channel = \"20.9\""),
        );
        assert!(r.contains("channel"), "{r}");
        let r = refused(
            &a,
            &a.replace("label = \"Main\" ", "label = \"Main\", layout = \"5.1\" "),
        );
        assert!(r.contains("audio"), "{r}");
        let more = a.replace(
            "[[input.udp]]\nid = \"in\"",
            "[[carrier.program]]\nnumber = 3\nid = \"u\"\nshort_name = \"P3\"\n\
             virtual_channel = \"20.3\"\nsource_id = 3\nvideo = { format = \"480i\", max_kbps = 2000 }\n\
             [[input.udp]]\nid = \"in\"",
        );
        let r = refused(&a, &more);
        assert!(r.contains("programs"), "{r}");
        let r = refused(
            &a,
            &a.replace("captions = { from = \"file\", file = \"/x.srt\" }\n", ""),
        );
        assert!(r.contains("captions"), "{r}");
    }

    /// A program may go to a format of the ladder it was built with (the arenas have room for
    /// it); not to one another program's ladder has.
    #[test]
    fn the_hub_s_limits() {
        let a = base(", format = \"1080i\", max_kbps = 15000", "");
        let p = run(
            &a,
            &base(", format = \"480i\", max_kbps = 4000, ladder = []", ""),
        )
        .unwrap();
        assert!(p.programs[0].video, "{p:?}");
        let r = refused(
            &a,
            &base(
                ", format = \"1080i\", max_kbps = 15000",
                ", format = \"1080i\", max_kbps = 15000, ladder = []",
            ),
        );
        assert!(r.contains("arenas"), "{r}");
    }
}
