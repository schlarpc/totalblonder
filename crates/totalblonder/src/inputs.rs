//! The live inputs while the server runs (SPEC §9, §13.4): which inputs run, which programs
//! each feeds, and how a reload changes both.
//!
//! An input runs as a **runner**: a socket thread (`ingest`, `hls_input`) and a decoder thread
//! (`live::run_decoder`), with their own stop flag. A network input runs once, whatever the
//! number of programs it feeds (one socket, one decode, SPEC §9.6); a file input runs once per
//! program and role (each reads the file on its own). The decoder feeds **taps**
//! (`live::TapTarget`): one per program and role, each with the program's own mapper session
//! and audio routes.
//!
//! Every program has its ends from the start ([`ProgramEnds`]: its video queue and audio
//! routes per role, its source state), whether it has an input or not, so a reload can give
//! any program an input, take it away or change it. A reload ([`InputSet::apply`]):
//!
//! 1. starts the runners the new plan has and the running plan has not (an input added, a
//!    program given an input, an input whose settings changed). Their threads wait until the
//!    runners this reload stops have ended, so a listener moved to another address, or a port
//!    passed from one input to another, never meets its own old socket;
//! 2. stops the runners the new plan has not (and those whose settings changed). A runner
//!    whose program passes its input through ends its passthrough first, through the gates'
//!    normal end (`live::run_decoder`);
//! 3. attaches programs to running inputs and detaches them, without stopping the input
//!    (`live::Taps`): the other programs it feeds are untouched;
//! 4. marks every program role whose input changed (`SourceStats::rewired`): the fallback chain
//!    leaves it as from a failed input (standby or the slate at the next GOP after `hold`),
//!    and comes back up on the new input once it has delivered for `promote_after`.
//!
//! What a runner holds is released when it ends: its threads end and are joined, its decoder
//! worker is shut down (its shared memory with it), its place in the decoder placement is
//! given back (`decode::Place`), its metric series are retired, and its exported region on the
//! card is given to a later runner only once its last picture is gone
//! (`surface::RegionLease`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::config::{InputPlan, Plant, ProgramPlan};
use crate::control::{Series, SeriesGroup, Value};
use crate::crew::Crew;
use crate::ids::{InputId, InputIds, ProgramId};
use crate::live::{AudioWiring, LiveStats, LiveTarget, TapTarget, Taps};
use crate::source::{LiveEvent, SourceStats};
use crate::surface::{RegionLease, Regions};
use crate::time::RealClock;

/// The longest a new runner waits for the runners its reload stopped to end (a thread
/// blocked in a system call); it starts after that regardless, and a port still held is
/// tried again by its socket thread.
const WAIT_FOR_STOPPED: Duration = Duration::from_secs(20);

/// The period a locked input's mapper sessions lock to (`[input] clock = "lock"`): 59.94 Hz, a
/// field of an interlaced program, a frame of a 720p one.
pub const LOCK_PERIOD: u64 = 450_450;

/// Threads a new runner waits for: those of the runners its reload stopped.
type Barrier = Arc<Mutex<Stopped>>;

/// The threads of the runners one reload stopped ([`Barrier`]).
#[derive(Default)]
struct Stopped {
    /// Every runner the reload stops is in: a new runner may go once these have ended.
    /// (Before it is set, the list may still grow: a runner started first must not take
    /// an empty list for ended threads.)
    sealed: bool,
    threads: Vec<JoinHandle<()>>,
}

impl Stopped {
    fn of(threads: Vec<JoinHandle<()>>) -> Barrier {
        Arc::new(Mutex::new(Stopped {
            sealed: true,
            threads,
        }))
    }
}

/// What a running input is keyed by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RunnerKey {
    /// A network input: one socket and one decode for every program it feeds.
    Shared(InputId),
    /// A file input, for one program in one role: each reads the file on its own.
    Reader(InputId, ProgramId, usize),
}

/// A program's ends of its inputs, made at start for every program: per role its video queue
/// and its tracks' routes, which a runner feeds while the program uses it in that role.
#[derive(Clone)]
pub struct ProgramEnds {
    /// The program.
    pub program: ProgramId,
    /// Its service.
    pub service: String,
    /// Per role (0 live, 1 standby): the program's video queue.
    pub video: [SyncSender<LiveEvent>; 2],
    /// Per role: the input's routes to the program's tracks.
    pub wiring: [AudioWiring; 2],
    /// The program's source state (the fallback chain's, `source::LiveProvider`).
    pub stats: SourceStats,
    /// The program's importance, as the decoder placement reads it.
    pub priority: crate::decode::Priority,
    /// The program's passthrough gates' setup, if it opted in (its live input only): made at
    /// start, and anew by a reload that changes what it opts in or its gates' settings
    /// ([`InputSet::set_pass`]).
    pub pass: Option<crate::pass::PassSetup>,
    /// How many times `pass` was made anew: a runner whose program's gates are made anew is
    /// started again with them ([`PassKey`]).
    pub pass_gen: u64,
}

