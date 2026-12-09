//! Assembly: threads, queues and clocks from a [`Plant`] (SPEC §3 runtime model).
//!
//! ```text
//!  tables thread ──┐
//!  video hub ──────┼──► carrier queue ──► mux thread ──► Feeder ══► pacer thread ──► socket
//!  audio thread ───┘        (one per carrier)                    (one per interface)
//! ```
//!
//! Offline mode replaces the pacers and mux threads by one driver that advances a
//! [`VirtualClock`] and writes every carrier to a file: the same workers, the same mux, a
//! deterministic stream produced as fast as the encoder allows.

/// The card behind the host-arena rule's check. With `TB_CHECK_UPLOADS=1` in the environment
/// the check keeps a copy of every upload and compares it when the plan is waited for (a
/// debugging run: it finds a host region changed under a plan in flight); otherwise it only
/// refuses plans whose regions overlap, which costs nothing.
fn guarded<D: tb_engine::device::TickDevice>(d: D) -> Guarded<D> {
    if std::env::var_os("TB_CHECK_UPLOADS").is_some_and(|v| v == "1") {
        tracing::warn!("TB_CHECK_UPLOADS: every upload is copied and compared (a debugging run)");
        Guarded::with_snapshots(d)
    } else {
        Guarded::regions_only(d)
    }
}

/// `SCHED_FIFO` priorities of the threads that keep the stream's time ([`Crew::spawn_timely`]),
/// highest first: the sender (a late datagram is a lost one), the muxes that fill its
/// datagrams, the video hub and audio that feed the muxes. All far below the kernel's own
/// threads (50 and up).
const RT_PACER: u8 = 40;
const RT_MUX: u8 = 30;
const RT_VIDEO: u8 = 20;
const RT_AUDIO: u8 = 20;

/// When the process started ([`mark_process_start`]).
static PROCESS_START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// Notes the process's start, for the start's time line (SPEC §5.6): the first thing `main`
/// does. Later calls change nothing.
pub fn mark_process_start() {
    let _ = PROCESS_START.set(Instant::now());
}

/// How far ahead of the moment the time base is set its epoch is: the carriers, inputs,
/// audio, tables, hub sessions, muxes and pacers are made meanwhile (about 27 ms on bagel) and the
/// muxes fill their lead (`OutputPlan::lead_ms`, 20 ms), so the
/// first datagrams go at their slot times.
const EPOCH_LEAD: Duration = Duration::from_millis(60);

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use tb_device_gpu::{Cuda, CudaDevice, Hip, HipDevice, Runtime};
use tb_engine::{Engine, Guarded};
use tb_mux::Mux;
use tb_output::frame::Framing;
use tb_output::pacer::{self, PacerTiming};
use tb_output::sink::{FileSink, Sink, UdpSink};
use tb_ts::PCR_MODULUS;

use crate::carrier::CarrierGauges;
use crate::carrier::{self, CarrierMsg, CarrierState};
use crate::config::{Destination, Plant, VideoDevice};
use crate::control::{Registry, Value};
use crate::crew::Crew;
use crate::metrics::Counter;
use crate::slate::{Slate, SlateProvider};
use crate::tables::{self, TableTarget};
use crate::time::{Clock, HZ, RealClock, VirtualClock};
use crate::video::{self, HubSession, HubTiming};

/// How the server runs.
#[derive(Debug, Clone)]
pub enum Mode {
    /// On the wall clock, to the configured destinations, until stopped or for a duration.
    Realtime {
        /// Stop after this long.
        duration: Option<Duration>,
    },
    /// As fast as possible on a virtual clock, every carrier into a file in `dir`.
    Offline {
        /// Stream time to produce.
        duration: Duration,
        /// Where the files go (`carrier-<id>.ts`).
        dir: PathBuf,
        /// The run's start, Unix seconds (`None`: `TB_OFFLINE_UNIX0`, else now): a run with a
        /// fixed start gives the same files byte for byte.
        unix0: Option<i64>,
        /// Tests: every input is played as a synthetic source on the virtual clock
        /// (`live::run_synthetic`), so what a reload does to inputs is seen on the program
        /// side byte for byte. Otherwise inputs are not opened offline and their programs
        /// show the slate.
        synthetic_inputs: bool,
    },
}

struct Built {
    carriers: Vec<CarrierState>,
    senders: Vec<std::sync::mpsc::SyncSender<CarrierMsg>>,
    /// Per carrier, its auto tracks' rates (empty without the statmux: nothing flexes).
    flex: Vec<std::sync::Arc<crate::audio::CarrierFlex>>,
    /// Per carrier, its table versions and streams on air (the table and audio threads').
    tables: Vec<Arc<crate::on_air::CarrierTables>>,
}

/// Every track of each carrier, with the statmux: an auto track starting at its stereo rate
/// (the slate is stereo), a fixed one holding its rate (a reload moves it,
/// `audio::CarrierFlex`), and a track that may pass its input holding its ceiling (what its
/// input sends is not known before it is verified, and the pool must not have given it to
/// video). A reload may opt a track into passthrough or out of it: it keeps its share.
fn carrier_flex(plant: &Plant) -> Vec<std::sync::Arc<crate::audio::CarrierFlex>> {
    plant
        .carriers
        .iter()
        .map(|c| {
            let tracks = c
                .programs
                .iter()
                .flat_map(|p| {
                    p.audio
                        .iter()
                        .zip(&p.psip.audio)
                        .map(move |(a, l)| (p, l, a))
                })
                .filter(|_| plant.statmux.is_some())
                .map(|(p, l, a)| {
                    let id = crate::ids::TrackId {
                        program: p.id,
                        pid: l.pid.pid(),
                    };
                    let (ceiling, start) = flex_rates(a);
                    let start = if a.passthrough.is_some() {
                        ceiling
                    } else {
                        start
                    };
                    crate::audio::FlexTrack::new(id, ceiling, start)
                })
                .collect();
            std::sync::Arc::new(crate::audio::CarrierFlex::new(tracks))
        })
        .collect()
}

/// A track's transport rates in its carrier's flexible budget: its ceiling, and what it holds
/// when it starts (an auto track its stereo rate: the slate is stereo).
pub fn flex_rates(a: &crate::config::AudioPlan) -> (u64, u64) {
    if a.auto {
        (a.ts_bps_for(6), a.ts_bps_for(2))
    } else {
        let r = crate::config::audio_ts_bps(a.kbps);
        (r, r)
    }
}

/// A track's share of its carrier's flexible budget, if it has one.
fn flex_of(
    built: &Built,
    carrier: usize,
    track: crate::ids::TrackId,
) -> Option<std::sync::Arc<crate::audio::FlexTrack>> {
    built
        .flex
        .get(carrier)?
        .tracks()
        .into_iter()
        .find(|t| t.id == track)
}

fn stc0_for(id: crate::ids::CarrierId, unix_nanos: i128) -> u64 {
    let id = id.get();
    // An arbitrary start (SPEC §5.1); taken from the wall clock so restarts do not repeat it.
    let t = (unix_nanos.max(0) as u128 * 27 / 1000) as u64;
    (t + u64::from(id) * 1_000_003 * 300) % PCR_MODULUS
}

/// A start's time line, process time (SPEC §5.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartTimes {
    /// Δ: frames are submitted this long before they are presented (SPEC §5.2).
    pub delay: u64,
    /// The carriers' first slot: their tables and PCR begin.
    pub out_start: u64,
    /// The end of the start preamble: no stream's packet goes earlier
    /// (`tb_mux::Mux::hold_streams`).
    pub streams_from: u64,
    /// Frame 0 of every program's video is presented then.
    pub p0: u64,
    /// Frame 0 of every audio track is presented then: with the video first, `p0` (the
    /// sound begins with the first picture); with an experiment's audio first, `p0` less a
    /// whole number of audio frames, the first at or after `streams_from` (the same frame
    /// grid as from `p0`).
    pub audio_p0: u64,
    /// The start's order waits for the stream the other waits for at most until then
    /// (`tb_mux::Mux::set_start_order`): frame 0's presentation and `tb_mux::START_BOUND`.
    pub bound: u64,
}

/// The order of a start's streams (SPEC §5.6): video first, or an experiment's order.
fn start_order(plant: &Plant) -> tb_mux::StartOrder {
    plant
        .experiment
        .as_ref()
        .and_then(|e| e.start_order)
        .unwrap_or_default()
}

/// Starts carrier `mux`'s streams at process time `streams_from` (its preamble's end), in
/// the start's order, waiting at most `bound` after it (SPEC §5.6).
fn start_streams(mux: &mut tb_mux::Mux, plant: &Plant, stc0: u64, streams_from: u64, bound: u64) {
    mux.hold_streams(tb_ts::Stc(stc0 + streams_from));
    mux.set_start_order(start_order(plant), tb_ts::Stc(stc0 + streams_from + bound));
}

impl StartTimes {
    /// The time line of `plant`: the carriers start at the epoch with their tables and PCR;
    /// after the preamble the video begins at its first key frame, and the audio once every
    /// program's video of the carrier has sent its first packet (the modulator re-buffers
    /// about 150 ms after the first audio packet; video that begins after that re-buffer
    /// makes a second one, SPEC §5.6). Each program's first access unit may go at its
    /// DTS − D from the preamble's end, so frame 0 is presented the plant's longest buffer
    /// delay D and 100 ms (the first picture's reordering and a margin) after it, and no
    /// earlier than Δ and 100 ms (its submission at about 0.1 s). The audio's first frame is
    /// presented with frame 0. (An experiment's audio first: the video `start_lead_ms`
    /// after the first audio packet, frame 0 that much later.) Nothing is dropped.
    pub fn of(plant: &Plant) -> Self {
        let delay = plant.output.delay_ms * (HZ / 1000);
        let out_start = 0;
        let streams_from = out_start + plant.output.preamble_ms * (HZ / 1000);
        let order = start_order(plant);
        let video_from = match order {
            tb_mux::StartOrder::AudioFirst { lead } => streams_from + lead,
            tb_mux::StartOrder::VideoFirst { .. } => streams_from,
        };
        let d = plant
            .carriers
            .iter()
            .flat_map(|c| &c.programs)
            .map(crate::config::ProgramPlan::buffer_delay)
            .max()
            .unwrap_or(0);
        let p0 = (delay + HZ / 10).max(video_from + d + HZ / 10);
        let f = crate::audio::FRAME_TICKS;
        let audio_p0 = match order {
            tb_mux::StartOrder::AudioFirst { .. } => p0 - p0.saturating_sub(streams_from) / f * f,
            tb_mux::StartOrder::VideoFirst { .. } => p0,
        };
        StartTimes {
            delay,
            out_start,
            streams_from,
            p0,
            audio_p0,
            bound: p0 - streams_from + tb_mux::START_BOUND,
        }
    }

    /// How long after the first PMT a stream may take to begin (`tb_ts_verify::Options::
    /// stream_start_s`): to frame 0's presentation and 1 s, at least the checker's default.
    pub fn stream_start_s(&self) -> f64 {
        let s = (self.p0 - self.out_start) as f64 / HZ as f64 + 1.0;
        s.max(tb_ts_verify::Options::default().stream_start_s)
    }
}

/// Carrier `c`'s mux and its queue, with STC offset `stc0`.
fn carrier_state(
    c: &crate::config::CarrierPlan,
    plant: &Plant,
    stc0: u64,
) -> anyhow::Result<(CarrierState, std::sync::mpsc::SyncSender<CarrierMsg>)> {
    let cfg = carrier::mux_config(
        c,
        &plant.output,
        stc0,
        plant.leap,
        plant.dst,
        plant.statmux.is_some(),
    );
    let mut mux = Mux::new(cfg).with_context(|| format!("carrier {}", c.id))?;
    // the guarantee that no video PID runs dry is off only where an experiment
    // setting asks for the hole (GUIDE §13)
    for p in &c.programs {
        if plant
            .experiment
            .as_ref()
            .is_some_and(|e| e.applies(&p.service) && !e.dry_guard())
        {
            mux.set_dry_guard(p.id.mux(), false);
        }
    }
    let (mut state, tx) = CarrierState::new(c.id, mux, stc0);
    state.switch_log = plant.experiment.is_some();
    Ok((state, tx))
}

/// Carrier `c`'s table versions (from the state file) and streams on air.
fn carrier_tables(
    c: &crate::config::CarrierPlan,
    plant: &Plant,
) -> Arc<crate::on_air::CarrierTables> {
    let versions = plant
        .state
        .as_ref()
        .map(|p| tables::StateFile::new(p.clone()).load(c.lineup.tsid()))
        .unwrap_or_default();
    crate::on_air::CarrierTables::new(c, versions)
}

/// Carrier `c` as a reload adds it: with no program (each joins it as a program a reload
/// adds, its tables held back until it is announced).
fn empty_carrier(c: &crate::config::CarrierPlan) -> anyhow::Result<crate::config::CarrierPlan> {
    Ok(crate::config::CarrierPlan {
        programs: Vec::new(),
        lineup: tb_psip::lineup::Carrier::new(c.lineup.tsid(), Vec::new())
            .map_err(|e| anyhow::anyhow!("carrier {}: {e}", c.id))?,
        ..c.clone()
    })
}

/// The transport pool a carrier a reload adds starts the statmux with: its video pool, with
/// its tracks' ceilings (each track joins its flexible audio budget with none, and holds its
/// whole rate from video, `audio::CarrierFlex`).
fn added_pool_ts(c: &crate::config::CarrierPlan) -> u64 {
    c.video_pool_ts
        + c.programs
            .iter()
            .flat_map(|p| &p.audio)
            .map(|a| flex_rates(a).0)
            .sum::<u64>()
}

fn build_carriers(plant: &Plant, unix0: i128) -> anyhow::Result<Built> {
    let mut carriers = Vec::new();
    let mut senders = Vec::new();
    let st = StartTimes::of(plant);
    for c in &plant.carriers {
        let stc0 = stc0_for(c.id, unix0);
        let (mut state, tx) = carrier_state(c, plant, stc0)?;
        start_streams(&mut state.mux, plant, stc0, st.streams_from, st.bound);
        carriers.push(state);
        senders.push(tx);
    }
    let tables: Vec<Arc<crate::on_air::CarrierTables>> = plant
        .carriers
        .iter()
        .map(|c| carrier_tables(c, plant))
        .collect();
    for (c, t) in carriers.iter_mut().zip(&tables) {
        c.tables = Some(t.clone());
    }
    Ok(Built {
        carriers,
        senders,
        flex: carrier_flex(plant),
        tables,
    })
}

/// A program's live wiring: what its input's decoder thread sends it.
struct LiveProg {
    /// Live (index 0) and standby (index 1).
    video: [Option<std::sync::mpsc::Receiver<crate::source::LiveEvent>>; 2],
    /// Per role, one queue per audio track.
    audio: [Vec<Option<std::sync::mpsc::Receiver<crate::audio::LiveAudio>>>; 2],
    stats: crate::source::SourceStats,
    /// Passthrough: the hub's end of the video gate's queue, if its video opted in.
    pass_video: Option<video::HubPass>,
    /// … each opted-in track's end of its gate's queue.
    pass_audio: Vec<Option<crate::audio::PassFrames>>,
    /// Per role, the input's routes to the tracks and each track's route id (a reload
    /// changes them, `live::AudioWiring`).
    wiring: [Option<(crate::live::AudioWiring, Vec<u64>)>; 2],
    /// Its source state's series (retired when a reload takes the program off).
    series: Vec<Value>,
}

/// A program's audio wiring from its inputs, for a reload's change of its tracks: per role
/// (live, standby) the input's routes and each track's route id, and the program's source
/// decision.
#[derive(Clone)]
pub struct ProgramAudioWiring {
    /// Per role, the routes and each track's id (in track order).
    pub roles: [Option<(crate::live::AudioWiring, Vec<u64>)>; 2],
    /// The program's source decision (`SourceStats::source`).
    pub follow: crate::metrics::Gauge,
}

type LiveMap = std::collections::HashMap<crate::ids::ProgramId, LiveProg>;

/// Slots a decoder worker asks for in its pool of pictures on the card. The server holds
/// about a second of an input's pictures (the timeline mapper's buffer) and those on their
/// way: eighty of a 59.94 Hz input. A worker without a free slot hands the picture over
/// through host memory instead, so a smaller pool (a region too small for this many pictures
/// of the input's size) costs CPU time, never pictures.
const CARD_SLOTS: u16 = 96;

/// What the live inputs and the hub share for pictures on the card.
#[derive(Clone)]
struct CardLink {
    regions: Arc<crate::surface::Regions>,
    /// Decoder threads (one exported region each on NVIDIA).
    decoders: usize,
    /// Programs with a live input (for the size of the conversion path).
    programs: usize,
}

impl CardLink {
    /// The link of `plant`'s inputs and hub: one region per decoder thread at start, and a
    /// conversion path with room for every program (a reload may give any program an input).
    fn of(plant: &Plant) -> Self {
        CardLink {
            regions: crate::surface::Regions::new(),
            decoders: decoders_at_start(plant),
            programs: plant.carriers.iter().map(|c| c.programs.len()).sum(),
        }
    }

    /// The conversion path's device and staging bytes.
    fn conv(&self) -> (u64, u64) {
        (
            crate::devconv::device_bytes(self.programs),
            crate::devconv::STAGE_BYTES,
        )
    }
}

/// The decoder worker binary: `TB_AVWORKER`, else `tb-avworker` beside this program.
pub fn worker_path() -> anyhow::Result<PathBuf> {
    if let Some(p) = std::env::var_os("TB_AVWORKER") {
        return Ok(PathBuf::from(p));
    }
    let me = std::env::current_exe()?;
    let p = me.with_file_name("tb-avworker");
    if p.exists() {
        Ok(p)
    } else {
        bail!("no decoder worker: set TB_AVWORKER to the tb-avworker binary")
    }
}

/// The H.264 encoder worker binary: `TB_ENCWORKER`, else `tb-encworker` beside this program
/// or one directory up (Cargo's `target/<profile>/` for a test binary in its `deps/`).
pub fn encworker_path() -> anyhow::Result<PathBuf> {
    if let Some(p) = std::env::var_os("TB_ENCWORKER") {
        return Ok(PathBuf::from(p));
    }
    let me = std::env::current_exe()?;
    let near = [
        Some(me.with_file_name("tb-encworker")),
        me.parent()
            .and_then(|d| d.parent())
            .map(|d| d.join("tb-encworker")),
    ];
    match near.into_iter().flatten().find(|p| p.is_file()) {
        Some(p) => Ok(p),
        None => bail!("no H.264 encoder worker: set TB_ENCWORKER to the tb-encworker binary"),
    }
}

/// The pool H.264 encoder workers start from: every worker in the strict sandbox (SERVER.md
/// §5), from [`encworker_path`].
pub fn h264_pool() -> anyhow::Result<tb_encoder_client::EncoderPool> {
    let path = encworker_path()?;
    tb_encoder_client::EncoderPool::new(tb_encoder_client::EncoderConfig::new(&path))
        .map_err(|e| anyhow::anyhow!("H.264 encoder workers ({}): {e}", path.display()))
}

/// The pool the H.264 programs' encoder workers start from, if there are such programs. A
/// pool that cannot be made (no worker binary, a system without the strict sandbox) does not
/// stop the server: the H.264 programs have no picture, and their encoders try again
/// (`encode::x264::Retry`), loudly logged (degrade, never refuse).
fn h264_setup(plant: &Plant) -> Option<video::H264Setup> {
    let any = plant
        .carriers
        .iter()
        .flat_map(|c| &c.programs)
        .any(|p| p.codec != crate::config::CodecPlan::Mpeg2);
    // (made whether or not a program is H.264 now: a reload may make any program H.264,
    // and add H.264 programs; their pictures take slots as they come, `crate::pictures`)
    let pool = match h264_pool() {
        Ok(p) => {
            tracing::info!("H.264 programs: x264 in sandboxed workers");
            Some(p)
        }
        Err(e) if any => {
            tracing::error!("{e:#}: the H.264 programs have no picture; trying again");
            None
        }
        Err(e) => {
            tracing::info!("{e:#}: a reload that makes a program H.264 will try again");
            None
        }
    };
    Some(video::H264Setup {
        pool,
        slots: picture_slots(plant),
    })
}

/// Starts every live input that a program uses: its socket thread and its decoder thread,
/// and the queues to the program (SPEC §9; `live.rs`).
/// Every program's ends of its inputs, made at start whether it has an input or not (a reload
/// may give any program one, `crate::inputs`): per role a video queue, a queue per audio
/// track and the routes to them; its source state; its passthrough gates' setup if it opted
/// in. Their series are registered here.
fn live_ends(
    plant: &Plant,
    p0: u64,
    delay: u64,
    (reg, book, priorities): (
        &mut Registry,
        &crate::pass::PassBook,
        &std::collections::HashMap<String, crate::decode::Priority>,
    ),
) -> (LiveMap, Vec<crate::inputs::ProgramEnds>) {
    let mut map = LiveMap::new();
    let mut ends = Vec::new();
    for c in &plant.carriers {
        for p in &c.programs {
            let priority = priorities
                .get(&p.service)
                .cloned()
                .unwrap_or_else(|| crate::decode::Priority::new(p.priority));
            let (mut entry, e, series, pass) =
                program_ends(c.id, p, plant, (p0, delay), Some(book), priority);
            if let Some(link) = pass {
                book.put(p.id, Some(link));
            }
            for s in series {
                entry.series.push(s.value.clone());
                reg.add(s.name, s.labels, s.value);
            }
            ends.push(e);
            map.insert(p.id, entry);
        }
    }
    (map, ends)
}

