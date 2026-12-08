//! The hub's conversion of pictures that are on the card ([`crate::surface`]) into the
//! encoder's input planes, with the conversion kernels (`tb-convert`): size, aspect (fitted
//! with bars, as the worker's software path fits), color matrix and range, 8 or 10 bits.
//!
//! Per tick: [`DevConv::add_picture`] for every session whose picture is on the card (it binds
//! the picture's planes to foreign slots and queues its jobs; a picture it cannot take is
//! refused before the encoder is told anything), [`DevConv::add_download`] for a converted
//! picture an encoder in host memory takes (H.264, `crate::encode::x264`),
//! [`DevConv::submit`] before the encoder's tick
//! (one plan on the kernel stream, ahead of the tick's kernels, which read what it writes),
//! and [`DevConv::finish`] after it (the wait; the pictures and bindings held for the plan
//! are let go).
//!
//! The converter's device memory (tap tables and intermediate planes of each conversion
//! class, half-size frames of large sources) is one reserved part of the encoder's device
//! arena. A class is made the first time its geometry is seen and stays; inputs that keep
//! changing size would fill the region, so when it is full the converter starts over with
//! the classes of the pictures at hand ([`ConvStats::resets`]).

use std::sync::Arc;

use tb_convert::{
    ConvKey, ConvOp, Converter, Csc, Dest, Filter, Fit, FitMode, Lowerer, RectJob, Rows, Source,
    make_csc, make_fit,
};
use tb_device::kernel::DevRef;
use tb_device::{DevBuf, HostBuf, Plan, Ticket};
use tb_engine::Engine;
use tb_m2v_syntax::afd::{ActiveFormat, Raster, describe};

use crate::config::Format;
use crate::metrics::{Counter, Gauge};
use crate::surface::{DevicePicture, Shares, SurfaceDevice};

/// Host scratch of the conversion path per plan (tap tables of new classes, job records).
pub const SCRATCH: u64 = 8 << 20;

/// Device memory of the conversion path in an encoder without extents (a test, a tool;
/// the hub's converter has an extent, [`DevConv::new`]), for a line-up in which `programs`
/// programs have a live input: room for the classes of a few source sizes per program (a class of a 1080-line
/// source into a 1920-wide picture takes 3 MiB of intermediate planes; a 2160-line source
/// twice that and 25 MiB of half-size frames).
pub fn device_bytes(programs: usize) -> u64 {
    (64 << 20) + programs as u64 * (32 << 20)
}

/// Bytes of the staging area (a server's whatever its line-up: a reload may give a server that
/// started with no program live inputs, and the arenas are sized at start; until 2026-12-08 a
/// server started with none had no staging area, and its converter could not be made), in the device arena and again in the host arena: where pictures
/// in host memory (decoded in software, or with no slot in their decoder's region) are
/// uploaded for the tick that converts them. It is also the most the hub copies and uploads
/// in one tick, whatever the number of programs: a picture that does not fit is not converted
/// in that tick and its program shows its last picture again, so pictures in host memory
/// cost their own programs frames, never the other programs their tick. (Before, the area
/// grew with the programs and so did the copying: fifty programs through host memory took
/// 50 to 120 ms of a 16.7 ms tick.) One 10-bit picture of 2160 lines fits, or ten of 1080.
pub const STAGE_BYTES: u64 = 32 << 20;

/// One conversion of a picture into a frame.
#[derive(Debug, Clone)]
pub struct Part {
    /// The picture.
    pub pic: Arc<DevicePicture>,
    /// Its rows that are read: all, or one field of an interlaced picture.
    pub srows: Rows,
    /// The frame's rows that are written: all, or one field.
    pub drows: Rows,
    /// The [1 2 1]/4 low-pass across the frame's lines (a picture of a 50 or 60 Hz source
    /// woven into one field, against twitter).
    pub weave_lp: bool,
}

impl Part {
    /// The whole picture into the whole frame.
    pub fn frame(pic: Arc<DevicePicture>) -> Self {
        Self {
            pic,
            srows: Rows::All,
            drows: Rows::All,
            weave_lp: false,
        }
    }
}

/// The hub's counters of the conversion path.
#[derive(Debug, Clone, Default)]
pub struct ConvStats {
    /// Pictures converted on the card.
    pub pictures: Counter,
    /// Pictures on the card that could not be converted (their program repeated its last
    /// picture), and conversion plans that failed on the device.
    pub failed: Counter,
    /// Times the converter started over because its memory was full.
    pub resets: Counter,
    /// Pictures in host memory not converted because the tick's upload was full
    /// ([`stage_bytes`]): their program showed its last picture again.
    pub unstaged: Counter,
    /// Decoder surfaces mapped now (AMD).
    pub surfaces: Gauge,
    /// 1: the converter could not be made at start, so no live input's picture is shown (its
    /// programs carry the slate). `/healthz` says so.
    pub missing: Gauge,
}

