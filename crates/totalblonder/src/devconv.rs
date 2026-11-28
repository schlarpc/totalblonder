//! The hub's conversion of pictures that are on the card ([`crate::surface`]) into the
//! encoder's input planes, with the conversion kernels (`tb-convert`): size, aspect (fitted
//! with bars, as the worker's software path fits), color matrix and range, 8 or 10 bits.
//!
//! Per tick: [`DevConv::add_picture`] for every session whose picture is on the card (it binds
//! the picture's planes to foreign slots and queues its jobs; a picture it cannot take is
//! refused before the encoder is told anything), [`DevConv::submit`] before the encoder's tick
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

/// Device memory of the conversion path for a line-up in which `programs` programs have a
/// live input: room for the classes of a few source sizes per program (a class of a 1080-line
/// source into a 1920-wide picture takes 3 MiB of intermediate planes; a 2160-line source
/// twice that and 25 MiB of half-size frames).
pub fn device_bytes(programs: usize) -> u64 {
    (64 << 20) + programs as u64 * (32 << 20)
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
    /// Decoder surfaces mapped now (AMD).
    pub surfaces: Gauge,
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
    let (an, ad) = format.display_aspect();
    describe(
        raster,
        an * 3 > ad * 4,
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
    stats: ConvStats,
}

impl DevConv {
    /// Takes the conversion path's memory out of the encoder's arenas (`device_bytes` of the
    /// device arena, [`SCRATCH`] of the host arena). `None`: the arenas were not sized for it.
    pub fn new<D: SurfaceDevice>(
        eng: &mut Engine<D>,
        device_bytes: u64,
        stats: ConvStats,
    ) -> Option<Self> {
        let dev = eng.enc_mut().reserve_device(device_bytes)?;
        let scratch = eng.enc_mut().reserve_host(SCRATCH)?;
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
            stats,
        })
    }

    /// The hub's table of shared device memory.
    pub fn shares_mut(&mut self) -> &mut Shares {
        &mut self.shares
    }

    /// Queues the conversion of a picture into the frame at `planes` (the session's
    /// `frame_target`): each part into the rows given (`All`: the whole frame from one
    /// picture, scaled as a frame as the worker's software path scales it; `Top` and
    /// `Bottom`: the two fields of an interlaced frame from two pictures).
    /// Returns where the first part's picture lies in the frame, or `None` when the picture
    /// cannot be converted: nothing is queued then, and the caller gives the encoder
    /// something else.
    pub fn add_picture<D: SurfaceDevice>(
        &mut self,
        dev: &mut D,
        format: Format,
        planes: &[DevBuf; 3],
        pitch: u32,
        parts: &[(Arc<DevicePicture>, Rows)],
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
        for (pic, drows) in parts {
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
                // A field of the frame from a picture whose own fields are two instants: its
                // field of the same parity. From a picture of one instant: all of its rows.
                srows: if pic.interlaced { *drows } else { Rows::All },
                drows: *drows,
                filter: Filter::Lanczos3,
                weave_lp: false,
            };
            if let Err(e) = self.conv.get(key, &mut self.ops) {
                tracing::debug!("a picture on the card is not converted: {e}");
                self.stats.failed.inc();
                return None;
            }
            made.push((ft, key));
        }
        for (k, (pic, _)) in parts.iter().enumerate() {
            if !self.shares.bind(dev, pic, self.next_slot + 2 * k as u16) {
                self.stats.failed.inc();
                return None;
            }
        }
        let mut full = true;
        for (k, ((pic, drows), (ft, key))) in parts.iter().zip(&made).enumerate() {
            let slot = self.next_slot + 2 * k as u16;
            let job = Job {
                key: *key,
                src: Source {
                    y: DevRef::foreign(slot, 0),
                    sp_y: pic.y.pitch,
                    uv: DevRef::foreign(slot + 1, 0),
                    sp_uv: pic.uv.pitch,
                },
                dst: rect(planes, pitch, ft.rx as u32, ft.ry as u32),
            };
            if let Err(e) = self.conv.add(job.key, job.src, job.dst, &mut self.ops) {
                // (the planes' alignment was checked when the picture was made)
                tracing::debug!("a picture on the card is not converted: {e}");
                self.stats.failed.inc();
                return None;
            }
            self.jobs.push(job);
            full &= ft.rw as u32 == w && ft.rh as u32 == h;
            // Color: once for the rectangle (with the first field of two: both fields of a
            // frame are of one source).
            let to_709 = h >= 720;
            if (pic.bt709 != to_709 || pic.full_range) && *drows != Rows::Bottom {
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
        for attempt in 0..2 {
            for f in &self.fills {
                self.conv.fill(*f, &mut self.ops);
            }
            self.conv.run(&mut self.ops);
            for (j, m, il) in &self.cscs {
                self.conv.csc(*j, *m, *il, &mut self.ops);
            }
            self.plan.clear();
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
        if self.plan.steps.is_empty() {
            return None;
        }
        match eng.dev_mut().submit(&self.plan) {
            Ok(t) => Some(t),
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
        if let Some(t) = ticket
            && let Err(e) = eng.dev_mut().wait(t, None).status
        {
            tracing::warn!("the conversion plan failed: {e}");
            self.stats.failed.add(self.jobs.len() as u64);
            self.reset();
        }
        self.jobs.clear();
        self.fills.clear();
        self.cscs.clear();
        self.next_slot = 0;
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
        // anamorphic SD (720x480 with 32:27 samples is 16:9) fills an HD frame
        let f = fit(&pic(720, 480, Some((32, 27))), Format::F720p);
        assert_eq!((f.rx, f.ry, f.rw, f.rh), (0, 0, 1280, 720));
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
        let arenas = crate::video::arena_sizes(std::slice::from_ref(&cfg), bytes).unwrap();
        let dev = RefDevice::new(arenas).unwrap();
        let mut eng = Engine::new(dev, crate::video::encoder_options(), 5.0);
        let sid = eng.enc_mut().open(&cfg).unwrap();
        eng.settle().unwrap();
        let dc = DevConv::new(&mut eng, bytes, ConvStats::default()).unwrap();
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
    fn convert(
        format: Format,
        parts: &[(Arc<DevicePicture>, Rows)],
    ) -> (Option<Fit>, [Vec<u8>; 3], usize) {
        let (mut eng, sid, mut dc) = engine(format);
        let (planes, pitch) = eng.enc().frame_target(sid).unwrap();
        let fit = dc.add_picture(eng.dev_mut(), format, &planes, pitch, parts);
        let ticket = dc.submit(&mut eng);
        dc.finish(&mut eng, ticket);
        let (got, pitch) = target(&mut eng, sid);
        (fit, got, pitch)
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
            &[(flat(640, 360, None, [90, 100, 160]), Rows::All)],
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
            &[(flat(640, 480, None, [200, 128, 128]), Rows::All)],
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
                (flat(640, 480, None, [60, 128, 128]), Rows::Top),
                (flat(640, 480, None, [200, 128, 128]), Rows::Bottom),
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
        let parts = [(Arc::clone(&good), Rows::Top), (tiny, Rows::Bottom)];
        assert!(
            dc.add_picture(eng.dev_mut(), format, &planes, pitch, &parts)
                .is_none()
        );
        assert_eq!(dc.stats.failed.get(), 1);
        let ticket = dc.submit(&mut eng);
        dc.finish(&mut eng, ticket);
        // nothing was written into the frame
        let (before, _) = target(&mut eng, sid);
        assert!(before[0].iter().all(|&s| s == 0));
        let parts = [(good, Rows::All)];
        assert!(
            dc.add_picture(eng.dev_mut(), format, &planes, pitch, &parts)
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
            let parts = [(p, Rows::All)];
            assert!(
                dc.add_picture(eng.dev_mut(), format, &planes, pitch, &parts)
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
