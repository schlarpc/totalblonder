//! The video hub (ARCHITECTURE §8): one thread owns the encoder's device and its `Engine`, with
//! one session per program. At each output tick it asks every due program's frame
//! provider for the picture of that presentation time, submits, ticks, and hands the access
//! units to the carriers with their times moved onto each carrier's STC.
//!
//! Timing (SPEC §5.2): frame `k` of a program is presented at `T_k = P0 + k · period`
//! (process time) and is submitted at `T_k − Δ`. The encoder's own clock is the 90 kHz value of
//! `T_k`, so an access unit's PTS and DTS map to the carrier's STC as `stc0 + 300 · t`.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};

use tb_convert::Rows;
use tb_device::ArenaSizes;
use tb_engine::Engine;
use tb_m2v_encoder::{Encoder, EncoderOptions, SessionConfig};
use tb_mux::{VideoAu, VideoReconfig};
use tb_ts::Stc;

use crate::carrier::CarrierMsg;
use crate::config::CodecPlan;
use crate::config::{Format, ProgramPlan};
use crate::devconv::{self, ConvStats, DevConv, Part};
use crate::encode::mpeg2::Mpeg2;
use crate::encode::pass::Passthrough;
use crate::encode::x264::{Pictures, Start};
use crate::encode::{Coded, Counters, Cx, Frame, ProgramEncoder};
use crate::ids::CarrierId;
use crate::metrics::{Counter, Gauge};
use crate::overload::{Candidate, Governor, Rung, Step, Ticks};
use crate::pass::{PassLink, PassStats, PassVideo};
use crate::pictures::{Got, PictureStore};
use crate::surface::{CardMode, DevicePicture, Regions, SurfaceDevice};
use crate::time::{Clock, HZ};

/// A picture of a live input chosen for a display unit.
#[derive(Debug, Clone)]
pub struct Chosen {
    /// The frame's running index in its input: the same picture has the same index, a later
    /// one a higher index.
    pub idx: i64,
    /// The picture, as decoded.
    pub pic: Arc<DevicePicture>,
}

/// What a program shows in one frame period (the fallback chain's output, SPEC §9.5).
#[derive(Debug, Clone)]
pub enum Scene {
    /// The slate.
    Slate,
    /// A live input.
    Live {
        /// The picture chosen for the frame period's last display unit (the second field of
        /// an interlaced program's frame; the frame of a progressive one).
        now: Chosen,
        /// The picture chosen one display unit earlier (the first field's; the frame before
        /// of a progressive program), if that was of the same input.
        prev: Option<Chosen>,
        /// The input's frame rate.
        fps: f64,
        /// The caption data of the input's frames since the frame period before, by frame
        /// index, in order: of every frame, also of those that are never shown.
        cc: Vec<(i64, Vec<u8>)>,
    },
}

/// The source of a program's pictures.
pub trait FrameProvider: Send {
    /// What the program shows in the frame period presented at process time `t`. Which rows
    /// of which picture make the frame is the hub's to decide ([`tb_timeline::select`]).
    fn scene(&mut self, t: u64) -> Scene;
    /// Writes the slate of process time `t` into `out` (planar 4:2:0 at the program's size).
    /// `whole`: the buffer held something else, write all of it. Returns false when the
    /// slate is what was written last (the encoder repeats it without an upload).
    fn slate(&mut self, t: u64, out: &mut [u8], whole: bool) -> bool;
    /// Whether the slate is on air (the statmux pins such a program to its floor).
    fn on_slate(&self) -> bool {
        true
    }
    /// The program moves to another format: pictures of `w`×`h` from now on, at `cadence`.
    fn reformat(&mut self, _w: u32, _h: u32, _cadence: crate::source::Cadence) {}
    /// The slate says `text` from now on (a reload gave the program another channel number).
    fn retitle(&mut self, _text: &str) {}
    /// Where its live input leaves the cues of a subtitle track (`crate::subtitles`); none
    /// without a live input.
    fn cues(&self) -> Option<crate::subtitles::CueInbox> {
        None
    }
}

/// What one display unit of a film-mode program shows: a picture of a live input and the
/// rows of it (all, or one field of an interlaced picture), or the slate.
#[derive(Debug, Clone)]
struct FieldSrc {
    /// The picture (`None`: the slate).
    pic: Option<Arc<DevicePicture>>,
    /// Its frame index (−1: the slate).
    idx: i64,
    /// Its rows.
    srows: Rows,
    /// The vertical low-pass when it is woven with another instant (sources above 40 Hz).
    lp: bool,
}

/// The slate's source number in film keys.
const SLATE_SRC: u32 = u32::MAX;

/// The display units of one frame period of a film-mode program: two fields of an interlaced
/// program (in display order), one frame of a progressive one. The choices of
/// [`tb_timeline::select`] (a field per unit from a source at another rate, both fields from
/// a source at the program's rate, the fields of an interlaced source in their own order,
/// the slate when the input is away), said per unit for the assembler.
fn film_units(
    format: Format,
    scene: &Scene,
    sec: u64,
    out: &mut Vec<tb_timeline::film::Unit<FieldSrc>>,
) {
    use tb_timeline::film::{Key, Unit};
    let il = format.interlaced();
    let (fps_n, fps_d) = format.fps();
    let Scene::Live { now, prev, fps, .. } = scene else {
        for _ in 0..if il { 2 } else { 1 } {
            out.push(Unit {
                key: Key::Instant {
                    src: SLATE_SRC,
                    idx: sec as i64,
                },
                data: FieldSrc {
                    pic: None,
                    idx: -1,
                    srows: Rows::All,
                    lp: false,
                },
            });
        }
        return;
    };
    let whole = |c: &Chosen| Unit {
        key: Key::Instant { src: 0, idx: c.idx },
        data: FieldSrc {
            pic: Some(Arc::clone(&c.pic)),
            idx: c.idx,
            srows: Rows::All,
            lp: *fps > 40.0,
        },
    };
    // one field of an interlaced picture: the first or the second in its own field order
    let field = |c: &Chosen, second: bool| Unit {
        key: Key::Unique,
        data: FieldSrc {
            pic: Some(Arc::clone(&c.pic)),
            idx: c.idx,
            srows: if c.pic.top_field_first != second {
                Rows::Top
            } else {
                Rows::Bottom
            },
            lp: false,
        },
    };
    let same_rate = (fps * f64::from(fps_d) / f64::from(fps_n) - 1.0).abs() < 0.01;
    if il {
        if now.pic.interlaced {
            out.push(field(now, false));
            out.push(field(now, true));
        } else {
            // a field per unit, except from a source at the program's frame rate
            let first = match prev {
                Some(p) if !same_rate && !p.pic.interlaced => p,
                _ => now,
            };
            out.push(whole(first));
            out.push(whole(now));
        }
    } else if now.pic.interlaced {
        // bob: the fields of a picture in turn (the second when it is chosen again)
        let again = prev.as_ref().is_some_and(|p| p.idx == now.idx) && fps_n == 60_000;
        let mut u = field(now, again);
        u.key = Key::Instant {
            src: 0x8000_0000,
            idx: 2 * now.idx + i64::from(again),
        };
        out.push(u);
    } else {
        out.push(whole(now));
    }
}

fn rows(r: tb_timeline::select::Rows) -> Rows {
    match r {
        tb_timeline::select::Rows::All => Rows::All,
        tb_timeline::select::Rows::Top => Rows::Top,
        tb_timeline::select::Rows::Bottom => Rows::Bottom,
    }
}

/// A carrier of the input's own captions into a program of `format`
/// ([`tb_timeline::captions`]).
pub(crate) fn caption_carrier(format: Format) -> tb_timeline::captions::CaptionCarrier {
    use tb_timeline::captions::{CaptionCarrier, CaptionCfg, CcRate};
    let rate = if format.fps().0 == 60_000 {
        CcRate::F5994
    } else {
        CcRate::F2997
    };
    // (an interlaced program's frames begin with the top field: field 2 first)
    CaptionCarrier::new(if format.interlaced() {
        CaptionCfg::top_first(rate)
    } else {
        CaptionCfg::new(rate)
    })
}

/// The selection state of a program's session ([`tb_timeline::select`]): one input, on the
/// device.
fn channel(format: Format) -> tb_timeline::select::Channel {
    let (w, h) = format.size();
    let (fps_n, fps_d) = format.fps();
    tb_timeline::select::Channel::new(tb_timeline::select::ChannelCfg {
        w,
        h,
        fps_n,
        fps_d,
        interlaced: format.interlaced(),
        mosaic: false,
        host: false,
        tiles: 1,
    })
}

/// What the hub needs to convert the pictures of live inputs ([`crate::devconv`]) and to take
/// those that are on the card ([`crate::surface`]).
pub struct CardSetup {
    /// Where the decoder threads wait for the hub's answer.
    pub regions: Arc<Regions>,
    /// Decoder threads: one exported region each, on a device that exports.
    pub decoders: usize,
    /// Bytes of each region.
    pub region_bytes: u64,
    /// Device memory a decoder worker is taken to need for each input until one was measured
    /// ([`crate::surface::worker_device_bytes`]; `crate::admit`).
    pub worker_bytes: u64,
    /// Where what the decoders were measured to take is kept from start to start (a reload
    /// moves the state file: it is asked for at each write).
    pub state: crate::tables::StateSlot,
    /// Bytes of the conversion path's part of the device arena
    /// ([`crate::devconv::device_bytes`], counted in the arena's size by [`arena_sizes`]).
    pub conv_bytes: u64,
    /// Bytes of its staging area for pictures in host memory
    /// ([`crate::devconv::stage_bytes`], counted likewise).
    pub stage_bytes: u64,
    /// Pictures decoded on the card stay there (`[video] decode_pictures`); else the hub
    /// tells every decoder thread to send its pictures through host memory.
    pub keep: bool,
    /// The conversion path's counters.
    pub stats: ConvStats,
}

/// The statmux of the hub: one controller per carrier (SPEC §8.4).
pub struct StatmuxSetup {
    /// Settings.
    pub plan: crate::config::StatmuxPlan,
    /// Per carrier: its id, the transport rate left for video, and its auto audio tracks
    /// (the pool grows by what they leave of their ceiling and shrinks before one is granted
    /// more, `crate::audio::CarrierFlex`).
    pub carriers: Vec<(CarrierId, u64, std::sync::Arc<crate::audio::CarrierFlex>)>,
    /// PCR interval, ms (for the transport overhead).
    pub pcr_ms: u64,
}

/// A program's place in the hub.
pub struct HubSession {
    /// Its carrier.
    pub carrier: CarrierId,
    /// The program.
    pub plan: ProgramPlan,
    /// Its carrier's STC offset.
    pub stc0: u64,
    /// The process time of frame 0 of its grid: its pictures are shown at whole frame periods
    /// from here ([`grid_origin`]).
    pub p0: u64,
    /// Where its access units go.
    pub tx: SyncSender<CarrierMsg>,
    /// Its pictures.
    pub provider: Box<dyn FrameProvider>,
    /// Access units refused by a full carrier queue.
    pub dropped: Counter,
    /// Access units delivered.
    pub delivered: Counter,
    /// Its captions: the source that feeds its pictures' `cc_data()`, changed in the running
    /// stream (`crate::captions`).
    pub captions: crate::captions::Feed,
    /// The program at each rung of its ladder (`plan` is the one it is on).
    pub ladder: Vec<ProgramPlan>,
    /// Its rung now (metric).
    pub rung_gauge: Gauge,
    /// The statmux's complexity estimate of it (`statmux_complexity`: bits × mean
    /// quantiser_scale per second of display time, smoothed; SPEC §8.4), set at each statmux
    /// tick; nothing while it has none (no statmux, a passed stream, no picture yet).
    pub complexity: crate::metrics::Reading,
    /// The width and height of the raster on air, and whether the frame on air is 16:9 (1)
    /// or 4:3 (0) (metrics; SPEC §9.4.3).
    pub raster: [Gauge; 3],
    /// Format switches (metric).
    pub switches: Counter,
    /// The encoder's counters for this program (metrics).
    pub encoder: EncoderStats,
    /// The program's context (service, carrier, program, channel) for its wide events.
    pub ctx: tracing::Span,
    /// Its passthrough, if its video opted in (`crate::pass`).
    pub pass: Option<HubPass>,
    /// A reload made its passthrough anew (SPEC §13.4): its next one (`None`: its video no
    /// longer opts in), taken once the one it has is idle: its gate gone (the queue's sender
    /// dropped, everything it sent carried out) and the program back on its encoder.
    pub pass_next: Option<Option<HubPass>>,
    /// an experiment, when it applies to the program (GUIDE §13; not for production).
    pub exp: Option<crate::config::ExperimentPlan>,
    /// An access unit could not be handed to the carrier (its queue was full): the next one
    /// may refer to it, and the carrier is told before it (`CarrierMsg::VideoLost`).
    pub lost: std::cell::Cell<bool>,
    /// Its carrier's table versions and streams on air: a switch that changes the PMT's
    /// video entry ties the new PMT to its new stream's first access unit (SPEC §7.8).
    pub tables: Arc<crate::on_air::CarrierTables>,
    /// What goes with the program when a reload has taken it off and it has left the hub
    /// (its metric series), SPEC §13.4.
    pub on_gone: Option<Box<dyn FnOnce() + Send>>,
}

/// A program's passthrough as the hub sees it: what its live input's decoder thread sends,
/// what they share, the program at the top of its ladder (the format a passed stream is in).
pub struct HubPass {
    /// From the decoder thread: switch plans, released access units, claims.
    pub rx: std::sync::mpsc::Receiver<PassVideo>,
    /// Shared with it: the hub's refusal of a switch it could not carry out.
    pub link: Arc<PassLink>,
    /// The metrics.
    pub stats: PassStats,
    /// The program at the top of its ladder.
    pub top: ProgramPlan,
    /// The passed stream is on air or about to be (the statmux counts the program inelastic
    /// and its transport rate is the top format's).
    pub on: bool,
    /// The PCR interval, ms (for transport rates).
    pub pcr_ms: u64,
}

/// Where a program's coded pictures come from, as far as passthrough goes.
enum PassState {
    /// Its encoder.
    Off,
    /// A switch to the passed stream is planned: the encoder codes pictures presented up to
    /// `last` (process time), then the passed stream follows; `then` is a switch back that
    /// came before the first one was carried out.
    Entering {
        last: u64,
        pass: Box<Passthrough>,
        then: Option<tb_passthrough::SwitchPlan>,
    },
    /// The passed stream (the program's `ProgramEncoder` is its `Passthrough`).
    On,
    /// The hub could not carry out a switch in time: what the gate sends until its switch
    /// back is dropped (the encoder never stopped).
    Refusing,
}

/// A program's encoder counters, over every encoder it has had (SPEC §11.3 "Program"), of
/// either codec.
#[derive(Debug, Clone, Default)]
pub struct EncoderStats {
    /// Pictures coded (MPEG-2: on the device; H.264: sent to the worker).
    pub pictures: Counter,
    /// Repeats made on the host (MPEG-2; the H.264 worker codes every frame).
    pub repeats: Counter,
    /// Pictures given up because the encoder was behind: by the MPEG-2 deadline policy, or
    /// for want of a free slot of the H.264 worker (the overload signal).
    pub shed: Counter,
    /// Pictures coded at reduced effort because the encoder was behind: by the MPEG-2
    /// deadline policy, which drops the second motion pass of a tick before it gives a
    /// picture up (SPEC §12.1). The picture is there, a little worse.
    pub reduced: Counter,
    /// Pictures whose plan failed (MPEG-2), or that no worker took or that were lost with
    /// one (H.264).
    pub failed: Counter,
    /// Key frame positions that carried a repeat.
    pub keys_missed: Counter,
    /// Bits of all access units.
    pub bits: Counter,
    /// The delivery rate in force, bit/s.
    pub rate: Gauge,
    /// Access units that reached the hub after their delivery should have begun (DTS − D),
    /// in real time: also an overload signal.
    pub late: Counter,
    /// The longest time from a picture's submission to its access unit in the last second,
    /// ms.
    pub delay_ms: Gauge,
    /// The encoder's own delay as it reported it (H.264: x264's latency), ms.
    pub latency_ms: Gauge,
    /// Encoder workers that ended (H.264).
    pub worker_exits: Counter,
    /// Encoder workers started again after a failure (H.264).
    pub worker_restarts: Counter,
    /// Protocol violations of encoder workers (H.264).
    pub violations: Counter,
    /// 1 while no encoder worker is started because they keep failing (H.264).
    pub circuit_open: Gauge,
    /// H.264 stream changes whose random access points are further apart than SCTE 128-2
    /// §6.4.2.3 allows, because the old stream's last one was too far before its end
    /// (`tb_passthrough::EncoderStart::rap_late`).
    pub rap_late: Counter,
}

impl EncoderStats {
    /// Registers them under `labels`.
    pub fn register(&self, reg: &mut crate::control::Registry, labels: &[(&'static str, String)]) {
        use crate::control::Value::{Counter as C, Gauge as G};
        let l = || labels.to_vec();
        reg.add("encoder_pictures_total", l(), C(self.pictures.clone()));
        reg.add("encoder_repeats_total", l(), C(self.repeats.clone()));
        reg.add("encoder_shed_total", l(), C(self.shed.clone()));
        reg.add("encoder_reduced_total", l(), C(self.reduced.clone()));
        reg.add("encoder_failed_total", l(), C(self.failed.clone()));
        reg.add(
            "encoder_keys_missed_total",
            l(),
            C(self.keys_missed.clone()),
        );
        reg.add("encoder_bits_total", l(), C(self.bits.clone()));
        reg.add("encoder_rate_bps", l(), G(self.rate.clone()));
        reg.add("encoder_late_total", l(), C(self.late.clone()));
        reg.add("encoder_delay_ms", l(), G(self.delay_ms.clone()));
        reg.add("encoder_latency_ms", l(), G(self.latency_ms.clone()));
        reg.add(
            "encoder_worker_exits_total",
            l(),
            C(self.worker_exits.clone()),
        );
        reg.add(
            "encoder_worker_restarts_total",
            l(),
            C(self.worker_restarts.clone()),
        );
        reg.add("encoder_violations_total", l(), C(self.violations.clone()));
        reg.add("encoder_circuit_open", l(), G(self.circuit_open.clone()));
        reg.add(
            "encoder_switch_rap_late_total",
            l(),
            C(self.rap_late.clone()),
        );
    }

    /// Adds what an encoder's counters gained since `last` (that encoder's values when last
    /// seen; zeros for a new encoder).
    fn update(&self, st: &Counters, last: &mut [u64; 7]) {
        let now = [
            st.pictures,
            st.repeats,
            st.shed,
            st.failed,
            st.keys_missed,
            st.bits,
            st.reduced,
        ];
        let c = [
            &self.pictures,
            &self.repeats,
            &self.shed,
            &self.failed,
            &self.keys_missed,
            &self.bits,
            &self.reduced,
        ];
        for ((c, n), l) in c.iter().zip(now).zip(last.iter_mut()) {
            c.add(n.saturating_sub(*l));
            *l = n;
        }
        self.rate.set(st.rate);
    }
}

/// What the hub needs for its H.264 programs: the pool their sandboxed encoder workers are
/// started from.
pub struct H264Setup {
    /// The workers' pool; `None` when it could not be made at start (the encoders make it
    /// when they try again: `encode::x264::Retry`).
    pub pool: Option<tb_encoder_client::EncoderPool>,
    /// The picture slots the host arena's tail has room for (`crate::pictures`): how many
    /// programs may be H.264 at once. Address space, not memory: a slot takes memory while a
    /// program holds it (SPEC §13.4).
    pub slots: usize,
}

/// Step-down settings and what the hub needs to carry a switch out.
#[derive(Debug, Clone, Copy)]
pub struct OverloadSetup {
    /// When to step.
    pub plan: crate::config::OverloadPlan,
    /// PCR interval, ms (for the transport rate of the new format).
    pub pcr_ms: u64,
}

/// A program's subtitle file, or a subtitle track of its live input, as captions, and the
/// clock its cue times are on.
///
/// With a live input the times are the input's own: a cue at 10 s is shown with the picture
/// 10 s after the first one of the input's run ([`crate::surface::MediaAt`]), so the text
/// stays with the pictures it was written for when the input starts late, stalls, or is a
/// file that plays from its start again. Nothing is shown over the standby input or the
/// slate. A program without a live input counts the times from its own start. A track's cues
/// come on the same clock, each with the run it is of (`crate::subtitles`), as the input's
/// decoder thread reads them.
pub struct Subtitles {
    cues: Vec<tb_subtitles::cue::Cue>,
    cfg: tb_captions::schedule::CaptionerCfg,
    capt: tb_captions::Captioner,
    /// The cue times are the live input's.
    follow: bool,
    /// The run of the live input the captioner is on.
    run: Option<u32>,
    /// The time on the cues' clock of the captioner's first picture, ms.
    base: i64,
    /// The program's service, for the log.
    service: String,
    /// The cues before this index are with the captioner (or over).
    fed: usize,
    /// An odd number of field periods has gone since the program's first picture.
    odd: bool,
    /// With a subtitle track of the live input: the track, where its cues come, and those
    /// taken that the captioner does not have yet.
    track: Option<TrackCues>,
    /// An SCC or MCC file's caption bytes and their times, in time order: sent as they are
    /// (`tb_captions::bytes`), not laid out.
    raw: Vec<(tb_subtitles::Millis, tb_captions::bytes::Item)>,
    /// The bytes before this index are with the captioner (or past).
    raw_fed: usize,
    /// What it sends: its services and CEA-608 data channels (`crate::captions`).
    sent: tb_captions::switch::Sent,
}

/// Gives one item of an SCC or MCC file to the captioner at `at` of its clock; how late it
/// went (frames for CEA-608, DTVCC slots for a packet).
fn give_raw(
    c: &mut tb_captions::Captioner,
    at: tb_subtitles::Millis,
    item: &tb_captions::bytes::Item,
) -> u64 {
    use tb_captions::bytes::Item;
    use tb_captions::cea608::Field;
    match item {
        Item::Pairs { field, pairs } => {
            let f = if *field == 0 { Field::One } else { Field::Two };
            c.add_608(f, at, pairs)
        }
        Item::Dtvcc(k) => c.add_dtvcc(at, k.clone()) / 9,
    }
}

/// The cues of a subtitle track of the live input ([`Subtitles::track`]).
struct TrackCues {
    pick: crate::config::SubtitlePick,
    /// The inbox, and the generation of this captioner's wish in it.
    inbox: Option<(crate::subtitles::CueInbox, u64)>,
    /// Cues taken, with their runs, in arrival order.
    pending: Vec<(u32, tb_subtitles::cue::Cue)>,
}

/// Cues of a track held for the captioner at most (beyond them the oldest go).
const TRACK_PENDING_MAX: usize = 4096;

impl Drop for Subtitles {
    fn drop(&mut self) {
        // (the decoder thread stops reading the track, unless a captioner after this one
        // wants it)
        if let Some(TrackCues {
            inbox: Some((i, g)),
            ..
        }) = &self.track
        {
            i.release(*g);
        }
    }
}

impl Subtitles {
    /// How far the captioner's time may be from the picture's before it is set again, ms: more
    /// than the frames a frame clock repeats or drops, less than a viewer would notice.
    const SLACK_MS: i64 = 250;

    /// How far ahead of the captioner's time cues are given to it, ms: more than the 15 s a
    /// caption may be sent before it appears.
    const AHEAD_MS: i64 = 20_000;

    /// The `cc_data()` of the next picture, which shows the input's picture at `media` (none:
    /// the slate or the standby input) for `fields` field periods, in a frame that is 16:9
    /// when `wide` (else 4:3).
    pub fn picture(
        &mut self,
        media: Option<crate::surface::MediaAt>,
        fields: u8,
        top_first: Option<bool>,
        wide: bool,
        out: &mut Vec<u8>,
    ) {
        // A captioner starts on a CEA-608 field 1. Where the pictures do not say which field
        // is first (progressive), field 1 is every other field period from the program's
        // first: a new captioner waits for one, so the fields keep their turns.
        let on_field_1 = top_first.is_some() || !self.odd;
        // CEA-708 places windows on the grid of the display's aspect, 210 columns at 16:9 and
        // 160 at 4:3 (CTA-708-E §8.2, §8.4.5). A 480-line program's frame changes aspect with
        // its input (SPEC §8.2 "The display aspect"), in a new stream: a new captioner on the
        // other grid goes on from the same point of the cues' clock.
        let aspect = if wide {
            tb_captions::schedule::Aspect::Wide
        } else {
            tb_captions::schedule::Aspect::Standard
        };
        let now = self
            .cfg
            .tracks
            .iter()
            .find_map(|t| t.cea708.as_ref().map(|c| c.aspect));
        // (caption bytes from an SCC or MCC file place their own windows: nothing to move)
        if on_field_1 && self.raw.is_empty() && now.is_some_and(|a| a != aspect) {
            for t in &mut self.cfg.tracks {
                if let Some(c) = t.cea708.as_mut() {
                    c.aspect = aspect;
                }
            }
            tracing::info!(
                program = self.service,
                wide,
                "subtitles: the CEA-708 grid follows the frame's aspect"
            );
            let at =
                (!self.follow || self.run.is_some()).then(|| self.base + self.capt.position().0);
            self.restart(at);
        }
        if self.follow {
            // (the cues of the input's subtitle track that came since)
            self.take_track();
        }
        self.feed();
        if self.follow {
            match media {
                Some(_) | None if !on_field_1 => {}
                Some(m) => {
                    let off = self.base + self.capt.position().0 - m.ms;
                    if self.run != Some(m.run) || off.abs() > Self::SLACK_MS {
                        // (said when it starts a run, or when there is text to place; a
                        // program whose input has sent no cue resyncs unheard: the second
                        // walkthrough saw 12 lines a second of it, its offset swinging
                        // between -801 and 267 ms on an RTMP input with no subtitles)
                        let new_run = self.run != Some(m.run);
                        let text = !self.cues.is_empty()
                            || self.track.as_ref().is_some_and(|t| !t.pending.is_empty());
                        if new_run || text {
                            tracing::info!(
                                program = self.service,
                                run = m.run,
                                at_ms = m.ms,
                                off_ms = off,
                                new_run,
                                "subtitles: set to the input's time"
                            );
                        } else {
                            tracing::debug!(
                                program = self.service,
                                run = m.run,
                                at_ms = m.ms,
                                off_ms = off,
                                "subtitles: set to the input's time"
                            );
                        }
                        self.restart(Some(m.ms));
                        self.run = Some(m.run);
                    }
                }
                None => {
                    if self.run.take().is_some() {
                        self.restart(None);
                    }
                }
            }
        }
        self.capt.picture(fields, top_first, out);
        self.odd ^= fields % 2 == 1;
    }

    /// What it sends: its caption services and CEA-608 data channels.
    pub fn sent(&self) -> tb_captions::switch::Sent {
        self.sent
    }

    /// Starts anew from the next picture, as from a change of source (`crate::captions`): its
    /// own erase first, then the cues from the time it is at.
    pub fn restart_now(&mut self) {
        let at = (!self.follow || self.run.is_some()).then(|| self.base + self.capt.position().0);
        self.restart(at);
    }

    /// A new captioner whose first picture is at `at` of the cues' clock (none: no cues),
    /// after a clear of what the one before left on the screen.
    fn restart(&mut self, at: Option<i64>) {
        let Ok(mut c) = tb_captions::Captioner::new(self.cfg.clone()) else {
            return;
        };
        c.erase();
        self.capt = c;
        match at {
            Some(t0) => {
                self.base = t0;
                self.fed = self.cues.partition_point(|c| c.end.0 <= t0);
                self.raw_fed = self.raw.partition_point(|(t, _)| t.0 < t0);
                self.feed();
            }
            None => {
                self.base = 0;
                self.fed = self.cues.len();
                self.raw_fed = self.raw.len();
            }
        }
    }

    /// The program captions a subtitle track of its live input: the captioner tells the
    /// input's decoder thread which, through `inbox` (its live provider's,
    /// `FrameProvider::cues`). Without an inbox (no live input on air) nothing comes.
    pub fn attach(&mut self, inbox: Option<crate::subtitles::CueInbox>) {
        let Some(t) = self.track.as_mut() else {
            return;
        };
        if let Some((old, g)) = t.inbox.take() {
            old.release(g);
        }
        t.inbox = inbox.map(|i| {
            let g = i.want(Some(t.pick));
            (i, g)
        });
    }

    /// Takes the track's cues that came since the last picture.
    fn take_track(&mut self) {
        let Some(t) = self.track.as_mut() else {
            return;
        };
        if let Some((i, _)) = &t.inbox {
            t.pending.extend(i.take());
        }
        if t.pending.len() > TRACK_PENDING_MAX {
            let n = t.pending.len() - TRACK_PENDING_MAX;
            t.pending.drain(..n);
        }
    }

    /// Gives the captioner the cues that start within [`Self::AHEAD_MS`] of its time. A file
    /// has hundreds of cues and this runs between two pictures: placing them all at once,
    /// each time the input starts, made every program of the server late for its tick.
    fn feed(&mut self) {
        use tb_subtitles::cue::Millis;
        let until = self.base + self.capt.position().0 + Self::AHEAD_MS;
        if !self.raw.is_empty() {
            // an SCC or MCC file's bytes, as they are
            let n = self.raw[self.raw_fed..].partition_point(|(t, _)| t.0 < until);
            let t0 = self.base;
            let mut late = 0;
            for (at, item) in &self.raw[self.raw_fed..self.raw_fed + n] {
                late = late.max(give_raw(&mut self.capt, Millis(at.0 - t0), item));
            }
            if late > 0 {
                tracing::debug!(program = self.service, frames = late, "caption bytes late");
            }
            self.raw_fed += n;
            return;
        }
        if let Some(t) = self.track.as_mut() {
            // a track's cues: those of the run the captioner is on, older runs' dropped
            let Some(run) = self.run else {
                return;
            };
            t.pending.retain(|(r, _)| *r >= run);
            let mut give: Vec<tb_subtitles::cue::Cue> = Vec::new();
            t.pending.retain(|(r, c)| {
                let now = *r == run && c.start.0 < until;
                if now {
                    give.push(c.clone());
                }
                !now
            });
            if give.is_empty() {
                return;
            }
            give.sort_by_key(|c| (c.start, c.end));
            let t0 = self.base;
            for c in &mut give {
                c.start = Millis((c.start.0 - t0).max(0));
                c.end = Millis(c.end.0 - t0);
            }
            let rep = self.capt.add_cues(0, &give);
            for l in &rep.late {
                tracing::debug!(program = self.service, "subtitle track cue late: {l:?}");
            }
            return;
        }
        let n = self.cues[self.fed..].partition_point(|c| c.start.0 < until);
        if n == 0 {
            return;
        }
        let t0 = self.base;
        let cues: Vec<tb_subtitles::cue::Cue> = self.cues[self.fed..self.fed + n]
            .iter()
            .map(|c| {
                let mut c = c.clone();
                c.start = Millis((c.start.0 - t0).max(0));
                c.end = Millis(c.end.0 - t0);
                c
            })
            .collect();
        self.fed += n;
        let _ = self.capt.add_cues(0, &cues);
    }
}

/// The captions of a program with a subtitle file, or a subtitle track of its live input: its
/// cues on CC1 and CEA-708 service 1, pop-on ([`Subtitles`] says on which clock). Parse errors
/// and cues of a file that cannot be sent in time are logged. A track's captioner gets its
/// cues once it is attached to the live input ([`Subtitles::attach`]).
pub fn captioner(p: &ProgramPlan) -> Option<Subtitles> {
    use tb_captions::schedule::{Aspect, CaptionerCfg, Presentation, Track};
    let (n, d) = p.format.fps();
    let rate = tb_m2v_syntax::profile::frame_rate_code(n, d)
        .and_then(tb_captions::FieldRate::of_frame_rate_code)?;
    if let (None, Some(pick)) = (&p.subtitles, p.input_subtitles) {
        let mut track = Track::primary(Presentation::PopOn);
        if let Some(t) = track.cea708.as_mut()
            && p.format.aspect() == crate::config::DisplayAspect::FourByThree
        {
            t.aspect = Aspect::Standard;
        }
        let mut cfg = CaptionerCfg::new(vec![track]);
        cfg.rate = rate;
        return Some(Subtitles {
            capt: tb_captions::Captioner::new(cfg.clone()).ok()?,
            cues: Vec::new(),
            cfg,
            follow: true,
            run: None,
            base: 0,
            service: p.service.clone(),
            fed: 0,
            odd: false,
            track: Some(TrackCues {
                pick,
                inbox: None,
                pending: Vec::new(),
            }),
            raw: Vec::new(),
            raw_fed: 0,
            sent: tb_captions::switch::Sent {
                services: tb_captions::switch::Services::NONE
                    .with_608(tb_captions::cea608::Field::One)
                    .with_dtvcc(1),
                channels: [1, 0],
            },
        });
    }
    let path = p.subtitles.as_ref()?;
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(path = %path.display(), "subtitles: {e}");
            return None;
        }
    };
    let follow = p.live.is_some();
    // SCC or MCC: caption bytes, sent as they are
    if let Some(b) = tb_captions::bytes::parse(&text) {
        let mut tracks = vec![Track::primary(Presentation::PopOn)];
        if b.has_608[1] {
            tracks.push(Track::secondary(Presentation::PopOn));
        }
        for t in &mut tracks {
            // (no CEA-708 in the file: the captioner sends none, not even its erasures)
            if !b.has_dtvcc {
                t.cea708 = None;
            }
            if let Some(t) = t.cea708.as_mut()
                && p.format.aspect() == crate::config::DisplayAspect::FourByThree
            {
                t.aspect = Aspect::Standard;
            }
        }
        let mut cfg = CaptionerCfg::new(tracks);
        cfg.rate = rate;
        for e in &b.errors {
            tracing::warn!(path = %path.display(), "captions: {e}");
        }
        tracing::info!(
            path = %path.display(),
            items = b.items.len(),
            cea608_field_1 = b.has_608[0],
            cea608_field_2 = b.has_608[1],
            cea708 = b.has_dtvcc,
            "caption bytes loaded"
        );
        let sent = b.sent();
        let mut raw = b.items;
        raw.sort_by_key(|(t, _)| *t);
        let mut c = tb_captions::Captioner::new(cfg.clone()).ok()?;
        if !follow {
            for (at, item) in &raw {
                give_raw(&mut c, *at, item);
            }
        }
        let n = raw.len();
        return Some(Subtitles {
            capt: c,
            cues: Vec::new(),
            cfg,
            follow,
            run: None,
            base: 0,
            service: p.service.clone(),
            fed: 0,
            odd: false,
            track: None,
            raw,
            raw_fed: if follow { 0 } else { n },
            sent,
        });
    }
    // SubRip, WebVTT or ASS/SSA, by the content
    let parsed = tb_subtitles::parse(&text);
    let d = parsed.dropped;
    if !d.is_empty() {
        tracing::info!(
            path = %path.display(),
            drawings = d.drawings,
            karaoke = d.karaoke,
            animations = d.animations,
            "subtitles: ASS features captions cannot carry were dropped (events with each)"
        );
    }
    let mut track = Track::primary(Presentation::PopOn);
    if let Some(t) = track.cea708.as_mut()
        && p.format.aspect() == crate::config::DisplayAspect::FourByThree
    {
        t.aspect = Aspect::Standard;
    }
    let mut cfg = CaptionerCfg::new(vec![track]);
    cfg.rate = rate;
    let mut c = tb_captions::Captioner::new(cfg.clone()).ok()?;
    let rep = c.add_cues(0, &parsed.cues);
    for e in &parsed.errors {
        tracing::warn!(path = %path.display(), "subtitles: {e}");
    }
    for l in &rep.late {
        tracing::warn!(path = %path.display(), "subtitle cue late: {l:?}");
    }
    for l in &rep.stripped {
        tracing::info!(path = %path.display(), "subtitle cue sent without its colors: {l:?}");
    }
    tracing::info!(path = %path.display(), cues = parsed.cues.len(), "subtitles loaded");
    let n_cues = parsed.cues.len();
    Some(Subtitles {
        // with a live input: nothing until its first picture
        capt: if follow {
            tb_captions::Captioner::new(cfg.clone()).ok()?
        } else {
            c
        },
        cues: {
            let mut cues = parsed.cues;
            cues.sort_by_key(|c| (c.start, c.end));
            cues
        },
        cfg,
        follow,
        run: None,
        base: 0,
        service: p.service.clone(),
        // (without a live input the captioner was given every cue at once)
        fed: if follow { 0 } else { n_cues },
        odd: false,
        track: None,
        raw: Vec::new(),
        raw_fed: 0,
        sent: tb_captions::switch::Sent {
            services: tb_captions::switch::Services::NONE
                .with_608(tb_captions::cea608::Field::One)
                .with_dtvcc(1),
            channels: [1, 0],
        },
    })
}