impl ConvStats {
    /// Registers them.
    pub fn register(&self, reg: &mut crate::control::Registry) {
        use crate::control::Value::{Counter as C, Gauge as G};
        reg.add(
            "video_card_pictures_total",
            vec![],
            C(self.pictures.clone()),
        );
        reg.add(
            "video_card_pictures_failed_total",
            vec![],
            C(self.failed.clone()),
        );
        reg.add(
            "video_card_converter_resets_total",
            vec![],
            C(self.resets.clone()),
        );
        reg.add("video_card_surfaces", vec![], G(self.surfaces.clone()));
        reg.add(
            "video_host_pictures_waiting_total",
            vec![],
            C(self.unstaged.clone()),
        );
        reg.add(
            "video_card_converter_missing",
            vec![],
            G(self.missing.clone()),
        );
        let missing = self.missing.clone();
        reg.add_health(std::sync::Arc::new(move || {
            (missing.get() > 0).then(|| {
                "the picture converter could not be made at start: no live input's picture is \
                 shown, its programs carry the slate (the log says why)"
                    .to_owned()
            })
        }));
    }
}

/// Where a picture goes in a frame of `format`: all of it visible, bars around it where its
/// shape differs (the worker's `Aspect::Fit`). A source without a sample aspect ratio has
/// square samples.
pub fn fit(pic: &DevicePicture, format: Format) -> Fit {
    let (w, h) = format.size();
    let (an, ad) = format.display_aspect();
    let dpar = f64::from(an) * f64::from(h) / (f64::from(ad) * f64::from(w));
    let sar = match pic.sar {
        Some((n, d)) if n > 0 && d > 0 => f64::from(n) / f64::from(d),
        _ => 1.0,
    };
    // A picture of the frame's own raster whose shape is within 3 % of the frame's is the
    // frame as it is, sample for sample (SPEC §9.4.3): a 720×480 4:3 picture is 8:9 samples
    // by H.262 §6.3.3 and 10:11 by BT.601 and SCTE 128-1 Table 9A (720 and 704 the same
    // active picture), 2.3 % apart; neither reading is worth resampling every line for.
    let (sw, sh) = (pic.width & !1, pic.height & !1);
    if (sw, sh) == (w, h) {
        let shape = f64::from(sw) * sar / f64::from(sh);
        let frame = f64::from(w) * dpar / f64::from(h);
        if (shape / frame - 1.0).abs() < 0.03 {
            return Fit {
                cx: 0,
                cy: 0,
                cw: sw as i32,
                ch: sh as i32,
                rx: 0,
                ry: 0,
                rw: w as i32,
                rh: h as i32,
            };
        }
    }
    make_fit(
        (pic.width & !1) as i32,
        (pic.height & !1) as i32,
        sar,
        0,
        0,
        w as i32,
        h as i32,
        dpar,
        FitMode::Box,
        format.interlaced(),
    )
}

/// The Active Format Description and bar data of a picture fitted into a frame of `format`.
pub fn active_format(f: &Fit, format: Format) -> ActiveFormat {
    let (w, h) = format.size();
    let Some(raster) = Raster::of(w, h, format.interlaced()) else {
        return ActiveFormat::FULL;
    };
    describe(
        raster,
        format.aspect() == crate::config::DisplayAspect::SixteenByNine,
        w,
        h,
        f.rx.max(0) as u32,
        f.ry.max(0) as u32,
        f.rw.max(0) as u32,
        f.rh.max(0) as u32,
    )
}

fn rect(planes: &[DevBuf; 3], pitch: u32, x: u32, y: u32) -> Dest<DevRef> {
    let (p, x, y) = (u64::from(pitch), u64::from(x), u64::from(y));
    Dest {
        y: DevRef::arena(planes[0].off + y * p + x),
        u: DevRef::arena(planes[1].off + (y / 2) * (p / 2) + x / 2),
        v: DevRef::arena(planes[2].off + (y / 2) * (p / 2) + x / 2),
        pitch,
    }
}

/// One conversion queued this tick, kept so that it can be queued again in a converter that
/// started over.
#[derive(Clone, Copy)]
struct Job {
    key: ConvKey,
    src: Source<DevRef>,
    dst: Dest<DevRef>,
}

/// The conversion path of the hub.
pub struct DevConv {
    conv: Converter<DevRef>,
    low: Lowerer,
    dev: DevBuf,
    scratch: HostBuf,
    ops: Vec<ConvOp<DevRef>>,
    plan: Plan,
    jobs: Vec<Job>,
    fills: Vec<RectJob<DevRef>>,
    cscs: Vec<(RectJob<DevRef>, Csc, bool)>,
    /// The pictures this tick's plan reads: held until it has completed, so that the worker
    /// does not get their slots back (and write the next picture there) before.
    held: Vec<Arc<DevicePicture>>,
    next_slot: u16,
    shares: Shares,
    /// The staging area: the same number of bytes of the device arena and of the host arena.
    stage_dev: DevBuf,
    stage_host: HostBuf,
    /// Bytes of it used this tick.
    staged: u64,
    /// Converted pictures copied to host memory after this tick's conversions.
    downloads: Vec<(HostBuf, DevBuf)>,
    /// This tick's plan, with its downloads, was submitted.
    downloading: bool,
    /// The last tick's downloads are in host memory.
    downloaded: bool,
    stats: ConvStats,
}