/// A program's passthrough, made for the streams that opted in (SPEC §9.4), on new queues:
/// the hub's end (its video), each track's end, and the gates' setup for its live input.
/// Made at start, for a program a reload adds, and for one whose passthrough a reload makes
/// anew (its streams opted in or out, or its gates' settings, SPEC §13.4).
pub struct PassParts {
    /// The hub's end (video not opted in: `None`).
    pub hub: Option<video::HubPass>,
    /// Each track's end (`None`: not opted in).
    pub audio: Vec<Option<crate::audio::PassFrames>>,
    /// The gates' setup.
    pub setup: crate::pass::PassSetup,
    /// Its link and its metric series, for [`crate::pass::PassBook::put`] (not yet put).
    pub book: (Arc<crate::pass::PassLink>, Vec<crate::control::Series>),
}

/// [`PassParts`] of program `p` on carrier `c_id` (`None`: nothing of it opted in); `source`
/// is its source state. Nothing is registered: the caller puts its link and series in the
/// book when it is applied.
pub fn pass_parts(
    c_id: crate::ids::CarrierId,
    p: &crate::config::ProgramPlan,
    plant: &Plant,
    (p0, delay): (u64, u64),
    source: &crate::source::SourceStats,
) -> Option<PassParts> {
    if !crate::inputs::opted(p) {
        return None;
    }
    let mut reg = Registry::default();
    let link = Arc::new(crate::pass::PassLink::default());
    let stats = crate::pass::PassStats::register(p, &mut reg);
    let ctx = program_span(c_id, p);
    let mut hub = None;
    let video = crate::pass::video_target(p, &plant.passthrough, p0, plant.output.pcr_interval_ms)
        .map(|t| {
            let (tx, rx) = std::sync::mpsc::sync_channel(1024);
            hub = Some(video::HubPass {
                rx,
                link: link.clone(),
                stats: stats.clone(),
                top: p.at(p.ladder.first().copied().unwrap_or(p.format)),
                on: false,
                pcr_ms: plant.output.pcr_interval_ms,
            });
            (t, tx)
        });
    let mut audio = Vec::new();
    let mut ends = Vec::new();
    for a in &p.audio {
        match crate::pass::audio_target(a, p0) {
            Some(t) => {
                let (tx, rx) = std::sync::mpsc::sync_channel(1024);
                ends.push(Some(crate::audio::PassFrames::new(
                    rx,
                    stats.audio_missing.clone(),
                )));
                audio.push(Some((t, tx)));
            }
            None => {
                ends.push(None);
                audio.push(None);
            }
        }
    }
    let setup = crate::pass::PassSetup {
        ctx,
        service: p.service.clone(),
        video,
        audio,
        cfg: crate::pass::gate_config(&plant.passthrough, delay),
        link: link.clone(),
        stats,
        vcodec: p.codec.codec().name(),
        acodecs: p.audio.iter().map(|a| a.codec_name()).collect(),
        tracks: crate::live::audio_tracks(p),
        source: source.source.clone(),
        placement: source.placement.clone(),
        block: plant
            .experiment
            .as_ref()
            .filter(|e| e.applies(&p.service))
            .and_then(|e| e.pass_block),
    };
    Some(PassParts {
        hub,
        audio: ends,
        setup,
        book: (link, reg.handle().series()),
    })
}

/// A program's passthrough link and series, for the book ([`PassParts::book`]).
type PassEntry = (Arc<crate::pass::PassLink>, Vec<crate::control::Series>);

/// One program's ends of its inputs (SPEC §9.6): per role a video queue and its tracks' routes,
/// its source state, its importance and, when its video or audio opted into passthrough and
/// `pass` is given, its gates' setup. With the series of its source state, and its
/// passthrough's link and series for the book (not yet put).
fn program_ends(
    carrier: crate::ids::CarrierId,
    p: &crate::config::ProgramPlan,
    plant: &Plant,
    (p0, delay): (u64, u64),
    pass: Option<&crate::pass::PassBook>,
    priority: crate::decode::Priority,
) -> (
    LiveProg,
    crate::inputs::ProgramEnds,
    Vec<crate::control::Series>,
    Option<PassEntry>,
) {
    let c_id = carrier;
    let mut entry = LiveProg {
        video: [None, None],
        audio: [Vec::new(), Vec::new()],
        stats: crate::source::SourceStats::default(),
        pass_video: None,
        pass_audio: Vec::new(),
        wiring: [None, None],
        series: Vec::new(),
    };
    let (v0, r0) = std::sync::mpsc::sync_channel(256);
    let (v1, r1) = std::sync::mpsc::sync_channel(256);
    entry.video = [Some(r0), Some(r1)];
    let vtx = [v0, v1];
    let mut wirings: [crate::live::AudioWiring; 2] = Default::default();
    for (role, slot) in wirings.iter_mut().enumerate() {
        let (atx, arx): (Vec<_>, Vec<_>) = p
            .audio
            .iter()
            .map(|_| std::sync::mpsc::sync_channel(1024))
            .unzip();
        let wiring = crate::live::AudioWiring::default();
        let ids: Vec<u64> = crate::live::audio_tracks(p)
            .into_iter()
            .zip(atx)
            .map(|(w, tx)| wiring.add(w, tx))
            .collect();
        entry.wiring[role] = Some((wiring.clone(), ids));
        entry.audio[role] = arx.into_iter().map(Some).collect();
        *slot = wiring;
    }
    // Passthrough: the live input of a program that opted in has the gates (the
    // standby input is always encoded), and its packets wait the longer hold.
    let mut book = None;
    let pass = pass
        .and_then(|_| pass_parts(c_id, p, plant, (p0, delay), &entry.stats))
        .map(|parts| {
            entry.pass_video = parts.hub;
            entry.pass_audio = parts.audio;
            book = Some(parts.book);
            parts.setup
        });
    let l = || vec![("service", p.service.clone())];
    let series = vec![
        crate::control::Series {
            name: "program_source",
            labels: l(),
            value: Value::Gauge(entry.stats.source.clone()),
        },
        crate::control::Series {
            name: "source_switches_total",
            labels: l(),
            value: Value::Counter(entry.stats.switches.clone()),
        },
        // (totals kept by the frame clock: gauges that only grow)
        crate::control::Series {
            name: "source_pictures_dropped_total",
            labels: l(),
            value: Value::Gauge(entry.stats.drops.clone()),
        },
        crate::control::Series {
            name: "source_ticks_repeated_total",
            labels: l(),
            value: Value::Gauge(entry.stats.repeats.clone()),
        },
    ];
    let [v0, v1] = vtx;
    let [w0, w1] = wirings;
    let ends = crate::inputs::ProgramEnds {
        program: p.id,
        service: p.service.clone(),
        video: [v0, v1],
        wiring: [w0, w1],
        stats: entry.stats.clone(),
        priority,
        pass,
        pass_gen: 0,
    };
    (entry, ends, series, book)
}

/// The decoders `plant`'s inputs need at start: one per network input in use, one per
/// program and role reading a file.
fn decoders_at_start(plant: &Plant) -> usize {
    let mut shared: Vec<&str> = Vec::new();
    let mut n = 0;
    for p in plant.carriers.iter().flat_map(|c| &c.programs) {
        for id in [p.live.as_deref(), p.standby.as_deref()]
            .into_iter()
            .flatten()
        {
            match plant.inputs.iter().find(|i| i.id() == id) {
                Some(crate::config::InputPlan::File { .. }) => n += 1,
                Some(_) if !shared.contains(&id) => {
                    shared.push(id);
                    n += 1;
                }
                _ => {}
            }
        }
    }
    n
}

/// The decoder pool of a plant, made before the plant's time base is set, with its workers
/// made ahead (SPEC §13.4, "Decoder workers made ahead").
struct DecodersAhead {
    pcfg: tb_decoder_client::PoolConfig,
    ready: Arc<crate::ready::ReadyWorkers>,
    pool: Option<Arc<tb_decoder_client::DecoderPool>>,
}

/// The decoder pool's settings for `plant`, and its workers made ahead: a worker for each
/// of the `decoders` inputs the plant starts with and the `[tuning.decode] ready_workers`
/// the pool keeps, made now, three at a time, while nothing is on air (a start takes a
/// third of a second longer for every three). The plant's inputs then take a worker each
/// when they start, no device is opened in the plant's first seconds on air, and the pool
/// is full. Where the worker's program is not there (a plant without inputs may have
/// none), or the pool cannot be made, the pool is made with the first input, as before.
fn decoders_ahead(plant: &Plant, decoders: usize) -> anyhow::Result<DecodersAhead> {
    // (the worker's path is looked up when the first input starts: a plant with none at
    // start needs no worker until a reload gives it one)
    let mut pcfg = tb_decoder_client::PoolConfig::new(if decoders > 0 {
        worker_path()?
    } else {
        worker_path().unwrap_or_else(|_| PathBuf::from("tb-avworker"))
    });
    pcfg.hw = match plant.decode {
        crate::config::DecodePlan::Host => tb_decoder_client::proto::wire::HwDecode::Off,
        crate::config::DecodePlan::Device { hw } => hw,
    };
    pcfg.shared = plant.inputs_per_worker;
    pcfg.ready_gap_ms = crate::ready::HANDOUT_GAP_MS;
    // (two threads for a software decoder: a picture more of delay, and inputs of 1080 lines
    // that one thread does not hold)
    pcfg.threads = 2;
    if plant.card.is_some() {
        pcfg.device_slots = CARD_SLOTS;
    }
    match tb_driver_path::setup() {
        Some(Ok(s)) => tracing::info!("GPU driver: {s}"),
        Some(Err(e)) => tracing::warn!(
            "GPU driver: without links to its libraries ({e}): the driver may not find its PTX compiler"
        ),
        None => {}
    }
    tracing::info!(
        "live video decoding: {:?}; pictures decoded on the card {}",
        plant.decode,
        if plant.card.is_some() {
            "stay on it"
        } else {
            "come through host memory"
        }
    );
    let ready = crate::ready::ReadyWorkers::new(crate::inputs::ready_workers(plant));
    let pool = (ready.configured() > 0 && pcfg.worker.is_file())
        .then(|| tb_decoder_client::DecoderPool::new(pcfg.clone()))
        .and_then(|p| match p {
            Ok(p) => Some(Arc::new(p)),
            Err(e) => {
                // (said again, as an error, by the first input that needs a decoder)
                tracing::warn!("decoder pool: {e}: no worker is made ahead");
                None
            }
        });
    if let Some(p) = &pool {
        let t = Instant::now();
        let target = ready.configured() + decoders;
        let made = p.fill_ready(target, tb_decoder_client::StartGate::MAX);
        tracing::info!(
            made,
            of = target,
            kept = ready.configured(),
            ms = t.elapsed().as_millis() as u64,
            "decoder workers made ahead, before the plant goes on air"
        );
        ready.attach(p);
    }
    Ok(DecodersAhead { pcfg, ready, pool })
}

/// The live inputs' set, real: the decoder placement and its series, the pool's settings and
/// the card's link; its runners for `plant` started.
#[allow(clippy::too_many_arguments, reason = "the inputs' whole context")]
fn start_live(
    plant: &Plant,
    feeds: &crate::schedule::Feeds,
    p0: u64,
    delay: u64,
    epoch: Instant,
    (crew, stop): (&Crew, &Arc<AtomicBool>),
    reg: &mut Registry,
    ends: Vec<crate::inputs::ProgramEnds>,
    (link, ahead): (&CardLink, DecodersAhead),
) -> anyhow::Result<crate::inputs::InputSet> {
    let gauges = crate::decode::AdmissionGauges::default();
    for (level, g) in ["key_frames", "software", "card"]
        .iter()
        .zip(&gauges.levels)
    {
        reg.add(
            "decoder_inputs",
            vec![("place", (*level).to_owned())],
            Value::Gauge(g.clone()),
        );
    }
    reg.add(
        "decoder_input_moves_total",
        vec![],
        Value::Counter(gauges.moves.clone()),
    );
    reg.add(
        "decoder_card_use_percent",
        vec![],
        Value::Reading(gauges.card_use.clone()),
    );
    let admission = crate::decode::Admission::new(plant.decode, gauges, plant.spare_cpu_cores);
    let DecodersAhead { pcfg, ready, pool } = ahead;
    ready.register(reg);
    let series = crate::control::SeriesGroup::default();
    reg.add_group(series.clone());
    let mut set = crate::inputs::InputSet::new(
        crate::inputs::Backend::Real(Box::new(crate::inputs::RealBackend {
            pool,
            pool_config: pcfg,
            ready,
            admission,
            crew: crew.clone(),
            epoch,
            feeds: feeds.clone(),
            card: Some((
                link.regions.clone(),
                (0..link.decoders)
                    .map(|_| crate::surface::RegionLease::default())
                    .collect(),
            )),
        })),
        stop.clone(),
        (
            delay,
            p0,
            // 59.94 Hz: a field of an interlaced program, a frame of a 720p one
            plant
                .input_clock_locked
                .then_some(crate::inputs::LOCK_PERIOD),
        ),
        plant.passthrough.clone(),
        ends,
        series,
    );
    set.apply(plant)?;
    Ok(set)
}

fn audio_tracks(
    plant: &Plant,
    built: &Built,
    p0: u64,
    live: &mut LiveMap,
) -> anyhow::Result<Vec<crate::audio::Track>> {
    let mut v = Vec::new();
    for (ci, c) in plant.carriers.iter().enumerate() {
        for p in &c.programs {
            for (k, (a, l)) in p.audio.iter().zip(&p.psip.audio).enumerate() {
                let id = crate::ids::TrackId {
                    program: p.id,
                    pid: l.pid.pid(),
                };
                // Every track follows the program's source; one its input does not feed stays
                // on the slate's audio.
                let (rx, follow, pass) = match live.get_mut(&p.id) {
                    Some(l) => {
                        let mut take =
                            |role: usize| l.audio[role].get_mut(k).and_then(Option::take);
                        let rx = [take(0), take(1)];
                        let pass = l.pass_audio.get_mut(k).and_then(Option::take);
                        (rx, Some(l.stats.source.clone()), pass)
                    }
                    None => ([None, None], None, None),
                };
                v.push(
                    crate::audio::Track::new(
                        c.id,
                        a,
                        (id, p.psip.number.get(), k),
                        built.carriers[ci].stc0,
                        p0,
                        built.senders[ci].clone(),
                        rx,
                        follow,
                        flex_of(built, ci, id),
                    )
                    .with_context(|| {
                        format!("carrier {} program {} audio {k}", c.id, p.psip.number.get())
                    })?
                    .with_pmt_switch(crate::on_air::TrackSwitch::new(
                        built.tables[ci].clone(),
                        &c.lineup,
                        a,
                        id,
                        p.psip.number,
                    ))
                    .with_pass(pass),
                );
            }
        }
    }
    Ok(v)
}

/// Every program's source control, by service id: its force gauge and whether it has an
/// input. The programs of the start, then each a reload adds (`Factory::make`); a program a
/// reload takes off leaves it (its session's `on_gone`).
#[derive(Clone, Default)]
struct Sources(
    Arc<std::sync::Mutex<std::collections::BTreeMap<String, (crate::metrics::Gauge, bool)>>>,
);

impl Sources {
    fn put(&self, service: &str, force: crate::metrics::Gauge, has_input: bool) {
        locked(&self.0).insert(service.to_owned(), (force, has_input));
    }

    fn forget(&self, service: &str) {
        locked(&self.0).remove(service);
    }

    fn get(&self, service: &str) -> Option<(crate::metrics::Gauge, bool)> {
        locked(&self.0).get(service).cloned()
    }

    fn all(&self) -> Vec<(String, crate::source::Force)> {
        locked(&self.0)
            .iter()
            .map(|(s, (g, _))| (s.clone(), crate::source::Force::of(g.get())))
            .collect()
    }
}

/// `POST /api/program/<id>/source?force=standby|slate|auto` for every program (SPEC §9.5,
/// §13.1), those a reload adds as well: the operator forces a program down its fallback
/// chain, the control to reach for when a channel's input is bad, and back to `auto`. The
/// force is the program's (`SourceStats::force`), so a reload keeps it; a restart starts
/// every program on `auto` (the force answers an incident; the file is what a restart runs).
/// Shown in the metric `program_source_forced{service}` (0 none, 2 standby, 3 slate), in
/// `/api/state` (member `forced`) and in `/healthz` (degraded while any program is forced:
/// what airs is not what the file and the inputs say). Answered in JSON: `{service, force,
/// note}`, or `{error: {code, message}}`.
fn register_source_control(plant: &Plant, live: &LiveMap, reg: &mut Registry) -> Sources {
    let sources = Sources::default();
    for p in plant.carriers.iter().flat_map(|c| &c.programs) {
        let g = live
            .get(&p.id)
            .map(|l| l.stats.force.clone())
            .unwrap_or_default();
        reg.add(
            "program_source_forced",
            vec![("service", p.service.clone())],
            Value::Gauge(g.clone()),
        );
        sources.put(&p.service, g, live.contains_key(&p.id));
    }
    let src = sources.clone();
    reg.add_action(
        "/api/program/{id}/source",
        Arc::new(move |call: &crate::control::Call<'_>| {
            let err = |status, code: &str, message: String| {
                (
                    status,
                    format!(
                        "{}\n",
                        serde_json::json!({ "error": { "code": code, "message": message } })
                    ),
                )
            };
            let service = call.id.unwrap_or("");
            let Some((gauge, has_input)) = src.get(service) else {
                return err(
                    "404 Not Found",
                    "not_found",
                    format!("no program {service:?}"),
                );
            };
            let want = call
                .query
                .split('&')
                .find_map(|kv| kv.strip_prefix("force="))
                .and_then(crate::source::Force::parse);
            let Some(f) = want else {
                return err(
                    "400 Bad Request",
                    "bad_query",
                    "give force=standby, force=slate or force=auto".to_owned(),
                );
            };
            let before = crate::source::Force::of(gauge.get());
            gauge.set(f.code());
            let ev = tb_telemetry::wide!(
                "source.force",
                service = service,
                from = before.name(),
                to = f.name()
            );
            ev.level(tracing::Level::WARN);
            ev.emit();
            let note = if has_input {
                "takes effect at the next GOP"
            } else {
                "the program has no input: it shows the slate"
            };
            (
                "200 OK",
                format!(
                    "{}\n",
                    serde_json::json!({
                        "service": service,
                        "force": f.name(),
                        "was": before.name(),
                        "note": note,
                    })
                ),
            )
        }),
    );
    let s2 = sources.clone();
    reg.add_health(Arc::new(move || {
        let on: Vec<String> = s2
            .all()
            .into_iter()
            .filter(|(_, f)| *f != crate::source::Force::Auto)
            .map(|(s, f)| format!("{s} {}", f.name()))
            .collect();
        (!on.is_empty()).then(|| format!("source forced by the operator: {}", on.join(", ")))
    }));
    let s3 = sources.clone();
    reg.add_doc(
        "forced",
        Arc::new(move || {
            serde_json::Value::Object(
                s3.all()
                    .into_iter()
                    .map(|(s, f)| (s, serde_json::Value::String(f.name().to_owned())))
                    .collect(),
            )
        }),
    );
    sources
}

/// Each program's audio wiring from its inputs (before the tracks take their queues).
fn audio_wiring(
    live: &LiveMap,
) -> std::collections::HashMap<crate::ids::ProgramId, ProgramAudioWiring> {
    live.iter()
        .map(|(id, l)| {
            (
                *id,
                ProgramAudioWiring {
                    roles: l.wiring.clone(),
                    follow: l.stats.source.clone(),
                },
            )
        })
        .collect()
}

/// What makes a program a reload adds, for `plant`'s carriers (`series`: where its series
/// go; none offline).
fn factory(
    plant: &Plant,
    built: &Built,
    (p0, delay): (u64, u64),
    series: Option<crate::control::SeriesGroup>,
    book: crate::pass::PassBook,
    sources: Option<Sources>,
) -> Factory {
    Factory {
        p0,
        delay,
        book,
        sources,
        carriers: plant
            .carriers
            .iter()
            .enumerate()
            .map(|(i, c)| {
                (
                    c.id,
                    built.carriers[i].stc0,
                    built.senders[i].clone(),
                    built.tables[i].clone(),
                    built
                        .flex
                        .get(i)
                        .filter(|_| plant.statmux.is_some())
                        .cloned(),
                    built.carriers[i].mux.video_from().0 - built.carriers[i].stc0,
                )
            })
            .collect(),
        series,
        pcr_ms: plant.output.pcr_interval_ms,
        statmux: plant.statmux.is_some(),
    }
}