/// How runners are run.
pub enum Backend {
    /// On the wall clock: real sockets, the sandboxed decoder.
    Real(Box<RealBackend>),
    /// Offline (tests): every input is a synthetic source on the virtual clock
    /// (`live::run_synthetic`): no socket and no decoder, the program side as in a real run.
    Synthetic(Arc<crate::time::VirtualClock>),
}

/// The decoder workers a plant keeps ready: `[tuning.decode] ready_workers`, and none where
/// inputs share workers (a decoder joins a worker that runs: nothing is opened for it).
pub fn ready_workers(plant: &Plant) -> usize {
    if plant.inputs_per_worker > 1 {
        0
    } else {
        usize::from(plant.ready_workers)
    }
}

/// What real runners share.
pub struct RealBackend {
    /// The decoder pool (made with the first runner).
    pub pool: Option<Arc<tb_decoder_client::DecoderPool>>,
    /// Its configuration.
    pub pool_config: tb_decoder_client::PoolConfig,
    /// The workers the pool keeps ready ahead of the inputs (`crate::ready`).
    pub ready: Arc<crate::ready::ReadyWorkers>,
    /// The decoder placement.
    pub admission: Arc<crate::decode::Admission>,
    /// The threads' crew.
    pub crew: Crew,
    /// The process clock's epoch.
    pub epoch: Instant,
    /// The guide events of HLS inputs.
    pub feeds: crate::schedule::Feeds,
    /// Pictures on the card: the hub's answer, and the exported regions (by index, each with
    /// its lease) the hub made at start.
    pub card: Option<(Arc<Regions>, Vec<RegionLease>)>,
}

/// One running input.
struct Runner {
    input: InputPlan,
    /// The input's configured id.
    name: String,
    taps: Taps,
    /// The program fed with passthrough and its gates' settings, if any (it is then the
    /// only one).
    pass: Option<PassKey>,
    own: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    region: Option<usize>,
    guide: Option<Arc<Mutex<Vec<String>>>>,
    /// Its priority (its programs' highest).
    priority: crate::decode::Priority,
    /// Its metric series' labels.
    labels: Vec<(&'static str, String)>,
    /// Its metric series, until they are published.
    series: Vec<Series>,
}

/// One runner as a plan wants it.
struct Want {
    key: RunnerKey,
    input: InputPlan,
    taps: Vec<TapTarget>,
    pass: Option<PassKey>,
    /// The gates' setup for `pass`.
    pass_setup: Option<crate::pass::PassSetup>,
}

/// A program fed with passthrough, the setup of its gates ([`ProgramEnds::pass_gen`]) and
/// their settings: its video's and each track's (`None`: not opted in), and
/// `[tuning.passthrough]`. A runner whose key changes is made anew (its gates with it).
type PassKey = (
    ProgramId,
    u64,
    Option<crate::config::VideoPassPlan>,
    Vec<Option<crate::config::AudioPassPlan>>,
    crate::config::PassPlan,
);

/// The live inputs while the server runs (module documentation).
pub struct InputSet {
    backend: Backend,
    stop: Arc<AtomicBool>,
    delay: u64,
    p0: u64,
    lock: Option<u64>,
    pass_plan: crate::config::PassPlan,
    /// The plan's GPS − UTC (for HLS inputs' guide events), once applied.
    leap: Option<tb_psip::gps::LeapSeconds>,
    ids: InputIds,
    programs: HashMap<ProgramId, ProgramEnds>,
    runners: HashMap<RunnerKey, Runner>,
    /// Each program's inputs as last applied, per role: the input's id and its plan.
    uses: HashMap<ProgramId, [Option<(String, InputPlan)>; 2]>,
    /// Threads of stopped runners not yet joined, with the region each held.
    retiring: Vec<(Barrier, Option<usize>)>,
    /// Regions free for a new runner.
    free_regions: Vec<usize>,
    /// The runners' metric series.
    series: SeriesGroup,
    /// Each input's audio streams as announced (`live::AudioSeen`).
    audio_seen: crate::live::AudioSeen,
}

impl InputSet {
    /// An input set with no runner: `programs` are every program's ends; `stop` the server's
    /// flag.
    #[allow(clippy::too_many_arguments, reason = "the whole context of the inputs")]
    pub fn new(
        backend: Backend,
        stop: Arc<AtomicBool>,
        (delay, p0, lock): (u64, u64, Option<u64>),
        pass_plan: crate::config::PassPlan,
        programs: Vec<ProgramEnds>,
        series: SeriesGroup,
    ) -> Self {
        let free_regions = match &backend {
            Backend::Real(r) => r
                .card
                .as_ref()
                .map_or(Vec::new(), |(_, v)| (0..v.len()).rev().collect()),
            Backend::Synthetic(_) => Vec::new(),
        };
        InputSet {
            backend,
            stop,
            delay,
            p0,
            lock,
            pass_plan,
            leap: None,
            ids: InputIds::default(),
            programs: programs.into_iter().map(|e| (e.program, e)).collect(),
            runners: HashMap::new(),
            uses: HashMap::new(),
            retiring: Vec::new(),
            free_regions,
            series,
            audio_seen: crate::live::AudioSeen::default(),
        }
    }