impl DevConv {
    /// Takes the conversion path's memory: for its classes a whole extent of the encoder's
    /// (SPEC §13.4: what the classes of the pictures at hand need is far less, and a
    /// converter whose memory is full starts over, [`ConvStats::resets`]), or, from an
    /// encoder without extents, `device_bytes` of the device arena; and `stage_bytes` of
    /// the device arena, [`SCRATCH`] and `stage_bytes` of the host arena. `None`: there is
    /// no extent that holds nothing, or the arenas were not sized for it.
    pub fn new<D: SurfaceDevice>(
        eng: &mut Engine<D>,
        device_bytes: u64,
        stage_bytes: u64,
        stats: ConvStats,
    ) -> Option<Self> {
        let dev = match eng.enc().extent_stats() {
            Some(_) => eng.enc_mut().reserve_extent()?,
            None => eng.enc_mut().reserve_device(device_bytes)?,
        };
        let scratch = eng.enc_mut().reserve_host(SCRATCH)?;
        let stage_dev = eng.enc_mut().reserve_device(stage_bytes)?;
        let stage_host = eng.enc_mut().reserve_host(stage_bytes)?;
        Some(Self {
            conv: Converter::new(),
            low: Lowerer::new(dev, scratch),
            dev,
            scratch,
            ops: Vec::new(),
            plan: Plan::new(),
            jobs: Vec::new(),
            fills: Vec::new(),
            cscs: Vec::new(),
            held: Vec::new(),
            next_slot: 0,
            shares: Shares::default(),
            stage_dev,
            stage_host,
            staged: 0,
            downloads: Vec::new(),
            downloading: false,
            downloaded: false,
            stats,
        })
    }

    /// The hub's table of shared device memory.
    pub fn shares_mut(&mut self) -> &mut Shares {
        &mut self.shares
    }

    /// Queues the conversion of a picture into the frame at `planes` (the session's
    /// `frame_target`), part by part: one part for a whole frame from one picture, two for
    /// the two fields of an interlaced frame. A picture in host memory is copied into the
    /// staging area and uploaded with the tick's plan; one on the card is bound where it is.
    /// Returns where the first part's picture lies in the frame, or `None` when the picture
    /// cannot be converted: nothing is queued then, and the caller gives the encoder
    /// something else.
    pub fn add_picture<D: SurfaceDevice>(
        &mut self,
        eng: &mut Engine<D>,
        format: Format,
        planes: &[DevBuf; 3],
        pitch: u32,
        parts: &[Part],
    ) -> Option<Fit> {
        let (w, h) = format.size();
        if parts.is_empty() {
            return None;
        }
        let end_slot = u16::try_from(parts.len() * 2)
            .ok()
            .and_then(|n| self.next_slot.checked_add(n))
            .filter(|&e| u32::from(e) <= DevRef::MAX_FOREIGN)?;
        // The classes first: a geometry the converter refuses is found before anything is
        // bound or queued.
        let mut made = Vec::with_capacity(parts.len());
        for part in parts {
            let pic = &part.pic;
            let ft = fit(pic, format);
            let key = ConvKey {
                sw: pic.width & !1,
                sh: pic.height & !1,
                bps: pic.bps,
                cx: ft.cx as u32,
                cy: ft.cy as u32,
                cw: ft.cw as u32,
                ch: ft.ch as u32,
                dw: ft.rw as u32,
                dh: ft.rh as u32,
                srows: part.srows,
                drows: part.drows,
                filter: Filter::Lanczos3,
                weave_lp: part.weave_lp,
            };
            if let Err(e) = self.conv.get(key, &mut self.ops) {
                tracing::debug!("a picture is not converted: {e}");
                self.stats.failed.inc();
                return None;
            }
            made.push((ft, key));
        }
        // Where each part's planes are: bound where they lie on the card, or staged.
        let staged_before = self.staged;
        let mut sources = Vec::with_capacity(parts.len());
        for (k, part) in parts.iter().enumerate() {
            let pic = &part.pic;
            let slot = self.next_slot + 2 * k as u16;
            let src = match pic.host_bytes() {
                None if self.shares.bind(eng.dev_mut(), pic, slot) => Some(Source {
                    y: DevRef::foreign(slot, 0),
                    sp_y: pic.y.pitch,
                    uv: DevRef::foreign(slot + 1, 0),
                    sp_uv: pic.uv.pitch,
                }),
                None => None,
                Some(bytes) => self.stage(eng.host_mut(), bytes).map(|at| Source {
                    y: DevRef::arena(at + pic.y.off),
                    sp_y: pic.y.pitch,
                    uv: DevRef::arena(at + pic.uv.off),
                    sp_uv: pic.uv.pitch,
                }),
            };
            let Some(src) = src else {
                if pic.host_bytes().is_some() {
                    self.stats.unstaged.inc();
                }
                self.staged = staged_before;
                self.stats.failed.inc();
                return None;
            };
            sources.push(src);
        }
        let mut full = true;
        for ((part, (ft, key)), src) in parts.iter().zip(&made).zip(sources) {
            let pic = &part.pic;
            let job = Job {
                key: *key,
                src,
                dst: rect(planes, pitch, ft.rx as u32, ft.ry as u32),
            };
            if let Err(e) = self.conv.add(job.key, job.src, job.dst, &mut self.ops) {
                // (the planes' alignment was checked when the picture was made)
                tracing::debug!("a picture is not converted: {e}");
                self.stats.failed.inc();
                return None;
            }
            self.jobs.push(job);
            full &= ft.rw as u32 == w && ft.rh as u32 == h;
            // Color: once for the rectangle (with the first field of two: both fields of a
            // frame are of one source).
            let to_709 = h >= 720;
            if (pic.bt709 != to_709 || pic.full_range) && part.drows != Rows::Bottom {
                self.cscs.push((
                    RectJob {
                        dst: job.dst,
                        w: ft.rw as u32,
                        h: ft.rh as u32,
                        yuv: 0,
                        overlay: None,
                    },
                    make_csc(pic.bt709, to_709, pic.full_range),
                    format.interlaced() && (pic.interlaced || parts.len() > 1),
                ));
            }
            self.held.push(Arc::clone(pic));
        }
        if !full {
            // black behind the picture (the fills run before the conversions)
            self.fills.push(RectJob {
                dst: rect(planes, pitch, 0, 0),
                w,
                h,
                yuv: 16 | (128 << 8) | (128 << 16),
                overlay: None,
            });
        }
        self.next_slot = end_slot;
        self.stats.pictures.inc();
        made.first().map(|m| m.0)
    }