/// Where a reload's change of a program's audio tracks goes (`reload::AudioTargets`).
fn audio_targets(
    plant: &Plant,
    built: &Built,
    tx: std::sync::mpsc::Sender<crate::audio::AudioMsg>,
    wiring: std::collections::HashMap<crate::ids::ProgramId, ProgramAudioWiring>,
) -> crate::reload::AudioTargets {
    crate::reload::AudioTargets {
        tx,
        carriers: plant
            .carriers
            .iter()
            .enumerate()
            .map(|(i, c)| crate::reload::AudioCarrier {
                id: c.id,
                tx: built.senders[i].clone(),
                stc0: built.carriers[i].stc0,
                flex: built
                    .flex
                    .get(i)
                    .filter(|_| plant.statmux.is_some())
                    .cloned(),
            })
            .collect(),
        wiring,
        busy: std::collections::HashMap::new(),
        pass_busy: std::collections::HashMap::new(),
        removed: Vec::new(),
    }
}

fn hub_sessions(
    plant: &Plant,
    built: &Built,
    live: &mut LiveMap,
    p0: u64,
    delay: u64,
) -> Vec<HubSession> {
    let plans: Vec<&crate::config::ProgramPlan> = plant
        .carriers
        .iter()
        .flat_map(|c| c.programs.iter())
        .collect();
    let cfgs = video::session_configs(&plans);
    let tick = video::grid_period(&plans);
    // (the programs of a format take the ticks in turn, `video::grid_origin`)
    let mut of_format: std::collections::HashMap<crate::config::Format, u64> =
        std::collections::HashMap::new();
    let mut v = Vec::new();
    let mut n = 0;
    for (ci, c) in plant.carriers.iter().enumerate() {
        for p in &c.programs {
            let phase = cfgs.get(n).map_or(0, |c| c.gop_phase);
            n += 1;
            let turn = of_format.entry(p.format).or_insert(0);
            let origin = video::grid_origin(p0, tick, p, *turn);
            *turn += 1;
            v.push(hub_session(
                c.id,
                p,
                (
                    built.carriers[ci].stc0,
                    built.senders[ci].clone(),
                    built.tables[ci].clone(),
                ),
                phase,
                live.get_mut(&p.id),
                plant,
                (origin, delay),
            ));
        }
    }
    v
}

/// Program `p`'s place in the hub, on carrier `carrier` (its STC offset, queue and tables), at
/// GOP phase `phase`: its pictures from its inputs' ends (`live`), or its slate.
#[allow(clippy::too_many_arguments, reason = "one program's whole context")]
fn hub_session(
    carrier: crate::ids::CarrierId,
    p: &crate::config::ProgramPlan,
    (stc0, tx, tables): (
        u64,
        std::sync::mpsc::SyncSender<CarrierMsg>,
        Arc<crate::on_air::CarrierTables>,
    ),
    phase: u32,
    mut live: Option<&mut LiveProg>,
    plant: &Plant,
    (p0, delay): (u64, u64),
) -> HubSession {
    let (w, h) = p.format.size();
    let slate = Slate::new(w, h, &Slate::text_of(p)).stepping_as(p.id.get());
    let ctx = program_span(carrier, p);
    let provider: Box<dyn video::FrameProvider> = match live.as_deref_mut() {
        Some(l) => match (l.video[0].take(), l.video[1].take()) {
            (None, None) => Box::new(SlateProvider(slate)),
            (live_rx, standby_rx) => {
                let (fn_, fd) = p.format.fps();
                let cadence = crate::source::Cadence {
                    p0,
                    period: HZ * u64::from(fd) / u64::from(fn_),
                    gop: p.format.gop(),
                    phase,
                    delay,
                    units: if p.format.interlaced() { 2 } else { 1 },
                };
                Box::new(
                    crate::source::LiveProvider::new(
                        live_rx,
                        standby_rx,
                        slate,
                        cadence,
                        crate::source::FallbackTimes::default(),
                        l.stats.clone(),
                    )
                    .with_context(ctx.clone()),
                )
            }
        },
        None => Box::new(SlateProvider(slate)),
    };
    let captions = crate::captions::Feed::new(p, crate::captioner::captioner(p), provider.cues());
    HubSession {
        p0,
        carrier,
        plan: p.clone(),
        stc0,
        tx,
        provider,
        dropped: Counter::default(),
        delivered: Counter::default(),
        captions,
        ladder: p.ladder.iter().map(|&f| p.at(f)).collect(),
        rung_gauge: crate::metrics::Gauge::default(),
        complexity: crate::metrics::Reading::default(),
        raster: video::format_gauges(p.format),
        switches: Counter::default(),
        encoder: video::EncoderStats::default(),
        ctx,
        pass: live.and_then(|l| l.pass_video.take()),
        pass_next: None,
        exp: plant.experiment.clone().filter(|e| e.applies(&p.service)),
        lost: std::cell::Cell::new(false),
        tables,
        on_gone: None,
    }
}

/// A program's session series (SPEC §11.3 "Program"): its encoder's counters, its access
/// units, its format's rung and raster, its switches.
fn session_series(s: &HubSession) -> Vec<crate::control::Series> {
    let mut reg = Registry::default();
    let l = vec![("service", s.plan.service.clone())];
    let mut with_codec = l.clone();
    with_codec.push(("codec", s.plan.codec.codec().name().to_owned()));
    s.encoder.register(&mut reg, &with_codec);
    reg.add(
        "encoder_access_units_total",
        l.clone(),
        Value::Counter(s.delivered.clone()),
    );
    reg.add(
        "encoder_queue_full_total",
        l.clone(),
        Value::Counter(s.dropped.clone()),
    );
    reg.add(
        "video_format_rung",
        l.clone(),
        Value::Gauge(s.rung_gauge.clone()),
    );
    reg.add(
        "statmux_complexity",
        l.clone(),
        Value::Reading(s.complexity.clone()),
    );
    reg.add(
        "video_raster_width",
        l.clone(),
        Value::Gauge(s.raster[0].clone()),
    );
    reg.add(
        "video_raster_height",
        l.clone(),
        Value::Gauge(s.raster[1].clone()),
    );
    reg.add(
        "video_aspect_wide",
        l.clone(),
        Value::Gauge(s.raster[2].clone()),
    );
    reg.add(
        "video_format_switches_total",
        l.clone(),
        Value::Counter(s.switches.clone()),
    );
    // (the caption source sending: `captions::Source::code`, 0 none)
    reg.add("program_captions", l, Value::Gauge(s.captions.gauge()));
    reg.handle().series()
}

/// A carrier as the [`Factory`] sees it: its id, STC offset, queue, tables and flexible audio
/// budget (with the statmux).
type FactoryCarrier = (
    crate::ids::CarrierId,
    u64,
    std::sync::mpsc::SyncSender<CarrierMsg>,
    Arc<crate::on_air::CarrierTables>,
    Option<Arc<crate::audio::CarrierFlex>>,
    // (from when its streams may go, process time: its start preamble's end)
    u64,
);

/// Makes what a program a reload adds needs (`reload::ProgramFactory`, SPEC §13.4): its ends
/// of its inputs, its session for the hub, its tracks for the audio thread, its series.
struct Factory {
    p0: u64,
    delay: u64,
    /// Per carrier: its id, STC offset, queue, tables and flexible audio budget (with the
    /// statmux).
    carriers: Vec<FactoryCarrier>,
    /// Where the series go (`None`: offline, none are kept).
    series: Option<crate::control::SeriesGroup>,
    pcr_ms: u64,
    statmux: bool,
    /// Every opted-in program's passthrough link and series.
    book: crate::pass::PassBook,
    /// Every program's source control (`None`: offline, none is served).
    sources: Option<Sources>,
}

impl crate::reload::ProgramFactory for Factory {
    fn set_pcr_interval(&mut self, ms: u64) {
        self.pcr_ms = ms;
    }

    fn pass(
        &mut self,
        carrier: crate::ids::CarrierId,
        p: &crate::config::ProgramPlan,
        plant: &Plant,
        source: &crate::source::SourceStats,
    ) -> crate::reload::PassMade {
        let parts = pass_parts(carrier, p, plant, (self.p0, self.delay), source);
        let (parts, entry) = match parts {
            Some(x) => {
                let PassParts {
                    hub,
                    audio,
                    setup,
                    book,
                } = x;
                (
                    Some(crate::reload::PassEnds { hub, audio, setup }),
                    Some(book),
                )
            }
            None => (None, None),
        };
        let book = self.book.clone();
        let id = p.id;
        crate::reload::PassMade {
            parts,
            register: Box::new(move || book.put(id, entry)),
        }
    }

    fn add_carrier(&mut self, l: crate::reload::CarrierLink) {
        self.carriers.retain(|c| c.0 != l.id);
        self.carriers
            .push((l.id, l.stc0, l.tx, l.tables, l.flex, l.streams_from));
    }

    fn forget_carrier(&mut self, id: crate::ids::CarrierId) {
        self.carriers.retain(|c| c.0 != id);
    }

    fn make(
        &mut self,
        carrier: crate::ids::CarrierId,
        p: &crate::config::ProgramPlan,
        plant: &Plant,
    ) -> Result<crate::reload::Made, String> {
        let (_, stc0, tx, tables, flex, streams_from) = self
            .carriers
            .iter()
            .find(|c| c.0 == carrier)
            .cloned()
            .ok_or_else(|| format!("no carrier {carrier}"))?;
        let priority = crate::decode::Priority::new(p.priority);
        let (mut entry, ends, mut series, pass) = program_ends(
            carrier,
            p,
            plant,
            (self.p0, self.delay),
            Some(&self.book),
            priority.clone(),
        );
        // (a program a reload adds: its turn by its id, which counts on with every one)
        let plans: Vec<&crate::config::ProgramPlan> = plant
            .carriers
            .iter()
            .flat_map(|c| c.programs.iter())
            .collect();
        let origin = video::grid_origin(
            self.p0,
            video::grid_period(&plans),
            p,
            u64::from(p.id.get()),
        );
        let mut session = hub_session(
            carrier,
            p,
            (stc0, tx.clone(), tables),
            0,
            Some(&mut entry),
            plant,
            (origin, self.delay),
        );
        series.extend(session_series(&session));
        // (its source control, as a program of the start has: SPEC §9.5)
        let force = entry.stats.force.clone();
        series.push(crate::control::Series {
            name: "program_source_forced",
            labels: vec![("service", p.service.clone())],
            value: Value::Gauge(force.clone()),
        });
        let values: Vec<Value> = series.iter().map(|s| s.value.clone()).collect();
        let (g, book, id) = (self.series.clone(), self.book.clone(), p.id);
        let (gone_src, service) = (self.sources.clone(), p.service.clone());
        session.on_gone = Some(Box::new(move || {
            if let Some(g) = g {
                g.retire_values(&values);
            }
            book.forget(id);
            if let Some(s) = gone_src {
                s.forget(&service);
            }
        }));
        let mux = carrier::program_config(p, self.pcr_ms, self.statmux);
        let tracks = p
            .audio
            .iter()
            .zip(&p.psip.audio)
            .enumerate()
            .map(|(k, (a, l))| {
                let id = crate::ids::TrackId {
                    program: p.id,
                    pid: l.pid.pid(),
                };
                let mut take = |role: usize| entry.audio[role].get_mut(k).and_then(Option::take);
                let feeds = [take(0), take(1)];
                let pass = entry.pass_audio.get_mut(k).and_then(Option::take);
                // (a track that may pass holds its ceiling: what its input sends is not known
                // before it is verified)
                let (ceiling, start) = flex_rates(a);
                let need = if pass.is_some() { ceiling } else { start };
                crate::audio::JoinTrack {
                    id,
                    slot: k,
                    plan: a.clone(),
                    entry: l.clone(),
                    feeds,
                    flex: flex.as_ref().map(|f| (f.place(id), need)),
                    pass,
                }
            })
            .collect();
        let wiring = ProgramAudioWiring {
            roles: entry.wiring.clone(),
            follow: entry.stats.source.clone(),
        };
        let group = self.series.clone();
        let book = self.book.clone();
        let id = p.id;
        let (sources, service) = (self.sources.clone(), p.service.clone());
        let has_input = p.live.is_some() || p.standby.is_some();
        // (a program on a carrier in its start preamble starts so that its first access
        // unit may go at the preamble's end, DTS − D, SPEC §5.6: none is dropped as late)
        let first = (streams_from + p.buffer_delay() + HZ / 10).saturating_sub(self.delay);
        Ok(crate::reload::Made {
            join: video::Join::new(session, mux).not_before(first),
            ends,
            tracks,
            wiring,
            priority,
            register: Box::new(move || {
                if let Some(g) = group {
                    g.add(series);
                }
                if pass.is_some() {
                    book.put(id, pass);
                }
                if let Some(s) = sources {
                    s.put(&service, force, has_input);
                }
            }),
        })
    }
}

/// A program's context: its events/// A program's context: its events and wide events carry these fields. Made without a parent,
/// so it does not keep the span it was made in open.
pub(crate) fn program_span(
    carrier: crate::ids::CarrierId,
    p: &crate::config::ProgramPlan,
) -> tracing::Span {
    tracing::info_span!(
        parent: None,
        "program",
        service = %p.service,
        carrier = carrier.get(),
        program = p.psip.number.get(),
        channel = %p.psip.channel.number,
    )
}

/// Every program's source_id and service, for the state file.
pub fn source_ids(plant: &Plant) -> Vec<(u16, String)> {
    plant
        .carriers
        .iter()
        .flat_map(|c| &c.programs)
        .map(|p| (p.psip.channel.source_id.get(), p.service.clone()))
        .collect()
}

/// What the summaries need to know of each service.
fn service_infos(plant: &Plant) -> Vec<crate::telemetry::ServiceInfo> {
    plant
        .carriers
        .iter()
        .flat_map(|c| {
            c.programs.iter().map(|p| crate::telemetry::ServiceInfo {
                service: p.service.clone(),
                carrier: c.id.get(),
                program: usize::from(p.psip.number.get()),
                channel: p.psip.channel.number.to_string(),
                ladder: p.ladder.iter().map(|f| f.name().to_owned()).collect(),
                codec: p.codec.codec().name(),
                inputs: [p.live.clone(), p.standby.clone()],
            })
        })
        .collect()
}

/// What the hub thread is started with besides its device.
struct HubSetup {
    kernels: KernelsSet,
    sessions: Vec<HubSession>,
    timing: HubTiming,
    statmux: Option<video::StatmuxSetup>,
    overload: Option<video::OverloadSetup>,
    card: Option<video::CardSetup>,
    h264: Option<video::H264Setup>,
    reload: Option<std::sync::mpsc::Receiver<video::HubReload>>,
    /// The extents the arenas were sized for ([`hub_extents`]).
    extents: crate::memory::ExtentSetup,
}

fn hub<D: crate::surface::SurfaceDevice>(dev: D, setup: HubSetup, clock: &dyn Clock) {
    let _ctx = tracing::info_span!("video").entered();
    let HubSetup {
        kernels,
        sessions,
        timing,
        statmux,
        overload,
        card,
        h264,
        reload,
        extents,
    } = setup;
    let usual = tb_engine::Kernels::usual(&dev);
    let kernels = tb_engine::Kernels {
        xf_blocks: kernels.0.unwrap_or(usual.xf_blocks),
        sad: kernels.1.unwrap_or(usual.sad),
    };
    let mut eng = Engine::with_kernels(dev, video::encoder_options(), 5.0, kernels);
    // The sessions' memory is in extents taken from the driver as they are needed, by the
    // memory thread started here (SPEC §13.4).
    let mem = match crate::memory::Memory::start(&mut eng, extents) {
        Ok(m) => m,
        Err(e) => {
            tracing::error!("video hub: {e}");
            return;
        }
    };
    if let Err(e) = video::run(
        eng, sessions, timing, statmux, overload, card, h264, reload, mem, clock,
    ) {
        tracing::error!("video hub stopped: {e}");
    }
}

/// The card a hub runs on and the digest of its kernels (none on the reference kernels).
type CardOf = Option<(tb_device_gpu::DeviceIdentity, u64)>;

/// What starts the hub once the rest of the plant is made: its setup and its clock.
type HubGo = (HubSetup, Box<dyn Clock>);

/// The video hub's thread, started before the plant's time base: the slow part of a start
/// (the GPU's context, its arenas, the kernel image: a few hundred milliseconds) is done
/// there first, and the thread waits for its setup ([`VideoStart::start`]).
struct VideoStart {
    handle: std::thread::JoinHandle<()>,
    go: std::sync::mpsc::SyncSender<HubGo>,
    /// The card it runs on.
    card: CardOf,
}

/// The picture slots of the hub of `plant`: how many programs may be H.264 at once
/// (`crate::pictures`: address space on a card; the process's memory on the reference
/// device, so fewer there).
fn picture_slots(plant: &Plant) -> usize {
    if plant.video == VideoDevice::Ref {
        crate::pictures::SLOTS_REF
    } else {
        crate::pictures::SLOTS_CARD
    }
}

/// The extents of the hub of `plant` (SPEC §13.4): how many there may be and the host
/// memory each has (`video::extent_setup`).
fn hub_extents(plant: &Plant) -> anyhow::Result<crate::memory::ExtentSetup> {
    let plans: Vec<&crate::config::ProgramPlan> = plant
        .carriers
        .iter()
        .flat_map(|c| c.programs.iter())
        .collect();
    video::extent_setup(&plans, plant.extents, plant.video != VideoDevice::Ref)
        .map_err(|e| anyhow::anyhow!("GPU memory: {e}"))
}

/// The base arenas of the hub of `plant`: the picture conversion's memory `conv` (device and
/// staging bytes) when live pictures are converted on the card, the H.264 programs' pictures,
/// and the host slabs of its extents ([`hub_extents`]).
fn hub_arenas(plant: &Plant, conv: Option<(u64, u64)>) -> anyhow::Result<video::HubArenas> {
    let ext = hub_extents(plant)?;
    let (conv_bytes, stage_bytes) = conv.unwrap_or((0, 0));
    let arenas = video::hub_arena_sizes(&ext, conv_bytes, stage_bytes, picture_slots(plant));
    tracing::info!(
        device = arenas.sizes.device,
        host = arenas.sizes.host,
        host_at_start = arenas.host_head,
        extent_bytes = ext.plan.bytes,
        extents_at_most = ext.cap,
        slab_bytes = ext.slab_len,
        "video arenas (the host arena beyond its head is address space: an extent's slab \
         takes memory when the extent is made)"
    );
    Ok(arenas)
}