/// The encoder session of a program (SPEC §8.2): closed GOPs of 0.5 s, two B pictures, the
/// ceiling in the sequence header, the buffer at `D = vbv / max`, constant target. A program
/// that may pass its input's video keeps `tb_mux::VIDEO_DRY_MARGIN` of its buffer free in
/// its rate control (SPEC §6.6, §9.4): at its cap after a switch out of passthrough the
/// encoder's PES began as little as 19 ms before the largest DTS before them, back to back
/// (measured on the plant, 2026-12-01). aspect_ratio_information is the format's
/// ([`Format::aspect`]), never the encoder's default for the size.
pub fn session_config(p: &ProgramPlan, phase: u32, capacity: u32) -> SessionConfig {
    let reserve = if p.passthrough.is_some() {
        let m = u128::from(tb_mux::VIDEO_DRY_MARGIN) * u128::from(p.max_bps);
        u64::try_from(m.div_ceil(u128::from(crate::time::HZ))).unwrap_or(u64::MAX)
    } else {
        0
    };
    let (w, h) = p.format.size();
    let (fps_n, fps_d) = p.format.fps();
    SessionConfig {
        w,
        h,
        fps_n,
        fps_d,
        interlaced: p.format.interlaced(),
        tff: true,
        gop: p.format.gop(),
        m: 3,
        gop_phase: phase,
        max_bitrate: p.max_bps,
        vbv_bits: p.vbv_bits,
        vbv_reserve_bits: reserve,
        bitrate: p.max_bps,
        capacity,
        priority: p.priority,
        aspect: p.format.aspect_ratio_information(),
        smooth: p.motion_neighbors,
        ..SessionConfig::default()
    }
}

/// The encoder options of the server.
pub fn encoder_options() -> EncoderOptions {
    EncoderOptions {
        split_plans: true,
        ..EncoderOptions::default()
    }
}

/// Sessions' configurations, key frames staggered across the GOP (SPEC §8.4): one per
/// program, in order. Every program's phase counts (an H.264 program's IDR pictures take
/// theirs); the batch capacity of a format counts the MPEG-2 programs of it, whose sessions
/// alone are opened ([`mpeg2_configs`]).
pub fn session_configs(plans: &[&ProgramPlan]) -> Vec<SessionConfig> {
    let n = plans.len().max(1) as u32;
    plans
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let same = plans
                .iter()
                .filter(|q| q.format.plain() == p.format.plain() && q.codec == CodecPlan::Mpeg2)
                .count()
                .max(1) as u32;
            let gop = p.format.gop();
            session_config(p, (i as u32 * gop / n) % gop, same)
        })
        .collect()
}

/// The device memory the extents of a card may cover: 64 GiB, more than a card has
/// (`admit::Saved::MOST` is the same). The number of extents there may be is this over the
/// extent's size: the card's memory bounds what is mapped, not a number set at start.
pub const EXTENTS_SPAN: u64 = 64 << 30;

/// The system's huge page, bytes: the extents' slabs are whole numbers of it and begin at
/// one (`tb_device_gpu::HUGE`).
pub const HUGE_PAGE: u64 = tb_device_gpu::HUGE as u64;

/// The device memory the extents of the reference device may cover at least: 4 GiB (16
/// extents of the usual size). Its memory is the process's own, zero pages that come when
/// they are written, but the address space is asked of the system in one piece: what a
/// test or an offline run may map, on a machine with a few gigabytes.
pub const REF_SPAN: u64 = 4 << 30;

/// A session of format `f` as the extents count it: what a batch's layout is made from (its
/// size and scan), whatever the program.
fn format_config(f: Format) -> SessionConfig {
    let (w, h) = f.size();
    let (fps_n, fps_d) = f.fps();
    SessionConfig {
        w,
        h,
        fps_n,
        fps_d,
        interlaced: f.interlaced(),
        tff: true,
        gop: f.gop(),
        m: 3,
        capacity: 1,
        aspect: f.aspect_ratio_information(),
        ..SessionConfig::default()
    }
}

/// Why a program of `plans` cannot be coded in extents of `ext_len` bytes, if one cannot:
/// one session of a format it may code (its own, its ladder's, the rasters it may follow
/// its input to) does not fit one extent.
pub fn formats_fit_extents(plans: &[&ProgramPlan], ext_len: u64) -> Result<(), String> {
    let opt = encoder_options();
    for p in plans.iter().filter(|p| p.codec == CodecPlan::Mpeg2) {
        for f in p
            .ladder
            .iter()
            .flat_map(|f| f.rasters().iter().chain([f]))
            .chain([&p.format])
        {
            let (_, q) =
                tb_m2v_encoder::tick::slab_bytes(&session_config(&p.at(*f), 0, 1), &opt, ext_len)
                    .map_err(|e| format!("{}: {e}", f.name()))?;
            if q == 0 {
                return Err(format!(
                    "one {} session does not fit an extent of {} MiB ([tuning.gpu] extent_mib)",
                    f.name(),
                    ext_len >> 20
                ));
            }
        }
    }
    Ok(())
}

/// The extents of the hub of `plans` (SPEC §13.4), from `[tuning.gpu]`: how many there may
/// be, and the host memory each has. `card`: the hub's device is a card.
///
/// The number is not a limit an operator sets, and does not come from the programs at
/// start: on a card it is what [`EXTENTS_SPAN`] holds, so the card's own memory is what
/// bounds the extents mapped (the driver is asked for each, and the card's one account
/// grants it); on the reference device what [`REF_SPAN`] holds, or twice what the programs
/// need and four if that is more. An extent that is not mapped costs no device memory, and no host
/// memory either: the slabs are the part of the host arena that is page-locked slab by
/// slab, as extents are made, and given back with them (`memory`).
///
/// The slab is what the batch of any format the server codes needs to use a whole extent
/// ([`Format::all`]): a program a reload brings finds the same room as one of the start.
/// (Until 2026-12-03 it was sized for the formats of the programs at start, and a format
/// met later got a smaller batch.)
pub fn extent_setup(
    plans: &[&ProgramPlan],
    plan: crate::config::ExtentPlan,
    card: bool,
) -> Result<crate::memory::ExtentSetup, String> {
    let opt = encoder_options();
    formats_fit_extents(plans, plan.bytes)?;
    let mut slab_len = 0;
    for f in Format::all() {
        // (a format that does not fit an extent is refused where a program asks for it)
        if let Ok((host, q)) = tb_m2v_encoder::tick::slab_bytes(&format_config(f), &opt, plan.bytes)
            && q > 0
        {
            slab_len = slab_len.max(host);
        }
    }
    let need = extents_needed(plans, plan.bytes)?;
    let cap = if card {
        usize::try_from(EXTENTS_SPAN / plan.bytes.max(1)).unwrap_or(usize::MAX)
    } else {
        usize::try_from(REF_SPAN / plan.bytes.max(1))
            .unwrap_or(0)
            .max(2 * need + 4)
    };
    Ok(crate::memory::ExtentSetup {
        plan,
        cap: cap
            .max(plan.at_start as usize)
            .max(need + plan.spare as usize),
        // (whole huge pages: a slab's lock then handles thirteen pages, not 6,400)
        slab_len: slab_len.div_ceil(HUGE_PAGE) * HUGE_PAGE,
        floor: crate::memory::FREE_FLOOR,
    })
}

/// The extents of `ext_len` bytes the hub of `plans` needs: for each kind of session of
/// the MPEG-2 programs in their own formats, its sessions over its quantum, rounded up; and
/// one for the picture converter.
pub fn extents_needed(plans: &[&ProgramPlan], ext_len: u64) -> Result<usize, String> {
    let opt = encoder_options();
    let mut kinds: Vec<(SessionConfig, u32, u32)> = Vec::new();
    for p in plans.iter().filter(|p| p.codec == CodecPlan::Mpeg2) {
        let c = session_config(p, 0, 1);
        match kinds.iter_mut().find(|(k, _, _)| k.same_format(&c)) {
            Some((_, n, _)) => *n += 1,
            None => {
                let (_, q) = tb_m2v_encoder::tick::slab_bytes(&c, &opt, ext_len)
                    .map_err(|e| format!("{}: {e}", p.format.name()))?;
                if q == 0 {
                    return Err(format!(
                        "one {} session does not fit an extent of {} MiB",
                        p.format.name(),
                        ext_len >> 20
                    ));
                }
                kinds.push((c, 1, q));
            }
        }
    }
    // (and one for the picture converter)
    Ok(1 + kinds
        .iter()
        .map(|(_, n, q)| n.div_ceil(*q) as usize)
        .sum::<usize>())
}

/// The hub's arenas, and how the host arena is divided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HubArenas {
    /// The arenas' sizes.
    pub sizes: ArenaSizes,
    /// Bytes at the head of the host arena that are in use from the start (page-locked when
    /// the device is made): the tables, the conversion's scratch and staging area. The
    /// rest, the tail, is locked piece by piece as it comes into use: the H.264 programs'
    /// picture slots, and above them the extents' slabs.
    pub host_head: u64,
}

/// The hub's base arenas (what is sized at start; the sessions' device memory is in extents
/// beyond the device arena, and the H.264 programs' pictures on the card too,
/// `crate::pictures`): for the conversion of live inputs' pictures, if any, `conv_bytes` of
/// the device arena, the scratch that goes with them, and `stage_bytes` of both arenas; and
/// in the host arena the tables and, as its tail, `picture_slots` picture slots of the
/// H.264 programs and the extents' slabs (address space for every slot and every extent
/// there may be; memory for the slots that are held and the extents that are mapped).
pub fn hub_arena_sizes(
    ext: &crate::memory::ExtentSetup,
    conv_bytes: u64,
    stage_bytes: u64,
    picture_slots: usize,
) -> HubArenas {
    // (the converter's classes are in an extent, `DevConv::new`: only its staging area is
    // in the device arena)
    let (conv_dev, conv_host) = match conv_bytes {
        0 => (0, 0),
        _ => (
            stage_bytes + (1 << 20),
            devconv::SCRATCH + stage_bytes + (1 << 20),
        ),
    };
    // (whole huge pages, so that the tail and every slab in it begin at one)
    let host_head = (conv_host + (1 << 20)).div_ceil(HUGE_PAGE) * HUGE_PAGE;
    HubArenas {
        sizes: ArenaSizes {
            device: conv_dev + (1 << 20),
            host: host_head
                + crate::pictures::host_bytes(picture_slots)
                + ext.cap as u64 * ext.slab_len,
        },
        host_head,
    }
}

/// The configurations of the MPEG-2 programs among `plans` ([`session_configs`]: those the
/// hub's encoder opens sessions for).
pub fn mpeg2_configs(plans: &[&ProgramPlan]) -> Vec<SessionConfig> {
    session_configs(plans)
        .into_iter()
        .zip(plans)
        .filter(|(_, p)| p.codec == CodecPlan::Mpeg2)
        .map(|(c, _)| c)
        .collect()
}

/// The hub's tick, 27 MHz ticks: 1001/60000 s, the frame period of 59.94 Hz. Every format
/// the server codes has a frame period that is a whole number of it ([`Format::fps`]: 59.94
/// or 29.97 Hz; `extent_tests::every_format_is_a_whole_number_of_ticks`), so the tick does not
/// depend on the line-up and a reload may bring any format (SPEC §12.1, §13.4). Until
/// 2026-12-03 it was the shortest frame period of the formats at start, and a plant that
/// started without a 59.94 Hz program could not take one without a restart.
///
/// The hub does not wake at every tick: only at the ticks of its [`stride`] and at those a
/// program is due at ([`works_at`]). So a plant of 29.97 Hz programs works at every other
/// tick, exactly as it did when its tick was their period, its deadlines are those of that
/// period ([`span`]), and nothing of it changes until a 59.94 Hz program is there.
pub const HUB_TICK: u64 = HZ * 1001 / 60_000;

/// The shortest frame period over every format a program of `plans` may code (its ladder),
/// 27 MHz ticks: what the programs' grids are laid out by ([`grid_origin`]). It was the
/// hub's tick until 2026-12-03; the grids are still laid out by it, so a plant's programs
/// have their pictures where they had them.
pub fn grid_period(plans: &[&ProgramPlan]) -> u64 {
    plans
        .iter()
        .flat_map(|p| p.ladder.iter().copied().chain([p.format]))
        .map(|f| {
            let (n, d) = f.fps();
            HZ * u64::from(d) / u64::from(n)
        })
        .min()
        .unwrap_or(HZ / 30)
}

/// The ticks of the shortest frame period any program codes now: `every` is each program's
/// frame period in ticks. Without a program: two (29.97 Hz, the tick a plant without
/// programs had). The hub's work comes at most once in so many ticks; what was counted in
/// ticks when the tick was that period (how far behind the hub may be, [`MAX_BEHIND`]) is
/// counted in strides.
pub fn stride(every: &[u64]) -> u64 {
    every.iter().copied().min().unwrap_or(2).max(1)
}

/// Whether the hub works at tick `k` (at time `t`, the hub's ticks counted from its `p0`):
/// at the ticks of its [`stride`], and at any tick a program is due at (`grids`: each
/// program's grid, its origin and its frame period in ticks). At the others nothing would
/// be done, and the hub does not wake: a reload is taken at the next tick it works at.
pub fn works_at(
    k: u64,
    t: u64,
    tick: u64,
    grids: impl Iterator<Item = (u64, u64)> + Clone,
) -> bool {
    let tick = tick.max(1);
    let stride = grids.clone().map(|g| g.1.max(1)).min().unwrap_or(2);
    k.is_multiple_of(stride)
        || grids
            .clone()
            .any(|(p0, every)| t >= p0 && ((t - p0) / tick).is_multiple_of(every.max(1)))
}

/// The ticks a tick's work has: up to the next tick at which a program is due, and not more
/// than a [`stride`]. `grids` is each program's grid: its origin, and its frame period in
/// ticks. A plant of 29.97 Hz programs whose grids are all the same has two ticks (its frame
/// period, as before the tick was fixed); as soon as a program is due at the next tick, one.
pub fn span(t: u64, tick: u64, grids: impl Iterator<Item = (u64, u64)> + Clone) -> u64 {
    let tick = tick.max(1);
    let stride = grids.clone().map(|g| g.1.max(1)).min().unwrap_or(2);
    // (as the hub finds a program due: whole frame periods from its grid's origin)
    let due_at = |at: u64| {
        grids
            .clone()
            .any(|(p0, every)| at >= p0 && ((at - p0) / tick).is_multiple_of(every.max(1)))
    };
    (1..stride).find(|n| due_at(t + n * tick)).unwrap_or(stride)
}

/// Where the grid of the `n`th program of its format starts, the hub's at `p0` with a tick
/// of `tick`: a program whose frame period is several ticks has its pictures on one tick in
/// so many, and the programs take those ticks in turn.
///
/// With every grid at `p0`, every 30-frame program of a 60-tick plant had its picture on the
/// even ticks: of 64 programs (sixteen 1080i, sixteen 480i, 32 at 720p) the even ticks coded
/// 64 pictures and the odd ones 32 or fewer, 11.8 ms against 6 ms where 12.9 ms is the limit,
/// and a tick in a few thousand ended late (nixark, 2026-12-02). A program that may step to
/// a longer period (its ladder) has its turn from the start: a step does not move its grid.
pub fn grid_origin(p0: u64, tick: u64, p: &ProgramPlan, n: u64) -> u64 {
    let turns = p
        .ladder
        .iter()
        .copied()
        .chain([p.format])
        .map(|f| {
            let (n, d) = f.fps();
            HZ * u64::from(d) / u64::from(n) / tick.max(1)
        })
        .max()
        .unwrap_or(1)
        .max(1);
    p0 + n % turns * tick
}

/// The arenas of an encoder without a pool (a timing of the kernels, a test; the hub's are
/// [`hub_arena_sizes`]): what a set of sessions needs, measured by opening them in a probe
/// encoder, with a quarter more for batches made at run time, and for the conversion of live inputs'
/// pictures, if any, `conv_bytes` of the device arena, the scratch that goes with them, and
/// `stage_bytes` of both arenas; and `pictures` (device, host) for pictures of the caller's.
pub fn arena_sizes(
    cfgs: &[SessionConfig],
    conv_bytes: u64,
    stage_bytes: u64,
    pictures: (u64, u64),
) -> Result<ArenaSizes, tb_m2v_encoder::EncoderError> {
    const HUGE: u64 = 1 << 56;
    let mut e = Encoder::new(
        encoder_options(),
        ArenaSizes {
            device: HUGE,
            host: HUGE,
        },
    );
    for c in cfgs {
        e.open(c)?;
    }
    let (d, h) = e.free_bytes();
    let pad = |x: u64| x + x / 4 + (64 << 20);
    let (conv_dev, conv_host) = match conv_bytes {
        0 => (0, 0),
        n => (
            n + stage_bytes + (1 << 20),
            devconv::SCRATCH + stage_bytes + (1 << 20),
        ),
    };
    Ok(ArenaSizes {
        device: pad(HUGE - d) + conv_dev + pictures.0,
        host: pad(HUGE - h) + conv_host + pictures.1,
    })
}

/// How many tick periods the hub may be behind its clock. Every tick is due at its own time,
/// so a hub that falls behind (a stall, or more work than a period holds) would make each
/// later picture late by as much until it has worked the time off, a period's work at a time.
/// Past this the hub makes the frame periods it missed up at once: every program's pictures
/// of those periods are repeats made on the host (the encoders are held, nothing is
/// converted), which cost next to nothing, and it goes on from the present one with a key
/// frame. A receiver holds the last picture, which is what a stall is.
///
/// The periods are not left out: an encoder session counts its display time by the pictures
/// it is given, and a session given none for a stretch stamps every later picture that much
/// early, for good (measured with the sync clip: a stall of 150 ms left the sound 150 ms
/// behind its pictures until the server was started again).
pub const MAX_BEHIND: u64 = 3;

/// How long the hub's ticks take: the encoder's whole work for one frame period (queueing,
/// the device, rate control between its phases), measured around the engine's tick. This is
/// the load the deadline policy answers, seen before any picture is given up.
#[derive(Debug, Clone, Default)]
pub struct HubStats {
    /// Ticks that ran the encoder.
    pub ticks: Counter,
    /// Their duration, summed, in microseconds.
    pub busy_us: Counter,
    /// Where a tick's time goes, summed, in microseconds: the hub's own work before the
    /// device's (choosing each program's picture, captions, slates, queueing conversions),
    /// writing and queueing the conversion plan (with the upload of pictures in host
    /// memory), the encoder's tick, and waiting for the conversions to end.
    pub phase_us: [Counter; 4],
    /// Ticks that ended after their deadline (85 % of a tick period after the wake).
    pub late: Counter,
    /// Ticks the MPEG-2 encoder's deadline policy had coded at reduced effort (without the
    /// second motion pass), because they would not have fitted at full effort.
    pub reduced: Counter,
    /// Frame periods no picture was made for, because the hub was too far behind
    /// ([`MAX_BEHIND`]).
    pub skipped: Counter,
    /// The longest tick of the last second, microseconds.
    pub max_us: Gauge,
    /// The period the hub's work comes at, microseconds: the shortest frame period of the
    /// programs coded now (one or two of the hub's ticks, [`stride`]).
    pub period_us: Gauge,
    /// Per carrier: the statmux's pool and the sum of its programs' mux rates (elementary
    /// bit/s; the second never above the first, SPEC §8.4).
    pub statmux: Vec<(CarrierId, Gauge, Gauge)>,
    /// Where the statmux's series are: a carrier a reload adds gets its own, one it takes off
    /// loses them.
    pub statmux_group: Option<crate::control::SeriesGroup>,
    /// The decoder workers made ahead (`crate::ready`): each tick's length is told to their
    /// gate (a worker opens its device only while the ticks have room for what that costs
    /// them), and the card's account counts what they hold and takes it back first.
    pub ready: Option<Arc<crate::ready::ReadyWorkers>>,
}

impl HubStats {
    /// Registers them.
    pub fn register(&self, reg: &mut crate::control::Registry) {
        use crate::control::Value::{Counter as C, Gauge as G};
        reg.add("video_ticks_total", vec![], C(self.ticks.clone()));
        reg.add("video_ticks_skipped_total", vec![], C(self.skipped.clone()));
        reg.add(
            "video_tick_microseconds_total",
            vec![],
            C(self.busy_us.clone()),
        );
        for (name, c) in ["prepare", "convert_submit", "encode", "convert_finish"]
            .iter()
            .zip(&self.phase_us)
        {
            reg.add(
                "video_tick_phase_microseconds_total",
                vec![("phase", (*name).to_owned())],
                C(c.clone()),
            );
        }
        reg.add("video_ticks_late_total", vec![], C(self.late.clone()));
        reg.add("video_ticks_reduced_total", vec![], C(self.reduced.clone()));
        reg.add(
            "video_tick_max_microseconds",
            vec![],
            G(self.max_us.clone()),
        );
        reg.add(
            "video_tick_period_microseconds",
            vec![],
            G(self.period_us.clone()),
        );
    }

    /// Registers the statmux's gauges of each carrier.
    pub fn register_statmux(
        &mut self,
        reg: &mut crate::control::Registry,
        ids: &[crate::ids::CarrierId],
    ) {
        self.statmux_group = Some(reg.handle());
        for &id in ids {
            self.add_statmux(id);
        }
    }

    /// Adds carrier `id`'s statmux series (to the group of [`HubStats::register_statmux`]).
    fn add_statmux(&mut self, id: CarrierId) {
        use crate::control::Value::Gauge as G;
        let (pool, committed) = (Gauge::default(), Gauge::default());
        if let Some(g) = &self.statmux_group {
            let l = || vec![("carrier", id.to_string())];
            g.add([
                crate::control::Series {
                    name: "statmux_pool_bps",
                    labels: l(),
                    value: G(pool.clone()),
                },
                crate::control::Series {
                    name: "statmux_committed_bps",
                    labels: l(),
                    value: G(committed.clone()),
                },
            ]);
        }
        self.statmux.push((id, pool, committed));
    }

    /// Retires carrier `id`'s statmux series.
    fn retire_statmux(&mut self, id: CarrierId) {
        use crate::control::Value::Gauge as G;
        let gone: Vec<crate::control::Value> = self
            .statmux
            .iter()
            .filter(|(c, _, _)| *c == id)
            .flat_map(|(_, p, c)| [G(p.clone()), G(c.clone())])
            .collect();
        if let Some(g) = &self.statmux_group {
            g.retire_values(&gone);
        }
        self.statmux.retain(|(c, _, _)| *c != id);
    }
}

/// The hub's timing.
#[derive(Debug, Clone)]
pub struct HubTiming {
    /// Process time of frame 0 of every program.
    pub p0: u64,
    /// Δ: frames are submitted this long before they are presented.
    pub delay: u64,
    /// The epoch, for deadlines in real time (`None` offline: no deadline policy).
    pub epoch: Option<Instant>,
    /// Presentation time at which the programs end (offline runs): no frame is submitted
    /// for it or later, every session is closed so its last GOP is coded, and the streams end
    /// with `sequence_end_code`.
    pub end: Option<u64>,
    /// Where the hub accounts its ticks.
    pub stats: HubStats,
}

/// A reload's part for the hub (SPEC §13.4, [`crate::reload`]), carried out at its next tick:
/// the settings at once; each program's floor, weight, importance, names and subtitle file
/// at once; a program whose stream changes is switched to its new plan through the
/// step-down's machinery (SPEC §12.1) as soon as no other switch is in progress.
pub struct HubReload {
    /// Its number among the reloads sent to the hub, from 1, and where the hub says which
    /// it has taken and what it has still to carry out (`reload::HubProgress`): a later step
    /// of a reload waits for it.
    pub seq: u64,
    /// See `seq`.
    pub progress: Arc<crate::reload::HubProgress>,
    /// The PCR interval, ms, when it changes (no carrier runs then, `reload::Plan::output`):
    /// the transport rates of the programs added from now on are counted with it.
    pub pcr_ms: Option<u64>,
    /// The programs that change, each with its captions when its subtitle file changes (read
    /// before, off the hub's thread).
    pub programs: Vec<(crate::reload::ProgramChange, Option<Subtitles>)>,
    /// The statmux's settings.
    pub statmux: Option<crate::config::StatmuxPlan>,
    /// The overload governor's settings.
    pub overload: Option<crate::config::OverloadPlan>,
    /// Programs added, each started when its turn comes ([`Join`]).
    pub add: Vec<Join>,
    /// Programs taken off, by id, each ended when its turn comes; the hub sets the time its
    /// audio ends with it (`audio::AudioLeave::until`).
    pub remove: Vec<(crate::ids::ProgramId, Arc<std::sync::atomic::AtomicU64>)>,
    /// Carriers added (before their programs, in `add`): with the statmux, a controller each,
    /// with the transport pool left for video and the flexible audio budget.
    pub carriers: Vec<(CarrierId, u64, Arc<crate::audio::CarrierFlex>)>,
    /// Carriers taken off: with the statmux, each controller goes once the carrier's
    /// programs (in `remove`) have.
    pub carriers_gone: Vec<CarrierId>,
    /// The experiment, when its file changed (GUIDE §13): every program's settings, its
    /// schedules counted from this tick, and the muxes' guard that no video PID runs dry.
    pub experiment: Option<Option<crate::config::ExperimentPlan>>,
    /// Programs whose passthrough the reload made anew, each with its video's new end
    /// (`None`: its video does not opt in): taken once the old one is idle
    /// ([`HubSession::pass_next`]).
    pub pass: Vec<(crate::ids::ProgramId, Option<HubPass>)>,
}

/// The gauges of a program's frame on air ([`HubSession::raster`]), showing `f`.
pub fn format_gauges(f: Format) -> [Gauge; 3] {
    let g = [Gauge::default(), Gauge::default(), Gauge::default()];
    set_format_gauges(&g, f);
    g
}

fn set_format_gauges(g: &[Gauge; 3], f: Format) {
    let (w, h) = f.size();
    g[0].set(u64::from(w));
    g[1].set(u64::from(h));
    g[2].set(u64::from(
        f.aspect() == crate::config::DisplayAspect::SixteenByNine,
    ));
}

impl HubSession {
    /// Shows the format of its plan in its gauges.
    fn show_format(&self) {
        set_format_gauges(&self.raster, self.plan.format);
    }
}

/// The program `want` codes the same stream as `have`: no encoder switch is needed to go from
/// one to the other (only what the statmux, the governor or the tables use differs). An
/// MPEG-2 program that may pass its input keeps the dry margin free in its buffer
/// ([`session_config`]): opting its video in or out is another stream.
fn same_stream(want: &ProgramPlan, have: &ProgramPlan) -> bool {
    want.format == have.format
        && want.max_bps == have.max_bps
        && want.vbv_bits == have.vbv_bits
        && (want.codec != CodecPlan::Mpeg2
            || want.passthrough.is_some() == have.passthrough.is_some())
        && want.film == have.film
        && want.codec == have.codec
        && want.raster_source == have.raster_source
        && want.aspect == have.aspect
}

/// Notes that the picture presented at `pts` was submitted now (the last two seconds' at
/// most are kept).
fn record(sent: &mut VecDeque<(i64, Instant)>, pts: i64) {
    while sent.len() >= 256
        || sent
            .front()
            .is_some_and(|(_, at)| at.elapsed().as_secs() >= 2)
    {
        sent.pop_front();
    }
    sent.push_back((pts, Instant::now()));
}

/// The `cc_data()` of program `s`'s next picture from its caption feed (`crate::captions`),
/// the program's tables told of each change of the services it sends (`unix`: now, seconds).
fn feed_picture(s: &mut HubSession, p: &crate::captions::Picture, unix: i64, cc: &mut Vec<u8>) {
    let (tables, tx, id, number) = (&s.tables, &s.tx, s.plan.id, s.plan.psip.number);
    let mut announce = |svc: tb_captions::switch::Services, lang: tb_psip::text::Lang| {
        tables.switch_captions(
            id,
            number,
            crate::config::caption_services(svc, lang),
            unix,
            tx,
        )
    };
    s.captions.picture(p, &mut announce, cc);
}

/// Hands a coded picture to its program's carrier, its times moved onto the carrier's STC.
fn deliver(s: &HubSession, c: Coded, reconfig: Option<VideoReconfig>) {
    let v = VideoAu {
        data: c.data,
        pts: Stc(s.stc0 + (c.pts.max(0) as u64) * 300),
        dts: Stc(s.stc0 + (c.dts.max(0) as u64) * 300),
        keyframe: c.keyframe,
        max_bps: c.max_bps,
        reconfig,
    };
    // (an access unit lost before: the carrier is told first, so this one waits for a key
    // frame if it is not one)
    if s.lost.get() && s.tx.try_send(CarrierMsg::VideoLost(s.plan.id)).is_ok() {
        s.lost.set(false);
    }
    match s.tx.try_send(CarrierMsg::Video(s.plan.id, v)) {
        Ok(()) => s.delivered.inc(),
        Err(_) => {
            s.lost.set(true);
            s.dropped.inc()
        }
    }
}

/// The end of the run: every encoder closed, its last pictures coded and delivered, each
/// stream ended.
fn finish<D: SurfaceDevice>(
    eng: &mut Engine<D>,
    sessions: &mut [HubSession],
    encs: &mut [Box<dyn ProgramEncoder<D>>],
) -> Result<(), String> {
    let mut cx = Cx { eng, dc: None };
    for e in encs.iter_mut() {
        if let Some(p) = e.as_pass() {
            // everything it holds, now
            p.set_grant(u64::MAX, None);
        }
        e.close(&mut cx)?;
    }
    for _ in 0..64 {
        let done = encs.iter().all(|e| e.closed(&cx));
        cx.eng.tick(None).map_err(|e| e.to_string())?;
        for (s, e) in sessions.iter_mut().zip(encs.iter_mut()) {
            e.after_tick(&mut cx);
            // (an encoder worker is given the time to code what it holds)
            e.wait(&mut cx, Instant::now() + Duration::from_secs(5));
            while let Some(c) = e.take(&mut cx) {
                deliver(s, c, None);
            }
        }
        if done {
            // (the streams end here: the mux sends no repeat after their last access units)
            for s in sessions.iter() {
                let _ = s.tx.try_send(CarrierMsg::VideoEnd(s.plan.id));
            }
            return Ok(());
        }
    }
    Err("sessions did not close".into())
}

/// One carrier's statmux.
struct SmCarrier {
    id: CarrierId,
    /// Its controller (`None` only where one could not be made).
    ctl: Option<tb_statmux::Controller>,
    /// The flexible audio budget and its bookkeeping.
    flex: FlexState,
}

struct Statmux {
    carriers: Vec<SmCarrier>,
    pcr_ms: u64,
    next_tick: u64,
    /// The settings now (a reload changes them).
    plan: crate::config::StatmuxPlan,
    /// Carriers a reload took off: each controller goes once the carrier's programs have.
    leaving: Vec<CarrierId>,
    /// Mux rates the carriers were not given yet.
    owed: RatesOwed,
}

/// Mux rates a carrier was not given: its queue was full when the statmux's command came
/// (the carrier's thread is behind; access units are being dropped too). The controller
/// counts the rate as the mux's from the command on, so it is given again at every pass of
/// the hub until it is taken, the newest of a program in place of an older one; and while a
/// program is owed one, its encoder is given no new rate ([`run_commands`]), so that a raise
/// does not reach the encoder before the mux.
#[derive(Default)]
struct RatesOwed(Vec<(crate::ids::ProgramId, u64)>);

impl RatesOwed {
    fn owes(&self, id: crate::ids::ProgramId) -> bool {
        self.0.iter().any(|(p, _)| *p == id)
    }

    /// The rate `ts` (transport) of program `id`, given through `send` (`false`: the queue
    /// is full). One not given is owed; an older one owed is forgotten either way. Returns
    /// whether it was given.
    fn give(&mut self, id: crate::ids::ProgramId, ts: u64, send: impl FnOnce(u64) -> bool) -> bool {
        self.0.retain(|(p, _)| *p != id);
        let given = send(ts);
        if !given {
            self.0.push((id, ts));
        }
        given
    }

    /// Gives what is owed again. `send` returns `None` for a program that is gone (nothing
    /// is owed to it).
    fn again(&mut self, mut send: impl FnMut(crate::ids::ProgramId, u64) -> Option<bool>) {
        self.0.retain(|&(id, ts)| send(id, ts) == Some(false));
    }
}

impl Statmux {
    fn ctl(&self, c: CarrierId) -> Option<&tb_statmux::Controller> {
        self.carriers
            .iter()
            .find(|x| x.id == c)
            .and_then(|x| x.ctl.as_ref())
    }

    fn ctl_mut(&mut self, c: CarrierId) -> Option<&mut tb_statmux::Controller> {
        self.carriers
            .iter_mut()
            .find(|x| x.id == c)
            .and_then(|x| x.ctl.as_mut())
    }

    /// The transport rate the mux is to deliver the encoder's stream of `s` at now, as the
    /// controller has it: its last grant, or what a restart gave a new stream (SPEC §8.5).
    /// `None` without a controller for the program.
    fn mux_ts(&self, s: &HubSession) -> Option<u64> {
        let (_, mux) = self.ctl(s.carrier)?.rates(s.plan.id.statmux())?;
        Some(s.plan.ts_bps_for(mux, self.pcr_ms))
    }
}

/// The session of the program a statmux command of carrier `carrier` names.
fn session_of(
    sessions: &[HubSession],
    carrier: CarrierId,
    program: tb_statmux::ProgramKey,
) -> Option<usize> {
    sessions
        .iter()
        .position(|s| s.carrier == carrier && s.plan.id.statmux() == program)
}

fn run_commands<D: SurfaceDevice>(
    cmds: Vec<tb_statmux::Command>,
    carrier: CarrierId,
    sm: &mut Statmux,
    sessions: &[HubSession],
    encs: &mut [Box<dyn ProgramEncoder<D>>],
    cx: &mut Cx<'_, D>,
) {
    for c in cmds {
        match c {
            tb_statmux::Command::Encoder { program, bps } => {
                // Every one is answered: the ticket, or that the encoder was not given the
                // rate (it refused, or the program has no session yet). A lowering answered
                // by neither would wait for good, and the program with it.
                // (While the mux is owed a rate of the program, its encoder is given none:
                // the mux first.)
                let set = session_of(sessions, carrier, program)
                    .filter(|si| !sm.owed.owes(sessions[*si].plan.id))
                    .and_then(|si| encs.get_mut(si))
                    .map(|enc| enc.set_rate(cx, bps));
                let Some(ctl) = sm.ctl_mut(carrier) else {
                    continue;
                };
                match set {
                    Some(Ok(t)) => ctl.ticket(program, bps, t),
                    Some(Err(e)) => {
                        tracing::warn!("statmux set_rate: {e}");
                        ctl.refused(program);
                    }
                    None => ctl.refused(program),
                }
            }
            tb_statmux::Command::Mux { program, bps } => {
                let Some(si) = session_of(sessions, carrier, program) else {
                    continue;
                };
                let s = &sessions[si];
                // (a passed stream is in the format at the top of the ladder)
                let plan = match &s.pass {
                    Some(p) if p.on => &p.top,
                    _ => &s.plan,
                };
                let ts = plan.ts_bps_for(bps, sm.pcr_ms);
                let id = s.plan.id;
                let given = sm.owed.give(id, ts, |ts| {
                    s.tx.try_send(CarrierMsg::VideoRate(id, ts)).is_ok()
                });
                if !given {
                    tracing::error!(
                        parent: &s.ctx,
                        "statmux: the carrier's queue is full: the mux rate of {ts} bit/s is \
                         given again at the next pass"
                    );
                }
            }
        }
    }
}

/// A carrier's auto audio tracks as the statmux sees them.
struct FlexState {
    flex: std::sync::Arc<crate::audio::CarrierFlex>,
    /// The video pool with every auto track at its ceiling (the configuration's).
    base_ts: u64,
    /// The programs' fixed transport overhead (for the elementary pool).
    overhead_ts: u64,
    /// Per track: since when it has wanted less than it was granted.
    down_since: std::collections::BTreeMap<crate::ids::TrackId, u64>,
    /// The elementary pool asked of the controller last.
    requested: u64,
}