    /// After this tick's conversions, copies `src` (a frame [`DevConv::add_picture`] wrote)
    /// into `dst` of the host arena. [`DevConv::downloaded`] says, after
    /// [`DevConv::finish`], whether it is there.
    pub fn add_download(&mut self, dst: HostBuf, src: DevBuf) {
        if dst.len == src.len {
            self.downloads.push((dst, src));
        }
    }

    /// Whether the last tick's downloads ([`DevConv::add_download`]) are in host memory.
    pub fn downloaded(&self) -> bool {
        self.downloaded
    }

    /// Copies a picture's bytes into the staging area of the host arena, for this tick's
    /// upload. Returns where they will be in the device arena, or `None` when the area is
    /// full.
    fn stage(&mut self, host: &mut [u8], bytes: &[u8]) -> Option<u64> {
        let len = (bytes.len() as u64).next_multiple_of(64);
        let dst = self.stage_host.slice(self.staged, bytes.len() as u64)?;
        // (the device side has the same size: checked once here)
        self.stage_dev.slice(self.staged, len)?;
        dst.of_mut(host)?.copy_from_slice(bytes);
        let at = self.stage_dev.off + self.staged;
        self.staged += len;
        Some(at)
    }

    /// Starts over with an empty converter: its classes' tables are no longer known to be on
    /// the device. Nothing of the old one may be in a plan in flight.
    fn reset(&mut self) {
        self.conv = Converter::new();
        self.low = Lowerer::new(self.dev, self.scratch);
        self.ops.clear();
        self.plan.clear();
    }

    /// Writes the tick's conversion plan and queues it on the kernel stream. Call before the
    /// encoder's tick; give the ticket to [`DevConv::finish`] after it.
    pub fn submit<D: SurfaceDevice>(&mut self, eng: &mut Engine<D>) -> Option<Ticket> {
        // (without jobs there may still be the tables of a class made for a picture that
        // was then refused: they are uploaded all the same, the converter counts on them)
        if self.jobs.is_empty() && self.ops.is_empty() {
            return None;
        }
        // what was staged this tick, in one upload ahead of the conversions that read it
        let upload = (self.staged > 0)
            .then(|| {
                self.stage_dev
                    .slice(0, self.staged)
                    .zip(self.stage_host.slice(0, self.staged))
            })
            .flatten();
        for attempt in 0..2 {
            for f in &self.fills {
                self.conv.fill(*f, &mut self.ops);
            }
            self.conv.run(&mut self.ops);
            for (j, m, il) in &self.cscs {
                self.conv.csc(*j, *m, *il, &mut self.ops);
            }
            self.plan.clear();
            if let Some((dst, src)) = upload {
                self.plan.main(tb_device::Op::Upload { dst, src });
            }
            self.low.begin();
            match self
                .low
                .lower(&self.conv, &self.ops, eng.host_mut(), &mut self.plan)
            {
                Ok(()) => break,
                Err(e) if attempt == 0 => {
                    // The region is full of classes of sizes no longer seen: start over with
                    // the classes of this tick's pictures. Nothing of the old converter is in
                    // a plan in flight (the last one was waited for in `finish`).
                    tracing::info!("the picture converter starts over: {e}");
                    self.stats.resets.inc();
                    self.reset();
                    for j in &self.jobs {
                        let _ = self.conv.add(j.key, j.src, j.dst, &mut self.ops);
                    }
                }
                Err(e) => {
                    tracing::error!("this tick's pictures on the card are not converted: {e}");
                    self.stats.failed.add(self.jobs.len() as u64);
                    self.reset();
                    return None;
                }
            }
        }
        self.ops.clear();
        // the converted frames that go to host memory, after the conversions on the stream
        for &(dst, src) in &self.downloads {
            self.plan.main(tb_device::Op::Download { dst, src });
        }
        if self.plan.steps.is_empty() {
            return None;
        }
        match eng.dev_mut().submit(&self.plan) {
            Ok(t) => {
                self.downloading = !self.downloads.is_empty();
                Some(t)
            }
            Err(e) => {
                // what the plan would have uploaded is not on the device
                tracing::warn!("the conversion plan was refused: {e}");
                self.stats.failed.add(self.jobs.len() as u64);
                self.reset();
                None
            }
        }
    }