    /// Each input's audio streams as announced (`live::AudioSeen`).
    pub fn audio_seen(&self) -> crate::live::AudioSeen {
        self.audio_seen.clone()
    }

    /// A program a reload adds (SPEC §13.4): its ends, which the next [`InputSet::apply`]
    /// attaches to its inputs.
    pub fn add_ends(&mut self, ends: ProgramEnds) {
        self.programs.insert(ends.program, ends);
    }

    /// A program a reload took off: its ends go (after the [`InputSet::apply`] that detached
    /// it from its inputs).
    pub fn remove_ends(&mut self, program: ProgramId) {
        self.programs.remove(&program);
        self.uses.remove(&program);
    }

    /// A reload makes program `program`'s passthrough anew (SPEC §13.4): its gates' setup
    /// from now on (`None`: nothing of it opted in), on new queues to the hub and the audio
    /// thread. The next [`InputSet::apply`] starts its live input's runner again with it (the
    /// old runner ends its passthrough first, through the gates' normal end), and the program
    /// goes down its fallback chain and back up. What it had is returned, for
    /// [`InputSet::restore_pass`] if the reload is not applied; `None` for a program it does
    /// not know.
    #[allow(
        clippy::type_complexity,
        reason = "the setup and its generation, named above"
    )]
    pub fn set_pass(
        &mut self,
        program: ProgramId,
        setup: Option<crate::pass::PassSetup>,
    ) -> Option<(Option<crate::pass::PassSetup>, u64)> {
        let e = self.programs.get_mut(&program)?;
        let old = (std::mem::replace(&mut e.pass, setup), e.pass_gen);
        e.pass_gen += 1;
        Some(old)
    }

    /// Gives program `program` back the gates' setup [`InputSet::set_pass`] returned (a
    /// reload that was not applied).
    pub fn restore_pass(
        &mut self,
        program: ProgramId,
        (setup, generation): (Option<crate::pass::PassSetup>, u64),
    ) {
        if let Some(e) = self.programs.get_mut(&program) {
            e.pass = setup;
            e.pass_gen = generation;
        }
    }

    /// Program `program`'s source state (`None`: it has no ends here).
    pub fn source_of(&self, program: ProgramId) -> Option<SourceStats> {
        self.programs.get(&program).map(|e| e.stats.clone())
    }

    /// The runners `plant` wants, by key, with the programs each feeds.
    fn wants(&self, plant: &Plant, ids: &[(String, InputId)]) -> Vec<Want> {
        let mut out: Vec<Want> = Vec::new();
        for p in plant.carriers.iter().flat_map(|c| &c.programs) {
            let Some(ends) = self.programs.get(&p.id) else {
                continue;
            };
            for (role, name) in [p.live.as_deref(), p.standby.as_deref()]
                .into_iter()
                .enumerate()
            {
                let Some(name) = name else { continue };
                let (Some(input), Some((_, iid))) = (
                    plant.inputs.iter().find(|i| i.id() == name),
                    ids.iter().find(|(s, _)| s == name),
                ) else {
                    continue;
                };
                let key = match input {
                    InputPlan::File { .. } => RunnerKey::Reader(*iid, p.id, role),
                    _ => RunnerKey::Shared(*iid),
                };
                let tap = self.tap(ends, role);
                let pass = (role == 0 && opted(p) && ends.pass.is_some()).then(|| {
                    (
                        p.id,
                        ends.pass_gen,
                        p.passthrough,
                        p.audio.iter().map(|a| a.passthrough).collect(),
                        plant.passthrough.clone(),
                    )
                });
                let setup = pass.as_ref().and_then(|_| self.pass_setup(ends, p, plant));
                match out.iter_mut().find(|w| w.key == key) {
                    Some(w) => {
                        w.taps.push(tap);
                        if w.pass.is_none() {
                            w.pass = pass;
                            w.pass_setup = setup;
                        }
                    }
                    None => out.push(Want {
                        key,
                        input: input.for_reader(),
                        taps: vec![tap],
                        pass,
                        pass_setup: setup,
                    }),
                }
            }
        }
        out
    }

    /// The gates' setup of `p` under `plant`: its queues to the hub and the audio thread
    /// (made at start, or anew by a reload: [`InputSet::set_pass`]), its targets and the gates'
    /// settings as the plan has them now.
    fn pass_setup(
        &self,
        ends: &ProgramEnds,
        p: &ProgramPlan,
        plant: &Plant,
    ) -> Option<crate::pass::PassSetup> {
        let mut s = ends.pass.clone()?;
        s.cfg = crate::pass::gate_config(&plant.passthrough, self.delay);
        s.video = s.video.and_then(|(_, tx)| {
            crate::pass::video_target(p, &plant.passthrough, self.p0, plant.output.pcr_interval_ms)
                .map(|t| (t, tx))
        });
        s.audio = s
            .audio
            .into_iter()
            .zip(&p.audio)
            .map(|(x, a)| x.and_then(|(_, tx)| Some((crate::pass::audio_target(a, self.p0)?, tx))))
            .collect();
        Some(s)
    }

    fn tap(&self, ends: &ProgramEnds, role: usize) -> TapTarget {
        TapTarget {
            program: ends.program,
            role,
            service: ends.service.clone(),
            video: ends.video[role].clone(),
            polled: ends.stats.polled.clone(),
            wiring: ends.wiring[role].clone(),
            delay: self.delay,
            // 30000/1001 Hz: the frame of every program format, two of a 720p program's
            grid: (self.p0, 900_900),
            lock: self.lock,
            cues: (role == 0).then(|| ends.stats.cues.clone()),
        }
    }

    /// Runs the inputs `plant` asks for (at start, and for each reload): what it lists the
    /// same and runs already goes on untouched. On an error nothing was changed.
    pub fn apply(&mut self, plant: &Plant) -> anyhow::Result<Vec<String>> {
        self.reap();
        if let Backend::Real(rb) = &self.backend {
            rb.ready.set_configured(ready_workers(plant));
            rb.admission.set_spare_cores(plant.spare_cpu_cores);
        }
        // (told again when this call returns: the gate's rule counts the decoders)
        let ready = self.ready().cloned();
        let told = |me: &Self| {
            if let Some(r) = &ready {
                r.gate().set_inputs(me.runners.len());
            }
        };
        let done = self.apply_inner(plant);
        told(self);
        done
    }

    fn apply_inner(&mut self, plant: &Plant) -> anyhow::Result<Vec<String>> {
        self.leap = Some(plant.leap);
        self.pass_plan = plant.passthrough.clone();
        // `[input] clock` (SPEC §13.4): every runner is made anew, its taps' mapper sessions
        // following or locking to the producer's clock as the plan says now
        let lock = plant.input_clock_locked.then_some(LOCK_PERIOD);
        let relock = lock != self.lock;
        let lock_before = self.lock;
        self.lock = lock;
        let mut ids = self.ids.clone();
        let carried = ids.carry(&plant.inputs);
        let wants = self.wants(plant, &carried);
        let mut actions = Vec::new();
        // the runners to stop: gone, or with other settings, or with another program
        // passing through
        let stopping: Vec<RunnerKey> = self
            .runners
            .iter()
            .filter(|(k, r)| {
                relock
                    || !wants
                        .iter()
                        .any(|w| w.key == **k && w.input == r.input && w.pass == r.pass)
            })
            .map(|(k, _)| *k)
            .collect();
        // what the new runners wait for: every thread of the runners stopped now
        let barrier: Barrier = Arc::default();
        // 1. start the new runners (waiting on the barrier), all or none
        let mut started: Vec<(RunnerKey, Runner)> = Vec::new();
        for w in &wants {
            if self.runners.contains_key(&w.key) && !stopping.contains(&w.key) {
                continue;
            }
            match self.start(w, &barrier) {
                Ok(r) => {
                    actions.push(format!(
                        "input {:?}: started, feeding {}",
                        r.name,
                        services(&w.taps)
                    ));
                    started.push((w.key, r));
                }
                Err(e) => {
                    for (_, r) in started {
                        self.abandon(r);
                    }
                    self.lock = lock_before;
                    return Err(e);
                }
            }
        }
        // 2. stop the old ones (a program whose gates are made anew, or that opts into
        // passthrough or out of it on the same input, goes down its chain and comes back up,
        // as for another input: its decoder's hold, and so its timeline, may change)
        for k in &stopping {
            if let Some(r) = self.runners.remove(k) {
                let again = wants
                    .iter()
                    .find(|w| w.key == *k && w.input == r.input && w.pass != r.pass);
                if let Some(w) = again {
                    let mut progs: Vec<ProgramId> =
                        r.pass.iter().chain(&w.pass).map(|x| x.0).collect();
                    progs.dedup();
                    for p in progs {
                        if let Some(e) = self.programs.get(&p) {
                            e.stats.rewired[0].store(true, Ordering::Relaxed);
                            actions.push(format!("service {:?}: passthrough made anew", e.service));
                        }
                    }
                }
                let fed = r.taps.snapshot().1;
                actions.push(if fed.is_empty() {
                    format!("input {:?}: stopped", r.name)
                } else {
                    format!("input {:?}: stopped (it fed {})", r.name, services(&fed))
                });
                r.own.store(true, Ordering::Relaxed);
                self.retire(r, &barrier);
            }
        }
        barrier.lock().unwrap_or_else(|e| e.into_inner()).sealed = true;
        // (the new runners' series once the old ones' are retired: they may have the same
        // labels)
        for (_, r) in &mut started {
            self.series.add(std::mem::take(&mut r.series));
        }
        // 3. programs attached to and detached from running inputs
        for w in &wants {
            let Some(r) = self.runners.get_mut(&w.key) else {
                continue;
            };
            let now: Vec<_> = w.taps.iter().map(TapTarget::key).collect();
            if r.taps.keys() != now {
                r.taps.set(w.taps.clone());
                if let Some(g) = &r.guide {
                    *g.lock().unwrap_or_else(|e| e.into_inner()) = tap_services(&w.taps);
                }
                actions.push(format!(
                    "input {:?}: now feeding {}",
                    r.name,
                    services(&w.taps)
                ));
            }
        }
        for (k, r) in started {
            self.runners.insert(k, r);
        }
        self.refresh_priorities();
        // 4. every program role whose input changed leaves it through its fallback chain
        let mut uses: HashMap<ProgramId, [Option<(String, InputPlan)>; 2]> = HashMap::new();
        for p in plant.carriers.iter().flat_map(|c| &c.programs) {
            let of = |n: Option<&String>| {
                let n = n?;
                Some((
                    n.clone(),
                    plant.inputs.iter().find(|i| i.id() == n)?.clone(),
                ))
            };
            uses.insert(p.id, [of(p.live.as_ref()), of(p.standby.as_ref())]);
        }
        for (id, now) in &uses {
            let before = self.uses.get(id).cloned().unwrap_or_default();
            if let Some(ends) = self.programs.get(id) {
                for role in 0..2 {
                    let changed = before[role] != now[role] || relock;
                    if before[role].is_some() && changed {
                        ends.stats.rewired[role].store(true, Ordering::Relaxed);
                    }
                }
            }
        }
        self.uses = uses;
        self.ids = ids;
        Ok(actions)
    }

    /// Whether its inputs are synthetic sources (offline tests): no socket, no decoder.
    pub fn is_synthetic(&self) -> bool {
        matches!(self.backend, Backend::Synthetic(_))
    }

    /// The workers the decoder pool keeps ready (none offline: no decoder there).
    pub fn ready(&self) -> Option<&Arc<crate::ready::ReadyWorkers>> {
        match &self.backend {
            Backend::Real(rb) => Some(&rb.ready),
            Backend::Synthetic(_) => None,
        }
    }

    /// Each runner's priority: its programs' highest importance.
    pub fn refresh_priorities(&self) {
        for r in self.runners.values() {
            let p = r
                .taps
                .keys()
                .iter()
                .filter_map(|(id, _)| self.programs.get(id))
                .map(|e| e.priority.get())
                .max();
            if let Some(p) = p
                && p != r.priority.get()
            {
                r.priority.set(p);
            }
        }
    }

    /// Starts a runner's threads; they wait for `after` to end first.
    fn start(&mut self, w: &Want, after: &Barrier) -> anyhow::Result<Runner> {
        let name = w.input.id().to_owned();
        let own = Arc::new(AtomicBool::new(false));
        let taps = Taps::new(w.taps.clone());
        let pass = w.pass_setup.clone();
        let priority = crate::decode::Priority::new(
            w.taps
                .iter()
                .filter_map(|t| self.programs.get(&t.program))
                .map(|e| e.priority.get())
                .max()
                .unwrap_or(0),
        );
        let mut labels = vec![("input", name.clone())];
        if let RunnerKey::Reader(..) = w.key
            && let Some(t) = w.taps.first()
        {
            labels.push(("service", t.service.clone()));
            if t.role == 1 {
                labels.push(("role", "standby".to_owned()));
            }
        }
        let lstats = LiveStats::default();
        let ist = crate::ingest::InputStats::default();
        let (sink, rx) = crate::live::input_queue();
        let series = runner_series(&labels, &lstats, &ist, &sink.dropped);
        let hold = if pass.is_some() {
            crate::pass::decoder_hold(&self.pass_plan, self.delay)
        } else {
            crate::live::HOLD
        };
        let guide = matches!(w.input, InputPlan::Hls { .. })
            .then(|| Arc::new(Mutex::new(tap_services(&w.taps))));
        let mut runner = Runner {
            input: w.input.clone(),
            name: name.clone(),
            taps: taps.clone(),
            pass: w.pass.clone(),
            own: own.clone(),
            threads: Vec::new(),
            region: None,
            guide: guide.clone(),
            priority: priority.clone(),
            labels: labels.clone(),
            series,
        };
        let thread_name = |what: &str| match w.key {
            RunnerKey::Shared(_) => format!("{what}-{name}"),
            RunnerKey::Reader(_, p, role) => format!("{what}-{name}-{}{role}", p.get()),
        };
        let made: anyhow::Result<()> = match &mut self.backend {
            Backend::Synthetic(vclock) => {
                let worker = vclock.register();
                let (own2, taps2, n2) = (own.clone(), taps.clone(), name.clone());
                let stats = lstats.clone();
                std::thread::Builder::new()
                    .name(thread_name("syn"))
                    .spawn(move || crate::live::run_synthetic(&n2, &taps2, &own2, &stats, &worker))
                    .map(|h| runner.threads.push(h))
                    .map_err(Into::into)
            }
            Backend::Real(rb) => (|| {
                let pool = match &rb.pool {
                    Some(p) => p.clone(),
                    None => {
                        let p = Arc::new(
                            tb_decoder_client::DecoderPool::new(rb.pool_config.clone())
                                .map_err(|e| anyhow::anyhow!("decoder pool: {e}"))?,
                        );
                        rb.ready.attach(&p);
                        rb.pool = Some(p.clone());
                        p
                    }
                };
                let card = match &mut rb.card {
                    None => None,
                    Some((regions, leases)) => {
                        // A place of a decoder that is gone, or, where regions are made on
                        // air, one more (SPEC §13.4: an input a reload adds is an input
                        // like any other; the hub lists it in the decoders' ledger).
                        let index = self.free_regions.pop().or_else(|| {
                            regions.on_air().then(|| {
                                let i = regions.join();
                                if leases.len() <= i {
                                    leases.resize_with(i + 1, RegionLease::default);
                                }
                                i
                            })
                        });
                        runner.region = index;
                        if let Some(i) = index {
                            regions.vacate(i, false);
                        }
                        // (no place: an index past them, whose pictures come through host
                        // memory)
                        let lease = index
                            .and_then(|i| leases.get(i).cloned())
                            .unwrap_or_default();
                        Some((Arc::clone(regions), index.unwrap_or(usize::MAX), lease))
                    }
                };
                let target = LiveTarget {
                    taps: taps.clone(),
                    priority: priority.clone(),
                    card,
                    hold,
                    pass,
                    server_stop: self.stop.clone(),
                    all_audio: matches!(w.key, RunnerKey::Shared(_)),
                    seen: Some((self.audio_seen.clone(), name.clone())),
                    speed: w.input.speed(),
                };
                let clock = RealClock::new(rb.epoch, self.stop.clone()).or_stop(own.clone());
                let input = w.input.clone();
                let ctx = tracing::info_span!(
                    parent: None,
                    "input",
                    input = %name,
                    "input.kind" = input.kind(),
                    services = %services(&w.taps),
                );
                let feeds = rb.feeds.clone();
                let leap = self.leap;
                let (ist2, after2, own2, stop2, ctx2) = (
                    ist.clone(),
                    after.clone(),
                    own.clone(),
                    self.stop.clone(),
                    ctx.clone(),
                );
                runner
                    .threads
                    .push(rb.crew.respawn(thread_name("in"), &own, move || {
                        let _ctx = ctx2.clone().entered();
                        if !wait_for(&after2, &own2, &stop2) {
                            return;
                        }
                        let sink = Box::new(crate::ingest::SessionReporter::new(sink.clone()));
                        let ist = ist2.clone();
                        match input.clone() {
                            InputPlan::Rtmp { bind, app, key, .. } => {
                                crate::ingest::run_rtmp(bind, app, key, sink, ist, &clock)
                            }
                            InputPlan::TsUdp { bind, source, .. } => {
                                crate::ingest::run_ts_udp(bind, source, sink, ist, &clock)
                            }
                            InputPlan::Srt {
                                id,
                                bind,
                                passphrase,
                                latency,
                            } => crate::ingest::run_srt(
                                bind, id, passphrase, latency, sink, ist, &clock,
                            ),
                            InputPlan::Hls {
                                url,
                                max_bandwidth,
                                speed,
                                ..
                            } => crate::hls_input::run_hls(
                                url,
                                max_bandwidth,
                                speed,
                                guide.clone().zip(leap).map(|(services, leap)| {
                                    crate::hls_input::GuideTarget {
                                        feeds: feeds.clone(),
                                        services,
                                        leap,
                                    }
                                }),
                                sink,
                                ist,
                                &clock,
                            ),
                            InputPlan::File { path, speed, .. } => {
                                crate::ingest::run_file(path, speed, sink, ist, &clock)
                            }
                        }
                        // (the server stops: so does this runner, not started again)
                        if stop2.load(Ordering::Relaxed) {
                            own2.store(true, Ordering::Relaxed);
                        }
                    })?);
                let clock = RealClock::new(rb.epoch, self.stop.clone()).or_stop(own.clone());
                let admission = rb.admission.clone();
                let (after2, own2, stop2, n2) =
                    (after.clone(), own.clone(), self.stop.clone(), name.clone());
                runner
                    .threads
                    .push(rb.crew.respawn(thread_name("dec"), &own, move || {
                        let _ctx = ctx.clone().entered();
                        if !wait_for(&after2, &own2, &stop2) {
                            return;
                        }
                        crate::live::run_decoder(
                            &pool,
                            &admission,
                            &n2,
                            &rx,
                            target.clone(),
                            lstats.clone(),
                            &clock,
                        );
                        if stop2.load(Ordering::Relaxed) {
                            own2.store(true, Ordering::Relaxed);
                        }
                    })?);
                Ok(())
            })(),
        };
        match made {
            Ok(()) => Ok(runner),
            Err(e) => {
                self.abandon(runner);
                Err(e)
            }
        }
    }

    /// A runner started and given up before it ran (a later one could not start): its
    /// threads stop, nothing of it was published.
    fn abandon(&mut self, r: Runner) {
        r.own.store(true, Ordering::Relaxed);
        self.retiring.push((Stopped::of(r.threads), r.region));
    }

    /// A stopped runner: its series retired, its threads joined later ([`InputSet::reap`]),
    /// its region given back once free. Its threads go into `barrier`, which the runners
    /// started by the same reload wait on.
    fn retire(&mut self, r: Runner, barrier: &Barrier) {
        let labels = r.labels.clone();
        self.series.retire(|l| l == labels.as_slice());
        barrier
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .threads
            .extend(r.threads);
        self.retiring.push((barrier.clone(), r.region));
    }

    /// Joins the stopped runners' threads that have ended, and gives back the regions no
    /// picture holds any more.
    fn reap(&mut self) {
        // (the leases as they are, not copies of them: a copy is one more holder, and with
        // it no place was ever seen out of use, so that the place of a runner a reload
        // stopped never went to the runner that came for it; found 2026-12-04)
        let (regions, leases): (Option<&Arc<Regions>>, &[RegionLease]) = match &self.backend {
            Backend::Real(r) => match r.card.as_ref() {
                Some((g, v)) => (Some(g), v.as_slice()),
                None => (None, &[]),
            },
            Backend::Synthetic(_) => (None, &[]),
        };
        let mut keep = Vec::new();
        for (b, region) in self.retiring.drain(..) {
            let ended = {
                let mut g = b.lock().unwrap_or_else(|e| e.into_inner());
                let (done, running): (Vec<_>, Vec<_>) =
                    g.threads.drain(..).partition(JoinHandle::is_finished);
                for h in done {
                    let _ = h.join();
                }
                g.threads = running;
                g.threads.is_empty()
            };
            let free = ended && region.is_none_or(|i| leases.get(i).is_none_or(|l| !l.in_use()));
            if free {
                if let Some(i) = region {
                    // (its region, where regions are made on air, is leaving from now)
                    if let Some(g) = regions {
                        g.vacate(i, true);
                    }
                    self.free_regions.push(i);
                }
            } else {
                keep.push((b, region));
            }
        }
        // (a barrier no runner waits on and nothing left in it is dropped)
        self.retiring = keep;
    }

    /// The runners running now: each input's id and the services it feeds.
    pub fn running(&self) -> Vec<(String, Vec<String>)> {
        let mut v: Vec<(String, Vec<String>)> = self
            .runners
            .values()
            .map(|r| {
                (
                    r.name.clone(),
                    r.taps
                        .keys()
                        .iter()
                        .filter_map(|(p, _)| self.programs.get(p).map(|e| e.service.clone()))
                        .collect(),
                )
            })
            .collect();
        v.sort();
        v
    }

    /// Stops every runner and joins its threads (the server stops).
    pub fn shutdown(&mut self) {
        for (_, r) in self.runners.drain() {
            r.own.store(true, Ordering::Relaxed);
            self.retiring.push((Stopped::of(r.threads), r.region));
        }
        for (b, _) in self.retiring.drain(..) {
            let hs: Vec<JoinHandle<()>> =
                std::mem::take(&mut b.lock().unwrap_or_else(|e| e.into_inner()).threads);
            for h in hs {
                let _ = h.join();
            }
        }
    }
}