/// Starts the video hub's thread and makes its device there (a CUDA context is current on
/// the thread that made it, and the adapter is not `Send`); failure to make it is reported
/// here. The hub runs once [`VideoStart::start`] gives it its setup; dropped instead, the
/// thread ends.
fn open_video(
    plant: &Plant,
    arenas: video::HubArenas,
    (crew, stop): (&Crew, &Arc<AtomicBool>),
) -> anyhow::Result<VideoStart> {
    // (on a card the host arena is a mapping of which the head is page-locked now and the
    // extents' slabs as they are made: `tb_device_gpu::GpuDevice::new_lazy`)
    let (arenas, head) = (arenas.sizes, arenas.host_head);
    fn wait<D: crate::surface::SurfaceDevice>(
        dev: D,
        card: CardOf,
        ready: &std::sync::mpsc::Sender<Result<CardOf, String>>,
        go: &std::sync::mpsc::Receiver<HubGo>,
    ) {
        let _ = ready.send(Ok(card));
        if let Ok((setup, clock)) = go.recv() {
            hub(dev, setup, clock.as_ref());
        }
    }
    let kind = plant.video;
    let (tx, rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::sync_channel::<HubGo>(1);
    let handle = crew.spawn_timely("video-hub".into(), RT_VIDEO, stop, move || match kind {
        VideoDevice::Ref => match tb_device_ref::RefDevice::new(arenas) {
            Ok(d) => wait(Guarded::with_snapshots(d), None, &tx, &go_rx),
            Err(e) => {
                let _ = tx.send(Err(format!("reference device: {e}")));
            }
        },
        VideoDevice::Cuda(gpu) => {
            match CudaDevice::new_lazy(gpu as i32, arenas, &Cuda::IMAGE, head) {
                Ok(d) => {
                    let card = Some((d.identity(), d.image().digest()));
                    wait(guarded(d), card, &tx, &go_rx)
                }
                Err(e) => {
                    let _ = tx.send(Err(format!("CUDA device {gpu}: {e}")));
                }
            }
        }
        VideoDevice::Hip(gpu) => match HipDevice::new_lazy(gpu as i32, arenas, &Hip::IMAGE, head) {
            Ok(d) => {
                let card = Some((d.identity(), d.image().digest()));
                wait(guarded(d), card, &tx, &go_rx)
            }
            Err(e) => {
                let _ = tx.send(Err(format!("HIP device {gpu}: {e}")));
            }
        },
    })?;
    match rx.recv() {
        Ok(Ok(card)) => Ok(VideoStart {
            handle,
            go: go_tx,
            card,
        }),
        Ok(Err(e)) => bail!(e),
        Err(_) => bail!("the video hub thread ended before starting"),
    }
}

impl VideoStart {
    /// Starts the hub on its device with `sessions`, its tick on `clock`.
    #[allow(clippy::too_many_arguments, reason = "the hub thread's whole setup")]
    fn start(
        self,
        plant: &Plant,
        kernels: KernelsSet,
        flex: &[std::sync::Arc<crate::audio::CarrierFlex>],
        sessions: Vec<HubSession>,
        timing: HubTiming,
        card: Option<video::CardSetup>,
        reload: Option<std::sync::mpsc::Receiver<video::HubReload>>,
        clock: Box<dyn Clock>,
    ) -> anyhow::Result<std::thread::JoinHandle<()>> {
        let statmux = plant.statmux.map(|plan| video::StatmuxSetup {
            plan,
            carriers: plant
                .carriers
                .iter()
                .zip(flex)
                .map(|(c, f)| (c.id, c.video_pool_ts, f.clone()))
                .collect(),
            pcr_ms: plant.output.pcr_interval_ms,
        });
        let overload = Some(video::OverloadSetup {
            plan: plant.overload,
            pcr_ms: plant.output.pcr_interval_ms,
        });
        let setup = HubSetup {
            kernels,
            sessions,
            timing,
            statmux,
            overload,
            card,
            h264: h264_setup(plant),
            reload,
            extents: hub_extents(plant)?,
        };
        if self.go.send((setup, clock)).is_err() {
            bail!("the video hub thread ended before starting");
        }
        Ok(self.handle)
    }
}

/// Times the kernels now, before the GPU is set up for the hub and the time base is set, when
/// a start would use a timing (`transform_blocks` or `motion_sums` is `auto`) and the state
/// file has none for this card, driver and build of the kernels: a new build, driver or
/// card (not a new line-up: the formats are not part of the key). That start is two to five
/// seconds longer; the carriers have not begun, so nothing on air is disturbed, and every later start reads the choice
/// from the state file (`kernel_choice`). Without a state file nothing is timed: the choice
/// could not be kept, and every start would pay for it. Whatever goes wrong, the start goes
/// on with the usual kernels.
fn time_kernels_at_start(plant: &Plant) {
    use crate::config::{MotionSums, TransformBlocks};
    if !plant.time_kernels_at_start
        || plant.video == VideoDevice::Ref
        || (plant.transform_blocks != TransformBlocks::Auto
            && plant.motion_sums != MotionSums::Auto)
    {
        return;
    }
    let cfgs = crate::calibration::formats(plant);
    let Some(path) = &plant.state else {
        return;
    };
    if cfgs.is_empty() {
        return;
    }
    let file = tables::StateFile::new(path.clone());
    let key = match crate::calibration::key_of(plant.video, &cfgs) {
        Ok(k) => k,
        Err(e) => {
            tracing::warn!("GPU kernels: not timed at this start: {e}");
            return;
        }
    };
    if crate::calibration::cached(&file, &key).is_some() {
        return;
    }
    tracing::info!(
        card = key.card,
        driver = key.driver,
        kernels = key.kernels,
        "GPU kernels: none timed for this card, driver and kernels; timing them \
         now, before the carriers start"
    );
    if let Err(e) = crate::calibration::time_and_keep(plant.video, &cfgs, Some(&file), unix_now()) {
        tracing::warn!("GPU kernels: not timed at this start: {e}");
    }
}

/// The kernels a setting fixes for the hub: the transform kernel's thread blocks and the form
/// of the motion kernels; `None`: the device's usual one.
type KernelsSet = (Option<u32>, Option<tb_device::kernel::Sad>);

/// The kernels the hub runs (`[tuning.gpu] transform_blocks`, `motion_sums`), and when either
/// is `auto` whether they were timed on this card (`gpu_transform_blocks_timed`). `auto`
/// takes what is kept in the state file for this card, driver and build of the kernels (`crate::calibration`); without it the usual kernels run, and the log says once how
/// to get timed ones. A running server never times on its own: the timing takes seconds of
/// the card, and beside the live encoder it makes the muxes skip slots (SPEC §5.6).
fn kernel_choice(plant: &Plant, card: &CardOf) -> (KernelsSet, Option<bool>) {
    use crate::config::{MotionSums, TransformBlocks};
    let fixed: KernelsSet = (
        match plant.transform_blocks {
            TransformBlocks::Fixed(n) => Some(n),
            _ => None,
        },
        match plant.motion_sums {
            MotionSums::Fixed(s) => Some(s),
            _ => None,
        },
    );
    let (blocks_auto, sums_auto) = (
        plant.transform_blocks == TransformBlocks::Auto,
        plant.motion_sums == MotionSums::Auto,
    );
    if !blocks_auto && !sums_auto {
        return (fixed, None);
    }
    let Some((id, digest)) = card else {
        return (fixed, None);
    };
    let cfgs = crate::calibration::formats(plant);
    if cfgs.is_empty() {
        return (fixed, None);
    }
    let key = crate::calibration::XfKey::new(id, *digest, &cfgs);
    let kept = plant
        .state
        .clone()
        .map(tables::StateFile::new)
        .and_then(|f| crate::calibration::cached(&f, &key));
    match kept {
        Some(k) => {
            let set = (
                if blocks_auto {
                    Some(k.xf_blocks)
                } else {
                    fixed.0
                },
                if sums_auto { Some(k.sad) } else { fixed.1 },
            );
            tracing::info!(
                transform_blocks = k.xf_blocks,
                motion_sums = k.sad.name(),
                card = id.name,
                driver = id.driver_version,
                "GPU kernels: as timed on this card before (state file)"
            );
            (set, Some(true))
        }
        None => {
            tracing::warn!(
                card = id.name,
                driver = id.driver_version,
                kernels = key.kernels,
                "GPU kernels: none timed for this card, driver and kernels; the usual ones \
                 run. To time them, set [state] file, or run `totalblonder --config FILE \
                 --calibrate` with the server stopped"
            );
            (fixed, Some(false))
        }
    }
}

/// Times the kernels on the card of `plant` now, on a thread of its own,
/// and keeps the choice in the state file (`crate::calibration`) for the next start; none if
/// a timing is already running (`busy`). The thread's result says what was found, or why
/// nothing was. Only on request (`POST /api/gpu/calibrate`): beside the live encoder it
/// disturbs the output.
fn calibrate(
    plant: &Plant,
    state: &tables::StateSlot,
    busy: &Arc<AtomicBool>,
) -> Option<std::thread::JoinHandle<Result<String, String>>> {
    use std::sync::atomic::Ordering::Relaxed;
    if busy.swap(true, Relaxed) {
        return None;
    }
    let cfgs = crate::calibration::formats(plant);
    // (the state file of now: a reload may have moved it since the start)
    let (kind, file, busy2) = (
        plant.video,
        state.path().map(tables::StateFile::new),
        busy.clone(),
    );
    let state = state.clone();
    tracing::warn!(
        "GPU kernels: timing on air (POST /api/gpu/calibrate); the output is disturbed for \
         two to four seconds"
    );
    let h = std::thread::Builder::new()
        .name("video-calibrate".into())
        .spawn(move || {
            let r = crate::calibration::time_and_keep(kind, &cfgs, file.as_ref(), unix_now());
            // (a reload moved the state file during the seconds of the timing: the choice
            // follows it)
            state.with(|now| {
                if let (Some(now), Some(was)) = (now, &file)
                    && now.path() != was.path()
                    && let Err(e) = now.adopt(Some(was))
                {
                    tracing::warn!(
                        "GPU kernels: the choice was not kept in the new state file: {e}"
                    );
                }
            });
            busy2.store(false, Relaxed);
            r.map(|line| format!("{CALIBRATE_WARNING}\n{line}\n"))
                .inspect_err(|e| {
                    tracing::warn!("GPU kernels: not timed: {e}");
                })
        });
    match h {
        Ok(h) => Some(h),
        Err(e) => {
            busy.store(false, Relaxed);
            tracing::warn!("GPU kernels: no thread to time them: {e}");
            None
        }
    }
}

/// What `POST /api/gpu/calibrate` answers first, whatever the timing found.
const CALIBRATE_WARNING: &str = "warning: timed on air: the output was disturbed while it ran. \
     To time off the air, stop the server and run `totalblonder --config FILE --calibrate`.";

/// `POST /api/gpu/calibrate`: times the transform kernel's sizes now, on air (it disturbs
/// the output), and keeps the choice for the next start (`crate::calibration`).
fn register_calibrate(
    reg: &mut Registry,
    plant: &Plant,
    state: &tables::StateSlot,
    busy: &Arc<AtomicBool>,
) {
    let (plant, state, busy) = (plant.clone(), state.clone(), busy.clone());
    reg.add_action(
        "/api/gpu/calibrate",
        Arc::new(
            move |_: &crate::control::Call<'_>| match calibrate(&plant, &state, &busy) {
                None => (
                    "409 Conflict",
                    "a timing of the transform kernel is running\n".to_owned(),
                ),
                Some(h) => match h.join() {
                    Ok(Ok(text)) => ("200 OK", text),
                    Ok(Err(e)) => (
                        "500 Internal Server Error",
                        format!("{CALIBRATE_WARNING}\n{e}\n"),
                    ),
                    Err(_) => (
                        "500 Internal Server Error",
                        "the timing's thread panicked\n".to_owned(),
                    ),
                },
            },
        ),
    );
}

/// The pacer timing of an interface whose carriers are all `timed` by the kernel (or not).
fn pacer_timing(timed: bool, lead_ms: u64) -> PacerTiming {
    PacerTiming {
        // Ahead of time where every carrier of the interface is timed by the kernel (the
        // pacer looks): by half the mux's lead at most, so the blocks are there.
        ahead: if timed {
            Duration::from_millis((lead_ms / 2).min(8))
        } else {
            Duration::ZERO
        },
        ..PacerTiming::default()
    }
}

/// Carrier `plan`'s sink and framing: a UDP socket (timed by the kernel where the
/// interface's queue allows), or a file. Its multicast socket, if it has one, is put in
/// `ttls` with its interface, for a reload that changes the interface's TTL.
fn carrier_sink(
    plan: &crate::config::CarrierPlan,
    plant: &Plant,
    ttls: &crate::reload::TtlTargets,
) -> anyhow::Result<(Box<dyn Sink>, Framing)> {
    let iface = plan.interface.and_then(|i| plant.output.interfaces.get(i));
    // A UDP socket: timed by the kernel where the interface's queue allows.
    let udp = |a: &std::net::SocketAddrV4| -> anyhow::Result<Box<dyn Sink>> {
        let mut sink = UdpSink::new(*a, iface.map(|i| i.address), iface.map_or(1, |i| i.ttl))?;
        if let Err(e) = sink.timed_by_the_kernel() {
            tracing::info!(
                carrier = plan.id.get(),
                "the pacer thread sends this carrier's datagrams at their times itself: {e}"
            );
        }
        if let Some(h) = sink.ttl_handle() {
            let mut l = locked(ttls);
            l.retain(|(_, h)| h.get().is_some());
            l.push((plan.interface, h));
        }
        Ok(Box::new(sink))
    };
    Ok(match &plan.destination {
        Destination::Udp(a) => (udp(a)?, Framing::Udp),
        Destination::Rtp(a) => (
            udp(a)?,
            Framing::Rtp {
                ssrc: 0x7462_0000 | u32::from(plan.id.get()),
            },
        ),
        Destination::File(p) => (
            Box::new(FileSink::new(std::fs::File::create(p)?, 0)),
            Framing::Udp,
        ),
    })
}

/// What the real-time run shares with the carriers a reload adds and takes off: the
/// interfaces' pacers (by group: one per interface, and one for carriers on none), and what
/// the stop waits for and logs.
#[derive(Clone, Default)]
struct RtShared {
    pacers: Arc<std::sync::Mutex<Vec<Option<pacer::Joiner>>>>,
    threads: Arc<std::sync::Mutex<Vec<std::thread::JoinHandle<()>>>>,
    mux_threads: Arc<std::sync::Mutex<Vec<std::thread::JoinHandle<Option<CarrierState>>>>>,
    drained: Arc<std::sync::Mutex<Vec<Arc<AtomicBool>>>>,
    tx_stats: Shared<(crate::ids::CarrierId, Arc<pacer::TxStats>, Arc<AtomicBool>)>,
    /// The carriers' multicast sockets, for a reload's new TTL.
    ttls: crate::reload::TtlTargets,
    /// The virtual tuner's taps on the carriers (SPEC §13.6): every carrier has one, so a
    /// reload can turn viewing on; without a viewer a tap costs its mux a look at an empty
    /// queue per pump.
    taps: Option<crate::tuner::Taps>,
    /// What each carrier's self-check found lately, for the watcher's alarm.
    notes: crate::selfcheck::Notes,
}

impl RtShared {
    /// A tap for carrier `id`'s mux thread, while the tuner is on.
    fn tap(&self, id: crate::ids::CarrierId) -> Option<tb_output::tap::Port> {
        self.taps.as_ref().map(|t| t.port(id))
    }
}

impl RtShared {
    /// Forgets what the carriers a reload took off left (their thread has ended, they are
    /// drained, their pacer's counters were logged at their end): the lists hold the running
    /// carriers only, however many come and go.
    fn prune(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        locked(&self.mux_threads).retain(|h| !h.is_finished());
        locked(&self.drained).retain(|d| !d.load(Relaxed));
        locked(&self.tx_stats).retain(|(_, _, own)| !own.load(Relaxed));
    }
}

/// A list the main thread and a reload's carriers share.
type Shared<T> = Arc<std::sync::Mutex<Vec<T>>>;

/// Locks `m`, a poisoned lock taken as it is (what it holds is whole).
fn locked<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Starts a carrier's mux thread in real time: it runs [`carrier::run_realtime`] once `go`
/// is given (it ends at once, having done nothing, if `go` is dropped), and sets `own` when
/// it ends. Its end is a fall only by a panic: a carrier a reload takes off ends by itself.
#[allow(clippy::too_many_arguments, reason = "one mux thread's whole setup")]
fn spawn_mux(
    crew: &Crew,
    c: CarrierState,
    feeder: pacer::Feeder,
    (epoch, stop_out, producers_done): (Instant, &Arc<AtomicBool>, &Arc<AtomicBool>),
    gauges: Box<dyn FnOnce() -> CarrierGauges + Send>,
    (checker, tap): (Option<tb_ts_verify::Checker>, Option<tb_output::tap::Port>),
    (own, drained): (&Arc<AtomicBool>, &Arc<AtomicBool>),
    go: Option<std::sync::mpsc::Receiver<()>>,
    tsid: u16,
) -> std::io::Result<std::thread::JoinHandle<Option<CarrierState>>> {
    let clock = RealClock::new(epoch, stop_out.clone());
    let (pd, dr, o) = (producers_done.clone(), drained.clone(), own.clone());
    let id = c.id;
    crew.spawn_timely(format!("mux-{id}"), RT_MUX, own, move || {
        let started = go.is_none_or(|g| g.recv().is_ok());
        let r = if started {
            let _ctx = tracing::info_span!("carrier", carrier = id.get(), tsid).entered();
            carrier::run_realtime(c, feeder, &clock, gauges(), checker, tap, &pd, &dr)
        } else {
            None
        };
        o.store(true, std::sync::atomic::Ordering::Relaxed);
        r
    })
}

/// Makes the carriers a reload adds in real time (`reload::CarrierFactory`, SPEC §13.4): the
/// mux, its thread (waiting for the start), its socket, and its place on its interface's
/// pacer, or a pacer of its own where its interface has none.
struct RtCarriers {
    crew: Crew,
    stop_out: Arc<AtomicBool>,
    producers_done: Arc<AtomicBool>,
    epoch: Instant,
    unix0: i128,
    shared: RtShared,
    series: crate::control::SeriesGroup,
}

impl crate::reload::CarrierFactory for RtCarriers {
    fn make(
        &mut self,
        plan: &crate::config::CarrierPlan,
        plant: &Plant,
    ) -> Result<crate::reload::MadeCarrier, String> {
        use std::sync::atomic::Ordering::Relaxed;
        let e = |e: anyhow::Error| format!("{e:#}");
        let stc0 = stc0_for(plan.id, self.unix0);
        let empty = empty_carrier(plan).map_err(e)?;
        let (mut c, tx) = carrier_state(&empty, plant, stc0).map_err(e)?;
        let tables = carrier_tables(&empty, plant);
        c.tables = Some(tables.clone());
        let (sink, framing) = carrier_sink(plan, plant, &self.shared.ttls).map_err(e)?;
        // (its first datagram 100 ms from now, or later if its pacer comes to it later than
        // the lead before that (SPEC §4.3): the mux fills its lead before; then its start
        // preamble, SPEC §5.6)
        let now = (self.epoch.elapsed().as_nanos() * 27 / 1000) as u64;
        let start = c
            .mux
            .clock()
            .slot_at_or_after(tb_ts::Stc(stc0 + now + HZ / 10));
        let st = StartTimes::of(plant);
        let streams_from = now + HZ / 10 + plant.output.preamble_ms * (HZ / 1000);
        start_streams(&mut c.mux, plant, stc0, streams_from, st.bound);
        let (feeder, ctx) = pacer::carrier_output(
            *c.mux.clock(),
            framing,
            plant.output.per,
            Duration::from_millis(plant.output.lead_ms),
            sink,
            start,
        );
        let stats = ctx.stats.clone();
        let g = plan.interface.unwrap_or(plant.output.interfaces.len());
        let existing = locked(&self.shared.pacers).get(g).cloned().flatten();
        // its interface's pacer, or one of its own
        let (joiner, new_pacer) = match existing {
            Some(j) if j.ahead() && !ctx.timed() => {
                return Err(
                    "its interface's pacer hands datagrams to the kernel ahead of time \
                     (SO_TXTIME) and this carrier's socket is not timed by the kernel: it \
                     would be sent early (restart)"
                        .into(),
                );
            }
            Some(j) => (j, None),
            None => {
                let (grp, j) =
                    pacer::group(Vec::new(), pacer_timing(ctx.timed(), plant.output.lead_ms));
                let own = Arc::new(AtomicBool::new(false));
                let (s, o, epoch) = (self.stop_out.clone(), own.clone(), self.epoch);
                let h = self
                    .crew
                    .spawn_timely(format!("pacer-{g}"), RT_PACER, &own, move || {
                        let _ctx = tracing::info_span!("pacer", pacer = g).entered();
                        grp.run(epoch, &s);
                        o.store(true, Relaxed);
                    })
                    .map_err(|e| e.to_string())?;
                (j, Some(h))
            }
        };
        let checker = plant.output.self_check.then(|| {
            carrier::self_checker(plan.rate.bps(), plan.lineup.tsid(), StartTimes::of(plant))
        });
        let (own, drained) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let (go_tx, go_rx) = std::sync::mpsc::sync_channel::<()>(1);
        // (its start line too, from the process's start as a carrier of the start's: SPEC §5.6)
        let epoch_ms = self
            .epoch
            .saturating_duration_since(PROCESS_START.get().copied().unwrap_or(self.epoch))
            .as_secs_f64()
            * 1e3;
        let gauges = {
            let (series, empty, stats) = (self.series.clone(), empty.clone(), stats.clone());
            let notes = self.shared.notes.clone();
            Box::new(move || {
                let mut g = CarrierGauges::register_in(&series, &empty);
                g.tx = Some(stats);
                g.notes = Some(notes);
                let mut reg = Registry::default();
                g.start = Some(carrier::StartLine::register(&mut reg, &empty, epoch_ms));
                series.add(reg.series());
                g
            })
        };
        let link = crate::reload::CarrierLink {
            id: plan.id,
            stc0,
            tx: tx.clone(),
            tables: tables.clone(),
            flex: plant
                .statmux
                .is_some()
                .then(|| Arc::new(crate::audio::CarrierFlex::new(Vec::new()))),
            streams_from,
        };
        let mux = spawn_mux(
            &self.crew,
            c,
            feeder,
            (self.epoch, &self.stop_out, &self.producers_done),
            gauges,
            (checker, self.shared.tap(plan.id)),
            (&own, &drained),
            Some(go_rx),
            plan.lineup.tsid(),
        )
        .map_err(|e| e.to_string())?;
        let shared = self.shared.clone();
        let id = plan.id;
        let own2 = own.clone();
        Ok(crate::reload::MadeCarrier {
            table: TableTarget {
                id: plan.id,
                lineup: plan.lineup.clone(),
                tx,
                services: plan.programs.iter().map(|p| p.service.clone()).collect(),
                tables,
            },
            link,
            pool_ts: added_pool_ts(plan),
            done: own,
            start: Box::new(move || {
                let _ = go_tx.send(());
                if joiner.join(ctx).is_err() {
                    tracing::error!(carrier = id.get(), "its pacer has ended: it is not sent");
                }
                if let Some(h) = new_pacer {
                    if let Some(slot) = locked(&shared.pacers).get_mut(g) {
                        *slot = Some(joiner);
                    }
                    locked(&shared.threads).push(h);
                }
                shared.prune();
                locked(&shared.mux_threads).push(mux);
                locked(&shared.drained).push(drained);
                locked(&shared.tx_stats).push((id, stats, own2));
                tracing::info!(carrier = id.get(), "carrier added: its stream starts");
            }),
        })
    }
}

/// Makes the carriers a reload adds offline (`reload::CarrierFactory`): the mux, which the
/// offline loop takes at its start, with its file.
struct OffCarriers {
    unix0: i128,
    arrivals: Shared<(CarrierState, Arc<AtomicBool>)>,
    /// The stream time the offline loop has reached.
    now: Arc<std::sync::atomic::AtomicU64>,
}

