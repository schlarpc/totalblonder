//! The audio thread (SPEC §5.2, §5.4, §8.3): every track of every program produces one AC-3
//! or E-AC-3 frame per 32 ms forever, on the same presentation timeline as the video: frame `j`
//! is presented at `P0 + j · 864 000` ticks (1536 samples at 48 kHz, exactly 2880 ticks of
//! 90 kHz) and is made at that time minus Δ. Samples come from `tb-audio`'s track pipeline
//! (sample clock, loudness, limiter; silence with fades when no source plays) and are encoded
//! by `tb-ac3`, in the track's codec through [`tb_ac3::AnyEncoder`]: past construction the
//! track's code is the same for both. Audio is cheap (about 0.3 % of a core per stereo track),
//! so one thread serves all.
//!
//! # The work one input can ask for
//!
//! One thread serves all tracks, so a track that takes long makes every track of every carrier
//! late. What a live input sends is not trusted: its content is the sender's, and its decoder
//! worker may be compromised. So the work done for one feed (the live or the standby audio of
//! a track) in one 32 ms step does not depend on what the feed sends. It is bounded by
//! constants that follow from real time, in `Feed::step`:
//!
//! - at most [`DRAIN_MAX`] messages are taken from the feed's queue, each in constant time
//!   (a block is moved, not copied; one given up is freed);
//! - at most [`STEP_BLOCKS`] blocks are given to the pipeline, and the pipeline runs its
//!   stages only on blocks the sample clock can keep (`tb_audio::pipeline`);
//! - the blocks whose samples are processed hold less than [`STEP_REAL_TIME`] steps of audio
//!   plus one block: under [`STEP_SAMPLES_MAX`] samples per channel at any rate, and over any
//!   `k` steps no more than `k` such allowances plus one block (the allowance is not saved up);
//! - at most one format change takes effect, and it costs microseconds, because the
//!   resampler's kernel table comes from the thread's cache ([`Kernels`]);
//! - a kernel table is built (1 to 5 ms) for at most one feed of the whole thread per step,
//!   and for one feed at most once in [`BUILD_EVERY`] steps.
//!
//! What a feed sends beyond that waits in its backlog, which holds at most the audio the
//! sample clock's buffer can (2.5 s) in at most [`BACKLOG_BLOCKS`] blocks. Beyond the backlog
//! the oldest blocks are given up unprocessed and counted ([`Track::shed`]); the queue is
//! emptied in every step, so it never holds stale audio.
//!
//! An input on time never meets these bounds. Its blocks carry stamps inside the clock's
//! buffer, so a burst of them (after a stall of the network) holds at most the buffer's 2.5 s,
//! which the backlog takes whole; and the backlog is worked off in order at
//! [`STEP_REAL_TIME`] times real time, so a block stamped `x` after the play head is processed
//! within `x / 4`, before it is due.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError};

use tb_ac3::{AnyConfig, AnyEncoder};

/// What the encoder delays its input by ([`AnyEncoder::DELAY_SAMPLES`] at 48 kHz, the same for
/// AC-3 and E-AC-3; 562.5 ticks a sample: 5.3 ms): a frame's decoded samples are the ones it
/// was given, that much later than the frame's time stamp says. An input's blocks are put that
/// much earlier on the track's time line, so that its sound is heard at its time. (Measured
/// with the sync clip: the beep came 4 to 5 ms after its flash on every program before this,
/// with it on after.)
const ENCODER_DELAY: i64 = AnyEncoder::DELAY_SAMPLES as i64 * 1125 / 2;
use tb_audio::clock::{AudioFrame, Placement};
use tb_audio::layout::{Mixer, OutputLayout};
use tb_audio::pipeline::{InputFormat, TrackConfig, TrackPipeline};
use tb_audio::resample::{InputRate, KernelCache, KernelTable};
use tb_mux::AudioAu;
use tb_timeline::{Source, Ticks27};
use tb_ts::Stc;

use crate::carrier::CarrierMsg;
use crate::config::AudioPlan;
use crate::metrics::Counter;
use crate::time::Clock;

/// 27 MHz ticks per frame: 1536 samples at 48 kHz, in both syntaxes (E-AC-3 with six blocks,
/// A/53-6 §5.1).
pub const FRAME_TICKS: u64 = 864_000;

/// Messages taken from a feed's queue in one step, at most. It is the capacity `runtime.rs`
/// gives the queue, so a step empties what was queued when it began; a sender that refills the
/// queue while it is read cannot hold the step longer than this.
pub const DRAIN_MAX: usize = 1024;

/// Blocks of one feed given to the pipeline in one step, at most. A source on time sends 6
/// (E-AC-3's 256-sample blocks) to 32 (1 ms PCM packets) per step; this is four times that.
pub const STEP_BLOCKS: usize = 128;

/// The audio of one feed whose samples are processed in one step, in steps of real time: the
/// allowance a step adds. A source sends one step's audio per step; four lets a burst after a
/// stall be worked off before any of it is due (module documentation).
pub const STEP_REAL_TIME: u64 = 4;

/// The longest block taken, samples per channel (the decoder worker's limit). Longer blocks
/// are given up.
pub const BLOCK_MAX: usize = 16_384;

/// Samples per channel of one feed that the pipeline's stages process in one step, at most, at
/// the highest input rate (192 kHz): less than [`STEP_REAL_TIME`] steps of audio (24 576
/// samples), plus the block that uses up the allowance ([`BLOCK_MAX`]). At 48 kHz it is 22 527.
pub const STEP_SAMPLES_MAX: u64 = STEP_REAL_TIME * 192_000 * FRAME_TICKS / 27_000_000 + 16_383;

/// Blocks a feed's backlog holds, at most (as many as its queue).
pub const BACKLOG_BLOCKS: usize = 1024;

/// Steps between two kernel tables built for one feed (about a second). A source changes its
/// sampling rate with its program, not with its blocks.
pub const BUILD_EVERY: u32 = 32;

/// Decoded audio of a live input for one track: f32 planar at the input's rate, with the
/// output (presentation) time of its first sample.
pub enum LiveAudio {
    /// A source format change (or the first block).
    Format(InputFormat),
    /// A block of samples: planes, and the presentation time of the first sample.
    Block {
        /// Presentation time, process ticks.
        at: u64,
        /// One plane per input channel.
        planes: Vec<Vec<f32>>,
    },
    /// The source went away.
    Closed,
}

/// One output track.
pub struct Track {
    /// The carrier's id (for labels).
    pub carrier: crate::ids::CarrierId,
    /// The track: its program and PID.
    pub id: crate::ids::TrackId,
    /// Its program's number (for labels and logs).
    pub number: u16,
    /// Its place in the program's list, 0 first (for labels and logs only: the track is
    /// found by `id`).
    pub slot: usize,
    /// The carrier's STC offset.
    pub stc0: u64,
    /// The carrier's queue.
    pub tx: SyncSender<CarrierMsg>,
    /// The codec (for labels and logs).
    pub codec: tb_ac3::Codec,
    pipeline: TrackPipeline,
    encoder: Coder,
    /// `layout = "auto"`: the mono and stereo encoders (and 5.1 for a track that may go to
    /// 7.1) and the downmixes that feed them. The pipeline runs at the widest mode; every
    /// encoder codes every frame (so a change of mode has no gap in their overlap), and the
    /// one matching the source on air is sent.
    narrow: Option<Narrow>,
    /// An auto E-AC-3 track: its PMT changes with its mode, at the frame (SPEC §7.8).
    pmt_switch: Option<crate::on_air::TrackSwitch>,
    /// A track of a program a reload added: its frames are held back (coded, not sent)
    /// until the program is announced, so the mux never refuses them
    /// ([`crate::on_air::CarrierTables::held_out`]).
    hold: Option<(
        std::sync::Arc<crate::on_air::CarrierTables>,
        tb_psip::lineup::ProgramNumber,
    )>,
    frame: AudioFrame,
    /// Live (index 0) and standby (index 1) audio.
    feeds: [Option<Feed>; 2],
    /// The program's source decision (`SourceStats::source`: 1 live): the track follows it,
    /// so sound and picture cut together.
    follow: Option<crate::metrics::Gauge>,
    on: Source,
    next_pts: u64,
    /// Frames made.
    pub frames: Counter,
    /// The rate being sent, bit/s (an auto track's follows its mode).
    pub rate: crate::metrics::Gauge,
    /// The channels of the mode on air, LFE counted: 1, 2, 6 or 8 (7.1).
    pub channels: crate::metrics::Gauge,
    /// Frames refused by a full carrier queue.
    pub dropped: Counter,
    /// Frames the encoder failed on, sent as the pre-encoded silent frame of their mode.
    pub encode_failed: Counter,
    /// Decoded blocks of the track's inputs given up unprocessed: malformed ones, and the
    /// oldest of what an input sent beyond its backlog (module documentation). An input on
    /// time has none.
    pub shed: Counter,
    /// Times the source on air ran dry (the sample clock's count): a gap in the sound.
    pub underruns: Counter,
    /// Samples (per channel) sent as fill because the source on air had none.
    pub filled: Counter,
    /// The clock's counts when they were last added to the two above.
    seen: (u64, u64),
    /// The live input's own syncframes, when the track passes them (`crate::pass`).
    pass: Option<PassFrames>,
    /// A reload's passthrough of the track made anew (SPEC §13.4): its next syncframes
    /// (`None`: it no longer passes), taken once those it has are idle ([`PassFrames::idle`])
    /// and, for syncframes, once the statmux has granted its ceiling.
    pass_next: Option<Option<PassFrames>>,
    /// The track's ceiling in its carrier's flexible budget, transport bit/s: what it holds
    /// while it may pass (its widest mode's rate; a fixed track's rate).
    ceiling_ts: u64,
    /// The mux parameters its first frame carries: a track coded anew on its PID by a reload
    /// (another codec has another buffer, `tb_mux::AudioAu::reconfig`).
    first_reconfig: Option<tb_mux::AudioReconfig>,
}

/// A track's passed syncframes: what its gate released, and from which frame they replace
/// the encoder's ([`AudioSwitch`]). Both come on the program's 32 ms grid, which is the
/// track's own, so a passed frame goes out at the step whose PTS is its own. The encoder
/// codes every frame all the same (its state stays continuous for the switch back), and its
/// frame goes out whenever there is no passed one for the step: before a switch, after one,
/// while the program's source is not the live input, and if a passed frame did not come in
/// time (counted: `passthrough_audio_missing_total`). The codec is the track's either way
/// (the gate refuses another), so the mux's buffer and lead stay as they are: no
/// `AudioAu::reconfig`; frames of another size or rate need none (`tb_mux::AudioAu`).
pub struct PassFrames {
    rx: Receiver<crate::pass::PassAudio>,
    switches: VecDeque<tb_passthrough::AudioSwitch>,
    on: bool,
    frames: VecDeque<tb_passthrough::ReleasedFrame>,
    missing: Counter,
    /// Its gate has gone (the queue's sender dropped): nothing more comes.
    gone: bool,
}

/// Passed frames waiting at most: 16 s of them (they come about the passthrough latency less
/// `Δ` early).
const PASS_FRAMES_MAX: usize = 512;

impl PassFrames {
    /// The passed frames of a track, from `rx`; `missing` counts the steps that had none.
    pub fn new(rx: Receiver<crate::pass::PassAudio>, missing: Counter) -> Self {
        PassFrames {
            rx,
            switches: VecDeque::new(),
            on: false,
            frames: VecDeque::new(),
            missing,
            gone: false,
        }
    }