    /// After the encoder's tick: waits for the conversion plan (it ran ahead of the tick's
    /// kernels on the same stream) and lets go of what it read.
    pub fn finish<D: SurfaceDevice>(&mut self, eng: &mut Engine<D>, ticket: Option<Ticket>) {
        let mut ok = ticket.is_some();
        if let Some(t) = ticket
            && let Err(e) = eng.dev_mut().wait(t, None).status
        {
            tracing::warn!("the conversion plan failed: {e}");
            self.stats.failed.add(self.jobs.len() as u64);
            self.reset();
            ok = false;
        }
        self.downloaded = ok && std::mem::take(&mut self.downloading);
        self.downloads.clear();
        self.jobs.clear();
        self.fills.clear();
        self.cscs.clear();
        self.next_slot = 0;
        self.staged = 0;
        eng.dev_mut().unbind();
        // the worker gets the slots back now; surfaces whose pool has gone are unmapped
        self.held.clear();
        self.shares.prune(eng.dev_mut());
        self.stats.surfaces.set(self.shares.imports() as u64);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::surface::tests::nv12;
    use tb_device::{Device, Op};
    use tb_device_ref::RefDevice;
    use tb_m2v_encoder::{SessionConfig, SessionId};

    fn desc(w: u32, h: u32, sar: Option<(u32, u32)>) -> tb_media::VideoFrameDesc {
        let mut d = nv12(w, h, w.next_multiple_of(64));
        d.sample_aspect = sar.and_then(|(n, d)| tb_media::Rational::new(n, d).ok());
        // (BT.709 whatever the height, so that no test below converts colors unasked)
        d.matrix = tb_media::Matrix::Bt709;
        d
    }

    /// An NV12 picture of one color.
    fn flat(w: u32, h: u32, sar: Option<(u32, u32)>, yuv: [u8; 3]) -> Arc<DevicePicture> {
        let d = desc(w, h, sar);
        let pitch = d.planes[0].stride as usize;
        let mut bytes = vec![yuv[0]; pitch * h as usize];
        for _ in 0..pitch * (h as usize).div_ceil(2) / 2 {
            bytes.extend_from_slice(&yuv[1..]);
        }
        Arc::new(DevicePicture::from_bytes(&d, bytes).unwrap())
    }

    #[test]
    fn pictures_are_fitted_with_bars_and_described() {
        use tb_m2v_syntax::afd::{Bars, PILLAR_4_3};
        let pic = |w, h, sar| flat(w, h, sar, [16, 128, 128]);
        // 16:9 into 16:9, any size: the whole frame
        for (w, h) in [(1920, 1080), (1280, 720), (3840, 2160), (640, 360)] {
            let f = fit(&pic(w, h, None), Format::F1080i);
            assert_eq!((f.rx, f.ry, f.rw, f.rh), (0, 0, 1920, 1080), "{w}x{h}");
            assert_eq!(active_format(&f, Format::F1080i), ActiveFormat::FULL);
        }
        // 4:3 into 16:9: pillars, the rectangle a multiple of 8 wide
        let f = fit(&pic(640, 480, None), Format::F1080i);
        assert_eq!((f.rx, f.ry, f.rw, f.rh), (240, 0, 1440, 1080));
        assert_eq!(
            active_format(&f, Format::F1080i),
            ActiveFormat {
                afd: PILLAR_4_3,
                bars: Some(Bars::LeftRight {
                    left_end: 239,
                    right_start: 1680
                })
            }
        );
        // 16:9 into the 4:3 frame of 480i (samples 10:11): letterbox, rows in fours
        let f = fit(&pic(1920, 1080, None), Format::F480i);
        assert_eq!((f.rx, f.rw, f.ry, f.rh), (0, 704, 60, 360));
        // 2.4:1 in 1080i: 800 lines, the bars of ST 2016-1 Table B.3
        let f = fit(&pic(1920, 800, None), Format::F1080i);
        assert_eq!((f.ry, f.rh), (140, 800));
        assert_eq!(
            active_format(&f, Format::F1080i),
            ActiveFormat {
                afd: tb_m2v_syntax::afd::WIDER,
                bars: Some(Bars::TopBottom {
                    top_end: 653,
                    bottom_start: 491
                })
            }
        );
        // anamorphic SD (720x480 with 32:27 samples is 16:9) fills an HD frame
        let f = fit(&pic(720, 480, Some((32, 27))), Format::F720p);
        assert_eq!((f.rx, f.ry, f.rw, f.rh), (0, 0, 1280, 720));
    }

    /// SPEC §9.4.3: a picture at the frame's own raster is the frame sample for sample, by
    /// either reading of a 720-wide 4:3 picture's samples; a picture of another shape at
    /// that raster is fitted as before; a 720×480 picture into 704 is scaled, as before.
    #[test]
    fn a_picture_at_the_frames_raster_is_not_resampled() {
        let pic = |w, h, sar| flat(w, h, sar, [16, 128, 128]);
        let whole = |f: Fit, w: i32, h: i32| {
            (f.cx, f.cy, f.cw, f.ch, f.rx, f.ry, f.rw, f.rh) == (0, 0, w, h, 0, 0, w, h)
        };
        for sar in [Some((8, 9)), Some((10, 11))] {
            let f = fit(&pic(720, 480, sar), Format::F480i720);
            assert!(whole(f, 720, 480), "{sar:?} {f:?}");
            assert_eq!(active_format(&f, Format::F480i720), ActiveFormat::FULL);
        }
        let f = fit(&pic(1440, 1080, Some((4, 3))), Format::F1080i1440);
        assert!(whole(f, 1440, 1080), "{f:?}");
        let f = fit(&pic(640, 480, Some((1, 1))), Format::F480i640);
        assert!(whole(f, 640, 480), "{f:?}");
        // a 16:9 DVD picture at 720×480 into the 4:3 frame: letterboxed, every column kept
        let f = fit(&pic(720, 480, Some((32, 27))), Format::F480i720);
        assert_eq!((f.rx, f.rw, f.ry, f.rh), (0, 720, 60, 360));
        // into the 704 raster: the 720 samples scaled into 704
        let f = fit(&pic(720, 480, Some((8, 9))), Format::F480i);
        assert_eq!((f.cw, f.rw), (720, 704));
    }

    /// SPEC §9.4.3: a 16:9 frame of 480 lines. A 16:9 picture fills it (at the frame's own
    /// raster sample for sample, by either reading of its samples), a 4:3 picture is
    /// pillarboxed in it with AFD 1001 and bar data, and the 4:3 frame of the same raster
    /// still letterboxes the 16:9 picture.
    #[test]
    fn a_wide_480_line_frame_is_filled_by_a_wide_picture() {
        use tb_m2v_syntax::afd::{Bars, LETTER_16_9, PILLAR_4_3};
        let pic = |w, h, sar| flat(w, h, sar, [16, 128, 128]);
        let whole = |f: Fit, w: i32, h: i32| {
            (f.cx, f.cy, f.cw, f.ch, f.rx, f.ry, f.rw, f.rh) == (0, 0, w, h, 0, 0, w, h)
        };
        // a 16:9 DVD picture, by H.262's samples (32:27) and by SCTE 128-1's (40:33)
        for sar in [Some((32, 27)), Some((40, 33))] {
            let f = fit(&pic(720, 480, sar), Format::F480i720Wide);
            assert!(whole(f, 720, 480), "{sar:?} {f:?}");
            assert_eq!(active_format(&f, Format::F480i720Wide), ActiveFormat::FULL);
        }
        let f = fit(&pic(704, 480, Some((40, 33))), Format::F480iWide);
        assert!(whole(f, 704, 480), "{f:?}");
        // an HD picture into the class's raster as a 16:9 frame: every line used
        for (w, h) in [(1920, 1080), (1280, 720)] {
            let f = fit(&pic(w, h, None), Format::F480iWide);
            assert_eq!((f.rx, f.ry, f.rw, f.rh), (0, 0, 704, 480), "{w}");
            assert_eq!(active_format(&f, Format::F480iWide), ActiveFormat::FULL);
        }
        // a 640×480 picture with 4:3 samples (16:9) has no 16:9 row: scaled into 704
        let f = fit(&pic(640, 480, Some((4, 3))), Format::F480iWide);
        assert_eq!((f.cw, f.rx, f.ry, f.rw, f.rh), (640, 0, 0, 704, 480));
        // a 4:3 picture in the 16:9 frame: pillars, three quarters of the width
        for (format, sar) in [
            (Format::F480i720Wide, Some((8, 9))),
            (Format::F480iWide, Some((10, 11))),
        ] {
            let (w, _) = format.size();
            let f = fit(&pic(w, 480, sar), format);
            assert_eq!((f.ry, f.rh), (0, 480), "{f:?}");
            assert!((f.rw - w as i32 * 3 / 4).abs() <= 8, "{f:?}");
            assert_eq!(f.rx * 2 + f.rw, w as i32, "{f:?}");
            let af = active_format(&f, format);
            assert_eq!(af.afd, PILLAR_4_3, "{f:?}");
            // (480-line pixels are numbered over 720: coded pixel x of 704 is 8 + x)
            let off = (720 - w as i32) / 2;
            assert_eq!(
                af.bars,
                Some(Bars::LeftRight {
                    left_end: (off + f.rx - 1) as u16,
                    right_start: (off + f.rx + f.rw) as u16,
                })
            );
        }
        // and the 4:3 frames as before: the 16:9 picture letterboxed
        let f = fit(&pic(720, 480, Some((32, 27))), Format::F480i720);
        assert_eq!((f.rx, f.rw, f.ry, f.rh), (0, 720, 60, 360));
        assert_eq!(active_format(&f, Format::F480i720).afd, LETTER_16_9);
    }

    /// An engine on the reference device with one session of `format`, set up, and the
    /// conversion path.
    fn engine(format: Format) -> (Engine<RefDevice>, SessionId, DevConv) {
        let (w, h) = format.size();
        let (fps_n, fps_d) = format.fps();
        let cfg = SessionConfig {
            w,
            h,
            fps_n,
            fps_d,
            interlaced: format.interlaced(),
            tff: true,
            gop: format.gop(),
            m: 3,
            max_bitrate: 8_000_000,
            vbv_bits: 112 * 16_384,
            bitrate: 8_000_000,
            capacity: 1,
            ..SessionConfig::default()
        };
        let bytes = device_bytes(1);
        let arenas =
            crate::video::arena_sizes(std::slice::from_ref(&cfg), bytes, STAGE_BYTES, (0, 0))
                .unwrap();
        let dev = RefDevice::new(arenas).unwrap();
        let mut eng = Engine::new(dev, crate::video::encoder_options(), 5.0);
        let sid = eng.enc_mut().open(&cfg).unwrap();
        eng.settle().unwrap();
        let dc = DevConv::new(&mut eng, bytes, STAGE_BYTES, ConvStats::default()).unwrap();
        (eng, sid, dc)
    }

    /// The session's input planes as they are on the device: rows of `pitch` (chroma: half).
    fn target(eng: &mut Engine<RefDevice>, sid: SessionId) -> ([Vec<u8>; 3], usize) {
        let (planes, pitch) = eng.enc().frame_target(sid).unwrap();
        let read = planes.map(|b| {
            let dst = eng.enc_mut().reserve_host(b.len).unwrap();
            let mut p = Plan::new();
            p.main(Op::Download { dst, src: b });
            let t = eng.dev_mut().submit(&p).unwrap();
            eng.dev_mut().wait(t, None).status.unwrap();
            dst.of(eng.dev().host()).unwrap().to_vec()
        });
        (read, pitch as usize)
    }

    /// Converts `parts` into the session's frame and reads the frame back.
    fn convert(format: Format, parts: &[Part]) -> (Option<Fit>, [Vec<u8>; 3], usize) {
        let (mut eng, sid, mut dc) = engine(format);
        let (planes, pitch) = eng.enc().frame_target(sid).unwrap();
        let fit = dc.add_picture(&mut eng, format, &planes, pitch, parts);
        let ticket = dc.submit(&mut eng);
        dc.finish(&mut eng, ticket);
        let (got, pitch) = target(&mut eng, sid);
        (fit, got, pitch)
    }

    /// A whole picture of one instant into one field of the frame.
    fn field(pic: Arc<DevicePicture>, drows: Rows) -> Part {
        Part {
            pic,
            srows: Rows::All,
            drows,
            weave_lp: false,
        }
    }

    /// The H.264 path: a picture converted into unpadded planes of the program's size outside
    /// the encoder's batches, and downloaded into host memory by the same plan
    /// (`crate::encode::x264`): a 4:3 picture into 1080i, pillarboxed, colors kept, the bars
    /// black.
    #[test]
    fn a_converted_picture_is_downloaded_for_an_encoder_in_host_memory() {
        let format = Format::F1080i;
        let (w, h) = format.size();
        let (ly, lc) = (u64::from(w * h), u64::from((w / 2) * (h / 2)));
        let (mut eng, _sid, mut dc) = engine(format);
        let len = ly + 2 * lc;
        let dev = eng.enc_mut().reserve_device(len).unwrap();
        let host = eng.enc_mut().reserve_host(len).unwrap();
        let planes = [
            dev.slice(0, ly).unwrap(),
            dev.slice(ly, lc).unwrap(),
            dev.slice(ly + lc, lc).unwrap(),
        ];
        let pic = flat(640, 480, None, [180, 100, 160]);
        let fit = dc
            .add_picture(&mut eng, format, &planes, w, &[Part::frame(pic)])
            .unwrap();
        assert_eq!((fit.rx, fit.rw), (240, 1440));
        dc.add_download(host, dev);
        let ticket = dc.submit(&mut eng);
        dc.finish(&mut eng, ticket);
        assert!(dc.downloaded());
        let got = host.of(eng.dev().host()).unwrap();
        let (y, u) = (&got[..ly as usize], &got[ly as usize..(ly + lc) as usize]);
        let at = |row: u32, x: u32| y[(row * w + x) as usize];
        // inside the picture its colors, in the bars black
        assert!(near(at(540, 960), 180) && near(u[(270 * w / 2 + 480) as usize], 100));
        assert_eq!((at(540, 100), at(540, 1800)), (16, 16));
        // the next tick downloads nothing until asked again
        let ticket = dc.submit(&mut eng);
        dc.finish(&mut eng, ticket);
        assert!(!dc.downloaded());
    }

    fn near(a: u8, b: u8) -> bool {
        a.abs_diff(b) <= 1
    }

    /// A picture on the "card" of the reference device comes out in the encoder's planes at
    /// the program's size, in its colors.
    #[test]
    fn a_picture_on_the_card_fills_the_encoders_planes() {
        let (fit, [y, u, v], pitch) = convert(
            Format::F720p,
            &[Part::frame(flat(640, 360, None, [90, 100, 160]))],
        );
        let fit = fit.unwrap();
        assert_eq!((fit.rw, fit.rh), (1280, 720));
        for row in [0, 1, 359, 718, 719] {
            assert!(
                y[row * pitch..row * pitch + 1280]
                    .iter()
                    .all(|&s| near(s, 90)),
                "luma row {row}"
            );
        }
        for row in [0, 179, 359] {
            let at = row * pitch / 2;
            assert!(
                u[at..at + 640].iter().all(|&s| near(s, 100)),
                "Cb row {row}"
            );
            assert!(
                v[at..at + 640].iter().all(|&s| near(s, 160)),
                "Cr row {row}"
            );
        }
    }

    /// A 4:3 picture in a 16:9 frame: black pillars, the picture between them.
    #[test]
    fn a_narrower_picture_gets_black_bars() {
        let (fit, [y, u, _], pitch) = convert(
            Format::F720p,
            &[Part::frame(flat(640, 480, None, [200, 128, 128]))],
        );
        let fit = fit.unwrap();
        assert_eq!((fit.rx, fit.rw, fit.rh), (160, 960, 720));
        for row in [0, 360, 719] {
            let r = &y[row * pitch..row * pitch + 1280];
            assert!(r[..160].iter().all(|&s| s == 16), "left bar, row {row}");
            assert!(r[160..1120].iter().all(|&s| near(s, 200)), "row {row}");
            assert!(r[1120..].iter().all(|&s| s == 16), "right bar, row {row}");
        }
        assert!(u[..640].iter().all(|&s| near(s, 128)));
    }

    /// Film mode's woven frame: the top field's lines from one picture on the card, the
    /// bottom field's from another.
    #[test]
    fn two_pictures_are_woven_into_the_fields_of_a_frame() {
        let (fit, [y, ..], pitch) = convert(
            Format::F480i,
            &[
                field(flat(640, 480, None, [60, 128, 128]), Rows::Top),
                field(flat(640, 480, None, [200, 128, 128]), Rows::Bottom),
            ],
        );
        assert_eq!(fit.map(|f| (f.rw, f.rh)), Some((704, 480)));
        for row in 0..480 {
            let want = if row % 2 == 0 { 60 } else { 200 };
            assert!(
                y[row * pitch..row * pitch + 704]
                    .iter()
                    .all(|&s| near(s, want)),
                "row {row}"
            );
        }
    }

    /// A picture the converter cannot take is refused whole, before anything is queued, and
    /// the converter still works afterwards (the class it made for the refused picture's
    /// first field is on the device like any other).
    #[test]
    fn a_refused_picture_queues_nothing() {
        let format = Format::F480i;
        let (mut eng, sid, mut dc) = engine(format);
        let (planes, pitch) = eng.enc().frame_target(sid).unwrap();
        let good = flat(640, 480, None, [77, 128, 128]);
        // two samples wide: smaller than the filter
        let tiny = flat(2, 2, None, [50, 128, 128]);
        let parts = [
            field(Arc::clone(&good), Rows::Top),
            field(tiny, Rows::Bottom),
        ];
        assert!(
            dc.add_picture(&mut eng, format, &planes, pitch, &parts)
                .is_none()
        );
        assert_eq!(dc.stats.failed.get(), 1);
        let ticket = dc.submit(&mut eng);
        dc.finish(&mut eng, ticket);
        // nothing was written into the frame
        let (before, _) = target(&mut eng, sid);
        assert!(before[0].iter().all(|&s| s == 0));
        let parts = [Part::frame(good)];
        assert!(
            dc.add_picture(&mut eng, format, &planes, pitch, &parts)
                .is_some()
        );
        let ticket = dc.submit(&mut eng);
        dc.finish(&mut eng, ticket);
        let ([y, ..], pitch) = target(&mut eng, sid);
        assert!(y[..704].iter().all(|&s| near(s, 77)));
        assert!(
            y[479 * pitch..479 * pitch + 704]
                .iter()
                .all(|&s| near(s, 77))
        );
        assert_eq!(dc.stats.pictures.get(), 1);
    }

    /// A converter whose memory is full of classes starts over and converts all the same.
    #[test]
    fn a_full_converter_starts_over() {
        let format = Format::F480i;
        let (mut eng, sid, mut dc) = engine(format);
        let (planes, pitch) = eng.enc().frame_target(sid).unwrap();
        // every source size is a class of its own, each with intermediate planes
        for k in 0..400u32 {
            let p = flat(
                256 + 8 * (k % 200),
                240 + 2 * (k / 200),
                None,
                [99, 128, 128],
            );
            let parts = [Part::frame(p)];
            assert!(
                dc.add_picture(&mut eng, format, &planes, pitch, &parts)
                    .is_some()
            );
            let ticket = dc.submit(&mut eng);
            dc.finish(&mut eng, ticket);
            if dc.stats.resets.get() > 0 {
                break;
            }
        }
        assert!(dc.stats.resets.get() > 0, "the region never filled");
        assert_eq!(dc.stats.failed.get(), 0);
        // the picture of the tick that started over is in the frame
        let ([y, ..], pitch) = target(&mut eng, sid);
        assert!(
            y[240 * pitch..240 * pitch + 704]
                .iter()
                .any(|&s| near(s, 99))
        );
    }
}