impl crate::reload::CarrierFactory for OffCarriers {
    fn make(
        &mut self,
        plan: &crate::config::CarrierPlan,
        plant: &Plant,
    ) -> Result<crate::reload::MadeCarrier, String> {
        let e = |e: anyhow::Error| format!("{e:#}");
        let stc0 = stc0_for(plan.id, self.unix0);
        let empty = empty_carrier(plan).map_err(e)?;
        let (mut c, tx) = carrier_state(&empty, plant, stc0).map_err(e)?;
        let tables = carrier_tables(&empty, plant);
        c.tables = Some(tables.clone());
        // (it starts where the offline loop is when it arrives; then its start preamble)
        let st = StartTimes::of(plant);
        let streams_from = self.now.load(std::sync::atomic::Ordering::Relaxed)
            + plant.output.preamble_ms * (HZ / 1000);
        start_streams(&mut c.mux, plant, stc0, streams_from, st.bound);
        let done = Arc::new(AtomicBool::new(false));
        let arrivals = self.arrivals.clone();
        let d = done.clone();
        Ok(crate::reload::MadeCarrier {
            link: crate::reload::CarrierLink {
                id: plan.id,
                stc0,
                tx: tx.clone(),
                tables: tables.clone(),
                flex: plant
                    .statmux
                    .is_some()
                    .then(|| Arc::new(crate::audio::CarrierFlex::new(Vec::new()))),
                streams_from,
            },
            table: TableTarget {
                id: plan.id,
                lineup: plan.lineup.clone(),
                tx,
                services: plan.programs.iter().map(|p| p.service.clone()).collect(),
                tables,
            },
            pool_ts: added_pool_ts(plan),
            done,
            start: Box::new(move || locked(&arrivals).push((c, d))),
        })
    }
}

/// Where the running configuration came from, for reloads (SPEC §13.4).
#[derive(Debug, Clone, Default)]
pub struct Reloads {
    /// The file (`--config`): read again on `SIGHUP` or `POST /api/reload` (real time).
    pub path: Option<PathBuf>,
    /// The text the plan was loaded from.
    pub text: String,
    /// Offline: reloads at stream times, each from its file (`--reload-at SECONDS FILE`).
    pub at: Vec<(Duration, PathBuf)>,
    /// The host the plan was loaded for (`None`: this one, `config::Host::from_env`, read
    /// again at each reload, so a host that changed is a change of the plan; its cores are
    /// the count at the start, `reload::Reloader::start_cpus`).
    pub host: Option<crate::config::Host>,
    /// Each reload's report is added here as well (tests): the report of the call, and for
    /// a reload of several steps the report of its end.
    pub reports: Option<Arc<std::sync::Mutex<Vec<crate::reload::Report>>>>,
    /// Offline: each reload is planned first (`Reloader::dry_run`), its report added to
    /// `reports` before the reload's (tests).
    pub dry_first: bool,
    /// The experiment's file (`--experiment FILE`, GUIDE §13): read again at each reload.
    pub experiment: Option<PathBuf>,
}

/// The control API's token, read from `[control] token_file` or made there
/// (`crate::token::load_or_make`), with the file's path; the path is logged. `Err`: the
/// server does not start (no file named and no directory to put one in, or a file that
/// holds no token).
fn api_auth(plant: &Plant) -> anyhow::Result<crate::control::Auth> {
    let Some(file) = plant.token_file.clone() else {
        anyhow::bail!(
            "[control] token_file: none given, and neither $XDG_CONFIG_HOME nor $HOME says \
             where the control API's token is kept by default: name a file"
        );
    };
    let made = !file.exists();
    let token = crate::token::load_or_make(&file).map_err(|e| anyhow::anyhow!(e))?;
    tracing::info!(
        file = %file.display(),
        "control API: {}",
        if made {
            "a new token was made in its token file"
        } else {
            "the token is the token file's"
        }
    );
    Ok(crate::control::Auth { token, file })
}

/// What the main thread's reload hands the control API: a request, answered with the report.
type ReloadRequest = (std::sync::mpsc::SyncSender<crate::reload::Report>, bool);

/// What the main thread hands the control API for a write of the lineup (SPEC §13.5.3).
type LineupRequest = (
    std::sync::mpsc::SyncSender<crate::lineup::Answer>,
    crate::lineup::Request,
);

/// Every program's importance as its decoder threads read it, by service id.
fn priorities(plant: &Plant) -> std::collections::HashMap<String, crate::decode::Priority> {
    plant
        .carriers
        .iter()
        .flat_map(|c| &c.programs)
        .map(|p| (p.service.clone(), crate::decode::Priority::new(p.priority)))
        .collect()
}

/// The schedule file's reader for a path and the rating systems, with the HLS inputs' guide
/// feeds (real time) and the plant's services (`tables::MakeSchedule`).
fn make_schedule(
    feeds: Option<crate::schedule::Feeds>,
    services: Vec<String>,
) -> tables::MakeSchedule {
    Box::new(move |path, ratings, has_hls| match path {
        Some(p) => {
            let s = crate::schedule::ScheduleFile::with_ratings(p, ratings.to_vec());
            let s = match &feeds {
                Some(f) => s.with_feeds(f.clone()),
                None => s,
            };
            Some(s.with_services(services.clone()))
        }
        None if has_hls => feeds.clone().map(crate::schedule::ScheduleFile::feeds_only),
        None => None,
    })
}

/// The control API's pause of the modulator's supervisor: `POST /api/modulator/pause
/// ?minutes=N` (30 when not given, at most a day), `POST /api/modulator/resume`, a gauge
/// `device_paused` and `/healthz` degraded while it is paused.
fn register_device_pause(
    reg: &mut Registry,
    pause: &crate::device::DevicePause,
    supervision: &crate::device::Supervision,
) {
    /// The answer while no supervisor is configured (a reload may configure one).
    fn off() -> (&'static str, String) {
        (
            "404 Not Found",
            "the modulator's supervisor is off ([modulator] enabled = false)\n".to_owned(),
        )
    }
    let (p, sup) = (pause.clone(), supervision.clone());
    reg.add_action(
        "/api/modulator/pause",
        Arc::new(move |call: &crate::control::Call<'_>| {
            if !sup.is_on() {
                return off();
            }
            let minutes = call
                .query
                .split('&')
                .find_map(|kv| kv.strip_prefix("minutes="))
                .map_or(Ok(30), str::parse::<u64>);
            match minutes {
                Ok(m) if (1..=1440).contains(&m) => {
                    p.pause_for(Duration::from_secs(m * 60));
                    tracing::warn!(minutes = m, "control: the modulator's supervisor paused");
                    ("200 OK", format!("paused for {m} minutes\n"))
                }
                _ => (
                    "400 Bad Request",
                    "minutes=N, 1 to 1440 (30 when not given)\n".to_owned(),
                ),
            }
        }),
    );
    let (p, sup) = (pause.clone(), supervision.clone());
    reg.add_action(
        "/api/modulator/resume",
        Arc::new(move |_: &crate::control::Call<'_>| {
            if !sup.is_on() {
                return off();
            }
            p.resume();
            tracing::info!("control: the modulator's supervisor resumed");
            ("200 OK", "resumed\n".to_owned())
        }),
    );
    let (p, sup) = (pause.clone(), supervision.clone());
    reg.add_health(Arc::new(move || {
        p.until().filter(|_| sup.is_on()).map(|u| {
            format!(
                "the modulator's supervisor is paused for {} s more",
                u.saturating_duration_since(Instant::now()).as_secs()
            )
        })
    }));
    // Halted writes (SPEC §10.2 guard 5): their own resume, not the pause's. A pause ends by
    // itself and is asked for to work at the box; a halt means the box did not take a
    // write, and ends only when a person who has read why asks.
    let sup = supervision.clone();
    reg.add_action(
        "/api/modulator/writes/resume",
        Arc::new(move |_: &crate::control::Call<'_>| {
            if !sup.is_on() {
                return off();
            }
            let w = sup.writes();
            match w.halted() {
                Some(h) if w.resume() => {
                    tracing::warn!(halt = %h, "control: the modulator's writes resumed");
                    (
                        "200 OK",
                        format!("resumed (halted: {})\n", crate::device::view::halt_text(&h)),
                    )
                }
                _ => (
                    "200 OK",
                    "the writes are not halted: nothing to resume\n".to_owned(),
                ),
            }
        }),
    );
    let sup = supervision.clone();
    reg.add_health(Arc::new(move || {
        let h = sup.writes().halted().filter(|_| sup.is_on())?;
        Some(format!(
            "the modulator's writes are halted: {}",
            crate::device::view::halt_text(&h)
        ))
    }));
    let sup = supervision.clone();
    reg.add_doc(
        "modulator_writes",
        Arc::new(move || {
            let w = sup.writes();
            serde_json::json!({
                "halted": w.halted().filter(|_| sup.is_on()),
                "resume_asked": w.resume_asked(),
            })
        }),
    );
}

/// The Unix time now, seconds.
fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// The process's `SIGHUP` flag (SPEC §13.4): set by the signal, taken by the main thread's
/// reload. The handler is installed by the first call, which `main` makes before anything
/// else: the default action of `SIGHUP` ends the process, so a signal that came during the
/// start (reading the file, telemetry, the GPU) would kill a server that was asked to reload.
/// Later calls return the same flag.
pub fn sighup() -> Arc<AtomicBool> {
    static HUP: std::sync::OnceLock<Arc<AtomicBool>> = std::sync::OnceLock::new();
    HUP.get_or_init(|| {
        let hup = Arc::new(AtomicBool::new(false));
        if let Err(e) = signal_hook::flag::register(signal_hook::consts::SIGHUP, hup.clone()) {
            // (nothing logs yet when main makes the first call)
            #[allow(clippy::print_stderr, reason = "before the log exists")]
            {
                eprintln!("totalblonder: SIGHUP not handled (no reload by signal): {e}");
            }
        }
        hup
    })
    .clone()
}

/// Runs the plant, without reloads.
pub fn run(plant: Plant, mode: Mode, tel: &tb_telemetry::Telemetry) -> anyhow::Result<()> {
    run_with(plant, mode, Reloads::default(), tel)
}