    /// Takes what the gate sent (a bounded amount), noting when the gate has gone.
    fn take(&mut self) {
        for _ in 0..DRAIN_MAX {
            match self.rx.try_recv() {
                Ok(crate::pass::PassAudio::Switch(s)) => self.switches.push_back(s),
                Ok(crate::pass::PassAudio::Frame(f)) => {
                    self.frames.push_back(f);
                    while self.frames.len() > PASS_FRAMES_MAX {
                        self.frames.pop_front();
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.gone = true;
                    break;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
            }
        }
    }

    /// Its gate has gone and it passes nothing more: it passes nothing now and has no switch
    /// left, or it has no frame left to pass. It may be dropped.
    fn idle(&mut self) -> bool {
        self.take();
        self.gone && self.switches.is_empty() && (!self.on || self.frames.is_empty())
    }

    /// The passed frame of the step presented at `pts`, if the track passes then.
    fn frame_at(&mut self, pts: u64, live: bool) -> Option<Vec<u8>> {
        use tb_passthrough::AudioSwitch;
        self.take();
        let at = |s: &AudioSwitch| match s {
            AudioSwitch::ToPassthrough { at } | AudioSwitch::ToEncoder { at } => at.0,
        };
        while self.switches.front().is_some_and(|s| at(s) <= pts as i64) {
            self.on = matches!(
                self.switches.pop_front(),
                Some(AudioSwitch::ToPassthrough { .. })
            );
        }
        while self.frames.front().is_some_and(|f| f.pts.0 < pts as i64) {
            self.frames.pop_front();
        }
        if !self.on || !live {
            return None;
        }
        match self.frames.front() {
            Some(f) if f.pts.0 == pts as i64 => self.frames.pop_front().map(|f| f.data),
            _ => {
                self.missing.inc();
                None
            }
        }
    }
}

/// The resampler kernel tables of the audio thread (one table per input rate serves every
/// track), and the thread's allowance to build one: one per step.
#[derive(Debug, Default)]
pub struct Kernels {
    cache: KernelCache,
    built: bool,
}

impl Kernels {
    /// No table yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// A new step: one table may be built in it.
    pub fn begin_step(&mut self) {
        self.built = false;
    }

    /// Tables built so far.
    pub fn builds(&self) -> u64 {
        self.cache.builds()
    }

    /// The table for `rate`: from the cache, or built now if none was built in this step and
    /// the asking feed's `wait` is over (it then waits [`BUILD_EVERY`] steps for its next).
    fn table(&mut self, rate: InputRate, wait: &mut u32) -> Option<Arc<KernelTable>> {
        if !self.cache.contains(rate) {
            if self.built || *wait > 0 {
                return None;
            }
            self.built = true;
            *wait = BUILD_EVERY;
        }
        Some(self.cache.get(rate))
    }
}

/// What one step did for one feed: the quantities its cost is made of. Every field has a bound
/// that no input can exceed (module documentation); the tests assert them under floods.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Work {
    /// Messages taken from the queue (at most [`DRAIN_MAX`]).
    pub received: usize,
    /// Blocks given to the pipeline (at most [`STEP_BLOCKS`]).
    pub blocks: usize,
    /// Samples per channel in the blocks the pipeline processed (at most
    /// [`STEP_SAMPLES_MAX`]); blocks it dropped as late or early cost none.
    pub samples: u64,
    /// Format changes applied (at most one).
    pub opens: usize,
    /// Blocks given up unprocessed.
    pub shed: u64,
    /// Of those, the ones that came with no format, or were not blocks of it.
    pub shed_unformatted: u64,
    /// The backlog when the last block was given up from it, 27 MHz ticks.
    pub shed_backlog_ticks: u64,
}

/// A block waiting in a feed's backlog, with what the feed said before it.
struct Pending {
    /// The format announced since the block before: the source is (re)opened with it first.
    open: Option<InputFormat>,
    /// The session ended since the block before.
    ended: bool,
    at: u64,
    /// The block's length in 27 MHz ticks at its rate.
    ticks: u64,
    planes: Vec<Vec<f32>>,
}

/// One input of a track: its queue, and the bounded work a step does for it.
struct Feed {
    rx: Receiver<LiveAudio>,
    /// The format of the blocks arriving now (the last announced).
    format: Option<InputFormat>,
    /// What was announced after the newest block of the backlog: a format, the session's end.
    open: Option<InputFormat>,
    ended: bool,
    backlog: VecDeque<Pending>,
    /// The audio in the backlog, 27 MHz ticks.
    backlog_ticks: u64,
    /// The audio that may still be processed, 27 MHz ticks; negative after the block that used
    /// up a step's allowance, until later steps have paid for it.
    credit: i64,
    /// Steps until a kernel table may be built for this feed again.
    build_wait: u32,
    /// The source is open in the pipeline.
    is_open: bool,
}

/// One step's allowance of audio, 27 MHz ticks.
const STEP_TICKS: i64 = (STEP_REAL_TIME * FRAME_TICKS) as i64;

impl Feed {
    fn new(rx: Receiver<LiveAudio>) -> Self {
        Feed {
            rx,
            format: None,
            open: None,
            ended: false,
            backlog: VecDeque::new(),
            backlog_ticks: 0,
            credit: 0,
            build_wait: 0,
            is_open: false,
        }
    }

    /// One step for this feed, as source `src` of `pipeline`. The work is bounded whatever
    /// the queue holds and however fast it is refilled (module documentation); each bound is
    /// a loop count or an allowance checked here before the work is done.
    fn step(&mut self, src: Source, pipeline: &mut TrackPipeline, kernels: &mut Kernels) -> Work {
        let mut work = Work::default();
        // The backlog holds what the clock's buffer can: more could not be played.
        let window = pipeline.config().clock.capacity as u64 * 1125 / 2;
        // Empty the queue: a count, not "until empty", so a fast sender cannot hold the loop.
        for _ in 0..DRAIN_MAX {
            let msg = match self.rx.try_recv() {
                Ok(msg) => msg,
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            };
            work.received += 1;
            match msg {
                LiveAudio::Format(f) => {
                    // Formats with no block between them: the last one counts.
                    self.format = Some(f);
                    self.open = Some(f);
                }
                LiveAudio::Closed => self.ended = true,
                LiveAudio::Block { at, planes } => {
                    let n = planes.first().map_or(0, Vec::len);
                    let Some(f) = self.format.filter(|f| {
                        (1..=BLOCK_MAX).contains(&n)
                            && planes.len() == f.layout.channels()
                            && planes.iter().all(|p| p.len() == n)
                    }) else {
                        // No format yet, or not a block of it.
                        work.shed += 1;
                        work.shed_unformatted += 1;
                        continue;
                    };
                    // Rounded up, so the samples processed never exceed the allowance.
                    let ticks = (n as u64 * 27_000_000).div_ceil(u64::from(f.rate.hz()));
                    self.backlog.push_back(Pending {
                        open: self.open.take(),
                        ended: std::mem::take(&mut self.ended),
                        at,
                        ticks,
                        planes,
                    });
                    self.backlog_ticks += ticks;
                    while self.backlog.len() > 1
                        && (self.backlog.len() > BACKLOG_BLOCKS || self.backlog_ticks > window)
                    {
                        work.shed_backlog_ticks = self.backlog_ticks;
                        self.shed_oldest();
                        work.shed += 1;
                    }
                }
            }
        }
        self.build_wait = self.build_wait.saturating_sub(1);
        // The allowance is per step: none of it is saved, a block's excess is carried.
        self.credit = (self.credit + STEP_TICKS).min(STEP_TICKS);
        loop {
            // What was said before the next block; or, with no block waiting, last.
            let (open, ended) = match self.backlog.front_mut() {
                Some(b) => (&mut b.open, &mut b.ended),
                None => (&mut self.open, &mut self.ended),
            };
            if std::mem::take(ended) {
                pipeline.end_session(src);
            }
            if let Some(f) = *open {
                if work.opens > 0 {
                    break;
                }
                let Some(kernel) = kernels.table(f.rate, &mut self.build_wait) else {
                    break;
                };
                if let Err(e) = pipeline.open_with(src, f, kernel) {
                    tracing::debug!("audio open: {e}");
                } else {
                    self.is_open = true;
                }
                *open = None;
                work.opens += 1;
            }
            if work.blocks >= STEP_BLOCKS || self.credit <= 0 {
                break;
            }
            let Some(b) = self.backlog.pop_front() else {
                break;
            };
            self.backlog_ticks -= b.ticks;
            work.blocks += 1;
            if !self.is_open {
                continue;
            }
            let mut refs = [&[][..]; tb_audio::layout::MAX_INPUT_CHANNELS];
            for (r, p) in refs.iter_mut().zip(&b.planes) {
                *r = p;
            }
            let refs = &refs[..b.planes.len().min(refs.len())];
            match pipeline.push(src, Ticks27(b.at as i64 - ENCODER_DELAY), refs) {
                Ok(Placement::Inside) => {
                    self.credit -= b.ticks as i64;
                    work.samples += refs.first().map_or(0, |p| p.len()) as u64;
                }
                // Late or early: no stage ran.
                Ok(_) => {}
                Err(e) => tracing::debug!("audio push: {e}"),
            }
        }
        work
    }

    /// Give up the oldest block of the backlog. What was announced before it holds for the
    /// block after it, unless that one has its own.
    fn shed_oldest(&mut self) {
        let Some(old) = self.backlog.pop_front() else {
            return;
        };
        self.backlog_ticks -= old.ticks;
        let (open, ended) = match self.backlog.front_mut() {
            Some(b) => (&mut b.open, &mut b.ended),
            None => (&mut self.open, &mut self.ended),
        };
        *open = open.or(old.open);
        *ended |= old.ended;
    }
}

/// The rates of a carrier's auto tracks, shared between the audio thread and the statmux
/// (SPEC §8.4): a track says what its source's mode needs, the statmux frees that from the
/// video pool first and only then grants it. The rates are transport bit/s.
///
/// Every track of the carrier that does not pass its input is in it, a fixed one holding
/// its rate, so a reload's change of a track (SPEC §13.4) moves rate the same way: a track
/// added has a ceiling of 0 (the budget at start had none for it) and wants its rate; one
/// taken off wants 0 and is marked as gone ([`FlexTrack::leave`]). Once it holds nothing, the
/// video hub forgets it and keeps its ceiling in its base ([`CarrierFlex::forget`]), so the
/// list holds the tracks on air and those still giving their rate back, however many reloads
/// added and took off tracks.
#[derive(Debug, Default)]
pub struct CarrierFlex {
    tracks: std::sync::RwLock<Vec<std::sync::Arc<FlexTrack>>>,
}

impl CarrierFlex {
    /// The carrier's tracks at start.
    pub fn new(tracks: Vec<FlexTrack>) -> Self {
        CarrierFlex {
            tracks: std::sync::RwLock::new(tracks.into_iter().map(std::sync::Arc::new).collect()),
        }
    }