/// A track that dropped to a cheaper mode gives its rate back after this long (its frames at
/// the old rate have left the mux by then).
const FLEX_RELEASE: u64 = HZ;

use crate::config::pool_es;

impl FlexState {
    /// The transport pool when the tracks hold `rates`: the base, with what each track
    /// leaves of its ceiling, less what a track holds above its ceiling (a track a reload
    /// added has none: its whole rate comes from video).
    fn pool_ts(
        &self,
        tracks: &[std::sync::Arc<crate::audio::FlexTrack>],
        rates: impl Iterator<Item = u64>,
    ) -> u64 {
        let (ceilings, held) = tracks
            .iter()
            .zip(rates)
            .fold((0u64, 0u64), |(c, h), (t, r)| (c + t.ceiling_ts, h + r));
        (self.base_ts + ceilings).saturating_sub(held)
    }

    /// One pass (SPEC §8.4): a track wanting less is granted less after [`FLEX_RELEASE`] and
    /// the pool grows; a track wanting more makes the pool shrink and is granted when the
    /// controller has reached the smaller pool.
    fn step(&mut self, ctl: &mut tb_statmux::Controller, now: u64) {
        use std::sync::atomic::Ordering::Relaxed;
        // (a track taken off that holds nothing is forgotten, its ceiling kept in the base:
        // the pool does not change, and the list does not grow with reloads)
        for t in self.flex.tracks() {
            if let Some(ceiling) = self.flex.forget(&t) {
                self.base_ts += ceiling;
                self.down_since.remove(&t.id);
            }
        }
        let tracks = self.flex.tracks();
        if tracks.is_empty() {
            return;
        }
        let mut hold = Vec::with_capacity(tracks.len());
        let mut ups = Vec::new();
        for (k, t) in tracks.iter().enumerate() {
            let (w, mut g) = (t.want_ts.load(Relaxed), t.granted_ts.load(Relaxed));
            if w < g {
                let since = *self.down_since.entry(t.id).or_insert(now);
                if now >= since + FLEX_RELEASE {
                    tracing::info!(
                        program = t.id.program.get(),
                        pid = t.id.pid.get(),
                        "audio rate given back to video: {} -> {} bit/s (transport)",
                        g,
                        w
                    );
                    t.granted_ts.store(w, Relaxed);
                    g = w;
                    self.down_since.remove(&t.id);
                }
            } else {
                self.down_since.remove(&t.id);
            }
            if w > g {
                ups.push(k);
            }
            hold.push(w.max(g));
        }
        let target = pool_es(self.pool_ts(&tracks, hold.into_iter()), self.overhead_ts);
        if target != self.requested {
            match ctl.request_pool(target) {
                Ok(()) => self.requested = target,
                Err(e) => {
                    tracing::warn!("statmux: an audio track's wider mode does not fit: {e}");
                    return;
                }
            }
        }
        if !ups.is_empty() && ctl.pool() <= self.requested {
            for k in ups {
                let Some(t) = tracks.get(k) else {
                    continue;
                };
                let w = t.want_ts.load(Relaxed);
                tracing::info!(
                    program = t.id.program.get(),
                    pid = t.id.pid.get(),
                    "audio rate granted from the video pool: {} -> {} bit/s (transport)",
                    t.granted_ts.load(Relaxed),
                    w
                );
                t.granted_ts.store(w, Relaxed);
            }
        }
    }
}

fn statmux_setup(setup: &StatmuxSetup, sessions: &[HubSession]) -> Result<Statmux, String> {
    let mut sm = Statmux {
        carriers: Vec::new(),
        pcr_ms: setup.pcr_ms,
        next_tick: 0,
        plan: setup.plan,
        leaving: Vec::new(),
        owed: RatesOwed::default(),
    };
    for (id, pool_ts, carrier_flex) in &setup.carriers {
        // (a carrier with no program has a controller too: a reload may add one)
        let progs: Vec<&HubSession> = sessions.iter().filter(|s| s.carrier == *id).collect();
        sm.carriers.push(sm_carrier(
            &setup.plan,
            setup.pcr_ms,
            (*id, *pool_ts, carrier_flex.clone()),
            &progs,
        )?);
    }
    Ok(sm)
}

/// The statmux of carrier `id` with the transport pool `pool_ts` left for video and its
/// flexible audio budget, for its programs `progs` (none for a carrier a reload adds: its
/// programs join it as programs a reload adds).
fn sm_carrier(
    plan: &crate::config::StatmuxPlan,
    pcr_ms: u64,
    (id, pool_ts, carrier_flex): (CarrierId, u64, std::sync::Arc<crate::audio::CarrierFlex>),
    progs: &[&HubSession],
) -> Result<SmCarrier, String> {
    // Elementary pool: the transport pool less each program's fixed overhead, at 184/188.
    let plans: Vec<ProgramPlan> = progs.iter().map(|s| s.plan.clone()).collect();
    let overhead = crate::config::video_overhead_ts(&plans, pcr_ms);
    let mut flex = FlexState {
        flex: carrier_flex,
        base_ts: pool_ts,
        overhead_ts: overhead,
        down_since: std::collections::BTreeMap::new(),
        requested: 0,
    };
    let tracks = flex.flex.tracks();
    // The pool starts with what the auto tracks leave of their ceilings.
    let start_ts = flex.pool_ts(
        &tracks,
        tracks
            .iter()
            .map(|t| t.granted_ts.load(std::sync::atomic::Ordering::Relaxed)),
    );
    let pool_es = pool_es(start_ts, overhead);
    flex.requested = pool_es;
    let params: Vec<(tb_statmux::ProgramKey, tb_statmux::ProgramParams)> = progs
        .iter()
        .map(|s| {
            (
                s.plan.id.statmux(),
                tb_statmux::ProgramParams {
                    min_bps: s.plan.min_bps,
                    max_bps: s.plan.max_bps,
                    weight: s.plan.weight,
                },
            )
        })
        .collect();
    let cfg = tb_statmux::Config {
        pool_bps: pool_es,
        alpha: plan.alpha,
        max_step: plan.max_step,
        hysteresis: plan.hysteresis,
        smoothing: 0.3,
        delay: HZ / 2,
    };
    let (ctl, _) = tb_statmux::Controller::new(cfg, &params)
        .map_err(|e| format!("statmux carrier {id}: {e}"))?;
    Ok(SmCarrier {
        id,
        ctl: Some(ctl),
        flex,
    })
}

/// The film assembler's settings for a format. Pictures shown for other than one frame period
/// carry repeat_first_field (H.264: a `pic_struct` of three fields or of frame doubling), which
/// only some sequences may use ([`crate::config::Format::repeats_allowed`]). For any other
/// format (1080p at 29.97) film mode makes one-period pictures, which the encoder always
/// accepts; a longer one would be refused there and its display time lost to the session's
/// clock.
fn film_cfg(format: crate::config::Format) -> tb_timeline::film::FilmCfg {
    tb_timeline::film::FilmCfg {
        interlaced: format.interlaced(),
        top_first: format.interlaced(),
        three: format.repeats_allowed(),
    }
}

/// The display unit of `format`'s grid (fields of an interlaced format, frame periods of a
/// progressive one) shown at process time `t`, the program's grid starting at `p0`: where a
/// film assembler's unit pushed at the frame period of `t` is (`tb_timeline::film`,
/// "Position"). Rounded down between units.
fn film_unit(format: Format, p0: u64, t: u64) -> u64 {
    let (n, d) = format.fps();
    let upf: u128 = if format.interlaced() { 2 } else { 1 };
    (u128::from(t.saturating_sub(p0)) * u128::from(n) * upf / (u128::from(HZ) * u128::from(d)))
        as u64
}

/// A film-mode program's pictures on its grid, for its encoder session now
/// (`tb_timeline::film`, "Position"): the assembler of its display units and where they are.
/// A new session gets a new track where its first picture is ([`FilmTrack::new`]); a track
/// that is not given every frame period (passthrough, a switch's gap) starts anew where it is
/// given one ([`FilmTrack::align`]). So every picture's presentation time and field parity are
/// those of its place on the program's grid, whichever session it is in.
struct FilmTrack<T> {
    asm: tb_timeline::film::Assembler<T>,
    format: Format,
    p0: u64,
}

impl<T> FilmTrack<T> {
    /// The pictures of a session in `format` whose first frame period is at process time `t`,
    /// on the grid from `p0`.
    fn new(format: Format, p0: u64, t: u64) -> Self {
        FilmTrack {
            asm: tb_timeline::film::Assembler::new(film_cfg(format), film_unit(format, p0, t)),
            format,
            p0,
        }
    }

    /// Before the units of the frame period at `t`: an assembler that is not there (frame
    /// periods it was not given) starts anew there, its queue given up. True if it did.
    fn align(&mut self, t: u64) -> bool {
        let at = film_unit(self.format, self.p0, t);
        if self.asm.next_unit() == at {
            return false;
        }
        self.asm = tb_timeline::film::Assembler::new(*self.asm.cfg(), at);
        true
    }

    /// The units of a frame period (after [`FilmTrack::align`]), and the picture decided, if
    /// one is, with its presentation time (90 kHz).
    fn frame(
        &mut self,
        units: impl IntoIterator<Item = tb_timeline::film::Unit<T>>,
    ) -> Option<(tb_timeline::film::Picture<T>, i64)> {
        for u in units {
            self.asm.push(u);
        }
        let pic = self.asm.pull()?;
        let pts = film_pts90(self.format, self.p0, pic.start);
        Some((pic, pts))
    }

    /// The pictures given out end at a frame boundary
    /// (`tb_timeline::film::Assembler::ends_on_frame`).
    fn at_frame(&self) -> bool {
        self.asm.ends_on_frame()
    }

    /// The switch fill after the pictures given out.
    fn fill(&self) -> FilmFill {
        FilmFill {
            at: self.asm.display_units(),
            cfg: *self.asm.cfg(),
            format: self.format,
        }
    }
}

/// Whether a program may switch its encoder session now as far as film mode goes: not in
/// film mode, or its pictures so far end at a frame boundary ([`FilmTrack::at_frame`]). A
/// session that ends on the other field would leave the next one, which starts at a frame
/// period, the wrong parity (H.262 §7.12, H.264 §D.2.3) where nothing fills between them
/// (H.264; MPEG-2 without the switch fill). With 3:2 pulldown about every other frame period
/// qualifies, so a switch waits a frame period at most now and then (a step of the overload
/// governor until its next decision).
fn film_at_frame<T>(track: Option<&FilmTrack<T>>) -> bool {
    track.is_none_or(FilmTrack::at_frame)
}

/// The presentation time (90 kHz) of display unit `unit` of `format`'s grid from `p0`
/// ([`film_unit`]).
fn film_pts90(format: Format, p0: u64, unit: u64) -> i64 {
    let (n, d) = format.fps();
    let upf: i128 = if format.interlaced() { 2 } else { 1 };
    (p0 / 300) as i64 + (i128::from(unit) * 90_000 * i128::from(d) / (i128::from(n) * upf)) as i64
}

/// Opens the encoder of `s`'s program for `plan` (its rung now), with the MPEG-2 session
/// configuration `cfg` (whose GOP phase an H.264 encoder's IDR pictures take), and for H.264
/// the workers' pool, the program's picture memory and how its stream starts after another
/// one (`start`, a switch; `None`: a full buffer).
#[allow(clippy::too_many_arguments, reason = "the encoder's whole setup")]
fn open_encoder<D: SurfaceDevice>(
    eng: &mut Engine<D>,
    s: &HubSession,
    plan: &ProgramPlan,
    cfg: &SessionConfig,
    h264: Option<&H264Setup>,
    pics: Option<Pictures>,
    offline: bool,
    start: Option<Start>,
) -> Result<Box<dyn ProgramEncoder<D>>, String> {
    match plan.codec {
        CodecPlan::Mpeg2 => {
            // (a slot of an extent of the format's kind: SPEC §13.4)
            let _ = s;
            let sid = eng.enc_mut().open(cfg).map_err(|e| e.to_string())?;
            Ok(Box::new(Mpeg2::new(sid, plan.format)))
        }
        CodecPlan::H264 { .. } => {
            let pics = pics.ok_or("no picture memory for the H.264 encoder")?;
            // (an encoder that cannot open now tries again: the program has no picture
            // meanwhile, and nothing else stops)
            Ok(Box::new(crate::encode::x264::Retry::open(
                h264.and_then(|h| h.pool.clone()),
                plan,
                cfg.gop_phase,
                pics,
                (s.encoder.clone(), s.ctx.clone()),
                offline,
                start,
            )))
        }
    }
}

/// What a program's video gate sent, at most 4096 messages, and whether it has gone (its
/// queue's sender dropped and nothing left in it).
fn take_pass(rx: &std::sync::mpsc::Receiver<PassVideo>) -> (Vec<PassVideo>, bool) {
    let mut v = Vec::new();
    while v.len() < 4096 {
        match rx.try_recv() {
            Ok(m) => v.push(m),
            Err(std::sync::mpsc::TryRecvError::Empty) => return (v, false),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => return (v, true),
        }
    }
    (v, false)
}

/// The mux's parameters from a passed stream's first access unit on: its buffer delay and
/// Rx, the codec's T-STD of the program's format at the top of its ladder (H.264's MBn), its
/// rate (the statmux's grant as it goes, `None`; without the statmux the top format's
/// ceiling: a program stepped down has a lower rate set), and the time before which none of
/// it is delivered (the gate's `not_before`, on the carrier's STC: `stc0` + process time).
fn pass_reconfig(
    top: &ProgramPlan,
    params: &Option<tb_passthrough::MuxParams>,
    statmux: bool,
    pcr_ms: u64,
    stc0: u64,
) -> VideoReconfig {
    let v = top.mux_video(top.video_ts_bps(pcr_ms));
    VideoReconfig {
        rx_bps: params.map_or(v.rx_bps, |p| p.rx_bps),
        buffer_delay: params.map_or(v.buffer_delay, |p| p.buffer_delay.0.max(0) as u64),
        rate_bps: (!statmux).then(|| top.video_ts_bps(pcr_ms)),
        codec: v.codec,
        // a passed MPEG-2 stream's own buffers (its vbv_buffer_size, level and bit_rate:
        // H.222.0 §2.4.2.3), which the mux models MBn and EBn with, the two together kept
        // within its vbv_buffer_size (SPEC §6.4: what the modulator takes as its limit)
        mb: match params.and_then(|p| p.mpeg2) {
            Some(b) => tb_mux::Mpeg2Level::of_profile_and_level(b.profile_and_level).map(|l| {
                tb_mux::Multiplex {
                    within_bytes: Some(b.vbv_bits / 8),
                    ..tb_mux::VideoTstd::mpeg2(l, b.vbv_bits, b.bit_rate).mb
                }
            }),
            None => v.mb,
        },
        not_before: params.map(|p| Stc(stc0 + p.not_before.0.max(0) as u64)),
        before_last: None,
    }
}

/// Where a new H.264 encoder's stream starts after an old one (SPEC §12.1): `plan` is the
/// new stream's program at its rung, starting at elementary rate `rate`; the old stream
/// ended at `old_last_dts` (a bound at or after it), was shown until `old_end` (at or after),
/// and had its last random access point at `old_last_rap` (at or before); the hub's next
/// frame is at `earliest`, its grid starts at `p0`. The new stream's first picture gets room
/// for an IDR picture of any content ([`Format::h264_first_picture_bits`]) when SCTE 128-2's
/// random access interval allows.
///
/// `old_d` is the old stream's buffer delay: its last PES may have come that long before its
/// last DTS, and the new stream's first (no earlier than its DTS − D) must follow within
/// [`PTS_GAP`] (TR 101 290 §5.2.2 item 2.5: a PTS every 700 ms).
///
/// `exp` is the program's an experiment, if any: its least lead raises the start delay
/// (GUIDE §13).
fn h264_start(
    plan: &ProgramPlan,
    rate: u64,
    pcr_ms: u64,
    (old_last_dts, old_end, old_last_rap, old_d): (u64, u64, u64, u64),
    (earliest, p0, period): (u64, u64, u64),
    exp: Option<&crate::config::ExperimentPlan>,
) -> (tb_passthrough::EncoderStart, Start) {
    let ts = plan.ts_bps_for(rate, pcr_ms);
    let d = plan.buffer_delay();
    let want = crate::encode::x264::delay_for_bits(plan.format.h264_first_picture_bits(), ts)
        .max(exp.map_or(0, |e| e.lead(d)));
    let t = |x: u64| tb_timeline::Ticks27(x as i64);
    let e = tb_passthrough::encoder_start(&tb_passthrough::EncoderSplice {
        old_last_dts: t(old_last_dts),
        old_end: t(old_end),
        old_last_rap: Some(t(old_last_rap)),
        earliest: t(earliest),
        origin: t(p0),
        period: t(period),
        reorder: plan.codec.reorder(),
        shortest: t(plan.period()),
        longest: t(plan.longest_picture()),
        buffer_delay: t(d),
        want: t(want.min(d)),
        latest_first_dts: Some(t((old_last_dts + d + PTS_GAP).saturating_sub(old_d))),
    });
    let start = Start {
        rate_bps: rate,
        ts_bps: ts,
        delay: e.start_delay.0.max(0) as u64,
    };
    (e, start)
}

/// The switch back from the passed stream to a new encoder, as the gate planned it: the
/// passed stream ends with what it holds (its last access unit carries the end of sequence),
/// and a new encoder of the program's current format starts with a key frame. No byte of the
/// new stream is delivered before the passed stream's last DTS (the mux's `not_before`), so
/// the two never share the decoder's buffer. An H.264 encoder starts right after the passed
/// stream's last picture with a buffer filled for the time it has ([`h264_start`]); an MPEG-2
/// one, whose rate control counts on its whole buffer delay for its first picture, at the
/// gate's `encoder_first_pts` (the passed stream's last DTS, D and three frame periods). Its
/// first access unit carries the mux's parameters of its stream. The statmux takes the
/// program back as elastic and keeps its rate until the passed stream's last access unit has
/// left the mux.
#[allow(clippy::too_many_arguments, reason = "the hub's state of one program")]
fn to_encoder<D: SurfaceDevice>(
    i: usize,
    plan: tb_passthrough::SwitchPlan,
    (k, tick, p0, every): (u64, u64, u64, u64),
    sessions: &mut [HubSession],
    encs: &mut [Box<dyn ProgramEncoder<D>>],
    closing: &mut Vec<(usize, Box<dyn ProgramEncoder<D>>)>,
    resume: &mut [Option<u64>],
    reconfig: &mut [Option<VideoReconfig>],
    enc_last: &mut [[u64; 7]],
    mut sm: Option<&mut Statmux>,
    cx: &mut Cx<'_, D>,
    (phases, h264, pics, offline): (&[u32], Option<&H264Setup>, Option<Pictures>, bool),
    capacity_of: &dyn Fn(Format) -> u32,
    fill_tail: &mut [Option<Vec<(u64, usize)>>],
) {
    let tb_passthrough::SwitchPlan::ToEncoder {
        passthrough_last_dts,
        passthrough_end,
        passthrough_last_rap,
        encoder_first_pts,
    } = plan
    else {
        return;
    };
    let statmux = sm.is_some();
    let ev = every.max(1);
    let s = &sessions[i];
    let pcr_ms = s.pass.as_ref().map_or(30, |p| p.pcr_ms);
    let cfg = session_config(&s.plan, phases[i], capacity_of(s.plan.format));
    let at_tick = |pts: u64| pts.saturating_sub(p0).div_ceil(tick.max(1));
    let u = |t: tb_timeline::Ticks27| t.0.max(0) as u64;
    let last_dts = u(passthrough_last_dts);
    // The passed stream's buffer delay: its last access units may have been delivered that
    // long before their DTS.
    let pass_params = encs[i].as_pass().and_then(|p| p.params());
    let pass_d = pass_params.map_or(0, |p| u(p.buffer_delay));
    // The statmux first: the rate the new stream starts at.
    let mut rate = s.plan.max_bps;
    let mut cmds = Vec::new();
    if let Some(m) = sm.as_mut() {
        let params = tb_statmux::ProgramParams {
            min_bps: s.plan.min_bps,
            max_bps: s.plan.max_bps,
            weight: s.plan.weight,
        };
        match m
            .ctl_mut(s.carrier)
            .map(|ctl| ctl.set_elastic(s.plan.id.statmux(), params, last_dts))
        {
            Some(Ok(c)) => {
                for cmd in &c {
                    if let tb_statmux::Command::Encoder { bps, .. } = cmd {
                        rate = *bps;
                    }
                }
                cmds = c;
            }
            // Refused: the controller keeps the program as it was, and the mux the rate it
            // has for it. The encoder is given no more than that. (Until 2026-12-02 it
            // started at its ceiling.)
            Some(Err(e)) => {
                tracing::warn!("passthrough: back to elastic: {e}");
                let granted = m
                    .ctl(s.carrier)
                    .and_then(|ctl| ctl.granted(s.plan.id.statmux()));
                if let Some(g) = granted.filter(|g| *g > 0) {
                    rate = rate.min(g);
                }
            }
            None => {}
        }
    }
    let (first, start, splice) = match s.plan.codec {
        CodecPlan::H264 { .. } => {
            let earliest = p0 + (k + 1).div_ceil(ev) * ev * tick;
            let (e, st) = h264_start(
                &s.plan,
                rate,
                pcr_ms,
                (
                    last_dts,
                    u(passthrough_end),
                    u(passthrough_last_rap),
                    pass_d,
                ),
                (earliest, p0, ev * tick),
                s.exp.as_ref(),
            );
            (u(e.first_pts), Some(st), Some(e))
        }
        CodecPlan::Mpeg2 => (u(encoder_first_pts), None, None),
    };
    // MPEG-2 (SPEC §12.1, the switch fill): the passed stream goes on with repeats of its last picture,
    // and the encoder's first picture follows the last by a frame period
    let mut first = first;
    let mut filled = None;
    if s.exp.as_ref().is_none_or(|e| e.fill_repeats) && s.plan.codec == CodecPlan::Mpeg2 {
        let ts = s.plan.ts_bps_for(rate, pcr_ms);
        let earliest = p0 + (k + 1).div_ceil(ev) * ev * tick;
        let planned = encs[i].as_pass().map(|p| {
            pass_fill(
                p.tail(),
                (last_dts, u(passthrough_end)),
                (p0, ev * tick),
                (s.plan.buffer_delay(), ts, earliest),
            )
        });
        match planned {
            Some(Ok((aus, f))) => {
                let n = aus.len();
                if encs[i].as_pass().is_some_and(|p| p.fill(aus)) {
                    first = f;
                    filled = Some(n);
                }
            }
            Some(Err(why)) => tracing::info!(
                parent: &s.ctx,
                "switch fill: the passed stream cannot go on with repeats here (the mux fills): {why}"
            ),
            None => {}
        }
    }
    let new_enc = match open_encoder(cx.eng, s, &s.plan, &cfg, h264, pics, offline, start) {
        Ok(e) => e,
        Err(e) => {
            // The arenas have room for every program's encoder at every rung, so this does
            // not happen; if it does, the program has no picture until it is fixed.
            tracing::error!(parent: &s.ctx, "passthrough: the encoder to go back to: {e}");
            return;
        }
    };
    let mut pass = std::mem::replace(&mut encs[i], new_enc);
    let _ = pass.close(cx);
    closing.push((i, pass));
    enc_last[i] = [0; 7];
    resume[i] = Some((at_tick(first).max(k + 1)).div_ceil(ev) * ev);
    if filled.is_some() {
        fill_tail[i] = Some(Vec::new());
    }
    if sessions[i]
        .exp
        .as_ref()
        .is_some_and(|e| e.continue_timecode)
    {
        let per = sessions[i].plan.period().max(1);
        encs[i].set_time_code_start(cx, first.saturating_sub(p0) / per);
    }
    let s = &mut sessions[i];
    if let Some(hp) = s.pass.as_mut() {
        hp.on = false;
    }
    let c = s.carrier;
    if let Some(m) = sm {
        run_commands(cmds, c, m, sessions, encs, cx);
    }
    let s = &sessions[i];
    let mut r = s.plan.mux_reconfig(s.plan.ts_bps_for(rate, pcr_ms));
    // with the statmux, the rate is the controller's (it may keep the passed stream's until
    // its last access unit has left the mux)
    if statmux {
        r.rate_bps = None;
    }
    exp_reconfig(
        s.exp.as_ref(),
        &mut r,
        pass_params.map(|p| (p.rx_bps, u(p.buffer_delay))),
    );
    // No byte of the new stream before the passed stream's last DTS. Except H.264 in the
    // passed stream's own format, when the passed stream's last access units may have gone
    // more than 0.6 s before it (its D is up to 1 s): a PES with a PTS is due on the PID at
    // least every 700 ms (TR 101 290 §5.2.2 item 2.5), so the new stream may begin that much
    // earlier. Both streams then share the decoder's buffer for a while, and it holds them:
    // every byte in it arrived within the longer D (at most 1 s), at most at the level's
    // rate, and the level's buffer is that rate for at least 1 s (`tb_passthrough::delivery`;
    // H.222.0 Annex K.3.3). The encoder's start fill counts on delivery from the last DTS
    // only, so an earlier start leaves its first picture more time, never less.
    let same_level = s
        .pass
        .as_ref()
        .is_some_and(|hp| hp.top.format.class() == s.plan.format.class());
    let full = s
        .exp
        .as_ref()
        .is_some_and(|e| e.gap == crate::config::SwitchGap::Full);
    // H.264 enters at least SPLICE_MARGIN before it in any case, so the PID does not run dry
    // at the splice; MPEG-2 is kept from it by the fill, or by the mux's repeats. (Not where
    // an experiment setting asks for the hole.)
    let margin = if s.exp.as_ref().is_none_or(|e| e.dry_guard()) {
        SPLICE_MARGIN
    } else {
        0
    };
    let nb = match s.plan.codec {
        CodecPlan::H264 { .. } if same_level && pass_d <= HZ && !full => last_dts
            .saturating_sub(pass_d.saturating_sub(PTS_GAP))
            .min(last_dts.saturating_sub(margin)),
        CodecPlan::H264 { .. } => last_dts.saturating_sub(margin),
        CodecPlan::Mpeg2 => last_dts,
    };
    r.not_before = Some(Stc(s.stc0 + nb));
    reconfig[i] = Some(r);
    let mut w = tb_telemetry::Wide::child_of(&s.ctx, "passthrough.switch")
        .with("to", "encoder")
        .with("first_pts_ms", first / 27_000)
        .with("fill_repeats", filled.unwrap_or(0))
        .with("gap_ms", first.saturating_sub(u(passthrough_end)) / 27_000)
        .with("start_bps", rate);
    if let Some(e) = splice {
        w = w.with("start_delay_ms", e.start_delay.0 / 27_000).with(
            "rap_interval_ms",
            e.rap_interval.map_or(0, |r| r.0 / 27_000),
        );
        if e.rap_late {
            // (the passed stream's last group was too long for any start: counted, and said)
            s.encoder.rap_late.inc();
            w.set("rap_late", true).level(tracing::Level::WARN);
        }
    }
    w.emit();
}

/// The longest a video PID may go without a PES that starts with a PTS at a switch, with
/// room under TR 101 290's 700 ms (§5.2.2 item 2.5), 27 MHz ticks.
const PTS_GAP: u64 = HZ * 6 / 10;

/// How long before the outgoing stream's last DTS an incoming stream's first access unit may
/// enter the buffers at an H.264 splice (out of or into passthrough, or at a step),
/// 27 MHz ticks: the mux's margin and its
/// urgent window (76.7 ms), so it starts before the PID runs dry (SPEC §6.6) and the mux has
/// no repeat to send. Both streams share the decoder's buffer for that long: the outgoing
/// stream's last two or three pictures and as
/// much of the incoming one as arrives in 77 ms at its rate (77 kB at 8 Mbit/s), which the
/// buffer of the levels the plant uses holds beside them (H.222.0 Annex K.3.3; H.264 Level 3
/// has 10 Mbit of CPB).
const SPLICE_MARGIN: u64 = tb_mux::VIDEO_DRY_MARGIN + tb_mux::URGENT_WINDOW;

/// The switch fill (SPEC §12.1; off with the experiment's `switch_fill = "none"`): an outgoing MPEG-2 encoder whose
/// stream goes on with repeats of its last picture, one each frame period, until the incoming
/// stream's first picture.
#[derive(Debug, Clone, Copy)]
struct Fill {
    /// The presentation time of the last repeat (process time).
    until: u64,
    /// Its frame period in hub ticks, and in process time.
    every: u64,
    period: u64,
    /// Film mode: where the session's pictures end on the program's grid, from which the
    /// repeats go on.
    film: Option<FilmFill>,
}

/// The switch fill of a film-mode session (`tb_timeline::film`, "Position"): its last picture
/// may end at any unit (a field of a picture of three, the pictures up to two frame periods
/// behind the frame periods given), so the repeats start where it ended, each with the parity
/// of its unit, and are made three units long where needed to end where the next session
/// starts (`tb_timeline::film::bridge_units`): no gap in display time, and the fields
/// alternate across the switch. (Before 2026-12-01 they were a frame period each, top field
/// first: after a picture of three fields the encoder refused them.)
#[derive(Debug, Clone, Copy)]
struct FilmFill {
    /// The unit the next repeat starts at.
    at: u64,
    /// The session's assembler settings, and its format (the grid).
    cfg: tb_timeline::film::FilmCfg,
    format: Format,
}

impl FilmFill {
    /// The next repeat, at the frame period of `t` with `left` repeats to come (this one
    /// included): how it is shown and its presentation time (90 kHz).
    fn next(&mut self, p0: u64, t: u64, left: u64) -> (tb_m2v_encoder::Shown, i64) {
        let end = film_unit(self.format, p0, t) + left * self.cfg.units_per_frame();
        let units = tb_timeline::film::bridge_units(&self.cfg, end.saturating_sub(self.at), left);
        let shown = tb_m2v_encoder::Shown {
            units,
            top_first: self.cfg.top_first_at(self.at),
            // (three fields need progressive_frame, H.262 §6.3.10: a repeat shows one
            // picture, whatever it was woven from)
            progressive: units == 3,
        };
        let pts = film_pts90(self.format, p0, self.at);
        self.at += u64::from(units);
        (shown, pts)
    }
}

/// the experiment's `video_pause_every_s` (GUIDE §13): a pause of a program's pictures in
/// progress. From the first access unit at or after `from` that is not a B picture (its
/// PTS is not its DTS, so every picture shown before it was kept), access units are dropped
/// until a key frame at or after `to`, which the encoder is asked for at the frame presented
/// at `key_at`.
#[derive(Debug, Clone, Copy)]
struct Pause {
    from: u64,
    started: bool,
    to: u64,
    key_at: u64,
    keyed: bool,
    dropped: u64,
    last_kept: Option<u64>,
}

/// The parameters of a new encoder's stream after an outgoing stream that went on with
/// repeats (`tail`: the DTS and bytes of what the outgoing stream delivered from the switch
/// on): its delivery starts later than `DTS − D` by the time the repeats still in the decoder's
/// buffer take at its rate, so the two together never hold more than the new stream alone
/// would (H.222.0 Annex K.3.3). `min_ts`: the rate when the reconfiguration leaves it to the
/// statmux.
fn after_repeats(
    mut r: VideoReconfig,
    tail: &mut Vec<(u64, usize)>,
    dts90: i64,
    stc0: u64,
    min_ts: u64,
) -> VideoReconfig {
    if tail.is_empty() {
        return r;
    }
    let dts = dts90.max(0) as u64 * 300;
    let entry = dts.saturating_sub(r.buffer_delay);
    let bytes: u64 = tail
        .iter()
        .filter(|(d, _)| *d > entry)
        .map(|(_, b)| *b as u64)
        .sum();
    let rate = r.rate_bps.unwrap_or(min_ts).max(1);
    let delta = (bytes * 8 * HZ).div_ceil(rate);
    let nb = Stc(stc0 + entry + delta);
    r.not_before = Some(r.not_before.map_or(nb, |o| o.max(nb)));
    tail.clear();
    r
}

/// A repeat picture of a passed stream: its bytes, PTS and DTS (process time).
type RepeatAu = (Vec<u8>, u64, u64);

/// A passed MPEG-2 stream's repeats before a new encoder (the switch fill, SPEC §12.1, GUIDE
/// §13): the repeats of its last picture (bytes, PTS, DTS, process time) and the new stream's
/// first PTS, one frame period after the last repeat's. The passed stream's last picture `A`
/// is shown until `end`; the first repeat is decoded when `A` is shown and shown at `end`, each
/// next one decoded when the one before is shown (H.262 Annex C: an I or P picture is output
/// when the next one is decoded). A stream that ends half a frame period off the program's
/// grid (soft telecine) has a first repeat three fields long, which also brings the parity
/// back to the top field our encoder starts with. As few repeats as leave the new stream its
/// whole buffer delay after the passed stream's last DTS, and the time the repeats take at
/// `ts` bit/s, from no earlier than `earliest`.
fn pass_fill(
    tail: &tb_m2v_syntax::tail::Tail,
    (last_dts, end): (u64, u64),
    (p0, period): (u64, u64),
    (d_new, ts, earliest): (u64, u64, u64),
) -> Result<(Vec<RepeatAu>, u64), String> {
    tail.check().map_err(|e| e.to_string())?;
    let shown = tail.last().ok_or("no picture seen")?;
    let a_pts = shown.pts.max(0) as u64;
    if a_pts <= last_dts || end <= a_pts {
        return Err(format!(
            "the last picture is shown at {} ms, its stream's last DTS {} ms, its end {} ms",
            a_pts / 27_000,
            last_dts / 27_000,
            end / 27_000
        ));
    }
    let half = period / 2;
    let off = end.saturating_sub(p0) % period;
    // (a 90 kHz tick of rounding either way)
    let three = if off <= 300 || off + 300 >= period {
        false
    } else if off.abs_diff(half) <= 300 {
        true
    } else {
        return Err(format!(
            "the passed stream ends {off} ticks off the program's frame grid"
        ));
    };
    if tail.next_top().is_some_and(|top| top == three) {
        return Err("the field parity after the passed stream does not meet the grid".into());
    }
    // the first PTS of the new stream on the grid
    let grid = |t: u64| p0 + (t.saturating_sub(p0) + half) / period * period;
    let d1 = if three { period + half } else { period };
    let from = if three { 2 } else { 1 };
    for n in from..=600u64 {
        let f = grid(end + d1 + (n - 1) * period);
        if f < earliest {
            continue;
        }
        let aus = tail.repeats(n as usize, three).map_err(|e| e.to_string())?;
        let bytes: u64 = aus.iter().map(|a| a.len() as u64).sum();
        let delta = (bytes * 8 * HZ).div_ceil(ts.max(1));
        if f.saturating_sub(period) < last_dts + d_new + delta {
            continue;
        }
        let mut out = Vec::with_capacity(aus.len());
        let (mut pts, mut dts) = (end, a_pts);
        for (k, au) in aus.into_iter().enumerate() {
            out.push((au, pts, dts));
            dts = pts;
            pts = if k == 0 && three {
                grid(end + d1)
            } else {
                pts + period
            };
        }
        return Ok((out, f));
    }
    Err("no number of repeats fits".into())
}

/// The end codes a stream's last access unit carries: H.262 §6.2.2 `sequence_end_code`,
/// H.264 §7.4.1.2.3 end of sequence (nal_unit_type 10) after a three-byte start code. Neither
/// can occur at the end of coded data otherwise (no start code prefix inside a slice).
const END_CODES: [[u8; 4]; 2] = [[0, 0, 1, 0xB7], [0, 0, 1, 0x0A]];

/// the experiment's `switch_end_code = false` (GUIDE §13): the end code at the end of an outgoing
/// stream's access unit is taken off.
fn strip_end_code(data: &mut Vec<u8>) {
    if END_CODES.iter().any(|e| data.ends_with(e)) {
        data.truncate(data.len() - 4);
    }
}

