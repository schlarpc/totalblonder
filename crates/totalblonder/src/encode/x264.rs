//! H.264 from libx264 in a sandboxed worker process (`tb-encworker`, through
//! `tb-encoder-client`): one worker per program and stream. libx264 is never in the server.
//!
//! **Pictures.** The worker takes planar 8-bit 4:2:0 in host memory. Each program has one
//! picture of its largest format in the host arena of the hub's device ([`Pictures`]): the
//! slate is drawn there, black is written there, and a picture of a live input is converted
//! on the card by the same kernels as for MPEG-2 (`crate::devconv`: size, aspect with bars,
//! fields, color) into the program's planes on the card, then downloaded into it with the
//! conversion plan. A repeat is that picture again. One copy goes from there into a slot of
//! the worker's shared memory. A converted picture is sent after the tick that converted it.
//!
//! **Timing.** Pictures are sent with the program's 90 kHz time; the client computes every
//! DTS from them (R pictures earlier on the same grid), so the stream's times are exact. The
//! encoder holds back at most what Δ leaves it (`config::h264_latency_ms`).
//!
//! **Film mode.** The hub decides how long each picture is shown (`Shown`: two or three
//! fields, one to three frame periods, `tb_timeline::film`), as for MPEG-2; the picture goes
//! to the worker with that `pic_struct` (H.264 Table D-1: 5 and 6 where MPEG-2 has
//! repeat_first_field on an interlaced frame, 7 and 8 where it has it on a progressive one),
//! and the receiver repeats the field or the frame. Each access unit counts the display units
//! of its `pic_struct` for the statmux. The first field of each picture must follow the last
//! field of the one before (H.264 §D.2.3). The hub's pictures do, but a picture this encoder
//! gave up (no free slot) or lost to a failure leaves a gap, after which the next picture may
//! start with the wrong field: it is then shown for one field more or less, starting a field
//! earlier (into the gap) or later, so that it keeps its end and the field order goes on
//! ([`refit`]); its captions then carry the `cc_count` of its new length ([`refit_cc`]).
//!
//! **Side data.** Captions (A/53 `cc_data()`), the Active Format Description and bar data go
//! in user_data_registered_itu_t_t35 SEI messages of every picture (SCTE 128-1 §8.1, §8.2,
//! Tables 12-18), as the MPEG-2 path writes them in its user data.
//!
//! **Rate.** No HRD is signaled, so the statmux may change the cap at any picture
//! (`RateCap` at D = 0.5 s). An access unit reports the newest ticket at its submission; a
//! lowering is complete when one with the lowering's ticket or a newer one is out, so the
//! first such access unit is reported with the lowering's ticket.
//!
//! **Failures.** The worker's crashes, hangs and lies are the client's to find; the program
//! loses the pictures in flight (the mux shows the last one), and the next worker starts with
//! an IDR picture. Pictures the worker has no slot for are given up and counted as shed: the
//! sign of an encoder that cannot keep up, which the overload governor reads.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use tb_device::{DevBuf, HostBuf};
use tb_encoder_client::proto::params::RateCap;
use tb_encoder_client::{
    AccessUnit, Encoder, EncoderPool, Event, Latency, PicStruct, RateTicket, Sei, SubmitError,
};
use tb_m2v_encoder::Shown;
use tb_m2v_syntax::afd::{ActiveFormat, Bars};

use super::{Codec, Coded, Counters, Cx, Frame, ProgramEncoder};
use crate::config::{Format, ProgramPlan};
use crate::devconv::{self, Part};
use crate::surface::SurfaceDevice;
use crate::video::{EncoderStats, FrameProvider};

/// H.264 §7.4.1.2.3: `end_of_seq_rbsp()`, nal_ref_idc 0, nal_unit_type 10.
const END_OF_SEQ: [u8; 1] = [0x0A];

/// SEI payloadType 4: user_data_registered_itu_t_t35 (H.264 §D.1.6).
const SEI_T35: u8 = 4;

/// A program's picture memory for its H.264 encoder: one picture of its largest format,
/// planar 4:2:0 without padding, in the host arena, and where it is converted on the card.
#[derive(Debug, Clone, Copy)]
pub struct Pictures {
    /// In the host arena.
    pub host: HostBuf,
    /// On the card (`None` without a conversion path: no live inputs).
    pub dev: Option<DevBuf>,
}

impl Pictures {
    /// Bytes of a picture of `f`.
    pub fn bytes(f: Format) -> u64 {
        let (w, h) = f.size();
        u64::from(w) * u64::from(h) * 3 / 2
    }
}

/// What the picture memory holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Holds {
    /// Nothing known.
    Nothing,
    /// The slate, as drawn last.
    Slate,
    /// Something else: the slate must be drawn whole.
    Other,
}

/// A converted picture, sent once its tick has downloaded it.
#[derive(Debug)]
struct Waiting {
    pts: i64,
    shown: PicStruct,
    afd: ActiveFormat,
    cc: Vec<u8>,
}

/// How an H.264 encoder's stream starts right after another one (a switch, SPEC §12.1): no
/// byte of it is delivered before the old stream's last DTS, and its first picture is
/// removed `delay` after that, not its whole buffer delay D after.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Start {
    /// Its rate (elementary, bit/s): the statmux's for it, or its ceiling.
    pub rate_bps: u64,
    /// The mux's delivery rate for it (transport, bit/s).
    pub ts_bps: u64,
    /// From the time its bytes may first be delivered to its first DTS, 27 MHz ticks.
    pub delay: u64,
}

/// Bits in a transport packet.
const PACKET_BITS: u128 = 1504;

