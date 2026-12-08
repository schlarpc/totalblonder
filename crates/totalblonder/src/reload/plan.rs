//! From the running plan and a new one to what a reload does (SPEC §13.4): one function,
//! [`plan`], from a plan diff to a list of actions, or to the reasons it is refused.
//!
//! It is correct by construction in one way: it starts from a copy of the running plan, copies
//! in from the new plan only what an action applies, and then compares the copy with the new
//! plan. Whatever is still different, a key it does not apply or a value derived from one, is
//! a refusal. So a change the server cannot make live is never half made: the reload is
//! refused whole.

use crate::config::{
    AudioPlan, CarrierPlan, CodecPlan, OverloadPlan, Plant, ProgramPlan, StatmuxPlan,
};

/// What the hub was built with at start, which a reload must fit: the size of its extents
/// (one session of a format must fit one). Nothing else of the start bounds a reload (SPEC
/// §13.4). Not the hub's tick: it is the same for every line-up, `video::HUB_TICK`, and
/// every format is a whole number of it. Not a number of extents: there are as many as the
/// card has memory for, and a session that finds none waits for one. Not the H.264
/// programs' picture memory: a program takes a slot when it becomes H.264 and gives it
/// back (`crate::pictures`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Limits {
    /// Bytes of one extent (`[tuning.gpu] extent_mib`, which needs a restart).
    pub extent_bytes: u64,
}

impl Limits {
    /// The limits of the hub made for `plant`.
    pub fn of(plant: &Plant) -> Limits {
        Limits {
            extent_bytes: plant.extents.bytes,
        }
    }

    /// Why the hub cannot hold `plant`'s programs, if it cannot: a format one session of
    /// which does not fit an extent (no card's memory cures that). How many extents the
    /// MPEG-2 programs need, and how many programs are H.264, is not counted: whether the
    /// card has the memory is asked of the driver when a session opens, and a program that
    /// finds none waits, while the decoders that can leave the card do (SPEC §13.4). (Until
    /// 2026-12-03 the extents were counted against a number set at start, `[tuning.gpu]
    /// max_extents`, and the H.264 programs' pictures against those the arenas were laid
    /// out with, `spare_sessions` more than the programs at start; a plan past either was
    /// refused.)
    pub fn fit(&self, plant: &Plant) -> Vec<Refusal> {
        let plans: Vec<&ProgramPlan> = plant.carriers.iter().flat_map(|c| &c.programs).collect();
        let mut v = Vec::new();
        if let Err(e) = crate::video::formats_fit_extents(&plans, self.extent_bytes) {
            v.push(refuse("MPEG-2 sessions", e));
        }
        v
    }
}

/// The tables' part of a reload: what the table thread builds from now on.
#[derive(Debug, Clone, PartialEq)]
pub struct TablesChange {
    /// Each carrier's lineup, by carrier id (names changed in it, programs added or taken
    /// off).
    pub lineups: Vec<(crate::ids::CarrierId, tb_psip::lineup::Carrier)>,
    /// Each carrier's service ids, in its lineup's order (for the schedule file).
    pub services: Vec<(crate::ids::CarrierId, Vec<String>)>,
    /// The guide's settings.
    pub guide: tb_psip::build::GuideConfig,
    /// The rating systems of our own.
    pub ratings: Vec<tb_psip::rating::RatingSystem>,
    /// Whether the plant has an HLS input (the guide reads its events).
    pub hls: bool,
    /// The schedule file.
    pub schedule: Option<std::path::PathBuf>,
    /// The STT's daylight-saving rule.
    pub dst: tb_psip::gps::DstRule,
}

/// One program's part of a reload, for the video hub (which finds the program by its service
/// id, not by a place in a list).
#[derive(Debug, Clone, PartialEq)]
pub struct ProgramChange {
    /// The program's service id.
    pub service: String,
    /// The program as the new plan has it.
    pub plan: ProgramPlan,
    /// Its encoder's stream changes (format, ceiling, film, raster, aspect, ladder, x264's
    /// settings): the hub switches it to the new plan at its rung, through the step-down's
    /// machinery.
    pub video: bool,
    /// Its statmux floor or weight changes (and nothing that needs a switch).
    pub limits: bool,
    /// Its importance changes.
    pub priority: bool,
    /// Its identity on air changes: its channel number, its `source_id` or its service
    /// type. They are in the tables alone (the CVCT, and what is keyed by the `source_id`:
    /// the EITs and ETTs), which are rebuilt; its streams, its PIDs and its PMT are not
    /// touched. The hub takes the channel number for the program's slate and its events.
    pub identity: bool,
    /// Its captions change (`captions.*`: where they come from, their language, track or
    /// file): the hub's caption feed takes the new setting and captioner at once, in the
    /// running stream (`crate::captions`: the source that stops is erased, the PMT and EIT
    /// announce what is sent).
    pub captions: bool,
    /// Its PMT's video entry changes (codec, level, STD_descriptor): the PMT
    /// changes at the new stream's first access unit (SPEC §7.8), and until then every table
    /// keeps the entry on air (`on_air::CarrierTables::hold_video`).
    pub pmt_video: bool,
    /// Its audio tracks change: the steps, in the order they go on air.
    pub audio: Option<AudioPlanChange>,
    /// Its live or standby input changes (`crate::inputs`): the role goes down the fallback
    /// chain and comes back up on the new input.
    pub inputs: bool,
    /// Its passthrough changes: a stream opted in or out (`passthrough`), or its gates'
    /// settings (`vbv_delay`, `trusted_dialnorm`). Its passthrough is made anew at a safe
    /// point, on new queues (`crate::reload`, `crate::inputs`); an MPEG-2 program whose video
    /// opts in or out also switches its encoder (`video`).
    pub gates: bool,
    /// Whether its audio tracks follow its live input changes (no level sets `audio`, or one
    /// now does, SPEC §8.3): nothing on air at once; the follower reads it from the plan that
    /// runs. (Until 2026-12-08 such a reload was `unchanged`, the plan that runs kept the old
    /// setting, and a program whose `audio` was removed did not follow its input.)
    pub follows: bool,
}

/// A reload's change of a program's audio tracks (SPEC §13.4): one step per track, in an
/// order in which every state on the way keeps the lineup's rules (one primary track, a
/// complete main track, AC-3 on an ordinary service: `tb_psip::lineup::Carrier::new`) and
/// needs no more audio rate than the old tracks or the new ones do.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioPlanChange {
    /// The steps.
    pub steps: Vec<TrackStepPlan>,
    /// The program's tracks before (planned entries), for the tables' hold.
    pub before: Vec<tb_psip::lineup::Audio>,
}

/// One track's step ([`AudioPlanChange`]).
#[derive(Debug, Clone, PartialEq)]
pub struct TrackStepPlan {
    /// The track's PID.
    pub pid: u16,
    /// Its place in the old list (`None`: added).
    pub old: Option<usize>,
    /// Its place in the new list (`None`: taken off).
    pub new: Option<usize>,
    /// The program's tracks once the step is made (planned entries, by PID).
    pub after: Vec<tb_psip::lineup::Audio>,
}

/// A program a reload adds to a running carrier, or takes off one (SPEC §13.4). A program
/// moved to another carrier, or to another number on its carrier, is one taken off and one
/// added, the service (its channel, `source_id` and guide) the same.
#[derive(Debug, Clone, PartialEq)]
pub struct Member {
    /// Its carrier.
    pub carrier: crate::ids::CarrierId,
    /// The program (the new plan's for one added, the running plan's for one taken off).
    pub plan: ProgramPlan,
}

/// What a reload applies, in the order it is applied: the hub (programs, statmux, overload),
/// then the tables.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Plan {
    /// The programs that change.
    pub programs: Vec<ProgramChange>,
    /// Programs added.
    pub added: Vec<Member>,
    /// Programs taken off.
    pub removed: Vec<Member>,
    /// The statmux's settings, when they change.
    pub statmux: Option<StatmuxPlan>,
    /// The overload governor's settings, when they change.
    pub overload: Option<OverloadPlan>,
    /// Viewing's settings (`[tuner]`, SPEC §13.6), when they change: read by its requests
    /// from the plan that runs, so they are taken once the reload puts the new plan there.
    pub viewing: Option<crate::config::TunerPlan>,
    /// Where the lineup is kept and what the host allows it (`[lineup]`, `[listen]`, SPEC
    /// §13.5.1), when they change. No thread holds them: this reload has read the lineup from
    /// the new place and checked it against the new fence, and the control API writes the
    /// lineup file the accepted reload names. Put in the plan that runs, which `GET
    /// /api/config` explains.
    pub lineup: Option<crate::config::LineupPlan>,
    /// The tables, when what they are built from changes.
    pub tables: Option<TablesChange>,
    /// The inputs, or the programs' inputs, change (`crate::inputs::InputSet::apply`).
    pub inputs: bool,
    /// `[tuning.passthrough]` changes: the gates of every program that passes are made anew
    /// at a safe point.
    pub gates: bool,
    /// `[input] clock` changes: every input is started again with mapper sessions that
    /// follow or lock to the producer's clock (`crate::inputs`).
    pub clock: bool,
    /// `[tuning.decode] ready_workers`, when it changes: the decoder pool keeps that many
    /// workers ready from now (`crate::ready`); no input is touched.
    pub ready_workers: Option<u8>,
    /// `[tuning.decode] spare_cpu_cores`, when it changes: the cores the decoders' placement
    /// keeps idle from now (`placement::Policy::spare_cores`); no input is moved by it.
    pub spare_cores: Option<f64>,
    /// `[[output.interface]] multicast_ttl`, when one changes: each interface's TTL, by its
    /// index, set on the sockets of the carriers sent through it (`tb_output::sink::TtlHandle`);
    /// the datagrams sent after it have it.
    pub multicast_ttl: Option<Vec<u32>>,
    /// The modulator supervisor's desired state, when it changes: the programs each stream
    /// carries (compared, never written), and the slots and the RF plan's `carriers_on` as the
    /// carriers added and taken off make them (written only in `apply` mode,
    /// within every guard of the supervisor: [`crate::reload::modulator_lines`]).
    pub modulator: Option<tb_eqam::plan::DesiredState>,
    /// `[modulator.program_table]`, when it changes: the supervisor's thread takes the new
    /// settings of the program-table patch and of the table's alarm (SPEC §10.4).
    pub program_table: Option<crate::device::TableSettings>,
    /// The PCR interval, ms, when the muxes' own settings change (the PCR interval, the
    /// null floor): only while no carrier runs (every carrier's mux is made with them; a
    /// reload takes every carrier off first, `reload::stage`). The carriers added are made
    /// with the new plan's; the hub and the programs' factory take the interval.
    pub output: Option<u64>,
    /// Carriers added (the new plan's; their programs are in [`Plan::added`]): a mux, its
    /// thread, its socket on its interface's pacer, its self-check, its tables, its statmux
    /// controller, made before anything is applied.
    pub carriers_added: Vec<CarrierPlan>,
    /// Carriers taken off (the running plan's; their programs are in [`Plan::removed`]):
    /// each ends once its programs have gone, after its last packets.
    pub carriers_removed: Vec<CarrierPlan>,
    /// The experiment (`--experiment FILE`, GUIDE §13), when its file changed: the new one, or
    /// none. The hub and the muxes take it at once.
    pub experiment: Option<Option<crate::config::ExperimentPlan>>,
    /// What changes beside the signal path (telemetry, the control API, the state file, the
    /// modulator's supervisor): made anew and replaced whole, no
    /// carrier touched ([`crate::reload::beside`]).
    pub beside: crate::reload::beside::BesideChange,
}