/// an experiment (GUIDE §13): the mux's parameters of a switch's new stream, as the
/// experiment asks. `keep_mux_rate`: the rate set last stays (the statmux may change it as
/// before); `keep_buffer_delay`: the old stream's D and Rx (`old`) stay.
fn exp_reconfig(
    exp: Option<&crate::config::ExperimentPlan>,
    r: &mut VideoReconfig,
    old: Option<(u64, u64)>,
) {
    let Some(e) = exp else { return };
    if e.keep_mux_rate {
        r.rate_bps = None;
    }
    if e.keep_buffer_delay
        && let Some((rx, d)) = old
    {
        r.rx_bps = rx;
        r.buffer_delay = d;
    }
}

/// Whether the picture of the frame at `t` is one of the last an H.264 encoder codes before
/// a planned switch to passthrough: within `periods` frame periods of the encoder's last. Its
/// last picture is then an IDR picture, so the random access points across the switch are at
/// most the gap apart (SCTE 128-2 §6.4.2.3; the gate checks the gap, `PT-SWITCH-RAP`).
fn key_before_pass(state: &PassState, plan: &ProgramPlan, t: u64, periods: u64) -> bool {
    matches!(plan.codec, CodecPlan::H264 { .. })
        && matches!(state, PassState::Entering { last, .. } if t + periods * plan.period() > *last)
}

/// How long an offline run waits for an encoder worker at most, at one point in time.
const OFFLINE_WAIT: Duration = Duration::from_secs(30);

/// A program a reload takes off, in the hub (SPEC §13.4): its encoder is closed (its last GOP
/// whole, its end code), its last access units delivered, then its stream ends, its statmux
/// share goes back once its last access unit has left, and its tables go.
struct Leave {
    /// The carrier's table slot it holds (`on_air::CarrierTables::reserve`).
    tag: u64,
    /// The largest DTS delivered, process time.
    last_dts: u64,
    /// The tick at which its encoder was seen closed: one tick later every access unit has
    /// been taken, its stream ends, and its tables go when they can.
    closed_at: Option<u64>,
    /// Its stream has ended (and its statmux share is being released).
    ended: bool,
}

/// What the hub keeps per program besides its session and its encoder, one vector per kind,
/// by the session's place. A program a reload adds or takes off is added to or removed from
/// every vector at once ([`Per::push`], [`Per::remove`]: each names every field, so a new
/// field cannot be left out).
struct Per {
    /// When the pictures in flight were submitted, and the longest time one took to come out
    /// in this second, µs.
    sent_at: Vec<VecDeque<(i64, Instant)>>,
    delay_max: Vec<u64>,
    /// The program is due every `every` ticks.
    every: Vec<u64>,
    /// GOP phases, kept across switches.
    phases: Vec<u32>,
    /// A reload changed its stream, and from when its switch may be made.
    reload_switch: Vec<Option<u64>>,
    /// Its PMT's video entry on air; the program whose entry goes on air with the next
    /// access unit of its new stream (SPEC §7.8), with the carrier's table slot it holds.
    on_air_video: Vec<tb_psip::lineup::Video>,
    pmt_pending: Vec<Option<tb_psip::lineup::Program>>,
    pmt_tag: Vec<Option<u64>>,
    /// The presentation time before which a reload does not switch it again.
    settled: Vec<u64>,
    /// Each encoder's counters when last copied out.
    enc_last: Vec<[u64; 7]>,
    /// The tick index at which its new encoder starts, while switching.
    resume: Vec<Option<u64>>,
    /// The mux parameters to send with the new encoder's first access unit.
    reconfig: Vec<Option<VideoReconfig>>,
    first: Vec<bool>,
    /// Passthrough: where its coded pictures come from, the presentation time of the last
    /// frame its encoder was given, until when the encoder before a passed stream still has
    /// access units in the mux, and an experiment's earlier start of the passed stream.
    pass_state: Vec<PassState>,
    last_t: Vec<u64>,
    encoder_until: Vec<u64>,
    pass_nb: Vec<Option<u64>>,
    /// The frame it follows (SPEC §9.4.3): its live input's newest picture's shape (size and
    /// display aspect), the format it should be at and since when, and a format whose session
    /// was refused.
    src_shape: Vec<Option<crate::config::SourceShape>>,
    raster_want: Vec<Option<(Format, u64)>>,
    raster_refused: Vec<Option<Format>>,
    /// Outgoing encoders going on with repeats, the bytes the outgoing stream delivered after
    /// a switch, and an experiment's pauses.
    fill: Vec<Option<Fill>>,
    fill_tail: Vec<Option<Vec<(u64, usize)>>>,
    pause: Vec<Option<Pause>>,
    pause_next: Vec<Option<u64>>,
    /// the experiment's `switch_every_s`: when its encoder is switched next.
    exp_next: Vec<Option<u64>>,
    /// Film mode's assembler of display units into pictures.
    film: Vec<Option<FilmTrack<FieldSrc>>>,
    /// Which rows of which picture make each frame when not in film mode.
    chans: Vec<tb_timeline::select::Channel>,
    /// A reload takes it off ([`Leave`]).
    leaving: Vec<Option<Leave>>,
    /// A reload's new program, not yet announced: its mux configuration and the carrier's
    /// table slot it holds (`on_air::CarrierTables::announce` with its first access unit).
    announce: Vec<Option<(tb_mux::ProgramConfig, u64)>>,
}

impl Per {
    /// Nothing yet.
    fn empty() -> Self {
        Per {
            sent_at: Vec::new(),
            delay_max: Vec::new(),
            every: Vec::new(),
            phases: Vec::new(),
            reload_switch: Vec::new(),
            on_air_video: Vec::new(),
            pmt_pending: Vec::new(),
            pmt_tag: Vec::new(),
            settled: Vec::new(),
            enc_last: Vec::new(),
            resume: Vec::new(),
            reconfig: Vec::new(),
            first: Vec::new(),
            pass_state: Vec::new(),
            last_t: Vec::new(),
            encoder_until: Vec::new(),
            pass_nb: Vec::new(),
            src_shape: Vec::new(),
            raster_want: Vec::new(),
            raster_refused: Vec::new(),
            fill: Vec::new(),
            fill_tail: Vec::new(),
            pause: Vec::new(),
            pause_next: Vec::new(),
            exp_next: Vec::new(),
            film: Vec::new(),
            chans: Vec::new(),
            leaving: Vec::new(),
            announce: Vec::new(),
        }
    }

    /// The state of a program `s` that starts at process time `t` (`p0` is frame 0's),
    /// due every `every` ticks, at GOP phase `phase`.
    fn push(&mut self, s: &HubSession, (p0, t, every, phase): (u64, u64, u64, u32)) {
        let Per {
            sent_at,
            delay_max,
            every: every_v,
            phases,
            reload_switch,
            on_air_video,
            pmt_pending,
            pmt_tag,
            settled,
            enc_last,
            resume,
            reconfig,
            first,
            pass_state,
            last_t,
            encoder_until,
            pass_nb,
            src_shape,
            raster_want,
            raster_refused,
            fill,
            fill_tail,
            pause,
            pause_next,
            exp_next,
            film,
            chans,
            leaving,
            announce,
        } = self;
        // (an experiment's schedules count from frame 0 for the programs of the start, from
        // its start for one a reload adds)
        let from = if t == p0 { p0 } else { t };
        sent_at.push(VecDeque::new());
        delay_max.push(0);
        every_v.push(every);
        phases.push(phase);
        reload_switch.push(None);
        on_air_video.push(s.plan.psip.video.clone());
        pmt_pending.push(None);
        pmt_tag.push(None);
        settled.push(0);
        enc_last.push([0; 7]);
        resume.push(None);
        reconfig.push(None);
        first.push(true);
        pass_state.push(PassState::Off);
        last_t.push(0);
        encoder_until.push(0);
        pass_nb.push(None);
        src_shape.push(None);
        raster_want.push(None);
        raster_refused.push(None);
        fill.push(None);
        fill_tail.push(None);
        pause.push(None);
        pause_next.push(s.exp.as_ref().and_then(|e| e.pause).map(|(e, _)| from + e));
        exp_next.push(
            s.exp
                .as_ref()
                .and_then(|e| e.switch_every)
                .map(|e| from + e),
        );
        film.push(s.plan.film.then(|| FilmTrack::new(s.plan.format, s.p0, t)));
        chans.push(channel(s.plan.format));
        leaving.push(None);
        announce.push(None);
    }

    /// Takes the program at place `i` out of every vector.
    fn remove(&mut self, i: usize) {
        let Per {
            sent_at,
            delay_max,
            every,
            phases,
            reload_switch,
            on_air_video,
            pmt_pending,
            pmt_tag,
            settled,
            enc_last,
            resume,
            reconfig,
            first,
            pass_state,
            last_t,
            encoder_until,
            pass_nb,
            src_shape,
            raster_want,
            raster_refused,
            fill,
            fill_tail,
            pause,
            pause_next,
            exp_next,
            film,
            chans,
            leaving,
            announce,
        } = self;
        if i >= sent_at.len() {
            return;
        }
        sent_at.remove(i);
        delay_max.remove(i);
        every.remove(i);
        phases.remove(i);
        reload_switch.remove(i);
        on_air_video.remove(i);
        pmt_pending.remove(i);
        pmt_tag.remove(i);
        settled.remove(i);
        enc_last.remove(i);
        resume.remove(i);
        reconfig.remove(i);
        first.remove(i);
        pass_state.remove(i);
        last_t.remove(i);
        encoder_until.remove(i);
        pass_nb.remove(i);
        src_shape.remove(i);
        raster_want.remove(i);
        raster_refused.remove(i);
        fill.remove(i);
        fill_tail.remove(i);
        pause.remove(i);
        pause_next.remove(i);
        exp_next.remove(i);
        film.remove(i);
        chans.remove(i);
        leaving.remove(i);
        announce.remove(i);
    }
}

/// A program a reload adds whose encoder is open, joining the sessions at the next tick: its
/// session, encoder, picture memory, mux configuration and the carrier's table slot it holds.
type Joined<D> = (
    HubSession,
    Box<dyn ProgramEncoder<D>>,
    Option<Pictures>,
    tb_mux::ProgramConfig,
    u64,
);

/// A program a reload adds, waiting in the hub for its start (SPEC §13.4): with the statmux,
/// its floor funded first (the other programs lowered); then its encoder opened, holding the
/// carrier's table slot, and it joins the sessions; its tables go with its first access unit.
pub struct Join {
    /// Its session.
    pub session: HubSession,
    /// Its mux configuration (the video's rate is the statmux's grant, with the statmux).
    pub mux: tb_mux::ProgramConfig,
    /// It was added to its carrier's statmux.
    asked: bool,
    /// Not tried again before this process time.
    next_try: u64,
}

impl Join {
    /// A program `session` to add, with its mux configuration `mux`.
    pub fn new(session: HubSession, mux: tb_mux::ProgramConfig) -> Self {
        Join {
            session,
            mux,
            asked: false,
            next_try: 0,
        }
    }

    /// The program is not started before the hub's tick submitting at `wake` (process time):
    /// its first access unit then may go no earlier than its carrier lets streams go (a
    /// start preamble, SPEC §5.6).
    pub fn not_before(mut self, wake: u64) -> Self {
        self.next_try = wake;
        self
    }
}