impl Start {
    /// The most bits its first picture may have: the mux gives an access unit up as late
    /// unless `⌈(bytes + 19) / 176⌉ + 1` packets (each as if it carried a PCR, and one more:
    /// `tb_mux::Mux`) can be sent by its DTS, so these packets, with one more to spare, must
    /// take no longer than `delay` at `ts_bps`.
    pub fn first_bits(&self) -> u64 {
        let packets = u128::from(self.delay) * u128::from(self.ts_bps)
            / (PACKET_BITS * u128::from(crate::time::HZ));
        let bytes = (packets.saturating_sub(2) * 176).saturating_sub(19);
        u64::try_from(bytes * 8).unwrap_or(u64::MAX)
    }

    /// The cap the worker opens at: the rate, or less where x264's least start fill (one
    /// frame period of its cap: `x264_ratecontrol_init_reconfigurable` raises
    /// `vbv_buffer_init` to it) would be more than [`Start::first_bits`]. The rate itself is
    /// set right after (a raise keeps the fill, in bits).
    pub fn open_cap(&self, period: u64) -> u64 {
        let by_fill =
            u128::from(self.first_bits()) * u128::from(crate::time::HZ) / u128::from(period.max(1));
        u64::try_from(by_fill)
            .unwrap_or(u64::MAX)
            .min(self.rate_bps)
            .max(tb_encoder_client::proto::params::MIN_RATE_BPS)
    }
}

/// The start delay that leaves a first picture of `bits` room at `ts_bps` (the inverse of
/// [`Start::first_bits`]), 27 MHz ticks.
pub fn delay_for_bits(bits: u64, ts_bps: u64) -> u64 {
    let packets = (u128::from(bits) / 8 + 19).div_ceil(176) + 2;
    let t =
        (packets * PACKET_BITS * u128::from(crate::time::HZ)).div_ceil(u128::from(ts_bps.max(1)));
    u64::try_from(t).unwrap_or(u64::MAX)
}

/// One program's H.264 encoder.
pub struct X264 {
    enc: Encoder,
    format: Format,
    pics: Pictures,
    holds: Holds,
    afd: ActiveFormat,
    waiting: Option<Waiting>,
    /// Access units out of the worker, in order.
    ready: VecDeque<AccessUnit>,
    /// The ticket of the last rate change, until an access unit coded under it is out.
    lowering: Option<u32>,
    latency: Option<Latency>,
    rate: u64,
    /// Pictures sent to a worker.
    sent: u64,
    /// Access units out, and pictures lost with a worker.
    out: u64,
    lost: u64,
    shed: u64,
    failed: u64,
    bits: u64,
    closing: bool,
    drained: bool,
    /// No worker will come any more.
    fatal: bool,
    /// The access unit held back while closing: the last one gets the end of the sequence.
    last: Option<AccessUnit>,
    stats: EncoderStats,
    ctx: tracing::Span,
    /// The running worker's wide event, from its start to its exit.
    worker: Option<tb_telemetry::Wide>,
    /// Refusals for a full pool not yet logged (logged once a second at most).
    shed_logged: Option<Instant>,
    /// Time waits for the worker (`--offline`): a picture waits for a free slot.
    offline: bool,
    /// The reordering depth its preset gives ([`crate::config::CodecPlan::reorder`]), until
    /// the worker reports its own.
    reorder: u32,
    /// The next picture is an IDR picture ([`ProgramEncoder::force_key`]).
    force: bool,
}

impl X264 {
    /// Starts the worker of `plan`'s H.264 encoder, its IDR pictures at `phase`, with the
    /// program's picture memory `pics`, counters `stats` and context `ctx`. `offline`: time
    /// waits for the worker, so a picture waits for a free slot instead of being given up.
    /// `start`: the stream follows another one at a switch, and starts as [`Start`] says
    /// (`None`: with a full buffer, at the ceiling).
    #[allow(clippy::too_many_arguments, reason = "the encoder's whole setup")]
    pub fn open(
        pool: &EncoderPool,
        plan: &ProgramPlan,
        phase: u32,
        pics: Pictures,
        stats: EncoderStats,
        ctx: tracing::Span,
        offline: bool,
        start: Option<Start>,
    ) -> Result<Self, String> {
        let mut params = plan
            .h264_params(phase)
            .ok_or_else(|| format!("{}: not an H.264 program", plan.service))?;
        if pics.host.len < Pictures::bytes(plan.format) {
            return Err(format!("{}: picture memory too small", plan.service));
        }
        let mut rate = plan.max_bps;
        let fill = start.map(|st| {
            params.cap = RateCap::with_standard_delay(st.open_cap(plan.period()));
            rate = st.rate_bps;
            st.first_bits()
        });
        let opened_at = params.cap.max_bps;
        let mut enc = pool
            .open_starting(&plan.service, params, fill)
            .map_err(|e| e.to_string())?;
        if rate != opened_at {
            enc.set_rate(RateCap::with_standard_delay(rate))
                .map_err(|e| e.to_string())?;
        }
        Ok(Self {
            enc,
            format: plan.format,
            pics,
            holds: Holds::Nothing,
            afd: ActiveFormat::FULL,
            waiting: None,
            ready: VecDeque::new(),
            lowering: None,
            latency: None,
            rate,
            sent: 0,
            out: 0,
            lost: 0,
            shed: 0,
            failed: 0,
            bits: 0,
            closing: false,
            drained: false,
            fatal: false,
            last: None,
            stats,
            ctx,
            worker: None,
            shed_logged: None,
            offline,
            reorder: plan.codec.reorder(),
            force: false,
        })
    }

    fn sizes(&self) -> (usize, usize, u64) {
        let (w, h) = self.format.size();
        (w as usize, h as usize, Pictures::bytes(self.format))
    }