/// Runs the plant; `reloads` says where its configuration came from, for reloads.
pub fn run_with(
    plant: Plant,
    mode: Mode,
    reloads: Reloads,
    tel: &tb_telemetry::Telemetry,
) -> anyhow::Result<()> {
    let StartTimes {
        delay,
        out_start,
        p0,
        audio_p0,
        ..
    } = StartTimes::of(&plant);
    if let Some(e) = &plant.experiment {
        tracing::warn!(
            services = ?e.services,
            switch_every_s = e.switch_every.map(|t| t as f64 / HZ as f64),
            pass_block = ?e.pass_block.map(|(a, b)| (a as f64 / HZ as f64, b as f64 / HZ as f64)),
            switch_gap = ?e.gap,
            switch_min_lead_ms = e.min_lead / (HZ / 1000),
            switch_end_code = e.end_code,
            switch_keep_mux_rate = e.keep_mux_rate,
            switch_keep_buffer_delay = e.keep_buffer_delay,
            switch_fill = if e.fill_repeats { "repeats" } else { "none" },
            switch_gop_timecode = if e.continue_timecode { "continue" } else { "restart" },
            video_pause = ?e.pause.map(|(a, b)| (a as f64 / HZ as f64, b / (HZ / 1000))),
            video_pause_fill = if e.pause_fill { "repeats" } else { "none" },
            video_pause_key_ms = e.pause_key.map(|k| k / (HZ / 1000)),
            switch_overlap_ms = e.overlap.map(|o| o / (HZ / 1000)),
            dry_guard = e.dry_guard(),
            "an experiment is set (--experiment): EXPERIMENTAL SETTINGS, NOT FOR PRODUCTION"
        );
    }
    for w in &plant.warnings {
        tracing::warn!("configuration: {w}");
    }
    // Source ids: none may be one that served another service before (it keys receivers'
    // guides). Without a state file nothing is kept, and that is said loudly.
    match plant.state.clone().map(tables::StateFile::new) {
        Some(f) => f
            .claim_source_ids(&source_ids(&plant))
            .map_err(|e| anyhow::anyhow!(e))?,
        None => tracing::warn!(
            "no state file ([state] file, or systemd's StateDirectory=): table versions and \
             source ids are not kept across restarts"
        ),
    }
    match mode {
        Mode::Offline {
            duration,
            dir,
            unix0: fixed,
            synthetic_inputs,
        } => {
            // The run's start in Unix time: now, or `TB_OFFLINE_UNIX0` (seconds) for a run
            // that gives the same files byte for byte (the STC offsets and the STT follow it).
            let unix0 = match fixed.map(Ok).or_else(|| {
                std::env::var("TB_OFFLINE_UNIX0")
                    .ok()
                    .map(|s| s.parse::<i64>())
            }) {
                Some(Ok(s)) => i128::from(s) * 1_000_000_000,
                Some(Err(_)) => bail!("TB_OFFLINE_UNIX0: seconds since 1970"),
                None => std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos() as i128),
            };
            let vclock = VirtualClock::new(unix0);
            let mut built = build_carriers(&plant, unix0)?;
            if !synthetic_inputs
                && plant
                    .carriers
                    .iter()
                    .any(|c| c.programs.iter().any(|p| p.live.is_some()))
            {
                tracing::warn!(
                    "offline: live inputs are not opened; their programs show the slate"
                );
            }
            let mut offline_reg = Registry::default();
            let book = crate::pass::PassBook::new(
                crate::pass::PassBoard::default(),
                Some(offline_reg.handle()),
            );
            let (mut nolive, ends) = live_ends(
                &plant,
                p0,
                delay,
                (&mut offline_reg, &book, &priorities(&plant)),
            );
            let wiring = audio_wiring(&nolive);
            let inputs = if synthetic_inputs {
                let mut set = crate::inputs::InputSet::new(
                    crate::inputs::Backend::Synthetic(vclock.clone()),
                    Arc::new(AtomicBool::new(false)),
                    (
                        delay,
                        p0,
                        plant
                            .input_clock_locked
                            .then_some(crate::inputs::LOCK_PERIOD),
                    ),
                    plant.passthrough.clone(),
                    ends,
                    crate::control::SeriesGroup::default(),
                );
                set.apply(&plant)?;
                Some(Arc::new(std::sync::Mutex::new(set)))
            } else {
                None
            };
            let sessions = hub_sessions(&plant, &built, &mut nolive, p0, delay);
            let vworker = vclock.register();
            let tworker = vclock.register();
            let aworker = vclock.register();
            let tracks = audio_tracks(&plant, &built, audio_p0, &mut nolive)?;
            let end = duration.as_nanos() as u64 * 27 / 1000;
            let (audio_reload_tx, audio_reload_rx) = std::sync::mpsc::channel();
            let audio = std::thread::spawn(move || {
                crate::audio::run(
                    tracks,
                    (audio_p0, delay, Some(end)),
                    &aworker,
                    Some(audio_reload_rx),
                    None,
                )
            });
            let (hub_tx, hub_rx) = std::sync::mpsc::sync_channel(8);
            // (synthetic inputs' pictures in host memory: the conversion path)
            let card = synthetic_inputs.then(|| {
                let programs = plant.carriers.iter().map(|c| c.programs.len()).sum();
                video::CardSetup {
                    regions: crate::surface::Regions::new(),
                    decoders: 0,
                    region_bytes: 0,
                    worker_bytes: 0,
                    state: tables::StateSlot::default(),
                    conv_bytes: crate::devconv::device_bytes(programs),
                    stage_bytes: crate::devconv::STAGE_BYTES,
                    keep: false,
                    stats: crate::devconv::ConvStats::default(),
                }
            });
            let arenas = hub_arenas(&plant, card.as_ref().map(|c| (c.conv_bytes, c.stage_bytes)))?;
            // An offline hub ends by itself at `end`: that is not a fall.
            let video = open_video(
                &plant,
                arenas,
                (&Crew::default(), &Arc::new(AtomicBool::new(true))),
            )?
            .start(
                &plant,
                // (an offline run is not timed: its device is not a card on the clock)
                kernel_choice(&plant, &None).0,
                &built.flex,
                sessions,
                HubTiming {
                    p0,
                    delay,
                    epoch: None,
                    end: Some(end),
                    stats: video::HubStats::default(),
                },
                card,
                Some(hub_rx),
                Box::new(vworker),
            )?;
            let targets: Vec<TableTarget> = plant
                .carriers
                .iter()
                .zip(built.senders.iter().zip(&built.tables))
                .map(|(c, (tx, tables))| TableTarget {
                    id: c.id,
                    lineup: c.lineup.clone(),
                    tx: tx.clone(),
                    services: c.programs.iter().map(|p| p.service.clone()).collect(),
                    tables: tables.clone(),
                })
                .collect();
            let mailbox = tables::TablesMailbox::default();
            let table_joins = tables::TableJoins::default();
            let setup = tables::TablesSetup {
                guide: plant.guide,
                ratings: plant.ratings.clone(),
                schedule: plant.schedule.clone(),
                hls: false,
                leap: plant.leap,
                dst: plant.dst,
                period: 10 * HZ,
                file: tables::StateSlot::new(plant.state.clone()),
                make_schedule: make_schedule(
                    None,
                    source_ids(&plant).into_iter().map(|(_, s)| s).collect(),
                ),
                reload: Some(mailbox.clone()),
                joins: Some(table_joins.clone()),
                published: None,
            };
            let tables = std::thread::spawn(move || tables::run(targets, setup, &tworker));
            // Each carrier's end flag (a reload takes it off), and the carriers a reload adds.
            let flags: Vec<Arc<AtomicBool>> = plant
                .carriers
                .iter()
                .map(|_| Arc::new(AtomicBool::new(false)))
                .collect();
            let arrivals = Arc::new(std::sync::Mutex::new(Vec::new()));
            let off_now = Arc::new(std::sync::atomic::AtomicU64::new(0));
            // Reloads at stream times (`--reload-at`), in order.
            let mut due: Vec<(u64, PathBuf)> = reloads
                .at
                .iter()
                .map(|(d, p)| (d.as_nanos() as u64 * 27 / 1000, p.clone()))
                .collect();
            due.sort_by_key(|(t, _)| *t);
            due.reverse();
            let mut reloader = crate::reload::Reloader::new(
                reloads.text.clone(),
                plant.clone(),
                crate::reload::Targets {
                    ttl: None,
                    hub: Some(hub_tx),
                    tables: mailbox,
                    priorities: priorities(&plant),
                    running: Arc::new(std::sync::Mutex::new(plant.clone())),
                    carriers: plant
                        .carriers
                        .iter()
                        .map(|c| c.id)
                        .zip(built.tables.iter().cloned())
                        .collect(),
                    audio: Some(audio_targets(&plant, &built, audio_reload_tx, wiring)),
                    inputs: inputs.clone(),
                    factory: Some(Box::new(factory(
                        &plant,
                        &built,
                        (p0, delay),
                        None,
                        book.clone(),
                        None,
                    ))),
                    services: None,
                    device: None,
                    carrier_factory: Some(Box::new(OffCarriers {
                        unix0,
                        arrivals: arrivals.clone(),
                        now: off_now.clone(),
                    })),
                    table_joins: Some(table_joins),
                    ended: plant
                        .carriers
                        .iter()
                        .map(|c| c.id)
                        .zip(flags.clone())
                        .collect(),
                },
                crate::reload::ReloadStats::default(),
                crate::reload::SharedStatus::default(),
                vclock.unix_nanos_at(0).div_euclid(1_000_000_000) as i64,
            );
            reloader.host = reloads.host.clone();
            reloader.experiment = reloads.experiment.clone();
            std::fs::create_dir_all(&dir)?;
            // every carrier with its file, its end flag, and whether a reload added it (it
            // starts where it arrived)
            let mut live: Vec<(CarrierState, FileSink, Arc<AtomicBool>, bool)> = Vec::new();
            for (c, done) in std::mem::take(&mut built.carriers).into_iter().zip(flags) {
                let f = std::fs::File::create(dir.join(format!("carrier-{}.ts", c.id)))?;
                live.push((c, FileSink::new(f, 0), done, false));
            }
            // Every access unit is presented before `end`; the last ones are delivered by their
            // decoding times, so the file ends a little after.
            let stop_at = end + HZ / 10;
            let step = HZ / 1000;
            let mut t = 0;
            let started = Instant::now();
            while t < stop_at {
                t += step;
                if !vclock.advance_to(t) {
                    break;
                }
                off_now.store(t, std::sync::atomic::Ordering::Relaxed);
                while due.last().is_some_and(|(at, _)| *at <= t) {
                    if let Some((_, path)) = due.pop() {
                        let unix = vclock.unix_nanos_at(t).div_euclid(1_000_000_000) as i64;
                        if reloads.dry_first
                            && let Some(v) = &reloads.reports
                        {
                            let r = reloader.dry_run(&path, unix);
                            v.lock().unwrap_or_else(|e| e.into_inner()).push(r);
                        }
                        let r = reloader.reload(&path, unix);
                        tracing::info!(at_ms = t / 27_000, "{}", r.text());
                        if let Some(v) = &reloads.reports {
                            v.lock().unwrap_or_else(|e| e.into_inner()).push(r);
                        }
                    }
                }
                // (a reload of several steps, or one that waits: its next step when it may)
                if reloader.in_flight() && t % (HZ / 10) < step {
                    let unix = vclock.unix_nanos_at(t).div_euclid(1_000_000_000) as i64;
                    if let Some(r) = reloader.poll(unix) {
                        tracing::info!(at_ms = t / 27_000, "{}", r.text());
                        if let Some(v) = &reloads.reports {
                            v.lock().unwrap_or_else(|e| e.into_inner()).push(r);
                        }
                    }
                }
                // (carriers a reload added: from now, into their own files)
                for (mut c, done) in std::mem::take(&mut *locked(&arrivals)) {
                    // (a carrier that comes back: the file of its stream before is kept,
                    // as `carrier-N-before-K.ts`)
                    let path = dir.join(format!("carrier-{}.ts", c.id));
                    if path.exists() {
                        let k = (1..)
                            .find(|k| !dir.join(format!("carrier-{}-before-{k}.ts", c.id)).exists())
                            .unwrap_or(1);
                        std::fs::rename(
                            &path,
                            dir.join(format!("carrier-{}-before-{k}.ts", c.id)),
                        )?;
                    }
                    let f = std::fs::File::create(path)?;
                    let n = c.mux.clock().slot_at_or_after(tb_ts::Stc(c.stc0 + t));
                    c.mux.start_at(n);
                    live.push((c, FileSink::new(f, 0), done, true));
                }
                for (c, f, _, added) in live.iter_mut() {
                    if c.mux.stats().slots == 0 && !*added {
                        let n = c
                            .mux
                            .clock()
                            .slot_at_or_after(tb_ts::Stc(c.stc0 + out_start));
                        c.mux.start_at(n);
                    }
                    c.drain();
                    c.wall(t, vclock.unix_nanos_at(t));
                    let mut err = None;
                    c.produce_until(t, &mut |p| {
                        if let Err(e) = f.send(&p.0) {
                            err = Some(e);
                        }
                    });
                    carrier::log_switches(c, &|t| vclock.unix_nanos_at(t));
                    if let Some(e) = err {
                        bail!("writing carrier {}: {e}", c.id);
                    }
                }
                // (carriers a reload took off whose programs have gone: their files end)
                let mut k = 0;
                while k < live.len() {
                    if live[k].0.finished(t) {
                        let (c, mut f, done, _) = live.remove(k);
                        f.flush()?;
                        carrier::log_stats(&c);
                        done.store(true, std::sync::atomic::Ordering::Relaxed);
                        tracing::info!(carrier = c.id.get(), "carrier taken off: its file ends");
                    } else {
                        k += 1;
                    }
                }
                if t % HZ < step {
                    tracing::info!(
                        "offline: {} s of stream in {:.1} s",
                        t / HZ,
                        started.elapsed().as_secs_f64()
                    );
                }
            }
            vclock.stop();
            if let Some(i) = &inputs {
                i.lock().unwrap_or_else(|e| e.into_inner()).shutdown();
            }
            for (_, f, _, _) in &mut live {
                f.flush()?;
            }
            let _ = video.join();
            let _ = tables.join();
            let _ = audio.join();
            for (c, _, _, _) in &live {
                carrier::log_stats(c);
            }
            Ok(())
        }
        Mode::Realtime { duration } => {
            // SIGHUP reloads the configuration file (SPEC §13.4), as `POST /api/reload` does:
            // both are carried out by this thread once everything runs, one at a time. Taken
            // first, so a SIGHUP during the start (whose default would end the process) waits.
            let hup = sighup();
            // A configured supervisor that cannot start stops the start: its credentials and
            // the modulator's address, before anything else is started.
            // (what the supervisor's thread runs; a reload replaces it whole, SPEC §13.4)
            let supervision = crate::device::Supervision::new(match &plant.device {
                Some(d) => Some(supervisor_job(d)?),
                None => None,
            });
            // The control API's token (SPEC §13.1): read, or made, before anything is
            // started; a file that is there and holds no token stops the start. Its path is
            // logged, never the token.
            let auth = api_auth(&plant)?;
            let stop = Arc::new(AtomicBool::new(false));
            // Every thread below is started through the crew: none ends unnoticed.
            let crew = Crew::default();
            // The slow part of a start first, before the time base is set: the GPU's
            // context, its arenas and the kernel image (SPEC §5.6).
            let link = CardLink::of(&plant);
            time_kernels_at_start(&plant);
            let video_start = open_video(
                &plant,
                hub_arenas(&plant, Some(link.conv()))?,
                (&crew, &stop),
            )?;
            let (kernels, timed) = kernel_choice(&plant, &video_start.card);
            // (and the decoder workers, each with its device open)
            let ahead = decoders_ahead(&plant, link.decoders)?;
            // The time base: the carriers' first datagrams go at the epoch (their tables and
            // PCR, SPEC §5.6), as soon as everything below is made (a few milliseconds).
            let epoch = Instant::now() + EPOCH_LEAD;
            let unix0 = RealClock::new(epoch, stop.clone()).unix_nanos_at(0);
            let built = build_carriers(&plant, unix0)?;
            let mut reg = Registry::default();
            // The state file as its users reach it: a reload moves it (SPEC §13.4).
            let state = tables::StateSlot::new(plant.state.clone());
            // 1 when table versions and source ids are kept across restarts ([state])
            reg.add("state_persisted", vec![], {
                let s = state.clone();
                Value::Probe(Arc::new(move || u64::from(s.path().is_some())))
            });
            // an experiment is never for production: a gauge and /healthz say it is set
            let board = crate::pass::PassBoard::default();
            let book = crate::pass::PassBook::new(board.clone(), Some(reg.handle()));
            // The plan that runs and its reloads' status (SPEC §13.4): `GET /api/config`,
            // `/healthz`, the metrics.
            let running = Arc::new(std::sync::Mutex::new(plant.clone()));
            // (the virtual tuner lists the programs of the plan that runs, and the watcher
            // watches it)
            let on_air = running.clone();
            let watched = running.clone();
            // The operator's alarms and event log, and the live document (SPEC §13.7)
            let operator = crate::alarms::Operator::default();
            let live_doc = crate::watch::Live::default();
            reg.set_operator(operator.clone());
            reg.set_live(live_doc.clone());
            // The web UI's files (SPEC §13.8)
            reg.set_ui(plant.ui_dir.clone());
            // An experiment is never for production: a gauge and /healthz say it is set, as
            // the plan that runs has it (a reload may start, change or end it)
            reg.add("experiment_active", vec![], {
                let p = running.clone();
                Value::Probe(Arc::new(move || u64::from(locked(&p).experiment.is_some())))
            });
            reg.add_health({
                let p = running.clone();
                Arc::new(move || {
                    locked(&p).experiment.as_ref().map(|e| {
                        format!(
                            "an experiment is set for {} (not for production)",
                            e.services.join(", ")
                        )
                    })
                })
            });
            let reload_stats = crate::reload::ReloadStats::default();
            reload_stats.register(&mut reg);
            // The guide the tables were last built from, as XMLTV (`GET /guide.xml`).
            let guide_slot = crate::guide::GuideSlot::default();
            let guide_page: crate::control::Page = {
                let slot = guide_slot.clone();
                Arc::new(move || {
                    let g = slot.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
                    Some(crate::xmltv::document(&g))
                })
            };
            reg.add_page("/guide.xml", crate::xmltv::CONTENT_TYPE, guide_page);
            reg.set_auth(auth);
            let status = crate::reload::SharedStatus::default();
            reg.set_config({
                let (p, st) = (running.clone(), status.clone());
                Arc::new(move || {
                    let mut doc =
                        crate::config::explain::json(&p.lock().unwrap_or_else(|e| e.into_inner()));
                    if let Some(o) = doc.as_object_mut() {
                        o.insert(
                            "reload".into(),
                            st.lock().unwrap_or_else(|e| e.into_inner()).json(),
                        );
                    }
                    doc
                })
            });
            let prio = priorities(&plant);
            reg.add_doc("passthrough", {
                let b = board.clone();
                Arc::new(move || b.json())
            });
            let feeds = crate::schedule::Feeds::default();
            let (mut live, ends) = live_ends(&plant, p0, delay, (&mut reg, &book, &prio));
            let inputs = start_live(
                &plant,
                &feeds,
                p0,
                delay,
                epoch,
                (&crew, &stop),
                &mut reg,
                ends,
                (&link, ahead),
            )?;
            let inputs = Arc::new(std::sync::Mutex::new(inputs));
            let sources = register_source_control(&plant, &live, &mut reg);
            let mut sessions = hub_sessions(&plant, &built, &mut live, p0, delay);
            // (each program's series go with it when a reload takes it off, SPEC §13.4)
            let handle = reg.handle();
            for s in sessions.iter_mut() {
                let series = session_series(s);
                let mut values: Vec<Value> = series.iter().map(|x| x.value.clone()).collect();
                if let Some(l) = live.get(&s.plan.id) {
                    values.extend(l.series.iter().cloned());
                }
                for x in series {
                    reg.add(x.name, x.labels, x.value);
                }
                let (g, book, id) = (handle.clone(), book.clone(), s.plan.id);
                let (src, service) = (sources.clone(), s.plan.service.clone());
                s.on_gone = Some(Box::new(move || {
                    g.retire_values(&values);
                    book.forget(id);
                    src.forget(&service);
                }));
            }
            let mut hub_stats = video::HubStats::default();
            hub_stats.register(&mut reg);
            hub_stats.ready = inputs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .ready()
                .cloned();
            let decoder_ready = hub_stats.ready.clone();
            if plant.statmux.is_some() {
                let ids: Vec<crate::ids::CarrierId> = plant.carriers.iter().map(|c| c.id).collect();
                hub_stats.register_statmux(&mut reg, &ids);
            }
            // The pictures of live inputs: the hub's conversion path, and for those that stay
            // on the card the regions it exports, one per decoder thread (the threads wait
            // for the hub's answer either way).
            let card = Some(link).map(|link| {
                let stats = crate::devconv::ConvStats::default();
                stats.register(&mut reg);
                let (conv_bytes, stage_bytes) = link.conv();
                video::CardSetup {
                    regions: link.regions,
                    decoders: link.decoders,
                    region_bytes: plant.card.map_or(0, |c| c.region_bytes),
                    worker_bytes: crate::surface::worker_device_bytes(plant.inputs_per_worker),
                    state: state.clone(),
                    conv_bytes,
                    stage_bytes,
                    keep: plant.card.is_some(),
                    stats,
                }
            });
            let wiring = audio_wiring(&live);
            let tracks = audio_tracks(&plant, &built, audio_p0, &mut live)?;
            // (the tracks' series come and go with reloads: a group the audio thread changes)
            let audio_series = crate::control::SeriesGroup::default();
            for t in &tracks {
                audio_series.add(t.series());
            }
            reg.add_group(audio_series.clone());
            let (audio_reload_tx, audio_reload_rx) = std::sync::mpsc::channel();
            let aclock = RealClock::new(epoch, stop.clone());
            let audio = crew.spawn_timely("audio".into(), RT_AUDIO, &stop, move || {
                let _ctx = tracing::info_span!("audio").entered();
                crate::audio::run(
                    tracks,
                    (audio_p0, delay, None),
                    &aclock,
                    Some(audio_reload_rx),
                    Some(audio_series),
                )
            })?;
            let started = PROCESS_START.get().copied().unwrap_or(epoch);
            let epoch_ms = epoch.saturating_duration_since(started).as_secs_f64() * 1e3;
            let gauges: Vec<CarrierGauges> = plant
                .carriers
                .iter()
                .map(|c| {
                    let mut g = CarrierGauges::register(&mut reg, c);
                    g.start = Some(carrier::StartLine::register(&mut reg, c, epoch_ms));
                    g
                })
                .collect();
            let (hub_tx, hub_rx) = std::sync::mpsc::sync_channel(8);
            let video = video_start.start(
                &plant,
                kernels,
                &built.flex,
                sessions,
                HubTiming {
                    p0,
                    delay,
                    epoch: Some(epoch),
                    end: None,
                    stats: hub_stats,
                },
                card,
                Some(hub_rx),
                Box::new(RealClock::new(epoch, stop.clone())),
            )?;
            let targets: Vec<TableTarget> = plant
                .carriers
                .iter()
                .zip(built.senders.iter().zip(&built.tables))
                .map(|(c, (tx, tables))| TableTarget {
                    id: c.id,
                    lineup: c.lineup.clone(),
                    tx: tx.clone(),
                    services: c.programs.iter().map(|p| p.service.clone()).collect(),
                    tables: tables.clone(),
                })
                .collect();
            let table_joins = tables::TableJoins::default();
            // The schedule file, and the guide events HLS inputs publish.
            let has_hls = plant
                .inputs
                .iter()
                .any(|i| matches!(i, crate::config::InputPlan::Hls { .. }));
            let mailbox = tables::TablesMailbox::default();
            let setup = tables::TablesSetup {
                guide: plant.guide,
                ratings: plant.ratings.clone(),
                schedule: plant.schedule.clone(),
                hls: has_hls,
                leap: plant.leap,
                dst: plant.dst,
                period: 10 * HZ,
                file: state.clone(),
                make_schedule: make_schedule(
                    Some(feeds.clone()),
                    source_ids(&plant).into_iter().map(|(_, s)| s).collect(),
                ),
                reload: Some(mailbox.clone()),
                joins: Some(table_joins.clone()),
                published: Some(guide_slot.clone()),
            };
            let tclock = RealClock::new(epoch, stop.clone());
            let tables = crew.spawn("tables".into(), &stop, move || {
                let _ctx = tracing::info_span!("tables").entered();
                tables::run(targets, setup, &tclock)
            })?;
            // The reload transaction (SPEC §13.4): run by this thread, below.
            let services = Arc::new(std::sync::Mutex::new(service_infos(&plant)));
            // The muxes and pacers stop last, on their own flag: after the producers have
            // stopped and every access unit they queued has gone out (SPEC §3: "a mux and its
            // pacer are the last things to stop").
            let stop_out = Arc::new(AtomicBool::new(false));
            // Set once the video and audio threads have ended: everything they made is queued.
            let producers_done = Arc::new(AtomicBool::new(false));
            // What the carriers a reload adds share with those of the start; each carrier's
            // flag, set when its mux thread has ended (a reload took it off).
            let shared = RtShared {
                taps: Some(crate::tuner::Taps::default()),
                ..RtShared::default()
            };
            let flags: Vec<Arc<AtomicBool>> = plant
                .carriers
                .iter()
                .map(|_| Arc::new(AtomicBool::new(false)))
                .collect();
            let mut reloader = crate::reload::Reloader::new(
                reloads.text.clone(),
                plant.clone(),
                crate::reload::Targets {
                    ttl: Some(shared.ttls.clone()),
                    hub: Some(hub_tx),
                    tables: mailbox,
                    priorities: prio,
                    running,
                    carriers: plant
                        .carriers
                        .iter()
                        .map(|c| c.id)
                        .zip(built.tables.iter().cloned())
                        .collect(),
                    audio: Some(audio_targets(&plant, &built, audio_reload_tx, wiring)),
                    inputs: Some(inputs.clone()),
                    factory: Some(Box::new(factory(
                        &plant,
                        &built,
                        (p0, delay),
                        Some(handle.clone()),
                        book.clone(),
                        Some(sources.clone()),
                    ))),
                    services: Some(services.clone()),
                    device: Some(supervision.clone()),
                    carrier_factory: Some(Box::new(RtCarriers {
                        crew: crew.clone(),
                        stop_out: stop_out.clone(),
                        producers_done: producers_done.clone(),
                        epoch,
                        unix0,
                        shared: shared.clone(),
                        series: handle.clone(),
                    })),
                    table_joins: Some(table_joins),
                    ended: plant
                        .carriers
                        .iter()
                        .map(|c| c.id)
                        .zip(flags.clone())
                        .collect(),
                },
                reload_stats,
                status.clone(),
                unix_now(),
            );
            reloader.host = reloads.host.clone();
            reloader.experiment = reloads.experiment.clone();
            reg.set_lineup(reloader.lineup());
            reg.set_status(status.clone());
            let (reload_tx, reload_rx) = std::sync::mpsc::sync_channel::<ReloadRequest>(4);
            reg.set_reload(Arc::new(move |dry| {
                let (tx, rx) = std::sync::mpsc::sync_channel(1);
                reload_tx
                    .try_send((tx, dry))
                    .map_err(|_| "a reload is already waiting".to_owned())?;
                rx.recv_timeout(Duration::from_secs(60))
                    .map_err(|_| "the reload did not answer".to_owned())
            }));
            // Writes of the lineup through the control API (SPEC §13.5.3): made by this
            // thread, one at a time with the reloads.
            let (lineup_tx, lineup_rx) = std::sync::mpsc::sync_channel::<LineupRequest>(4);
            reg.set_lineup_write(Arc::new(move |req| {
                let (tx, rx) = std::sync::mpsc::sync_channel(1);
                lineup_tx
                    .try_send((tx, req))
                    .map_err(|_| "writes of the lineup are already waiting".to_owned())?;
                rx.recv_timeout(Duration::from_secs(60))
                    .map_err(|_| "the write did not answer".to_owned())
            }));
            // (the files on disk against what runs, the last reload's reason, a lineup not
            // written: SPEC §13.5.3)
            reg.add_health(crate::lineup::health(
                reloader.lineup(),
                status.clone(),
                reloads.path.clone(),
            ));

            // Pacers: one per interface, plus one for carriers on none.
            let mut groups: Vec<Vec<pacer::CarrierTx>> = (0..=plant.output.interfaces.len())
                .map(|_| Vec::new())
                .collect();
            let mut muxes = Vec::new();
            let mut tx_stats = Vec::new();
            // (at the epoch, or as soon as the muxes can fill their lead if making all of
            // the above took longer: then the preamble is that much shorter; and later still
            // if a pacer comes to its carrier later than the lead before this, as the pacer
            // starts each carrier at its mux's first block: tb_output::pacer, "A carrier's
            // start", SPEC §4.3)
            let ready = Instant::now() + Duration::from_millis(plant.output.lead_ms);
            let late = ready.saturating_duration_since(epoch);
            let out_at = out_start + (late.as_nanos() * 27 / 1000) as u64;
            if !late.is_zero() {
                tracing::warn!(
                    late_ms = late.as_millis() as u64,
                    "the carriers start late: the plant took longer to make than the epoch \
                     allowed"
                );
            }
            for (c, plan) in built.carriers.into_iter().zip(&plant.carriers) {
                let (sink, framing) = carrier_sink(plan, &plant, &shared.ttls)?;
                let start = c.mux.clock().slot_at_or_after(tb_ts::Stc(c.stc0 + out_at));
                let (feeder, tx) = pacer::carrier_output(
                    *c.mux.clock(),
                    framing,
                    plant.output.per,
                    Duration::from_millis(plant.output.lead_ms),
                    sink,
                    start,
                );
                tx_stats.push((plan.id, tx.stats.clone()));
                groups[plan.interface.unwrap_or(plant.output.interfaces.len())].push(tx);
                muxes.push((c, feeder));
            }
            let mut threads = Vec::new();
            for (((c, feeder), (mut g, (_, txs))), own) in muxes
                .into_iter()
                .zip(gauges.into_iter().zip(&tx_stats))
                .zip(&flags)
            {
                g.tx = Some(txs.clone());
                g.notes = Some(shared.notes.clone());
                let drained2 = Arc::new(AtomicBool::new(false));
                locked(&shared.drained).push(drained2.clone());
                let tsid = plant
                    .carriers
                    .iter()
                    .find(|p| p.id == c.id)
                    .map_or(0, |p| p.lineup.tsid());
                let checker = plant.output.self_check.then(|| {
                    let rate = plant
                        .carriers
                        .iter()
                        .find(|p| p.id == c.id)
                        .map_or(crate::config::DEFAULT_TS_RATE, |p| p.rate.bps());
                    carrier::self_checker(rate, tsid, StartTimes::of(&plant))
                });
                let tap = shared.tap(c.id);
                let h = spawn_mux(
                    &crew,
                    c,
                    feeder,
                    (epoch, &stop_out, &producers_done),
                    Box::new(move || g),
                    (checker, tap),
                    (own, &drained2),
                    None,
                    tsid,
                )?;
                locked(&shared.mux_threads).push(h);
            }
            locked(&shared.tx_stats).extend(
                tx_stats
                    .into_iter()
                    .zip(&flags)
                    .map(|((id, s), own)| (id, s, own.clone())),
            );
            // The modulator's supervisor: its thread runs for the life of the server and
            // waits while there is none, since a reload may turn the modulator on. Its series
            // are in the registry only while a supervisor is configured.
            let supervisor = {
                let clock = RealClock::new(epoch, stop.clone());
                // `POST /api/modulator/pause` and `/resume` (SPEC §13.1)
                let pause = crate::device::DevicePause::default();
                register_device_pause(&mut reg, &pause, &supervision);
                let series = crate::device::DeviceSeries::new(reg.handle(), &pause);
                // (`GET /api/modulator`, and the watcher's conditions and events, SPEC §13.7.1)
                reg.set_modulator(series.gauges().view);
                series.show(supervision.is_on());
                let (sup, g) = (supervision.clone(), series.gauges());
                // The modulator's pages are read here: what one of them does to this thread
                // must not reach the streams, so it is started again in place.
                threads.push(crew.respawn("device".into(), &stop, move || {
                    let _ctx = tracing::info_span!("device").entered();
                    crate::device::supervise(&sup, &g, &pause, &clock)
                })?);
                crate::beside::Supervisor {
                    supervision,
                    series,
                }
            };
            let modulator_view = supervisor.series.gauges().view;
            crate::telemetry::register_process(&mut reg);
            // The kernels with a choice (transform blocks, motion sums): 1 when those that run
            // were timed on this card, 0 when none were and the usual ones run (with a
            // setting that is `auto` only); timed on request
            // alone, never by the server on its own (it disturbs the output).
            if let Some(t) = timed {
                reg.gauge("gpu_transform_blocks_timed", vec![])
                    .set(u64::from(t));
            }
            if plant.video != VideoDevice::Ref {
                register_calibrate(&mut reg, &plant, &state, &Arc::new(AtomicBool::new(false)));
            }
            // Viewing (SPEC §13.6): routes of the control API, as the plan that runs has them
            // (a reload changes its settings in place)
            if let Some(taps) = &shared.taps {
                let (p, q) = (on_air.clone(), on_air);
                reg.set_viewing(Arc::new(crate::tuner::Tuner::new(
                    taps.clone(),
                    Arc::new(move || locked(&p).tuner.clone()),
                    Arc::new(move || crate::tuner::channels(&locked(&q))),
                    reg.handle(),
                )));
            }
            let reg = Arc::new(reg);
            // The watcher (SPEC §13.7): the live document, the alarms' conditions, the events.
            {
                let src = crate::watch::Sources {
                    registry: reg.clone(),
                    running: watched,
                    status: Some(status.clone()),
                    ready: decoder_ready,
                    files: Some(crate::lineup::health(
                        reloader.lineup(),
                        status.clone(),
                        reloads.path.clone(),
                    )),
                    modulator: Some(modulator_view),
                    selfcheck: Some(shared.notes.clone()),
                };
                operator.event(
                    crate::alarms::Kind::Server,
                    crate::alarms::Level::Info,
                    format!(
                        "server started: {} carriers, {} programs",
                        plant.carriers.len(),
                        plant
                            .carriers
                            .iter()
                            .map(|c| c.programs.len())
                            .sum::<usize>()
                    ),
                    None,
                );
                let (op, live, stop2) = (operator.clone(), live_doc.clone(), stop.clone());
                threads.push(crew.spawn("watch".into(), &stop, move || {
                    let _ctx = tracing::info_span!("watch").entered();
                    crate::watch::run(src, op, live, stop2)
                })?);
            }
            // Beside the signal path (SPEC §13.4): what a reload replaces whole while the
            // carriers run. Telemetry: the exporters, the metrics on their meter, and the
            // summaries, whose thread waits while their interval is "never".
            let exporters = crate::telemetry::Exporters::start(tel, reg.clone(), &plant.telemetry);
            {
                let s = crate::telemetry::Summaries {
                    registry: reg.clone(),
                    every: exporters.summaries(),
                    services: services.clone(),
                };
                let stop = stop_out.clone();
                threads.push(crew.spawn("summaries".into(), &stop_out, move || s.run(&stop))?);
            }
            // The control API, and the reload socket `totalblonder --reload` asks through:
            // found by the file's path, so it is there whatever `[control]` says.
            let api = crate::control::Api::start(reg.clone(), plant.control);
            let doors = reg.doors();
            if let Some(path) = &reloads.path
                && let Err(e) = crate::control::ReloadSocket::serve(path, reg.clone())
            {
                tracing::warn!(
                    config = %path.display(),
                    "no reload socket ({e}); is another server running this file?"
                );
            }
            reloader.beside = Some(Box::new(crate::beside::Parts {
                exporters,
                api,
                doors,
                state,
                supervisor,
            }));
            *locked(&shared.pacers) = (0..groups.len()).map(|_| None).collect();
            for (i, g) in groups.into_iter().enumerate() {
                if g.is_empty() {
                    continue;
                }
                let s = stop_out.clone();
                let timed = g.iter().all(pacer::CarrierTx::timed);
                let timing = pacer_timing(timed, plant.output.lead_ms);
                tracing::info!(
                    pacer = i,
                    carriers = g.len(),
                    ahead_ms = timing.ahead.as_millis() as u64,
                    "{}",
                    if timed {
                        "the kernel sends each datagram at its time (SO_TXTIME, fq)"
                    } else {
                        "the pacer thread sends each datagram at its time"
                    }
                );
                // (kept, so carriers a reload adds join it; it ends with the output)
                let (grp, joiner) = pacer::group(g, timing);
                if let Some(slot) = locked(&shared.pacers).get_mut(i) {
                    *slot = Some(joiner);
                }
                threads.push(crew.spawn_timely(
                    format!("pacer-{i}"),
                    RT_PACER,
                    &stop_out,
                    move || {
                        let _ctx = tracing::info_span!("pacer", pacer = i).entered();
                        grp.run(epoch, &s)
                    },
                )?);
            }
            tracing::info!(carriers = plant.carriers.len(), "running");
            // SIGTERM (systemd) and SIGINT stop the server cleanly: sinks flushed, statistics
            // logged.
            let signaled = Arc::new(AtomicBool::new(false));
            for sig in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
                if let Err(e) = signal_hook::flag::register(sig, signaled.clone()) {
                    tracing::warn!("signal {sig} not handled: {e}");
                }
            }
            let end = duration.map(|d| Instant::now() + d);
            let mut fallen = None;
            while !signaled.load(std::sync::atomic::Ordering::Relaxed)
                && end.is_none_or(|e| Instant::now() < e)
            {
                fallen = crew.fallen();
                if fallen.is_some() {
                    break;
                }
                if let Ok((tx, req)) = lineup_rx.try_recv() {
                    let _ = tx.try_send(crate::lineup::write(&mut reloader, &req, unix_now()));
                    continue;
                }
                let asked: Option<ReloadRequest> = reload_rx.try_recv().ok();
                if asked.is_some() || hup.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    let dry = asked.as_ref().is_some_and(|(_, d)| *d);
                    let report = match &reloads.path {
                        Some(path) if dry => reloader.dry_run(path, unix_now()),
                        Some(path) => reloader.reload(path, unix_now()),
                        None => {
                            tracing::warn!("reload asked for: no configuration file to read");
                            crate::reload::Report::no_file(unix_now())
                        }
                    };
                    if let Some((tx, _)) = asked {
                        let _ = tx.try_send(report);
                    }
                    continue;
                }
                // (a reload of several steps, or one that waits: its next step when it may;
                // how it ends is in the log and in `GET /api/config`)
                let _ = reloader.poll(unix_now());
                // (programs whose audio follows their input: their tracks follow it)
                reloader.follow_audio(unix_now());
                std::thread::sleep(Duration::from_millis(100));
            }
            let why = if fallen.is_some() {
                // The stop below waits for threads; one of them is gone and another may be
                // stuck on it. The service manager restarts a process that has exited, so
                // the exit must not depend on them.
                let limit = Duration::from_nanos(delay * 1000 / 27) + Duration::from_secs(10);
                std::thread::Builder::new()
                    .name("exit".into())
                    .spawn(move || {
                        std::thread::sleep(limit);
                        tracing::error!("the stop did not finish; exiting");
                        std::process::exit(1);
                    })?;
                "thread"
            } else if signaled.load(std::sync::atomic::Ordering::Relaxed) {
                "signal"
            } else {
                "duration"
            };
            tb_telemetry::annotate(&tracing::Span::current(), "stop", why);
            tracing::info!(why, "stopping");
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            // The encoder closes its sessions (the last GOP whole, sequence_end_code); then the
            // queued access units are delivered by their decoding times, at most Δ away.
            let _ = video.join();
            let _ = audio.join();
            producers_done.store(true, std::sync::atomic::Ordering::Relaxed);
            let give_up =
                Instant::now() + Duration::from_nanos(delay * 1000 / 27) + Duration::from_secs(1);
            while Instant::now() < give_up
                && !locked(&shared.drained)
                    .iter()
                    .all(|d| d.load(std::sync::atomic::Ordering::Relaxed))
            {
                std::thread::sleep(Duration::from_millis(2));
            }
            // The pacer sends what the mux already queued (its lead) before it is told to stop.
            std::thread::sleep(Duration::from_millis(plant.output.lead_ms + 5));
            stop_out.store(true, std::sync::atomic::Ordering::Relaxed);
            // (the pacers a reload started, then those of the start)
            threads.extend(std::mem::take(&mut *locked(&shared.threads)));
            locked(&shared.pacers).clear();
            for t in threads {
                let _ = t.join();
            }
            inputs.lock().unwrap_or_else(|e| e.into_inner()).shutdown();
            for t in std::mem::take(&mut *locked(&shared.mux_threads)) {
                if let Ok(Some(c)) = t.join() {
                    carrier::log_stats(&c);
                }
            }
            let tx_stats = std::mem::take(&mut *locked(&shared.tx_stats));
            for (id, s, _) in &tx_stats {
                use std::sync::atomic::Ordering::Relaxed;
                let h: Vec<u64> = s.late_hist.iter().map(|x| x.load(Relaxed)).collect();
                tracing::info!(
                    carrier = id.get(),
                    sent = s.sent.load(Relaxed),
                    underruns = s.underruns.load(Relaxed),
                    stale = s.stale.load(Relaxed),
                    skipped = s.skipped.load(Relaxed),
                    send_errors = s.send_errors.load(Relaxed),
                    late_max_us = s.late_max_ns.load(Relaxed) / 1000,
                    "pacer lateness <50/<100/<250/<500/<1000/<5000/>=5000 us: {h:?}"
                );
            }
            let _ = tables.join();
            match fallen {
                Some(name) => bail!("thread {name} ended while the server was running"),
                None => Ok(()),
            }
        }
    }
}