    /// Every track, in order.
    pub fn tracks(&self) -> Vec<std::sync::Arc<FlexTrack>> {
        self.tracks
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// The share of track `id`, made for it (with no ceiling and nothing granted) if it has
    /// none; one still marked as gone is on its way again.
    pub fn place(&self, id: crate::ids::TrackId) -> std::sync::Arc<FlexTrack> {
        let mut v = self.tracks.write().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = v.iter().find(|t| t.id == id) {
            t.left.store(false, std::sync::atomic::Ordering::Relaxed);
            return t.clone();
        }
        let t = std::sync::Arc::new(FlexTrack::new(id, 0, 0));
        v.push(t.clone());
        t
    }

    /// Forgets `t` if it has gone ([`FlexTrack::leave`]) and wants and holds nothing; its
    /// ceiling, which the pool counts while it is listed, is returned for the caller's base.
    pub fn forget(&self, t: &std::sync::Arc<FlexTrack>) -> Option<u64> {
        use std::sync::atomic::Ordering::Relaxed;
        let mut v = self.tracks.write().unwrap_or_else(|e| e.into_inner());
        let gone =
            t.left.load(Relaxed) && t.want_ts.load(Relaxed) == 0 && t.granted_ts.load(Relaxed) == 0;
        let k = v
            .iter()
            .position(|x| std::sync::Arc::ptr_eq(x, t))
            .filter(|_| gone)?;
        v.remove(k);
        Some(t.ceiling_ts)
    }
}

/// One auto track's share of [`CarrierFlex`].
#[derive(Debug)]
pub struct FlexTrack {
    /// The track.
    pub id: crate::ids::TrackId,
    /// The rate of its widest mode: what the carrier's budget reserves for it.
    pub ceiling_ts: u64,
    /// What the mode of the source on air needs.
    pub want_ts: std::sync::atomic::AtomicU64,
    /// What the statmux has made room for: the track sends nothing that needs more.
    pub granted_ts: std::sync::atomic::AtomicU64,
    /// The track has been taken off ([`FlexTrack::leave`]).
    left: std::sync::atomic::AtomicBool,
}

impl FlexTrack {
    /// A track starting granted `start_ts` (its stereo rate: the slate is stereo).
    pub fn new(id: crate::ids::TrackId, ceiling_ts: u64, start_ts: u64) -> Self {
        FlexTrack {
            id,
            ceiling_ts,
            want_ts: start_ts.into(),
            granted_ts: start_ts.into(),
            left: false.into(),
        }
    }

