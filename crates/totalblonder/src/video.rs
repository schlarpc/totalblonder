//! The video hub (ARCHITECTURE §8): one thread owns the encoder's device and its `Engine`, with
//! one session per program. At each output tick it asks every due program's frame
//! provider for the picture of that presentation time, submits, ticks, and hands the access
//! units to the carriers with their times moved onto each carrier's STC.
//!
//! Timing (SPEC §5.2): frame `k` of a program is presented at `T_k = P0 + k · period`
//! (process time) and is submitted at `T_k − Δ`. The encoder's own clock is the 90 kHz value of
//! `T_k`, so an access unit's PTS and DTS map to the carrier's STC as `stc0 + 300 · t`.

use std::sync::Arc;
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};

use tb_convert::Rows;
use tb_device::ArenaSizes;
use tb_engine::Engine;
use tb_m2v_encoder::{Encoder, EncoderOptions, FrameSource, SessionConfig, SessionId};
use tb_mux::{VideoAu, VideoReconfig};
use tb_ts::Stc;

use crate::carrier::CarrierMsg;
use crate::config::{Format, ProgramPlan};
use crate::devconv::{self, ConvStats, DevConv, Part};
use crate::metrics::{Counter, Gauge};
use crate::overload::{Candidate, Governor, Step};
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
fn caption_carrier(format: Format) -> tb_timeline::captions::CaptionCarrier {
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
    /// Device memory a decoder worker takes for each input
    /// ([`crate::surface::worker_device_bytes`]).
    pub worker_bytes: u64,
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

/// A black picture (Y 16, chroma 128) in `out`, planar 4:2:0 of `w` x `h`.
fn black(out: &mut [u8], w: usize, h: usize) {
    let y = (w * h).min(out.len());
    out[..y].fill(16);
    out[y..].fill(128);
}

/// Queues the conversion of pictures on the card into the session's next input frame, and
/// gives the session the Active Format Description of where the picture lies. False: the
/// pictures cannot be converted (no conversion path, the session's batch is not set up, a
/// geometry the converter refuses, memory the device cannot read), and nothing was queued.
fn convert_on_card<D: SurfaceDevice>(
    eng: &mut Engine<D>,
    dc: Option<&mut DevConv>,
    sid: SessionId,
    format: Format,
    parts: &[Part],
    afd: &mut Option<tb_m2v_syntax::afd::ActiveFormat>,
) -> bool {
    let Some(dc) = dc else { return false };
    let Ok((planes, pitch)) = eng.enc().frame_target(sid) else {
        return false;
    };
    let Some(fit) = dc.add_picture(eng, format, &planes, pitch, parts) else {
        return false;
    };
    set_afd(eng, sid, devconv::active_format(&fit, format), afd);
    true
}

/// The statmux of the hub: one controller per carrier (SPEC §8.4).
pub struct StatmuxSetup {
    /// Settings.
    pub plan: crate::config::StatmuxPlan,
    /// Per carrier: the transport rate left for video.
    pub pools_ts: Vec<u64>,
    /// PCR interval, ms (for the transport overhead).
    pub pcr_ms: u64,
    /// Per carrier, its auto audio tracks: the pool grows by what they leave of their ceiling
    /// and shrinks before one is granted more (`crate::audio::CarrierFlex`).
    pub flex: Vec<std::sync::Arc<crate::audio::CarrierFlex>>,
}

/// A program's place in the hub.
pub struct HubSession {
    /// Index of its carrier in the plant.
    pub carrier: usize,
    /// The program.
    pub plan: ProgramPlan,
    /// Its carrier's STC offset.
    pub stc0: u64,
    /// Where its access units go.
    pub tx: SyncSender<CarrierMsg>,
    /// Its pictures.
    pub provider: Box<dyn FrameProvider>,
    /// Access units refused by a full carrier queue.
    pub dropped: Counter,
    /// Access units delivered.
    pub delivered: Counter,
    /// Captions to write into the pictures, if any.
    pub captioner: Option<Subtitles>,
    /// The program at each rung of its ladder (`plan` is the one it is on).
    pub ladder: Vec<ProgramPlan>,
    /// Its rung now (metric).
    pub rung_gauge: Gauge,
    /// Format switches (metric).
    pub switches: Counter,
    /// Encoder sessions of earlier formats still delivering their last access units.
    pub old_ids: Vec<SessionId>,
    /// The encoder's counters for this program (metrics).
    pub encoder: EncoderStats,
    /// The program's context (service, carrier, program, channel) for its wide events.
    pub ctx: tracing::Span,
}

/// A program's encoder counters, over every session it has had (SPEC §11.3 "Program").
#[derive(Debug, Clone, Default)]
pub struct EncoderStats {
    /// Pictures coded on the device.
    pub pictures: Counter,
    /// Repeats made on the host.
    pub repeats: Counter,
    /// Pictures given up by the deadline policy (the overload signal).
    pub shed: Counter,
    /// Pictures whose plan failed.
    pub failed: Counter,
    /// Key frame positions that carried a repeat.
    pub keys_missed: Counter,
    /// Bits of all access units.
    pub bits: Counter,
    /// The delivery rate in force, bit/s.
    pub rate: Gauge,
}

impl EncoderStats {
    /// Registers them under `labels`.
    pub fn register(&self, reg: &mut crate::control::Registry, labels: &[(&'static str, String)]) {
        use crate::control::Value::{Counter as C, Gauge as G};
        let l = || labels.to_vec();
        reg.add("encoder_pictures_total", l(), C(self.pictures.clone()));
        reg.add("encoder_repeats_total", l(), C(self.repeats.clone()));
        reg.add("encoder_shed_total", l(), C(self.shed.clone()));
        reg.add("encoder_failed_total", l(), C(self.failed.clone()));
        reg.add(
            "encoder_keys_missed_total",
            l(),
            C(self.keys_missed.clone()),
        );
        reg.add("encoder_bits_total", l(), C(self.bits.clone()));
        reg.add("encoder_rate_bps", l(), G(self.rate.clone()));
    }

    /// Adds what a session's counters gained since `last` (that session's values when last
    /// seen; zeros for a new session).
    fn update(&self, st: &tb_m2v_encoder::SessionStats, rate: u64, last: &mut [u64; 6]) {
        let now = [
            st.pictures,
            st.repeats,
            st.shed,
            st.failed,
            st.keys_missed,
            st.total_bits as u64,
        ];
        let c = [
            &self.pictures,
            &self.repeats,
            &self.shed,
            &self.failed,
            &self.keys_missed,
            &self.bits,
        ];
        for ((c, n), l) in c.iter().zip(now).zip(last.iter_mut()) {
            c.add(n.saturating_sub(*l));
            *l = n;
        }
        self.rate.set(rate);
    }
}

/// Step-down settings and what the hub needs to carry a switch out.
#[derive(Debug, Clone, Copy)]
pub struct OverloadSetup {
    /// When to step.
    pub plan: crate::config::OverloadPlan,
    /// PCR interval, ms (for the transport rate of the new format).
    pub pcr_ms: u64,
}

/// A program's subtitle file as captions, and the clock its cue times are on.
///
/// With a live input the times are the input's own: a cue at 10 s is shown with the picture
/// 10 s after the first one of the input's run ([`crate::surface::MediaAt`]), so the text
/// stays with the pictures it was written for when the input starts late, stalls, or is a
/// file that plays from its start again. Nothing is shown over the standby input or the
/// slate. A program without a live input counts the times from its own start.
pub struct Subtitles {
    cues: Vec<tb_captions::cue::Cue>,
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
}

impl Subtitles {
    /// How far the captioner's time may be from the picture's before it is set again, ms: more
    /// than the frames a frame clock repeats or drops, less than a viewer would notice.
    const SLACK_MS: i64 = 250;

    /// How far ahead of the captioner's time cues are given to it, ms: more than the 15 s a
    /// caption may be sent before it appears.
    const AHEAD_MS: i64 = 20_000;

    /// The `cc_data()` of the next picture, which shows the input's picture at `media` (none:
    /// the slate or the standby input) for `fields` field periods.
    pub fn picture(
        &mut self,
        media: Option<crate::surface::MediaAt>,
        fields: u8,
        top_first: Option<bool>,
        out: &mut Vec<u8>,
    ) {
        // A captioner starts on a CEA-608 field 1. Where the pictures do not say which field
        // is first (progressive), field 1 is every other field period from the program's
        // first: a new captioner waits for one, so the fields keep their turns.
        let on_field_1 = top_first.is_some() || !self.odd;
        if self.follow {
            self.feed();
            match media {
                Some(_) | None if !on_field_1 => {}
                Some(m) => {
                    let off = self.base + self.capt.position().0 - m.ms;
                    if self.run != Some(m.run) || off.abs() > Self::SLACK_MS {
                        tracing::info!(
                            program = self.service,
                            run = m.run,
                            at_ms = m.ms,
                            off_ms = off,
                            new_run = self.run != Some(m.run),
                            "subtitles: set to the input's time"
                        );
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
                self.feed();
            }
            None => {
                self.base = 0;
                self.fed = self.cues.len();
            }
        }
    }

    /// Gives the captioner the cues that start within [`Self::AHEAD_MS`] of its time. A file
    /// has hundreds of cues and this runs between two pictures: placing them all at once,
    /// each time the input starts, made every program of the server late for its tick.
    fn feed(&mut self) {
        use tb_captions::cue::Millis;
        let until = self.base + self.capt.position().0 + Self::AHEAD_MS;
        let n = self.cues[self.fed..].partition_point(|c| c.start.0 < until);
        if n == 0 {
            return;
        }
        let t0 = self.base;
        let cues: Vec<tb_captions::cue::Cue> = self.cues[self.fed..self.fed + n]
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

/// The captions of a program with a subtitle file: its cues on CC1 and CEA-708 service 1,
/// pop-on ([`Subtitles`] says on which clock). Parse errors and cues that cannot be sent in
/// time are logged.
pub fn captioner(p: &ProgramPlan) -> Option<Subtitles> {
    use tb_captions::schedule::{Aspect, CaptionerCfg, Presentation, Track};
    let path = p.subtitles.as_ref()?;
    let (n, d) = p.format.fps();
    let rate = tb_m2v_syntax::profile::frame_rate_code(n, d)
        .and_then(tb_captions::FieldRate::of_frame_rate_code)?;
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(path = %path.display(), "subtitles: {e}");
            return None;
        }
    };
    let vtt = text.trim_start_matches('\u{feff}').starts_with("WEBVTT");
    let parsed = if vtt {
        tb_captions::vtt::parse(&text)
    } else {
        tb_captions::srt::parse(&text)
    };
    let mut track = Track::primary(Presentation::PopOn);
    if let Some(t) = track.cea708.as_mut()
        && p.format.size().0 <= 720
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
    tracing::info!(path = %path.display(), cues = parsed.cues.len(), "subtitles loaded");
    let follow = p.live.is_some();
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
        fed: 0,
        odd: false,
    })
}

/// The encoder session of a program (SPEC §8.2): closed GOPs of 0.5 s, two B pictures, the
/// ceiling in the sequence header, the buffer at `D = vbv / max`, constant target.
pub fn session_config(p: &ProgramPlan, phase: u32, capacity: u32) -> SessionConfig {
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
        bitrate: p.max_bps,
        capacity,
        priority: p.priority,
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

/// Sessions' configurations, key frames staggered across the GOP (SPEC §8.4).
pub fn session_configs(plans: &[&ProgramPlan]) -> Vec<SessionConfig> {
    let n = plans.len().max(1) as u32;
    plans
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let same = plans.iter().filter(|q| q.format == p.format).count() as u32;
            let gop = p.format.gop();
            session_config(p, (i as u32 * gop / n) % gop, same)
        })
        .collect()
}

/// The arenas a set of sessions needs, measured by opening them in a probe encoder, with a
/// quarter more for batches made at run time, and for the conversion of live inputs'
/// pictures, if any, `conv_bytes` of the device arena, the scratch that goes with them, and
/// `stage_bytes` of both arenas.
pub fn arena_sizes(
    cfgs: &[SessionConfig],
    conv_bytes: u64,
    stage_bytes: u64,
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
        device: pad(HUGE - d) + conv_dev,
        host: pad(HUGE - h) + conv_host,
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
    /// Frame periods no picture was made for, because the hub was too far behind
    /// ([`MAX_BEHIND`]).
    pub skipped: Counter,
    /// The longest tick of the last second, microseconds.
    pub max_us: Gauge,
    /// The tick period, microseconds (the shortest frame period of the line-up).
    pub period_us: Gauge,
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

/// H.262 §6.2.2: `sequence_end_code`.
const SEQUENCE_END: [u8; 4] = [0, 0, 1, 0xB7];

fn finish<D: SurfaceDevice>(
    eng: &mut Engine<D>,
    sessions: &mut [HubSession],
    ids: &[SessionId],
) -> Result<(), String> {
    for &sid in ids {
        eng.enc_mut().close(sid).map_err(|e| e.to_string())?;
    }
    for _ in 0..64 {
        let done = ids
            .iter()
            .all(|&sid| eng.enc().is_closed(sid).unwrap_or(true));
        eng.tick(None).map_err(|e| e.to_string())?;
        for (i, s) in sessions.iter_mut().enumerate() {
            while let Some(au) = eng.enc_mut().take_output(ids[i]) {
                let mut data = au.data;
                if au.last {
                    data.extend_from_slice(&SEQUENCE_END);
                }
                let v = VideoAu {
                    data,
                    pts: Stc(s.stc0 + (au.pts.max(0) as u64) * 300),
                    dts: Stc(s.stc0 + (au.dts.max(0) as u64) * 300),
                    keyframe: au.keyframe,
                    reconfig: None,
                };
                match s.tx.try_send(CarrierMsg::Video(s.plan.index, v)) {
                    Ok(()) => s.delivered.inc(),
                    Err(_) => s.dropped.inc(),
                }
            }
        }
        if done {
            return Ok(());
        }
    }
    Err("sessions did not close".into())
}

struct Statmux {
    ctl: Vec<Option<tb_statmux::Controller>>,
    /// Per carrier: the flexible audio budget and its bookkeeping.
    flex: Vec<FlexState>,
    /// Session index of (carrier, program).
    sessions: Vec<Vec<usize>>,
    pcr_ms: u64,
    next_tick: u64,
}

fn run_commands(
    cmds: Vec<tb_statmux::Command>,
    carrier: usize,
    sm: &mut Statmux,
    sessions: &[HubSession],
    ids: &[SessionId],
    enc: &mut Encoder,
) {
    for c in cmds {
        match c {
            tb_statmux::Command::Encoder { program, bps } => {
                let Some(&si) = sm.sessions[carrier].get(program) else {
                    continue;
                };
                match enc.set_rate(ids[si], bps, false) {
                    Ok(t) => {
                        if let Some(ctl) = sm.ctl[carrier].as_mut() {
                            ctl.ticket(program, t);
                        }
                    }
                    Err(e) => tracing::warn!("statmux set_rate: {e}"),
                }
            }
            tb_statmux::Command::Mux { program, bps } => {
                let Some(&si) = sm.sessions[carrier].get(program) else {
                    continue;
                };
                let s = &sessions[si];
                let ts = s.plan.ts_bps_for(bps, sm.pcr_ms);
                if s.tx.try_send(CarrierMsg::VideoRate(program, ts)).is_err() {
                    tracing::error!("statmux: rate change not delivered (queue full)");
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
    down_since: Vec<Option<u64>>,
    /// The elementary pool asked of the controller last.
    requested: u64,
}

/// A track that dropped to a cheaper mode gives its rate back after this long (its frames at
/// the old rate have left the mux by then).
const FLEX_RELEASE: u64 = HZ;

/// The elementary pool of a transport pool.
fn pool_es(pool_ts: u64, overhead_ts: u64) -> u64 {
    pool_ts.saturating_sub(overhead_ts) * 184 / 188
}

impl FlexState {
    /// The transport pool when the auto tracks hold `rates`.
    fn pool_ts(&self, rates: impl Iterator<Item = u64>) -> u64 {
        let spare: u64 = self
            .flex
            .tracks
            .iter()
            .zip(rates)
            .map(|(t, r)| t.ceiling_ts.saturating_sub(r))
            .sum();
        self.base_ts + spare
    }

    /// One pass (SPEC §8.4): a track wanting less is granted less after [`FLEX_RELEASE`] and
    /// the pool grows; a track wanting more makes the pool shrink and is granted when the
    /// controller has reached the smaller pool.
    fn step(&mut self, ctl: &mut tb_statmux::Controller, now: u64) {
        use std::sync::atomic::Ordering::Relaxed;
        if self.flex.tracks.is_empty() {
            return;
        }
        let mut hold = Vec::with_capacity(self.flex.tracks.len());
        let mut ups = Vec::new();
        for (k, t) in self.flex.tracks.iter().enumerate() {
            let (w, mut g) = (t.want_ts.load(Relaxed), t.granted_ts.load(Relaxed));
            if w < g {
                let since = *self.down_since[k].get_or_insert(now);
                if now >= since + FLEX_RELEASE {
                    tracing::info!(
                        program = t.program + 1,
                        track = t.track + 1,
                        "audio rate given back to video: {} -> {} bit/s (transport)",
                        g,
                        w
                    );
                    t.granted_ts.store(w, Relaxed);
                    g = w;
                    self.down_since[k] = None;
                }
            } else {
                self.down_since[k] = None;
            }
            if w > g {
                ups.push(k);
            }
            hold.push(w.max(g));
        }
        let target = pool_es(self.pool_ts(hold.into_iter()), self.overhead_ts);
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
                let t = &self.flex.tracks[k];
                let w = t.want_ts.load(Relaxed);
                tracing::info!(
                    program = t.program + 1,
                    track = t.track + 1,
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
    let n = setup.pools_ts.len();
    let mut sm = Statmux {
        ctl: Vec::new(),
        flex: Vec::new(),
        sessions: vec![Vec::new(); n],
        pcr_ms: setup.pcr_ms,
        next_tick: 0,
    };
    for (si, s) in sessions.iter().enumerate() {
        if let Some(v) = sm.sessions.get_mut(s.carrier) {
            if v.len() <= s.plan.index {
                v.resize(s.plan.index + 1, usize::MAX);
            }
            v[s.plan.index] = si;
        }
    }
    for (c, pool_ts) in setup.pools_ts.iter().enumerate() {
        let progs: Vec<&HubSession> = sm.sessions[c]
            .iter()
            .filter_map(|&i| sessions.get(i))
            .collect();
        if progs.is_empty() {
            sm.ctl.push(None);
            sm.flex.push(FlexState {
                flex: Default::default(),
                base_ts: *pool_ts,
                overhead_ts: 0,
                down_since: Vec::new(),
                requested: 0,
            });
            continue;
        }
        // Elementary pool: the transport pool less each program's fixed overhead, at 184/188.
        let overhead: u64 = progs
            .iter()
            .map(|s| s.plan.ts_bps_for(0, setup.pcr_ms) + 1)
            .sum();
        let mut flex = FlexState {
            flex: setup.flex.get(c).cloned().unwrap_or_default(),
            base_ts: *pool_ts,
            overhead_ts: overhead,
            down_since: Vec::new(),
            requested: 0,
        };
        flex.down_since = vec![None; flex.flex.tracks.len()];
        // The pool starts with what the auto tracks leave of their ceilings.
        let start_ts = flex.pool_ts(
            flex.flex
                .tracks
                .iter()
                .map(|t| t.granted_ts.load(std::sync::atomic::Ordering::Relaxed)),
        );
        let pool_es = pool_es(start_ts, overhead);
        flex.requested = pool_es;
        let params: Vec<tb_statmux::ProgramParams> = progs
            .iter()
            .map(|s| tb_statmux::ProgramParams {
                min_bps: s.plan.min_bps,
                max_bps: s.plan.max_bps,
                weight: s.plan.weight,
            })
            .collect();
        let cfg = tb_statmux::Config {
            pool_bps: pool_es,
            alpha: setup.plan.alpha,
            max_step: setup.plan.max_step,
            hysteresis: setup.plan.hysteresis,
            smoothing: 0.3,
            delay: HZ / 2,
        };
        let (ctl, _) = tb_statmux::Controller::new(cfg, &params)
            .map_err(|e| format!("statmux carrier {c}: {e}"))?;
        sm.ctl.push(Some(ctl));
        sm.flex.push(flex);
    }
    Ok(sm)
}

/// The film assembler's settings for a format. Pictures shown for other than one frame period
/// carry repeat_first_field, which only some sequences may use (H.262 §8.2.1, Table 8-7): an
/// interlaced one from 25 Hz, a progressive one at 59.94 or 60 Hz. For any other format
/// (1080p at 29.97) film mode makes one-period pictures, which the encoder always accepts;
/// a longer one would be refused there and its display time lost to the session's clock.
fn film_cfg(format: crate::config::Format) -> tb_timeline::film::FilmCfg {
    let (fn_, fd) = format.fps();
    let three = tb_m2v_syntax::profile::frame_rate_code(fn_, fd).is_some_and(|frc| {
        tb_m2v_syntax::profile::repeat_first_field_allowed(frc, !format.interlaced())
    });
    tb_timeline::film::FilmCfg {
        interlaced: format.interlaced(),
        top_first: format.interlaced(),
        three,
    }
}

/// Gives a session the Active Format Description `af` for the frames submitted from now on,
/// if it is not what it has.
fn set_afd<D: SurfaceDevice>(
    eng: &mut Engine<D>,
    sid: SessionId,
    af: tb_m2v_syntax::afd::ActiveFormat,
    cur: &mut Option<tb_m2v_syntax::afd::ActiveFormat>,
) {
    if *cur == Some(af) {
        return;
    }
    match eng.enc_mut().set_active_format(sid, Some(af)) {
        Ok(()) => *cur = Some(af),
        Err(e) => tracing::warn!("active format: {e}"),
    }
}

/// Runs the hub until the clock stops. Returns why it ended.
pub fn run<D: SurfaceDevice>(
    mut eng: Engine<D>,
    mut sessions: Vec<HubSession>,
    timing: HubTiming,
    statmux: Option<StatmuxSetup>,
    overload: Option<OverloadSetup>,
    card: Option<CardSetup>,
    clock: &dyn Clock,
) -> Result<(), String> {
    let plans: Vec<&ProgramPlan> = sessions.iter().map(|s| &s.plan).collect();
    let cfgs = session_configs(&plans);
    let mut ids: Vec<SessionId> = Vec::new();
    for c in &cfgs {
        ids.push(
            eng.enc_mut()
                .open(c)
                .map_err(|e| format!("open session: {e}"))?,
        );
    }
    // Pictures on the card: the conversion path's memory, and the hub's answer to the decoder
    // threads, which wait for it before they start their workers. The batches are set up on
    // the device first: a picture converted into a batch's planes before that would be wiped.
    let mut dc: Option<DevConv> = None;
    if let Some(c) = card {
        let mode = match eng.settle() {
            Ok(()) => {
                dc = DevConv::new(&mut eng, c.conv_bytes, c.stage_bytes, c.stats);
                match dc.as_mut() {
                    Some(d) if c.keep => d.shares_mut().export_regions(
                        eng.dev_mut(),
                        c.decoders,
                        c.region_bytes,
                        c.worker_bytes,
                    ),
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
        c.regions.publish(mode);
    }
    // The tick is the shortest frame period; slower programs are due every `every` ticks.
    let period = |f: Format| {
        let (n, d) = f.fps();
        HZ * u64::from(d) / u64::from(n)
    };
    // (over every format a program may step to: the tick must divide them all)
    let tick = sessions
        .iter()
        .flat_map(|s| s.ladder.iter().map(|p| p.format).chain([s.plan.format]))
        .map(period)
        .min()
        .unwrap_or(HZ / 30);
    let mut every: Vec<u64> = sessions
        .iter()
        .map(|s| period(s.plan.format) / tick)
        .collect();
    // Step-down: GOP phases kept across switches, batch capacities per format (every program
    // that may use it), the governor, and the switches in progress.
    let phases: Vec<u32> = cfgs.iter().map(|c| c.gop_phase).collect();
    let capacity_of = {
        let mut v: Vec<(Format, u32)> = Vec::new();
        for s in &sessions {
            for p in &s.ladder {
                match v.iter_mut().find(|(f, _)| *f == p.format) {
                    Some((_, n)) => *n += 1,
                    None => v.push((p.format, 1)),
                }
            }
        }
        move |f: Format| v.iter().find(|(g, _)| *g == f).map_or(1, |(_, n)| *n)
    };
    let mut gov = overload
        .as_ref()
        .filter(|o| o.plan.enabled && sessions.iter().any(|s| s.ladder.len() > 1))
        .map(|o| Governor::new(o.plan, sessions.len(), timing.p0));
    let mut next_sample = timing.p0 + HZ;
    // the encoder counters: each session's values when last copied out
    let mut next_stats = timing.p0 + HZ;
    let mut enc_last: Vec<[u64; 6]> = vec![[0; 6]; sessions.len()];
    // old sessions still delivering their last access units
    let mut closing: Vec<SessionId> = Vec::new();
    // per program: the tick index at which its new session starts, while switching
    let mut resume: Vec<Option<u64>> = vec![None; sessions.len()];
    // per program: the mux parameters to send with the new session's first access unit
    let mut reconfig: Vec<Option<VideoReconfig>> = vec![None; sessions.len()];
    // The statmux: controllers made, their starting rates set before the first picture.
    let mut sm = match &statmux {
        Some(setup) => Some(statmux_setup(setup, &sessions)?),
        None => None,
    };
    if let Some(sm) = sm.as_mut() {
        for c in 0..sm.ctl.len() {
            let Some(ctl) = sm.ctl[c].as_ref() else {
                continue;
            };
            let n = sm.sessions[c].len();
            let mut cmds = Vec::new();
            for i in 0..n {
                if let Some((e, m)) = ctl.rates(i) {
                    cmds.push(tb_statmux::Command::Mux { program: i, bps: m });
                    cmds.push(tb_statmux::Command::Encoder { program: i, bps: e });
                }
            }
            run_commands(cmds, c, sm, &sessions, &ids, eng.enc_mut());
        }
    }
    let mut first = vec![true; sessions.len()];
    // The Active Format Description each session writes, as last given to the encoder.
    let mut afd: Vec<Option<tb_m2v_syntax::afd::ActiveFormat>> = vec![None; sessions.len()];
    let mut cc: Vec<u8> = Vec::with_capacity(96);
    // Film mode: per session the assembler of display units (fields of an interlaced output,
    // frame periods of a progressive one) into pictures with their display durations.
    let mut film: Vec<Option<tb_timeline::film::Assembler<FieldSrc>>> = sessions
        .iter()
        .map(|s| {
            s.plan
                .film
                .then(|| tb_timeline::film::Assembler::new(film_cfg(s.plan.format)))
        })
        .collect();
    // Which rows of which picture make each frame of a program that is not in film mode.
    let mut chans: Vec<tb_timeline::select::Channel> =
        sessions.iter().map(|s| channel(s.plan.format)).collect();
    let mut units: Vec<tb_timeline::film::Unit<FieldSrc>> = Vec::new();
    // The live input's own captions on their way into each program that carries them
    // (`captions = true`, no subtitle file), and the feed they are of.
    let mut carried: Vec<Option<(tb_timeline::captions::CaptionCarrier, i64)>> =
        sessions.iter().map(|_| None).collect();
    timing.stats.period_us.set(tick / 27);
    let mut tick_max_us = 0u64;
    let mut k: u64 = 0;
    // The hub is making up frame periods it missed ([`MAX_BEHIND`]).
    let mut catching = false;
    loop {
        let t = timing.p0 + k * tick;
        let wake = t.saturating_sub(timing.delay);
        if !clock.sleep_until(wake) || timing.end.is_some_and(|e| t >= e) {
            return finish(&mut eng, &mut sessions, &ids);
        }
        // (in real time only: an offline run's clock waits for the hub)
        if timing.epoch.is_some() {
            let behind = clock.now().saturating_sub(wake) / tick;
            if !catching && behind > MAX_BEHIND {
                catching = true;
                timing.stats.skipped.add(behind);
                tracing::warn!(
                    frame_periods = behind,
                    behind_ms = behind * tick / 27_000,
                    "the video hub was behind its clock: the frame periods it missed are repeats"
                );
                for &sid in &ids {
                    let _ = eng.enc_mut().hold(sid, true);
                }
            } else if catching && behind == 0 {
                catching = false;
                for &sid in &ids {
                    let _ = eng.enc_mut().hold(sid, false);
                }
            }
        }
        let woke = Instant::now();
        let mut any = !closing.is_empty();
        // The programs take turns at being first: what a tick has only so much of (the upload
        // of pictures in host memory) does not always run out for the same ones.
        let turn = (k % sessions.len().max(1) as u64) as usize;
        for i in (turn..sessions.len()).chain(0..turn) {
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
            let sid = ids[i];
            let format = s.plan.format;
            let (w, h) = format.size();
            let il = format.interlaced();
            let scene = s.provider.scene(t);
            // The input's captions of every frame since the last frame period go to the
            // carrier, which hands them out at the program's rate. A carrier is of one feed:
            // another feed's frame indices start anew.
            if s.plan.source_captions
                && let Scene::Live { now, cc: fresh, .. } = &scene
            {
                let feed = now.idx >> 48;
                if carried[i].as_ref().is_none_or(|(_, f)| *f != feed) {
                    carried[i] = Some((caption_carrier(format), feed));
                }
                if let Some((carrier, _)) = carried[i].as_mut() {
                    for (idx, bytes) in fresh {
                        carrier.push(*idx, bytes);
                    }
                }
            }
            // The slate into the session's host buffer, for a frame that shows it.
            let slate = |eng: &mut Engine<D>,
                         provider: &mut dyn FrameProvider,
                         afd: &mut Option<tb_m2v_syntax::afd::ActiveFormat>,
                         whole: bool|
             -> Result<bool, String> {
                set_afd(eng, sid, tb_m2v_syntax::afd::ActiveFormat::FULL, afd);
                let buf = eng.enc().frame_buffer(sid).map_err(|e| e.to_string())?;
                let out = buf
                    .of_mut(eng.host_mut())
                    .ok_or("frame buffer outside the host arena")?;
                Ok(provider.slate(t, out, whole))
            };
            // What to give the encoder when a picture cannot be converted: the frame before
            // again, or black for a session's first frame, which cannot be a repeat.
            let instead = |eng: &mut Engine<D>, first: bool| -> Result<FrameSource, String> {
                if !first {
                    return Ok(FrameSource::Again);
                }
                let buf = eng.enc().frame_buffer(sid).map_err(|e| e.to_string())?;
                let out = buf
                    .of_mut(eng.host_mut())
                    .ok_or("frame buffer outside the host arena")?;
                black(out, w as usize, h as usize);
                Ok(FrameSource::Host)
            };
            if let Some(asm) = film[i].as_mut() {
                // Film mode: this frame period's units to the assembler; a picture when one
                // is decided (none in one tick of five with 3:2: nothing is due).
                let upf: u64 = if il { 2 } else { 1 };
                units.clear();
                film_units(format, &scene, t / HZ, &mut units);
                for u in units.drain(..) {
                    asm.push(u);
                }
                let Some(pic) = asm.pull() else { continue };
                let shown = tb_m2v_encoder::Shown {
                    units: pic.units,
                    top_first: pic.top_first,
                    progressive: pic.progressive,
                };
                let first_unit = &pic.first().data;
                let second_unit = pic.second().map(|u| &u.data);
                let src = if (pic.again || catching) && !first[i] {
                    FrameSource::Again
                } else if first_unit.pic.is_none() && second_unit.is_none_or(|d| d.pic.is_none()) {
                    // the slate
                    slate(&mut eng, s.provider.as_mut(), &mut afd[i], true)?;
                    FrameSource::Host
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
                    if convert_on_card(&mut eng, dc.as_mut(), sid, format, &parts, &mut afd[i]) {
                        FrameSource::Device { progressive }
                    } else {
                        instead(&mut eng, first[i])?
                    }
                };
                first[i] = false;
                let (fn_, fd) = format.fps();
                let pts90 = (timing.p0 / 300) as i64
                    + (i128::from(pic.start) * 90_000 * i128::from(fd)
                        / (i128::from(fn_) * i128::from(upf as u8))) as i64;
                cc.clear();
                if let Some(capt) = s.captioner.as_mut() {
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
                    capt.picture(media, (count / 10) as u8, tf, &mut cc);
                } else if let Some((carrier, _)) = carried[i].as_mut() {
                    // up to the newest frame the picture shows (the slate: whatever waits)
                    let newest = first_unit.idx.max(second_unit.map_or(-1, |d| d.idx));
                    let up_to = if newest >= 0 { newest } else { i64::MAX };
                    carrier.take_shown(up_to, pic.units, il.then_some(pic.top_first), &mut cc);
                }
                if let Err(e) = eng.enc_mut().submit_shown(sid, src, pts90, &cc, shown) {
                    // (captions the encoder refuses must not cost the picture)
                    if cc.is_empty()
                        || eng
                            .enc_mut()
                            .submit_shown(sid, src, pts90, &[], shown)
                            .is_err()
                    {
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
                _ if catching && !first[i] => FrameSource::Again,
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
                    if parts.len() == jobs.len()
                        && convert_on_card(&mut eng, dc.as_mut(), sid, format, &parts, &mut afd[i])
                    {
                        FrameSource::Device { progressive }
                    } else {
                        instead(&mut eng, first[i])?
                    }
                }
                (Scene::Live { .. }, Decision::Again) if !first[i] => FrameSource::Again,
                (Scene::Live { .. }, _) => instead(&mut eng, first[i])?,
                (Scene::Slate, d) => {
                    // (the selection's own slate is a device copy; this slate is drawn on
                    // the host, whole when the program has just come to it)
                    let whole = first[i] || matches!(d, Decision::Slate { copy: true });
                    if slate(&mut eng, s.provider.as_mut(), &mut afd[i], whole)? || whole {
                        FrameSource::Host
                    } else {
                        FrameSource::Again
                    }
                }
            };
            first[i] = false;
            let pts90 = (t / 300) as i64;
            cc.clear();
            if let Some(capt) = s.captioner.as_mut()
                && let Ok(sh) = eng.enc().ordinary(sid)
            {
                let (n, d) = format.fps();
                let frc = tb_m2v_syntax::profile::frame_rate_code(n, d).unwrap_or(4);
                let (count, _) = tb_m2v_syntax::captions::shown_counts(frc, sh.units, sh.units);
                let tf = il.then_some(sh.top_first);
                let media = match &scene {
                    Scene::Live { now, .. } if now.idx >> 48 == 0 => now.pic.media,
                    _ => None,
                };
                capt.picture(media, (count / 10) as u8, tf, &mut cc);
            } else if let Some((carrier, _)) = carried[i].as_mut() {
                carrier.take(shown_idx, &mut cc);
            }
            if let Err(e) = eng.enc_mut().submit(sid, src, pts90, &cc) {
                // (captions the encoder refuses must not cost the picture)
                if cc.is_empty() || eng.enc_mut().submit(sid, src, pts90, &[]).is_err() {
                    tracing::warn!(program = s.plan.service, "submit: {e}");
                }
            }
        }
        if any {
            // The deadline: 85 % of a tick after the wake (SPEC §14.x "typical" budget).
            let deadline = timing.epoch.map(|e| {
                e + Duration::from_nanos(
                    ((u128::from(wake) + u128::from(tick) * 85 / 100) * 1000 / 27) as u64,
                )
            });
            let began = Instant::now();
            // the conversions of pictures on the card run ahead of the tick's kernels
            let conv = dc.as_mut().and_then(|d| d.submit(&mut eng));
            let submitted = Instant::now();
            if let Err(e) = eng.tick(deadline) {
                tracing::error!("video tick: {e}");
            }
            let encoded = Instant::now();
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
                    period_us = tick / 27,
                    // TODO: not explained at 50 programs on nixark: 5 to 55 of these an hour, each
                    // with `woke_late_us` of 5 to 9 ms (the thread is SCHED_FIFO and was simply not
                    // run) and a few dozen pictures not coded. Nothing in the server happens at
                    // those times. The machine is a KVM guest that shares its cores (Plex, jellyfin);
                    // that it is the host has been assumed, not shown (`perf sched` on the guest, steal
                    // time in /proc/stat around a late tick).
                    "video tick ended after its deadline"
                );
            }
            tick_max_us = tick_max_us.max(us);
            for (i, s) in sessions.iter_mut().enumerate() {
                while let Some(au) = eng.enc_mut().take_output(ids[i]) {
                    if let Some(ctl) = sm
                        .as_mut()
                        .and_then(|m| m.ctl.get_mut(s.carrier))
                        .and_then(Option::as_mut)
                    {
                        let unit = if s.plan.format.interlaced() {
                            period(s.plan.format) / 2
                        } else {
                            period(s.plan.format)
                        };
                        ctl.access_unit(
                            s.plan.index,
                            au.bits,
                            au.avg_q,
                            u64::from(au.units) * unit,
                            (au.dts.max(0) as u64) * 300,
                            au.rate_ticket,
                        );
                        ctl.set_slate(s.plan.index, s.provider.on_slate());
                    }
                    let v = VideoAu {
                        data: au.data,
                        pts: Stc(s.stc0 + (au.pts.max(0) as u64) * 300),
                        dts: Stc(s.stc0 + (au.dts.max(0) as u64) * 300),
                        keyframe: au.keyframe,
                        reconfig: reconfig[i].take(),
                    };
                    match s.tx.try_send(CarrierMsg::Video(s.plan.index, v)) {
                        Ok(()) => s.delivered.inc(),
                        Err(_) => s.dropped.inc(),
                    }
                }
            }
            // The old sessions of programs that switched: their last access units, the last
            // with sequence_end_code, then they go.
            let mut still = Vec::new();
            for sid in std::mem::take(&mut closing) {
                let owner = sessions.iter().position(|s| s.old_ids.contains(&sid));
                while let Some(au) = eng.enc_mut().take_output(sid) {
                    let Some(s) = owner.and_then(|o| sessions.get(o)) else {
                        continue;
                    };
                    let mut data = au.data;
                    if au.last {
                        data.extend_from_slice(&SEQUENCE_END);
                    }
                    let v = VideoAu {
                        data,
                        pts: Stc(s.stc0 + (au.pts.max(0) as u64) * 300),
                        dts: Stc(s.stc0 + (au.dts.max(0) as u64) * 300),
                        keyframe: au.keyframe,
                        reconfig: None,
                    };
                    match s.tx.try_send(CarrierMsg::Video(s.plan.index, v)) {
                        Ok(()) => s.delivered.inc(),
                        Err(_) => s.dropped.inc(),
                    }
                }
                if eng.enc().is_closed(sid).unwrap_or(true) {
                    let _ = eng.enc_mut().release(sid);
                    if let Some(s) = owner.and_then(|o| sessions.get_mut(o)) {
                        s.old_ids.retain(|&x| x != sid);
                    }
                } else {
                    still.push(sid);
                }
            }
            closing = still;
        }
        // The statmux: lowerings complete as the mux reaches them; allocation once per 0.5 s.
        if let Some(m) = sm.as_mut() {
            let tick_now = wake >= m.next_tick;
            if tick_now {
                m.next_tick = wake + HZ / 2;
            }
            for c in 0..m.ctl.len() {
                let cmds = match m.ctl[c].as_mut() {
                    Some(ctl) if tick_now => ctl.tick(wake),
                    Some(ctl) => ctl.poll(wake),
                    None => continue,
                };
                if !cmds.is_empty() {
                    run_commands(cmds, c, m, &sessions, &ids, eng.enc_mut());
                }
                // After the commands: a grant is made only once the mux has been lowered.
                if let (Some(ctl), Some(f)) = (m.ctl[c].as_mut(), m.flex.get_mut(c)) {
                    f.step(ctl, wake);
                }
            }
        }
        // The encoder's counters, once a second.
        if wake >= next_stats {
            next_stats = wake + HZ;
            timing.stats.max_us.set(std::mem::take(&mut tick_max_us));
            for (i, s) in sessions.iter().enumerate() {
                if let Ok(sn) = eng.enc().snapshot(ids[i]) {
                    s.encoder.update(&sn.stats, sn.rate, &mut enc_last[i]);
                }
            }
        }
        // Step-down: once a second, the counters to the governor, and its decision carried out.
        if let (Some(g), Some(setup)) = (gov.as_mut(), overload.as_ref())
            && wake >= next_sample
        {
            next_sample = wake + HZ;
            for (i, sid) in ids.iter().enumerate() {
                if resume[i].is_none()
                    && let Ok(sn) = eng.enc().snapshot(*sid)
                {
                    g.sample(wake, i, sn.stats.shed, sn.stats.pictures + sn.stats.repeats);
                }
            }
            let cands: Vec<Candidate> = sessions
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    let (w, h) = s.plan.format.size();
                    let (n, d) = s.plan.format.fps();
                    Candidate {
                        priority: s.plan.priority,
                        rung: s.plan.rung.get(),
                        rungs: s.ladder.len(),
                        mbs: u64::from(w.div_ceil(16) * h.div_ceil(16)) * u64::from(n)
                            / u64::from(d),
                        switching: resume[i].is_some(),
                    }
                })
                .collect();
            if let Some(step) = g.decide(wake, &cands) {
                let (i, to) = match step {
                    Step::Down(i) => (i, sessions[i].plan.rung.get() + 1),
                    Step::Up(i) => (i, sessions[i].plan.rung.get().saturating_sub(1)),
                };
                // the new session first: if it cannot be opened, nothing changes
                let new_plan = sessions[i].ladder[to].clone();
                let cfg = session_config(&new_plan, phases[i], capacity_of(new_plan.format));
                let down = matches!(step, Step::Down(_));
                let step_ev = tb_telemetry::Wide::child_of(&sessions[i].ctx, "video.step")
                    .with("direction", if down { "down" } else { "up" })
                    .with("from", sessions[i].plan.format.name())
                    .with("to", new_plan.format.name())
                    .with("rung", to);
                step_ev.level(if down {
                    tracing::Level::WARN
                } else {
                    tracing::Level::INFO
                });
                match eng.enc_mut().open(&cfg) {
                    Err(e) => {
                        step_ev.error(format!("the new session was refused: {e}"));
                    }
                    Ok(new_sid) => {
                        let s = &mut sessions[i];
                        enc_last[i] = [0; 6];
                        let old = std::mem::replace(&mut ids[i], new_sid);
                        if let Err(e) = eng.enc_mut().close(old) {
                            tracing::warn!("closing the old session: {e}");
                        }
                        s.old_ids.push(old);
                        closing.push(old);
                        // the rate the new stream starts at, and its mux parameters
                        let es = match sm
                            .as_mut()
                            .and_then(|m| m.ctl.get_mut(s.carrier))
                            .and_then(Option::as_mut)
                        {
                            Some(ctl) => ctl
                                .restart(
                                    s.plan.index,
                                    tb_statmux::ProgramParams {
                                        min_bps: new_plan.min_bps,
                                        max_bps: new_plan.max_bps,
                                        weight: new_plan.weight,
                                    },
                                )
                                .unwrap_or(new_plan.min_bps),
                            None => new_plan.max_bps,
                        };
                        if es != new_plan.max_bps
                            && let Err(e) = eng.enc_mut().set_rate(new_sid, es, false)
                        {
                            tracing::warn!("step: set_rate: {e}");
                        }
                        let d_new = new_plan.vbv_bits * HZ / new_plan.max_bps;
                        reconfig[i] = Some(VideoReconfig {
                            rx_bps: new_plan.format.rx_bps(),
                            buffer_delay: d_new,
                            rate_bps: new_plan.ts_bps_for(es, setup.pcr_ms),
                            codec: tb_mux::VideoCodec::Mpeg2,
                            mb: None,
                        });
                        // The gap: the new stream's first picture enters the decoder's buffer
                        // no earlier than its DTS − D (the mux's rule), which must not come
                        // before the old stream's last DTS (at most the time just submitted):
                        // D, two frame periods between the first PTS and DTS, and one more.
                        let per = period(new_plan.format);
                        let ev = (per / tick).max(1);
                        let after = (d_new + 3 * per).div_ceil(tick);
                        resume[i] = Some((k + after + 1).div_ceil(ev) * ev);
                        every[i] = ev;
                        afd[i] = None;
                        chans[i] = channel(new_plan.format);
                        carried[i] = None;
                        film[i] = new_plan
                            .film
                            .then(|| tb_timeline::film::Assembler::new(film_cfg(new_plan.format)));
                        let (w, h) = new_plan.format.size();
                        let (fn_, fd) = new_plan.format.fps();
                        s.provider.reformat(
                            w,
                            h,
                            crate::source::Cadence {
                                p0: timing.p0,
                                period: HZ * u64::from(fd) / u64::from(fn_),
                                gop: new_plan.format.gop(),
                                phase: phases[i],
                                delay: timing.delay,
                                units: if new_plan.format.interlaced() { 2 } else { 1 },
                            },
                        );
                        step_ev.set("start_bps", es);
                        s.plan = new_plan;
                        s.plan.rung.set(to);
                        s.rung_gauge.set(to as u64);
                        s.switches.inc();
                        g.reset(i);
                    }
                }
                step_ev.emit();
            }
        }
        k += 1;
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
        let flex = Arc::new(CarrierFlex {
            tracks: vec![FlexTrack::new(0, 0, FIVE_ONE, STEREO)],
        });
        let mut f = FlexState {
            flex,
            base_ts: 30_000_000,
            overhead_ts: 0,
            down_since: vec![None],
            requested: 0,
        };
        f.requested = pool_es(f.pool_ts([STEREO].into_iter()), 0);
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
        let (ctl, _) = tb_statmux::Controller::new(cfg, &[p, p]).unwrap();
        (f, ctl)
    }

    /// Video uses all of the pool: a wider mode waits until the controller has made room.
    #[test]
    fn a_wider_mode_waits_for_the_room() {
        let (mut f, mut ctl) = setup(50_000_000);
        let flex = f.flex.clone();
        let t = &flex.tracks[0];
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
        let t = &flex.tracks[0];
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
}

#[cfg(test)]
mod film_tests {
    use super::film_cfg;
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
}

#[cfg(test)]
mod subtitle_tests {
    use super::*;
    use crate::surface::MediaAt;
    use tb_captions::cue::{Cue, Millis};
    use tb_captions::schedule::{CaptionerCfg, Presentation, Track};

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
            s.picture(media(k), fields, (fields == 2).then_some(true), &mut out);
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
}