/// Runs the hub until the clock stops. Returns why it ended.
#[allow(clippy::too_many_arguments, reason = "the hub thread's whole setup")]
pub fn run<D: SurfaceDevice>(
    mut eng: Engine<D>,
    mut sessions: Vec<HubSession>,
    mut timing: HubTiming,
    statmux: Option<StatmuxSetup>,
    mut overload: Option<OverloadSetup>,
    card: Option<CardSetup>,
    h264: Option<H264Setup>,
    reload: Option<std::sync::mpsc::Receiver<HubReload>>,
    mut mem: Option<crate::memory::Memory>,
    clock: &dyn Clock,
) -> Result<(), String> {
    let plans: Vec<&ProgramPlan> = sessions.iter().map(|s| &s.plan).collect();
    let cfgs = session_configs(&plans);
    // The extents the first sessions need, and those asked for at start, are taken from the
    // driver here, before the first tick: on air the hub never waits for memory (SPEC §13.4).
    // The MPEG-2 sessions first (the device's batches are set up with them); the H.264
    // encoders once their picture memory is taken, below.
    let mut opened: Vec<Option<Box<dyn ProgramEncoder<D>>>> = Vec::new();
    for (s, c) in sessions.iter().zip(&cfgs) {
        opened.push(match s.plan.codec {
            CodecPlan::Mpeg2 => {
                if let Some(m) = mem.as_mut() {
                    m.room_now(&mut eng, c)
                        .map_err(|e| format!("{}: GPU memory: {e}", s.plan.service))?;
                }
                Some(
                    open_encoder(&mut eng, s, &s.plan, c, None, None, false, None)
                        .map_err(|e| format!("open session: {e}"))?,
                )
            }
            CodecPlan::H264 { .. } => None,
        });
    }
    if let Some(m) = mem.as_mut() {
        m.at_start(&mut eng)
            .map_err(|e| format!("GPU memory, the extents taken at start: {e}"))?;
    }
    // Pictures on the card: the conversion path's memory, and the hub's answer to the decoder
    // threads, which wait for it before they start their workers. The batches are set up on
    // the device first: a picture converted into a batch's planes before that would be wiped.
    let mut dc: Option<DevConv> = None;
    // The decoders on the card (`admit`): the ledger, the bytes of the regions exported, the
    // table the decoder threads report to, the state file.
    let mut ledger: Option<crate::admit::Decoders> = None;
    let mut regions_bytes = 0u64;
    // The picture regions on air (SPEC §13.4): on a device that exports, with the ledger.
    let mut air: Option<crate::admit::Air> = None;
    let card_live = card.as_ref().map(|c| (c.regions.clone(), c.state.clone()));
    let extents_bytes = |eng: &Engine<D>, mem: &Option<crate::memory::Memory>| {
        eng.dev().arenas().device
            + mem.as_ref().map_or(0, |m| {
                m.extent_bytes() * eng.enc().extent_stats().map_or(0, |s| s.mapped as u64)
            })
    };
    if let Some(c) = card {
        // (said by /healthz while it is set)
        let missing = c.stats.missing.clone();
        let mode = match eng.settle() {
            Ok(()) => {
                // (the converter's classes lie in an extent of their own, made here if
                // none holds nothing)
                if let Some(m) = mem.as_mut()
                    && let Err(e) = m.spare_now(&mut eng)
                {
                    tracing::error!("GPU memory for the picture converter: {e}");
                }
                dc = DevConv::new(&mut eng, c.conv_bytes, c.stage_bytes, c.stats);
                missing.set(u64::from(dc.is_none()));
                match dc.as_mut() {
                    Some(d) if c.keep => {
                        // Which decoders the card's free memory holds, by what decoders
                        // were measured to take (the last run's, from the state file), and
                        // the region each gets: as large as the inputs' pictures needed.
                        let saved = c
                            .state
                            .with(|f| f.and_then(|f| f.get(crate::admit::MEMBER)))
                            .map(|v| crate::admit::Saved::from_json(&v))
                            .unwrap_or_default();
                        let mut l = crate::admit::Decoders::new(
                            crate::memory::FREE_FLOOR,
                            c.worker_bytes,
                            &saved,
                        );
                        let want = match l.region_kept() {
                            0 => crate::surface::MIN_REGION_BYTES,
                            kept => kept,
                        }
                        .min(c.region_bytes)
                            & !((1 << 20) - 1);
                        let (on, len) = match eng.dev().mem_bytes() {
                            Some((free, total)) => {
                                let ours = extents_bytes(&eng, &mem);
                                let (on, len) = l.start(
                                    total.saturating_sub(free).saturating_sub(ours),
                                    free,
                                    c.decoders,
                                    want,
                                    crate::admit::Ticks(timing.p0),
                                );
                                // (one account: an extent is granted beside these promises)
                                if let Some(m) = mem.as_ref() {
                                    m.set_promised(l.promised());
                                }
                                ledger = Some(l);
                                (on, len)
                            }
                            // (a device that does not say: every decoder, as before)
                            None => (vec![true; c.decoders], want),
                        };
                        // (each region of the start is held by its input in the table from
                        // now: "Picture regions on air", 7)
                        let exports = eng.dev().exports();
                        let mut a = crate::admit::Air::new(c.region_bytes);
                        let mode =
                            d.shares_mut()
                                .export_regions(eng.dev_mut(), &on, len, &mut |i| a.adopt(i, len));
                        match &mode {
                            CardMode::Regions(v) => {
                                regions_bytes = len
                                    * v.iter()
                                        .filter(|s| {
                                            matches!(s, crate::surface::RegionSlot::Region(_))
                                        })
                                        .count() as u64;
                                if exports && ledger.is_some() {
                                    for (i, s) in v.iter().enumerate() {
                                        if let crate::surface::RegionSlot::Region(r) = s {
                                            let hold = d.shares_mut().lease(r.id);
                                            c.regions.hand(i, hold.map(|h| (*r, h)));
                                        }
                                    }
                                    air = Some(a);
                                }
                            }
                            // (surfaces are the workers' own: nothing is admitted here)
                            _ => {
                                ledger = None;
                                if let Some(m) = mem.as_ref() {
                                    m.set_promised(0);
                                }
                            }
                        }
                        mode
                    }
                    Some(_) => CardMode::Off,
                    None => {
                        tracing::error!(
                            "the arenas have no room for the picture converter: live inputs \
                             cannot be shown"
                        );
                        CardMode::Off
                    }
                }
            }
            Err(e) => {
                tracing::error!("settle: {e}: live inputs cannot be shown");
                missing.set(1);
                CardMode::Off
            }
        };
        tracing::info!(
            mode = match &mode {
                CardMode::Off => "off",
                CardMode::Regions(_) => "regions",
                CardMode::Surfaces => "surfaces",
            },
            decoders = c.decoders,
            on_card = match &mode {
                CardMode::Regions(v) => v
                    .iter()
                    .filter(|s| matches!(s, crate::surface::RegionSlot::Region(_)))
                    .count(),
                _ => 0,
            },
            region_bytes = match &mode {
                CardMode::Regions(v) => v.iter().find_map(|s| match s {
                    crate::surface::RegionSlot::Region(r) => Some(r.len),
                    _ => None,
                }),
                _ => None,
            },
            "decoded pictures on the card"
        );
        if air.is_some() {
            c.regions.publish_on_air(mode, c.decoders);
        } else {
            c.regions.publish(mode);
        }
    }
    // The H.264 programs' picture memory (`crate::pictures`, SPEC §13.4): a slot for each
    // program that is H.264, taken when it becomes H.264 and given back when it is not (a
    // reload makes any program H.264, or adds one). The slots are in the host arena's tail,
    // below the extents' slabs; on the card, where pictures are converted there, in an
    // extent. Those of the programs at start are taken here, with a wait for the memory
    // thread: before the first tick. Then their encoders.
    let slots = h264.as_ref().map_or(0, |h| h.slots);
    let mut store = PictureStore::new(
        eng.enc_mut()
            .reserve_host_tail(crate::pictures::host_bytes(slots))
            .unwrap_or(tb_device::HostBuf::new(0, 0)),
        mem.as_ref()
            .map_or(crate::config::DEFAULT_EXTENT_MIB << 20, |m| {
                m.extent_bytes()
            }),
        dc.is_some(),
    );
    let mut pics: Vec<Option<Pictures>> = Vec::with_capacity(sessions.len());
    for s in &sessions {
        pics.push(if s.plan.codec == CodecPlan::Mpeg2 {
            None
        } else {
            match store.get(&mut eng, mem.as_mut(), s.plan.id.get(), true) {
                Got::Ready(p) => Some(p),
                Got::NotYet => {
                    tracing::error!(
                        parent: &s.ctx,
                        "no answer from the memory thread: no picture memory"
                    );
                    None
                }
                Got::None(e) => {
                    tracing::error!(parent: &s.ctx, "no picture memory: {e}");
                    None
                }
            }
        });
    }
    let mut encs: Vec<Box<dyn ProgramEncoder<D>>> = Vec::new();
    for (i, e) in opened.into_iter().enumerate() {
        encs.push(match e {
            Some(e) => e,
            None => {
                let s = &sessions[i];
                open_encoder(
                    &mut eng,
                    s,
                    &s.plan,
                    &cfgs[i],
                    h264.as_ref(),
                    pics[i],
                    timing.epoch.is_none(),
                    None,
                )
                .map_err(|e| format!("{}: open the H.264 encoder: {e}", s.plan.service))?
            }
        });
    }
    // Encoder workers start in a few milliseconds: their first pictures are not refused.
    {
        let until = Instant::now() + Duration::from_secs(5);
        let mut cx = Cx {
            eng: &mut eng,
            dc: dc.as_mut(),
        };
        for e in encs.iter_mut() {
            e.wait(&mut cx, until);
        }
    }
    // An offline run's time waits for the encoders that work outside this thread.
    let offline = timing.epoch.is_none();
    // The tick is the frame period of 59.94 Hz; slower programs are due every `every` ticks.
    let period = |f: Format| {
        let (n, d) = f.fps();
        HZ * u64::from(d) / u64::from(n)
    };
    // (the same for every line-up, [`HUB_TICK`]: every format is a whole number of it)
    let tick = HUB_TICK;
    // Per program: everything but its session and encoder (`Per`), from its configuration.
    let mut per = Per::empty();
    for (s, c) in sessions.iter().zip(&cfgs) {
        per.push(
            s,
            (
                timing.p0,
                timing.p0,
                period(s.plan.format) / tick,
                c.gop_phase,
            ),
        );
    }
    // Step-down: the governor, and the switches in progress. (A session's batch and slot are
    // its extent's, `Encoder::set_extents`; without extents, in tests, a batch of one.)
    let capacity_of = |_: Format| 1u32;
    // (made whether or not it is on, or any program has a ladder: a reload may change both;
    // off, or with nothing to step, it decides nothing)
    let mut gov = overload.as_ref().map(|o| Governor::new(o.plan, timing.p0));
    let mut next_sample = timing.p0 + HZ;
    let mut next_stats = timing.p0 + HZ;
    // encoders of earlier formats still delivering their last access units, with their program
    let mut closing: Vec<(usize, Box<dyn ProgramEncoder<D>>)> = Vec::new();
    // The statmux: controllers made, their starting rates set before the first picture.
    let mut sm = match &statmux {
        Some(setup) => Some(statmux_setup(setup, &sessions)?),
        None => None,
    };
    if let Some(sm) = sm.as_mut() {
        let ids: Vec<CarrierId> = sm.carriers.iter().map(|c| c.id).collect();
        for c in ids {
            let Some(ctl) = sm.ctl(c) else {
                continue;
            };
            let mut cmds = Vec::new();
            for s in sessions.iter().filter(|s| s.carrier == c) {
                let program = s.plan.id.statmux();
                if let Some((e, m)) = ctl.rates(program) {
                    cmds.push(tb_statmux::Command::Mux { program, bps: m });
                    cmds.push(tb_statmux::Command::Encoder { program, bps: e });
                }
            }
            let mut cx = Cx {
                eng: &mut eng,
                dc: dc.as_mut(),
            };
            run_commands(cmds, c, sm, &sessions, &mut encs, &mut cx);
        }
    }
    let mut cc: Vec<u8> = Vec::with_capacity(96);
    let mut units: Vec<tb_timeline::film::Unit<FieldSrc>> = Vec::new();
    // Membership (SPEC §13.4): programs a reload adds, waiting for their start; programs it
    // takes off, waiting for their turn; the programs whose plans the statmux's overhead
    // counts; and what the last tick decided to add or remove, carried out at the next.
    let mut joining: Vec<Join> = Vec::new();
    let mut progress: Option<Arc<crate::reload::HubProgress>> = None;
    let mut to_remove: Vec<(crate::ids::ProgramId, Arc<std::sync::atomic::AtomicU64>)> = Vec::new();
    let mut sm_plans: Vec<ProgramPlan> = sessions.iter().map(|s| s.plan.clone()).collect();
    let mut adds: Vec<Joined<D>> = Vec::new();
    let mut drops: Vec<crate::ids::ProgramId> = Vec::new();
    let mut tick_max_us = 0u64;
    let mut k: u64 = 0;
    // The hub is making up frame periods it missed ([`MAX_BEHIND`]).
    let mut catching = false;
    let mut next_admit = 0u64;
    let mut moves_seen = 0u64;
    // the ticks run, those that ran over their budget, and the time they ran over by
    let mut tick_counts = Ticks::default();
    let shed_safety = encoder_options().shed_safety.max(1.0);
    // (the time this thread waits for a CPU, for the governor's count of each tick)
    let waited = tb_sandbox::sched::Waited::this_thread();
    let mut marks: Vec<(&'static str, Instant)> = Vec::with_capacity(16);
    loop {
        let t = timing.p0 + k * tick;
        // A tick that is not of the stride and at which no program is due: nothing to do,
        // and no wake ([`works_at`]). (A plant of 29.97 Hz programs: every other tick.)
        if !works_at(
            k,
            t,
            tick,
            sessions.iter().map(|s| s.p0).zip(per.every.iter().copied()),
        ) && !timing.end.is_some_and(|e| t >= e)
        {
            k += 1;
            continue;
        }
        let wake = t.saturating_sub(timing.delay);
        // (where the time between two ticks went, when a part of it was long: every part of
        // the loop but the tick itself is the hub's own, and none of it may hold a tick up)
        marks.push(("rest", Instant::now()));
        let mut slow = String::new();
        for w in marks.windows(2) {
            let us = w[1].1.duration_since(w[0].1).as_micros();
            if us >= 2000 && w[1].0 != "tick" {
                slow.push_str(&format!("{}={us} ", w[1].0));
            }
        }
        if !slow.is_empty() {
            tracing::info!(
                parts_us = slow.trim_end(),
                "video hub: a long part between ticks"
            );
        }
        marks.clear();
        if !clock.sleep_until(wake) || timing.end.is_some_and(|e| t >= e) {
            return finish(&mut eng, &mut sessions, &mut encs);
        }
        marks.push(("sleep", Instant::now()));
        // The extents the memory thread has ready; one asked for, or given back (never a
        // wait: SPEC §13.4).
        if let Some(m) = mem.as_mut() {
            m.poll(&mut eng, wake);
        }
        // (and the picture slots nobody has held for a while go back)
        store.poll(&mut eng, mem.as_mut(), wake);
        // (what says that sessions were moved: one line for the moves of a tick)
        if let Some(st) = eng.enc().extent_stats()
            && st.moves > moves_seen
        {
            tracing::info!(
                sessions = st.moves - moves_seen,
                bytes = st.tick_moved_bytes,
                extents_mapped = st.mapped,
                extents_spare = st.spare,
                "sessions moved together on the card"
            );
            moves_seen = st.moves;
        }
        // The decoders on the card, once a second (`admit`): what the decoder threads report
        // and the card's memory as the memory thread read it; the decoders are measured, and
        // inputs that wait for the card are let onto it as far as the budget grants.
        // The picture regions on air (SPEC §13.4, "Picture regions on air"), every tick,
        // between ticks: what the memory thread has made, refused or freed (each answer
        // comes with a read of the free memory taken after the driver's call), and the
        // leaving regions that no picture is in any more. No driver call is made here: the
        // device takes a region the memory thread made, and hands one back to it.
        if let (Some(a), Some(m), Some((regions, _))) =
            (air.as_mut(), mem.as_mut(), card_live.as_ref())
        {
            use crate::memory::RegionRep;
            for rep in m.take_regions() {
                match rep {
                    RegionRep::Made { id, mem: made, key } => match a.made(id, true) {
                        Some((holder, len, before)) => {
                            match (eng.dev_mut().adopt_share(made), dc.as_mut()) {
                                (Ok(share), Some(d)) => {
                                    let hold = d.shares_mut().add_region(id, share);
                                    let handle = crate::surface::RegionHandle {
                                        handle: key,
                                        len,
                                        id,
                                    };
                                    regions.hand(holder, Some((handle, hold)));
                                    tracing::info!(
                                        region = id,
                                        input_index = holder,
                                        bytes = len,
                                        before = ?before,
                                        "picture region held: handed to its decoder"
                                    );
                                }
                                (Ok(share), None) => {
                                    eng.dev_mut().release(share);
                                    a.drop_held(holder, id);
                                }
                                (Err(made), _) => {
                                    tracing::error!(
                                        region = id,
                                        "the device did not take a picture region"
                                    );
                                    a.drop_held(holder, id);
                                    a.sent(id);
                                    m.region_back(id, made);
                                }
                            }
                        }
                        // (the table has no such promise: the memory goes back)
                        None => m.region_back(id, made),
                    },
                    RegionRep::Refused { id, why } => {
                        a.made(id, false);
                        tracing::warn!(
                            region = id,
                            "a picture region was not made ({why}): its input asks again"
                        );
                    }
                    RegionRep::Gone { id } => {
                        if a.gone(id) {
                            tracing::info!(region = id, "picture region given back");
                        }
                    }
                }
            }
            if let Some(d) = dc.as_mut() {
                for id in a.leaving() {
                    if d.shares_mut().idle(id) {
                        a.sent(id);
                        d.shares_mut().give_up(eng.dev_mut(), id);
                    }
                }
                for (id, back) in d.shares_mut().surrendered(eng.dev_mut()) {
                    m.region_back(id, back);
                }
            }
        }
        // (a place a reload added is answered now, not at the next second: its decoder
        // thread waits for the word to start its worker)
        let joined = air.is_some()
            && ledger
                .as_ref()
                .zip(card_live.as_ref())
                .is_some_and(|(l, (g, _))| l.inputs() < g.places());
        if (wake >= next_admit || joined)
            && let (Some(l), Some(m), Some((regions, state))) =
                (ledger.as_mut(), mem.as_ref(), card_live.as_ref())
            && let Some((free, total)) = m.card()
        {
            next_admit = wake + HZ;
            // (the places a reload added since: listed, not let on until a sample grants)
            let listed = l.inputs();
            if air.is_some() {
                while l.inputs() < regions.places() {
                    l.join();
                }
            }
            regions.reports(|i, kind, on_card, need, prio| l.report(i, kind, on_card, need, prio));
            // (the workers made ahead hold a context each, and are the server's own until an
            // input takes one: then the context is its decoder's, and measured with it)
            let ready = timing.stats.ready.as_ref();
            let ours = extents_bytes(&eng, &mem)
                + air.as_ref().map_or(regions_bytes, |a| a.held())
                + ready.map_or(0, |r| r.card_bytes());
            let not_ours = total.saturating_sub(free).saturating_sub(ours);
            // A session waits for an extent the driver has no room for: decoders leave the
            // card for it, the least important programs' first (SPEC §13.4), and nobody is
            // let on meanwhile. Nor is a decoder let on with what is promised to a region
            // that is being made (the card's one account).
            let waited = if m.starved() { m.extent_bytes() } else { 0 };
            match air.as_ref() {
                Some(a) => a.hold_decoders(l, waited),
                None => l.set_hold(waited),
            }
            // The workers made ahead go first, before any input leaves the card: when a
            // session's extent finds no room they are all given up, and the inputs are asked
            // only if the card is still short at the next look.
            let yielded = m.starved() && ready.is_some_and(|r| r.yield_card(wake, true));
            if m.starved() && !yielded {
                for i in l.evict(m.extent_bytes(), free) {
                    regions.allow(i, false);
                }
            }
            let let_on = l.sample(crate::admit::Ticks(wake), not_ours, free);
            // (an added place that the card has no memory for now: in software, and let on
            // by a later sample as any input that waits)
            for i in listed..l.inputs() {
                if !let_on.contains(&i) {
                    regions.allow(i, false);
                }
            }
            for i in let_on {
                regions.allow(i, true);
            }
            // Nor is an input kept off the card for them: while one waits for room, they go
            // one a second; once every input is on the card and the card has room for one
            // more beside what is promised, they come back, one every thirty seconds.
            if let Some(r) = ready
                && !m.starved()
            {
                let (on, all) = l.counts();
                if on < all {
                    r.yield_card(wake, false);
                } else {
                    r.regain_card(wake, free, l.promised());
                }
            }
            // The regions, after the decoders: who is not let on gives its region up, and
            // who needs one asks; what is granted is promised, and made by the memory thread.
            if let Some(a) = air.as_mut() {
                let acts = a.second(
                    l,
                    |i| regions.vacant(i),
                    waited,
                    free,
                    crate::admit::Ticks(wake),
                );
                for act in acts {
                    match act {
                        crate::admit::RegionAct::Make { id, len } => {
                            tracing::info!(
                                region = id,
                                bytes = len,
                                free_bytes = free,
                                "picture region granted: promised until it is made"
                            );
                            m.region(id, len);
                        }
                        crate::admit::RegionAct::Unhand { holder } => {
                            regions.hand(holder, None);
                        }
                    }
                }
            }
            m.set_promised(air.as_ref().map_or(l.promised(), |a| a.account_promised(l)));
            if let (Some(s), state) = (l.take_saved(), state.clone()) {
                let (on, all) = l.counts();
                tracing::info!(
                    on_card = on,
                    inputs = all,
                    decoder_bytes = ?s.kinds,
                    region_bytes = s.region,
                    "decoders on the card: measured, and kept for the next start"
                );
                // (written by the memory thread, to the state file of then; no file: not kept)
                m.job(move || {
                    state.with(|file| {
                        if let Some(file) = file
                            && let Err(e) = file.update(crate::admit::MEMBER, |_| s.json())
                        {
                            tracing::warn!("the decoders' measurements were not kept: {e}");
                        }
                    });
                });
            }
        }
        marks.push(("memory", Instant::now()));
        // Membership decided at the last tick (SPEC §13.4): a program whose tables have gone
        // leaves every vector at once (its encoder released, its pictures back in the pool,
        // its series retired); a new one, its encoder open, joins them.
        for id in std::mem::take(&mut drops) {
            let Some(i) = sessions.iter().position(|s| s.plan.id == id) else {
                continue;
            };
            let mut cx = Cx {
                eng: &mut eng,
                dc: dc.as_mut(),
            };
            let mut s = sessions.remove(i);
            let e = encs.remove(i);
            e.release(&mut cx);
            if pics.remove(i).is_some() {
                store.give(id.get(), wake);
            }
            per.remove(i);
            for (o, _) in closing.iter_mut() {
                if *o > i {
                    *o -= 1;
                }
            }
            if let Some(g) = gov.as_mut() {
                g.forget(id);
            }
            tb_telemetry::Wide::child_of(&s.ctx, "program.removed")
                .with("at_ms", t / 27_000)
                .emit();
            if let Some(f) = s.on_gone.take() {
                f();
            }
        }
        for (s, e, p, cfg, tag) in std::mem::take(&mut adds) {
            per.push(&s, (timing.p0, t, period(s.plan.format) / tick, 0));
            if let Some(a) = per.announce.last_mut() {
                *a = Some((cfg, tag));
            }
            tb_telemetry::Wide::child_of(&s.ctx, "program.added")
                .with("at_ms", t / 27_000)
                .emit();
            sessions.push(s);
            encs.push(e);
            pics.push(p);
        }
        let Per {
            sent_at,
            delay_max,
            every,
            phases,
            reload_switch,
            on_air_video,
            pmt_pending,
            pmt_tag,
            settled,
            enc_last,
            resume,
            reconfig,
            first,
            pass_state,
            last_t,
            encoder_until,
            pass_nb,
            src_shape,
            raster_want,
            raster_refused,
            fill,
            fill_tail,
            pause,
            pause_next,
            exp_next,
            film,
            chans,
            leaving,
            announce,
        } = &mut per;
        // (in real time only: an offline run's clock waits for the hub)
        // (the ticks of the shortest frame period coded now)
        let strd = stride(every);
        timing.stats.period_us.set(tick * strd / 27);
        if timing.epoch.is_some() {
            // (in frame periods of the fastest program, as when the tick was that period)
            let behind = clock.now().saturating_sub(wake) / (tick * strd);
            if !catching && behind > MAX_BEHIND {
                catching = true;
                timing.stats.skipped.add(behind);
                tracing::warn!(
                    frame_periods = behind,
                    behind_ms = behind * tick * strd / 27_000,
                    "the video hub was behind its clock: the frame periods it missed are repeats"
                );
                let mut cx = Cx {
                    eng: &mut eng,
                    dc: dc.as_mut(),
                };
                for e in encs.iter_mut() {
                    e.hold(&mut cx, true);
                }
            } else if catching && behind == 0 {
                catching = false;
                let mut cx = Cx {
                    eng: &mut eng,
                    dc: dc.as_mut(),
                };
                for e in encs.iter_mut() {
                    e.hold(&mut cx, false);
                }
            }
        }
        let woke = Instant::now();
        let waited_woke = waited.now();
        marks.push(("membership", Instant::now()));
        // (a tick is at work from here: the memory thread calls the driver between ticks)
        if timing.epoch.is_some()
            && let Some(m) = mem.as_ref()
        {
            m.quiet(None);
        }
        // For a tick that takes too long: what the thread used, and where the hub's own work
        // before the encoder went (the programs' pictures chosen, their conversions queued,
        // the program whose turn was the longest).
        let used_woke = tb_sandbox::sched::ThreadUse::now();
        let mut scene_time = Duration::ZERO;
        let mut convert_time = Duration::ZERO;
        let mut turn_at: Option<(usize, Instant)> = None;
        let mut longest_turn: Option<(Duration, usize)> = None;
        let mut given = 0u32;
        // A reload (SPEC §13.4): what it changes in place now; a program's new stream is
        // switched to below, when no other switch is in progress.
        for r in reload
            .iter()
            .flat_map(|rx| rx.try_iter().collect::<Vec<_>>())
        {
            // (counted as pending until this tick has looked at what it brings)
            r.progress
                .pending
                .store(1, std::sync::atomic::Ordering::Relaxed);
            r.progress
                .taken
                .store(r.seq, std::sync::atomic::Ordering::Relaxed);
            progress = Some(r.progress.clone());
            if let Some(ms) = r.pcr_ms {
                if let Some(m) = sm.as_mut() {
                    m.pcr_ms = ms;
                }
                if let Some(o) = overload.as_mut() {
                    o.pcr_ms = ms;
                }
            }
            let mut cx = Cx {
                eng: &mut eng,
                dc: dc.as_mut(),
            };
            if let Some(m) = sm.as_mut() {
                // carriers added: a controller each, with no program yet
                for (id, pool_ts, flex) in r.carriers {
                    match sm_carrier(&m.plan, m.pcr_ms, (id, pool_ts, flex), &[]) {
                        Ok(c) => {
                            m.carriers.push(c);
                            timing.stats.add_statmux(id);
                        }
                        Err(e) => tracing::error!("reload: carrier {id}'s statmux: {e}"),
                    }
                }
                m.leaving.extend(r.carriers_gone);
            }
            if let (Some(p), Some(m)) = (r.statmux, sm.as_mut()) {
                m.plan = p;
                for ctl in m.carriers.iter_mut().filter_map(|c| c.ctl.as_mut()) {
                    if let Err(e) = ctl.set_tuning(p.alpha, p.max_step, p.hysteresis) {
                        tracing::error!("reload: the statmux's settings: {e}");
                    }
                }
            }
            if let (Some(p), Some(g)) = (r.overload, gov.as_mut()) {
                g.set_plan(p);
            }
            joining.extend(r.add);
            if let Some(e) = r.experiment {
                let of = |s: &HubSession| e.clone().filter(|e| e.applies(&s.plan.service));
                let mut told: Vec<CarrierId> = Vec::new();
                for (i, s) in sessions.iter_mut().enumerate() {
                    s.exp = of(s);
                    let x = s.exp.as_ref();
                    pause_next[i] = x.and_then(|e| e.pause).map(|(p, _)| t + p);
                    exp_next[i] = x.and_then(|e| e.switch_every).map(|p| t + p);
                    let on = x.is_none_or(crate::config::ExperimentPlan::dry_guard);
                    let _ = s.tx.try_send(CarrierMsg::DryGuard(s.plan.id, on));
                    if !told.contains(&s.carrier) {
                        told.push(s.carrier);
                        let _ = s.tx.try_send(CarrierMsg::SwitchLog(e.is_some()));
                    }
                }
                for j in joining.iter_mut() {
                    j.session.exp = of(&j.session);
                }
                tracing::warn!(
                    services = ?e.as_ref().map(|e| e.services.clone()),
                    "reload: the experiment changes (GUIDE §13; not for production)"
                );
            }
            to_remove.extend(r.remove);
            // passthrough made anew: the new end at once where there is none, else once the
            // old one is idle (below)
            for (id, next) in r.pass {
                let Some(s) = sessions.iter_mut().find(|s| s.plan.id == id) else {
                    tracing::error!(program = id.get(), "reload: no such program in the hub");
                    continue;
                };
                if s.pass.is_none() {
                    s.pass = next;
                    s.pass_next = None;
                } else {
                    s.pass_next = Some(next);
                }
            }
            for (c, capt) in r.programs {
                let Some(i) = sessions.iter().position(|s| s.plan.id == c.plan.id) else {
                    tracing::error!(service = c.service, "reload: no such program in the hub");
                    continue;
                };
                let s = &mut sessions[i];
                // (the rung is the program's shared state: its decoder threads follow it)
                let rung = s.plan.rung.clone();
                let at = |f: Format| {
                    let mut p = c.plan.at(f);
                    p.rung = rung.clone();
                    p
                };
                s.ladder = c.plan.ladder.iter().map(|&f| at(f)).collect();
                if let Some(hp) = s.pass.as_mut() {
                    hp.top = at(c.plan.ladder.first().copied().unwrap_or(c.plan.format));
                }
                if c.video {
                    // the stream stays until the switch; what the tables and the governor
                    // read changes now
                    s.plan.psip = c.plan.psip.clone();
                    s.plan.priority = c.plan.priority;
                    reload_switch[i] = Some(wake);
                } else {
                    s.plan = at(s.plan.format);
                }
                if c.identity {
                    // (its channel number: on its slate, and in its events from now on)
                    s.provider.retitle(&crate::slate::Slate::text_of(&c.plan));
                    s.ctx = crate::runtime::program_span(s.carrier, &c.plan);
                }
                if c.priority {
                    encs[i].set_priority(&mut cx, c.plan.priority);
                }
                if c.captions {
                    // (in the running stream: `crate::captions`; the services it announces
                    // are the tables', not the video entry's)
                    s.captions.reconfigure(&c.plan.at(s.plan.format), capt);
                    on_air_video[i].captions = c.plan.psip.video.captions.clone();
                }
                if c.limits
                    && let Some(ctl) = sm.as_mut().and_then(|m| m.ctl_mut(s.carrier))
                {
                    let params = tb_statmux::ProgramParams {
                        min_bps: s.plan.min_bps,
                        max_bps: s.plan.max_bps,
                        weight: s.plan.weight,
                    };
                    if let Err(e) = ctl.set_limits(s.plan.id.statmux(), params) {
                        tracing::error!(parent: &s.ctx, "reload: the statmux's limits: {e}");
                    }
                }
            }
        }
        // Passthrough: what each opted-in program's decoder thread sent, carried out.
        for i in 0..sessions.len() {
            let p0 = sessions[i].p0;
            let k = t.saturating_sub(p0) / tick;
            let (msgs, gone) = match &sessions[i].pass {
                Some(p) => take_pass(&p.rx),
                None => continue,
            };
            // A reload made the program's passthrough anew: the old gate has gone and the
            // program is back on its encoder, so nothing of the old one is left; the new one
            // (or none) from now on (SPEC §13.4).
            if gone
                && msgs.is_empty()
                && matches!(pass_state[i], PassState::Off | PassState::Refusing)
                && let Some(next) = sessions[i].pass_next.take()
            {
                pass_state[i] = PassState::Off;
                sessions[i].pass = next;
                tb_telemetry::Wide::child_of(&sessions[i].ctx, "passthrough.made_anew")
                    .with("video", sessions[i].pass.is_some())
                    .emit();
                continue;
            }
            for m in msgs {
                let mut cx = Cx {
                    eng: &mut eng,
                    dc: dc.as_mut(),
                };
                match m {
                    PassVideo::Release(aus) => match &mut pass_state[i] {
                        PassState::Entering { pass, .. } => pass.push(aus),
                        PassState::On => {
                            if let Some(p) = encs[i].as_pass() {
                                p.push(aus);
                            }
                        }
                        PassState::Off | PassState::Refusing => {}
                    },
                    PassVideo::Claims(c) => match &mut pass_state[i] {
                        PassState::Entering { pass, .. } => pass.set_claims(c),
                        PassState::On => {
                            if let Some(p) = encs[i].as_pass() {
                                p.set_claims(c);
                            }
                        }
                        PassState::Off | PassState::Refusing => {}
                    },
                    PassVideo::Switch(plan @ tb_passthrough::SwitchPlan::ToPassthrough { .. }) => {
                        let tb_passthrough::SwitchPlan::ToPassthrough {
                            encoder_last_pts,
                            not_before,
                            first_dts,
                            first_pts,
                            params,
                        } = plan
                        else {
                            continue;
                        };
                        let s = &mut sessions[i];
                        let Some(hp) = s.pass.as_mut() else { continue };
                        // The encoder's last picture: its last DTS at or before `not_before`
                        // (an encoder decodes its last access unit `reorder` frame periods or
                        // more before the last picture's PTS), and shown whole before the
                        // passed stream's first picture (SPEC §12.1).
                        let u = |t: tb_timeline::Ticks27| t.0.max(0) as u64;
                        // an experiment: the passed stream's first access unit may enter the
                        // mux at least the least lead before its DTS; the encoder ends earlier
                        // for it (GUIDE §13)
                        let nb = match s.exp.as_ref() {
                            Some(e) => u(not_before)
                                .min(u(first_dts).saturating_sub(e.lead(u(params.buffer_delay)))),
                            None => u(not_before),
                        };
                        let encoder_last_pts =
                            encoder_last_pts.min(tb_timeline::Ticks27(nb as i64));
                        // H.264: the encoder goes on SPLICE_MARGIN longer, so the passed stream
                        // begins that long before its last DTS (the PID does not run dry, SPEC
                        // §6.6), where the passed stream's first picture leaves the time
                        let h264_guard = matches!(s.plan.codec, CodecPlan::H264 { .. })
                            && s.exp.as_ref().is_none_or(|e| e.dry_guard());
                        let margin = if h264_guard { SPLICE_MARGIN } else { 0 };
                        let last = u(encoder_last_pts)
                            .max(nb + margin + u64::from(encs[i].reorder()) * s.plan.period())
                            .min(u(first_pts).saturating_sub(s.plan.longest_picture()));
                        // The plan comes too late if the encoder was already given a picture
                        // after its last one (or another switch is in progress): the encoder
                        // goes on, and the gate is told to leave.
                        let late = last < last_t[i]
                            || !matches!(pass_state[i], PassState::Off | PassState::Refusing);
                        let mut refused = late.then(|| {
                            format!(
                                "the encoder was given the picture of {} ms, the plan's last is {} ms",
                                last_t[i] / 27_000,
                                last / 27_000
                            )
                        });
                        // Nor while the encoder is about to follow its input to another frame
                        // (SPEC §9.4.3): the passed stream is in the input's raster and
                        // display aspect, and the encoder is to have them before and after
                        // it, so that the switches into and out of passthrough do not change
                        // the frame. The gate plans again once the encoder has switched.
                        if refused.is_none()
                            && let Some((f, _)) = raster_want[i]
                        {
                            refused = Some(format!(
                                "the encoder is at {} and follows its input to {} first",
                                s.plan.format.name(),
                                f.name()
                            ));
                        }
                        let mut cmds = Vec::new();
                        if refused.is_none()
                            && let Some(ctl) = sm.as_mut().and_then(|m| m.ctl_mut(s.carrier))
                        {
                            // inelastic from now: its need rises at once (funded before any
                            // other program is raised); the encoder's rate is released only
                            // once its last access unit has left the mux
                            // (never below the program's floor: the encoder that takes over
                            // again starts at what the program holds, and must have its floor)
                            let need = params.es_bps.max(s.plan.min_bps);
                            match ctl.set_inelastic(s.plan.id.statmux(), need, last) {
                                Ok(c) => cmds = c,
                                Err(e) => refused = Some(format!("the statmux: {e}")),
                            }
                        }
                        if let Some(why) = refused {
                            hp.stats.switch_refused.inc();
                            hp.link
                                .refused_until
                                .store(wake + 10 * HZ, std::sync::atomic::Ordering::Relaxed);
                            tb_telemetry::Wide::child_of(&s.ctx, "passthrough.switch_refused")
                                .with("why", why)
                                .with("first_dts_ms", first_dts.0 / 27_000)
                                .level(tracing::Level::WARN);
                            if matches!(pass_state[i], PassState::Off) {
                                pass_state[i] = PassState::Refusing;
                            }
                            continue;
                        }
                        hp.on = true;
                        encoder_until[i] = last;
                        // MPEG-2 (SPEC §9.4, §12.1): the encoder ends at its last picture, and
                        // the mux's repeats of it carry the cadence until the passed stream's
                        // first access unit may enter (its `not_before`). Until 2026-12-01 the
                        // encoder went on to the frame before the passed stream's first
                        // picture, coding its last frame again: at its cap those pictures were
                        // full size (up to 320 kB at 8 Mbit/s), their delivery ran past
                        // `not_before`, and the passed stream began up to 155 ms after its
                        // plan and stayed behind it for seconds (dry -4.5 ms on the plant,
                        // and 12 pictures dropped as late at a heavy group 11 s on).
                        // H.264, where the passed stream's first picture left the encoder too
                        // little time: the passed stream begins SPLICE_MARGIN before the
                        // encoder's last DTS (at least its last picture's presentation less its
                        // reordering). Not for MPEG-2: the mux's repeats carry the cadence to the
                        // passed stream, and a passed stream begun earlier than its gate planned
                        // stays early, which overfills the buffer of one at its cap (a 6 Mbit/s
                        // CBR test stream at the level's VBV: TSTD-MB-OVERFLOW); the mux's
                        // repeats cover the rest.
                        let enc_last_dts = last.saturating_sub(
                            u64::from(encs[i].reorder()) * s.plan.longest_picture(),
                        );
                        let nb = if h264_guard {
                            nb.min(enc_last_dts.saturating_sub(SPLICE_MARGIN))
                        } else {
                            nb
                        };
                        pass_nb[i] = (nb != u(not_before)).then_some(nb);
                        let codec = hp.top.codec.codec();
                        pass_state[i] = PassState::Entering {
                            last,
                            pass: Box::new(Passthrough::new(
                                codec,
                                hp.stats.clone(),
                                s.ctx.clone(),
                            )),
                            then: None,
                        };
                        let c = s.carrier;
                        if let Some(m) = sm.as_mut() {
                            run_commands(cmds, c, m, &sessions, &mut encs, &mut cx);
                        }
                    }
                    PassVideo::Switch(plan @ tb_passthrough::SwitchPlan::ToEncoder { .. }) => {
                        match &mut pass_state[i] {
                            PassState::Refusing => pass_state[i] = PassState::Off,
                            PassState::Off => {}
                            PassState::Entering { then, .. } => *then = Some(plan),
                            PassState::On => {
                                to_encoder(
                                    i,
                                    plan,
                                    (k, tick, p0, every[i]),
                                    &mut sessions,
                                    &mut encs,
                                    &mut closing,
                                    resume,
                                    reconfig,
                                    enc_last,
                                    sm.as_mut(),
                                    &mut cx,
                                    (phases, h264.as_ref(), pics[i], offline),
                                    &capacity_of,
                                    fill_tail,
                                );
                                pass_state[i] = PassState::Off;
                            }
                        }
                    }
                }
            }
        }
        let mut any = !closing.is_empty() || leaving.iter().any(Option::is_some);
        // The programs take turns at being first: what a tick has only so much of (the upload
        // of pictures in host memory) does not always run out for the same ones.
        let turn = (k % sessions.len().max(1) as u64) as usize;
        for i in (turn..sessions.len()).chain(0..turn) {
            let at = Instant::now();
            if let Some((j, since)) = turn_at.replace((i, at)) {
                let d = at.duration_since(since);
                if longest_turn.is_none_or(|(l, _)| d > l) {
                    longest_turn = Some((d, j));
                }
            }
            // The program's own grid: its pictures are at whole frame periods from its
            // origin, which is not every program's (`HubSession::p0`).
            let p0 = sessions[i].p0;
            if t < p0 {
                continue;
            }
            let k = (t - p0) / tick;
            // (a program being taken off: its encoder is closed, it takes no more pictures)
            if leaving[i].is_some() {
                continue;
            }
            // A planned switch to the passed stream: the encoder's last picture was the one
            // presented at `last`; from here on the passed stream is the program's.
            if matches!(&pass_state[i], PassState::Entering { last, .. } if t > *last)
                && let PassState::Entering { pass, then, .. } =
                    std::mem::replace(&mut pass_state[i], PassState::On)
            {
                let mut cx = Cx {
                    eng: &mut eng,
                    dc: dc.as_mut(),
                };
                let mut old = std::mem::replace(&mut encs[i], pass);
                if let Err(e) = old.close(&mut cx) {
                    tracing::warn!("closing the encoder for passthrough: {e}");
                }
                closing.push((i, old));
                enc_last[i] = [0; 7];
                resume[i] = None;
                let s = &sessions[i];
                if let Some(hp) = s.pass.as_ref() {
                    let params = encs[i].as_pass().and_then(|p| p.params());
                    let mut r = pass_reconfig(
                        &hp.top,
                        &params,
                        sm.is_some(),
                        sessions[i].pass.as_ref().map_or(30, |p| p.pcr_ms),
                        sessions[i].stc0,
                    );
                    if let Some(nb) = pass_nb[i].take() {
                        r.not_before = Some(Stc(s.stc0 + nb));
                    }
                    let old = s.plan.mux_video(0);
                    exp_reconfig(s.exp.as_ref(), &mut r, Some((old.rx_bps, old.buffer_delay)));
                    reconfig[i] = Some(r);
                }
                tb_telemetry::Wide::child_of(&s.ctx, "passthrough.switch")
                    .with("to", "passthrough")
                    .with("at_ms", t / 27_000)
                    .emit();
                if let Some(plan) = then {
                    to_encoder(
                        i,
                        plan,
                        (k, tick, p0, every[i]),
                        &mut sessions,
                        &mut encs,
                        &mut closing,
                        resume,
                        reconfig,
                        enc_last,
                        sm.as_mut(),
                        &mut cx,
                        (phases, h264.as_ref(), pics[i], offline),
                        &capacity_of,
                        fill_tail,
                    );
                    pass_state[i] = PassState::Off;
                }
            }
            // the switch fill: the outgoing encoder's repeats, the last closing it
            if let Some(f) = fill[i].as_mut()
                && k.is_multiple_of(f.every)
            {
                if let Some((_, old)) = closing.iter_mut().find(|(o, _)| *o == i)
                    && t <= f.until
                {
                    let mut cx = Cx {
                        eng: &mut eng,
                        dc: dc.as_mut(),
                    };
                    let (shown, pts) = match f.film.as_mut() {
                        Some(ff) => {
                            let (sh, pts) = ff.next(p0, t, (f.until - t) / f.period + 1);
                            (Some(sh), pts)
                        }
                        None => (None, (t / 300) as i64),
                    };
                    if let Err(e) = old.submit(&mut cx, Frame::Again, pts, &[], shown) {
                        tracing::warn!("switch fill: {e}");
                    }
                    if t + f.period > f.until {
                        if let Err(e) = old.close(&mut cx) {
                            tracing::warn!("switch fill: closing: {e}");
                        }
                        fill[i] = None;
                    }
                    any = true;
                } else {
                    // (the outgoing encoder is gone, or the time has passed: closed now)
                    if let Some((_, old)) = closing.iter_mut().find(|(o, _)| *o == i) {
                        let mut cx = Cx {
                            eng: &mut eng,
                            dc: dc.as_mut(),
                        };
                        let _ = old.close(&mut cx);
                    }
                    fill[i] = None;
                }
            }
            // the experiment's `video_pause_every_s`: a pause starts two frame periods ahead
            if let Some(n) = pause_next[i]
                && t >= n
                && pause[i].is_none()
                && resume[i].is_none()
                && matches!(pass_state[i], PassState::Off)
                && !closing.iter().any(|(o, _)| *o == i)
                && let Some((every_p, len)) = sessions[i].exp.as_ref().and_then(|e| e.pause)
            {
                let per = sessions[i].plan.period();
                let from = t + 2 * per;
                pause[i] = Some(Pause {
                    from,
                    started: false,
                    to: from + len,
                    key_at: from
                        + len
                        + sessions[i]
                            .exp
                            .as_ref()
                            .and_then(|e| e.pause_key)
                            .unwrap_or(per),
                    keyed: false,
                    dropped: 0,
                    last_kept: None,
                });
                pause_next[i] = Some(n + every_p);
            }
            let s = &mut sessions[i];
            if let Some(r) = resume[i] {
                if k < r {
                    continue;
                }
                resume[i] = None;
                first[i] = true;
            }
            if !k.is_multiple_of(every[i]) {
                continue;
            }
            any = true;
            given += 1;
            let enc = &mut encs[i];
            let mut cx = Cx {
                eng: &mut eng,
                dc: dc.as_mut(),
            };
            let format = s.plan.format;
            let (w, h) = format.size();
            let il = format.interlaced();
            let scene_at = Instant::now();
            let scene = s.provider.scene(t);
            // (the time a change of caption services is stamped with, for the guide)
            let unix_s = clock.unix_nanos_at(t).div_euclid(1_000_000_000) as i64;
            scene_time += scene_at.elapsed();
            // The live input's shape (feed 0: not the standby's, not the slate's), for the
            // program that follows its raster or its display aspect.
            if s.plan.follows_input()
                && let Scene::Live { now, .. } = &scene
                && now.idx >> 48 == 0
            {
                let shape =
                    crate::config::SourceShape::of(now.pic.width, now.pic.height, now.pic.sar);
                if src_shape[i] != Some(shape) {
                    src_shape[i] = Some(shape);
                    raster_refused[i] = None;
                }
            }
            // The live input's captions of every frame since the last frame period go to the
            // program's caption feed (`crate::captions`), which hands them out at the
            // program's rate when they are its source.
            s.captions.scene(t, &scene);
            // What to give the encoder when a picture cannot be converted: the frame before
            // again, or black for a program's first frame, which cannot be a repeat.
            let instead = |enc: &mut Box<dyn ProgramEncoder<D>>,
                           cx: &mut Cx<'_, D>,
                           first: bool|
             -> Result<Frame, String> {
                if !first {
                    return Ok(Frame::Again);
                }
                enc.black(cx)?;
                Ok(Frame::Written)
            };
            if let Some(track) = film[i].as_mut() {
                // Film mode: this frame period's units to the assembler; a picture when one
                // is decided (none in one tick of five with 3:2: nothing is due), on the
                // program's grid (after frame periods it was not given, from here).
                if track.align(t) {
                    tracing::debug!(
                        program = s.plan.service,
                        "film: the pictures start anew on the program's grid"
                    );
                }
                units.clear();
                film_units(format, &scene, t / HZ, &mut units);
                let Some((pic, pts90)) = track.frame(units.drain(..)) else {
                    continue;
                };
                let shown = tb_m2v_encoder::Shown {
                    units: pic.units,
                    top_first: pic.top_first,
                    progressive: pic.progressive,
                };
                let first_unit = &pic.first().data;
                let second_unit = pic.second().map(|u| &u.data);
                let src = if (pic.again || catching) && !first[i] {
                    Frame::Again
                } else if first_unit.pic.is_none() && second_unit.is_none_or(|d| d.pic.is_none()) {
                    // the slate
                    enc.slate(&mut cx, s.provider.as_mut(), t, true)?;
                    Frame::Written
                } else {
                    // One conversion for a picture of one instant or one field shown as a
                    // frame; for two fields from two units, each into the rows of its parity
                    // (a field of the slate is left out: the frame keeps the fill there).
                    let mut parts: Vec<Part> = Vec::with_capacity(2);
                    let mut progressive = pic.progressive;
                    match (second_unit, il) {
                        (None, _) | (_, false) => {
                            if let Some(p) = &first_unit.pic {
                                parts.push(Part {
                                    pic: Arc::clone(p),
                                    srows: first_unit.srows,
                                    drows: Rows::All,
                                    weave_lp: false,
                                });
                            }
                        }
                        (Some(_), true) => {
                            progressive = false;
                            let (top, bot) = pic.top_bottom();
                            let (top, bot) = (&top.data, &bot.data);
                            let whole_frame = match (&top.pic, &bot.pic) {
                                (Some(a), Some(b)) => {
                                    Arc::ptr_eq(a, b)
                                        && top.srows == Rows::Top
                                        && bot.srows == Rows::Bottom
                                        && (a.width, a.height) == (w, h)
                                }
                                _ => false,
                            };
                            if let (true, Some(p)) = (whole_frame, &top.pic) {
                                // both fields of one interlaced picture of the program's
                                // size, on their own lines: the picture as it is
                                parts.push(Part::frame(Arc::clone(p)));
                            } else {
                                for (d, drows) in [(top, Rows::Top), (bot, Rows::Bottom)] {
                                    if let Some(p) = &d.pic {
                                        parts.push(Part {
                                            pic: Arc::clone(p),
                                            srows: d.srows,
                                            drows,
                                            weave_lp: d.lp && d.srows == Rows::All,
                                        });
                                    }
                                }
                            }
                        }
                    }
                    let convert_at = Instant::now();
                    let converted = enc.convert(&mut cx, &parts);
                    convert_time += convert_at.elapsed();
                    if converted {
                        Frame::Converted { progressive }
                    } else {
                        instead(enc, &mut cx, first[i])?
                    }
                };
                first[i] = false;
                let (fn_, fd) = format.fps();
                let upf: u64 = if il { 2 } else { 1 };
                {
                    let frc = tb_m2v_syntax::profile::frame_rate_code(fn_, fd).unwrap_or(4);
                    let (count, _) =
                        tb_m2v_syntax::captions::shown_counts(frc, pic.units, upf as u8);
                    let tf = il.then_some(pic.top_first);
                    // (feed 0 is the live input; the standby's pictures have no cues)
                    let media = first_unit
                        .pic
                        .as_ref()
                        .filter(|_| first_unit.idx >> 48 == 0)
                        .and_then(|p| p.media);
                    // TODO: seen through the modulator and a tuner on one 1080i program of five
                    // (carrier 5 program 1, the sync clip): in about one capture in three a caption
                    // came up one or two frames after its cue's flash (33 or 67 ms), on the others
                    // never. Not looked into; `tools/rfprobe/sync.py` prints "caption minus flash".
                    let wide = format.aspect() == crate::config::DisplayAspect::SixteenByNine;
                    // up to the newest frame the picture shows (the slate: whatever waits)
                    let newest = first_unit.idx.max(second_unit.map_or(-1, |d| d.idx));
                    let up_to = if newest >= 0 { newest } else { i64::MAX };
                    let pic_in = crate::captions::Picture {
                        media,
                        fields: (count / 10) as u8,
                        top_first: tf,
                        wide,
                        input: crate::captions::InputTake::Shown {
                            up_to,
                            units: pic.units,
                            top_first: tf,
                        },
                    };
                    feed_picture(s, &pic_in, unix_s, &mut cc);
                }
                s.captions.submitted(pts90, &cc);
                record(&mut sent_at[i], pts90);
                last_t[i] = t;
                // H.264 before passthrough: the encoder ends on an IDR picture (one of the
                // next two frame periods may bring no picture in film mode)
                if key_before_pass(&pass_state[i], &s.plan, t, 2) {
                    enc.force_key();
                }
                if let Some(p) = pause[i].as_mut()
                    && !p.keyed
                    && t >= p.key_at
                {
                    p.keyed = true;
                    enc.force_key();
                }
                if let Err(e) = enc.submit(&mut cx, src, pts90, &cc, Some(shown)) {
                    // (captions the encoder refuses must not cost the picture)
                    if cc.is_empty() || enc.submit(&mut cx, src, pts90, &[], Some(shown)).is_err() {
                        tracing::warn!(program = s.plan.service, "film submit: {e}");
                    }
                }
                continue;
            }
            // Not film mode: the shared selection says which rows of which picture make the
            // frame, or that the frame before is shown again.
            use tb_timeline::select::{Decision, SrcFrame, TileIn};
            let src_frame = |c: &Chosen| SrcFrame {
                idx: c.idx,
                interlaced: c.pic.interlaced,
                tff: c.pic.top_field_first,
                w: c.pic.width,
                h: c.pic.height,
            };
            let tile = match &scene {
                Scene::Live { now, prev, fps, .. } => TileIn {
                    now: Some(src_frame(now)),
                    prev: prev.as_ref().map(src_frame),
                    fps: *fps,
                    stale: false,
                },
                Scene::Slate => TileIn {
                    now: None,
                    prev: None,
                    fps: 0.0,
                    stale: false,
                },
            };
            let decision = chans[i].select(&[tile]).decision;
            // the newest frame of the input this frame shows or has shown, for its captions
            let mut shown_idx = match &scene {
                Scene::Live { now, .. } => now.idx,
                Scene::Slate => i64::MAX,
            };
            let src = match (&scene, decision) {
                // (a frame period being made up: nothing is converted for a repeat)
                _ if catching && !first[i] => Frame::Again,
                (Scene::Live { now, prev, .. }, Decision::Convert { progressive, jobs }) => {
                    shown_idx = now.idx;
                    let parts: Vec<Part> = jobs
                        .iter()
                        .filter_map(|j| {
                            // the picture the job names: this unit's or the one before
                            let c = match prev {
                                Some(p) if p.idx == j.frame.idx && now.idx != j.frame.idx => p,
                                _ => now,
                            };
                            (c.idx == j.frame.idx).then(|| Part {
                                pic: Arc::clone(&c.pic),
                                srows: rows(j.srows),
                                drows: rows(j.drows),
                                weave_lp: j.weave_lp,
                            })
                        })
                        .collect();
                    let convert_at = Instant::now();
                    let converted = parts.len() == jobs.len() && enc.convert(&mut cx, &parts);
                    convert_time += convert_at.elapsed();
                    if converted {
                        Frame::Converted { progressive }
                    } else {
                        instead(enc, &mut cx, first[i])?
                    }
                }
                (Scene::Live { .. }, Decision::Again) if !first[i] => Frame::Again,
                (Scene::Live { .. }, _) => instead(enc, &mut cx, first[i])?,
                (Scene::Slate, d) => {
                    // (the selection's own slate is a device copy; this slate is drawn on
                    // the host, whole when the program has just come to it)
                    let whole = first[i] || matches!(d, Decision::Slate { copy: true });
                    if enc.slate(&mut cx, s.provider.as_mut(), t, whole)? || whole {
                        Frame::Written
                    } else {
                        Frame::Again
                    }
                }
            };
            first[i] = false;
            let pts90 = (t / 300) as i64;
            cc.clear();
            if let Some(sh) = enc.shown(&cx) {
                let (n, d) = format.fps();
                let frc = tb_m2v_syntax::profile::frame_rate_code(n, d).unwrap_or(4);
                let (count, _) = tb_m2v_syntax::captions::shown_counts(frc, sh.units, sh.units);
                let tf = il.then_some(sh.top_first);
                let media = match &scene {
                    Scene::Live { now, .. } if now.idx >> 48 == 0 => now.pic.media,
                    _ => None,
                };
                let wide = format.aspect() == crate::config::DisplayAspect::SixteenByNine;
                let pic_in = crate::captions::Picture {
                    media,
                    fields: (count / 10) as u8,
                    top_first: tf,
                    wide,
                    input: crate::captions::InputTake::Frame(shown_idx),
                };
                feed_picture(s, &pic_in, unix_s, &mut cc);
            }
            s.captions.submitted(pts90, &cc);
            record(&mut sent_at[i], pts90);
            last_t[i] = t;
            // H.264 before passthrough: the encoder ends on an IDR picture
            if key_before_pass(&pass_state[i], &s.plan, t, 1) {
                enc.force_key();
            }
            if let Some(p) = pause[i].as_mut()
                && !p.keyed
                && t >= p.key_at
            {
                p.keyed = true;
                enc.force_key();
            }
            if let Err(e) = enc.submit(&mut cx, src, pts90, &cc, None) {
                // (captions the encoder refuses must not cost the picture)
                if cc.is_empty() || enc.submit(&mut cx, src, pts90, &[], None).is_err() {
                    tracing::warn!(program = s.plan.service, "submit: {e}");
                }
            }
        }
        if any {
            // The time this tick's work has: to the next tick at which a program is due (a
            // plant of 29.97 Hz programs on one grid: its frame period, two ticks).
            let work_period = tick
                * span(
                    t,
                    tick,
                    sessions.iter().map(|s| s.p0).zip(every.iter().copied()),
                );
            // The deadline: 85 % of that after the wake (SPEC §14.x "typical" budget).
            let deadline = timing.epoch.map(|e| {
                e + Duration::from_nanos(
                    ((u128::from(wake) + u128::from(work_period) * 85 / 100) * 1000 / 27) as u64,
                )
            });
            let began = Instant::now();
            let waited_began = waited.now();
            if let Some((j, since)) = turn_at.take() {
                let d = began.duration_since(since);
                if longest_turn.is_none_or(|(l, _)| d > l) {
                    longest_turn = Some((d, j));
                }
            }
            let used_began = tb_sandbox::sched::ThreadUse::now();
            let waits = |e: &tb_engine::Engine<D>| -> (f64, f64) {
                e.classes
                    .iter()
                    .fold((0.0, 0.0), |(s, w), c| (s + c.submit, w + c.wait))
            };
            let waits_began = waits(&eng);
            // the conversions of pictures on the card run ahead of the tick's kernels
            let conv = dc.as_mut().and_then(|d| d.submit(&mut eng));
            let submitted = Instant::now();
            if let Err(e) = eng.tick(deadline) {
                tracing::error!("video tick: {e}");
            }
            let encoded = Instant::now();
            // Which tool the deadline policy used (SPEC §12.1): the governor counts the
            // ticks at reduced effort apart from the pictures given up.
            if eng.enc().tick_stats().effort == tb_m2v_encoder::shed::Effort::Reduced {
                timing.stats.reduced.inc();
                tick_counts.reduced += 1;
            }
            if let Some(d) = dc.as_mut() {
                d.finish(&mut eng, conv);
            }
            let ended = Instant::now();
            for (c, d) in timing.stats.phase_us.iter().zip([
                began.duration_since(woke),
                submitted.duration_since(began),
                encoded.duration_since(submitted),
                ended.duration_since(encoded),
            ]) {
                c.add(d.as_micros() as u64);
            }
            let us = ended.duration_since(began).as_micros() as u64;
            timing.stats.ticks.inc();
            timing.stats.busy_us.add(us);
            if let Some(r) = &timing.stats.ready {
                // (from the thread's wake: the hub's own part before the encoder counts)
                r.tick(
                    ended.duration_since(woke).as_micros() as u64,
                    work_period / 27,
                );
            }
            // (the time the thread waited for a CPU in the tick, and in its coding)
            let waited_ended = waited.now();
            let since = |a: Option<Duration>| match (a, waited_ended) {
                (Some(a), Some(b)) => b.saturating_sub(a),
                _ => Duration::ZERO,
            };
            let (waited_tick, waited_coding) = (since(waited_woke), since(waited_began));
            // What the overload governor counts as work that did not fit (SPEC §12.1):
            // the tick as measured, from the thread's wake to the tick's end, and what the
            // deadline policy planned it with.
            if let (Some(_), Some(epoch)) = (deadline, timing.epoch) {
                let t27 = |d: Duration| (d.as_nanos() * 27 / 1000) as u64;
                let due = epoch + Duration::from_nanos((u128::from(wake) * 1000 / 27) as u64);
                let tick = crate::overload::Tick {
                    budget: work_period * crate::overload::BUDGET.0 / crate::overload::BUDGET.1,
                    took: t27(ended.duration_since(woke)),
                    late: t27(woke.saturating_duration_since(due)),
                    waited: t27(waited_tick),
                    safety: shed_safety,
                    plan: eng.enc().tick_stats().budget,
                    coded: eng.enc().tick_stats().mbs,
                    coding: t27(ended.duration_since(began).saturating_sub(waited_coding)),
                    waited_before: t27(waited_tick.saturating_sub(waited_coding)),
                };
                // (pictures given up for the tick's late start are no work that did not
                // fit: the encoders count them apart)
                if !tick_counts.count(&tick) && eng.enc().tick_stats().shed > 0 {
                    let cx = Cx {
                        eng: &mut eng,
                        dc: dc.as_mut(),
                    };
                    for e in encs.iter_mut() {
                        e.given_up_late(&cx);
                    }
                }
            }
            if deadline.is_some_and(|d| ended > d) {
                timing.stats.late.inc();
                // Where the time went: the thread woke late, or the tick's work was long
                // (the conversions' submit, the encoder's tick, the conversions' end).
                let due = timing
                    .epoch
                    .map(|e| e + Duration::from_nanos((u128::from(wake) * 1000 / 27) as u64));
                tracing::warn!(
                    woke_late_us =
                        due.map(|d| began.saturating_duration_since(d).as_micros() as u64),
                    work_us = us,
                    prepare_us = began.duration_since(woke).as_micros() as u64,
                    convert_submit_us = submitted.duration_since(began).as_micros() as u64,
                    encode_us = encoded.duration_since(submitted).as_micros() as u64,
                    convert_finish_us = ended.duration_since(encoded).as_micros() as u64,
                    period_us = work_period / 27,
                    // (what the thread used in it is in the line below; STATUS §1.6n has what
                    // the late ticks at 64 programs were, and what is left)
                    "video tick ended after its deadline"
                );
            }
            // A tick that ended late, or was held before the encoder for an eighth of its
            // period: whether the thread worked through that time, waited in it or was not
            // run, and what it was at.
            let prepare = began.duration_since(woke);
            if deadline.is_some_and(|d| ended > d)
                || prepare > Duration::from_nanos(work_period * 1000 / 27 / 8)
            {
                let used_ended = tb_sandbox::sched::ThreadUse::now();
                let (a, b, c) = (used_woke, used_began, used_ended);
                let us = |d: Duration| d.as_micros() as u64;
                let (submit_s, wait_s) = waits(&eng);
                let times = eng.times;
                tracing::info!(
                    late = deadline.is_some_and(|d| ended > d),
                    prepare_us = us(prepare),
                    prepare_cpu_us = us(b.cpu.saturating_sub(a.cpu)),
                    prepare_gave_up = b.voluntary - a.voluntary,
                    prepare_taken = b.involuntary - a.involuntary,
                    prepare_faults = b.minor_faults - a.minor_faults,
                    scenes_us = us(scene_time),
                    converts_us = us(convert_time),
                    programs = given,
                    longest_turn_us = longest_turn.map(|(d, _)| us(d)),
                    longest_turn = longest_turn
                        .and_then(|(_, j)| sessions.get(j))
                        .map(|s| s.plan.service.as_str()),
                    work_us = us(ended.duration_since(began)),
                    work_cpu_us = us(c.cpu.saturating_sub(b.cpu)),
                    work_gave_up = c.voluntary - b.voluntary,
                    work_taken = c.involuntary - b.involuntary,
                    work_faults = c.minor_faults - b.minor_faults,
                    // (from the wake to the end: ready to run and not run)
                    waited_us = us(waited_tick),
                    major_faults = c.major_faults - a.major_faults,
                    plans_submit_us = ((submit_s - waits_began.0) * 1e6) as u64,
                    plans_wait_us = ((wait_s - waits_began.1) * 1e6) as u64,
                    upload_wait_us = (times.upwait * 1e3) as u64,
                    begin_us = (times.phase[0] * 1e3) as u64,
                    quant_us = (times.phase[1] * 1e3) as u64,
                    finish_us = (times.phase[2] * 1e3) as u64,
                    cpus = %format_args!("{},{},{}", a.on, b.on, c.on),
                    "video tick: where its time went"
                );
            }
            tick_max_us = tick_max_us.max(us);
            let mut cx = Cx {
                eng: &mut eng,
                dc: dc.as_mut(),
            };
            for (i, s) in sessions.iter_mut().enumerate() {
                let enc = &mut encs[i];
                enc.after_tick(&mut cx);
                if offline {
                    enc.wait(&mut cx, Instant::now() + OFFLINE_WAIT);
                }
                // A stream's access units go after every one of the stream before it.
                if closing.iter().any(|(o, _)| *o == i) {
                    continue;
                }
                let passed = enc.as_pass().is_some();
                if let Some(p) = enc.as_pass() {
                    let granted = sm
                        .as_ref()
                        .and_then(|m| m.ctl(s.carrier))
                        .and_then(|c| c.granted(s.plan.id.statmux()));
                    p.set_grant(wake, granted);
                }
                while let Some(au) = enc.take(&mut cx) {
                    s.captions.coded(au.pts);
                    if passed {
                        deliver(s, au, reconfig[i].take());
                        continue;
                    }
                    let min_ts = s.plan.ts_bps_for(s.plan.min_bps, 30);
                    // how long it took, and whether it came after its delivery should begin
                    if let Some(k) = sent_at[i].iter().position(|(p, _)| *p == au.pts)
                        && let Some((_, at)) = sent_at[i].remove(k)
                    {
                        delay_max[i] = delay_max[i].max(at.elapsed().as_micros() as u64);
                    }
                    if !offline
                        && clock.now()
                            > ((au.dts.max(0) as u64) * 300).saturating_sub(s.plan.buffer_delay())
                    {
                        s.encoder.late.inc();
                    }
                    if let Some(ctl) = sm.as_mut().and_then(|m| m.ctl_mut(s.carrier)) {
                        let unit = if s.plan.format.interlaced() {
                            period(s.plan.format) / 2
                        } else {
                            period(s.plan.format)
                        };
                        ctl.access_unit(
                            s.plan.id.statmux(),
                            au.bits,
                            au.q,
                            u64::from(au.units) * unit,
                            (au.dts.max(0) as u64) * 300,
                            au.ticket,
                        );
                        ctl.set_slate(s.plan.id.statmux(), s.provider.on_slate());
                    }
                    // the experiment's `video_pause_every_s`: dropped from the pause on, up to the
                    // key frame after it
                    if let Some(p) = pause[i].as_mut() {
                        let d = au.dts.max(0) as u64 * 300;
                        if d >= p.from && au.pts != au.dts {
                            p.started = true;
                        }
                        if p.started && !(au.keyframe && d >= p.to) {
                            p.dropped += 1;
                            continue;
                        }
                        if p.started {
                            tracing::info!(
                                parent: &s.ctx,
                                dropped = p.dropped,
                                last_kept_dts_ms = p.last_kept.map(|x| x / 27_000),
                                key_dts_ms = d / 27_000,
                                gap_dts_ms = p.last_kept.map(|x| (d - x) as f64 / 27_000.0),
                                "experiment: video pause: pictures dropped up to a key frame"
                            );
                            pause[i] = None;
                        } else {
                            p.last_kept = Some(d);
                        }
                    }
                    // A new stream's rate is the grant of the time its first access unit is
                    // queued, not of the switch's decision a second or more before: the
                    // statmux may have raised the program since, and the encoder codes at
                    // the raised rate. (On the plant the mux went back to the rate of the
                    // decision, below the encoder's, and dropped pictures as late two seconds
                    // on.) A grant made while the access unit waits in the mux's queue
                    // replaces this one there (`tb_mux::Mux::set_video_rate`).
                    let r = reconfig[i].take().map(|mut r| {
                        if r.rate_bps.is_some()
                            && let Some(ts) = sm.as_ref().and_then(|m| m.mux_ts(s))
                        {
                            r.rate_bps = Some(ts);
                        }
                        match fill_tail[i].as_mut() {
                            Some(tail) => after_repeats(r, tail, au.dts, s.stc0, min_ts),
                            None => r,
                        }
                    });
                    if r.is_some() {
                        fill_tail[i] = None;
                    }
                    // a new program's tables go with its first access unit (SPEC §13.4): until
                    // they can, its access units are not sent (it starts at a later key frame)
                    if let Some((cfg, tag)) = announce[i].as_ref() {
                        if s.tables.announce(
                            s.plan.id,
                            s.plan.psip.number,
                            cfg.clone(),
                            *tag,
                            &s.tx,
                        ) {
                            announce[i] = None;
                        } else {
                            continue;
                        }
                    }
                    if let Some(l) = leaving[i].as_mut() {
                        l.last_dts = l.last_dts.max(au.dts.max(0) as u64 * 300);
                    }
                    // a new PMT video entry goes on air with the new stream's first access
                    // unit (SPEC §7.8); if the carrier's queue is full, with the next
                    if let Some(p) = pmt_pending[i].as_ref() {
                        if s.tables.switch_video(s.plan.id, p, pmt_tag[i], &s.tx) {
                            pmt_pending[i] = None;
                            pmt_tag[i] = None;
                        } else {
                            tracing::error!(
                                parent: &s.ctx,
                                "the PMT switch of the video was not delivered (queue full): \
                                 tried again with the next access unit"
                            );
                        }
                    }
                    deliver(s, au, r);
                }
            }
            // The old encoders of programs that switched: their last access units, the last
            // ending its stream, then they go.
            let mut still = Vec::new();
            for (o, mut enc) in std::mem::take(&mut closing) {
                if let (Some(p), Some(s)) = (enc.as_pass(), sessions.get(o)) {
                    let granted = sm
                        .as_ref()
                        .and_then(|m| m.ctl(s.carrier))
                        .and_then(|c| c.granted(s.plan.id.statmux()));
                    p.set_grant(wake, granted);
                }
                enc.after_tick(&mut cx);
                if offline {
                    enc.wait(&mut cx, Instant::now() + OFFLINE_WAIT);
                }
                while let Some(mut au) = enc.take(&mut cx) {
                    if let Some(tail) = fill_tail.get_mut(o).and_then(Option::as_mut) {
                        tail.push((au.dts.max(0) as u64 * 300, au.data.len()));
                    }
                    if let Some(s) = sessions.get_mut(o) {
                        s.captions.coded(au.pts);
                        if s.exp.as_ref().is_some_and(|e| !e.end_code) {
                            strip_end_code(&mut au.data);
                        }
                        deliver(s, au, None);
                    }
                }
                if enc.closed(&cx) {
                    enc.release(&mut cx);
                    // (an H.264 encoder whose program is MPEG-2 now gives its pictures back)
                    if let Some(s) = sessions.get(o)
                        && s.plan.codec == CodecPlan::Mpeg2
                        && pics.get_mut(o).and_then(Option::take).is_some()
                    {
                        store.give(s.plan.id.get(), wake);
                    }
                } else {
                    still.push((o, enc));
                }
            }
            closing = still;
            // Programs taken off (SPEC §13.4): once the encoder has closed and its last access
            // units are delivered, the stream ends (no repeat after it), the statmux takes the
            // share back once its last access unit has left the mux (by its DTS), and the
            // tables without it go once its last byte has (`on_air::CarrierTables::retire`).
            for i in 0..sessions.len() {
                let closed = encs[i].closed(&cx);
                let Some(l) = leaving[i].as_mut() else {
                    continue;
                };
                let s = &sessions[i];
                match l.closed_at {
                    None if closed => l.closed_at = Some(k),
                    Some(c) if c < k && !l.ended => {
                        if s.tx.try_send(CarrierMsg::VideoEnd(s.plan.id)).is_err() {
                            continue;
                        }
                        if let Some(ctl) = sm.as_mut().and_then(|m| m.ctl_mut(s.carrier))
                            && let Err(e) = ctl.remove_program(s.plan.id.statmux(), l.last_dts)
                        {
                            tracing::warn!(parent: &s.ctx, "statmux: {e}");
                        }
                        l.ended = true;
                    }
                    _ => {}
                }
                // (one never announced has nothing on air: its slot goes back, it goes)
                if l.ended && !drops.contains(&s.plan.id) && announce[i].is_some() {
                    s.tables.release(l.tag);
                    s.tables.forget_add(s.plan.psip.number);
                    if let Some((_, tag)) = announce[i].take() {
                        s.tables.release(tag);
                    }
                    drops.push(s.plan.id);
                } else if l.ended
                    && !drops.contains(&s.plan.id)
                    && s.tables.retire(s.plan.id, s.plan.psip.number, l.tag, &s.tx)
                {
                    drops.push(s.plan.id);
                }
            }
        }
        let mut cx = Cx {
            eng: &mut eng,
            dc: dc.as_mut(),
        };
        marks.push(("tick", Instant::now()));
        // The tick's plans are done, and none is submitted before the next tick the hub
        // works at wakes: until then the memory thread may call the driver (`Memory::quiet`).
        if let (Some(e), Some(m)) = (timing.epoch, mem.as_ref()) {
            let next = (k + 1..k + 5)
                .find(|n| {
                    works_at(
                        *n,
                        timing.p0 + n * tick,
                        tick,
                        sessions.iter().map(|s| s.p0).zip(every.iter().copied()),
                    )
                })
                .unwrap_or(k + 1);
            let wake_next = (timing.p0 + next * tick).saturating_sub(timing.delay);
            m.quiet(Some(
                e + Duration::from_nanos((u128::from(wake_next) * 1000 / 27) as u64),
            ));
        }
        // Passthrough's claims: a passing program's need is the largest claim of what it has
        // released and not yet delivered (the claim rises as soon as a group is released,
        // well before its access units may enter the mux).
        for i in 0..sessions.len() {
            let need = match &mut pass_state[i] {
                PassState::Entering { pass, .. } => pass.need(wake),
                PassState::On => encs[i].as_pass().and_then(|p| p.need(wake)),
                PassState::Off | PassState::Refusing => continue,
            };
            let s = &sessions[i];
            let Some(hp) = s.pass.as_ref() else { continue };
            let (idx, c) = (s.plan.id.statmux(), s.carrier);
            let need = need.map(|n| n.max(s.plan.min_bps));
            let mut cmds = Vec::new();
            if let Some(ctl) = sm.as_mut().and_then(|m| m.ctl_mut(c))
                && let Some(n) = need
                && ctl.need(idx).is_some_and(|had| had != n)
            {
                // (a lower need keeps the rate the encoder's last access units need)
                match ctl.set_inelastic(idx, n, wake.max(encoder_until[i])) {
                    Ok(x) => cmds = x,
                    Err(e) => tracing::warn!(
                        parent: &s.ctx,
                        "passthrough: the statmux refused a need of {n} bit/s: {e}"
                    ),
                }
            }
            if !cmds.is_empty()
                && let Some(m) = sm.as_mut()
            {
                run_commands(cmds, c, m, &sessions, &mut encs, &mut cx);
            }
            let granted = match sm.as_ref().and_then(|m| m.ctl(c)) {
                Some(ctl) => ctl.granted(idx).unwrap_or(0),
                None => hp.top.max_bps,
            };
            hp.stats.granted_bps.set(granted);
        }
        marks.push(("claims", Instant::now()));
        // The statmux: lowerings complete as the mux reaches them; allocation once per 0.5 s.
        if let Some(m) = sm.as_mut() {
            // (a mux rate a carrier's queue had no room for, before anything new)
            m.owed.again(|id, ts| {
                let s = sessions.iter().find(|s| s.plan.id == id)?;
                Some(s.tx.try_send(CarrierMsg::VideoRate(id, ts)).is_ok())
            });
            let tick_now = wake >= m.next_tick;
            if tick_now {
                m.next_tick = wake + HZ / 2;
            }
            for k in 0..m.carriers.len() {
                let c = m.carriers[k].id;
                let cmds = match m.carriers[k].ctl.as_mut() {
                    Some(ctl) if tick_now => ctl.tick(wake),
                    Some(ctl) => ctl.poll(wake),
                    None => continue,
                };
                if !cmds.is_empty() {
                    run_commands(cmds, c, m, &sessions, &mut encs, &mut cx);
                }
                // A program taken off counts in the overhead until its share has come back
                // (SPEC §13.4): then the pool grows by it.
                if let Some(SmCarrier {
                    ctl: Some(ctl),
                    flex,
                    ..
                }) = m.carriers.get_mut(k)
                {
                    let gone: Vec<crate::ids::ProgramId> = sm_plans
                        .iter()
                        .filter(|p| {
                            !ctl.programs().any(|x| x == p.id.statmux())
                                && !sessions.iter().any(|s| s.plan.id == p.id)
                                && !joining.iter().any(|j| j.session.plan.id == p.id)
                                && !adds.iter().any(|a| a.0.plan.id == p.id)
                        })
                        .map(|p| p.id)
                        .collect();
                    if !gone.is_empty() {
                        sm_plans.retain(|p| !gone.contains(&p.id));
                        let on: Vec<ProgramPlan> = sm_plans
                            .iter()
                            .filter(|p| {
                                sessions.iter().any(|s| s.plan.id == p.id && s.carrier == c)
                                    || adds.iter().any(|a| a.0.plan.id == p.id && a.0.carrier == c)
                                    || joining.iter().any(|j| {
                                        j.asked
                                            && j.session.plan.id == p.id
                                            && j.session.carrier == c
                                    })
                            })
                            .cloned()
                            .collect();
                        flex.overhead_ts = crate::config::video_overhead_ts(&on, m.pcr_ms);
                    }
                }
                // After the commands: a grant is made only once the mux has been lowered.
                if let Some(SmCarrier {
                    ctl: Some(ctl),
                    flex,
                    ..
                }) = m.carriers.get_mut(k)
                {
                    flex.step(ctl, wake);
                }
                if let (Some(ctl), Some((_, pool, committed))) = (
                    m.ctl(c),
                    timing.stats.statmux.iter().find(|(id, _, _)| *id == c),
                ) {
                    pool.set(ctl.pool());
                    committed.set(ctl.committed());
                }
                if let Some(ctl) = m.ctl(c) {
                    for s in sessions.iter().filter(|s| s.carrier == c) {
                        // (a float the statmux proposes from; shown whole, never used here)
                        s.complexity.set_opt(
                            ctl.complexity(s.plan.id.statmux())
                                .filter(|x| x.is_finite() && *x >= 0.0)
                                .map(|x| x.round() as u64),
                        );
                    }
                }
            }
        }
        marks.push(("statmux", Instant::now()));
        // The encoder's counters, once a second.
        if wake >= next_stats {
            next_stats = wake + HZ;
            timing.stats.max_us.set(std::mem::take(&mut tick_max_us));
            for (i, s) in sessions.iter().enumerate() {
                if let Some(c) = encs[i].counters(&cx) {
                    s.encoder.update(&c, &mut enc_last[i]);
                }
                s.encoder
                    .delay_ms
                    .set(std::mem::take(&mut delay_max[i]).div_ceil(1000));
            }
        }
        // Step-down: once a second, the counters to the governor, and its decision carried out.
        // A switch to make: the program, its plan after it, the rung, and why ("down", "up",
        // "experiment").
        let mut step: Option<(usize, ProgramPlan, usize, &'static str)> = None;
        if let Some(g) = gov.as_mut()
            && wake >= next_sample
        {
            next_sample = wake + HZ;
            g.sample_ticks(wake, tick_counts);
            tick_counts.longest = 0;
            for (i, e) in encs.iter().enumerate() {
                if resume[i].is_none()
                    && let Some(c) = e.counters(&cx)
                {
                    // (an access unit that came late is a picture given up as well, by the
                    // mux if it cannot make up the time; one given up for a tick's late start
                    // is not work that did not fit)
                    g.sample(
                        wake,
                        sessions[i].plan.id,
                        c.shed.saturating_sub(c.late_start) + sessions[i].encoder.late.get(),
                        c.pictures + c.repeats,
                    );
                }
            }
            let cands: Vec<Candidate> = sessions
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    let rung = s.plan.rung.get();
                    // each rung in the frame the program would code there (SPEC §9.4.3: the
                    // input's raster and display aspect where it follows them; its own rung
                    // as it is on air), and what it shows of the live input
                    let wide = |a| a == crate::config::DisplayAspect::SixteenByNine;
                    let source = src_shape[i].map(|x| (x.size, wide(x.aspect)));
                    let ladder = s
                        .ladder
                        .iter()
                        .enumerate()
                        .map(|(r, p)| {
                            let f = if r == rung {
                                s.plan.format
                            } else {
                                p.with_source(src_shape[i]).format
                            };
                            Rung {
                                mbs: f.work(),
                                detail: crate::overload::detail(f.size(), wide(f.aspect()), source),
                            }
                        })
                        .collect();
                    let (w, h) = s.plan.format.size();
                    Candidate {
                        id: s.plan.id,
                        priority: s.plan.priority,
                        rung,
                        ladder,
                        mb_per_picture: u64::from(w.div_ceil(16) * h.div_ceil(16)),
                        // (a passing program costs no encoder: neither stepped nor counted)
                        encoding: matches!(pass_state[i], PassState::Off),
                        switching: resume[i].is_some()
                            || pmt_pending[i].is_some()
                            || leaving[i].is_some()
                            || announce[i].is_some(),
                        // (a film-mode program switches where its pictures end on a frame)
                        ready: film_at_frame(film[i].as_ref()),
                    }
                })
                .collect();
            if let Some(st) = g.decide(wake, &cands) {
                let (id, to, why) = match st {
                    Step::Down(id, to) => (id, to, "down"),
                    Step::Up(id, to) => (id, to, "up"),
                };
                if let Some(i) = sessions.iter().position(|s| s.plan.id == id)
                    && let Some(p) = sessions[i].ladder.get(to)
                {
                    step = Some((i, p.clone(), to, why));
                }
            }
        }
        marks.push(("governor", Instant::now()));
        // A carrier a reload took off: its controller goes once its programs have (none in
        // the hub, none waiting to join or to leave).
        if let Some(m) = sm.as_mut()
            && !m.leaving.is_empty()
        {
            let gone: Vec<CarrierId> = m
                .leaving
                .iter()
                .copied()
                .filter(|c| {
                    !sessions.iter().any(|s| s.carrier == *c)
                        && !joining.iter().any(|j| j.session.carrier == *c)
                        && !adds.iter().any(|a| a.0.carrier == *c)
                })
                .collect();
            for c in gone {
                m.leaving.retain(|x| *x != c);
                m.carriers.retain(|x| x.id != c);
                timing.stats.retire_statmux(c);
                tracing::info!(
                    carrier = c.get(),
                    "statmux: the carrier's controller has gone"
                );
            }
        }
        marks.push(("carriers", Instant::now()));
        // A reload's programs taken off and added (SPEC §13.4), one at a time, when no switch
        // is in progress (the arenas keep room for one session more of a format, for a
        // switch): first every program taken off, so a new program on its carrier finds its
        // budget free; then each new one, funded by the statmux before it starts.
        let removal_idle = step.is_none()
            && closing.is_empty()
            && adds.is_empty()
            && drops.is_empty()
            && resume.iter().all(Option::is_none)
            && pmt_pending.iter().all(Option::is_none)
            && leaving.iter().all(Option::is_none);
        let membership_idle =
            removal_idle && to_remove.is_empty() && announce.iter().all(Option::is_none);
        // (a program taken off before it started: it leaves the queue of programs to add; the
        // statmux takes back what it was given at once, nothing of it having reached the mux)
        to_remove.retain(|(id, until)| {
            let Some(jx) = joining.iter().position(|j| j.session.plan.id == *id) else {
                return true;
            };
            // (its tracks end at once: nothing of it is on air)
            until.store(1, std::sync::atomic::Ordering::Relaxed);
            let mut j = joining.remove(jx);
            // (a picture slot it took while it waited goes back)
            store.give(id.get(), wake);
            if j.asked
                && let Some(ctl) = sm.as_mut().and_then(|m| m.ctl_mut(j.session.carrier))
                && let Err(e) = ctl.remove_program(id.statmux(), wake)
            {
                tracing::warn!(parent: &j.session.ctx, "statmux: {e}");
            }
            j.session.tables.forget_add(j.session.plan.psip.number);
            if let Some(f) = j.session.on_gone.take() {
                f();
            }
            false
        });
        if removal_idle && let Some((id, until)) = to_remove.first().cloned() {
            match sessions.iter().position(|s| s.plan.id == id) {
                None => {
                    to_remove.remove(0);
                }
                Some(i) => {
                    // (at a frame of a film-mode program; the carrier's table slot held from
                    // here to its tables' end: one not yet announced already holds it, and
                    // another one being announced is waited for)
                    let others = announce
                        .iter()
                        .enumerate()
                        .any(|(k, a)| k != i && a.is_some());
                    let ready = !others
                        && matches!(pass_state[i], PassState::Off)
                        && film_at_frame(film[i].as_ref());
                    let tag = match announce[i].as_ref() {
                        Some((_, t)) => ready.then_some(*t),
                        None => ready.then(|| sessions[i].tables.reserve()).flatten(),
                    };
                    if let Some(tag) = tag {
                        if let Err(e) = encs[i].close(&mut cx) {
                            tracing::warn!(parent: &sessions[i].ctx, "closing the encoder: {e}");
                        }
                        leaving[i] = Some(Leave {
                            tag,
                            last_dts: 0,
                            closed_at: None,
                            ended: false,
                        });
                        // (its sound ends with its last picture, shown at `last_t + period`)
                        until.store(
                            (last_t[i] + sessions[i].plan.period()).max(1),
                            std::sync::atomic::Ordering::Relaxed,
                        );
                        reload_switch[i] = None;
                        exp_next[i] = None;
                        pause_next[i] = None;
                        to_remove.remove(0);
                        tb_telemetry::Wide::child_of(&sessions[i].ctx, "program.ending")
                            .with("at_ms", t / 27_000)
                            .emit();
                    }
                }
            }
        } else if membership_idle && let Some(jx) = joining.iter().position(|j| wake >= j.next_try)
        {
            let jn = &mut joining[jx];
            let (c, key) = (jn.session.carrier, jn.session.plan.id.statmux());
            let plan = jn.session.plan.clone();
            let params = tb_statmux::ProgramParams {
                min_bps: plan.min_bps,
                max_bps: plan.max_bps,
                weight: plan.weight,
            };
            // with the statmux: its overhead first (the pool shrinks), then its floor funded
            // by lowering the others first; it starts once the whole floor is granted
            let funded = match sm.as_mut() {
                None => true,
                Some(m) => {
                    if !jn.asked {
                        sm_plans.push(plan.clone());
                        let on: Vec<ProgramPlan> = sm_plans
                            .iter()
                            .filter(|p| {
                                sessions.iter().any(|s| s.plan.id == p.id && s.carrier == c)
                                    || p.id == plan.id
                            })
                            .cloned()
                            .collect();
                        let pcr_ms = m.pcr_ms;
                        let asked = match m.carriers.iter_mut().find(|x| x.id == c) {
                            Some(SmCarrier {
                                ctl: Some(ctl),
                                flex,
                                ..
                            }) => {
                                flex.overhead_ts = crate::config::video_overhead_ts(&on, pcr_ms);
                                flex.step(ctl, wake);
                                ctl.add_program(key, params)
                            }
                            _ => Err(tb_statmux::ConfigError::Key(key)),
                        };
                        match asked {
                            Ok(cmds) => {
                                jn.asked = true;
                                run_commands(cmds, c, m, &sessions, &mut encs, &mut cx);
                            }
                            Err(e) => {
                                tracing::warn!(
                                    parent: &jn.session.ctx,
                                    "statmux: the new program does not fit yet: {e}"
                                );
                                sm_plans.retain(|p| p.id != plan.id);
                                jn.next_try = wake + HZ;
                            }
                        }
                    }
                    m.ctl(c)
                        .and_then(|ctl| ctl.granted(key))
                        .is_some_and(|g| g >= plan.min_bps)
                }
            };
            let tables = jn.session.tables.clone();
            let number = plan.psip.number;
            // An H.264 program takes a picture slot (`crate::pictures`): its memory is there
            // at a later tick (the memory thread locks it; an offline run waits), and when
            // there is none the program waits and says so, as for a session's extent.
            let (pic, pic_ready) = if plan.codec == CodecPlan::Mpeg2 || !funded {
                (None, true)
            } else {
                match store.get(cx.eng, mem.as_mut(), plan.id.get(), offline) {
                    Got::Ready(p) => (Some(p), true),
                    Got::NotYet => (None, false),
                    Got::None(e) => {
                        tracing::warn!(
                            parent: &jn.session.ctx,
                            "the new program has no picture memory (tried again in a second): {e}"
                        );
                        jn.next_try = wake + HZ;
                        (None, false)
                    }
                }
            };
            if funded
                && pic_ready
                && tables.can_announce(number, None)
                && let Some(tag) = tables.reserve()
            {
                let cfg = session_config(&plan, 0, capacity_of(plan.format));
                let opening = Instant::now();
                let opened = open_encoder(
                    cx.eng,
                    &jn.session,
                    &plan,
                    &cfg,
                    h264.as_ref(),
                    pic,
                    offline,
                    None,
                );
                // (on the tick thread, between two ticks: what it took is said)
                tracing::debug!(
                    parent: &jn.session.ctx,
                    open_us = opening.elapsed().as_micros() as u64,
                    ok = opened.is_ok(),
                    "the new program's encoder opened"
                );
                match opened {
                    Ok(mut enc) => {
                        let mut mux = jn.mux.clone();
                        if let Some(m) = sm.as_mut() {
                            // The encoder starts at the rate the controller has for it, the
                            // mux at its grant (at least that), and the ticket is reported
                            // with the rate it is of: it is a lowering's only if the
                            // controller lowered the program to exactly that rate.
                            let (e, g) = m
                                .ctl(c)
                                .and_then(|ctl| ctl.rates(key))
                                .unwrap_or((plan.min_bps, plan.min_bps));
                            let set = enc.set_rate(&mut cx, e);
                            match (set, m.ctl_mut(c)) {
                                (Ok(tk), Some(ctl)) => ctl.ticket(key, e, tk),
                                (Err(er), ctl) => {
                                    tracing::warn!("statmux set_rate: {er}");
                                    if let Some(ctl) = ctl {
                                        ctl.refused(key);
                                    }
                                }
                                (Ok(_), None) => {}
                            }
                            mux.video.rate_bps = plan.ts_bps_for(g, m.pcr_ms);
                        }
                        let j = joining.remove(jx);
                        adds.push((j.session, enc, pic, mux, tag));
                    }
                    Err(e) => {
                        tables.release(tag);
                        if pic.is_some() {
                            store.give(plan.id.get(), wake);
                        }
                        if let Some(m) = mem.as_mut() {
                            m.want();
                        }
                        tracing::warn!(
                            parent: &jn.session.ctx,
                            "the new program's session was refused (tried again in a second): {e}"
                        );
                        jn.next_try = wake + HZ;
                    }
                }
            }
        }
        marks.push(("joins", Instant::now()));
        // A reload that changed a program's stream (SPEC §13.4): a switch to its new plan at
        // its rung (the last of a shorter ladder), in the input's frame, when no switch of
        // any program is in progress (the arenas keep room for one more session of each
        // format, `runtime::start_video`), one program at a time.
        if step.is_none() {
            let idle = closing.is_empty()
                && resume.iter().all(Option::is_none)
                && pmt_pending.iter().all(Option::is_none);
            for i in 0..sessions.len() {
                let Some(from) = reload_switch[i] else {
                    continue;
                };
                if leaving[i].is_some() || announce[i].is_some() {
                    continue;
                }
                // (a new PMT video entry goes with the MGT and CVCT that describe it: the
                // switch waits, however long, until they can be built; it never goes without)
                let tables_ready = {
                    let s = &sessions[i];
                    let r = s.plan.rung.get().min(s.ladder.len().saturating_sub(1));
                    let want = s.ladder.get(r).map(|p| &p.psip);
                    want.is_none_or(|w| {
                        w.video == on_air_video[i] || s.tables.can_switch(w.number, &w.video, None)
                    })
                };
                // (and not while its old passthrough may still send: its new encoder follows
                // the passthrough it will have)
                if wake < from
                    || !idle
                    || !tables_ready
                    || t < settled[i]
                    || !matches!(pass_state[i], PassState::Off)
                    || sessions[i].pass_next.is_some()
                    || !film_at_frame(film[i].as_ref())
                {
                    continue;
                }
                // A program the reload makes H.264 takes a picture slot first
                // (`crate::pictures`): its memory is there at a later tick, and when there
                // is none the switch waits a second and says so.
                {
                    let s = &sessions[i];
                    let r = s.plan.rung.get().min(s.ladder.len().saturating_sub(1));
                    let h264_next = s.ladder.get(r).is_some_and(|p| p.codec != CodecPlan::Mpeg2);
                    if h264_next && pics[i].is_none() {
                        match store.get(cx.eng, mem.as_mut(), s.plan.id.get(), offline) {
                            Got::Ready(p) => pics[i] = Some(p),
                            Got::NotYet => continue,
                            Got::None(e) => {
                                tracing::warn!(
                                    parent: &s.ctx,
                                    "the switch to H.264 has no picture memory (tried again \
                                     in a second): {e}"
                                );
                                reload_switch[i] = Some(wake + HZ);
                                continue;
                            }
                        }
                    }
                }
                reload_switch[i] = None;
                let s = &mut sessions[i];
                let r = s.plan.rung.get().min(s.ladder.len().saturating_sub(1));
                let Some(want) = s.ladder.get(r).map(|p| p.with_source(src_shape[i])) else {
                    continue;
                };
                // (a new PMT video entry comes with a new stream: its first access unit
                // carries it)
                if same_stream(&want, &s.plan) && want.psip.video == on_air_video[i] {
                    s.plan = want;
                    s.plan.rung.set(r);
                    s.rung_gauge.set(r as u64);
                    continue;
                }
                step = Some((i, want, r, "reload"));
                break;
            }
        }
        marks.push(("switches", Instant::now()));
        // What the reloads taken so far have still to do (`reload::HubProgress`): a reload of
        // several steps makes its next step once this is nothing.
        if let Some(pr) = &progress {
            let pending = reload_switch.iter().flatten().count()
                + joining.len()
                + to_remove.len()
                + adds.len()
                + drops.len()
                + closing.len()
                + leaving.iter().flatten().count()
                + announce.iter().flatten().count()
                + resume.iter().flatten().count()
                + pmt_pending.iter().flatten().count()
                + sessions.iter().filter(|s| s.pass_next.is_some()).count()
                + usize::from(step.is_some());
            pr.pending
                .store(pending, std::sync::atomic::Ordering::Relaxed);
        }
        // the experiment's `switch_every_s` (GUIDE §13): a new session of the format the program is
        // on, when it is not switching already (else at the next tick).
        if step.is_none() {
            for i in 0..sessions.len() {
                let busy = resume[i].is_some()
                    || pmt_pending[i].is_some()
                    || leaving[i].is_some()
                    || announce[i].is_some()
                    || !matches!(pass_state[i], PassState::Off)
                    || closing.iter().any(|(o, _)| *o == i)
                    || !film_at_frame(film[i].as_ref());
                if let Some(due) = exp_next[i]
                    && wake >= due
                    && !busy
                {
                    let every = sessions[i]
                        .exp
                        .as_ref()
                        .and_then(|e| e.switch_every)
                        .unwrap_or(HZ);
                    exp_next[i] = Some(wake + every);
                    let s = &sessions[i];
                    step = Some((i, s.plan.clone(), s.plan.rung.get(), "experiment"));
                    break;
                }
            }
        }
        marks.push(("progress", Instant::now()));
        // The frame of a program that follows its live input's raster or display aspect (SPEC
        // §9.4.3): when the input's pictures have called for another format for half a second
        // (another legal raster, none any more, or the other display aspect), a switch to a
        // session of it, as a step is made, at the same rung.
        if step.is_none() {
            for i in 0..sessions.len() {
                let s = &sessions[i];
                let Some(base) = s.ladder.get(s.plan.rung.get()) else {
                    continue;
                };
                if !s.plan.follows_input() || src_shape[i].is_none() {
                    continue;
                }
                let want = base.with_source(src_shape[i]);
                let busy = resume[i].is_some()
                    || pmt_pending[i].is_some()
                    || leaving[i].is_some()
                    || announce[i].is_some()
                    || !matches!(pass_state[i], PassState::Off)
                    || closing.iter().any(|(o, _)| *o == i)
                    || !film_at_frame(film[i].as_ref());
                if want.format == s.plan.format || raster_refused[i] == Some(want.format) {
                    raster_want[i] = None;
                    continue;
                }
                match raster_want[i] {
                    Some((f, since)) if f == want.format => {
                        if wake >= since + HZ / 2 && !busy {
                            raster_want[i] = None;
                            step = Some((i, want, s.plan.rung.get(), "raster"));
                            break;
                        }
                    }
                    _ => raster_want[i] = Some((want.format, wake)),
                }
            }
        }
        // A step that changes the PMT's video entry starts its stream only when the MGT and
        // CVCT of the new entry can be built: its PMT goes with them (SPEC §7.8). Else it
        // waits (a reload's is tried again at the next tick).
        // (it holds the carrier's table slot from here to the switch: no other table change
        // of the carrier goes between, `on_air`)
        let mut step_tag: Option<(u64, Arc<crate::on_air::CarrierTables>)> = None;
        let step = match step {
            Some((i, p, x, why)) if p.psip.video != on_air_video[i] => {
                let tables = sessions[i].tables.clone();
                match tables.reserve() {
                    Some(tag) if tables.can_switch(p.psip.number, &p.psip.video, Some(tag)) => {
                        step_tag = Some((tag, tables));
                        Some((i, p, x, why))
                    }
                    other => {
                        if let Some(tag) = other {
                            tables.release(tag);
                        }
                        if why == "reload" {
                            reload_switch[i] = Some(wake);
                        }
                        None
                    }
                }
            }
            s => s,
        };
        if let (Some((i, new_plan, to, why)), Some(setup)) = (step, overload.as_ref()) {
            // (the grid the program's pictures are on: its own origin and tick count)
            let p0 = sessions[i].p0;
            let k = t.saturating_sub(p0) / tick;
            'step: {
                // a step of the governor goes to the new rung in the input's frame
                let new_plan = if why == "down" || why == "up" {
                    new_plan.with_source(src_shape[i])
                } else {
                    new_plan
                };
                // A raster the card has no room for now (SPEC §13.4) must not hold a step or
                // a reload up when the rung's own raster has: that one then, and the raster
                // is not tried again until the input's shape changes (SPEC §9.4.3).
                let new_plan = match sessions[i].ladder.get(to) {
                    Some(own)
                        if why != "raster"
                            && new_plan.codec == CodecPlan::Mpeg2
                            && own.format != new_plan.format
                            && own.format.class() == new_plan.format.class()
                            && !cx.eng.enc().has_room(&session_config(&new_plan, 0, 1))
                            && cx.eng.enc().has_room(&session_config(own, 0, 1)) =>
                    {
                        raster_refused[i] = Some(new_plan.format);
                        // (in the display aspect the step was going to)
                        match own.format.shaped(new_plan.format.aspect()) {
                            Some(f) if f != own.format => own.at(f),
                            _ => own.clone(),
                        }
                    }
                    _ => new_plan,
                };
                // the new encoder first: if it cannot be opened, nothing changes
                let cfg = session_config(&new_plan, phases[i], capacity_of(new_plan.format));
                let down = why == "down";
                let step_ev = tb_telemetry::Wide::child_of(&sessions[i].ctx, "video.step")
                    .with("direction", why)
                    .with("from", sessions[i].plan.format.name())
                    .with("to", new_plan.format.name())
                    .with("rung", to);
                step_ev.level(if down {
                    tracing::Level::WARN
                } else {
                    tracing::Level::INFO
                });
                let params_of = |p: &ProgramPlan| tb_statmux::ProgramParams {
                    min_bps: p.min_bps,
                    max_bps: p.max_bps,
                    weight: p.weight,
                };
                // Where the old stream ends: its last DTS at most the time of the last frame
                // it was given, less its reordering (SPEC §12.1).
                let per = period(new_plan.format);
                let ev = (per / tick).max(1);
                let old = &sessions[i].plan;
                let lt = last_t[i];
                let old_last_dts = lt.saturating_sub(u64::from(encs[i].reorder()) * old.period());
                // The rate the new stream starts at (an H.264 encoder opens at it): what the
                // program had, within the new limits (`Controller::restart`), given back if
                // the new encoder cannot be opened. Under a lower ceiling the mux keeps the
                // rate it has until the old stream's last DTS, when its last access unit
                // that needs it has left the mux (what follows of it is the fill's repeats),
                // and the difference is the pool's only then (SPEC §8.5).
                let (index, carrier) = (sessions[i].plan.id.statmux(), sessions[i].carrier);
                let es = match sm.as_mut().and_then(|m| m.ctl_mut(carrier)) {
                    Some(ctl) => match ctl.restart(index, params_of(&new_plan), old_last_dts) {
                        Ok(r) => r,
                        // Refused (the new floor does not fit the pool, or the smaller
                        // one on its way): the controller keeps the program as it was, its
                        // limits and its rates, and a stream of the new format would be
                        // outside them. The step is not made, as when the new session
                        // cannot be opened. (Until 2026-12-02 the new stream started at its
                        // floor, and the controller went on commanding the old limits.)
                        Err(e) => {
                            step_ev.error(format!("the statmux refused the new stream: {e}"));
                            if why == "raster" {
                                raster_refused[i] = Some(new_plan.format);
                            }
                            if why == "reload" {
                                reload_switch[i] = Some(wake + HZ);
                            }
                            if why == "up"
                                && let Some(g) = gov.as_mut()
                            {
                                g.refused(wake);
                            }
                            step_ev.emit();
                            break 'step;
                        }
                    },
                    None => new_plan.max_bps,
                };
                // H.264: the new stream starts right after the old one, with a buffer filled
                // for the time it has; its last random access point was its last IDR picture
                let splice = match (old.codec, new_plan.codec) {
                    (CodecPlan::H264 { .. }, CodecPlan::H264 { .. }) => {
                        let rap = encs[i].last_key_pts().map_or(0, |p| {
                            (p.max(0) as u64 * 300).saturating_sub(
                                u64::from(encs[i].reorder()) * old.longest_picture(),
                            )
                        });
                        let earliest = p0 + (k + 1).div_ceil(ev) * ev * tick;
                        Some(h264_start(
                            &new_plan,
                            es,
                            setup.pcr_ms,
                            (
                                old_last_dts,
                                lt + old.longest_picture(),
                                rap,
                                old.buffer_delay(),
                            ),
                            (earliest, p0, ev * tick),
                            sessions[i].exp.as_ref(),
                        ))
                    }
                    _ => None,
                };
                // (a program a reload makes H.264 has its picture slot by now, taken where
                // the switch was decided; one that is H.264 keeps its slot through every
                // format: a slot holds the largest picture)
                // A session the program must have (a step down, a reload's switch) is opened
                // whenever it can be placed; a step up, a raster followed or the experiment's
                // switch only when that leaves the spare extents (SPEC §13.4).
                let must = why == "down" || why == "reload";
                let room = new_plan.codec != CodecPlan::Mpeg2
                    || mem.as_mut().is_none_or(|m| m.may_open(cx.eng, &cfg, must));
                let opened = if room {
                    open_encoder(
                        cx.eng,
                        &sessions[i],
                        &new_plan,
                        &cfg,
                        h264.as_ref(),
                        pics[i],
                        offline,
                        splice.map(|(_, st)| st),
                    )
                } else {
                    Err(
                        "no room on the card for the new session now: an extent was asked for"
                            .to_owned(),
                    )
                };
                if opened.is_err()
                    && let Some(m) = mem.as_mut()
                {
                    m.want();
                }
                // (a switch to H.264 that was not carried out: the program is MPEG-2 still,
                // and its slot goes back)
                if opened.is_err()
                    && sessions[i].plan.codec == CodecPlan::Mpeg2
                    && new_plan.codec != CodecPlan::Mpeg2
                    && pics[i].take().is_some()
                {
                    store.give(sessions[i].plan.id.get(), wake);
                }
                match opened {
                    Err(e) if !room => {
                        // (no room on the card now: an extent was asked for, and the step is
                        // decided again once it is there, as designed; a step that waits, not
                        // an error: until 2026-12-08 it was logged as one, at every start)
                        step_ev
                            .outcome("waits")
                            .set("reason", e)
                            .level(tracing::Level::INFO);
                        if why == "reload" {
                            reload_switch[i] = Some(wake + HZ);
                        }
                        if why == "up"
                            && let Some(g) = gov.as_mut()
                        {
                            g.refused(wake);
                        }
                        let old_params = params_of(&sessions[i].plan);
                        if let Some(Ok(r)) = sm
                            .as_mut()
                            .and_then(|m| m.ctl_mut(carrier))
                            .map(|ctl| ctl.restart(index, old_params, old_last_dts))
                            && let Err(e) = encs[i].set_rate(&mut cx, r)
                        {
                            tracing::warn!("step deferred: set_rate: {e}");
                        }
                    }
                    Err(e) => {
                        step_ev.error(format!("the new session was refused: {e}"));
                        if why == "raster" && room {
                            // (the frame on air stays, the picture fitted into it; not
                            // tried again until the input's shape changes. Without room on
                            // the card it is tried again when the input has called for it
                            // for another half second: an extent was asked for.)
                            raster_refused[i] = Some(new_plan.format);
                        }
                        if why == "reload" {
                            // (the arenas had no room now: tried again in a second)
                            reload_switch[i] = Some(wake + HZ);
                        }
                        if why == "up"
                            && let Some(g) = gov.as_mut()
                        {
                            // (decided again while the extent asked for is there)
                            g.refused(wake);
                        }
                        // (the mux kept the rate the program had, so this is that rate:
                        // nothing is lowered)
                        let old_params = params_of(&sessions[i].plan);
                        if let Some(Ok(r)) = sm
                            .as_mut()
                            .and_then(|m| m.ctl_mut(carrier))
                            .map(|ctl| ctl.restart(index, old_params, old_last_dts))
                            && let Err(e) = encs[i].set_rate(&mut cx, r)
                        {
                            tracing::warn!("step refused: set_rate: {e}");
                        }
                    }
                    Ok(new_enc) => {
                        let s = &mut sessions[i];
                        enc_last[i] = [0; 7];
                        // MPEG-2 to MPEG-2 (SPEC §12.1): the old session goes on with repeats to
                        // the frame before the new one's first (below); not with the experiment's
                        // `switch_fill = "none"` or `switch_overlap_ms`
                        let overlap = s.exp.as_ref().and_then(|e| e.overlap).filter(|_| {
                            s.plan.codec == CodecPlan::Mpeg2 && new_plan.codec == CodecPlan::Mpeg2
                        });
                        // A codec change (SPEC §13.4) is filled too, from either codec (the old
                        // H.264 encoder codes its last picture again): the new stream starts
                        // once the old has ended, its PMT switch with it.
                        let codec_change = s.plan.codec.codec() != new_plan.codec.codec();
                        let fills = s.exp.as_ref().is_none_or(|e| e.fill_repeats)
                            && overlap.is_none()
                            && ((s.plan.codec == CodecPlan::Mpeg2
                                && new_plan.codec == CodecPlan::Mpeg2)
                                || codec_change);
                        let (old_period, old_every) = (s.plan.period(), every[i]);
                        let mut old = std::mem::replace(&mut encs[i], new_enc);
                        if !fills && let Err(e) = old.close(&mut cx) {
                            tracing::warn!("closing the old session: {e}");
                        }
                        // The fill's pictures are repeats: the old session holds from here
                        // (`ProgramEncoder::hold`: each picture it codes from now on, those of
                        // frames it was given and has not coded yet among them, a copy of
                        // its last reference, a few hundred bytes). Its last frame submitted
                        // again is not one: after a B picture it is a P picture against the
                        // anchor before, at the encoder's cap as large as any (on the plant:
                        // 67 kB at 8 Mbit/s after the 704-to-720 raster switch of a DVD input,
                        // 14 pictures of the new stream dropped as late behind them; offline:
                        // 10 at a 1080i ceiling switch, `tests/reload.rs`).
                        if fills && s.plan.codec == CodecPlan::Mpeg2 {
                            old.hold(&mut cx, true);
                        }
                        closing.push((i, old));
                        // (an H.264 encoder opened at its starting rate)
                        if splice.is_none()
                            && es != new_plan.max_bps
                            && let Err(e) = encs[i].set_rate(&mut cx, es)
                        {
                            tracing::warn!("step: set_rate: {e}");
                        }
                        let d_new = new_plan.buffer_delay();
                        let mut r = new_plan.mux_reconfig(new_plan.ts_bps_for(es, setup.pcr_ms));
                        // MPEG-2: nothing of the new stream in the decoder's buffer before the
                        // old stream has left it (the fill keeps the PID from running dry);
                        // H.264: the new stream's first access unit enters SPLICE_MARGIN before
                        // the old stream's last DTS, so the PID does not run dry at the splice
                        // (the two share the buffer for that long, `SPLICE_MARGIN`);
                        // the experiment's `switch_overlap_ms`: N ms before it, MPEG-2, no fill
                        // (the mux counts it from the old stream's last DTS as sent)
                        let nb = match (splice.is_some(), overlap) {
                            (true, _) if s.exp.as_ref().is_none_or(|e| e.dry_guard()) => {
                                // (and a picture more: `old_last_dts` is a bound from the
                                // last picture given, x264's last DTS may be one earlier)
                                old_last_dts.saturating_sub(SPLICE_MARGIN + old_period)
                            }
                            (true, _) => old_last_dts,
                            (false, Some(n)) => {
                                r.before_last = Some(n);
                                old_last_dts.saturating_sub(n)
                            }
                            (false, None) => old_last_dts,
                        };
                        r.not_before = Some(Stc(s.stc0 + nb));
                        let was = s.plan.mux_video(0);
                        exp_reconfig(s.exp.as_ref(), &mut r, Some((was.rx_bps, was.buffer_delay)));
                        reconfig[i] = Some(r);
                        resume[i] = Some(match splice {
                            Some((e, _)) => {
                                let first = e.first_pts.0.max(0) as u64;
                                step_ev
                                    .set(
                                        "gap_ms",
                                        first.saturating_sub(lt + per.min(e.first_pts.0 as u64))
                                            / 27_000,
                                    )
                                    .set("start_delay_ms", e.start_delay.0 / 27_000)
                                    .set(
                                        "rap_interval_ms",
                                        e.rap_interval.map_or(0, |r| r.0 / 27_000),
                                    );
                                if e.rap_late {
                                    s.encoder.rap_late.inc();
                                    step_ev.set("rap_late", true);
                                }
                                (first.saturating_sub(p0).div_ceil(tick).max(k + 1)).div_ceil(ev)
                                    * ev
                            }
                            // The new stream's first byte enters no earlier than the old
                            // stream's last DTS (`not_before`: the two never share the
                            // decoder's buffer, H.222.0 Annex K.3.3) and its rate control
                            // counts on its whole buffer delay D for its first picture: so
                            // that picture is the first on the grid presented D and its own
                            // PTS − DTS (a frame period for MPEG-2, measured; x264's
                            // reordering) after that bound. Until 2026-12-01 it was the tick
                            // now and D and three frame periods: 67 to 100 ms more of the old
                            // stream's last picture, held (a scheduled switch of a 4 Mbit/s
                            // 480i program froze 567 to 634 ms offline, 601 to 634 ms on the
                            // plant).
                            None if overlap.is_none() => {
                                let lag = match new_plan.codec {
                                    CodecPlan::Mpeg2 => per,
                                    CodecPlan::H264 { .. } => u64::from(encs[i].reorder()) * per,
                                };
                                let first = (old_last_dts + d_new + lag).saturating_sub(p0);
                                first.div_ceil(tick).div_ceil(ev).max((k + 1).div_ceil(ev)) * ev
                            }
                            // `switch_overlap_ms` (GUIDE §13): the first picture on the grid
                            // whose DTS − D is at most N before the old stream's last DTS, so
                            // the mux enters it exactly then (`VideoReconfig::before_last`).
                            // The old stream's last DTS is a frame period before the last
                            // frame given (two B pictures: the last decoded is shown at its
                            // DTS), the new stream's first DTS one before its first picture
                            // (measured: until 2026-12-01 three periods were counted here and
                            // the time rounded up, so N = 0 entered 108 ms after the last
                            // DTS). An N larger than the time to the next tick allows enters
                            // as soon as the new stream may.
                            None => {
                                let n = overlap.unwrap_or(0);
                                let latest = (lt + d_new + per).saturating_sub(old_period + n);
                                let at = latest.saturating_sub(p0) / tick / ev * ev;
                                at.max((k + 1).div_ceil(ev) * ev)
                            }
                        });
                        let t_new = p0 + resume[i].unwrap_or(k + 1) * tick;
                        // (a reload's next switch of the program waits until this stream has
                        // been on air for half a second: its fill and its first access units
                        // have left the mux long before)
                        settled[i] = t_new + HZ / 2;
                        // The fill's last repeat (DTS = PTS) is decoded before the new
                        // stream's first picture, whose DTS is a frame period of the new format
                        // before t_new: from a shorter period to a longer one (720p to 480i) one
                        // old period is not enough, and the new stream's first access unit,
                        // with the mux's new parameters, was refused as out of order.
                        // (an H.264 stream's first access unit is decoded its reordering
                        // before its first picture is shown)
                        let new_reorder = match new_plan.codec {
                            CodecPlan::H264 { .. } => u64::from(encs[i].reorder()) * per,
                            CodecPlan::Mpeg2 => 0,
                        };
                        let until = t_new.saturating_sub(old_period.max(per) + new_reorder);
                        if fills {
                            fill[i] = Some(Fill {
                                until,
                                every: old_every,
                                period: old_period,
                                film: film[i].as_ref().map(FilmTrack::fill),
                            });
                            fill_tail[i] = Some(Vec::new());
                            step_ev.set("fill_until_ms", until / 27_000);
                        }
                        if s.exp.as_ref().is_some_and(|e| e.continue_timecode) {
                            encs[i].set_time_code_start(&mut cx, (t_new - p0) / per);
                        }
                        every[i] = ev;
                        chans[i] = channel(new_plan.format);
                        // (the new session's pictures go on the program's grid where it starts)
                        film[i] = new_plan
                            .film
                            .then(|| FilmTrack::new(new_plan.format, p0, t_new));
                        let (w, h) = new_plan.format.size();
                        let (fn_, fd) = new_plan.format.fps();
                        s.provider.reformat(
                            w,
                            h,
                            crate::source::Cadence {
                                p0,
                                period: HZ * u64::from(fd) / u64::from(fn_),
                                gop: new_plan.format.gop(),
                                phase: phases[i],
                                delay: timing.delay,
                                units: if new_plan.format.interlaced() { 2 } else { 1 },
                            },
                        );
                        step_ev.set("start_bps", es);
                        // the PMT's video entry changes with the new stream (SPEC §7.8)
                        if new_plan.psip.video != on_air_video[i] {
                            on_air_video[i] = new_plan.psip.video.clone();
                            pmt_pending[i] = Some(new_plan.psip.clone());
                            pmt_tag[i] = step_tag.take().map(|(tag, _)| tag);
                            step_ev.set("pmt_video", true);
                        }
                        s.captions.reformat(new_plan.format);
                        s.plan = new_plan;
                        s.plan.rung.set(to);
                        s.rung_gauge.set(to as u64);
                        s.show_format();
                        s.switches.inc();
                        if let Some(g) = gov.as_mut() {
                            g.reset(s.plan.id);
                        }
                    }
                }
                step_ev.emit();
            }
        }
        // (a slot taken for a step not made goes back)
        if let Some((tag, tables)) = step_tag.take() {
            tables.release(tag);
        }
        k += 1;
    }
}