    /// Sends the picture memory as the picture presented at `pts`, shown as `shown`, with the
    /// Active Format Description `afd` and the `cc_data()` constructs `cc`.
    fn send<D: SurfaceDevice>(
        &mut self,
        cx: &mut Cx<'_, D>,
        pts: i64,
        shown: PicStruct,
        afd: ActiveFormat,
        cc: &[u8],
    ) {
        let (pts, refitted) = refit(pts, shown, self.enc.next_bottom_first(), self.format.fps());
        let sei = if refitted == shown {
            side_data(afd, cc)
        } else {
            let (cc, lost) = refit_cc(cc, shown.units(), refitted.units());
            if lost > 0 {
                let _g = self.ctx.enter();
                tracing::warn!(
                    constructs = lost,
                    "captions of a picture shortened by a field after a lost one: data dropped"
                );
            }
            side_data(afd, &cc)
        };
        let shown = refitted;
        let (w, h, len) = self.sizes();
        let Some(src) = self
            .pics
            .host
            .slice(0, len)
            .and_then(|b| b.of_mut(cx.eng.host_mut()))
        else {
            self.failed += 1;
            return;
        };
        if self.offline {
            let until = Instant::now() + Duration::from_secs(30);
            while matches!(self.enc.slot().map(drop), Err(SubmitError::Full))
                && Instant::now() < until
            {
                self.enc.wait(Instant::now() + Duration::from_millis(20));
            }
        }
        let r = match self.enc.slot() {
            Ok(mut slot) => match slot.planes_mut() {
                Some([y, u, v]) => {
                    let (ly, lc) = (w * h, (w / 2) * (h / 2));
                    y.copy_from_slice(&src[..ly]);
                    u.copy_from_slice(&src[ly..ly + lc]);
                    v.copy_from_slice(&src[ly + lc..ly + 2 * lc]);
                    slot.submit_shown(pts, shown, self.force, sei)
                }
                None => Err(SubmitError::Unavailable),
            },
            Err(e) => Err(e),
        };
        match r {
            Ok(()) => {
                self.sent += 1;
                self.force = false;
            }
            Err(SubmitError::Full) => {
                self.shed += 1;
                if self
                    .shed_logged
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
                {
                    self.shed_logged = Some(Instant::now());
                    let _g = self.ctx.enter();
                    tracing::warn!(
                        shed = self.shed,
                        "the H.264 encoder is behind: a picture was given up"
                    );
                }
            }
            Err(e) => {
                self.failed += 1;
                if !matches!(e, SubmitError::Unavailable | SubmitError::Stale) {
                    let _g = self.ctx.enter();
                    tracing::warn!("H.264 submit: {e}");
                }
            }
        }
    }

    /// Takes the worker's output and events.
    fn service(&mut self) {
        while let Some(au) = self.enc.poll() {
            self.out += 1;
            self.ready.push_back(au);
        }
        let events: Vec<Event> = self.enc.events().collect();
        for e in events {
            self.event(e);
        }
    }

    fn event(&mut self, e: Event) {
        let _g = self.ctx.enter();
        match e {
            Event::Started {
                generation,
                confinement,
            } => {
                tracing::info!(generation, "H.264 encoder worker started: {confinement:?}");
                self.worker = Some(
                    tb_telemetry::Wide::child_of(&self.ctx, "encoder.worker")
                        .with("codec", "h264")
                        .with("generation", generation)
                        .with("confinement", format!("{confinement:?}")),
                );
            }
            Event::Opened {
                generation,
                latency,
            } => {
                let (n, d) = self.format.fps();
                let ms = u64::from(latency.frames) * 1000 * u64::from(d) / u64::from(n);
                tracing::info!(
                    generation,
                    latency_frames = latency.frames,
                    reorder = latency.reorder,
                    latency_ms = ms,
                    "H.264 encoder open"
                );
                if u32::from(latency.reorder) != self.reorder {
                    // a switch planned with the preset's depth would be off by the difference
                    tracing::error!(
                        reorder = latency.reorder,
                        expected = self.reorder,
                        "the H.264 encoder reorders by another depth than its preset gives"
                    );
                }
                self.latency = Some(latency);
                self.stats.latency_ms.set(ms);
                self.stats.circuit_open.set(0);
                if let Some(w) = &self.worker {
                    w.set("latency_frames", latency.frames);
                }
            }
            Event::Exited { generation, class } => {
                self.stats.worker_exits.inc();
                let clean = matches!(class, tb_encoder_client::proto::supervise::ExitClass::Clean);
                if !clean {
                    tracing::warn!(generation, "H.264 encoder worker exited: {class:?}");
                }
                let st = self.enc.stats();
                let w = self.worker.take().unwrap_or_else(|| {
                    tb_telemetry::Wide::child_of(&self.ctx, "encoder.worker")
                        .with("codec", "h264")
                        .with("generation", generation)
                });
                w.set("exit", format!("{class:?}"))
                    .set("pictures", st.worker.frames)
                    .set("access_units", st.worker.aus)
                    .set("warnings", st.worker.warnings);
                if !clean {
                    w.level(tracing::Level::WARN);
                }
            }
            Event::Lost { frames } => {
                self.lost += frames;
                tracing::warn!(frames, "H.264 pictures lost with the worker");
            }
            Event::Restarting { after } => {
                self.stats.worker_restarts.inc();
                tracing::warn!(
                    after_ms = after.as_millis() as u64,
                    "H.264 encoder restarts"
                );
            }
            Event::CircuitOpen { for_ } => {
                self.stats.circuit_open.set(1);
                tracing::error!(
                    paused_ms = for_.as_millis() as u64,
                    "the H.264 encoder keeps failing: no worker for a while; the program shows \
                     its last picture"
                );
                tb_telemetry::Wide::child_of(&self.ctx, "encoder.circuit_open")
                    .with("codec", "h264")
                    .with("paused_ms", tb_telemetry::Val::ms(for_))
                    .level(tracing::Level::ERROR);
            }
            Event::Healthy => tracing::debug!("H.264 encoder healthy"),
            Event::Violation { what } => {
                self.stats.violations.inc();
                tb_telemetry::Wide::child_of(&self.ctx, "encoder.violation")
                    .with("codec", "h264")
                    .with("what", what)
                    .level(tracing::Level::ERROR);
            }
            Event::Drained => self.drained = true,
            Event::Fatal { reason } => {
                self.fatal = true;
                self.stats.circuit_open.set(1);
                tracing::error!("the H.264 encoder stopped for good: {reason}");
            }
        }
    }