    /// The track is taken off: once it wants and holds nothing, its share is forgotten
    /// ([`CarrierFlex::forget`]).
    pub fn leave(&self) {
        self.left.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// One coding mode of a track: its encoder, and the frame sent when the encoder fails: digital
/// silence of the same configuration, made once, so that the stream never misses a frame
/// (SPEC §6.6, §8.3).
struct Coder {
    enc: AnyEncoder,
    silent: Vec<u8>,
}

impl Coder {
    fn new(cfg: AnyConfig) -> Self {
        Coder {
            silent: cfg.silent_frame(),
            enc: AnyEncoder::new(cfg),
        }
    }

    /// The frame for `planes`, or the silent frame and the error.
    fn encode(&mut self, planes: &[&[f32]]) -> (Vec<u8>, Option<tb_ac3::InputError>) {
        match self.enc.encode_frame(planes) {
            Ok(f) => (f.to_vec(), None),
            Err(e) => (self.silent.clone(), Some(e)),
        }
    }
}

/// A narrower mode of an auto track: the downmix of the bed (5.1, or 7.1) to its channels,
/// and its coder.
struct Mode {
    mixer: Option<Mixer>,
    coder: Coder,
    out: Vec<Vec<f32>>,
}

/// The narrower coding modes of an auto track.
struct Narrow {
    mono: Mode,
    stereo: Mode,
    /// 5.1, for a track whose widest mode is 7.1: the bed's 7.1 → 5.1 downmix, the same as
    /// the 7.1 encoder's core (`Ls' = 0.707·(Ls + Lrs)`), which the limiter holds.
    five: Option<Mode>,
    /// The widest mode: 6, or 8 for a track that may go to 7.1.
    widest: usize,
    /// The mode sent last (channels: 1, 2, 6 or 8).
    on: usize,
    /// Each mode's rate, kbit/s: mono, stereo, 5.1, 7.1.
    kbps: [u32; 4],
    /// Its share of the carrier's flexible budget (none without the statmux: every mode may
    /// be sent at any time, the budget holding the ceiling).
    flex: Option<std::sync::Arc<FlexTrack>>,
    /// The rate it holds whatever its mode, transport bit/s: its ceiling while it may pass
    /// its input (what the input sends is not known before it is verified), else 0.
    hold_ts: u64,
}

impl Narrow {
    fn kbps(&self, mode: usize) -> u32 {
        match mode {
            1 => self.kbps[0],
            2 => self.kbps[1],
            3..=6 => self.kbps[2],
            _ => self.kbps[3],
        }
    }

    /// The mode to send when the source wants `want`: it, if its rate is granted; else the
    /// mode in use (whose rate is).
    fn choose(&self, want: usize) -> usize {
        let Some(t) = &self.flex else {
            return want;
        };
        use std::sync::atomic::Ordering::Relaxed;
        let need = crate::config::audio_ts_bps(self.kbps(want)).max(self.hold_ts);
        t.want_ts.store(need, Relaxed);
        if need <= t.granted_ts.load(Relaxed) {
            want
        } else {
            self.on
        }
    }
}

/// Codes the bed's frame in a narrower mode, downmixed first if the mode has fewer channels.
fn code(m: &mut Mode, planes: &[&[f32]]) -> (Vec<u8>, Option<String>) {
    let Some(mixer) = &m.mixer else {
        let (f, e) = m.coder.encode(planes);
        return (f, e.map(|e| e.to_string()));
    };
    if let Err(e) = mixer.process(planes, &mut m.out) {
        return (m.coder.silent.clone(), Some(e.to_string()));
    }
    let refs: Vec<&[f32]> = m.out.iter().map(Vec::as_slice).collect();
    let (f, e) = m.coder.encode(&refs);
    (f, e.map(|e| e.to_string()))
}

/// The coding mode for a source of `channels`: 1 stays mono, 2 stereo, up to 6 5.1, more
/// 7.1 on a track whose widest mode (`widest`) is 7.1 and 5.1 on any other. A 5.1 or stereo
/// source is never upmixed: an auto track codes it in its own mode.
fn mode_for(channels: usize, widest: usize) -> usize {
    match channels {
        1 => 1,
        2 => 2,
        3..=6 => 6,
        _ => widest,
    }
}

/// A track that cannot be set up.
#[derive(Debug, thiserror::Error)]
pub enum TrackError {
    /// The encoder configuration of one of its modes.
    #[error("{codec}: {err}")]
    Coding {
        /// The codec's name.
        codec: &'static str,
        /// Why.
        err: crate::config::CodingError,
    },
    /// The pipeline configuration.
    #[error("audio pipeline: {0}")]
    Pipeline(#[from] tb_audio::pipeline::TrackConfigError),
    /// A channel layout.
    #[error("layout: {0}")]
    Layout(#[from] tb_audio::layout::LayoutError),
}

impl Track {
    /// A track presenting frame 0 at process time `p0`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        carrier: crate::ids::CarrierId,
        plan: &AudioPlan,
        (id, number, slot): (crate::ids::TrackId, u16, usize),
        stc0: u64,
        p0: u64,
        tx: SyncSender<CarrierMsg>,
        feeds: [Option<Receiver<LiveAudio>>; 2],
        follow: Option<crate::metrics::Gauge>,
        flex: Option<std::sync::Arc<FlexTrack>>,
    ) -> Result<Track, TrackError> {
        let layout = match plan.channels {
            8 => OutputLayout::SevenPointOne,
            6 => OutputLayout::FivePointOne,
            1 => OutputLayout::Mono,
            _ => OutputLayout::Stereo,
        };
        // The one place the codec matters: the configurations (AudioPlan::encoder_config).
        let config = |channels: usize| {
            plan.encoder_config(channels)
                .map_err(|err| TrackError::Coding {
                    codec: plan.codec_name(),
                    err,
                })
        };
        let cfg = config(usize::from(plan.channels))?;
        let narrow = if plan.auto {
            use tb_audio::layout::{DownmixScaling, InputLayout, Speaker::*};
            // the pipeline's 5.1 in A/52 order, or 7.1 in the encoder's order
            let bed = if layout == OutputLayout::SevenPointOne {
                InputLayout::new(&[
                    FrontLeft,
                    FrontCenter,
                    FrontRight,
                    SideLeft,
                    SideRight,
                    BackLeft,
                    BackRight,
                    Lfe,
                ])?
            } else {
                InputLayout::new(&[FrontLeft, FrontCenter, FrontRight, SideLeft, SideRight, Lfe])?
            };
            let wide = layout == OutputLayout::SevenPointOne;
            let mode = |channels: usize| -> Result<Mode, TrackError> {
                let cfg = config(channels)?;
                let (mixer, out) = match cfg.channels() {
                    1 => (Some(OutputLayout::Mono), 1),
                    2 => (Some(OutputLayout::Stereo), 2),
                    6 if wide => (Some(OutputLayout::FivePointOne), 6),
                    _ => (None, 0),
                };
                Ok(Mode {
                    mixer: mixer.map(|o| Mixer::new(bed, o, DownmixScaling::Unscaled)),
                    coder: Coder::new(cfg),
                    out: vec![Vec::new(); out],
                })
            };
            Some(Narrow {
                mono: mode(1)?,
                stereo: mode(2)?,
                five: if wide { Some(mode(6)?) } else { None },
                widest: if wide { 8 } else { 6 },
                on: 2,
                kbps: plan.mode_kbps,
                flex,
                hold_ts: 0,
            })
        } else {
            None
        };
        let pipeline = TrackPipeline::new(TrackConfig::new(Ticks27(p0 as i64), layout))?;
        Ok(Track {
            carrier,
            id,
            number,
            slot,
            stc0,
            tx,
            codec: plan.codec,
            pipeline,
            encoder: Coder::new(cfg),
            narrow,
            pmt_switch: None,
            hold: None,
            frame: AudioFrame::new(layout),
            feeds: feeds.map(|f| f.map(Feed::new)),
            follow,
            on: Source::Slate,
            next_pts: p0,
            frames: Counter::default(),
            rate: {
                let g = crate::metrics::Gauge::default();
                g.set(
                    u64::from(if plan.auto {
                        plan.mode_kbps[1]
                    } else {
                        plan.kbps
                    }) * 1000,
                );
                g
            },
            channels: {
                let g = crate::metrics::Gauge::default();
                g.set(if plan.auto {
                    2
                } else {
                    u64::from(plan.channels)
                });
                g
            },
            dropped: Counter::default(),
            encode_failed: Counter::default(),
            shed: Counter::default(),
            underruns: Counter::default(),
            filled: Counter::default(),
            seen: (0, 0),
            pass: None,
            pass_next: None,
            ceiling_ts: if plan.auto {
                plan.ts_bps_for(6)
            } else {
                crate::config::audio_ts_bps(plan.kbps)
            },
            first_reconfig: None,
        })
    }

    /// The track's PMT follows its mode with `s` (an auto E-AC-3 track; `None` for any
    /// other, whose descriptor holds for every frame).
    pub fn with_pmt_switch(mut self, s: Option<crate::on_air::TrackSwitch>) -> Self {
        self.pmt_switch = s;
        self
    }

    /// The track's frames are held back until its program, numbered `number`, is announced
    /// on its carrier (a program a reload added).
    pub fn with_hold(
        mut self,
        tables: std::sync::Arc<crate::on_air::CarrierTables>,
        number: tb_psip::lineup::ProgramNumber,
    ) -> Self {
        self.hold = Some((tables, number));
        self
    }

    /// The track passes its live input's syncframes when its gate says so ([`PassFrames`]).
    /// While it may, it holds its ceiling in the flexible budget.
    pub fn with_pass(mut self, pass: Option<PassFrames>) -> Self {
        let hold = if pass.is_some() { self.ceiling_ts } else { 0 };
        if let Some(n) = self.narrow.as_mut() {
            n.hold_ts = hold;
        }
        self.pass = pass;
        self
    }

    /// A reload makes the track's passthrough anew (SPEC §13.4): `next`, its new syncframes,
    /// or `None` when it no longer passes. The syncframes it has go on until their gate has
    /// gone and they pass nothing more (the gate leaves through its switch to the encoder);
    /// the new ones are taken then. Opting in, the track holds its ceiling from now (an auto
    /// track keeps its mode until the statmux has granted it, SPEC §8.5) and takes the new
    /// syncframes only once it is granted; opting out, it holds the ceiling until its old
    /// syncframes are idle, and its modes take their rate from then.
    pub fn set_pass(&mut self, next: Option<PassFrames>) {
        if next.is_some()
            && let Some(n) = self.narrow.as_mut()
        {
            n.hold_ts = self.ceiling_ts;
        }
        self.pass_next = Some(next);
    }

    /// Carries out [`Track::set_pass`] once it may.
    fn pass_swap(&mut self) {
        if self.pass_next.is_none() || self.pass.as_mut().is_some_and(|p| !p.idle()) {
            return;
        }
        let granted = self
            .narrow
            .as_ref()
            .and_then(|n| n.flex.as_ref())
            .is_none_or(|t| {
                t.granted_ts.load(std::sync::atomic::Ordering::Relaxed) >= self.ceiling_ts
            });
        match self.pass_next.take() {
            Some(Some(p)) if !granted => {
                self.pass = None;
                self.pass_next = Some(Some(p));
            }
            Some(Some(p)) => self.pass = Some(p),
            _ => {
                self.pass = None;
                if let Some(n) = self.narrow.as_mut() {
                    n.hold_ts = 0;
                }
            }
        }
    }

    /// The track passes, or may pass, its input (for tests).
    #[cfg(test)]
    fn passes(&self) -> bool {
        self.pass.is_some()
    }

    /// Takes what the inputs sent: a bounded amount of work for each ([`Feed::step`]).
    fn take_live(&mut self, kernels: &mut Kernels) {
        for (feed, src) in self.feeds.iter_mut().zip([Source::Live, Source::Standby]) {
            if let Some(feed) = feed {
                let work = feed.step(src, &mut self.pipeline, kernels);
                if work.shed > 0 {
                    self.shed.add(work.shed);
                    tracing::warn!(
                        source = ?src,
                        blocks = work.shed,
                        unformatted = work.shed_unformatted,
                        backlog_ms = work.shed_backlog_ticks / 27_000,
                        backlog_blocks = feed.backlog.len(),
                        open = feed.is_open,
                        "audio blocks of an input were given up"
                    );
                }
            }
        }
    }

    fn is_open(&self, i: usize) -> bool {
        self.feeds[i].as_ref().is_some_and(|f| f.is_open)
    }

    /// Makes the next frame and queues it for the mux. `kernels` is the thread's (one for all
    /// its tracks).
    pub fn step(&mut self, kernels: &mut Kernels) {
        self.take_live(kernels);
        self.pass_swap();
        if let Some(g) = &self.follow {
            let to = match g.get() {
                1 if self.is_open(0) => Source::Live,
                2 if self.is_open(1) => Source::Standby,
                _ => Source::Slate,
            };
            if to != self.on {
                self.pipeline.switch(to, Ticks27(self.next_pts as i64));
                self.on = to;
            }
        }
        self.next_pts += FRAME_TICKS;
        let info = self.pipeline.next_frame(&mut self.frame);
        let c = self.pipeline.counters();
        self.underruns.add(c.underruns.saturating_sub(self.seen.0));
        self.filled.add(c.filled.saturating_sub(self.seen.1));
        self.seen = (c.underruns, c.filled);
        let planes = self.frame.planes();
        // The source on air decides an auto track's mode; the slate is stereo.
        let source_wants = match (&self.narrow, info.source) {
            (None, _) => 0,
            (Some(_), Source::Slate) => 2,
            (Some(n), s) => self
                .pipeline
                .format(s)
                .map_or(2, |f| mode_for(f.layout.channels(), n.widest)),
        };
        let full = {
            let (f, e) = self.encoder.encode(&planes);
            (f, e.map(|e| e.to_string()))
        };
        // A passed syncframe of this step replaces the encoder's. A track whose descriptor
        // follows its mode (an auto E-AC-3 track) sends it only once the PMT that says its
        // mode is tied to it (on_air); else the encoder's frame goes, in the mode on air.
        let live = self.on == Source::Live;
        let pts = info.pts.0.max(0) as u64;
        let mut passed = self.pass.as_mut().and_then(|p| p.frame_at(pts, live));
        if let (Some(f), Some(s), Some(n)) = (&passed, &self.pmt_switch, self.narrow.as_mut()) {
            match s.mode_of(f) {
                Some(m) if m == n.on => {}
                Some(m) if s.switch(m, &self.tx) => {
                    n.on = m;
                    self.channels.set(m as u64);
                }
                _ => passed = None,
            }
        }
        let (data, failed) = match self.narrow.as_mut() {
            None => full,
            Some(n) => {
                let mut want = n.choose(source_wants);
                if passed.is_some() {
                    // (the passed frame's mode is on air; the encoders code on)
                    want = n.on;
                }
                // The PMT that says the new mode is tied to this frame; if it cannot be sent
                // now, the mode stays for this frame.
                if want != n.on
                    && let Some(s) = &self.pmt_switch
                    && !s.switch(want, &self.tx)
                {
                    want = n.on;
                }
                if want != n.on {
                    tracing::info!(
                        carrier = self.carrier.get(),
                        program = self.number,
                        track = self.slot + 1,
                        codec = crate::config::codec_name(self.codec),
                        "audio coding mode: {} -> {} channels",
                        n.on,
                        want
                    );
                    n.on = want;
                    self.rate.set(u64::from(n.kbps(want)) * 1000);
                    self.channels.set(want as u64);
                }
                // Every encoder codes every frame, so each stays continuous.
                let m = code(&mut n.mono, &planes);
                let s = code(&mut n.stereo, &planes);
                let f = n.five.as_mut().map(|five| code(five, &planes));
                match (want, f) {
                    (1, _) => m,
                    (2, _) => s,
                    (6, Some(f)) => f,
                    _ => full,
                }
            }
        };
        if let Some(e) = failed {
            // The frame is the mode's silent one: the stream goes on (SPEC §6.6).
            self.encode_failed.inc();
            tracing::error!(
                carrier = self.carrier.get(),
                program = self.number,
                track = self.slot + 1,
                codec = crate::config::codec_name(self.codec),
                "audio encode failed, sent a silent frame: {e}"
            );
        }
        let data = passed.unwrap_or(data);
        // (a program a reload added: nothing before the mux knows it)
        if let Some((tables, number)) = &self.hold {
            if tables.held_out(*number) {
                return;
            }
            self.hold = None;
        }
        let au = AudioAu {
            data,
            pts: Stc(self.stc0 + pts),
            reconfig: self.first_reconfig.take(),
        };
        self.frames.inc();
        if self.tx.try_send(CarrierMsg::Audio(self.id, au)).is_err() {
            self.dropped.inc();
        }
    }

    /// Switches the track's source (the program's fallback decision) from presentation
    /// time `at`.
    pub fn switch(&mut self, to: Source, at: u64) {
        self.pipeline.switch(to, Ticks27(at as i64));
    }

    /// The track's metric series (`/api/metrics`), labeled by carrier, program number, place
    /// and codec.
    pub fn series(&self) -> Vec<crate::control::Series> {
        use crate::control::{Series, Value};
        let l = self.labels();
        let c = |name: &'static str, v: &Counter| Series {
            name,
            labels: l.clone(),
            value: Value::Counter(v.clone()),
        };
        let g = |name: &'static str, v: &crate::metrics::Gauge| Series {
            name,
            labels: l.clone(),
            value: Value::Gauge(v.clone()),
        };
        vec![
            c("audio_encoded_frames_total", &self.frames),
            c("audio_queue_full_total", &self.dropped),
            c("audio_encode_failed_total", &self.encode_failed),
            c("audio_input_blocks_shed_total", &self.shed),
            c("audio_underruns_total", &self.underruns),
            c("audio_fill_samples_total", &self.filled),
            g("audio_rate_bps", &self.rate),
            g("audio_channels", &self.channels),
        ]
    }

    /// The labels of its series.
    fn labels(&self) -> Vec<(&'static str, String)> {
        vec![
            ("carrier", self.carrier.to_string()),
            ("program", self.number.to_string()),
            ("track", self.slot.to_string()),
            ("codec", crate::config::codec_name(self.codec).to_owned()),
        ]
    }
}

/// A reload's change of one program's audio tracks (SPEC §13.4), for the audio thread: its
/// steps, made one at a time, each at a frame, in the order given (an order in which every
/// state between the old tracks and the new keeps the lineup's rules, among them an AC-3
/// complete main track on an ordinary service: `reload::plan`).
pub struct AudioChange {
    /// The program.
    pub program: crate::ids::ProgramId,
    /// Its number.
    pub number: tb_psip::lineup::ProgramNumber,
    /// Its carrier.
    pub carrier: crate::ids::CarrierId,
    /// The carrier's tables (each step's PMT, MGT and CVCT).
    pub tables: std::sync::Arc<crate::on_air::CarrierTables>,
    /// The carrier's queue.
    pub tx: SyncSender<CarrierMsg>,
    /// The carrier's STC offset.
    pub stc0: u64,
    /// The program's source decision, which its tracks follow.
    pub follow: Option<crate::metrics::Gauge>,
    /// The steps.
    pub steps: VecDeque<AudioStep>,
    /// Set while the change is on its way (a reload of the program's audio waits for it).
    pub busy: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// One step of an [`AudioChange`]: one track added, coded anew or taken off.
pub struct AudioStep {
    /// The track.
    pub id: crate::ids::TrackId,
    /// Its place in the program's list after the step.
    pub slot: usize,
    /// The new track's plan and its planned PMT entry (none: the track is taken off).
    pub new: Option<(AudioPlan, tb_psip::lineup::Audio)>,
    /// Whether the track is new on its PID (else it is on air and is coded anew or taken
    /// off).
    pub added: bool,
    /// The program's tracks once the step is made (planned entries).
    pub after: Vec<tb_psip::lineup::Audio>,
    /// The new track's audio from the live and standby inputs.
    pub feeds: [Option<Receiver<LiveAudio>>; 2],
    /// The track's share of the carrier's flexible budget, and the transport rate it holds
    /// after the step (with the statmux; none without).
    pub flex: Option<(std::sync::Arc<FlexTrack>, u64)>,
    /// The track's routes from the inputs before the step, retired with it (`crate::live`).
    pub retire: Vec<(crate::live::AudioWiring, u64)>,
    /// The new track, once made (by the audio thread, at the step's frame): kept while its
    /// PMT waits for room in the carrier's queue.
    pub made: Option<Box<Track>>,
}

/// Frames between two steps of a change: the PMT of one is valid (about 20 ms, SPEC §7.8)
/// well before the next is sent.
const STEP_GAP: u64 = 4;

/// What a reload sends the audio thread (SPEC §13.4).
pub enum AudioMsg {
    /// A change of one program's tracks.
    Change(AudioChange),
    /// A program added: its tracks.
    Join(AudioJoin),
    /// A program taken off: its tracks end.
    Leave(AudioLeave),
    /// A program's passthrough made anew: each track's new syncframes (SPEC §13.4).
    Pass(AudioPass),
}

/// A program's passthrough made anew by a reload, for the audio thread (SPEC §13.4): each
/// track's new syncframes, `None` for a track that does not pass ([`Track::set_pass`]).
pub struct AudioPass {
    /// The tracks, by id.
    pub tracks: Vec<(crate::ids::TrackId, Option<PassFrames>)>,
    /// Set by the reload; cleared once every track has taken its new syncframes (the old
    /// ones idle, the rate of one that opts in granted): until then a change of the
    /// program's tracks waits.
    pub busy: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// A program a reload adds, for the audio thread: its tracks are made at the first frame at
/// which the statmux has made room for each (with the statmux; at once without), and their
/// frames go to the mux, which holds them until the program is announced (its PAT and PMT
/// valid: `tb_mux::Mux::add_program`) and drops those whose time has passed by then.
pub struct AudioJoin {
    /// The program.
    pub program: crate::ids::ProgramId,
    /// Its number.
    pub number: tb_psip::lineup::ProgramNumber,
    /// Its carrier.
    pub carrier: crate::ids::CarrierId,
    /// The carrier's tables (an auto E-AC-3 track's PMT switches).
    pub tables: std::sync::Arc<crate::on_air::CarrierTables>,
    /// The carrier's queue.
    pub tx: SyncSender<CarrierMsg>,
    /// The carrier's STC offset.
    pub stc0: u64,
    /// The program's source decision, which its tracks follow.
    pub follow: Option<crate::metrics::Gauge>,
    /// Its tracks.
    pub tracks: Vec<JoinTrack>,
    /// Set while the tracks are not yet made.
    pub busy: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// One track of an [`AudioJoin`].
pub struct JoinTrack {
    /// The track.
    pub id: crate::ids::TrackId,
    /// Its place in the program's list.
    pub slot: usize,
    /// Its plan and its planned PMT entry.
    pub plan: AudioPlan,
    /// Its planned PMT entry.
    pub entry: tb_psip::lineup::Audio,
    /// Its audio from the live and standby inputs.
    pub feeds: [Option<Receiver<LiveAudio>>; 2],
    /// Its share of the carrier's flexible budget and the transport rate it needs (with the
    /// statmux): a track that may pass, its ceiling.
    pub flex: Option<(std::sync::Arc<FlexTrack>, u64)>,
    /// Its live input's syncframes, when it may pass them (`crate::pass`).
    pub pass: Option<PassFrames>,
}

/// A program a reload takes off, for the audio thread: its tracks end with its video (their
/// last frame the one presented when its last picture is, `until`), the mux is told each has
/// ended (`tb_mux::Mux::audio_done`), their routes from the inputs are retired, their rate
/// goes back once their frames have left the mux.
pub struct AudioLeave {
    /// The program.
    pub program: crate::ids::ProgramId,
    /// The presentation time (process time) the tracks end at: set by the video hub when it
    /// ends the program's video (0 until then: the tracks go on).
    pub until: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// The carrier's queue.
    pub tx: SyncSender<CarrierMsg>,
    /// Its tracks' routes from the inputs.
    pub retire: Vec<(crate::live::AudioWiring, u64)>,
    /// The carrier's flexible audio budget (with the statmux): the tracks' rate goes back.
    pub flex: Option<std::sync::Arc<CarrierFlex>>,
}

/// The audio thread's part of reloads: the changes on their way and when each may step next.
struct Changes {
    rx: Receiver<AudioMsg>,
    on: Vec<(AudioChange, u64)>,
    /// Programs added whose tracks are not yet made.
    joins: Vec<AudioJoin>,
    /// Programs taken off whose tracks have not yet ended.
    leaves: Vec<AudioLeave>,
    /// Passthrough made anew that some track has not yet taken ([`AudioPass::busy`]).
    passes: Vec<(
        Vec<crate::ids::TrackId>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    )>,
    /// Tracks whose end the mux has not yet been told of (its queue was full).
    done: Vec<(SyncSender<CarrierMsg>, crate::ids::TrackId)>,
    /// Rates to give back once the frames at the old rate have left the mux: (from the
    /// presentation time, the track's share, the rate).
    release: Vec<(u64, std::sync::Arc<FlexTrack>, u64)>,
    series: Option<crate::control::SeriesGroup>,
}

impl Changes {
    /// Takes the reloads' new changes and makes each one's next step, at frame `j` (at
    /// presentation time `pts`; `delay` is Δ).
    fn step(&mut self, tracks: &mut Vec<Track>, j: u64, pts: u64, delay: u64) {
        use std::sync::atomic::Ordering::Relaxed;
        while let Ok(m) = self.rx.try_recv() {
            match m {
                AudioMsg::Change(c) => self.on.push((c, j)),
                AudioMsg::Join(c) => self.joins.push(c),
                AudioMsg::Leave(c) => self.leaves.push(c),
                AudioMsg::Pass(c) => {
                    self.passes
                        .push((c.tracks.iter().map(|(id, _)| *id).collect(), c.busy));
                    for (id, frames) in c.tracks {
                        match tracks.iter_mut().find(|t| t.id == id) {
                            Some(t) => t.set_pass(frames),
                            None => tracing::warn!(
                                program = id.program.get(),
                                pid = id.pid.get(),
                                "passthrough made anew: no such track on the audio thread"
                            ),
                        }
                    }
                }
            }
        }
        // (passthrough made anew is done once no track of it has a swap still to make)
        self.passes.retain(|(ids, busy)| {
            let waits = tracks
                .iter()
                .any(|t| ids.contains(&t.id) && t.pass_next.is_some());
            if !waits {
                busy.store(false, Relaxed);
            }
            waits
        });
        // (a program's tracks end with its video: at the frame its last picture is shown)
        let mut i = 0;
        while i < self.leaves.len() {
            let until = self.leaves[i].until.load(Relaxed);
            if until != 0 && pts >= until {
                let c = self.leaves.remove(i);
                self.leave(tracks, c, pts);
            } else {
                i += 1;
            }
        }
        self.done
            .retain(|(tx, id)| tx.try_send(CarrierMsg::AudioDone(*id)).is_err());
        self.join(tracks, pts);
        // (a frame made now is presented at `pts`: the old frames, presented by `due`, have
        // left the mux once `pts - delay >= due`)
        self.release.retain(|(due, t, ts)| {
            if pts.saturating_sub(delay) >= *due {
                t.want_ts.store(*ts, Relaxed);
                false
            } else {
                true
            }
        });
        for (c, next) in self.on.iter_mut() {
            if j < *next {
                continue;
            }
            let last = c.steps.len() == 1;
            let Some(st) = c.steps.front_mut() else {
                continue;
            };
            let at = tracks.iter().position(|t| t.id == st.id);
            let old_ts = st.flex.as_ref().map(|(t, _)| t.granted_ts.load(Relaxed));
            // a step that needs more rate waits until the statmux has made room (SPEC §8.5)
            if let (Some((t, need)), Some(old)) = (&st.flex, old_ts)
                && *need > old
            {
                t.want_ts.store(*need, Relaxed);
                if t.granted_ts.load(Relaxed) < *need {
                    continue;
                }
            }
            // (the carrier's table slot first: the track is made at the frame its step goes
            // at, never one that waits for the slot, `on_air`)
            let Some(tag) = c.tables.reserve() else {
                continue;
            };
            let made = match &st.new {
                Some((plan, entry)) => {
                    let track = match st.made.take() {
                        Some(t) => Ok(*t),
                        None => Track::new(
                            c.carrier,
                            plan,
                            (st.id, c.number.get(), st.slot),
                            c.stc0,
                            pts,
                            c.tx.clone(),
                            std::mem::take(&mut st.feeds),
                            c.follow.clone(),
                            st.flex.as_ref().map(|(t, _)| t.clone()),
                        ),
                    };
                    let mut track = match track {
                        Ok(t) => t,
                        Err(e) => {
                            // (checked by the reload before: not met)
                            tracing::error!(program = c.number.get(), "audio track: {e}");
                            c.tables.release(tag);
                            c.steps.pop_front();
                            continue;
                        }
                    };
                    let cfg = tb_mux_audio_config(plan, st.id.pid);
                    track.first_reconfig = (!st.added).then(|| tb_mux::AudioReconfig::of(&cfg));
                    track = track.with_pmt_switch(crate::on_air::TrackSwitch::for_track(
                        c.tables.clone(),
                        plan,
                        &entry.codec,
                        st.id,
                        c.number,
                    ));
                    let mode = crate::on_air::mode_codec(plan, &entry.codec, 2);
                    let step = if st.added {
                        crate::on_air::TrackStep::Add(cfg)
                    } else {
                        crate::on_air::TrackStep::Change(st.id.pid)
                    };
                    if !c.tables.switch_track(
                        c.program,
                        c.number,
                        step,
                        st.after.clone(),
                        mode,
                        last,
                        (Some(tag), &c.tx),
                    ) {
                        c.tables.release(tag);
                        st.made = Some(Box::new(track));
                        continue;
                    }
                    Some(track)
                }
                None => {
                    if !c.tables.switch_track(
                        c.program,
                        c.number,
                        crate::on_air::TrackStep::Remove(st.id.pid),
                        st.after.clone(),
                        None,
                        last,
                        (Some(tag), &c.tx),
                    ) {
                        c.tables.release(tag);
                        continue;
                    }
                    None
                }
            };
            // the old track goes (its series, its routes, its rate once its frames have left)
            if let Some(i) = at {
                let old = tracks.remove(i);
                if let Some(g) = &self.series {
                    let l = old.labels();
                    g.retire(|x| x == l.as_slice());
                }
            }
            for (w, id) in st.retire.drain(..) {
                w.retire(id);
            }
            if let (Some((t, need)), Some(old)) = (&st.flex, old_ts)
                && *need <= old
            {
                // (the frames at the old rate are presented by `pts`)
                self.release.push((pts, t.clone(), *need));
            }
            if st.new.is_none()
                && let Some((t, _)) = &st.flex
            {
                t.leave();
            }
            if let Some(t) = made {
                if let Some(g) = &self.series {
                    g.add(t.series());
                }
                tracing::info!(
                    carrier = c.carrier.get(),
                    program = c.number.get(),
                    pid = st.id.pid.get(),
                    "audio track {} on air from this frame",
                    if st.added { "added" } else { "coded anew" }
                );
                let at = at.unwrap_or(tracks.len()).min(tracks.len());
                tracks.insert(at, t);
            } else {
                tracing::info!(
                    carrier = c.carrier.get(),
                    program = c.number.get(),
                    pid = st.id.pid.get(),
                    "audio track taken off after its last frame"
                );
            }
            c.steps.pop_front();
            *next = j + STEP_GAP;
        }
        self.on.retain(|(c, _)| {
            let going = !c.steps.is_empty();
            if !going {
                c.busy.store(false, Relaxed);
            }
            going
        });
    }
}

impl Changes {
    /// A program taken off: its tracks go now (their last frame was the one before), the mux
    /// is told, their routes and series retired, their rate given back once their frames
    /// have left the mux (by `pts`).
    fn leave(&mut self, tracks: &mut Vec<Track>, c: AudioLeave, pts: u64) {
        use std::sync::atomic::Ordering::Relaxed;
        let (gone, kept): (Vec<Track>, Vec<Track>) = std::mem::take(tracks)
            .into_iter()
            .partition(|t| t.id.program == c.program);
        *tracks = kept;
        for t in gone {
            if c.tx.try_send(CarrierMsg::AudioDone(t.id)).is_err() {
                self.done.push((c.tx.clone(), t.id));
            }
            if let Some(g) = &self.series {
                let l = t.labels();
                g.retire(|x| x == l.as_slice());
            }
            if let Some(ft) = c
                .flex
                .as_ref()
                .and_then(|f| f.tracks().into_iter().find(|x| x.id == t.id))
            {
                ft.want_ts.store(0, Relaxed);
                ft.leave();
                self.release.push((pts, ft, 0));
            }
        }
        for (w, id) in c.retire {
            w.retire(id);
        }
        // (a join of the program not yet made is given up, and a change of its tracks still on
        // its way: the program is gone)
        self.joins.retain(|j| {
            let keep = j.program != c.program;
            if !keep {
                j.busy.store(false, Relaxed);
            }
            keep
        });
        self.on.retain(|(x, _)| {
            let keep = x.program != c.program;
            if !keep {
                x.busy.store(false, Relaxed);
            }
            keep
        });
        tracing::info!(
            program = c.program.get(),
            "audio tracks of a program taken off ended"
        );
    }