/// Whether a program opted into passthrough (its video or a track).
pub fn opted(p: &ProgramPlan) -> bool {
    p.opted_in()
}

/// Waits until every thread in `after` has ended; false if this runner or the server stops
/// first.
fn wait_for(after: &Barrier, own: &AtomicBool, stop: &AtomicBool) -> bool {
    let t0 = Instant::now();
    loop {
        if own.load(Ordering::Relaxed) || stop.load(Ordering::Relaxed) {
            return false;
        }
        let done = {
            let g = after.lock().unwrap_or_else(|e| e.into_inner());
            g.sealed && g.threads.iter().all(JoinHandle::is_finished)
        };
        if done {
            return true;
        }
        if t0.elapsed() >= WAIT_FOR_STOPPED {
            tracing::warn!(
                "an input stopped by the reload has not ended after {} s: this one starts \
                 regardless",
                WAIT_FOR_STOPPED.as_secs()
            );
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn tap_services(taps: &[TapTarget]) -> Vec<String> {
    let mut v: Vec<String> = taps.iter().map(|t| t.service.clone()).collect();
    v.sort();
    v.dedup();
    v
}

fn services(taps: &[TapTarget]) -> String {
    taps.iter()
        .map(|t| {
            format!(
                "{:?}{}",
                t.service,
                if t.role == 1 { " (standby)" } else { "" }
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// A runner's metric series (SPEC §11.3), labeled by the input (and, for a file read for
/// one program, its service).
fn runner_series(
    labels: &[(&'static str, String)],
    l: &LiveStats,
    ist: &crate::ingest::InputStats,
    dropped: &crate::metrics::Counter,
) -> Vec<Series> {
    let s = |name: &'static str, value: Value| Series {
        name,
        labels: labels.to_vec(),
        value,
    };
    let mut v = vec![
        s("decoded_pictures_total", Value::Counter(l.pictures.clone())),
        s(
            "decoder_worker_exits_total",
            Value::Counter(l.worker_exits.clone()),
        ),
        s(
            "timeline_sessions_total",
            Value::Counter(l.sessions.clone()),
        ),
    ];
    for (metric, c) in [
        ("decoded_device_pictures_total", &l.device_pictures),
        ("decoded_host_pictures_total", &l.host_pictures),
        ("decode_fallback_pictures_total", &l.fallback_pictures),
        ("decoded_card_pictures_total", &l.card_pictures),
        ("decoded_card_refused_total", &l.card_refused),
        ("decoded_late_pictures_total", &l.late_pictures),
        ("decoder_behind_packets_total", &l.behind_packets),
        ("input_time_jumps_total", &l.jumps),
        ("input_clock_moves_total", &l.clock_moves),
    ] {
        v.push(s(metric, Value::Counter(c.clone())));
    }
    v.push(s(
        "audio_tracks_on_main_audio",
        Value::Gauge(l.main_audio_tracks.clone()),
    ));
    v.push(s(
        "decoded_picture_spare_ms",
        Value::Reading(l.slack_ms.clone()),
    ));
    v.push(s(
        "input_events_dropped_total",
        Value::Counter(dropped.clone()),
    ));
    v.push(s(
        "input_connections_total",
        Value::Counter(ist.connections.clone()),
    ));
    v.push(s("input_bytes_total", Value::Counter(ist.bytes.clone())));
    v.push(s(
        "input_late_packets_total",
        Value::Counter(ist.late.clone()),
    ));
    v.push(s("input_errors_total", Value::Counter(ist.errors.clone())));
    v
}