/// The modulator's supervisor of a plan (`[modulator]`), as a start and a reload make it,
/// the same way: the accounts read from their file, the address resolved. A supervisor that
/// cannot be made stops the start, or fails the reload with the running one untouched.
/// Nothing is sent to the modulator here.
pub fn supervisor_job(
    d: &crate::config::DevicePlan,
) -> anyhow::Result<(crate::device::Supervised, crate::device::DeviceDesired)> {
    let accounts = read_credentials(&d.credentials_file)
        .context("the modulator's supervisor ([modulator]) cannot start")?;
    crate::device::Http::new(&d.base_url).with_context(|| {
        format!(
            "the modulator's supervisor ([modulator]) cannot start: {}",
            d.base_url
        )
    })?;
    Ok((
        crate::device::Supervised {
            base: d.base_url.clone(),
            accounts,
            supervisor: d.supervisor.clone(),
            unit: None,
        },
        crate::device::DeviceDesired::new(d.desired.clone(), crate::device::TableSettings::of(d)),
    ))
}

/// Reads the modulator's accounts from their credentials file (SPEC §10.1: never from the
/// TOML; GUIDE §9.3). Lines 1 and 2 are the Administrator's user name and password, required:
/// it writes, checks the configuration mode, and is the program-table patch's telnet and FTP
/// login (notes/device.md §8). Lines 3 and 4, where present, are a read-only account's (the
/// box's Guest), which polls, so the supervisor holds the box's one Administrator session
/// only while it writes or checks (SPEC §10.2 "Logins", §18 item 10).
pub fn read_credentials(p: &std::path::Path) -> anyhow::Result<tb_eqam::types::Accounts> {
    let text = std::fs::read_to_string(p).with_context(|| p.display().to_string())?;
    let l: Vec<&str> = text.lines().map(str::trim).collect();
    let at = |i: usize| l.get(i).copied().unwrap_or("");
    let account = |i: usize| {
        tb_eqam::types::Credentials::new(at(i), at(i + 1))
            .map_err(|e| anyhow::anyhow!("{}: lines {} and {}: {e}", p.display(), i + 1, i + 2))
    };
    let admin = account(0)?;
    let read_only = if at(2).is_empty() && at(3).is_empty() {
        None
    } else {
        Some(account(2)?)
    };
    Ok(tb_eqam::types::Accounts { admin, read_only })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A start with `auto` takes the size kept for its card and key, or runs the usual size
    /// and says that none was timed (`gpu_transform_blocks_timed` 0); it starts no timing
    /// (the function has nothing that times: the size comes from the state file or nowhere).
    #[test]
    fn a_start_takes_a_kept_size_or_the_usual_one_and_never_times() {
        use tb_device::kernel::Sad;
        let dir = tempfile::tempdir().unwrap();
        let mut plant = crate::config::load(crate::config::tests::EXAMPLE).unwrap();
        plant.video = VideoDevice::Hip(0);
        plant.transform_blocks = crate::config::TransformBlocks::Auto;
        plant.motion_sums = crate::config::MotionSums::Auto;
        plant.state = Some(dir.path().join("state.json"));
        let id = tb_device_gpu::DeviceIdentity {
            runtime: "HIP",
            name: "AMD Radeon RX 7900 XTX".into(),
            pci_bus_id: "0000:09:00.0".into(),
            driver_version: 70_253_211,
        };
        let card: CardOf = Some((id.clone(), 0xABCD));
        assert_eq!(kernel_choice(&plant, &card), ((None, None), Some(false)));
        assert!(!dir.path().join("state.json").exists(), "nothing written");
        let key = crate::calibration::XfKey::new(&id, 0xABCD, &crate::calibration::formats(&plant));
        let cal = tb_engine::calibrate::Calibration {
            chosen: 32,
            usual: 64,
            median_ms: vec![(32, 2.4), (64, 2.5)],
            sad: Sad::Accumulated,
            sad_usual: Sad::Plain,
            sad_median_ms: vec![(Sad::Plain, 2.4), (Sad::Accumulated, 2.2)],
            skipped: None,
            took: Duration::from_secs(2),
        };
        let file = tables::StateFile::new(dir.path().join("state.json"));
        crate::calibration::store(&file, &key, &cal, 1).unwrap();
        assert_eq!(
            kernel_choice(&plant, &card),
            ((Some(32), Some(Sad::Accumulated)), Some(true))
        );
        // another build of the kernels: none kept for it
        assert_eq!(
            kernel_choice(&plant, &Some((id, 0xABCE))),
            ((None, None), Some(false))
        );
        // one setting fixed: it stands, the other is the kept one
        plant.motion_sums = crate::config::MotionSums::Fixed(Sad::Plain);
        assert_eq!(
            kernel_choice(&plant, &card),
            ((Some(32), Some(Sad::Plain)), Some(true))
        );
        // neither `auto`: no gauge
        plant.transform_blocks = crate::config::TransformBlocks::Usual;
        assert_eq!(
            kernel_choice(&plant, &card),
            ((None, Some(Sad::Plain)), None)
        );
    }

    /// A start's order (SPEC §5.6): tables and PCR for the preamble, then the video at its
    /// DTS − D, frame 0 a D and 100 ms after the preamble's end, the audio's first frame with
    /// frame 0; the order waits at most until a second after frame 0. An experiment's audio
    /// first moves the video `start_lead_ms` on, the audio from the preamble's end on the
    /// same frame grid.
    #[test]
    fn a_start_begins_the_video_before_the_audio() {
        let mut plant = crate::config::load(crate::config::tests::EXAMPLE).unwrap();
        assert_eq!(plant.output.preamble_ms, 200);
        let d = plant
            .carriers
            .iter()
            .flat_map(|c| &c.programs)
            .map(crate::config::ProgramPlan::buffer_delay)
            .max()
            .unwrap();
        let f = crate::audio::FRAME_TICKS;
        let t = StartTimes::of(&plant);
        assert_eq!(t.streams_from, 200 * 27_000);
        assert!(t.p0 >= t.streams_from + d + HZ / 10);
        assert_eq!(t.audio_p0, t.p0);
        assert_eq!(t.streams_from + t.bound, t.p0 + tb_mux::START_BOUND);
        plant.experiment = Some(crate::config::ExperimentPlan {
            start_order: Some(tb_mux::StartOrder::AudioFirst { lead: 800 * 27_000 }),
            ..crate::config::load_experiment("services = [\"wall\"]\n", &plant)
                .unwrap()
                .unwrap()
        });
        let t = StartTimes::of(&plant);
        assert!(t.p0 >= t.streams_from + 800 * 27_000 + d + HZ / 10);
        assert!(t.audio_p0 >= t.streams_from && t.audio_p0 < t.streams_from + f);
        assert!((t.p0 - t.audio_p0).is_multiple_of(f));
    }

    /// The read-only account, where the file has one, polls; the Administrator, required,
    /// writes.
    #[test]
    fn the_read_only_account_polls_when_there_is_one() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, text: &str| {
            let p = dir.path().join(name);
            std::fs::write(&p, text).unwrap();
            p
        };
        let both = file("both", "Admin\nsecret\nGuest\nother\n");
        let admin_only = file("admin", "Admin\nsecret\n");
        let users = |p: &std::path::Path| {
            let a = read_credentials(p).unwrap();
            (
                a.poller().username().to_owned(),
                a.admin.username().to_owned(),
            )
        };
        assert_eq!(users(&both), ("Guest".into(), "Admin".into()));
        assert_eq!(users(&admin_only), ("Admin".into(), "Admin".into()));
        // the Administrator is required; a half-written read-only account is an error
        assert!(read_credentials(&file("guest", "\n\nGuest\nother\n")).is_err());
        assert!(read_credentials(&file("half", "Admin\nsecret\nGuest\n")).is_err());
        // nothing printed of an account holds its password
        let a = read_credentials(&both).unwrap();
        assert!(!format!("{a:?}").contains("secret") && !format!("{a:?}").contains("other"));
    }

    /// The virtual tuner end to end (SPEC §13.6): a carrier of the example plant, its mux
    /// thread (`carrier::run_realtime`) and its pacer in real time, its tables from the table
    /// builder, the self-check on; a viewer over HTTP gets the program's single-program PAT
    /// first, then its PMT and its own PIDs and no other's, whole packets; the self-check runs
    /// beside the tap.
    #[test]
    fn the_tuner_serves_a_program_of_a_running_carrier() {
        use std::io::{Read, Write};
        let mut plant = crate::config::load(crate::config::tests::EXAMPLE).unwrap();
        plant.output.self_check = true;
        let plan = plant.carriers[0].clone();
        let epoch = Instant::now();
        let stop = Arc::new(AtomicBool::new(false));
        let stc0 = 1_000 * HZ;
        let (mut c, tx) = carrier_state(&plan, &plant, stc0).unwrap();
        c.tables = Some(carrier_tables(&plan, &plant));
        let start = c.mux.clock().slot_at_or_after(tb_ts::Stc(stc0 + HZ / 10));
        let (feeder, ctx) = pacer::carrier_output(
            *c.mux.clock(),
            Framing::Udp,
            plant.output.per,
            Duration::from_millis(plant.output.lead_ms),
            Box::new(tb_output::sink::NullSink),
            start,
        );
        let mut targets = vec![TableTarget {
            id: plan.id,
            lineup: plan.lineup.clone(),
            tx,
            tables: c.tables.clone().unwrap(),
            services: plan.programs.iter().map(|p| p.service.clone()).collect(),
        }];
        tables::rebuild(
            &mut targets,
            &plant.guide,
            &plant.ratings,
            plant.leap,
            plant.dst,
            1_800_000_000,
            None,
            None,
        );
        let taps = crate::tuner::Taps::default();
        let port = taps.port(plan.id);
        let checker =
            carrier::self_checker(plan.rate.bps(), plan.lineup.tsid(), StartTimes::of(&plant));
        let group = crate::control::SeriesGroup::default();
        let gauges = CarrierGauges::register_in(&group, &plan);
        let (s1, s2) = (stop.clone(), stop.clone());
        let mux = std::thread::spawn(move || {
            let clock = RealClock::new(epoch, s1);
            let (pd, dr) = (AtomicBool::new(false), AtomicBool::new(false));
            carrier::run_realtime(
                c,
                feeder,
                &clock,
                gauges,
                Some(checker),
                Some(port),
                &pd,
                &dr,
            )
        });
        let pacer = std::thread::spawn(move || {
            pacer::run(vec![ctx], epoch, pacer_timing(false, 20), &s2);
        });
        let tuner = crate::config::TunerPlan {
            max_viewers: 2,
            ring_packets: 8192,
            player_dir: None,
        };
        let on_air = plant.clone();
        let addr = crate::tuner::serve_alone(
            &tuner,
            taps,
            Arc::new(move || crate::tuner::channels(&on_air)),
            group.clone(),
        );
        let p = &plan.lineup.programs()[0];
        let mut s = std::net::TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(
            s,
            "GET {} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            crate::tuner::stream_url(&plan.programs[0].service)
        )
        .unwrap();
        // read for four seconds of the carrier (its start preamble of tables and PCR is 1.5 s,
        // SPEC §5.6; the streams come after it), then stop it
        let mut raw = Vec::new();
        let t = Instant::now();
        let mut b = [0u8; 65536];
        while t.elapsed() < Duration::from_millis(4000) {
            match s.read(&mut b) {
                Ok(0) | Err(_) => break,
                Ok(n) => raw.extend_from_slice(&b[..n]),
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        drop(s);
        let c = mux.join().unwrap();
        pacer.join().unwrap();
        assert!(c.is_some());
        // the chunked body
        let at = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        assert!(raw.starts_with(b"HTTP/1.1 200 OK\r\n"));
        let mut body = Vec::new();
        let mut rest = &raw[at..];
        while let Some(eol) = rest.windows(2).position(|w| w == b"\r\n") {
            let n = usize::from_str_radix(std::str::from_utf8(&rest[..eol]).unwrap(), 16).unwrap();
            if rest.len() < eol + 2 + n + 2 || n == 0 {
                break;
            }
            assert_eq!(n % 188, 0, "a chunk of whole packets");
            body.extend_from_slice(&rest[eol + 2..eol + 2 + n]);
            rest = &rest[eol + 4 + n..];
        }
        let pids: Vec<u16> = body
            .chunks(188)
            .map(|q| {
                assert_eq!(q[0], 0x47);
                u16::from_be_bytes([q[1] & 0x1F, q[2]])
            })
            .collect();
        assert!(pids.len() > 10, "{} packets", pids.len());
        assert_eq!(pids[0], 0, "it begins with the PAT");
        // the PAT lists this program alone, with its PMT PID
        let pmt = p.pmt_pid.pid().get();
        let n = p.number.get();
        assert_eq!(body[6] & 0x0F, 0, "section_length 13");
        assert_eq!(body[7], 13);
        assert_eq!(
            &body[13..17],
            &[(n >> 8) as u8, n as u8, 0xE0 | (pmt >> 8) as u8, pmt as u8]
        );
        assert!(pids.contains(&pmt), "its PMT");
        let mut own = vec![
            0,
            pmt,
            tb_output::tap::PSIP_BASE_PID,
            p.video.pid.pid().get(),
        ];
        own.extend(p.audio.iter().map(|a| a.pid.pid().get()));
        // (and the EIT PIDs, 0x1D00 + the window: the viewed channel's EIT-0 to EIT-3)
        let others: Vec<u16> = pids
            .iter()
            .copied()
            .filter(|q| !own.contains(q) && !(0x1D00..0x1D80).contains(q))
            .collect();
        assert!(others.is_empty(), "not its PIDs: {others:?}");
        // As a partial transport stream (tb-ts-verify --partial): nothing at S1 to S3. Its
        // PSIP describes it alone (A/65 §6.3.1, §6.2), its counters hold from the first packet
        // (H.222.0 §2.4.3.3), its PAT lists the program present.
        let report = tb_ts_verify::check(
            &body,
            &tb_ts_verify::Options {
                partial: true,
                ..tb_ts_verify::Options::default()
            },
        );
        // (this carrier has no input: its program's PIDs carry PCRs alone and no unit, which
        // the tap holds until a unit, H.222.0 §2.4.3.3; so the program has nothing in the
        // viewer's stream but its PMT, which the partial check says)
        let serious: Vec<&str> = report
            .counts
            .keys()
            .filter(|r| r.info().severity <= tb_ts_verify::Severity::S3)
            .map(|r| r.info().id)
            .filter(|id| !matches!(*id, "PARTIAL-PAT-PROGRAM" | "PCR-MISSING"))
            .collect();
        assert!(serious.is_empty(), "{serious:?}\n{}", report.details());
        let labels = [
            ("carrier", plan.id.get().to_string()),
            ("program", n.to_string()),
        ];
        let sent = group
            .series()
            .into_iter()
            .find(|s| {
                s.name == "tuner_packets_sent_total"
                    && labels
                        .iter()
                        .all(|(k, v)| s.labels.iter().any(|(a, b)| a == k && b == v))
            })
            .and_then(|s| s.value.get());
        assert!(sent.is_some_and(|v| v > 10), "{sent:?}");
    }

    /// A sink that keeps what it is sent: a file's ([`tb_output::sink::Sink::untimed`]: the
    /// pacer drops nothing of it for being late), or with `socket` a socket's (sent by the
    /// pacer thread at its time, at most `max_late` after it, or never).
    struct Kept {
        bytes: Arc<std::sync::Mutex<Vec<u8>>>,
        socket: bool,
    }
    impl tb_output::sink::Sink for Kept {
        fn send(&mut self, d: &[u8]) -> std::io::Result<()> {
            locked(&self.bytes).extend_from_slice(d);
            Ok(())
        }
        fn untimed(&self) -> bool {
            !self.socket
        }
    }

    /// A carrier of the example plant run in real time as the server starts one: its mux
    /// thread (`carrier::run_realtime`, the self-check on, its tables from the table builder)
    /// and its pacer, the pacer thread up `pacer_after` after the carrier's first slot is due
    /// and the mux thread `mux_after` after it. What was sent in the first 1.6 s, and the
    /// self-check's findings at S1.
    fn carrier_started_in_order(
        pacer_after: Duration,
        mux_after: Duration,
        socket: bool,
    ) -> (Vec<u8>, u64) {
        let mut plant = crate::config::load(crate::config::tests::EXAMPLE).unwrap();
        plant.output.self_check = true;
        let plan = plant.carriers[0].clone();
        let stc0 = 1_000 * HZ;
        let (mut c, tx) = carrier_state(&plan, &plant, stc0).unwrap();
        c.tables = Some(carrier_tables(&plan, &plant));
        // (its first slot is due at the epoch)
        let start = c.mux.clock().slot_at_or_after(tb_ts::Stc(stc0));
        let bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (feeder, ctx) = pacer::carrier_output(
            *c.mux.clock(),
            Framing::Udp,
            plant.output.per,
            Duration::from_millis(plant.output.lead_ms),
            Box::new(Kept {
                bytes: bytes.clone(),
                socket,
            }),
            start,
        );
        let mut targets = vec![TableTarget {
            id: plan.id,
            lineup: plan.lineup.clone(),
            tx,
            tables: c.tables.clone().unwrap(),
            services: plan.programs.iter().map(|p| p.service.clone()).collect(),
        }];
        tables::rebuild(
            &mut targets,
            &plant.guide,
            &plant.ratings,
            plant.leap,
            plant.dst,
            1_800_000_000,
            None,
            None,
        );
        let checker =
            carrier::self_checker(plan.rate.bps(), plan.lineup.tsid(), StartTimes::of(&plant));
        let group = crate::control::SeriesGroup::default();
        let gauges = CarrierGauges::register_in(&group, &plan);
        let epoch = Instant::now() + Duration::from_millis(5);
        let stop = Arc::new(AtomicBool::new(false));
        let wait_until =
            |t: Instant| std::thread::sleep(t.saturating_duration_since(Instant::now()));
        let (s1, s2) = (stop.clone(), stop.clone());
        let mux = std::thread::spawn(move || {
            wait_until(epoch + mux_after);
            let clock = RealClock::new(epoch, s1);
            let (pd, dr) = (AtomicBool::new(false), AtomicBool::new(false));
            carrier::run_realtime(c, feeder, &clock, gauges, Some(checker), None, &pd, &dr)
        });
        let pacer = std::thread::spawn(move || {
            wait_until(epoch + pacer_after);
            pacer::run(vec![ctx], epoch, pacer_timing(false, 20), &s2);
        });
        wait_until(epoch + Duration::from_millis(1600));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(mux.join().unwrap().is_some());
        pacer.join().unwrap();
        // (the gauges are set every half second: the last at 1.5 s)
        let s1 = group
            .series()
            .into_iter()
            .find(|s| {
                s.name == "selfcheck_findings_total"
                    && s.labels.iter().any(|(k, v)| *k == "severity" && v == "S1")
            })
            .and_then(|s| s.value.get())
            .unwrap_or(0);
        let sent = locked(&bytes).clone();
        (sent, s1)
    }

    /// At a stop, a carrier whose streams have all ended (its producers have stopped and
    /// every access unit given has been sent) ends its output there: its tables do not go on
    /// alone while the other carriers finish. Its PMT names its elementary PIDs, so tables
    /// with no stream after them are, past 1 s, a PID the tables reference that is not sent
    /// (TR 101 290 §5.2.1 item 1.6) and, past 700 ms, a PTS that does not come (§5.2.2 item
    /// 2.5; H.222.0 §2.7.4). Production on nixark, 2026-12-09: at every stop the carriers
    /// sent tables alone for about a second after their streams' ends, while the server
    /// waited for every carrier to finish (~15 `S1 PID-MISSING` on audio PIDs, 1.03 s, and
    /// ~28 `S2 PTS-REPETITION`). Here the example's first carrier has nothing queued; its
    /// producers stop at 0.5 s and the clock only at 3 s.
    #[test]
    fn a_carrier_ends_with_its_streams_at_a_stop() {
        let plant = crate::config::load(crate::config::tests::EXAMPLE).unwrap();
        let plan = plant.carriers[0].clone();
        let stc0 = 1_000 * HZ;
        let (mut c, tx) = carrier_state(&plan, &plant, stc0).unwrap();
        c.tables = Some(carrier_tables(&plan, &plant));
        let start = c.mux.clock().slot_at_or_after(tb_ts::Stc(stc0));
        let bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (feeder, ctx) = pacer::carrier_output(
            *c.mux.clock(),
            Framing::Udp,
            plant.output.per,
            Duration::from_millis(plant.output.lead_ms),
            Box::new(Kept {
                bytes: bytes.clone(),
                socket: false,
            }),
            start,
        );
        let mut targets = vec![TableTarget {
            id: plan.id,
            lineup: plan.lineup.clone(),
            tx,
            tables: c.tables.clone().unwrap(),
            services: plan.programs.iter().map(|p| p.service.clone()).collect(),
        }];
        tables::rebuild(
            &mut targets,
            &plant.guide,
            &plant.ratings,
            plant.leap,
            plant.dst,
            1_800_000_000,
            None,
            None,
        );
        let group = crate::control::SeriesGroup::default();
        let gauges = CarrierGauges::register_in(&group, &plan);
        let epoch = Instant::now() + Duration::from_millis(5);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(AtomicBool::new(false));
        let drained = Arc::new(AtomicBool::new(false));
        let (s1, s2, pd, dr) = (stop.clone(), stop.clone(), stopped.clone(), drained.clone());
        let mux = std::thread::spawn(move || {
            let clock = RealClock::new(epoch, s1);
            carrier::run_realtime(c, feeder, &clock, gauges, None, None, &pd, &dr)
        });
        let pacer = std::thread::spawn(move || {
            pacer::run(vec![ctx], epoch, pacer_timing(false, 20), &s2);
        });
        std::thread::sleep(
            epoch.saturating_duration_since(Instant::now()) + Duration::from_millis(500),
        );
        stopped.store(true, std::sync::atomic::Ordering::Relaxed);
        let ended = Instant::now();
        while !mux.is_finished() && ended.elapsed() < Duration::from_millis(2500) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let by_itself = mux.is_finished();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(mux.join().unwrap().is_some());
        pacer.join().unwrap();
        assert!(drained.load(std::sync::atomic::Ordering::Relaxed));
        assert!(by_itself, "the carrier went on after its streams had ended");
        // (on the wire: its 0.5 s, its lead, and the slots in flight)
        let secs = locked(&bytes).len() as f64 * 8.0 / plan.rate.bps() as f64;
        let most = 0.5 + plant.output.lead_ms as f64 / 1e3 + 0.1;
        assert!(secs < most, "{secs:.3} s on the wire (at most {most:.3})");
    }

    /// A carrier begins with its tables and PCR on time, whichever of its two threads comes
    /// up first (SPEC §4.3). From the first packet of the stream the modulator is sent: the
    /// PAT within 100 ms and again every 100 ms at most (SCTE 54 §7.5; A/53-3 §5.4.1); a PCR
    /// every 100 ms at most on each PCR_PID, its value moving with its place (H.222.0
    /// §2.7.2; TR 101 290 §5.2.2 items 2.3a and 2.3b), as `tb-ts-verify` judges the stream.
    /// And the self-check, which sees the carrier's slots as they go out (SPEC §11.2), finds
    /// nothing at S1 (PCR-REPETITION and PCR-DISCONTINUITY are S1).
    ///
    /// Before the fix: a socket's pacer that came up 150 ms late skipped the mux's first
    /// blocks, which the self-check had seen, and the mux skipped to where the pacer was: the
    /// self-check saw no PCR for over 100 ms (S1). A mux that came up 150 ms late was
    /// preceded by 150 ms of nulls on the wire: no PAT for 150 ms from the first packet. A
    /// file's pacer that came up 600 ms late sent the mux's first blocks at once and then
    /// nulls for what the mux had not claimed of its backlog yet: a hole in the file when the
    /// pacer caught up faster than the mux thread came round (it depends on the two threads'
    /// speeds; seen in one of three runs).
    #[test]
    fn a_carrier_starts_with_its_tables_and_pcr_whichever_thread_comes_up_first() {
        let ms = Duration::from_millis;
        let rate = crate::config::load(crate::config::tests::EXAMPLE)
            .unwrap()
            .carriers[0]
            .rate
            .bps();
        for (pacer_after, mux_after, socket, case) in [
            (ms(150), ms(0), true, "a socket, the pacer late"),
            (ms(0), ms(150), true, "a socket, the mux late"),
            (ms(600), ms(0), false, "a file, the pacer late"),
            (ms(0), ms(150), false, "a file, the mux late"),
        ] {
            let (wire, s1) = carrier_started_in_order(pacer_after, mux_after, socket);
            assert!(wire.len() > 1_000_000, "{case}: {} bytes", wire.len());
            let report = tb_ts_verify::check(
                &wire,
                &tb_ts_verify::Options {
                    rate: Some(rate as f64),
                    ..tb_ts_verify::Options::default()
                },
            );
            let late: Vec<&str> = [
                tb_ts_verify::Rule::PatInterval,
                tb_ts_verify::Rule::PcrRepetition,
                tb_ts_verify::Rule::PcrDiscontinuity,
            ]
            .into_iter()
            .filter(|r| report.count(*r) > 0)
            .map(|r| r.info().id)
            .collect();
            assert!(late.is_empty(), "{case}: {late:?}\n{}", report.details());
            assert_eq!(s1, 0, "{case}: the self-check's findings at S1");
        }
    }

    /// A stand-in for the box that serves the saved pages and takes every form post without
    /// changing anything, so no write reads back. Its address, the request lines (a post
    /// with its form's name), and the flag that ends it.
    fn static_box() -> (String, Arc<std::sync::Mutex<Vec<String>>>, Arc<AtomicBool>) {
        use std::io::{Read, Write};
        // (tb-eqam's saved pages, copied into this crate: nix flake check builds each crate
        // from its own source, where another crate's files are not)
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/device/testdata");
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.set_nonblocking(true).unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let done = Arc::new(AtomicBool::new(false));
        let (seen, over) = (lines.clone(), done.clone());
        std::thread::spawn(move || {
            while !over.load(std::sync::atomic::Ordering::Relaxed) {
                let Ok((mut s, _)) = l.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                s.set_read_timeout(Some(Duration::from_millis(300)))
                    .unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while let Ok(n) = s.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let t = String::from_utf8_lossy(&buf);
                    if t.starts_with("GET") && t.contains("\r\n\r\n") {
                        break;
                    }
                }
                let text = String::from_utf8_lossy(&buf).into_owned();
                let line = text.lines().next().unwrap_or("").to_owned();
                let target = line.split_whitespace().nth(1).unwrap_or("").to_owned();
                let page = target
                    .trim_start_matches("/cgi-bin/")
                    .split('?')
                    .next()
                    .unwrap_or("")
                    .to_owned();
                let name = match (line.starts_with("POST"), page.as_str()) {
                    _ if target.contains("logout=1") => String::new(),
                    (true, "login.cgi") => "login_post.html".into(),
                    (false, "qamconfig.cgi") | (true, "qamconfig.cgi") => {
                        let m = (1..=4)
                            .find(|m| text.contains(&format!("slotNumber={m}")))
                            .unwrap_or(1);
                        format!("qamconfig.cgi_slot{m}.html")
                    }
                    (_, p) => format!("{p}.html"),
                };
                seen.lock().unwrap().push(line);
                let body = std::fs::read(dir.join(&name)).unwrap_or_else(|_| {
                    b"<html><head><title>Logged Out</title></head><body></body></html>".to_vec()
                });
                let _ = s.write_all(b"HTTP/1.0 200 OK\r\n\r\n");
                let _ = s.write_all(&body);
            }
        });
        (base, lines, done)
    }

    /// SPEC §10.2 guard 5: a write that does not read back halts the supervisor's writes.
    /// Through the control API the operator sees why (`/api/state`'s `modulator_writes`:
    /// the form, the error, each value expected and read back; `/healthz` degraded) and
    /// resumes them with `POST /api/modulator/writes/resume`, which is not the pause's
    /// resume: the pause's `POST /api/modulator/resume` leaves the halt standing. Resumed,
    /// the supervisor writes again at once, within its write limits, and halts again when
    /// that write does not read back either.
    #[test]
    fn halted_writes_are_shown_and_resumed_through_the_api() {
        use crate::control::{HttpRequest, handle};
        let (base, lines, done) = static_box();
        let mut text = crate::config::tests::example_with_modulator();
        for ch in [2, 10, 6, 140] {
            text = text.replace(
                &format!("[[modulator_plan.rf_module]]\nfirst_rf_channel = {ch}\n"),
                &format!("[[modulator_plan.rf_module]]\nfirst_rf_channel = {ch}\ncarriers_on = [true, true, true, true]\n"),
            );
        }
        let mut d = crate::config::load(&text).unwrap().device.unwrap();
        d.table_patch.enabled = false;
        let supervisor = tb_eqam::supervisor::SupervisorConfig {
            status_interval: Duration::from_secs(1),
            slow_interval: Duration::from_secs(600),
            min_reconcile_gap: Duration::from_secs(5),
            ..d.supervisor.clone()
        };
        let job = (
            crate::device::Supervised {
                base,
                accounts: tb_eqam::types::Accounts {
                    admin: tb_eqam::types::Credentials::new("Admin", "pw").unwrap(),
                    read_only: None,
                },
                supervisor,
                unit: None,
            },
            crate::device::DeviceDesired::new(
                d.desired.clone(),
                crate::device::TableSettings::of(&d),
            ),
        );
        let supervision = crate::device::Supervision::new(Some(job));
        let pause = crate::device::DevicePause::default();
        let mut reg = Registry::default();
        reg.set_auth(crate::control::testing::auth());
        register_device_pause(&mut reg, &pause, &supervision);
        let stop = Arc::new(AtomicBool::new(false));
        let clock = RealClock::new(Instant::now(), stop.clone());
        let (sup, p) = (supervision.clone(), pause.clone());
        let runner = std::thread::spawn(move || {
            crate::device::supervise(&sup, &crate::device::DeviceGauges::default(), &p, &clock)
        });
        let ask = |method: &str, path: &str| {
            let a = handle(
                &reg,
                &HttpRequest {
                    method: method.into(),
                    path: path.into(),
                    query: String::new(),
                    headers: vec![(
                        "authorization".into(),
                        format!("Bearer {}", crate::control::testing::TOKEN),
                    )],
                    body: vec![],
                },
            );
            (a.status, a.content_type, a.body)
        };
        let posts = || {
            lines
                .lock()
                .unwrap()
                .iter()
                .filter(|l| l.starts_with("POST /cgi-bin/statusedit.cgi"))
                .count()
        };
        let halted = || -> Option<serde_json::Value> {
            let (_, _, body) = ask("GET", "/api/state");
            let v: serde_json::Value = serde_json::from_str(&body).ok()?;
            v["modulator_writes"]["halted"]
                .is_object()
                .then(|| v["modulator_writes"]["halted"].clone())
        };
        let wait = |what: &str, f: &dyn Fn() -> bool| {
            let until = Instant::now() + Duration::from_secs(90);
            while !f() {
                assert!(
                    Instant::now() < until,
                    "{what}: {:?}",
                    lines.lock().unwrap()
                );
                std::thread::sleep(Duration::from_millis(200));
            }
        };
        // the first write, which does not read back: halted, and said why
        wait("the first write halts", &|| {
            posts() == 1 && halted().is_some()
        });
        let h = halted().unwrap();
        assert_eq!(h["form"], "statusedit", "{h}");
        assert_eq!(h["reason"], "write_failed", "{h}");
        assert!(h["error"].as_str().unwrap().contains("read-back"), "{h}");
        let mm = h["mismatches"].as_array().unwrap();
        assert!(
            mm.iter().any(|m| m["what"] == "slot 1 url"
                && m["expected"] == "UDP://239.10.0.1:5000"
                && m["observed"] == ""),
            "{h}"
        );
        let (status, ct, body) = ask("GET", "/api/state");
        crate::openapi_check::check_answer("GET", "/api/state", status, ct, &body);
        let (_, _, health) = ask("GET", "/healthz");
        assert!(health.contains("writes are halted"), "{health}");
        // the pause's resume leaves the halt
        let (status, ..) = ask("POST", "/api/modulator/resume");
        assert_eq!(status, "200 OK");
        std::thread::sleep(Duration::from_secs(8));
        assert_eq!(posts(), 1, "the pause's resume resumed the writes");
        assert!(halted().is_some());
        // resumed: written again at once, and halted again
        let (status, ct, body) = ask("POST", "/api/modulator/writes/resume");
        crate::openapi_check::check_answer(
            "POST",
            "/api/modulator/writes/resume",
            status,
            ct,
            &body,
        );
        assert_eq!(status, "200 OK", "{body}");
        wait("the halt clears", &|| halted().is_none() || posts() == 2);
        wait("the second write halts again", &|| {
            posts() == 2 && halted().is_some()
        });
        std::thread::sleep(Duration::from_secs(8));
        assert_eq!(posts(), 2, "written again while halted");
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        runner.join().unwrap();
        done.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}