    /// Makes the tracks of each program added whose rate the statmux has made room for.
    fn join(&mut self, tracks: &mut Vec<Track>, pts: u64) {
        use std::sync::atomic::Ordering::Relaxed;
        let mut i = 0;
        while i < self.joins.len() {
            let c = &mut self.joins[i];
            // (each track's rate first, SPEC §8.5: it is granted once video has been lowered)
            let mut room = true;
            for t in &c.tracks {
                if let Some((ft, need)) = &t.flex {
                    if ft.want_ts.load(Relaxed) < *need {
                        ft.want_ts.store(*need, Relaxed);
                    }
                    if ft.granted_ts.load(Relaxed) < *need {
                        room = false;
                    }
                }
            }
            if !room {
                i += 1;
                continue;
            }
            let c = self.joins.remove(i);
            for t in c.tracks {
                let made = Track::new(
                    c.carrier,
                    &t.plan,
                    (t.id, c.number.get(), t.slot),
                    c.stc0,
                    pts,
                    c.tx.clone(),
                    t.feeds,
                    c.follow.clone(),
                    t.flex.as_ref().map(|(ft, _)| ft.clone()),
                );
                match made {
                    Ok(track) => {
                        let track = track
                            .with_pass(t.pass)
                            .with_pmt_switch(crate::on_air::TrackSwitch::for_track(
                                c.tables.clone(),
                                &t.plan,
                                &t.entry.codec,
                                t.id,
                                c.number,
                            ))
                            .with_hold(c.tables.clone(), c.number);
                        if let Some(g) = &self.series {
                            g.add(track.series());
                        }
                        tracks.push(track);
                    }
                    Err(e) => tracing::error!(program = c.number.get(), "audio track: {e}"),
                }
            }
            c.busy.store(false, Relaxed);
            tracing::info!(
                carrier = c.carrier.get(),
                program = c.number.get(),
                "audio tracks of a program added made"
            );
        }
    }
}

/// The mux's configuration of a track of `plan` on `pid`.
pub fn tb_mux_audio_config(plan: &AudioPlan, pid: tb_ts::Pid) -> tb_mux::AudioConfig {
    match plan.codec {
        tb_ac3::Codec::Eac3 => tb_mux::AudioConfig::eac3(pid),
        _ => tb_mux::AudioConfig::ac3(pid),
    }
}

/// Runs every track until the clock stops (or, offline, until the presentation time `end`):
/// frame `j` of all tracks is made at `p0 + j · FRAME_TICKS − delay`.
///
/// A reload's changes of a program's tracks come on `changes` ([`AudioChange`]); the tracks'
/// series are added to and retired from `series` as tracks come and go.
pub fn run(
    mut tracks: Vec<Track>,
    (p0, delay, end): (u64, u64, Option<u64>),
    clock: &dyn Clock,
    changes: Option<Receiver<AudioMsg>>,
    series: Option<crate::control::SeriesGroup>,
) {
    let mut j: u64 = 0;
    let mut kernels = Kernels::new();
    let mut changes = changes.map(|rx| Changes {
        rx,
        on: Vec::new(),
        joins: Vec::new(),
        leaves: Vec::new(),
        passes: Vec::new(),
        done: Vec::new(),
        release: Vec::new(),
        series,
    });
    loop {
        let pts = p0 + j * FRAME_TICKS;
        if end.is_some_and(|e| pts >= e) || !clock.sleep_until(pts.saturating_sub(delay)) {
            return;
        }
        if let Some(c) = changes.as_mut() {
            c.step(&mut tracks, j, pts, delay);
        }
        kernels.begin_step();
        for t in &mut tracks {
            t.step(&mut kernels);
        }
        j += 1;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]
mod tests {
    use super::*;
    use std::sync::mpsc::sync_channel;
    use tb_audio::layout::InputLayout;

    const P0: u64 = 270_000_000;

    /// The track of these tests: program 1's first, on PID 0x34.
    fn t0() -> (crate::ids::TrackId, u16, usize) {
        let pid = tb_ts::Pid::new(0x34).unwrap();
        let program = crate::ids::ProgramId::new(1);
        (crate::ids::TrackId { program, pid }, 1, 0)
    }

    fn pipeline() -> TrackPipeline {
        TrackPipeline::new(TrackConfig::new(Ticks27(P0 as i64), OutputLayout::Stereo)).unwrap()
    }

    fn format(hz: u32, channels: usize) -> InputFormat {
        InputFormat {
            rate: InputRate::new(hz).unwrap(),
            layout: InputLayout::default_for(channels).unwrap(),
        }
    }

    fn block(at: u64, n: usize, channels: usize) -> LiveAudio {
        LiveAudio::Block {
            at,
            planes: vec![vec![0.125; n]; channels],
        }
    }

    /// The audio plans of a program with these tracks, as the configuration makes them. When
    /// every track is E-AC-3 a German AC-3 track goes last: the AC-3 main service
    /// service_type 0x02 needs (A/53-3 §5.1.3.1).
    fn plans(audio: &str) -> Vec<AudioPlan> {
        let ac3 = if audio.matches('{').count() == audio.matches("\"eac3\"").count() {
            ", { language = \"deu\" }"
        } else {
            ""
        };
        let text = format!(
            "[[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n[[carrier.program]]\nnumber = 1\nid = \"s\"\nshort_name = \"S\"\nvirtual_channel = \"20.1\"\nsource_id = 1\nvideo = {{ format = \"480i\", max_kbps = 4000 }}\naudio = [ {audio}{ac3} ]\n"
        );
        let mut p = crate::config::load(&text).unwrap();
        p.carriers.remove(0).programs.remove(0).audio
    }

    /// The frames a track sends in `n` steps with no input (the slate's silence).
    fn frames_of(plan: &AudioPlan, n: usize) -> Vec<Vec<u8>> {
        let (tx, rx) = sync_channel(n);
        let mut t = Track::new(
            crate::ids::CarrierId::new(1),
            plan,
            t0(),
            0,
            P0,
            tx,
            [None, None],
            None,
            None,
        )
        .unwrap();
        let mut kernels = Kernels::new();
        for _ in 0..n {
            t.step(&mut kernels);
        }
        assert_eq!(t.frames.get(), n as u64);
        rx.try_iter()
            .map(|m| match m {
                CarrierMsg::Audio(_, au) => au.data,
                _ => panic!("not audio"),
            })
            .collect()
    }

    /// A passing track sends the gate's frames from its switch to passthrough to its switch
    /// back, each at its own PTS, and the encoder's otherwise; only while the program's live
    /// input is on air; a passed frame that did not come in time is the encoder's, counted.
    #[test]
    fn passed_frames_replace_the_encoders_between_the_switches() {
        use crate::pass::PassAudio;
        use tb_passthrough::{AudioSwitch, ReleasedFrame};
        let plan = &plans("{ rate_kbps = 192 }")[0];
        let (tx, rx) = sync_channel(64);
        let (ptx, prx) = sync_channel(64);
        let source = crate::metrics::Gauge::default();
        source.set(1);
        let (ltx, lrx) = sync_channel(16);
        let missing = Counter::default();
        let mut t = Track::new(
            crate::ids::CarrierId::new(1),
            plan,
            t0(),
            0,
            P0,
            tx,
            [Some(lrx), None],
            Some(source.clone()),
            None,
        )
        .unwrap()
        .with_pass(Some(PassFrames::new(prx, missing.clone())));
        ltx.try_send(LiveAudio::Format(format(48_000, 2))).unwrap();
        let f = FRAME_TICKS;
        let at = |j: u64| Ticks27((P0 + j * f) as i64);
        // passed from frame 3 to frame 7 (not 7), frame 5 missing
        ptx.try_send(PassAudio::Switch(AudioSwitch::ToPassthrough { at: at(3) }))
            .unwrap();
        for j in [3u64, 4, 6] {
            ptx.try_send(PassAudio::Frame(ReleasedFrame {
                data: vec![j as u8; 7],
                pts: at(j),
            }))
            .unwrap();
        }
        ptx.try_send(PassAudio::Switch(AudioSwitch::ToEncoder { at: at(7) }))
            .unwrap();
        let mut kernels = Kernels::new();
        for _ in 0..10 {
            t.step(&mut kernels);
        }
        let sent: Vec<Vec<u8>> = rx
            .try_iter()
            .map(|m| match m {
                CarrierMsg::Audio(_, au) => au.data,
                _ => panic!("not audio"),
            })
            .collect();
        let passed: Vec<usize> = (0..10).filter(|&j| sent[j].len() == 7).collect();
        assert_eq!(passed, vec![3, 4, 6]);
        assert_eq!(missing.get(), 1);
        // the slate on air: the encoder's frames even while passing
        let (tx, rx) = sync_channel(64);
        let (ptx, prx) = sync_channel(64);
        source.set(3);
        let mut t = Track::new(
            crate::ids::CarrierId::new(1),
            plan,
            t0(),
            0,
            P0,
            tx,
            [None, None],
            Some(source),
            None,
        )
        .unwrap()
        .with_pass(Some(PassFrames::new(prx, Counter::default())));
        ptx.try_send(PassAudio::Switch(AudioSwitch::ToPassthrough { at: at(0) }))
            .unwrap();
        ptx.try_send(PassAudio::Frame(ReleasedFrame {
            data: vec![0; 7],
            pts: at(0),
        }))
        .unwrap();
        t.step(&mut kernels);
        assert!(rx.try_iter().all(|m| match m {
            CarrierMsg::Audio(_, au) => au.data.len() == 768,
            _ => false,
        }));
    }

    /// A reload opts a track into passthrough and out of it (SPEC §13.4). Opting in, an auto
    /// track wants its ceiling at once, and takes the new syncframes only once the statmux has
    /// granted it; opting out, it passes and holds its ceiling until its gate has gone and
    /// left passthrough, and its modes take their rate from then.
    #[test]
    fn a_track_opts_in_once_granted_and_out_once_its_gate_is_gone() {
        use crate::pass::PassAudio;
        use std::sync::atomic::Ordering::Relaxed;
        use tb_passthrough::{AudioSwitch, ReleasedFrame};
        let plan = &plans("{ layout = \"auto\", rate_kbps = 384 }")[0];
        let (ceiling, stereo) = (plan.ts_bps_for(6), plan.ts_bps_for(2));
        let flex = std::sync::Arc::new(FlexTrack::new(t0().0, ceiling, stereo));
        let (tx, rx) = sync_channel(256);
        let source = crate::metrics::Gauge::default();
        source.set(1);
        let (ltx, lrx) = sync_channel(16);
        let mut t = Track::new(
            crate::ids::CarrierId::new(1),
            plan,
            t0(),
            0,
            P0,
            tx,
            [Some(lrx), None],
            Some(source),
            Some(flex.clone()),
        )
        .unwrap()
        .with_pass(None);
        ltx.try_send(LiveAudio::Format(format(48_000, 2))).unwrap();
        let mut kernels = Kernels::new();
        let at = |j: u64| Ticks27((P0 + j * FRAME_TICKS) as i64);
        let sizes = |rx: &Receiver<CarrierMsg>| -> Vec<usize> {
            rx.try_iter()
                .map(|m| match m {
                    CarrierMsg::Audio(_, au) => au.data.len(),
                    _ => panic!("not audio"),
                })
                .collect()
        };
        t.step(&mut kernels);
        assert_eq!(flex.want_ts.load(Relaxed), stereo);
        // opting in: the gate passes from frame 2 on
        let (ptx, prx) = sync_channel(64);
        ptx.try_send(PassAudio::Switch(AudioSwitch::ToPassthrough { at: at(2) }))
            .unwrap();
        for j in 2..12u64 {
            ptx.try_send(PassAudio::Frame(ReleasedFrame {
                data: vec![j as u8; 7],
                pts: at(j),
            }))
            .unwrap();
        }
        t.set_pass(Some(PassFrames::new(prx, Counter::default())));
        for _ in 0..3 {
            t.step(&mut kernels);
        }
        assert_eq!(flex.want_ts.load(Relaxed), ceiling, "it wants its ceiling");
        assert!(!t.passes(), "not before the ceiling is granted");
        assert!(sizes(&rx).iter().all(|&n| n == 768));
        flex.granted_ts.store(ceiling, Relaxed);
        for _ in 0..3 {
            t.step(&mut kernels);
        }
        assert!(t.passes());
        assert_eq!(sizes(&rx), vec![7, 7, 7], "frames 4 to 6 passed");
        // opting out: it passes on, holding its ceiling, until its gate leaves and goes
        t.set_pass(None);
        t.step(&mut kernels);
        assert_eq!(sizes(&rx), vec![7]);
        assert_eq!(flex.want_ts.load(Relaxed), ceiling);
        ptx.try_send(PassAudio::Switch(AudioSwitch::ToEncoder { at: at(9) }))
            .unwrap();
        drop(ptx);
        for _ in 0..4 {
            t.step(&mut kernels);
        }
        assert!(!t.passes());
        assert_eq!(
            sizes(&rx),
            vec![7, 768, 768, 768],
            "frame 8 passed, then the encoder"
        );
        assert_eq!(flex.want_ts.load(Relaxed), stereo, "its mode's rate again");
    }

    /// Each codec and layout sends frames of its configuration: the codec, the channels, the
    /// size of its rate. An `auto` track on the slate sends its stereo mode, in 2/0, in either
    /// codec.
    #[test]
    fn tracks_send_their_codec() {
        use tb_ac3::Codec::{Ac3, Eac3};
        let plans = plans(
            "{ rate_kbps = 192 }, \
             { language = \"spa\", codec = \"eac3\", layout = \"5.1\", rate_kbps = 500 }, \
             { language = \"fra\", codec = \"eac3\", layout = \"auto\", rate_kbps = 448 }",
        );
        let ac3_auto = &self::plans("{ layout = \"auto\", rate_kbps = 384 }")[0];
        for (plan, codec, acmod, lfe, bytes) in [
            (&plans[0], Ac3, 2, false, 768),
            (&plans[1], Eac3, 7, true, 2000),
            (&plans[2], Eac3, 2, false, 768),
            (ac3_auto, Ac3, 2, false, 768),
        ] {
            let frames = frames_of(plan, 20);
            assert_eq!(frames.len(), 20);
            for f in &frames {
                let i = tb_ac3::inspect::inspect(f).unwrap();
                assert_eq!(
                    (i.codec, i.acmod, i.lfeon, i.frame_bytes, f.len()),
                    (codec, acmod, lfe, bytes, bytes),
                    "{plan:?}"
                );
                assert_eq!(tb_ac3::broadcast::check(&i), Ok(()));
            }
        }
    }

    /// An `auto` track on a live source that is 5.1 and then stereo: it sends its 5.1 mode and
    /// then its stereo mode, at their rates and in their acmods, in either codec (the E-AC-3
    /// track's PMT follows, `crate::on_air`). With ffmpeg on the path, the frames of each are
    /// decoded strictly, every one of them.
    #[test]
    fn an_auto_track_follows_a_live_source() {
        use tb_ac3::Codec::{Ac3, Eac3};
        for (audio, codec) in [
            (
                "{ codec = \"eac3\", layout = \"auto\", rate_kbps = 448 }",
                Eac3,
            ),
            ("{ layout = \"auto\", rate_kbps = 448 }", Ac3),
        ] {
            let plan = &plans(audio)[0];
            let (tx, rx) = sync_channel(1024);
            let (ltx, lrx) = sync_channel(DRAIN_MAX);
            let follow = crate::metrics::Gauge::default();
            follow.set(1);
            let mut t = Track::new(
                crate::ids::CarrierId::new(1),
                plan,
                t0(),
                0,
                P0,
                tx,
                [Some(lrx), None],
                Some(follow),
                None,
            )
            .unwrap();
            let mut kernels = Kernels::new();
            let mut rng = tb_audio::signal::Rng(5);
            let mut channels = 6;
            let mut made = 0u64;
            let origin = P0 + 13_500_000;
            ltx.try_send(LiveAudio::Format(format(48_000, channels)))
                .unwrap();
            const STEPS: u64 = 200;
            for j in 0..STEPS {
                if j == 100 {
                    channels = 2;
                    ltx.try_send(LiveAudio::Format(format(48_000, channels)))
                        .unwrap();
                }
                // 1024-sample blocks, up to half a second ahead of the play head.
                let head = P0 + j * FRAME_TICKS;
                while origin + made * 27_000_000 / 48_000 < head + 13_500_000 {
                    let planes = (0..channels)
                        .map(|_| {
                            (0..1024)
                                .map(|_| rng.uniform() as f32 * 0.5 - 0.25)
                                .collect()
                        })
                        .collect();
                    let at = origin + made * 27_000_000 / 48_000;
                    ltx.try_send(LiveAudio::Block { at, planes }).unwrap();
                    made += 1024;
                }
                t.step(&mut kernels);
            }
            let frames: Vec<Vec<u8>> = rx
                .try_iter()
                .map(|m| match m {
                    CarrierMsg::Audio(_, au) => au.data,
                    _ => panic!("not audio"),
                })
                .collect();
            assert_eq!(frames.len(), STEPS as usize);
            let info: Vec<_> = frames
                .iter()
                .map(|f| tb_ac3::inspect::inspect(f).unwrap())
                .collect();
            for (j, i) in info.iter().enumerate() {
                assert_eq!(i.codec, codec);
                assert_eq!(tb_ac3::broadcast::check(i), Ok(()));
                let (acmod, bytes) = match j {
                    20..=95 => (7, 1792),
                    110.. => (2, 768),
                    _ => continue,
                };
                assert_eq!(
                    (i.acmod, i.frame_bytes),
                    (acmod, bytes),
                    "{codec:?} frame {j}"
                );
            }
            assert_eq!(t.rate.get(), 192_000);
            assert_eq!(t.encode_failed.get(), 0);
            if std::process::Command::new("ffmpeg")
                .arg("-version")
                .output()
                .is_err()
            {
                {
                    let why = String::from("ffmpeg not found: decode skipped");
                    assert!(
                        std::env::var_os("TB_ALLOW_SKIP").is_some(),
                        "this test cannot run here: {why} (TB_ALLOW_SKIP=1 lets it skip)"
                    );
                    eprintln!("SKIPPED, NOT A PASS: {why}")
                };
                continue;
            }
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("track.bin");
            std::fs::write(&path, frames.concat()).unwrap();
            let format = if codec == Eac3 { "eac3" } else { "ac3" };
            let out = std::process::Command::new("ffmpeg")
                .args(["-nostdin", "-v", "error", "-err_detect"])
                .arg("crccheck+bitstream+buffer+explode")
                .args(["-xerror", "-f", format, "-i"])
                .arg(&path)
                .args(["-ac", "2", "-f", "s16le", "-"])
                .output()
                .unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success() && err.is_empty(), "{codec:?}: {err}");
            // Every frame decoded: 1536 samples of two 16-bit channels each.
            assert_eq!(out.stdout.len(), frames.len() * 1536 * 4, "{codec:?}");
        }
    }

    /// An encoder that fails sends its configuration's silent frame instead: the stream goes
    /// on.
    #[test]
    fn a_failed_encode_sends_the_silent_frame() {
        let plan = &plans("{ codec = \"eac3\", layout = \"5.1\", rate_kbps = 384 }")[0];
        let cfg = plan.encoder_config(6).unwrap();
        let mut c = Coder::new(cfg);
        let short = [0.0f32; 100];
        let (f, e) = c.encode(&[&short[..]]);
        assert!(e.is_some());
        assert_eq!(f, cfg.silent_frame());
        assert_eq!(tb_ac3::inspect::inspect(&f).unwrap().frame_bytes, 1536);
    }

    /// The bounds of the module documentation, for the work of one step at `hz`.
    fn assert_bounded(work: Work, hz: u32, n: usize) {
        assert!(work.received <= DRAIN_MAX, "{work:?}");
        assert!(work.blocks <= STEP_BLOCKS, "{work:?}");
        assert!(work.opens <= 1, "{work:?}");
        assert!(work.samples <= STEP_SAMPLES_MAX, "{work:?}");
        // Less than four steps of audio at the rate, and the block that used the allowance up.
        let allowance = STEP_REAL_TIME * u64::from(hz) * FRAME_TICKS / 27_000_000;
        assert!(work.samples < allowance + n as u64, "{hz} Hz: {work:?}");
    }

    /// A feed that fills its queue in every step, with blocks of 1 to 16 384 samples stamped
    /// inside the clock's buffer, far ahead and back in turn, or stale: the stages process
    /// what the allowance says and no more, in one step and over many; the queue is emptied;
    /// what is not processed is counted. The pipeline's own count of the samples its stages
    /// were given is the witness.
    #[test]
    fn a_flood_is_worked_at_the_allowance() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Stamps {
            Inside,
            FarAndBack,
            Stale,
        }
        const STEPS: u64 = 40;
        for (hz, n) in [
            (48_000, 1),
            (48_000, 256),
            (48_000, 16_384),
            (8_000, 16_384),
            (192_000, 1024),
            (192_000, 16_384),
        ] {
            for stamps in [Stamps::Inside, Stamps::FarAndBack, Stamps::Stale] {
                let what = format!("{hz} Hz, {n} samples, {stamps:?}");
                let (tx, rx) = sync_channel(DRAIN_MAX);
                let mut feed = Feed::new(rx);
                let mut p = pipeline();
                let mut kernels = Kernels::new();
                let mut frame = AudioFrame::new(OutputLayout::Stereo);
                tx.try_send(LiveAudio::Format(format(hz, 2))).unwrap();
                let (mut sent, mut shed, mut blocks, mut most) = (0u64, 0u64, 0u64, 0u64);
                for j in 0..STEPS {
                    let head = P0 + j * FRAME_TICKS;
                    let mut k = 0u64;
                    loop {
                        let at = match stamps {
                            Stamps::Inside => head + 13_500_000,
                            Stamps::FarAndBack => head + (k % 2) * 64_800_000,
                            Stamps::Stale => head.saturating_sub(81_000_000 + k),
                        };
                        if tx.try_send(block(at, n, 2)).is_err() {
                            break;
                        }
                        k += 1;
                    }
                    sent += k;
                    let before = p.processed(Source::Live);
                    kernels.begin_step();
                    let work = feed.step(Source::Live, &mut p, &mut kernels);
                    assert_bounded(work, hz, n);
                    assert_eq!(p.processed(Source::Live) - before, work.samples, "{what}");
                    // The queue was emptied, and the backlog holds what the clock could.
                    assert!(feed.rx.try_recv().is_err(), "{what}");
                    assert!(feed.backlog.len() <= BACKLOG_BLOCKS, "{what}");
                    assert!(feed.backlog.len() == 1 || feed.backlog_ticks <= 67_500_000);
                    shed += work.shed;
                    blocks += work.blocks as u64;
                    most = most.max(work.samples);
                    p.next_frame(&mut frame);
                }
                // Every block is processed, waiting, or counted.
                assert_eq!(sent, blocks + feed.backlog.len() as u64 + shed, "{what}");
                assert!(shed > 0, "{what}");
                assert!(
                    feed.is_open,
                    "{what}: the format outlives the blocks given up"
                );
                // Over many steps: the allowance of each, and one block.
                let done = p.processed(Source::Live);
                let allowance = STEP_REAL_TIME * u64::from(hz) * FRAME_TICKS / 27_000_000;
                assert!(done < STEPS * allowance + n as u64, "{what}: {done}");
                if stamps == Stamps::Stale {
                    assert_eq!(done, 0, "{what}: stale blocks reach no stage");
                } else if n > 1 {
                    // The allowance is used: the bound is not kept by doing nothing.
                    assert!(done > (STEPS - 1) * allowance / 2, "{what}: {done}");
                    assert!(most >= allowance.min(n as u64), "{what}: {most}");
                }
            }
        }
    }