    /// Whether the worker has produced what it owes: an open worker whose access units are
    /// out up to its latency (every one, closing).
    fn caught_up(&self) -> bool {
        if self.fatal {
            return true;
        }
        if self.closing {
            return self.drained;
        }
        let Some(l) = self.latency else {
            return false;
        };
        self.enc.is_ready() && self.out + self.lost + u64::from(l.frames) >= self.sent
    }

    fn coded(&mut self, au: AccessUnit, last: bool) -> Coded {
        let mut data = without_version_sei(au.data);
        if last {
            tb_h264::write::put_annex_b(&END_OF_SEQ, false, &mut data);
        }
        let bits = data.len() as u64 * 8;
        self.bits += bits;
        // a lowering is complete at the first access unit coded under it or a newer cap
        let ticket = match self.lowering {
            Some(t) if au.ticket >= RateTicket(t) => {
                self.lowering = None;
                t
            }
            _ => au.ticket.0,
        };
        Coded {
            data,
            pts: au.pts,
            dts: au.dts,
            keyframe: au.idr,
            bits,
            q: tb_statmux::h264_qp_to_quantiser_scale(au.qp),
            units: u32::from(au.pic_struct.units()),
            ticket,
        }
    }
}

impl X264 {
    /// How an ordinary frame of `format` is shown: one frame period, top field first when
    /// interlaced.
    fn shown_of(format: Format) -> Option<Shown> {
        let il = format.interlaced();
        Some(Shown {
            units: if il { 2 } else { 1 },
            top_first: il,
            progressive: false,
        })
    }
}

impl<D: SurfaceDevice> ProgramEncoder<D> for X264 {
    fn codec(&self) -> Codec {
        Codec::H264
    }

    fn shown(&self, _cx: &Cx<'_, D>) -> Option<Shown> {
        X264::shown_of(self.format)
    }

    fn slate(
        &mut self,
        cx: &mut Cx<'_, D>,
        provider: &mut dyn FrameProvider,
        t: u64,
        whole: bool,
    ) -> Result<bool, String> {
        self.afd = ActiveFormat::FULL;
        let (_, _, len) = self.sizes();
        let out = self
            .pics
            .host
            .slice(0, len)
            .and_then(|b| b.of_mut(cx.eng.host_mut()))
            .ok_or("picture memory outside the host arena")?;
        let whole = whole || self.holds != Holds::Slate;
        let changed = provider.slate(t, out, whole);
        self.holds = Holds::Slate;
        Ok(changed || whole)
    }

    fn black(&mut self, cx: &mut Cx<'_, D>) -> Result<(), String> {
        let (w, h, len) = self.sizes();
        let out = self
            .pics
            .host
            .slice(0, len)
            .and_then(|b| b.of_mut(cx.eng.host_mut()))
            .ok_or("picture memory outside the host arena")?;
        super::mpeg2::black(out, w, h);
        self.holds = Holds::Other;
        Ok(())
    }

    fn convert(&mut self, cx: &mut Cx<'_, D>, parts: &[Part]) -> bool {
        let (w, h, len) = self.sizes();
        let (Some(dc), Some(dev)) = (cx.dc.as_deref_mut(), self.pics.dev) else {
            return false;
        };
        let (ly, lc) = ((w * h) as u64, ((w / 2) * (h / 2)) as u64);
        let (Some(y), Some(u), Some(v), Some(dst), Some(src)) = (
            dev.slice(0, ly),
            dev.slice(ly, lc),
            dev.slice(ly + lc, lc),
            self.pics.host.slice(0, len),
            dev.slice(0, len),
        ) else {
            return false;
        };
        let Some(fit) = dc.add_picture(cx.eng, self.format, &[y, u, v], w as u32, parts) else {
            return false;
        };
        dc.add_download(dst, src);
        self.afd = devconv::active_format(&fit, self.format);
        self.holds = Holds::Other;
        true
    }

    fn submit(
        &mut self,
        cx: &mut Cx<'_, D>,
        frame: Frame,
        pts: i64,
        cc: &[u8],
        shown: Option<Shown>,
    ) -> Result<(), String> {
        if self.closing {
            return Err("the encoder is closing".into());
        }
        let il = self.format.interlaced();
        let shown = match shown {
            None => PicStruct::ordinary(self.format.scan()),
            Some(s) => PicStruct::of_units(il, s.units, s.top_first || !il)
                .ok_or_else(|| format!("a picture shown for {} units", s.units))?,
        };
        match frame {
            // (a repeat is the picture in memory again: the worker codes every frame)
            Frame::Again | Frame::Written => self.send(cx, pts, shown, self.afd, cc),
            Frame::Converted { .. } => {
                self.waiting = Some(Waiting {
                    pts,
                    shown,
                    afd: self.afd,
                    cc: cc.to_vec(),
                });
            }
        }
        Ok(())
    }