impl Plan {
    /// Nothing to apply.
    pub fn is_empty(&self) -> bool {
        self.programs.is_empty()
            && self.added.is_empty()
            && self.removed.is_empty()
            && self.statmux.is_none()
            && self.overload.is_none()
            && self.viewing.is_none()
            && self.lineup.is_none()
            && self.tables.is_none()
            && !self.inputs
            && !self.gates
            && self.ready_workers.is_none()
            && self.spare_cores.is_none()
            && self.multicast_ttl.is_none()
            && self.modulator.is_none()
            && self.program_table.is_none()
            && self.carriers_added.is_empty()
            && self.carriers_removed.is_empty()
            && self.experiment.is_none()
            && self.output.is_none()
            && self.beside.is_empty()
    }

    /// One line per action, for the reload's report.
    pub fn describe(&self) -> Vec<String> {
        let mut v = Vec::new();
        match &self.experiment {
            Some(Some(e)) => v.push(format!(
                "experiment: now for {} (GUIDE §13; not for production)",
                e.services.join(", ")
            )),
            Some(None) => v.push("experiment: ended".to_owned()),
            None => {}
        }
        if let Some(n) = self.ready_workers {
            v.push(format!(
                "decoder workers kept ready ahead: {n} (more are made one at a time, when \
                 the card has room; with fewer the newest go)"
            ));
        }
        if let Some(t) = &self.multicast_ttl {
            v.push(format!(
                "the output interfaces' multicast TTL: {t:?}, set on their carriers' sockets \
                 (the datagrams sent from now on; no carrier stops)"
            ));
        }
        if let Some(c) = self.spare_cores {
            v.push(format!(
                "decoders: {c} cores kept idle from now (an input moves to software only while \
                 more are idle; none is moved by this)"
            ));
        }
        if let Some(ms) = self.output {
            v.push(format!(
                "the muxes' settings (no carrier runs): a PCR interval of {ms} ms and the \
                 null floor, for the carriers added"
            ));
        }
        for c in &self.carriers_removed {
            v.push(format!(
                "carrier {}: taken off: its programs end, then its last tables, then its \
                 stream stops (its socket closed)",
                c.id
            ));
        }
        for c in &self.carriers_added {
            v.push(format!(
                "carrier {} (tsid {}): added: its mux, its output and its tables start; its \
                 programs join it",
                c.id,
                c.lineup.tsid()
            ));
        }
        for m in &self.removed {
            v.push(format!(
                "{}: taken off carrier {} (program {}): its streams end, then its tables go",
                m.plan.service,
                m.carrier,
                m.plan.psip.number.get()
            ));
        }
        for m in &self.added {
            v.push(format!(
                "{}: added to carrier {} (program {}, channel {}): its tables go with its \
                 first picture",
                m.plan.service,
                m.carrier,
                m.plan.psip.number.get(),
                m.plan.psip.channel.number
            ));
        }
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
            if p.identity {
                what.push(
                    "its channel number, source_id or service type (in the tables; its \
                     streams are not touched)",
                );
            }
            if p.captions {
                what.push("captions");
            }
            if p.pmt_video {
                what.push("the PMT's video entry at the new stream's first access unit");
            }
            if p.audio.is_some() {
                what.push("audio tracks (one at a time, each at its frame)");
            }
            if p.inputs {
                what.push("its inputs (down the fallback chain, back up on the new input)");
            }
            if p.gates {
                what.push(
                    "its passthrough made anew: what it opts in, its gates (a passing stream \
                     leaves through its switch, then down the chain and back up)",
                );
            }
            if p.follows {
                what.push(if p.plan.audio_follows {
                    "its audio tracks follow its input's audio streams from now"
                } else {
                    "its audio tracks no longer follow its input"
                });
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
        if self.viewing.is_some() {
            v.push(
                "viewing settings (the next request takes them; streams that run keep their \
                 rings)"
                    .into(),
            );
        }
        if let Some(l) = &self.lineup {
            let paths = |v: &[std::path::PathBuf]| {
                if v.is_empty() {
                    "none".to_owned()
                } else {
                    v.iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            };
            let ports = |v: &Option<Vec<u16>>| match v {
                None => "any".to_owned(),
                Some(v) if v.is_empty() => "none".to_owned(),
                Some(v) => v.iter().map(u16::to_string).collect::<Vec<_>>().join(", "),
            };
            v.push(format!(
                "where the lineup is kept and what the host allows it: the lineup file {}, the \
                 seed {}; paths in {}; RTMP on {}, SRT on {}, UDP inputs on {} (this reload's lineup was \
                 read and checked so; the API's writes from now on)",
                l.file
                    .as_ref()
                    .map_or("none (the single-file mode)".to_owned(), |p| p
                        .display()
                        .to_string()),
                l.seed
                    .as_ref()
                    .map_or("none".to_owned(), |p| p.display().to_string()),
                paths(&l.file_dirs),
                l.rtmp,
                l.srt,
                ports(&l.udp_ports)
            ));
        }
        if self.tables.is_some() {
            v.push("tables (names, guide, ratings)".into());
        }
        if self.inputs {
            v.push("inputs (made, ended, attached to and detached from programs)".into());
        }
        if self.gates {
            v.push("passthrough's gate settings (every passing program's gates made anew)".into());
        }
        if self.clock {
            v.push(
                "[input] clock: every input started again (each program with an input down its \
                 fallback chain and back up)"
                    .into(),
            );
        }
        if self.modulator.is_some() {
            v.push("the modulator supervisor's desired state (the writes it implies below)".into());
        }
        if let Some(t) = &self.program_table {
            v.push(format!(
                "the modulator's program-table patch: {}, checked every {} min; the table's \
                 alarm {}",
                if t.patch.enabled { "on" } else { "off" },
                t.patch.check_interval.as_secs() / 60,
                match t.uncleared_limit {
                    Some(d) => format!("after {} h", d.as_secs() / 3600),
                    None => "off".into(),
                }
            ));
        }
        v.extend(self.beside.describe());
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

/// Whether `new`'s video is another stream than `old`'s (an encoder switch): its format,
/// ceiling, buffer, film mode, ladder, raster, aspect, codec, or its PMT entry (but for the
/// STD_descriptor that follows passthrough, and the caption services, which the program
/// announces as it sends them in its running stream: `crate::captions`).
pub(crate) fn video_differs(old: &ProgramPlan, new: &ProgramPlan) -> bool {
    let mut entry = old.psip.video.clone();
    entry.leak_valid = new.psip.video.leak_valid;
    entry.captions.clone_from(&new.psip.video.captions);
    old.format != new.format
        || old.max_bps != new.max_bps
        || old.vbv_bits != new.vbv_bits
        || old.film != new.film
        || old.ladder != new.ladder
        || old.raster_source != new.raster_source
        || old.aspect != new.aspect
        || old.codec != new.codec
        || entry != new.psip.video
}

/// `old`'s tracks with the passthrough settings and the channel's service type of `new`'s,
/// where that is all a track differs in: a change of the gates or of the tables, not of
/// the track (the service type decides what a passed access unit may be, `pass`, and
/// nothing of what the track's encoder makes).
fn tracks_passing_as(old: &ProgramPlan, new: &ProgramPlan) -> Vec<AudioPlan> {
    let mut v = old.audio.clone();
    for (a, b) in v.iter_mut().zip(&new.audio) {
        let same_else = AudioPlan {
            passthrough: b.passthrough,
            service: b.service,
            ..a.clone()
        } == *b;
        if same_else {
            a.passthrough = b.passthrough;
            a.service = b.service;
        }
    }
    v
}

/// Whether `new`'s audio tracks differ from `old`'s in more than their labels and their
/// passthrough settings (a change of tracks, each at its frame).
pub(crate) fn tracks_differ(old: &ProgramPlan, new: &ProgramPlan) -> bool {
    let named = |p: &ProgramPlan| {
        let mut a = p.psip.audio.clone();
        for x in a.iter_mut() {
            x.component_name = None;
        }
        a
    };
    tracks_passing_as(old, new) != new.audio || named(old) != named(new)
}

/// Whether the change from `old` to `new` is one a program that passes its input cannot
/// make as it is (SPEC §13.4): its video's stream while its video passes before or after
/// (its gates are made for its format), or its tracks while anything of it passes (its
/// gates and queues are made with its tracks). A reload makes such a change in steps
/// (`reload::stage`): passthrough off, the change, passthrough on.
pub(crate) fn passing_change(old: &ProgramPlan, new: &ProgramPlan) -> bool {
    ((old.passthrough.is_some() || new.passthrough.is_some()) && video_differs(old, new))
        || ((old.opted_in() || new.opted_in()) && tracks_differ(old, new))
}

/// The program's part: its change and its plan as the change leaves it (the running plan with
/// what the change applies), or why its video cannot change live.
fn program(
    old: &ProgramPlan,
    new: &ProgramPlan,
    tsid_lineup: &tb_psip::lineup::Carrier,
) -> Result<(Option<ProgramChange>, ProgramPlan), Refusal> {
    let mut m = old.clone();
    let mut c = ProgramChange {
        service: old.service.clone(),
        plan: new.clone(),
        video: false,
        limits: false,
        priority: false,
        identity: false,
        captions: false,
        pmt_video: false,
        audio: None,
        inputs: false,
        gates: false,
        follows: false,
    };
    // names, and the identity on air (the channel number, the source_id, the service
    // type): only in the tables (the CVCT, the EIT and ETT, a PMT's component names). A/65
    // §6.3.2 lets a virtual channel's entry change with a new version of the table; no
    // stream of the program carries any of it
    c.identity = (
        old.psip.channel.number,
        old.psip.channel.source_id,
        old.psip.channel.service_type,
    ) != (
        new.psip.channel.number,
        new.psip.channel.source_id,
        new.psip.channel.service_type,
    );
    m.psip.channel = new.psip.channel.clone();
    if m.psip.audio.len() == new.psip.audio.len() {
        for (a, b) in m.psip.audio.iter_mut().zip(&new.psip.audio) {
            a.component_name = b.component_name.clone();
        }
    }
    let names = m.psip != old.psip;
    // passthrough (SPEC §9.4): what the program opts in (its video, each track) and its
    // gates' settings. Its passthrough is made anew at a safe point, on new queues
    // (`crate::reload`, `crate::inputs`): a passing stream first leaves through its normal
    // switch, and the program goes down its fallback chain and back up
    if old.passthrough != new.passthrough {
        m.passthrough = new.passthrough;
        c.gates = true;
    }
    // (a passing track's gate checks its access units against the channel's service type:
    // made anew when that changes)
    for (a, b) in m.audio.iter_mut().zip(&new.audio) {
        let same_else = AudioPlan {
            passthrough: b.passthrough,
            service: b.service,
            ..a.clone()
        } == *b;
        if !same_else {
            continue;
        }
        if a.passthrough != b.passthrough || (a.service != b.service && b.passthrough.is_some()) {
            c.gates = true;
        }
        a.passthrough = b.passthrough;
        a.service = b.service;
    }
    // (an MPEG-2 encoder keeps the dry margin free while its video may pass,
    // `video::session_config`; the PMT's STD_descriptor says a passed coded vbv_delay may
    // come, `config`: both a switch of the encoder, the PMT's entry at its first access unit)
    let pass_stream = old.codec == CodecPlan::Mpeg2
        && new.codec == CodecPlan::Mpeg2
        && old.passthrough.is_some() != new.passthrough.is_some();
    let pass_pmt = m.psip.video.leak_valid != new.psip.video.leak_valid;
    m.psip.video.leak_valid = new.psip.video.leak_valid;
    // the video
    if video_differs(old, new) {
        let what = format!("service {:?}: video", old.service);
        if old.passthrough.is_some() || new.passthrough.is_some() {
            return Err(refuse(
                what,
                "the program passes its input through: its gates were made for its format at \
                 start",
            ));
        }
        m.format = new.format;
        m.max_bps = new.max_bps;
        m.vbv_bits = new.vbv_bits;
        m.film = new.film;
        m.ladder = new.ladder.clone();
        m.raster_source = new.raster_source;
        m.aspect = new.aspect;
        m.codec = new.codec;
        let mut entry = old.psip.video.clone();
        entry.captions.clone_from(&new.psip.video.captions);
        c.pmt_video = entry != new.psip.video;
        m.psip.video.codec = new.psip.video.codec;
        m.psip.video.leak_valid = new.psip.video.leak_valid;
        c.video = true;
    } else if pass_stream || pass_pmt {
        c.pmt_video = pass_pmt;
        c.video = true;
    }
    // the audio tracks (their labels are the tables' above)
    if tracks_differ(old, new) {
        let what = format!("service {:?}: audio tracks", old.service);
        let passes = |p: &ProgramPlan| {
            p.passthrough.is_some() || p.audio.iter().any(|a| a.passthrough.is_some())
        };
        if passes(old) || passes(new) {
            return Err(refuse(
                what,
                "the program passes its input through: its gates and queues were made with \
                 its input at start",
            ));
        }
        // (its video may change in the same reload: each step holds its carrier's table
        // slot, so the video's switch and the tracks' steps go one after the other,
        // `on_air`)
        c.audio = Some(audio_steps(old, new, tsid_lineup).map_err(|why| refuse(what, why))?);
        m.audio = new.audio.clone();
        m.psip.audio = new.psip.audio.clone();
    }
    // (whether its tracks follow its input: in place, the follower reads it from the plan
    // that runs, SPEC §8.3)
    c.follows = old.audio_follows != new.audio_follows;
    m.audio_follows = new.audio_follows;
    if old.min_bps != new.min_bps || old.weight != new.weight {
        m.min_bps = new.min_bps;
        m.weight = new.weight;
        c.limits = !c.video;
    }
    if old.priority != new.priority {
        m.priority = new.priority;
        c.priority = true;
    }
    // its inputs: the input set attaches and detaches it (`crate::inputs`)
    if old.live != new.live || old.standby != new.standby {
        m.live = new.live.clone();
        m.standby = new.standby.clone();
        c.inputs = true;
    }
    // captions: in the running stream, whatever changes (`crate::captions`); the lineup's
    // entry is the most the program may announce
    let captions = |p: &ProgramPlan| {
        (
            p.captions_from,
            p.subtitles.clone(),
            p.input_subtitles,
            p.psip.video.captions.clone(),
        )
    };
    if captions(old) != captions(new) {
        m.captions_from = new.captions_from;
        m.subtitles = new.subtitles.clone();
        m.input_subtitles = new.input_subtitles;
        m.psip.video.captions = new.psip.video.captions.clone();
        c.captions = true;
    }
    let any = names
        || c.video
        || c.limits
        || c.priority
        || c.captions
        || c.audio.is_some()
        || c.inputs
        || c.gates
        || c.follows;
    Ok((any.then_some(c), m))
}

/// A change of program `old`'s audio tracks alone to `new`'s, on its carrier's lineup with
/// the new tracks (`lineup`): what a program whose audio follows its live input makes when
/// the input's streams change (SPEC §8.3, `crate::reload::Reloader::follow_audio`), with the
/// steps a reload's change of tracks has. `Err`: the change cannot be made on air.
pub fn audio_only(
    old: &ProgramPlan,
    new: &ProgramPlan,
    lineup: &tb_psip::lineup::Carrier,
) -> Result<ProgramChange, String> {
    if old.passthrough.is_some() || old.audio.iter().any(|a| a.passthrough.is_some()) {
        return Err("the program passes its input through".into());
    }
    Ok(ProgramChange {
        service: old.service.clone(),
        plan: new.clone(),
        video: false,
        limits: false,
        priority: false,
        identity: false,
        captions: false,
        pmt_video: false,
        audio: Some(audio_steps(old, new, lineup)?),
        inputs: false,
        gates: false,
        follows: false,
    })
}

/// The steps of a change of `old`'s audio tracks to `new`'s, in an order whose every state
/// keeps the lineup's rules (checked on `lineup`, the new carrier's, with the program's
/// tracks as they would be) and needs no more audio rate than the old or the new tracks; the
/// steps that lower the rate (a track taken off, a lower rate) are tried first.
fn audio_steps(
    old: &ProgramPlan,
    new: &ProgramPlan,
    lineup: &tb_psip::lineup::Carrier,
) -> Result<AudioPlanChange, String> {
    use tb_psip::lineup::Audio;
    let pid = |a: &Audio| a.pid.pid().get();
    let rate = |p: &ProgramPlan, k: usize| p.audio.get(k).map_or(0, |a| a.kbps);
    let mut pids: Vec<u16> = old
        .psip
        .audio
        .iter()
        .chain(&new.psip.audio)
        .map(pid)
        .collect();
    pids.sort_unstable();
    pids.dedup();
    // (a track whose plan and entry are the same but for its label: no step)
    let unnamed = |a: &Audio| Audio {
        component_name: None,
        ..a.clone()
    };
    let mut steps: Vec<(u16, Option<usize>, Option<usize>, i64)> = Vec::new();
    for &x in &pids {
        let o = old.psip.audio.iter().position(|a| pid(a) == x);
        let n = new.psip.audio.iter().position(|a| pid(a) == x);
        let same = match (o, n) {
            (Some(o), Some(n)) => {
                old.audio.get(o) == new.audio.get(n)
                    && unnamed(&old.psip.audio[o]) == unnamed(&new.psip.audio[n])
            }
            _ => false,
        };
        if !same {
            let d =
                i64::from(n.map_or(0, |n| rate(new, n))) - i64::from(o.map_or(0, |o| rate(old, o)));
            steps.push((x, o, n, d));
        }
    }
    // the tracks after the steps in `done` (by PID; labels as the new file has them)
    let state = |done: &[u16]| -> Vec<Audio> {
        pids.iter()
            .filter_map(|&x| {
                let o = old.psip.audio.iter().find(|a| pid(a) == x);
                let n = new.psip.audio.iter().find(|a| pid(a) == x);
                let stepped = done.contains(&x) || !steps.iter().any(|s| s.0 == x);
                if stepped {
                    n.cloned()
                } else {
                    o.map(|a| Audio {
                        component_name: n
                            .map_or(a.component_name.clone(), |n| n.component_name.clone()),
                        ..a.clone()
                    })
                }
            })
            .collect()
    };
    let kbps = |done: &[u16]| -> u64 {
        pids.iter()
            .map(|&x| {
                let o = old.psip.audio.iter().position(|a| pid(a) == x);
                let n = new.psip.audio.iter().position(|a| pid(a) == x);
                let stepped = done.contains(&x) || !steps.iter().any(|s| s.0 == x);
                u64::from(if stepped {
                    n.map_or(0, |n| rate(new, n))
                } else {
                    o.map_or(0, |o| rate(old, o))
                })
            })
            .sum()
    };
    let most = kbps(&[]).max(kbps(&pids));
    let ok = |a: Vec<Audio>| {
        let programs: Vec<_> = lineup
            .programs()
            .iter()
            .map(|p| {
                let mut p = p.clone();
                if p.number == new.psip.number {
                    p.audio = a.clone();
                }
                p
            })
            .collect();
        tb_psip::lineup::Carrier::new(lineup.tsid(), programs).is_ok()
    };
    // the orders to try: rate lowered first, then each other order (at most 3! of them)
    let mut first = steps.clone();
    first.sort_by_key(|s| s.3);
    let mut orders = vec![first];
    let n = steps.len();
    let mut idx: Vec<usize> = (0..n).collect();
    let mut perms = Vec::new();
    permute(&mut idx, 0, &mut perms);
    for p in perms {
        orders.push(p.iter().map(|&i| steps[i]).collect());
    }
    for order in orders {
        let mut done: Vec<u16> = Vec::new();
        let mut planned = Vec::new();
        let mut good = true;
        for (k, st) in order.iter().enumerate() {
            done.push(st.0);
            let after = state(&done);
            // (the last state is the new file's, which the load checked)
            if (k + 1 < order.len() && !ok(after.clone())) || kbps(&done) > most {
                good = false;
                break;
            }
            planned.push(TrackStepPlan {
                pid: st.0,
                old: st.1,
                new: st.2,
                after,
            });
        }
        if good {
            return Ok(AudioPlanChange {
                steps: planned,
                before: old.psip.audio.clone(),
            });
        }
    }
    Err(
        "no order of the tracks' changes keeps every state on the way legal (one primary \
         track, a complete main track, AC-3 on an ordinary service) within the audio rate \
         of the old or the new tracks: make the change in two reloads"
            .into(),
    )
}

/// Every order of `v[k..]`, into `out`.
fn permute(v: &mut Vec<usize>, k: usize, out: &mut Vec<Vec<usize>>) {
    if k >= v.len() {
        out.push(v.clone());
        return;
    }
    for i in k..v.len() {
        v.swap(k, i);
        permute(v, k + 1, out);
        v.swap(k, i);
    }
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
    // the muxes' own settings: every carrier's mux is made with them, so they change only
    // while no carrier runs
    if old.carriers.is_empty()
        && (old.output.pcr_interval_ms != new.output.pcr_interval_ms
            || old.output.null_floor.to_bits() != new.output.null_floor.to_bits())
    {
        m.output.pcr_interval_ms = new.output.pcr_interval_ms;
        m.output.null_floor = new.output.null_floor;
        out.output = Some(new.output.pcr_interval_ms);
    }
    // the interfaces' multicast TTL: set on the running carriers' sockets, in place (the
    // addresses the same; anything else of an interface still needs a restart)
    if old.output.interfaces.len() == new.output.interfaces.len()
        && old
            .output
            .interfaces
            .iter()
            .zip(&new.output.interfaces)
            .all(|(a, b)| a.address == b.address)
        && old
            .output
            .interfaces
            .iter()
            .zip(&new.output.interfaces)
            .any(|(a, b)| a.ttl != b.ttl)
    {
        m.output.interfaces.clone_from(&new.output.interfaces);
        out.multicast_ttl = Some(new.output.interfaces.iter().map(|i| i.ttl).collect());
    }
    // carriers taken off and added (matched by id): every program of one taken off is taken
    // off, every program of one added is added; the carrier itself is made or ended around
    // them (`crate::reload`)
    let gone: Vec<CarrierPlan> = m
        .carriers
        .iter()
        .filter(|c| new.carriers.iter().all(|n| n.id != c.id))
        .cloned()
        .collect();
    for c in &gone {
        for p in &c.programs {
            out.removed.push(Member {
                carrier: c.id,
                plan: p.clone(),
            });
        }
    }
    m.carriers
        .retain(|c| new.carriers.iter().any(|n| n.id == c.id));
    out.carriers_removed = gone;
    for nc in new
        .carriers
        .iter()
        .filter(|n| old.carriers.iter().all(|c| c.id != n.id))
    {
        for p in &nc.programs {
            out.added.push(Member {
                carrier: nc.id,
                plan: p.clone(),
            });
        }
        out.carriers_added.push(nc.clone());
    }
    // (in the new plan's order, the added ones taken as they are)
    let mut ordered = Vec::new();
    for nc in &new.carriers {
        match m.carriers.iter().position(|c| c.id == nc.id) {
            Some(i) => ordered.push(m.carriers.remove(i)),
            None => ordered.push(nc.clone()),
        }
    }
    m.carriers = ordered;
    // the programs, carrier by carrier, matched by carrier id and program id (a program keeps
    // its id while it stays on its carrier at its number, `ids::carry`): the others are
    // taken off or added
    for mc in m
        .carriers
        .iter_mut()
        .filter(|c| old.carriers.iter().any(|o| o.id == c.id))
    {
        let Some(nc) = new.carriers.iter().find(|c| c.id == mc.id) else {
            continue;
        };
        let mut audio_changed = false;
        let mut members = false;
        let before = std::mem::take(&mut mc.programs);
        for mp in &before {
            if !nc.programs.iter().any(|np| np.id == mp.id) {
                out.removed.push(Member {
                    carrier: mc.id,
                    plan: mp.clone(),
                });
                members = true;
            }
        }
        for np in &nc.programs {
            match before.iter().find(|mp| mp.id == np.id) {
                Some(mp) => mc.programs.push(mp.clone()),
                None => {
                    out.added.push(Member {
                        carrier: mc.id,
                        plan: np.clone(),
                    });
                    mc.programs.push(np.clone());
                    members = true;
                }
            }
        }
        for mp in mc.programs.iter_mut() {
            let Some(np) = nc.programs.iter().find(|np| np.id == mp.id) else {
                continue;
            };
            if out.added.iter().any(|a| a.plan.id == mp.id) {
                continue;
            }
            match program(mp, np, &nc.lineup) {
                Ok((c, p)) => {
                    // (the video pool at start stays the hub's: a track's change moves the
                    // statmux's pool through the flexible audio budget, `audio::CarrierFlex`)
                    if c.as_ref().is_some_and(|c| c.audio.is_some()) {
                        audio_changed = true;
                    }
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
        // (the pool follows the programs' audio and overhead: the flexible audio budget and
        // the hub's statmux move it, `audio::CarrierFlex`)
        if audio_changed || members {
            mc.video_pool_ts = nc.video_pool_ts;
        }
        // the lineup is the programs' PSIP; the budget lines are an explanation
        let psip: Vec<_> = mc.programs.iter().map(|p| p.psip.clone()).collect();
        if let Ok(l) = tb_psip::lineup::Carrier::new(mc.lineup.tsid(), psip) {
            mc.lineup = l;
        }
        mc.budget = nc.budget.clone();
    }
    // the inputs: the input set makes and ends them (`crate::inputs`)
    if old.inputs != new.inputs {
        m.inputs = new.inputs.clone();
        out.inputs = true;
    }
    if out.programs.iter().any(|c| c.inputs) {
        out.inputs = true;
    }
    // `[input] clock`: every runner started again with mapper sessions of the new kind
    // (`crate::inputs`), every program with an input down its chain and back up
    if old.input_clock_locked != new.input_clock_locked {
        m.input_clock_locked = new.input_clock_locked;
        out.inputs = true;
        out.clock = true;
    }
    if old.spare_cpu_cores != new.spare_cpu_cores {
        m.spare_cpu_cores = new.spare_cpu_cores;
        out.spare_cores = Some(new.spare_cpu_cores);
    }
    if old.ready_workers != new.ready_workers {
        m.ready_workers = new.ready_workers;
        out.ready_workers = Some(new.ready_workers);
    }
    if old.passthrough != new.passthrough {
        m.passthrough = new.passthrough.clone();
        out.gates = true;
    }
    let hls = |p: &Plant| {
        p.inputs
            .iter()
            .any(|i| matches!(i, crate::config::InputPlan::Hls { .. }))
    };
    // (the guide's reader of HLS inputs' events: the table thread makes it again when the
    // first HLS input comes or the last goes; until 2026-12-08 the first was refused live)
    // the tables: what they are built from
    let lineups_changed = m.carriers.len() != old.carriers.len()
        || m.carriers
            .iter()
            .zip(&old.carriers)
            .any(|(a, b)| a.id != b.id || a.lineup != b.lineup);
    if lineups_changed
        || old.guide != new.guide
        || old.ratings != new.ratings
        || old.schedule != new.schedule
        || old.dst != new.dst
        || hls(old) != hls(new)
    {
        m.guide = new.guide;
        // (the STT's daylight-saving rule goes to every mux with its next table set)
        m.dst = new.dst;
        m.ratings = new.ratings.clone();
        m.schedule = new.schedule.clone();
        // (a carrier taken off: no program from now on; its programs stay on air until
        // each is retired, `on_air::CarrierTables::hold_remove`)
        let emptied: Vec<(crate::ids::CarrierId, tb_psip::lineup::Carrier)> = out
            .carriers_removed
            .iter()
            .filter_map(|c| {
                tb_psip::lineup::Carrier::new(c.lineup.tsid(), Vec::new())
                    .ok()
                    .map(|l| (c.id, l))
            })
            .collect();
        out.tables = Some(TablesChange {
            lineups: m
                .carriers
                .iter()
                .map(|c| (c.id, c.lineup.clone()))
                .chain(emptied)
                .collect(),
            services: m
                .carriers
                .iter()
                .map(|c| (c.id, c.programs.iter().map(|p| p.service.clone()).collect()))
                .chain(out.carriers_removed.iter().map(|c| (c.id, Vec::new())))
                .collect(),
            guide: new.guide,
            ratings: new.ratings.clone(),
            schedule: new.schedule.clone(),
            hls: hls(new),
            dst: new.dst,
        });
    }
    // the modulator's desired state: what Stream Info should list (programs added, taken off,
    // a codec or track changed), the slots of carriers added and taken off, and the RF plan's
    // `carriers_on` that follow them; and the program-table patch's settings: taken in place
    // by the running supervisor. The RF plan otherwise and the supervisor's other settings:
    // below
    if let (Some(a), Some(b)) = (&old.device, &new.device)
        && a != b
        && let Some(x) = device_in_place(a, b)
    {
        m.device = Some(x);
        if a.desired != b.desired {
            out.modulator = Some(b.desired.clone());
        }
        let table = |d: &crate::config::DevicePlan| crate::device::TableSettings::of(d);
        if table(a) != table(b) {
            out.program_table = Some(table(b));
        }
    }
    // whatever else of the supervisor differs (how the modulator is reached or supervised:
    // its address, mode, RF plan, credentials file; turned on
    // or off): the supervisor is replaced whole, beside the signal path, and starts as at a
    // start of the server (`crate::reload::beside`, `crate::device::Supervision`)
    // (why the box is not supervised yet: said by `GET /api/config`, held by nothing)
    m.device_waiting.clone_from(&new.device_waiting);
    if m.device != new.device {
        m.device.clone_from(&new.device);
        out.beside.supervisor = Some(new.device.clone());
    }
    // beside the signal path, each part replaced whole (`crate::reload::beside`): telemetry
    if old.telemetry != new.telemetry {
        m.telemetry = new.telemetry.clone();
        out.beside.telemetry = Some(new.telemetry.clone());
    }
    if old.control != new.control {
        m.control = new.control;
        out.beside.control = Some(new.control);
    }
    if old.ui_dir != new.ui_dir {
        m.ui_dir.clone_from(&new.ui_dir);
        out.beside.ui = Some(new.ui_dir.clone());
    }
    // (a file that names no token file keeps the token that runs: there is nowhere to read
    // another from)
    if old.token_file != new.token_file
        && let Some(f) = &new.token_file
    {
        m.token_file = Some(f.clone());
        out.beside.token = Some(f.clone());
    }
    // viewing (SPEC §13.6): its settings are read by the requests from the plan that runs,
    // in place
    if old.tuner != new.tuner {
        m.tuner.clone_from(&new.tuner);
        out.viewing = Some(new.tuner.clone());
    }
    if old.state != new.state {
        m.state.clone_from(&new.state);
        out.beside.state = Some(new.state.clone());
    }
    // the experiment (its own file): the hub's settings and the muxes' guard, at once; its
    // passthrough block is in the gates, which are made with it
    if old.experiment != new.experiment {
        let block = |p: &Plant| -> Vec<(String, Option<(u64, u64)>)> {
            p.carriers
                .iter()
                .flat_map(|c| &c.programs)
                .filter(|p| p.passthrough.is_some())
                .map(|q| {
                    let b = p
                        .experiment
                        .as_ref()
                        .filter(|e| e.applies(&q.service))
                        .and_then(|e| e.pass_block);
                    (q.service.clone(), b)
                })
                .collect()
        };
        let (a, b) = (block(old), block(new));
        for (s, x) in &b {
            if a.iter().any(|(t, y)| t == s && y != x) {
                refused.push(refuse(
                    format!("experiment: pass_block_every_s, pass_block_for_s of {s}"),
                    "a passing program's gates are made with its block",
                ));
            }
        }
        m.experiment.clone_from(&new.experiment);
        out.experiment = Some(new.experiment.clone());
    }
    // the hub's arenas, sized at start, must hold the new plan's sessions and pictures
    refused.extend(limits.fit(new));
    // where the lineup is kept and what the host allows it (SPEC §13.5.1): no thread holds
    // it (this reload read the lineup from the new place and checked it against the new
    // fence), but it is a change: in the plan, so the reload is applied and puts the new
    // plan where `GET /api/config` reads it (an empty plan would be "unchanged")
    if old.lineup != new.lineup {
        m.lineup.clone_from(&new.lineup);
        out.lineup = Some(new.lineup.clone());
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

/// The supervisor of `a` with what a running supervisor takes in place from `b` (its
/// desired state as the carriers and the programs make it; the RF plan's `carriers_on`; the
/// program table's settings), if that makes it `b`'s. `None`: they differ in how the
/// modulator is reached or supervised, and the supervisor is replaced whole.
pub fn device_in_place(
    a: &crate::config::DevicePlan,
    b: &crate::config::DevicePlan,
) -> Option<crate::config::DevicePlan> {
    let mut x = a.clone();
    x.desired.programs.clone_from(&b.desired.programs);
    x.desired.streams = b.desired.streams.clone();
    if let Some(rf) = carriers_on_of(&x.desired.rf, &b.desired.rf) {
        x.desired.rf = rf;
    }
    // the program-table patch and the table's alarm: taken by the supervisor's thread
    x.table_patch = b.table_patch;
    x.supervisor.table_uncleared_limit = b.supervisor.table_uncleared_limit;
    (x == *b).then_some(x)
}

/// Whether the supervisor that was made for `runs` must be replaced whole to be `want`'s
/// (`None`: the modulator is off): turned on or off, or not [`device_in_place`].
pub fn supervisor_differs(
    runs: &Option<crate::config::DevicePlan>,
    want: &Option<crate::config::DevicePlan>,
) -> bool {
    match (runs, want) {
        (None, None) => false,
        (Some(a), Some(b)) => device_in_place(a, b).is_none(),
        _ => true,
    }
}

/// `a` with the `carriers_on` of `b`'s modules, if that is all they differ in.
fn carriers_on_of(
    a: &tb_eqam::plan::RfPlan,
    b: &tb_eqam::plan::RfPlan,
) -> Option<tb_eqam::plan::RfPlan> {
    let mut modules = *a.modules();
    for (m, n) in modules.iter_mut().zip(b.modules()) {
        m.carriers_on = n.carriers_on;
    }
    let x = tb_eqam::plan::RfPlan::new(a.level(), modules).ok()?;
    (x == *b).then_some(x)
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
    field!(guide, "[guide]", "the guide's settings");
    field!(video, "the video device", "the GPU is set up at start");
    field!(
        transform_blocks,
        "transform blocks",
        "the GPU is set up at start"
    );
    field!(motion_sums, "motion sums", "the GPU is set up at start");
    field!(
        time_kernels_at_start,
        "kernel timing at start",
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
        passthrough,
        "[passthrough]",
        "passthrough's gates are made at start"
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
        field!(
            motion_neighbors,
            "motion neighbors",
            "the encoder's batches are laid out with it at start"
        );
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
        // the STT's daylight-saving rule: with the tables, to every mux (restart-only until
        // 2026-12-08)
        let p = run(
            &a,
            &a.replace("[statmux]", "[guide]\ndaylight_saving = \"off\"\n[statmux]"),
        )
        .unwrap();
        let t = p.tables.expect("the rule goes with the tables");
        assert_eq!(t.dst, tb_psip::gps::DstRule::None);
        assert!(p.programs.is_empty());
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

    /// With a modulator configured, the programs its Stream Info should list follow a reload
    /// (a program added, a codec changed): nothing is written to it. With another change
    /// of `[modulator]` (the level) the supervisor is replaced whole, the program with it
    /// (refused until 2026-12-03).
    #[test]
    fn the_modulator_follows_the_programs() {
        let m = "[modulator]\nenabled = true\nurl = \"http://10.0.0.1\"\n\
                 credentials_file = \"/x\"\n[modulator_plan]\nlevel_dbmv = 40\n\
                 [[modulator_plan.rf_module]]\nfirst_rf_channel = 2\n\
                 [[modulator_plan.rf_module]]\nfirst_rf_channel = 10\n\
                 [[modulator_plan.rf_module]]\nfirst_rf_channel = 6\n\
                 [[modulator_plan.rf_module]]\nfirst_rf_channel = 140\n";
        let a = format!("{m}{}", base("", ""));
        let more = a.replace(
            "[[input.udp]]\nid = \"in\"",
            "[[carrier.program]]\nnumber = 3\nid = \"u\"\nshort_name = \"P3\"\n\
             virtual_channel = \"20.3\"\nsource_id = 3\n\
             video = { format = \"480i\", max_kbps = 2000 }\n[[input.udp]]\nid = \"in\"",
        );
        let p = run(&a, &more).unwrap();
        assert_eq!(p.added.len(), 1, "{p:?}");
        assert!(p.modulator.is_some(), "{p:?}");
        let level = more.replace("level_dbmv = 40", "level_dbmv = 39");
        let p = run(&a, &level).unwrap();
        assert_eq!(p.added.len(), 1, "{p:?}");
        assert!(p.modulator.is_none(), "{p:?}");
        let d = p.beside.supervisor.unwrap().unwrap();
        assert_eq!(
            d.desired
                .programs
                .values()
                .map(Vec::len)
                .collect::<Vec<_>>(),
            [3],
            "the new supervisor's Stream Info has the added program"
        );
    }

    /// `[modulator.program_table]` is taken in place: the patch turned off or on, its
    /// interval, the alarm's limit. Nothing else of the plan moves, and the supervisor's
    /// desired state is not given again.
    #[test]
    fn the_program_tables_settings_are_taken_in_place() {
        use std::time::Duration;
        let m = |table: &str| {
            format!(
                "[modulator]\nenabled = true\nurl = \"http://10.0.0.1\"\n\
                 credentials_file = \"/x\"\n[modulator_plan]\nlevel_dbmv = 40\n{table}\
                 [[modulator_plan.rf_module]]\nfirst_rf_channel = 2\n\
                 [[modulator_plan.rf_module]]\nfirst_rf_channel = 10\n\
                 [[modulator_plan.rf_module]]\nfirst_rf_channel = 6\n\
                 [[modulator_plan.rf_module]]\nfirst_rf_channel = 140\n{}",
                base("", "")
            )
        };
        let a = m("");
        assert!(
            run(&a, &m("[modulator.program_table]\npatch = true\n"))
                .unwrap()
                .is_empty()
        );
        let p = run(&a, &m("[modulator.program_table]\npatch = false\n")).unwrap();
        let t = p.program_table.unwrap();
        assert!(!t.patch.enabled && p.modulator.is_none(), "{p:?}");
        assert_eq!(t.uncleared_limit, Some(Duration::from_secs(24 * 3600)));
        assert!(p.describe().join("\n").contains("program-table patch: off"));
        let p = run(
            &a,
            &m("[modulator.program_table]\ncheck_interval_min = 30\nalarm_after_h = 0\n"),
        )
        .unwrap();
        let t = p.program_table.unwrap();
        assert!(t.patch.enabled);
        assert_eq!(t.patch.check_interval, Duration::from_secs(1800));
        assert_eq!(t.uncleared_limit, None);
        // with another key of [modulator] (refused until 2026-12-03), the supervisor is
        // replaced whole and starts with the new settings of the program table
        let both = m("[modulator.program_table]\npatch = false\n")
            .replace("level_dbmv = 40", "level_dbmv = 39");
        let p = run(&a, &both).unwrap();
        assert!(p.program_table.is_none() && p.modulator.is_none(), "{p:?}");
        assert!(!p.beside.supervisor.unwrap().unwrap().table_patch.enabled);
    }

    /// Carriers added and taken off (SPEC §13.4): a carrier added brings its programs as
    /// programs added, one taken off takes its programs off, and the tables give it an empty
    /// lineup; with a modulator, its slot and the RF plan's `carriers_on` follow, and the
    /// report lists the writes (none in report mode; in apply mode the slot and the RF plan).
    /// A running carrier's socket or tsid, or a carrier added with a
    /// program that passes its input, stays refused.
    #[test]
    fn carriers_join_and_leave() {
        let m = |extra: &str| {
            format!(
                "[modulator]\nenabled = true\nurl = \"http://10.0.0.1\"\n\
                 credentials_file = \"/x\"\n[modulator_plan]\nlevel_dbmv = 40\n{extra}\n\
                 [[modulator_plan.rf_module]]\nfirst_rf_channel = 2\n\
                 [[modulator_plan.rf_module]]\nfirst_rf_channel = 10\n\
                 [[modulator_plan.rf_module]]\nfirst_rf_channel = 6\n\
                 [[modulator_plan.rf_module]]\nfirst_rf_channel = 140\n"
            )
        };
        let c2 = "[[carrier]]\nid = 2\ndestination = \"udp://239.1.1.2:5000\"\n\
                  [[carrier.program]]\nnumber = 1\nid = \"y\"\nshort_name = \"Y\"\n\
                  virtual_channel = \"20.9\"\nsource_id = 9\n\
                  video = { format = \"480i\", max_kbps = 2000 }\n";
        let one = |head: &str| format!("{head}{}", base("", ""));
        let two = |head: &str| format!("{}{c2}", one(head));
        // added: the carrier, its program, its lineup
        let p = run(&one(""), &two("")).unwrap();
        assert_eq!(
            p.carriers_added
                .iter()
                .map(|c| c.id.get())
                .collect::<Vec<_>>(),
            [2]
        );
        assert_eq!(p.added.len(), 1);
        assert_eq!(p.added[0].carrier.get(), 2);
        assert!(p.carriers_removed.is_empty() && p.removed.is_empty());
        let t = p.tables.as_ref().unwrap();
        assert!(
            t.lineups
                .iter()
                .any(|(id, l)| id.get() == 2 && l.programs().len() == 1)
        );
        assert!(
            p.describe().iter().any(|l| l.contains("carrier 2 (tsid")),
            "{p:?}"
        );
        // taken off: its programs, an empty lineup for it
        let p = run(&two(""), &one("")).unwrap();
        assert_eq!(
            p.carriers_removed
                .iter()
                .map(|c| c.id.get())
                .collect::<Vec<_>>(),
            [2]
        );
        assert_eq!(p.removed.len(), 1);
        let t = p.tables.as_ref().unwrap();
        assert!(
            t.lineups
                .iter()
                .any(|(id, l)| id.get() == 2 && l.programs().is_empty())
        );
        // with a modulator (report mode): the slot and carriers_on follow, nothing written
        let report = m("mode = \"report\"");
        let p = run(&one(&report), &two(&report)).unwrap();
        let d = p.modulator.as_ref().unwrap();
        assert!(matches!(
            d.streams.get(tb_eqam::types::Slot::new(2).unwrap()),
            tb_eqam::plan::SlotConfig::Assigned { .. }
        ));
        assert_eq!(d.rf.modules()[0].carriers_on, [true, true, false, false]);
        let old = crate::config::load(&one(&report)).unwrap();
        let lines = crate::reload::modulator_lines(old.device.as_ref(), Some(d));
        assert!(
            lines
                .iter()
                .all(|l| l.contains("no write") || l.contains("never written")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("slot 2: stream UDP://239.1.1.2:5000, name TB2")),
            "{lines:?}"
        );
        // apply mode (the default): the slot written, and the RF plan's carriers_on with it
        let apply = m("");
        let old = crate::config::load(&one(&apply)).unwrap();
        let p = run(&one(&apply), &two(&apply)).unwrap();
        let lines = crate::reload::modulator_lines(old.device.as_ref(), p.modulator.as_ref());
        assert!(
            lines
                .iter()
                .any(|l| l.contains("stream table write: slot 2")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("RF plan write: carriers_on")),
            "{lines:?}"
        );
        // taken off in apply mode: the slot cleared
        let old = crate::config::load(&two(&apply)).unwrap();
        let p = run(&two(&apply), &one(&apply)).unwrap();
        let lines = crate::reload::modulator_lines(old.device.as_ref(), p.modulator.as_ref());
        assert!(
            lines.iter().any(|l| l.contains("slot 2: cleared")),
            "{lines:?}"
        );
        // not in one step: a running carrier's socket, its tsid (a reload makes the carrier
        // anew in two, `reload::stage`); the muxes' settings while a carrier runs
        let moved = two("").replace("239.1.1.2:5000", "239.1.1.9:5000");
        assert!(refused(&two(""), &moved).contains("carrier 2: destination"));
        let tsid = two("").replace("id = 2\ndestination", "id = 2\ntsid = 0x0999\ndestination");
        assert!(refused(&two(""), &tsid).contains("carrier 2: tsid"));
        let pcr = format!("[tuning.output]\npcr_interval_ms = 25\n{}", two(""));
        assert!(refused(&two(""), &pcr).contains("[output]"));
        // (with no carrier running they are taken, for the carriers added)
        let none = "[statmux]\nenabled = true\n";
        let load = |t: &str| crate::config::load(t).unwrap();
        let p = plan(&load(none), &load(&pcr), &Limits::of(&load(&two("")))).unwrap();
        assert_eq!(p.output, Some(25), "{p:?}");
        assert_eq!(p.carriers_added.len(), 2, "{p:?}");
        // a carrier added with a program that passes its input: live, and taken off again
        let pass = two("").replace(
            "video = { format = \"480i\", max_kbps = 2000 }\n",
            "live_input = \"in2\"\nvideo = { format = \"480i\", max_kbps = 2000, \
             passthrough = true }\n",
        );
        let p = run(&one(""), &pass).unwrap();
        assert!(p.added.iter().any(|m| m.plan.opted_in()), "{p:?}");
        let p = run(&pass, &one("")).unwrap();
        assert!(p.removed.iter().any(|m| m.plan.opted_in()), "{p:?}");
    }

    /// SPEC §13.4, class *beside*: telemetry changes by one action that replaces it whole,
    /// on, off and in its tuning; nothing else of the plan moves with it.
    #[test]
    fn what_is_beside_the_signal_path() {
        let a = base("", "");
        let on = a.replace(
            "[statmux]",
            "[telemetry]\nenabled = true\nlogs_url = \"http://127.0.0.1:1/v1/logs\"\n[statmux]",
        );
        let p = run(&a, &on).unwrap();
        assert!(p.beside.telemetry.is_some(), "{p:?}");
        let rest = Plan {
            beside: Default::default(),
            ..p.clone()
        };
        assert!(rest.is_empty() && !p.is_empty(), "{p:?}");
        assert!(
            p.describe()
                .iter()
                .any(|l| l.starts_with("telemetry: new exporters (logs: http://127.0.0.1:1/")),
            "{:?}",
            p.describe()
        );
        let p = run(&on, &a).unwrap();
        assert!(p.beside.telemetry.is_some(), "{p:?}");
        let tuned = on.replace(
            "[statmux]",
            "[tuning.telemetry]\nsummary_interval_s = 3\n[statmux]",
        );
        let p = run(&on, &tuned).unwrap();
        assert_eq!(
            p.beside.telemetry.unwrap().summaries,
            Some(std::time::Duration::from_secs(3))
        );
        // the control API: moved, turned off, turned on
        let moved = a.replace(
            "[statmux]",
            "[control]\nbind = \"127.0.0.1:9000\"\n[statmux]",
        );
        let off = a.replace("[statmux]", "[control]\nenabled = false\n[statmux]");
        let p = run(&a, &moved).unwrap();
        assert_eq!(p.beside.control, Some("127.0.0.1:9000".parse().ok()));
        assert!(p.describe().iter().any(|l| l.contains("127.0.0.1:9000")));
        assert_eq!(run(&moved, &off).unwrap().beside.control, Some(None));
        assert_eq!(
            run(&off, &a).unwrap().beside.control,
            Some("0.0.0.0:8090".parse().ok())
        );
        // the UI's directory and the token file: in place, the listener untouched
        let doors = a.replace(
            "[statmux]",
            "[control]\nui_dir = \"/x/ui\"\ntoken_file = \"/x/api-token\"\n[statmux]",
        );
        let p = run(&a, &doors).unwrap();
        assert_eq!(p.beside.ui, Some(Some("/x/ui".into())));
        assert_eq!(p.beside.token, Some("/x/api-token".into()));
        assert_eq!(p.beside.control, None);
        assert!(p.describe().iter().any(|l| l.contains("/x/api-token")));
        // viewing's settings: in place, no listener touched
        let v_more = a.replace("[statmux]", "[tuner]\nmax_viewers = 3\n[statmux]");
        let v_ring = a.replace("[statmux]", "[tuner]\nring_packets = 1024\n[statmux]");
        for (x, y) in [(&a, &v_more), (&v_more, &v_ring), (&v_ring, &a)] {
            let p = run(x, y).unwrap();
            assert!(p.beside.is_empty());
            // (taken in place: the plan is not empty, so the reload puts the new plan where
            // viewing's requests read it; an empty plan would be "unchanged")
            assert!(!p.is_empty());
            assert_eq!(p.viewing, Some(crate::config::load(y).unwrap().tuner));
        }
        // the state file: named, moved, no longer named
        let s1 = a.replace("[statmux]", "[state]\nfile = \"/s/1.json\"\n[statmux]");
        let s2 = a.replace("[statmux]", "[state]\nfile = \"/s/2.json\"\n[statmux]");
        assert_eq!(
            run(&a, &s1).unwrap().beside.state,
            Some(Some("/s/1.json".into()))
        );
        assert_eq!(
            run(&s1, &s2).unwrap().beside.state,
            Some(Some("/s/2.json".into()))
        );
        assert_eq!(run(&s2, &a).unwrap().beside.state, Some(None));
    }

    /// SPEC §13.4, §10.2: how the modulator is reached or supervised changes by a reload
    /// that replaces the supervisor whole, and the report's lines name every write the new
    /// supervisor may make, as a start with the file would: none in report mode; in apply
    /// mode the whole box (each slot of a carrier, every other slot cleared, the RF plan).
    /// What the running supervisor takes in place (the slots as the carriers make them, the
    /// program table's settings) does not replace it.
    #[test]
    fn the_supervisor_is_replaced_whole() {
        let m = |extra: &str| {
            format!(
                "[modulator]\nenabled = true\nurl = \"http://10.0.0.1\"\n\
                 credentials_file = \"/x\"\n[modulator_plan]\nlevel_dbmv = 40\n{extra}\n\
                 [[modulator_plan.rf_module]]\nfirst_rf_channel = 2\n\
                 [[modulator_plan.rf_module]]\nfirst_rf_channel = 10\n\
                 [[modulator_plan.rf_module]]\nfirst_rf_channel = 6\n\
                 [[modulator_plan.rf_module]]\nfirst_rf_channel = 140\n{}",
                base("", "")
            )
        };
        let report = m("mode = \"report\"");
        let lines = |old: &str, new: &str| -> Vec<String> {
            let p = run(old, new).unwrap();
            let d = p
                .beside
                .supervisor
                .clone()
                .expect("the supervisor is replaced");
            assert!(p.modulator.is_none() && p.program_table.is_none(), "{p:?}");
            let rest = Plan {
                beside: Default::default(),
                ..p.clone()
            };
            assert!(rest.is_empty(), "nothing but the supervisor: {p:?}");
            crate::reload::beside::supervisor_lines(d.as_ref())
        };
        // the address, in report mode: no write
        let l = lines(&report, &report.replace("10.0.0.1", "10.0.0.2"));
        assert!(l[0].contains("http://10.0.0.2 in report mode"), "{l:?}");
        assert!(l.iter().all(|x| !x.contains("write,")), "{l:?}");
        assert!(
            l.iter().any(|x| x.contains("(report mode): no write")),
            "{l:?}"
        );
        // report to apply: the slot of the carrier sent to the network, by name; every other
        // slot cleared; the RF plan
        let l = lines(&report, &m(""));
        assert!(
            l.iter().any(|x| x.contains(
                "stream table write, where the box differs: slot 1: stream \
                 UDP://239.1.1.1:5000, name TB1 (after 2 polls"
            )),
            "{l:?}"
        );
        assert!(
            l.iter().any(|x| x.contains(
                "slots 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16: cleared, whatever \
                 they hold"
            )),
            "{l:?}"
        );
        assert!(
            l.iter().any(|x| x.contains(
                "RF plan write, where the box differs: level 40 dBmV, carriers_on \
                 [[true, false, false, false]"
            )),
            "{l:?}"
        );
        // back to report: no write
        let l = lines(&m(""), &report);
        assert!(l.iter().all(|x| !x.contains("write,")), "{l:?}");
        // the level, the poll interval, the credentials file: replaced too
        for new in [
            m("").replace("level_dbmv = 40", "level_dbmv = 38"),
            format!("[tuning.modulator]\nstatus_interval_s = 60\n{}", m("")),
            m("").replace("\"/x\"", "\"/y\""),
        ] {
            let p = run(&m(""), &new).unwrap();
            assert!(p.beside.supervisor.is_some(), "{p:?}");
        }
        // off and on
        let p = run(&m(""), &base("", "")).unwrap();
        assert_eq!(p.beside.supervisor, Some(None));
        let l = crate::reload::beside::supervisor_lines(None);
        assert!(l[0].contains("the supervisor stops; no write"), "{l:?}");
        let p = run(&base("", ""), &m("")).unwrap();
        assert!(matches!(p.beside.supervisor, Some(Some(_))), "{p:?}");
        // in place, not replaced: the program table's settings
        let p = run(
            &m(""),
            &m("").replace("[[modulator_plan.rf_module]]\nfirst_rf_channel = 2", "[modulator.program_table]\npatch = false\n[[modulator_plan.rf_module]]\nfirst_rf_channel = 2"),
        )
        .unwrap();
        assert!(
            p.program_table.is_some() && p.beside.supervisor.is_none(),
            "{p:?}"
        );
    }

    /// What needs a restart is refused whole, each part with its reason.
    #[test]
    fn what_needs_a_restart() {
        let a = base("", "");
        // (an audio layout and the video's ceiling of one program in one reload: both, each
        // step holding the carrier's table slot in turn, `on_air`)
        let both = base("", "").replace(
            "label = \"Main\" ",
            "label = \"Main\", layout = \"5.1\", rate_kbps = 384 ",
        );
        let both = both.replacen("max_kbps = 4000", "max_kbps = 3000", 1);
        let p = run(&a, &both).unwrap();
        assert!(
            p.programs[0].video && p.programs[0].audio.is_some(),
            "{p:?}"
        );
        // (a format of a shorter frame period than any at start is a switch too: the hub's
        // tick is the same for every line-up, `video::HUB_TICK`. Until 2026-12-03 this was
        // refused: "the video hub's tick was set at start")
        let p = run(
            &a,
            &base("", ", format = \"720p\", max_kbps = 8000, ladder = []"),
        )
        .unwrap();
        assert!(p.programs[0].video, "{p:?}");
        // (a format no program had at start is a switch like any other: its sessions take
        // an extent of their own, SPEC §13.4)
        let p = run(
            &a,
            &base("", ", format = \"1080i\", max_kbps = 8000, ladder = []"),
        )
        .unwrap();
        assert!(p.programs[0].video, "{p:?}");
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
        // (a channel number, a source_id and a service type are the tables' alone, SPEC
        // §13.4: no stream of the program is touched; refused until 2026-12-03)
        let renumbered = a
            .replace("virtual_channel = \"20.2\"", "virtual_channel = \"20.9\"")
            .replace(
                "source_id = 2\n",
                "source_id = 9\nservice_type = \"parameterized\"\n",
            );
        assert_ne!(renumbered, a);
        let p = run(&a, &renumbered).unwrap();
        assert_eq!(p.programs.len(), 1, "{p:?}");
        let c = &p.programs[0];
        assert!(
            c.identity && !c.video && c.audio.is_none() && !c.gates && !c.inputs,
            "{c:?}"
        );
        assert!(
            p.tables.is_some() && p.added.is_empty() && p.removed.is_empty(),
            "{p:?}"
        );
        assert!(
            p.describe().iter().any(|l| l.contains("channel number")),
            "{p:?}"
        );
        let more = a.replace(
            "[[input.udp]]\nid = \"in\"",
            "[[carrier.program]]\nnumber = 3\nid = \"u\"\nshort_name = \"P3\"\n\
             virtual_channel = \"20.3\"\nsource_id = 3\nvideo = { format = \"480i\", max_kbps = 2000 }\n\
             [[input.udp]]\nid = \"in\"",
        );
        // (a program added is live, SPEC §13.4, also one that passes its input)
        let p = run(&a, &more).unwrap();
        assert_eq!(p.added.len(), 1, "{p:?}");
        assert!(p.removed.is_empty() && p.tables.is_some(), "{p:?}");
        let passing = more.replace(
            "max_kbps = 2000 }",
            "max_kbps = 2000, passthrough = true }\nlive_input = \"in2\"",
        );
        let p = run(&a, &passing).unwrap();
        assert!(p.added.len() == 1 && p.added[0].plan.opted_in(), "{p:?}");
        // taken off, and back
        let p = run(&more, &a).unwrap();
        assert_eq!((p.added.len(), p.removed.len()), (0, 1), "{p:?}");
        let p = run(&passing, &a).unwrap();
        assert_eq!((p.added.len(), p.removed.len()), (0, 1), "{p:?}");
    }

    /// A program's inputs, and the inputs, are live (`crate::inputs`): a live input
    /// reassigned, a standby added, an input re-addressed, added and removed; the first HLS
    /// input added and the last removed, the tables' guide reader made again.
    #[test]
    fn inputs_are_live() {
        let a = base("", "");
        let p = run(
            &a,
            &a.replace("live_input = \"in\"", "live_input = \"in2\""),
        )
        .unwrap();
        assert!(p.inputs && p.programs[0].inputs, "{p:?}");
        assert!(!p.programs[0].video && p.tables.is_none(), "{p:?}");
        let p = run(
            &a,
            &a.replace("bind = \"127.0.0.1:5000\"", "bind = \"127.0.0.1:5004\""),
        )
        .unwrap();
        assert!(p.inputs && p.programs.is_empty(), "{p:?}");
        let p = run(
            &a,
            &a.replace(
                "live_input = \"in\"",
                "live_input = \"in\"\nstandby_input = \"in2\"",
            ),
        )
        .unwrap();
        assert!(p.programs[0].inputs, "{p:?}");
        let more = format!("{a}\n[[input.udp]]\nid = \"in3\"\nbind = \"127.0.0.1:5006\"\n");
        assert!(run(&a, &more).unwrap().inputs);
        // the first HLS input: live, the table thread told to read its events (and the last
        // one's going), its guide's reader made again (refused until 2026-12-08)
        let hls = format!("{a}\n[[input.hls]]\nid = \"h\"\nurl = \"http://127.0.0.1:1/x.m3u8\"\n");
        for (x, y, has) in [(&a, &hls, true), (&hls, &a, false)] {
            let p = run(x, y).unwrap();
            assert!(p.inputs, "{p:?}");
            assert_eq!(p.tables.as_ref().map(|t| t.hls), Some(has), "{p:?}");
        }
        // `[input] clock`: every input started again
        let locked = format!("{a}\n[input]\nclock = \"lock\"\n");
        for (x, y) in [(&a, &locked), (&locked, &a)] {
            let p = run(x, y).unwrap();
            assert!(p.inputs && p.clock && p.programs.is_empty(), "{p:?}");
        }
    }

    /// Removing the `audio` that made a program's one track, when the track the program then
    /// has (its input's main audio, `layout = "auto"`) is the same, is still a change: the
    /// program's tracks follow its input from then (`ProgramChange::follows`), and back.
    #[test]
    fn audio_follows_changes_in_place() {
        let set = base("", "").replace(
            "audio = [ { language = \"eng\", label = \"Main\" } ]",
            "audio = [ { layout = \"auto\" } ]",
        );
        let none = set.replace("audio = [ { layout = \"auto\" } ]", "");
        for (a, b, follows) in [(&set, &none, true), (&none, &set, false)] {
            let p = run(a, b).unwrap();
            let c = &p.programs[0];
            assert!(c.follows && c.audio.is_none() && !p.is_empty(), "{p:?}");
            assert_eq!(c.plan.audio_follows, follows);
        }
    }

    /// `[tuning.decode] ready_workers` changes in place: the plan carries the new number and
    /// touches nothing else; the default is 4, and the other keys of the table still need a
    /// restart.
    #[test]
    fn the_ready_workers_change_in_place() {
        let a = crate::config::load(&base("", "")).unwrap();
        assert_eq!(a.ready_workers, 4);
        let with = |t: &str| format!("{}[tuning.decode]\n{t}\n", base("", ""));
        let p = run(&base("", ""), &with("ready_workers = 9")).unwrap();
        assert_eq!(p.ready_workers, Some(9));
        assert!(!p.is_empty() && !p.inputs && p.programs.is_empty());
        assert!(
            p.describe()
                .iter()
                .any(|l| l.contains("decoder workers kept ready ahead: 9")),
            "{:?}",
            p.describe()
        );
        assert_eq!(
            run(&with("ready_workers = 9"), &with("ready_workers = 0"))
                .unwrap()
                .ready_workers,
            Some(0)
        );
        assert!(
            run(&with("ready_workers = 9"), &with("ready_workers = 9"))
                .unwrap()
                .is_empty()
        );
        assert!(crate::config::load(&with("ready_workers = 65")).is_err());
        // the cores the decoders' placement keeps idle: in place too (refused until
        // 2026-12-08)
        let p = run(&base("", ""), &with("spare_cpu_cores = 3")).unwrap();
        assert_eq!(p.spare_cores, Some(3.0));
        assert!(!p.inputs && p.programs.is_empty() && p.ready_workers.is_none());
        assert!(p.describe().iter().any(|l| l.contains("3 cores kept idle")));
        // an interface's multicast TTL: set on the sockets in place (refused until
        // 2026-12-08); its address still needs a restart
        let iface = |a: &str, ttl: u32| {
            format!(
                "[[output.interface]]\naddress = \"{a}\"\nmulticast_ttl = {ttl}\n{}",
                base("", "")
            )
        };
        let p = run(&iface("127.0.0.1", 1), &iface("127.0.0.1", 16)).unwrap();
        assert_eq!(p.multicast_ttl, Some(vec![16]));
        assert!(p.programs.is_empty() && p.carriers_added.is_empty());
        assert!(refused(&iface("127.0.0.1", 1), &iface("127.0.0.2", 1)).contains("[output]"));
        assert!(
            refused(&base("", ""), &with("inputs_per_worker = 2")).contains("inputs per worker")
        );
        assert_eq!(
            crate::reload::keys::effect_of("tuning.decode.ready_workers"),
            crate::reload::keys::Effect::InPlace
        );
    }

    /// An experiment (its own file, GUIDE §13) starts, changes and ends with a reload; the
    /// block of a passing program's passthrough is refused (its gates are made with it); a
    /// schedule of switches that needs more sessions than the arenas hold is refused.
    #[test]
    fn an_experiment_changes_live() {
        let a = crate::config::load(&base("", "")).unwrap();
        let with = |t: &str| {
            let mut b = a.clone();
            b.experiment = crate::config::load_experiment(t, &a).unwrap();
            b
        };
        let b = with("services = [\"s\"]\nswitch_fill = \"none\"\n");
        let p = plan(&a, &b, &Limits::of(&a)).unwrap();
        assert!(p.experiment.as_ref().is_some_and(Option::is_some) && !p.is_empty());
        assert!(
            p.describe()
                .iter()
                .any(|l| l.contains("experiment: now for s"))
        );
        let c = with("services = [\"s\", \"t\"]\nvideo_pause_every_s = 10\nvideo_pause_ms = 100\n");
        assert!(plan(&b, &c, &Limits::of(&a)).unwrap().experiment.is_some());
        let p = plan(&b, &a, &Limits::of(&a)).unwrap();
        assert_eq!(p.experiment, Some(None));
        assert!(plan(&b, &b, &Limits::of(&a)).unwrap().is_empty());
        // a passing program's block
        let pa = crate::config::load(&base(", passthrough = true", "")).unwrap();
        assert!(pa.carriers[0].programs[0].passthrough.is_some());
        let mut pb = pa.clone();
        pb.experiment = crate::config::load_experiment(
            "services = [\"s\"]\npass_block_every_s = 30\npass_block_for_s = 10\n",
            &pa,
        )
        .unwrap();
        let r: Vec<String> = plan(&pa, &pb, &Limits::of(&pa))
            .unwrap_err()
            .iter()
            .map(ToString::to_string)
            .collect();
        assert!(r.iter().any(|r| r.contains("pass_block")), "{r:?}");
        // with extents one session of a format does not fit
        let l = Limits {
            extent_bytes: 1 << 20,
        };
        let s = with("services = [\"s\", \"t\"]\nswitch_every_s = 5\n");
        let r: Vec<String> = plan(&a, &s, &l)
            .unwrap_err()
            .iter()
            .map(ToString::to_string)
            .collect();
        assert!(!r.is_empty(), "{r:?}");
    }

    /// Passthrough's settings are live (its passthrough made anew): a track's
    /// `trusted_dialnorm`, `[tuning.passthrough]`, a track opting in and out. A passing
    /// program's other changes stay refused.
    #[test]
    fn gate_settings_are_live() {
        let a = base("", "").replace(
            "label = \"Main\" ",
            "label = \"Main\", passthrough = true, trusted_dialnorm = [24, 24] ",
        );
        let p = run(&a, &a.replace("[24, 24]", "[20, 31]")).unwrap();
        assert!(p.programs[0].gates && !p.inputs, "{p:?}");
        let p = run(
            &a,
            &format!("{a}\n[tuning.passthrough]\nsettle_ms = 5000\n"),
        )
        .unwrap();
        assert!(p.gates && p.programs.is_empty(), "{p:?}");
        // the track opts out, and in again: its passthrough made anew, the video untouched
        let out = a.replace(", passthrough = true, trusted_dialnorm = [24, 24]", "");
        for (x, y) in [(&a, &out), (&out, &a)] {
            let p = run(x, y).unwrap();
            assert!(p.programs[0].gates && !p.programs[0].video, "{p:?}");
            assert!(p.programs[0].audio.is_none(), "{p:?}");
        }
        // a passing program's other changes stay refused
        let r = refused(&a, &a.replace("language = \"eng\"", "language = \"fra\""));
        assert!(r.contains("passes its input"), "{r}");
    }

    /// Opting a program's video into passthrough or out of it is live (SPEC §13.4): its
    /// passthrough made anew; an MPEG-2 program's encoder switched (it keeps the dry margin
    /// free while it may pass) with the PMT's STD_descriptor (a passed coded vbv_delay) at the
    /// new stream's first access unit; an H.264 program's encoder untouched. `vbv_delay` moves
    /// the descriptor too. A passing program's format stays refused.
    #[test]
    fn video_opts_in_and_out_live() {
        let a = base("", "");
        let on = base(", passthrough = true", "");
        for (x, y) in [(&a, &on), (&on, &a)] {
            let p = run(x, y).unwrap();
            let c = &p.programs[0];
            assert!(c.gates && c.video && c.pmt_video, "{p:?}");
            assert!(c.audio.is_none() && !c.inputs, "{p:?}");
        }
        let strict = base(", passthrough = true, vbv_delay = \"strict\"", "");
        let p = run(&on, &strict).unwrap();
        assert!(p.programs[0].gates && p.programs[0].pmt_video, "{p:?}");
        let p = run(&a, &strict).unwrap();
        let c = &p.programs[0];
        assert!(c.gates && c.video && !c.pmt_video, "{p:?}");
        let h = base(", codec = \"h264\"", "");
        let h_on = base(", codec = \"h264\", passthrough = true", "");
        let p = run(&h, &h_on).unwrap();
        let c = &p.programs[0];
        assert!(c.gates && !c.video && !c.pmt_video, "{p:?}");
        let r = refused(
            &on,
            &base("format = \"480i\", max_kbps = 3000, passthrough = true", ""),
        );
        assert!(r.contains("passes its input"), "{r}");
    }

    /// A change of the PMT's video entry is a switch whose PMT changes at the new stream's
    /// first access unit: the codec (the program takes a picture slot). Captions turned off
    /// are not: they change in the running stream, the PMT with what is sent
    /// (`crate::captions`).
    #[test]
    fn the_video_entry_switches() {
        let a = base("", "");
        let p = run(&a, &base("", ", codec = \"h264\"")).unwrap();
        let c = &p.programs[0];
        assert_eq!(c.service, "t");
        assert!(c.video && c.pmt_video, "{p:?}");
        let off = a.replace("captions = { from = \"file\", file = \"/x.srt\" }\n", "");
        let p = run(&a, &off).unwrap();
        let c = &p.programs[0];
        assert!(!c.video && c.captions && !c.pmt_video, "{p:?}");
        // H.264 programs are not counted against picture memory of the start (until
        // 2026-12-03: `[tuning.gpu] spare_sessions` more than the H.264 programs then, and
        // a reload past it was refused, "H.264 picture memory"): both programs made H.264,
        // one of them 1080i, is a plan
        let p = run(
            &a,
            &base(
                ", codec = \"h264\"",
                ", codec = \"h264\", format = \"1080i\", max_kbps = 8000, ladder = []",
            ),
        )
        .unwrap();
        assert!(p.programs.iter().all(|c| c.video && c.pmt_video), "{p:?}");
        assert_eq!(p.programs.len(), 2, "{p:?}");
    }

    /// A program may go to a format of the ladder it was built with (the arenas have room for
    /// it), and to one more session of a format the plant's MPEG-2 programs use in the spare.
    #[test]
    fn the_hub_s_limits() {
        let a = base(", format = \"1080i\", max_kbps = 15000", "");
        let p = run(
            &a,
            &base(", format = \"480i\", max_kbps = 4000, ladder = []", ""),
        )
        .unwrap();
        assert!(p.programs[0].video, "{p:?}");
        // one more 1080i session: its kind's extent has a slot for it
        let up = base(
            ", format = \"1080i\", max_kbps = 15000",
            ", format = \"1080i\", max_kbps = 15000, ladder = []",
        );
        assert!(run(&a, &up).is_ok());
        // the extents are not counted (until 2026-12-03: against `max_extents`, refused
        // past it): a plan fits whatever number its programs need, and only a format one
        // session of which fits no extent is refused
        let plant = crate::config::load(&up).unwrap();
        let l = Limits::of(&plant);
        assert!(l.fit(&plant).is_empty());
        let small = Limits {
            extent_bytes: 32 << 20,
        };
        let r: Vec<String> = small.fit(&plant).iter().map(ToString::to_string).collect();
        assert!(
            r.len() == 1 && r[0].contains("does not fit an extent"),
            "{r:?}"
        );
    }

    /// A program's tracks change one at a time in an order whose every state keeps the
    /// lineup's rules: a track recoded from AC-3 to E-AC-3 while an AC-3 track is added goes
    /// after the addition (an ordinary service keeps an AC-3 complete main track at every
    /// instant); the rate-lowering order is tried first.
    #[test]
    fn audio_steps_keep_every_state_legal() {
        let a = base("", "");
        let new = a.replace(
            "audio = [ { language = \"eng\", label = \"Main\" } ]",
            "audio = [ { language = \"eng\", label = \"Main\", codec = \"eac3\" }, \
             { language = \"spa\" } ]",
        );
        let p = run(&a, &new).unwrap();
        let ch = p.programs[0].audio.as_ref().unwrap();
        let order: Vec<(u16, bool)> = ch.steps.iter().map(|s| (s.pid, s.old.is_some())).collect();
        assert_eq!(order, vec![(0x35, false), (0x34, true)], "{ch:?}");
        // a removal first: it lowers the rate
        let back = run(&new, &a).unwrap();
        let ch = back.programs[0].audio.as_ref().unwrap();
        assert_eq!(ch.steps.len(), 2);
        // a label alone is no step: the tables'
        let label = run(&a, &a.replace("label = \"Main\"", "label = \"Other\"")).unwrap();
        assert!(label.programs[0].audio.is_none(), "{label:?}");
        // a program that passes its input through: refused
        let pass = a.replace("label = \"Main\" ", "label = \"Main\", passthrough = true ");
        let r = refused(
            &pass,
            &pass.replace("language = \"eng\"", "language = \"fra\""),
        );
        assert!(r.contains("passes its input"), "{r}");
    }
}