    /// A source that changes its channel count with every block (the audit's trigger) and
    /// repeats its announcements: one format change takes effect per step, and the kernel
    /// table of its rate is built once for all of them.
    #[test]
    fn format_flips_open_once_a_step() {
        let (tx, rx) = sync_channel(DRAIN_MAX);
        let mut feed = Feed::new(rx);
        let mut p = pipeline();
        let mut kernels = Kernels::new();
        let mut frame = AudioFrame::new(OutputLayout::Stereo);
        let mut opens = 0;
        for j in 0..100u64 {
            let at = P0 + j * FRAME_TICKS + 13_500_000;
            for k in 0..250 {
                let ch = 1 + k % 2;
                // Announced three times: only the last before a block counts.
                tx.try_send(LiveAudio::Format(format(48_000, 3 - ch)))
                    .unwrap();
                tx.try_send(LiveAudio::Format(format(48_000, ch))).unwrap();
                tx.try_send(LiveAudio::Format(format(48_000, ch))).unwrap();
                tx.try_send(block(at, 256, ch)).unwrap();
            }
            kernels.begin_step();
            let work = feed.step(Source::Live, &mut p, &mut kernels);
            assert_bounded(work, 48_000, 256);
            // One open, then the blocks of that format: here one, the next has another.
            assert_eq!((work.opens, work.blocks), (1, 1), "step {j}");
            opens += work.opens;
            p.next_frame(&mut frame);
        }
        assert_eq!(opens, 100);
        assert_eq!(kernels.builds(), 1);
    }