#[cfg(test)]
mod owed_tests {
    use super::RatesOwed;
    use crate::ids::ProgramId;

    /// A mux rate the carrier's queue had no room for is not lost (`run_commands` logged
    /// and dropped it until 2026-12-02, and the controller counted a rate the mux did not
    /// have until the program's next command): it is owed, given again until it is taken,
    /// and replaced by a newer one of the program.
    #[test]
    fn a_rate_the_queue_had_no_room_for_is_given_again() {
        let (a, b) = (ProgramId::new(1), ProgramId::new(2));
        let mut owed = RatesOwed::default();
        assert!(owed.give(a, 5_000_000, |_| true));
        assert!(!owed.owes(a));
        // the queue is full
        assert!(!owed.give(a, 6_000_000, |_| false));
        assert!(!owed.give(b, 3_000_000, |_| false));
        assert!(owed.owes(a) && owed.owes(b));
        // still full at the next pass: both stay owed, in order
        let mut tried = Vec::new();
        owed.again(|id, ts| {
            tried.push((id, ts));
            Some(false)
        });
        assert_eq!(tried, [(a, 6_000_000), (b, 3_000_000)]);
        assert!(owed.owes(a) && owed.owes(b));
        // a newer rate of program 1 replaces the one owed, and is owed itself
        assert!(!owed.give(a, 7_000_000, |_| false));
        // room again: each is given once, the newest of each; nothing is owed after
        let mut given = Vec::new();
        owed.again(|id, ts| {
            given.push((id, ts));
            Some(true)
        });
        assert_eq!(given, [(b, 3_000_000), (a, 7_000_000)]);
        assert!(!owed.owes(a) && !owed.owes(b));
        // a rate given at once forgets an older one owed; a program that is gone is owed
        // nothing
        assert!(!owed.give(a, 8_000_000, |_| false));
        assert!(owed.give(a, 9_000_000, |_| true));
        assert!(!owed.owes(a));
        assert!(!owed.give(b, 1_000_000, |_| false));
        owed.again(|_, _| None);
        assert!(!owed.owes(b));
    }
}