    fn after_tick(&mut self, cx: &mut Cx<'_, D>) {
        if let Some(w) = self.waiting.take() {
            // (a conversion that failed leaves the picture before: shown again)
            if !cx.dc.as_deref().is_some_and(|d| d.downloaded()) {
                self.holds = Holds::Other;
            }
            self.send(cx, w.pts, w.shown, w.afd, &w.cc);
        }
        self.service();
    }

    fn take(&mut self, _cx: &mut Cx<'_, D>) -> Option<Coded> {
        self.service();
        if !self.closing {
            let au = self.ready.pop_front()?;
            return Some(self.coded(au, false));
        }
        // closing: one held back, so that the last one can end the sequence
        while let Some(au) = self.ready.pop_front() {
            if let Some(prev) = self.last.replace(au) {
                return Some(self.coded(prev, false));
            }
        }
        if self.drained || self.fatal {
            let last = self.last.take()?;
            return Some(self.coded(last, true));
        }
        None
    }

    fn set_rate(&mut self, _cx: &mut Cx<'_, D>, bps: u64) -> Result<u32, String> {
        let t = self
            .enc
            .set_rate(RateCap::with_standard_delay(bps))
            .map_err(|e| e.to_string())?;
        self.rate = bps;
        self.lowering = Some(t.0);
        Ok(t.0)
    }

    fn close(&mut self, _cx: &mut Cx<'_, D>) -> Result<(), String> {
        self.closing = true;
        if self.enc.drain().is_err() {
            // no worker to drain: nothing more will come
            self.drained = true;
        }
        Ok(())
    }

    fn closed(&self, _cx: &Cx<'_, D>) -> bool {
        self.closing && (self.drained || self.fatal) && self.ready.is_empty() && self.last.is_none()
    }

    fn release(self: Box<Self>, _cx: &mut Cx<'_, D>) {
        // (the worker is killed and reaped with its encoder)
        if let Some(w) = &self.worker {
            w.set("exit", "released");
        }
    }

    fn counters(&self, _cx: &Cx<'_, D>) -> Option<Counters> {
        Some(Counters {
            pictures: self.sent,
            repeats: 0,
            shed: self.shed,
            failed: self.failed + self.lost,
            keys_missed: 0,
            bits: self.bits,
            rate: self.rate,
        })
    }

    fn wait(&mut self, _cx: &mut Cx<'_, D>, until: Instant) {
        loop {
            self.service();
            if self.caught_up() || Instant::now() >= until {
                return;
            }
            self.enc
                .wait(until.min(Instant::now() + Duration::from_millis(20)));
        }
    }

    fn reorder(&self) -> u32 {
        self.latency.map_or(self.reorder, |l| u32::from(l.reorder))
    }

    fn force_key(&mut self) {
        self.force = true;
    }

    fn last_key_pts(&self) -> Option<i64> {
        self.enc.last_idr_pts()
    }
}

/// The picture to send in place of `shown` at `pts` when the session wants the first field
/// to be the bottom one (`bottom_first`, `None`: either) and `shown` starts with the other:
/// a picture of three fields loses its first and starts a field later, one of two fields
/// gains a field before and starts a field earlier. Its last field, its end and so the order
/// of the fields after it stay. (This happens only after a picture was not sent, whose two
/// or three fields of display time the earlier start goes into: `send`.) `fps` is the
/// format's frame rate; a field is half its period, rounded to 90 kHz.
pub fn refit(
    pts: i64,
    shown: PicStruct,
    bottom_first: Option<bool>,
    (fps_n, fps_d): (u32, u32),
) -> (i64, PicStruct) {
    let Some(bottom) = bottom_first else {
        return (pts, shown);
    };
    if !shown.interlaced() || shown.bottom_first() == bottom {
        return (pts, shown);
    }
    let field = (45_000 * i64::from(fps_d) + i64::from(fps_n) / 2) / i64::from(fps_n);
    let longer = shown.units() == 2;
    let units = if longer { 3 } else { 2 };
    match PicStruct::of_units(true, units, !bottom) {
        Some(p) if longer => (pts - field, p),
        Some(p) => (pts + field, p),
        None => (pts, shown),
    }
}

/// The `cc_data()` constructs `cc` of a picture of `from` display units, for the same picture
/// shown for `to` ([`refit`]): A/53 Part 4 §6.2.3.1 gives a picture the constructs of its
/// display time, ten a field period (`tb_captions::ccdata::PER_FIELD_PERIOD`). A longer one
/// gets padding (`cc_valid` 0) at the end; a shorter one loses padding first, from the end,
/// then constructs from the start (the first field is the one it no longer shows). Returns the
/// constructs and how many of those dropped carried data.
pub fn refit_cc(cc: &[u8], from: u8, to: u8) -> (Vec<u8>, usize) {
    let mut v: Vec<[u8; 3]> = cc.as_chunks::<3>().0.to_vec();
    let want = v.len() * usize::from(to) / usize::from(from.max(1));
    let mut lost = 0;
    while v.len() < want {
        v.push(tb_captions::ccdata::PAD_DTVCC);
    }
    while v.len() > want {
        // cc_valid is bit 2 of the first byte (A/53 Part 4 Table 6.10)
        match v.iter().rposition(|c| c[0] & 0x04 == 0) {
            Some(i) => {
                v.remove(i);
            }
            None => {
                v.remove(0);
                lost += 1;
            }
        }
    }
    (v.concat(), lost)
}