    /// Sources that change their sampling rate with every block: a kernel table is built at
    /// most once per step for the whole thread, and for one feed once in `BUILD_EVERY` steps.
    #[test]
    fn rate_changes_build_one_table_a_second() {
        let mut kernels = Kernels::new();
        let mut frame = AudioFrame::new(OutputLayout::Stereo);
        let mut tracks: Vec<_> = (0..3)
            .map(|_| {
                let (tx, rx) = sync_channel(DRAIN_MAX);
                (tx, Feed::new(rx), pipeline())
            })
            .collect();
        let steps = 2 * u64::from(BUILD_EVERY) + 1;
        for j in 0..steps {
            let at = P0 + j * FRAME_TICKS + 13_500_000;
            let before = kernels.builds();
            kernels.begin_step();
            for (i, (tx, feed, p)) in tracks.iter_mut().enumerate() {
                for k in 0..8 {
                    let hz = 8_000 + 1_000 * ((j * 8 + k) % 150) as u32 + i as u32;
                    tx.try_send(LiveAudio::Format(format(hz, 2))).unwrap();
                    tx.try_send(block(at, 64, 2)).unwrap();
                }
                let work = feed.step(Source::Standby, p, &mut kernels);
                assert_bounded(work, 192_000, 64);
                p.next_frame(&mut frame);
            }
            assert!(kernels.builds() - before <= 1, "step {j}");
        }
        // One per step while feeds wait for the thread's allowance (steps 0, 1, 2), and for
        // each feed 32 steps after its last (32, 33, 34; 64).
        assert_eq!(kernels.builds(), 7);
    }