#[cfg(test)]
mod flex_tests {
    use super::*;
    use crate::audio::{CarrierFlex, FlexTrack};
    use std::sync::Arc;
    use std::sync::atomic::Ordering::Relaxed;

    const STEREO: u64 = 235_000;
    const FIVE_ONE: u64 = 423_000;

    fn setup(max_bps: u64) -> (FlexState, tb_statmux::Controller) {
        let flex = Arc::new(CarrierFlex::new(vec![FlexTrack::new(
            crate::ids::TrackId {
                program: crate::ids::ProgramId::new(1),
                pid: tb_ts::Pid::new(0x34).unwrap(),
            },
            FIVE_ONE,
            STEREO,
        )]));
        let mut f = FlexState {
            flex,
            base_ts: 30_000_000,
            overhead_ts: 0,
            down_since: std::collections::BTreeMap::new(),
            requested: 0,
        };
        f.requested = pool_es(f.pool_ts(&f.flex.tracks(), [STEREO].into_iter()), 0);
        let cfg = tb_statmux::Config {
            pool_bps: f.requested,
            alpha: 0.85,
            max_step: 0.15,
            hysteresis: 0.03,
            smoothing: 0.3,
            delay: HZ / 2,
        };
        let p = tb_statmux::ProgramParams {
            min_bps: 2_000_000,
            max_bps,
            weight: 1.0,
        };
        let keys = [1, 2].map(|k| (tb_statmux::ProgramKey(k), p));
        let (ctl, _) = tb_statmux::Controller::new(cfg, &keys).unwrap();
        (f, ctl)
    }

    /// Video uses all of the pool: a wider mode waits until the controller has made room.
    #[test]
    fn a_wider_mode_waits_for_the_room() {
        let (mut f, mut ctl) = setup(50_000_000);
        let flex = f.flex.clone();
        let t = flex.tracks()[0].clone();
        let before = ctl.pool();
        t.want_ts.store(FIVE_ONE, Relaxed);
        f.step(&mut ctl, 0);
        assert_eq!(
            t.granted_ts.load(Relaxed),
            STEREO,
            "not before the mux is lowered"
        );
        assert_eq!(ctl.pool(), before);
        assert_eq!(
            f.requested,
            pool_es(30_000_000, 0),
            "the pool asked for leaves the track its ceiling"
        );
    }

    /// Video leaves room: granted in the same pass; and a narrower mode gives the rate back
    /// only after FLEX_RELEASE, growing the pool.
    #[test]
    fn room_is_granted_at_once_and_given_back_later() {
        let (mut f, mut ctl) = setup(5_000_000);
        let flex = f.flex.clone();
        let t = flex.tracks()[0].clone();
        t.want_ts.store(FIVE_ONE, Relaxed);
        f.step(&mut ctl, 0);
        assert_eq!(t.granted_ts.load(Relaxed), FIVE_ONE);
        let small = ctl.pool();
        t.want_ts.store(STEREO, Relaxed);
        f.step(&mut ctl, HZ / 2);
        assert_eq!(
            t.granted_ts.load(Relaxed),
            FIVE_ONE,
            "held while its frames drain"
        );
        f.step(&mut ctl, HZ / 2 + FLEX_RELEASE);
        assert_eq!(t.granted_ts.load(Relaxed), STEREO);
        assert!(ctl.pool() > small);
    }

    /// Tracks a reload adds and takes off again and again: the list holds those on air and
    /// those still giving their rate back, never more, and the pool asked for is the same
    /// once each has given its rate back. A track taken off at start (its ceiling counted
    /// at start) leaves the pool as it was too.
    #[test]
    fn tracks_added_and_taken_off_do_not_accumulate() {
        let (mut f, mut ctl) = setup(5_000_000);
        let flex = f.flex.clone();
        let mut now = 0;
        f.step(&mut ctl, now);
        let at_start = f.requested;
        for k in 0..50u16 {
            let id = crate::ids::TrackId {
                program: crate::ids::ProgramId::new(2),
                pid: tb_ts::Pid::new(0x44 + (k % 3)).unwrap(),
            };
            // added: its rate from video, granted once the controller has made room
            let t = flex.place(id);
            t.want_ts.store(STEREO, Relaxed);
            for _ in 0..4 {
                now += HZ / 2;
                f.step(&mut ctl, now);
            }
            assert_eq!(t.granted_ts.load(Relaxed), STEREO, "round {k}");
            assert!(f.requested < at_start, "round {k}");
            // taken off: it wants nothing; its rate goes back after FLEX_RELEASE
            t.want_ts.store(0, Relaxed);
            t.leave();
            for _ in 0..4 {
                now += HZ / 2;
                f.step(&mut ctl, now);
            }
            assert_eq!(flex.tracks().len(), 1, "round {k}: {:?}", flex.tracks());
            assert_eq!(f.requested, at_start, "round {k}");
            assert!(f.down_since.is_empty(), "round {k}");
        }
        // the track of the start taken off: forgotten, its ceiling kept in the base
        let t = flex.tracks()[0].clone();
        t.want_ts.store(0, Relaxed);
        t.leave();
        for _ in 0..4 {
            now += HZ / 2;
            f.step(&mut ctl, now);
        }
        assert!(flex.tracks().is_empty());
        assert_eq!(f.base_ts, 30_000_000 + FIVE_ONE);
        assert_eq!(f.requested, pool_es(30_000_000 + FIVE_ONE, 0));
        // a track placed again while it still gives its rate back is not forgotten
        let id = crate::ids::TrackId {
            program: crate::ids::ProgramId::new(3),
            pid: tb_ts::Pid::new(0x54).unwrap(),
        };
        let t = flex.place(id);
        t.want_ts.store(STEREO, Relaxed);
        for _ in 0..4 {
            now += HZ / 2;
            f.step(&mut ctl, now);
        }
        t.want_ts.store(0, Relaxed);
        t.leave();
        let again = flex.place(id);
        assert!(Arc::ptr_eq(&t, &again));
        again.want_ts.store(STEREO, Relaxed);
        for _ in 0..4 {
            now += HZ / 2;
            f.step(&mut ctl, now);
        }
        assert_eq!(flex.tracks().len(), 1);
        assert_eq!(again.granted_ts.load(Relaxed), STEREO);
    }
}

#[cfg(test)]
mod film_tests {
    use super::{FilmFill, FilmTrack, film_cfg};
    use crate::config::Format;

    /// Film mode asks for pictures longer than a frame period only where the sequence may
    /// carry repeat_first_field (H.262 Table 8-7): not at 1080p29.97.
    #[test]
    fn long_pictures_only_where_the_sequence_may_repeat_a_field() {
        assert!(film_cfg(Format::F1080i).three);
        assert!(film_cfg(Format::F480i).three);
        assert!(film_cfg(Format::F720p).three);
        assert!(!film_cfg(Format::F1080p).three);
    }

    /// What one session of a program shows: its pictures' (presentation time, units, first
    /// field top), the fill of a session that ends counted with it.
    type Shown = Vec<(i64, u8, bool)>;

    /// A switch of a film-mode program.
    #[derive(Clone, Copy, Debug)]
    enum Switch {
        /// A step to a new session in this format (the same format, a step down or up,
        /// another raster): with the MPEG-2 switch fill, or (H.264) at a frame boundary of
        /// the pictures with nothing between.
        Step(Format),
        /// Into passthrough: the session (MPEG-2: with its fill) ends; the passed stream's
        /// pictures are not ours, and the track goes on unseen.
        IntoPass,
        /// Out of passthrough: a new session after a gap of frame periods the track was not
        /// given.
        OutOfPass,
    }

    /// The program's grid starts here.
    const P0: u64 = 27_000_000 * 7 + 12_345;

    /// A frame period of `f`, 27 MHz.
    fn period(f: Format) -> u64 {
        let (n, d) = f.fps();
        27_000_000 * u64::from(d) / u64::from(n)
    }

    /// The unit of a 23.976 Hz film source shown at unit `u` of `format`'s grid: the newest
    /// film frame due (3:2 pulldown on 59.94 Hz fields or frames).
    fn film_key(format: Format, u: u64) -> tb_timeline::film::Unit<()> {
        let upf: u128 = if format.interlaced() { 2 } else { 1 };
        let (n, d) = format.fps();
        let idx = (u128::from(u) * u128::from(d) * 24_000) / (u128::from(n) * upf * 1001);
        tb_timeline::film::Unit {
            key: tb_timeline::film::Key::Instant {
                src: 0,
                idx: idx as i64,
            },
            data: (),
        }
    }

    /// The unit of `format`'s grid a presentation time is at, checked to be on the grid.
    fn unit_of(format: Format, pts: i64, what: &str) -> u64 {
        let (n, d) = format.fps();
        let upf = if format.interlaced() { 2.0 } else { 1.0 };
        let u = ((pts - (P0 / 300) as i64) as f64 * f64::from(n) * upf / (90_000.0 * f64::from(d)))
            .round() as u64;
        assert_eq!(super::film_pts90(format, P0, u), pts, "{what}: on the grid");
        u
    }

    /// Drives one program as the hub does (frame periods of 59.94 Hz, each session's at its
    /// own period; the switches due from the given frame periods; MPEG-2 or H.264) and returns
    /// what each session showed.
    fn drive(start: Format, mpeg2: bool, switches: &[(u64, Switch)], ticks: u64) -> Vec<Shown> {
        let tick = 450_450; // the shortest period of every format here
        let ev = |f: Format| period(f) / tick;
        let mut format = start;
        let mut track = FilmTrack::<()>::new(format, P0, P0);
        let mut out: Vec<Shown> = vec![Vec::new()];
        let mut passing = false;
        let mut resume: Option<u64> = None;
        // the fill: its state, until, every, period, the session it belongs to
        let mut fill: Option<(FilmFill, u64, u64, u64, usize)> = None;
        let mut pending: Vec<(u64, Switch)> = switches.to_vec();
        for k in 0..ticks {
            let t = P0 + k * tick;
            if let Some((ff, until, every, per, n)) = fill.as_mut()
                && k.is_multiple_of(*every)
            {
                if t <= *until {
                    let (sh, pts) = ff.next(P0, t, (*until - t) / *per + 1);
                    out[*n].push((pts, sh.units, sh.top_first));
                }
                if t + *per > *until {
                    fill = None;
                }
            }
            if resume.is_some_and(|r| k < r) {
                continue;
            }
            resume = None;
            if !k.is_multiple_of(ev(format)) {
                continue;
            }
            track.align(t);
            let upf = if format.interlaced() { 2 } else { 1 };
            let first = super::film_unit(format, P0, t);
            if let Some((pic, pts)) = track.frame((first..first + upf).map(|u| film_key(format, u)))
                && !passing
                && let Some(s) = out.last_mut()
            {
                s.push((pts, pic.units, pic.top_first));
            }
            // a switch due (a step without a fill waits for a frame boundary)
            let Some(pos) = pending.iter().position(|(at, sw)| {
                *at <= k
                    && (mpeg2
                        || !matches!(sw, Switch::Step(_))
                        || super::film_at_frame(Some(&track)))
            }) else {
                continue;
            };
            let (_, sw) = pending.remove(pos);
            let per = period(format);
            let n = out.len() - 1;
            match sw {
                Switch::Step(to) => {
                    // the gap to the new session's first picture: MPEG-2 D and three frame
                    // periods (about 0.6 s here), H.264 a few frame periods
                    let gap = if mpeg2 { 19 * ev(to) } else { 3 * ev(to) };
                    let r = (k + gap + 1).div_ceil(ev(to)) * ev(to);
                    let t_new = P0 + r * tick;
                    if mpeg2 {
                        fill = Some((track.fill(), t_new - per, ev(format), per, n));
                    }
                    format = to;
                    track = FilmTrack::new(format, P0, t_new);
                    resume = Some(r);
                    out.push(Vec::new());
                }
                Switch::IntoPass => {
                    if mpeg2 {
                        fill = Some((track.fill(), t + 10 * per, ev(format), per, n));
                    }
                    passing = true;
                }
                Switch::OutOfPass => {
                    passing = false;
                    resume = Some((k + 25).div_ceil(ev(format)) * ev(format));
                    out.push(Vec::new());
                }
            }
        }
        out
    }

    /// The checks of a program's sessions: every session shows pictures; presentation times
    /// on the field (or frame) grid; each picture's parity that of its unit, display time
    /// going on within a session (and its fill); into the next session, unless a passed
    /// stream comes between (`next`), with a fill no gap in display time, without one whole
    /// frame periods, and the fields alternating.
    fn check(sessions: &[Shown], formats: &[Format], fill: bool, next: bool, what: &str) {
        for (n, (s, f)) in sessions.iter().zip(formats).enumerate() {
            assert!(
                s.len() > 10,
                "{what}: session {n} shows {} pictures",
                s.len()
            );
            let cfg = film_cfg(*f);
            for w in s.windows(2) {
                let (a, b) = (unit_of(*f, w[0].0, what), unit_of(*f, w[1].0, what));
                assert_eq!(
                    a + u64::from(w[0].1),
                    b,
                    "{what}: session {n}: display goes on"
                );
            }
            for &(pts, _, top) in s {
                assert_eq!(
                    top,
                    cfg.top_first_at(unit_of(*f, pts, what)),
                    "{what}: parity"
                );
            }
            let (true, Some(last), Some(next)) =
                (next, s.last(), sessions.get(n + 1).and_then(|x| x.first()))
            else {
                continue;
            };
            // (units of 1080i and of 720p are both 1/59.94 s)
            let end = unit_of(*f, last.0, what) + u64::from(last.1);
            let f2 = formats[n + 1];
            let next_at = unit_of(f2, next.0, what);
            if fill {
                assert_eq!(
                    end, next_at,
                    "{what}: session {n}: the fill ends at the next"
                );
            } else {
                assert!(next_at >= end, "{what}: session {n}: no overlap");
                assert!(
                    (next_at - end).is_multiple_of(2) || !f.interlaced() || !f2.interlaced(),
                    "{what}: session {n}: a gap of whole frames ({end} to {next_at})"
                );
            }
            if f.interlaced() && f2.interlaced() {
                let last_top = if last.1 == 3 { last.2 } else { !last.2 };
                assert_ne!(next.2, last_top, "{what}: session {n}: fields alternate");
            }
        }
    }

    /// A case: its name, the switches (frame period, kind), each session's format.
    type Case = (&'static str, Vec<(u64, Switch)>, Vec<Format>);

    /// Every kind of switch on a film-mode program, both codecs, at every phase of the 3:2
    /// cadence: the new session's pictures keep coming at their places on the program's
    /// grid, and the field order goes on across the switch. (Until 2026-12-01 a new
    /// session's pictures had the presentation times of the program's start, and the mux
    /// refused them: nothing was shown after the first switch.)
    #[test]
    fn every_kind_of_switch_keeps_a_film_program_going() {
        for mpeg2 in [true, false] {
            for at in 40..50 {
                let cases: [Case; 4] = [
                    (
                        "same format",
                        vec![
                            (at, Switch::Step(Format::F480i)),
                            (at + 100, Switch::Step(Format::F480i)),
                        ],
                        vec![Format::F480i; 3],
                    ),
                    (
                        "step down and back",
                        vec![
                            (at, Switch::Step(Format::F720p)),
                            (at + 100, Switch::Step(Format::F1080i)),
                        ],
                        vec![Format::F1080i, Format::F720p, Format::F1080i],
                    ),
                    (
                        "raster",
                        vec![
                            (at, Switch::Step(Format::F480i720)),
                            (at + 100, Switch::Step(Format::F480i)),
                        ],
                        vec![Format::F480i, Format::F480i720, Format::F480i],
                    ),
                    (
                        "passthrough",
                        vec![(at, Switch::IntoPass), (at + 100, Switch::OutOfPass)],
                        vec![Format::F480i; 2],
                    ),
                ];
                for (what, sw, formats) in cases {
                    let what = format!("{what}, mpeg2 {mpeg2}, at {at}");
                    let shown = drive(formats[0], mpeg2, &sw, 300);
                    assert_eq!(shown.len(), formats.len(), "{what}");
                    // (the passed stream comes between the sessions: the fill into it is the
                    // first session's, and out of it there is nothing to fill)
                    let pass = what.starts_with("passthrough");
                    check(&shown, &formats, mpeg2, !pass, &what);
                }
            }
        }
    }
}

#[cfg(test)]
mod subtitle_tests {
    use super::*;
    use crate::surface::MediaAt;
    use tb_captions::schedule::{CaptionerCfg, Presentation, Track};
    use tb_subtitles::cue::{Cue, Millis};