/// The access unit without SEI NAL units whose first message is user_data_unregistered
/// (payloadType 5, H.264 §D.1.7): x264 writes its version and settings there, about 700
/// bytes, in the first IDR picture of every worker. Nothing on air reads it, and before the
/// first slice it pushes the slice past the second packet of the PES, where SCTE 128-2
/// §6.4.2.1 wants elementary_stream_priority_indicator.
fn without_version_sei(data: Vec<u8>) -> Vec<u8> {
    let (nals, _) = tb_h264::nal::split_annex_b(&data);
    let unregistered = |n: &&[u8]| n.first().is_some_and(|h| h & 0x1F == 6) && n.get(1) == Some(&5);
    if !nals.iter().any(unregistered) {
        return data;
    }
    let mut out = Vec::with_capacity(data.len());
    tb_h264::write::annex_b_access_unit(
        nals.iter().filter(|n| !unregistered(n)).copied(),
        &mut out,
    );
    out
}

/// The SEI messages of a picture: its captions (`cc_data()` constructs, if any), its Active
/// Format Description and, when it is boxed, its bars (SCTE 128-1 §8.1-§8.2, Tables 12-18),
/// each a user_data_registered_itu_t_t35 message.
pub fn side_data(afd: ActiveFormat, cc: &[u8]) -> Vec<Sei> {
    let mut v = Vec::with_capacity(3);
    let constructs: Vec<[u8; 3]> = cc.as_chunks::<3>().0.to_vec();
    if !constructs.is_empty()
        && let Ok(p) = tb_h264::write::t35_cc_data(&constructs, true)
    {
        v.push(Sei {
            payload_type: SEI_T35,
            payload: p,
        });
    }
    if let Ok(p) = tb_h264::write::t35_afd(Some(afd.afd)) {
        v.push(Sei {
            payload_type: SEI_T35,
            payload: p,
        });
    }
    let bars = match afd.bars {
        Some(Bars::TopBottom {
            top_end,
            bottom_start,
        }) => Some(tb_h264::write::Bars::TopBottom(top_end, bottom_start)),
        Some(Bars::LeftRight {
            left_end,
            right_start,
        }) => Some(tb_h264::write::Bars::LeftRight(left_end, right_start)),
        None => None,
    };
    if let Some(b) = bars
        && let Ok(p) = tb_h264::write::t35_bar_data(b)
    {
        v.push(Sei {
            payload_type: SEI_T35,
            payload: p,
        });
    }
    v
}

/// An H.264 encoder that opens when it can: a pool that could not be made (no worker binary, a
/// system without the strict sandbox) or a session the client refused does not stop the
/// server (the owner's rule: degrade, never refuse). Until it opens, the program's pictures
/// are not coded (counted as failed), so the mux sends none for it and the receiver keeps its
/// last picture, while its sound, its tables and every other program go on; each try that
/// fails is logged at ERROR, the circuit gauge is 1, and the next try comes after a back-off
/// that doubles from one second to a minute. Once open it is the [`X264`] it wraps, whose
/// workers have their own restarts and circuit breaker.
pub struct Retry {
    inner: Option<X264>,
    pool: Option<EncoderPool>,
    plan: ProgramPlan,
    phase: u32,
    pics: Pictures,
    stats: EncoderStats,
    ctx: tracing::Span,
    offline: bool,
    start: Option<Start>,
    /// The rate the statmux set meanwhile.
    rate: Option<u64>,
    next_try: Instant,
    backoff: Duration,
    tries: u32,
    failed: u64,
    closing: bool,
}

/// The first back-off of [`Retry`], and the longest.
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(60);

impl Retry {
    /// Opens `plan`'s encoder as [`X264::open`] does, now if it can, else later.
    pub fn open(
        pool: Option<EncoderPool>,
        plan: &ProgramPlan,
        phase: u32,
        pics: Pictures,
        (stats, ctx): (EncoderStats, tracing::Span),
        offline: bool,
        start: Option<Start>,
    ) -> Self {
        let mut r = Self {
            inner: None,
            pool,
            plan: plan.clone(),
            phase,
            pics,
            stats,
            ctx,
            offline,
            start,
            rate: None,
            next_try: Instant::now(),
            backoff: RETRY_FIRST,
            tries: 0,
            failed: 0,
            closing: false,
        };
        r.try_open();
        r
    }

    /// The wrapped encoder, opening it first if a try is due.
    fn ready(&mut self) -> Option<&mut X264> {
        if self.inner.is_none() && !self.closing && Instant::now() >= self.next_try {
            self.try_open();
        }
        self.inner.as_mut()
    }

    fn try_open(&mut self) {
        self.tries += 1;
        let r = match self.pool.clone() {
            Some(p) => Ok(p),
            None => crate::runtime::h264_pool().map_err(|e| format!("{e:#}")),
        }
        .and_then(|pool| {
            let e = X264::open(
                &pool,
                &self.plan,
                self.phase,
                self.pics,
                self.stats.clone(),
                self.ctx.clone(),
                self.offline,
                // (a stream that opens late starts with its whole buffer)
                if self.tries == 1 { self.start } else { None },
            );
            self.pool = Some(pool);
            e
        });
        let _g = self.ctx.enter();
        match r {
            Ok(mut e) => {
                if self.tries > 1 {
                    tracing::info!(tries = self.tries, "the H.264 encoder opened");
                }
                if let Some(bps) = self.rate
                    && let Err(err) = e.enc.set_rate(RateCap::with_standard_delay(bps))
                {
                    tracing::warn!("H.264 set_rate after opening: {err}");
                }
                self.stats.circuit_open.set(0);
                self.inner = Some(e);
            }
            Err(e) => {
                self.stats.circuit_open.set(1);
                tracing::error!(
                    tries = self.tries,
                    retry_in_ms = self.backoff.as_millis() as u64,
                    "the H.264 encoder cannot open: {e}; the program has no picture until it does"
                );
                tb_telemetry::Wide::child_of(&self.ctx, "encoder.open_failed")
                    .with("codec", "h264")
                    .with("tries", self.tries)
                    .with("error", e)
                    .level(tracing::Level::ERROR);
                self.next_try = Instant::now() + self.backoff;
                self.backoff = (self.backoff * 2).min(RETRY_MAX);
            }
        }
    }
}