    /// A sender that refills the queue as fast as it is read: every step returns, having taken
    /// no more than the queue's capacity.
    #[test]
    fn a_sender_that_never_stops_does_not_hold_the_step() {
        let (tx, rx) = sync_channel(DRAIN_MAX);
        let mut feed = Feed::new(rx);
        let mut p = pipeline();
        let mut kernels = Kernels::new();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sender = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let _ = tx.send(LiveAudio::Format(format(48_000, 1)));
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = tx.try_send(block(P0 + 13_500_000, 1, 1));
                }
            })
        };
        let (mut received, mut steps) = (0, 0);
        while received < 20 * DRAIN_MAX {
            kernels.begin_step();
            let work = feed.step(Source::Live, &mut p, &mut kernels);
            assert_bounded(work, 48_000, 1);
            received += work.received;
            steps += 1;
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        sender.join().unwrap();
        assert!(steps >= 20);
    }

    /// Blocks that are not of the announced format, or come before any, are given up and
    /// counted; none reaches the pipeline.
    #[test]
    fn malformed_blocks_are_given_up() {
        let (tx, rx) = sync_channel(DRAIN_MAX);
        let mut feed = Feed::new(rx);
        let mut p = pipeline();
        let mut kernels = Kernels::new();
        let at = P0 + 13_500_000;
        tx.try_send(block(at, 256, 2)).unwrap();
        tx.try_send(LiveAudio::Format(format(48_000, 2))).unwrap();
        tx.try_send(block(at, 256, 1)).unwrap();
        tx.try_send(block(at, 0, 2)).unwrap();
        tx.try_send(block(at, BLOCK_MAX + 1, 2)).unwrap();
        tx.try_send(LiveAudio::Block {
            at,
            planes: vec![vec![0.0; 256], vec![0.0; 255]],
        })
        .unwrap();
        tx.try_send(LiveAudio::Block { at, planes: vec![] })
            .unwrap();
        kernels.begin_step();
        let work = feed.step(Source::Live, &mut p, &mut kernels);
        assert_eq!((work.received, work.shed, work.blocks), (7, 6, 0));
        // The format was announced, so the source is open; nothing was processed.
        assert!(feed.is_open);
        assert_eq!(p.processed(Source::Live), 0);
        tx.try_send(block(at, BLOCK_MAX, 2)).unwrap();
        let work = feed.step(Source::Live, &mut p, &mut kernels);
        assert_eq!((work.shed, work.blocks, work.samples), (0, 1, 16_384));
    }

    /// An input on time is heard exactly as before the budget: the frames of a track fed
    /// through [`Feed::step`] are, bit for bit, those of a track given every message at once
    /// as the audio thread did. The input stalls for half a second and then sends what it
    /// held back in one burst (more than a step's allowance: the backlog works it off before
    /// any of it is due), ends a session, reopens, and changes its format.
    #[test]
    fn an_input_on_time_is_heard_as_before() {
        let (tx, rx) = sync_channel(DRAIN_MAX);
        let mut feed = Feed::new(rx);
        let mut kernels = Kernels::new();
        let mut p = pipeline();
        let mut old = pipeline();
        let mut old_open = false;
        p.switch(Source::Live, Ticks27(P0 as i64));
        old.switch(Source::Live, Ticks27(P0 as i64));
        let (mut f, mut g) = (
            AudioFrame::new(OutputLayout::Stereo),
            AudioFrame::new(OutputLayout::Stereo),
        );
        // The producer: 1024-sample blocks, stamped a second ahead in whole milliseconds.
        let mut fmt = format(44_100, 2);
        let mut made = 0u64; // samples of the current format's run
        let mut origin = P0 + 27_000_000;
        let mut rng = tb_audio::signal::Rng(9);
        let (mut deferred, mut shed, mut loud) = (0, 0, 0);
        let mut msgs = vec![LiveAudio::Format(fmt)];
        for j in 0..420u64 {
            let head = P0 + j * FRAME_TICKS;
            match j {
                200 => {
                    msgs.push(LiveAudio::Closed);
                    msgs.push(LiveAudio::Format(fmt));
                }
                300 => {
                    fmt = format(48_000, 1);
                    origin += made * 27_000_000 / 44_100;
                    made = 0;
                    msgs.push(LiveAudio::Format(format(48_000, 6)));
                    msgs.push(LiveAudio::Format(fmt));
                }
                400 => msgs.push(LiveAudio::Closed),
                _ => {}
            }
            let hz = u64::from(fmt.rate.hz());
            while j < 400 && origin + made * 27_000_000 / hz < head + 27_000_000 {
                let at = origin + made * 27_000_000 / hz;
                let planes = (0..fmt.layout.channels())
                    .map(|_| (0..1024).map(|_| rng.uniform() as f32 - 0.5).collect())
                    .collect();
                msgs.push(LiveAudio::Block {
                    at: at / 27_000 * 27_000,
                    planes,
                });
                made += 1024;
            }
            // The stall: nothing arrives for 16 steps, then all of it at once.
            if !(100..116).contains(&j) {
                for m in msgs.drain(..) {
                    // As the audio thread took its queue before the budget.
                    match &m {
                        LiveAudio::Format(f) => old_open = old.open(Source::Live, *f).is_ok(),
                        LiveAudio::Block { at, planes } if old_open => {
                            let refs: Vec<&[f32]> = planes.iter().map(Vec::as_slice).collect();
                            // (where the feed puts it: earlier by the encoder's delay)
                            let at = Ticks27(*at as i64 - ENCODER_DELAY);
                            old.push(Source::Live, at, &refs).unwrap();
                        }
                        LiveAudio::Block { .. } => {}
                        LiveAudio::Closed => old.end_session(Source::Live),
                    }
                    tx.try_send(m).ok().unwrap();
                }
            }
            kernels.begin_step();
            let work = feed.step(Source::Live, &mut p, &mut kernels);
            assert_bounded(work, fmt.rate.hz(), 1024);
            deferred += feed.backlog.len();
            shed += work.shed;
            let (a, b) = (p.next_frame(&mut f), old.next_frame(&mut g));
            assert_eq!(a, b, "frame {j}");
            assert!(f == g, "frame {j} differs");
            loud += usize::from(!a.silent);
        }
        assert!(
            deferred > 20,
            "the burst was worked off over several steps: {deferred}"
        );
        assert_eq!(shed, 0);
        assert!(loud > 350, "{loud}");
        assert_eq!(p.processed(Source::Live), old.processed(Source::Live));
        assert_eq!(p.counters(), old.counters());
        assert_eq!(
            p.source_counters(Source::Live),
            old.source_counters(Source::Live)
        );
        assert_eq!(p.source_counters(Source::Live).late, 0);
    }
}