    fn subs(cues: Vec<Cue>) -> Subtitles {
        let cfg = CaptionerCfg::new(vec![Track::primary(Presentation::PopOn)]);
        Subtitles {
            capt: tb_captions::Captioner::new(cfg.clone()).unwrap(),
            cues,
            cfg,
            follow: true,
            run: None,
            base: 0,
            service: "t".into(),
            fed: 0,
            odd: false,
            track: None,
            raw: Vec::new(),
            raw_fed: 0,
            sent: tb_captions::switch::Sent::default(),
        }
    }

    /// Field periods (from the first picture) at which CC1 shows a caption (an EOC pair),
    /// with pictures of `fields` field periods.
    fn shown(
        s: &mut Subtitles,
        fields: u8,
        media: impl Fn(u64) -> Option<MediaAt>,
        pictures: u64,
    ) -> Vec<u64> {
        let mut out = Vec::new();
        let mut at: Vec<u64> = Vec::new();
        for k in 0..pictures {
            out.clear();
            s.picture(
                media(k),
                fields,
                (fields == 2).then_some(true),
                true,
                &mut out,
            );
            // the encoder's check of what it is given
            let (code, per_frame) = if fields == 2 { (4, 2) } else { (7, 1) };
            tb_m2v_syntax::captions::validate_shown(&out, code, fields, per_frame)
                .unwrap_or_else(|e| panic!("picture {k}: {e}"));
            // progressive: the CEA-608 fields take turns, also where a captioner starts anew
            if fields == 1 {
                let ty = tb_captions::ccdata::constructs(&out).next().map(|c| c.ty);
                assert_eq!(ty, Some((k % 2) as u8), "picture {k}");
            }
            for c in tb_captions::ccdata::constructs(&out) {
                if c.valid
                    && c.ty == 0
                    && (c.data[0] & 0x7F, c.data[1] & 0x7F) == (0x14, 0x2F)
                    && at.last().is_none_or(|l| k * u64::from(fields) - l > 4)
                {
                    at.push(k * u64::from(fields));
                }
            }
        }
        at
    }

    /// SPEC §8.2 "The display aspect": with `aspect = "input"` a 480i program's frame is 16:9
    /// while its input is, and CEA-708 places windows on the grid of the display's aspect, 210
    /// columns at 16:9 and 160 at 4:3 (CTA-708-E §8.2, §8.4.5). Here the program was planned
    /// 4:3 (the captioner's grid from the configured format) and its frame is 16:9: a centered
    /// caption must be anchored at the 16:9 grid's center (104), not the 4:3 one's (79).
    #[test]
    fn the_708_grid_follows_the_frame_s_aspect() {
        use tb_captions::cea708::ServiceNumber;
        use tb_captions::cea708::decode::Decoder;
        use tb_captions::schedule::Aspect;
        let cues = vec![Cue::plain(Millis(1000), Millis(3000), &["centered"])];
        let mut s = subs(cues);
        // as `captioner` makes it for a program planned at 480i 4:3
        for t in &mut s.cfg.tracks {
            if let Some(c) = t.cea708.as_mut() {
                c.aspect = Aspect::Standard;
            }
        }
        s.capt = tb_captions::Captioner::new(s.cfg.clone()).unwrap();
        let mut d = Decoder::new(ServiceNumber::PRIMARY);
        let mut out = Vec::new();
        let mut anchors = Vec::new();
        // 2 s of 480i pictures of a 16:9 frame, the input's from its first
        for k in 0..120u64 {
            out.clear();
            let media = Some(MediaAt {
                run: 1,
                ms: (k * 1001 / 30) as i64,
            });
            s.picture(media, 2, Some(true), true, &mut out);
            for c in tb_captions::ccdata::constructs(&out) {
                if matches!(c.ty, 2 | 3) {
                    d.feed(c.valid, c.ty, c.data);
                }
            }
            for (id, rows) in d.svc.screen() {
                if !rows.is_empty()
                    && let Some(w) = d.svc.window(id)
                {
                    anchors.push((w.relative, w.ah));
                }
            }
        }
        assert!(
            !anchors.is_empty(),
            "the caption was never shown on service 1"
        );
        assert!(
            anchors.iter().all(|&a| a == (false, 104)),
            "anchors: {anchors:?}"
        );
    }

    /// A program without a live input counts the cues from its own start, and its captioner
    /// is given them all at once. When its frame changes aspect (a 720p program stepped down to
    /// a 4:3 480i rung), the captioner on the new grid goes on with the cues after that point,
    /// also those more than its look-ahead later.
    #[test]
    fn without_a_live_input_the_cues_go_on_over_a_grid_change() {
        use tb_captions::cea708::ServiceNumber;
        use tb_captions::cea708::decode::Decoder;
        // a cue at 5 s and one at 30 s (past the 20 s look-ahead from the switch at 2 s)
        let cues = vec![
            Cue::plain(Millis(5000), Millis(7000), &["early"]),
            Cue::plain(Millis(30000), Millis(32000), &["late"]),
        ];
        let mut s = subs(cues.clone());
        s.follow = false;
        s.capt.add_cues(0, &cues);
        s.fed = cues.len();
        let mut d = Decoder::new(ServiceNumber::PRIMARY);
        let mut out = Vec::new();
        let mut seen: Vec<(String, u8)> = Vec::new();
        // 33 s of 30 frame/s pictures, 16:9 for the first 2 s and 4:3 after
        for k in 0..990u64 {
            out.clear();
            s.picture(None, 2, Some(true), k < 60, &mut out);
            for c in tb_captions::ccdata::constructs(&out) {
                if matches!(c.ty, 2 | 3) {
                    d.feed(c.valid, c.ty, c.data);
                }
            }
            for (id, rows) in d.svc.screen() {
                let text: String = rows.iter().map(|r| r.text()).collect();
                if let Some(w) = d.svc.window(id)
                    && !text.is_empty()
                    && seen.last().is_none_or(|l| l.0 != text)
                {
                    seen.push((text, w.ah));
                }
            }
        }
        assert_eq!(seen, [("early".to_owned(), 79), ("late".to_owned(), 79)]);
    }

    #[test]
    fn cues_follow_the_input_and_start_again_with_it() {
        // a cue every 2 s for 100 s
        let cues: Vec<Cue> = (1..50)
            .map(|n| Cue::plain(Millis(n * 2000), Millis(n * 2000 + 1000), &["text"]))
            .collect();
        for fields in [2u8, 1] {
            // pictures of `fields` field periods of 1001/60 s
            let per = u64::from(fields);
            let ms = |k: u64| (k * per * 1001 / 60) as i64;
            // the input's first picture comes 1 s after the program's; 13 s later it starts
            // again (run 2)
            // (odd numbers of pictures: a progressive program is then on a field 2)
            let (a, b, end) = (60 / per + 1, 840 / per + 1, 1500 / per);
            let media = |k: u64| {
                if k < a {
                    None
                } else if k < b {
                    Some(MediaAt {
                        run: 1,
                        ms: ms(k - a),
                    })
                } else {
                    Some(MediaAt {
                        run: 2,
                        ms: ms(k - b),
                    })
                }
            };
            let mut s = subs(cues.clone());
            let at = shown(&mut s, fields, media, end);
            // the cues at 2, 4, .. 12 s of run 1, and at 2, .. 10 s of run 2
            let fp = |ms: u64| ms * 60 / 1001;
            let want: Vec<u64> = (1..=6)
                .map(|n| a * per + fp(n * 2000))
                .chain((1..=5).map(|n| b * per + fp(n * 2000)))
                .collect();
            assert_eq!(at.len(), want.len(), "{fields}: {at:?} {want:?}");
            for (g, w) in at.iter().zip(&want) {
                assert!(g.abs_diff(*w) <= 4, "{fields}: {at:?} {want:?}");
            }
        }
    }

    /// An SCC file through the server's captioner: its pairs go as they are at their time
    /// codes on the live input's clock (a pop-on caption at 2 s of the input, shown again on
    /// the input's next run), and the program announces CC1 alone.
    #[test]
    fn an_scc_file_follows_the_input() {
        use tb_captions::cea608::Pair;
        let w = |v: &[(u8, u8)]| {
            v.iter()
                .map(|&(a, b)| {
                    let [x, y] = Pair::new(a, b).bytes();
                    format!("{x:02x}{y:02x}")
                })
                .collect::<Vec<_>>()
                .join(" ")
        };
        let load = w(&[
            (0x14, 0x20),
            (0x14, 0x20),
            (0x14, 0x70),
            (0x14, 0x70),
            (b'H', b'I'),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("show.cap");
        std::fs::write(
            &path,
            format!(
                "Scenarist_SCC V1.0\n\n00:00:01;00\t{load}\n\n00:00:02;00\t{}\n\n\
                 00:00:03;00\t{}\n",
                w(&[(0x14, 0x2F), (0x14, 0x2F)]),
                w(&[(0x14, 0x2C), (0x14, 0x2C)])
            ),
        )
        .unwrap();
        let t = crate::config::tests::plant(
            "[[input.udp]]\nid = \"in\"\nbind = \"127.0.0.1:5000\"\n",
            &[&format!(
                "live_input = \"in\"\nvideo = {{ format = \"480i\", max_kbps = 4000 }}\n\
                 audio = [ {{ language = \"eng\" }} ]\n\
                 captions = {{ from = \"file\", file = \"{}\" }}",
                path.display()
            )],
            "",
        );
        let plant = crate::config::load(&t).unwrap();
        let p = &plant.carriers[0].programs[0];
        assert_eq!(p.psip.video.captions.len(), 1, "CC1 alone");
        let mut s = captioner(p).unwrap();
        // run 1 from picture 30, run 2 from picture 200
        let media = |k: u64| match k {
            0..30 => None,
            30..200 => Some(MediaAt {
                run: 1,
                ms: ((k - 30) * 2 * 1001 / 60) as i64,
            }),
            _ => Some(MediaAt {
                run: 2,
                ms: ((k - 200) * 2 * 1001 / 60) as i64,
            }),
        };
        let mut dec = tb_captions::cea608::decode::Decoder::new(tb_captions::cea608::Channel::Cc1);
        let mut out = Vec::new();
        let mut seen = Vec::new();
        for k in 0..320u64 {
            s.picture(media(k), 2, Some(true), true, &mut out);
            tb_m2v_syntax::captions::validate_shown(&out, 4, 2, 2).unwrap();
            for c in tb_captions::ccdata::constructs(&out) {
                if c.valid && c.ty == 0 {
                    dec.feed(c.data);
                }
            }
            let shown = dec.text().trim() == "HI";
            if seen.last().is_none_or(|(_, v)| *v != shown) {
                seen.push((k, shown));
            }
        }
        // shown at 2.002 s of each run (60 pictures), cleared at 3.003 s (90)
        let at: Vec<(u64, bool)> = seen.into_iter().skip(1).collect();
        assert_eq!(
            at,
            vec![(90, true), (120, false), (260, true), (290, false)],
            "picture, shown"
        );
    }

    /// A subtitle track's cues come as the input's packets arrive, a second or so before
    /// their pictures, each with its run: shown with their pictures; a cue of an earlier run
    /// that comes late is not shown in the next run.
    #[test]
    fn track_cues_come_with_their_runs() {
        let mut s = subs(Vec::new());
        s.track = Some(TrackCues {
            pick: crate::config::SubtitlePick {
                language: *b"eng",
                input_track: None,
            },
            inbox: None,
            pending: Vec::new(),
        });
        let inbox = crate::subtitles::CueInbox::default();
        s.attach(Some(inbox.clone()));
        let (a, b, end) = (61u64, 841u64, 1500u64);
        let ms = |k: u64| (k * 2 * 1001 / 60) as i64;
        let media = |k: u64| {
            if k < a {
                None
            } else if k < b {
                Some(MediaAt {
                    run: 1,
                    ms: ms(k - a),
                })
            } else {
                Some(MediaAt {
                    run: 2,
                    ms: ms(k - b),
                })
            }
        };
        let mut out = Vec::new();
        let mut at = Vec::new();
        for k in 0..end {
            // each cue arrives 1.2 s before it is due on its run's clock; a stale cue of run
            // 1 arrives during run 2
            for (run, first) in [(1u32, a), (2, b)] {
                for n in 1..6i64 {
                    let due = first as i64 * 2 * 1001 / 60 + n * 2000;
                    let now = (k * 2 * 1001 / 60) as i64;
                    if now <= due - 1200 && due - 1200 < now + 34 {
                        let c = Cue::plain(Millis(n * 2000), Millis(n * 2000 + 1000), &["t"]);
                        // (as the decoder thread does: through the inbox's generation)
                        let g = inbox.wanted().1;
                        inbox.push(g, run, c);
                    }
                }
            }
            if k == b + 100 {
                let g = inbox.wanted().1;
                inbox.push(g, 1, Cue::plain(Millis(20_000), Millis(21_000), &["stale"]));
            }
            out.clear();
            s.picture(media(k), 2, Some(true), true, &mut out);
            for c in tb_captions::ccdata::constructs(&out) {
                if c.valid
                    && c.ty == 0
                    && (c.data[0] & 0x7F, c.data[1] & 0x7F) == (0x14, 0x2F)
                    && at.last().is_none_or(|l| k * 2 - l > 4)
                {
                    at.push(k * 2);
                }
            }
        }
        let fp = |ms: u64| ms * 60 / 1001;
        let want: Vec<u64> = (1..=5)
            .map(|n| a * 2 + fp(n * 2000))
            .chain((1..=5).map(|n| b * 2 + fp(n * 2000)))
            .collect();
        assert_eq!(at.len(), want.len(), "{at:?} {want:?}");
        for (g, w) in at.iter().zip(&want) {
            assert!(g.abs_diff(*w) <= 4, "{at:?} {want:?}");
        }
        // the captioner gone, the decoder thread is told no track is wanted
        drop(s);
        assert_eq!(inbox.wanted().0, None);
    }
}

#[cfg(test)]
mod reserve_tests {
    use super::*;

    /// A program that may pass its input's video keeps the modulator's margin of its buffer
    /// free in its encoder's rate control (`vbv_reserve_bits`, 66.7 ms at its ceiling); one
    /// that may not keeps its whole buffer, as before.
    #[test]
    fn a_passthrough_program_s_encoder_keeps_the_margin_free() {
        let program = |n: u16, pass: &str| {
            format!(
                "[[carrier.program]]\nnumber = {n}\nid = \"p{n}\"\nshort_name = \"P{n}\"\n\
                 virtual_channel = \"20.{n}\"\nsource_id = {n}\nlive_input = \"in{n}\"\n\
                 video = {{ format = \"480i\", max_kbps = 8000{pass} }}\n\
                 audio = [ {{ language = \"eng\" }} ]\n"
            )
        };
        let text = format!(
            "[[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n{}{}\
             [[input.file]]\nid = \"in1\"\npath = \"/a.ts\"\n\
             [[input.file]]\nid = \"in2\"\npath = \"/b.ts\"\n",
            program(1, ", passthrough = true"),
            program(2, "")
        );
        let plant = crate::config::load(&text).unwrap();
        let ps = &plant.carriers[0].programs;
        let (passing, plain) = (session_config(&ps[0], 0, 1), session_config(&ps[1], 0, 1));
        assert_eq!(passing.vbv_reserve_bits, 533_867);
        assert_eq!(plain.vbv_reserve_bits, 0);
        assert_eq!(passing.vbv_bits, plain.vbv_bits);
    }

    /// SPEC §9.4.3: the sequence header's aspect_ratio_information is the format's, and
    /// the encoder accepts every format of the 480i class with it (SCTE 43 Table 3); a 16:9
    /// session of 480 lines shares the batch of the 4:3 one; the pool has a class a
    /// raster, whose shared slot serves a switch between the raster's two display aspects.
    #[test]
    fn a_session_says_its_format_s_aspect_and_is_counted_by_its_raster() {
        use crate::config::{Format, SourceShape};
        let program = |n: u16, video: &str| {
            format!(
                "[[carrier.program]]\nnumber = {n}\nid = \"p{n}\"\nshort_name = \"P{n}\"\n\
                 virtual_channel = \"20.{n}\"\nsource_id = {n}\nlive_input = \"in{n}\"\n\
                 video = {{ format = \"480i\", max_kbps = 6000{video} }}\n\
                 audio = [ {{ language = \"eng\" }} ]\n"
            )
        };
        let load = |a: &str, b: &str| {
            crate::config::load(&format!(
                "[[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n{}{}\
                 [[input.file]]\nid = \"in1\"\npath = \"/a.ts\"\n\
                 [[input.file]]\nid = \"in2\"\npath = \"/b.ts\"\n",
                program(1, a),
                program(2, b)
            ))
            .unwrap()
        };
        let plant = load("", ", aspect = \"16:9\"");
        let ps = &plant.carriers[0].programs;
        assert_eq!(
            (ps[0].format, ps[1].format),
            (Format::F480i, Format::F480iWide)
        );
        for f in Format::F480i.rasters() {
            let c = session_config(&ps[0].at(*f), 0, 1);
            assert_eq!(c.aspect, f.aspect_ratio_information(), "{}", f.name());
            let seq = tb_m2v_syntax::profile::check(&c.seq_config(), c.profile).unwrap();
            assert_eq!(seq.aspect, c.aspect, "{}", f.name());
            assert!(c.same_format(&session_config(&ps[0].at(f.plain()), 0, 1)));
        }
        assert_eq!(session_config(&ps[1], 0, 1).aspect, 3);
        // the input turns 16:9: the same raster, another sequence header
        let wide = ps[0].with_source(Some(SourceShape::of(720, 480, Some((32, 27)))));
        let narrow = ps[0].with_source(Some(SourceShape::of(720, 480, Some((8, 9)))));
        assert_eq!(
            (wide.format, narrow.format),
            (Format::F480i720Wide, Format::F480i720)
        );
        assert!(!same_stream(&wide, &narrow));
        let (cw, cn) = (session_config(&wide, 0, 1), session_config(&narrow, 0, 1));
        assert_eq!((cw.aspect, cn.aspect), (3, 2));
        assert!(cw.same_format(&cn));
        let plans: Vec<&ProgramPlan> = ps.iter().collect();
        let cfgs = session_configs(&plans);
        assert_eq!((cfgs[0].aspect, cfgs[1].aspect), (2, 3));
    }
}

#[cfg(test)]
mod experiment_tests {
    use super::*;

    /// A passed 480i stream's tail: I0 P3 B1 B2, the P (shown last) `three` fields long, on
    /// a grid of frame period `p` from 0; `end` is when the P stops being shown.
    fn tail(three: bool, p: u64) -> (tb_m2v_syntax::tail::Tail, u64, u64) {
        use tb_m2v_syntax::PicType;
        use tb_m2v_syntax::headers::{PicInfo, SeqInfo, write_headers};
        use tb_m2v_syntax::profile::{Profile, SeqConfig, check};
        let c = SeqConfig {
            width: 720,
            height: 480,
            fps_n: 30_000,
            fps_d: 1001,
            interlaced: true,
            aspect: 2,
            max_bitrate: 6_000_000,
            vbv_bits: 112 * 16_384,
            color: None,
        };
        let seq = SeqInfo {
            width: 720,
            height: 480,
            interlaced: true,
            par: check(&c, Profile::Scte43Qam256).unwrap(),
        };
        let mut t = tb_m2v_syntax::tail::Tail::new();
        // decoding times and presentation times of I0 P3 B1 B2
        let base = 100 * p;
        let pics = [
            (PicType::I, 0, base + p, base),
            (PicType::P, 3, base + 4 * p, base + p),
            (PicType::B, 1, base + 2 * p, base + 2 * p),
            (PicType::B, 2, base + 3 * p, base + 3 * p),
        ];
        for (k, (ty, disp, pts, _dts)) in pics.into_iter().enumerate() {
            let rff = three && ty == PicType::P;
            let pi = PicInfo {
                pic_type: ty,
                disp,
                time: 0,
                tref_base: 0,
                f_code: [[3; 2]; 2],
                tff: true,
                rff,
                frame_pred_frame_dct: true,
                intra_vlc_format: true,
                alt_scan: false,
                progressive_frame: rff,
            };
            let mut au = Vec::new();
            write_headers(&mut au, &seq, &pi, k == 0, k == 0, &[]);
            t.push(&au, pts as i64);
        }
        let end = base + 4 * p + if three { p + p / 2 } else { p };
        (t, base + 3 * p, end)
    }

    /// `switch_fill` out of passthrough: the repeats are decoded when the picture before is
    /// shown, each shown a frame period (the first three fields after a 3-field picture, which
    /// brings the stream back to the grid and the top field); the encoder's first picture
    /// follows the last repeat by a frame period and its DTS (a frame period before its PTS)
    /// is the last repeat's PTS; enough repeats that the new stream has its whole D after the
    /// passed stream's last DTS and the repeats' bytes.
    #[test]
    fn a_passed_stream_goes_on_with_repeats() {
        let p = 900_900;
        let d = 12_386_304;
        for three in [false, true] {
            let (t, last_dts, end) = tail(three, p);
            let (aus, first) = pass_fill(&t, (last_dts, end), (0, p), (d, 6_000_000, 0)).unwrap();
            assert_eq!(first % p, 0, "{three}");
            assert!(first - p >= last_dts + d, "{three}");
            assert_eq!(aus[0].1, end);
            assert_eq!(aus[0].2, 104 * p);
            for w in aus.windows(2) {
                assert_eq!(
                    w[1].2, w[0].1,
                    "{three}: decoded when the one before is shown"
                );
            }
            let n = aus.len();
            assert_eq!(first, aus[n - 1].1 + p, "{three}");
            let first_step = aus.get(1).map(|a| a.1 - aus[0].1);
            if three {
                assert_eq!(first_step, Some(p + p / 2));
            } else {
                assert!(first_step.is_none_or(|s| s == p));
            }
        }
        // off the grid by other than half a frame period: refused
        let (t, last_dts, end) = tail(false, p);
        assert!(pass_fill(&t, (last_dts, end + p / 3), (0, p), (d, 6_000_000, 0)).is_err());
    }

    /// `switch_end_code = false`: the end code of either codec comes off; nothing else does.
    #[test]
    fn end_codes_come_off() {
        let mut m = vec![0, 0, 1, 0x00, 9, 9, 0, 0, 1, 0xB7];
        strip_end_code(&mut m);
        assert_eq!(m, [0, 0, 1, 0x00, 9, 9]);
        let mut h = vec![0, 0, 0, 1, 0x09, 0xF0, 7, 0, 0, 1, 0x0A];
        strip_end_code(&mut h);
        assert_eq!(h, [0, 0, 0, 1, 0x09, 0xF0, 7]);
        let mut x = vec![0, 0, 1, 0xB3, 1, 2];
        strip_end_code(&mut x);
        assert_eq!(x, [0, 0, 1, 0xB3, 1, 2]);
    }

    /// The mux parameters a switch's new stream gets: unchanged without an experiment, the
    /// rate and D kept when it asks.
    #[test]
    fn kept_mux_parameters() {
        let r0 = VideoReconfig {
            rx_bps: 18_000_000,
            buffer_delay: 13_500_000,
            rate_bps: Some(4_000_000),
            codec: tb_mux::VideoCodec::Mpeg2,
            mb: None,
            not_before: Some(Stc(5)),
            before_last: None,
        };
        let mut r = r0;
        exp_reconfig(None, &mut r, Some((1, 2)));
        assert_eq!(r, r0);
        let e = crate::config::ExperimentPlan {
            keep_mux_rate: true,
            keep_buffer_delay: true,
            ..Default::default()
        };
        exp_reconfig(Some(&e), &mut r, Some((15_000_000, 8_000_000)));
        assert_eq!(
            (r.rate_bps, r.rx_bps, r.buffer_delay, r.not_before),
            (None, 15_000_000, 8_000_000, Some(Stc(5)))
        );
    }
}

#[cfg(test)]
mod extent_tests {
    use super::*;

    /// The hub's tick does not depend on the line-up: every format's frame period is a
    /// whole number of [`HUB_TICK`], and the shortest of them is one tick (a tick no
    /// program could be due at would be a tick too many).
    #[test]
    fn every_format_is_a_whole_number_of_ticks() {
        let period = |f: Format| {
            let (n, d) = f.fps();
            HZ * u64::from(d) / u64::from(n)
        };
        assert_eq!(HUB_TICK, 450_450);
        assert_eq!(Format::all().count(), 13);
        for f in Format::all() {
            // (the period itself is exact: no rounding in the division)
            let (n, d) = f.fps();
            assert_eq!(HZ * u64::from(d) % u64::from(n), 0, "{}", f.name());
            assert_eq!(period(f) % HUB_TICK, 0, "{}", f.name());
        }
        assert_eq!(Format::all().map(period).min(), Some(HUB_TICK));
    }

    /// The time a tick's work has is what it had when the tick was the line-up's shortest
    /// frame period: a plant of 29.97 Hz programs on one grid has two ticks at every tick it
    /// works at; with a 59.94 Hz program one; and a program due at the next tick (a grid
    /// that starts a tick later) leaves one.
    #[test]
    fn a_tick_s_work_has_the_time_to_the_next_due_tick() {
        const T: u64 = HUB_TICK;
        let p0 = 1_000 * T;
        let at = |grids: &[(u64, u64)], k: u64| span(p0 + k * T, T, grids.iter().copied());
        // 29.97 Hz programs on one grid: two ticks; the stride is two
        let slow = [(p0, 2), (p0, 2)];
        assert_eq!(stride(&[2, 2]), 2);
        assert_eq!((at(&slow, 0), at(&slow, 2), at(&slow, 40)), (2, 2, 2));
        // with a 59.94 Hz program: one
        let mixed = [(p0, 2), (p0, 1)];
        assert_eq!(stride(&[2, 1]), 1);
        assert_eq!((at(&mixed, 0), at(&mixed, 1)), (1, 1));
        // 29.97 Hz programs on both grids (as a plant with a 59.94 Hz program lays them
        // out, when that program has gone): each tick has work, and one tick
        let turns = [(p0, 2), (p0 + T, 2)];
        assert_eq!((at(&turns, 0), at(&turns, 1), at(&turns, 2)), (1, 1, 1));
        // a program whose grid has not begun is not due before it
        let later = [(p0, 2), (p0 + 5 * T, 2)];
        assert_eq!((at(&later, 0), at(&later, 2), at(&later, 4)), (2, 2, 1));
        // no program: two ticks, as a plant without programs had
        assert_eq!((stride(&[]), at(&[], 0)), (2, 2));
        // The hub works at the ticks of its stride and at those a program is due at: every
        // other tick for programs of 29.97 Hz on one grid, every tick with a 59.94 Hz
        // program or with grids a tick apart, and a program whose grid is a tick off the
        // stride's has its ticks.
        let works =
            |grids: &[(u64, u64)], k: u64| works_at(k, p0 + k * T, T, grids.iter().copied());
        assert_eq!(
            [0, 1, 2, 3].map(|k| works(&slow, k)),
            [true, false, true, false]
        );
        assert_eq!([0, 1, 2, 3].map(|k| works(&mixed, k)), [true; 4]);
        assert_eq!([0, 1, 2, 3].map(|k| works(&turns, k)), [true; 4]);
        assert_eq!([0, 1, 2, 3].map(|k| works(&[(p0 + T, 2)], k)), [true; 4]);
        assert_eq!(
            [0, 1, 2, 3].map(|k| works(&[], k)),
            [true, false, true, false]
        );
        assert_eq!(
            [0, 1, 2, 3, 4, 5, 6].map(|k| works(&later, k)),
            [true, false, true, false, true, true, true]
        );
        // the grids of a plant are laid out by its shortest frame period, as they were
        let plant = lineup(&[(3, "1080i"), (2, "480i")]);
        let slow = plans(&plant);
        assert_eq!(grid_period(&slow), 2 * T);
        assert!(slow.iter().enumerate().all(|(n, p)| grid_origin(
            p0,
            grid_period(&slow),
            p,
            n as u64
        ) == p0));
        let plant = lineup(&[(3, "1080i"), (1, "720p")]);
        let mixed = plans(&plant);
        assert_eq!(grid_period(&mixed), T);
        assert_eq!(grid_origin(p0, T, mixed[1], 1), p0 + T);
    }

    /// A plant of `v` programs (how many, their format), four to a carrier.
    fn lineup(v: &[(usize, &str)]) -> crate::config::Plant {
        let mut s = String::from("[tuning.gpu]\nkind = \"ref\"\n");
        let (mut k, mut car) = (0, 0);
        for (n, f) in v {
            for _ in 0..*n {
                if k % 4 == 0 {
                    car += 1;
                    s += &format!(
                        "[[carrier]]\nid = {car}\ndestination = \"udp://239.1.1.{car}:5000\"\n"
                    );
                }
                k += 1;
                let n = (k - 1) % 4 + 1;
                s += &format!(
                    "[[carrier.program]]\nnumber = {n}\nid = \"p{k}\"\nshort_name = \"P{k}\"\n\
                     virtual_channel = \"{}.{n}\"\nsource_id = {k}\n\
                     video = {{ format = \"{f}\", max_kbps = 3000 }}\n\
                     audio = [ {{ rate_kbps = 192 }} ]\n",
                    20 + car,
                );
            }
        }
        crate::config::load(&s).unwrap()
    }

    fn plans(plant: &crate::config::Plant) -> Vec<&ProgramPlan> {
        plant.carriers.iter().flat_map(|c| &c.programs).collect()
    }

    /// The line-up of the plant test of 2026-12-02 (SPEC §13.4): what its sessions take in
    /// extents, against the pool it replaced (3,628 MiB of device memory in 184 slots, laid
    /// out at start).
    #[test]
    fn the_extents_of_sixty_four_programs() {
        let plant = lineup(&[(16, "1080i"), (32, "720p"), (16, "480i")]);
        let plans = plans(&plant);
        let ext = plant.extents;
        assert_eq!(ext.bytes, 256 << 20);
        let opt = encoder_options();
        let q = |f: Format| {
            tb_m2v_encoder::tick::slab_bytes(
                &session_config(&plans[0].at(f), 0, 1),
                &opt,
                ext.bytes,
            )
            .unwrap()
            .1
        };
        // sessions to an extent: 1080i, 720p, 704x480
        assert_eq!(
            (q(Format::F1080i), q(Format::F720p), q(Format::F480i)),
            (4, 9, 25)
        );
        // 16 / 4 + 32 / 9 + 16 / 25, each rounded up, and the picture converter's
        assert_eq!(extents_needed(&plans, ext.bytes).unwrap(), 4 + 4 + 1 + 1);
        // on a card there are as many extents as 64 GiB hold: the card's memory is what
        // bounds those mapped, not a number set at start (it was twice the ten and four)
        let on_card = extent_setup(&plans, ext, true).unwrap();
        assert_eq!(on_card.cap, 256);
        // on the reference device, whose memory is the process's own: what 4 GiB hold, or
        // twice what the programs need and four
        let setup = extent_setup(&plans, ext, false).unwrap();
        assert_eq!(setup.cap, 2 * 10 + 4);
        let sd = lineup(&[(4, "480i")]);
        assert_eq!(
            extent_setup(&super::extent_tests::plans(&sd), ext, false)
                .unwrap()
                .cap,
            16
        );
        let big = lineup(&[(64, "1080i")]);
        assert_eq!(
            extent_setup(&super::extent_tests::plans(&big), ext, false)
                .unwrap()
                .cap,
            2 * 17 + 4
        );
        // the base arena has no part that grows with the programs any more: with the
        // converter, its staging area and a megabyte (it was 64 MiB and 32 MiB a program)
        let arenas = hub_arena_sizes(&setup, crate::devconv::device_bytes(64), 32 << 20, 0);
        assert_eq!(arenas.sizes.device, 34 << 20);
        // the host arena: a head in use from the start, whole pages, and as its tail a slab
        // for every extent there may be (address space until the extent is made)
        assert_eq!(arenas.host_head % 4096, 0);
        assert_eq!(
            arenas.sizes.host,
            arenas.host_head + setup.cap as u64 * setup.slab_len
        );
        assert_eq!(setup.slab_len % 4096, 0);
        // the slab is the same whatever the programs: a plant of 480-line programs has the
        // room for a batch of 1080 lines that a reload brings
        let sd = lineup(&[(4, "480i")]);
        assert_eq!(
            extent_setup(&super::extent_tests::plans(&sd), ext, false)
                .unwrap()
                .slab_len,
            setup.slab_len
        );
        // (and what the extents count of a format is what a program's session of it is)
        for f in Format::all() {
            let of_plan = session_config(&plans[0].at(f), 0, 1);
            assert_eq!(
                tb_m2v_encoder::tick::slab_bytes(&format_config(f), &opt, ext.bytes).unwrap(),
                tb_m2v_encoder::tick::slab_bytes(&of_plan, &opt, ext.bytes).unwrap(),
                "{}",
                f.name()
            );
            assert!(format_config(f).same_format(&of_plan), "{}", f.name());
        }
        // the slab holds the largest batch's host memory, and is far below the extent
        assert!(
            setup.slab_len > 24 << 20
                && setup.slab_len <= 26 << 20
                && setup.slab_len.is_multiple_of(HUGE_PAGE),
            "{}",
            setup.slab_len
        );
        // a reload does not count extents: it refuses only a format that fits none
        let limits = crate::reload::Limits::of(&plant);
        assert_eq!(limits.extent_bytes, ext.bytes);
        assert!(limits.fit(&plant).is_empty());
        assert!(limits.fit(&big).is_empty());
        // In an encoder with these extents: nine are taken by the sixty-four sessions, and
        // every program can hold a second session at any rung of its ladder at once (more
        // than any sequence of switches asks: the hub makes one at a time).
        let base = hub_arena_sizes(&setup, 0, 0, 0);
        let mut enc = Encoder::new(opt, base.sizes);
        enc.set_extents(tb_m2v_encoder::ExtentSpec {
            device: tb_device::DevBuf::new(base.sizes.device, setup.cap as u64 * ext.bytes),
            ext_len: ext.bytes,
            slab_len: setup.slab_len,
            cap: setup.cap,
            slabs: None,
        })
        .unwrap();
        for k in 0..setup.cap {
            assert!(enc.extent_map(k));
        }
        for c in session_configs(&plans) {
            enc.open(&c).unwrap();
        }
        let st = enc.extent_stats().unwrap();
        assert_eq!(
            (st.sessions, st.slots, st.mapped - st.spare),
            (64, 16 + 36 + 25, 9)
        );
        for p in &plans {
            let low = *p.ladder.last().unwrap();
            assert!(enc.has_room(&session_config(&p.at(low), 0, 1)));
            enc.open(&session_config(&p.at(low), 0, 1)).unwrap();
        }
        let st = enc.extent_stats().unwrap();
        assert!(st.mapped - st.spare <= 13, "{st:?}");
    }

    /// A format one session of which does not fit an extent is refused at start with the
    /// numbers, and at a reload likewise. (Until 2026-12-03 a number of extents below what
    /// the programs need, `max_extents`, was refused too: there is no such number now.)
    #[test]
    fn extents_too_small_are_refused_at_start() {
        let plant = lineup(&[(8, "1080i")]);
        let plans = plans(&plant);
        let mut ext = plant.extents;
        ext.bytes = 32 << 20;
        for card in [false, true] {
            let e = extent_setup(&plans, ext, card).unwrap_err();
            assert!(e.contains("does not fit an extent of 32 MiB"), "{e}");
        }
        let limits = crate::reload::Limits {
            extent_bytes: 32 << 20,
        };
        let r: Vec<String> = limits.fit(&plant).iter().map(ToString::to_string).collect();
        assert!(
            r.len() == 1 && r[0].contains("does not fit an extent of 32 MiB"),
            "{r:?}"
        );
        // a plant of 480-line programs in such extents starts, and its slab is what its
        // formats need (a format that fits no extent is not counted)
        let sd = lineup(&[(4, "480i")]);
        let setup = extent_setup(&super::extent_tests::plans(&sd), ext, true).unwrap();
        assert!(setup.slab_len > 0 && setup.cap == 2048, "{setup:?}");
    }
}