impl<D: SurfaceDevice> ProgramEncoder<D> for Retry {
    fn codec(&self) -> Codec {
        Codec::H264
    }

    fn shown(&self, cx: &Cx<'_, D>) -> Option<Shown> {
        match &self.inner {
            Some(e) => e.shown(cx),
            None => X264::shown_of(self.plan.format),
        }
    }

    fn slate(
        &mut self,
        cx: &mut Cx<'_, D>,
        provider: &mut dyn FrameProvider,
        t: u64,
        whole: bool,
    ) -> Result<bool, String> {
        match self.ready() {
            Some(e) => e.slate(cx, provider, t, whole),
            None => Ok(false),
        }
    }

    fn black(&mut self, cx: &mut Cx<'_, D>) -> Result<(), String> {
        match self.ready() {
            Some(e) => e.black(cx),
            None => Ok(()),
        }
    }

    fn convert(&mut self, cx: &mut Cx<'_, D>, parts: &[Part]) -> bool {
        match self.ready() {
            Some(e) => e.convert(cx, parts),
            None => false,
        }
    }

    fn submit(
        &mut self,
        cx: &mut Cx<'_, D>,
        frame: Frame,
        pts: i64,
        cc: &[u8],
        shown: Option<Shown>,
    ) -> Result<(), String> {
        match self.ready() {
            Some(e) => e.submit(cx, frame, pts, cc, shown),
            None => {
                self.failed += 1;
                Ok(())
            }
        }
    }

    fn after_tick(&mut self, cx: &mut Cx<'_, D>) {
        if let Some(e) = self.inner.as_mut() {
            e.after_tick(cx);
        }
        // a client that stopped for good (a sandbox the system no longer offers): a new one
        // is tried after the back-off, as at the start
        if !self.closing
            && self
                .inner
                .as_ref()
                .is_some_and(|e| e.fatal && e.ready.is_empty())
            && let Some(e) = self.inner.take()
        {
            Box::new(e).release(cx);
            self.stats.circuit_open.set(1);
            self.next_try = Instant::now() + self.backoff;
            self.backoff = (self.backoff * 2).min(RETRY_MAX);
        }
    }

    fn take(&mut self, cx: &mut Cx<'_, D>) -> Option<Coded> {
        self.inner.as_mut()?.take(cx)
    }

    fn set_rate(&mut self, cx: &mut Cx<'_, D>, bps: u64) -> Result<u32, String> {
        match self.inner.as_mut() {
            Some(e) => e.set_rate(cx, bps),
            None => {
                // (applied when it opens; the ticket is resolved by nothing coded meanwhile)
                self.rate = Some(bps);
                Ok(0)
            }
        }
    }

    fn hold(&mut self, cx: &mut Cx<'_, D>, on: bool) {
        if let Some(e) = self.inner.as_mut() {
            e.hold(cx, on);
        }
    }

    fn close(&mut self, cx: &mut Cx<'_, D>) -> Result<(), String> {
        self.closing = true;
        match self.inner.as_mut() {
            Some(e) => e.close(cx),
            None => Ok(()),
        }
    }

    fn closed(&self, cx: &Cx<'_, D>) -> bool {
        match &self.inner {
            Some(e) => e.closed(cx),
            None => self.closing,
        }
    }

    fn release(self: Box<Self>, cx: &mut Cx<'_, D>) {
        if let Some(e) = self.inner {
            Box::new(e).release(cx);
        }
    }

    fn counters(&self, cx: &Cx<'_, D>) -> Option<Counters> {
        let mut c = match &self.inner {
            Some(e) => e.counters(cx)?,
            None => Counters::default(),
        };
        c.failed += self.failed;
        Some(c)
    }

    fn wait(&mut self, cx: &mut Cx<'_, D>, until: Instant) {
        if let Some(e) = self.inner.as_mut() {
            e.wait(cx, until);
        }
    }

    fn reorder(&self) -> u32 {
        match &self.inner {
            Some(e) => <X264 as ProgramEncoder<D>>::reorder(e),
            None => self.plan.codec.reorder(),
        }
    }

    fn force_key(&mut self) {
        if let Some(e) = self.inner.as_mut() {
            <X264 as ProgramEncoder<D>>::force_key(e);
        }
    }

    fn last_key_pts(&self) -> Option<i64> {
        self.inner
            .as_ref()
            .and_then(<X264 as ProgramEncoder<D>>::last_key_pts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tb_h264::sei::T35;

    /// A picture refitted by a field keeps ten constructs a field: padding added at the end
    /// for a longer one, padding taken first (then the first constructs) for a shorter one.
    #[test]
    fn refitted_captions_take_the_new_length() {
        let pad = tb_captions::ccdata::PAD_DTVCC;
        let f1 = [0xFC, 0x41, 0x42]; // valid CEA-608, field 1
        let d = [0xFE, 0x01, 0x02]; // valid DTVCC
        // two fields: 20 constructs, one of them data
        let mut two: Vec<[u8; 3]> = vec![pad; 20];
        two[0] = f1;
        let (three, lost) = refit_cc(&two.concat(), 2, 3);
        assert_eq!((three.len(), lost), (90, 0));
        assert_eq!(&three[..3], &f1);
        // three fields with data in 28 of 30: two padding constructs go, then eight from the
        // start
        let mut v: Vec<[u8; 3]> = vec![d; 30];
        v[29] = pad;
        v[5] = pad;
        let (shorter, lost) = refit_cc(&v.concat(), 3, 2);
        assert_eq!((shorter.len(), lost), (60, 8));
        assert!(shorter.chunks(3).all(|c| c == d));
        // mostly padding: nothing of value lost
        let mut v = [pad; 30];
        v[0] = f1;
        v[1] = d;
        let (shorter, lost) = refit_cc(&v.concat(), 3, 2);
        assert_eq!((shorter.len(), lost), (60, 0));
        assert_eq!(&shorter[..6], &[f1, d].concat()[..]);
    }

    /// The first picture's room at a switch: what the mux's lateness test lets through in the
    /// start delay, and the cap that keeps x264's least start fill within it.
    #[test]
    fn a_start_fits_the_mux_and_x264() {
        let period = 900_900; // 29.97 Hz
        let rate = 4_000_000;
        let ts = tb_mux::ts_rate_for(rate, 30_000, 1001, 30);
        let st = Start {
            rate_bps: rate,
            ts_bps: ts,
            delay: period,
        };
        let bits = st.first_bits();
        // the lateness test's packets for a picture of that size fit the delay
        let packets = (bits / 8 + 19).div_ceil(176) + 1;
        let need = (u128::from(packets) * 1504 * 27_000_000).div_ceil(u128::from(ts));
        assert!(need <= u128::from(period), "{need} > {period}");
        // a frame period of the rate does not fit: x264 opens a little lower
        assert!(bits < rate * period / 27_000_000);
        let cap = st.open_cap(period);
        assert!(cap < rate && cap * period / 27_000_000 <= bits);
        // a longer delay: the rate itself
        let long = Start {
            delay: 4 * period,
            ..st
        };
        assert_eq!(long.open_cap(period), rate);
        // the inverse: a delay that leaves room for `bits`
        let d = delay_for_bits(300_000, ts);
        assert!(Start { delay: d, ..st }.first_bits() >= 300_000);
        assert!(
            Start {
                delay: d - 60_000,
                ..st
            }
            .first_bits()
                < 300_000
        );
    }

    /// A picture that starts with the wrong field after a gap keeps its end and its last
    /// field: three fields lose the first, two gain one before.
    #[test]
    fn refit_keeps_the_end_and_the_order() {
        let fps = (30_000, 1001);
        let field = 1502;
        for (shown, bottom, want, at) in [
            (PicStruct::TopBottomTop, true, PicStruct::BottomTop, field),
            (
                PicStruct::BottomTopBottom,
                false,
                PicStruct::TopBottom,
                field,
            ),
            (
                PicStruct::TopBottom,
                true,
                PicStruct::BottomTopBottom,
                -field,
            ),
            (PicStruct::BottomTop, false, PicStruct::TopBottomTop, -field),
        ] {
            let (pts, p) = refit(9000, shown, Some(bottom), fps);
            assert_eq!((pts, p), (9000 + at, want), "{shown:?}");
            assert_eq!(p.bottom_first(), bottom);
            assert_eq!(p.ends_bottom(), shown.ends_bottom());
            // the same last field: the start moved by a field, the length the other way
            assert_eq!(at / field + i64::from(p.units()), i64::from(shown.units()));
        }
        // the right field already, no rule, or progressive: unchanged
        assert_eq!(
            refit(9000, PicStruct::TopBottom, Some(false), fps),
            (9000, PicStruct::TopBottom)
        );
        assert_eq!(
            refit(9000, PicStruct::TopBottomTop, None, fps),
            (9000, PicStruct::TopBottomTop)
        );
        assert_eq!(
            refit(9000, PicStruct::Triple, Some(true), fps),
            (9000, PicStruct::Triple)
        );
    }

    /// Captions, AFD and pillarbox bars as the MPEG-2 path writes them, read back by the
    /// verifier's own parser.
    #[test]
    fn side_data_reads_back() {
        let af = ActiveFormat {
            afd: tb_m2v_syntax::afd::PILLAR_4_3,
            bars: Some(Bars::LeftRight {
                left_end: 239,
                right_start: 1680,
            }),
        };
        // two constructs: a CEA-608 field 1 pair and a padding one
        let cc = [0xFC, 0x94, 0x2C, 0xFA, 0x00, 0x00];
        let v = side_data(af, &cc);
        assert_eq!(v.len(), 3);
        assert!(v.iter().all(|s| s.payload_type == 4));
        let parsed: Vec<T35> = v.iter().map(|s| T35::parse(&s.payload).unwrap()).collect();
        let T35::Captions { cc: d, marker } = &parsed[0] else {
            panic!("{parsed:?}")
        };
        assert_eq!(*marker, Some(0xFF));
        assert!(d.process_cc_data);
        assert_eq!(d.constructs.len(), 2);
        assert!(d.constructs[0].valid && d.constructs[0].cc_type == 0);
        assert_eq!(d.constructs[0].data, [0x94, 0x2C]);
        assert!(!d.constructs[1].valid);
        let T35::Afd(a) = &parsed[1] else {
            panic!("{parsed:?}")
        };
        assert_eq!(a.active_format.map(|(f, _)| f), Some(af.afd));
        let T35::Bars { bars, .. } = &parsed[2] else {
            panic!("{parsed:?}")
        };
        assert_eq!((bars.left, bars.right), (Some(239), Some(1680)));
        assert_eq!((bars.top, bars.bottom), (None, None));
        // the full frame: AFD alone; no captions, no message for them
        let v = side_data(ActiveFormat::FULL, &[]);
        assert_eq!(v.len(), 1);
        assert!(matches!(T35::parse(&v[0].payload), Ok(T35::Afd(_))));
    }
}
