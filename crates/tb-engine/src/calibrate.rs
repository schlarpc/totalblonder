//! Which kernels the encoder runs fastest with on the card at hand, where the image has a
//! choice.
//!
//! `k_xf` exists in four sizes of thread block (`tb_device::kernel::XF_BLOCKS`). Two cards
//! were measured and they disagree by a fifth of the encoder's throughput
//! (`tb_kernel_abi::XB`, `XB_HIP`). The motion kernels exist in two forms
//! (`tb_device::kernel::Sad`): two NVIDIA cards were measured and they disagree as well (an
//! RTX 3090 gains 8 to 9 % from the form an RTX 2000 Ada loses 2 to 3 % with). So what a
//! device starts from is a guess for every other card. [`kernels`] times the choices at
//! start: the real encoder on the sessions it is about to run, fed a moving synthetic
//! picture, a few ticks per choice, the choices in turn over several rounds; first the sizes
//! of the transform kernel, then, with the size chosen, the forms of the motion kernels (on a
//! device where they are different code).
//!
//! The measure is the median tick of a choice in a round, which a stall of the card does not
//! move (on the AMD card the driver evicts a process's queues for 100 ms now and then), and of
//! the rounds the fastest: another user of the card (a transcode beside the encoder) makes a
//! round slower, never faster, and one such round must not decide. The first round only warms
//! the card up. A choice replaces the device's usual one when it is at least 3 % faster:
//! below that two runs of the same choice differ as much. Coded streams do not depend on it.

use std::time::{Duration, Instant};

use tb_device::kernel::{Sad, XF_BLOCKS};
use tb_m2v_encoder::{EncoderOptions, FrameSource, SessionConfig, SessionId};

use crate::device::TickDevice;
use crate::engine::{Engine, Kernels};

/// Rounds over the choices of a stage (sizes, forms); the first is not counted.
const ROUNDS: usize = 4;
/// Ticks per choice and round, and how many of them are left out at the start (the first
/// pictures of a session are not what it codes later).
const TICKS: usize = 24;
const SKIP: usize = 8;
/// Macroblocks per tick the sessions of the timing may have together (four 1080-line pictures):
/// more sessions make the timing longer, not better.
const MAX_MBS: u64 = 4 * 8160;
/// No further round of a stage is begun that would end the stage later than this (one
/// counted round is always run).
const BUDGET: Duration = Duration::from_millis(2500);
/// A choice replaces the device's usual one when its median tick is below this share of it.
const GAIN: f64 = 0.97;

/// What a timing found.
#[derive(Clone, Debug, PartialEq)]
pub struct Calibration {
    /// The size of the transform kernel's thread blocks to run with.
    pub chosen: u32,
    /// The device's usual size.
    pub usual: u32,
    /// Median tick per size in milliseconds, in the order of `XF_BLOCKS`; empty when nothing
    /// was timed.
    pub median_ms: Vec<(u32, f64)>,
    /// The form of the motion kernels to run with.
    pub sad: Sad,
    /// The device's usual form.
    pub sad_usual: Sad,
    /// Median tick per form in milliseconds (with the size chosen), in the order of the
    /// device's forms; empty when nothing was timed or the device has one form only.
    pub sad_median_ms: Vec<(Sad, f64)>,
    /// Why nothing was timed, or why the timing was given up.
    pub skipped: Option<String>,
    /// How long the timing took.
    pub took: Duration,
}

impl Calibration {
    /// The kernels to run with.
    pub fn kernels(&self) -> Kernels {
        Kernels {
            xf_blocks: self.chosen,
            sad: self.sad,
        }
    }

    /// What was found, for a log or a console: `blocks of 8 (usual 8; 8: 1.234 ms, ...),
    /// sums plain (usual plain; ...)`.
    pub fn summary(&self) -> String {
        fn list<T: std::fmt::Display>(m: &[(T, f64)]) -> String {
            m.iter()
                .map(|(c, ms)| format!("; {c}: {ms:.3} ms"))
                .collect()
        }
        let sads: Vec<(&str, f64)> = self
            .sad_median_ms
            .iter()
            .map(|(s, ms)| (s.name(), *ms))
            .collect();
        format!(
            "transform blocks of {} (usual {}{}), motion sums {} (usual {}{})",
            self.chosen,
            self.usual,
            list(&self.median_ms),
            self.sad.name(),
            self.sad_usual.name(),
            list(&sads),
        )
    }
}

/// The synthetic picture: a 256 x 256 tile of blocky texture and noise that moves three pixels
/// to the left and one up per frame (planar 4:2:0, `w` x `h` luma), so that the search finds
/// vectors and the transform has coefficients to store.
struct Tile(Vec<u8>);

impl Tile {
    fn new() -> Self {
        let mut s = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (s >> 32) as u8
        };
        let coarse: Vec<u8> = (0..256).map(|_| next()).collect();
        let t = (0..256 * 256)
            .map(|i| {
                let (x, y) = (i & 255, i >> 8);
                let c = u16::from(coarse[(y >> 4) * 16 + (x >> 4)]);
                ((3 * c + u16::from(next())) / 4) as u8
            })
            .collect();
        Self(t)
    }

    fn plane(&self, out: &mut [u8], w: usize, frame: usize, step: usize) {
        if w == 0 {
            return;
        }
        for (y, row) in out.chunks_mut(w).enumerate() {
            let src = &self.0[((y * step + frame) & 255) * 256..][..256];
            let mut x0 = (3 * frame) & 255;
            for chunk in row.chunks_mut(256) {
                for (o, i) in chunk.iter_mut().zip(src.iter().cycle().skip(x0)) {
                    *o = *i;
                }
                x0 = (x0 + chunk.len()) & 255;
            }
        }
    }

    fn frame(&self, out: &mut [u8], w: usize, h: usize, frame: usize) {
        let ysz = (w * h).min(out.len());
        let (y, c) = out.split_at_mut(ysz);
        self.plane(y, w, frame, 1);
        let csz = (ysz / 4).min(c.len());
        let (u, v) = c.split_at_mut(csz);
        self.plane(u, w / 2, frame, 2);
        let vsz = csz.min(v.len());
        self.plane(&mut v[..vsz], w / 2, frame + 64, 2);
    }
}

/// One choice's ticks on a fresh encoder; the device back, and the tick times in milliseconds
/// (or why not).
fn time_choice<D: TickDevice>(
    dev: D,
    opt: &EncoderOptions,
    cfgs: &[SessionConfig],
    device_timeout: f64,
    kernels: Kernels,
    tile: &Tile,
) -> (D, Result<Vec<f64>, String>) {
    let mut eng = Engine::with_kernels(dev, *opt, device_timeout, kernels);
    let mut run = || -> Result<Vec<f64>, String> {
        let mut ids: Vec<(SessionId, usize, usize, i64)> = Vec::new();
        for c in cfgs {
            let id = eng.enc_mut().open(c).map_err(|e| e.to_string())?;
            let per = 90_000 * i64::from(c.fps_d) / i64::from(c.fps_n.max(1));
            ids.push((id, c.w as usize, c.h as usize, per));
        }
        let mut ms = Vec::with_capacity(TICKS - SKIP);
        for t in 0..TICKS {
            for &(id, w, h, per) in &ids {
                let buf = eng.enc().frame_buffer(id).map_err(|e| e.to_string())?;
                let out = buf
                    .of_mut(eng.host_mut())
                    .ok_or("a frame buffer outside the host arena")?;
                tile.frame(out, w, h, t);
                eng.enc_mut()
                    .submit(id, FrameSource::Host, t as i64 * per, &[])
                    .map_err(|e| e.to_string())?;
            }
            let began = Instant::now();
            eng.tick(None).map_err(|e| e.to_string())?;
            if t >= SKIP {
                ms.push(1e3 * began.elapsed().as_secs_f64());
            }
            for &(id, ..) in &ids {
                while let Some(au) = eng.enc_mut().take_output(id) {
                    eng.enc_mut().recycle(au.data);
                }
            }
        }
        eng.settle().map_err(|e| e.to_string())?;
        match &eng.first_error {
            Some(e) => Err(e.to_string()),
            None => Ok(ms),
        }
    };
    let r = run();
    (eng.into_dev(), r)
}

/// One stage: the choices in turn over [`ROUNDS`] rounds within [`BUDGET`]; the device back,
/// and for each choice in their order the median tick of its fastest counted round (or why
/// not).
fn time_stage<D: TickDevice>(
    mut dev: D,
    opt: &EncoderOptions,
    cfgs: &[SessionConfig],
    device_timeout: f64,
    choices: &[Kernels],
    tile: &Tile,
) -> (D, Result<Vec<f64>, String>) {
    let started = Instant::now();
    let mut best = vec![f64::INFINITY; choices.len()];
    for round in 0..ROUNDS {
        for (i, &k) in choices.iter().enumerate() {
            let (d, r) = time_choice(dev, opt, cfgs, device_timeout, k, tile);
            dev = d;
            match r {
                Ok(mut ms) if round > 0 && !ms.is_empty() => best[i] = best[i].min(median(&mut ms)),
                Ok(_) => {}
                Err(e) => return (dev, Err(e)),
            }
        }
        // (rounds take about as long as each other)
        let spent = started.elapsed();
        if round > 0 && spent + spent / (round as u32 + 1) > BUDGET {
            break;
        }
    }
    (dev, Ok(best))
}

/// The choice to run with: the fastest, if it beats the usual one by [`GAIN`] (or the usual one
/// was not timed); else the usual one.
fn choose<T: Copy + PartialEq>(usual: T, median_ms: &[(T, f64)]) -> T {
    let Some(best) = median_ms.iter().copied().min_by(|a, b| a.1.total_cmp(&b.1)) else {
        return usual;
    };
    match median_ms.iter().find(|m| m.0 == usual) {
        Some(u) if best.1 >= GAIN * u.1 => usual,
        _ => best.0,
    }
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

/// Times the sizes of the transform kernel and then the forms of the motion kernels on `dev`
/// with the sessions `cfgs` (as many of them as stay within four 1080-line pictures per tick)
/// and says which to run with. Nothing is timed on a device whose clock is not the wall clock
/// (the reference adapter) or without sessions; whatever goes wrong, the answer is what the
/// device usually runs. The device comes back with nothing in flight; its arenas hold what the
/// timing left there.
pub fn kernels<D: TickDevice>(
    dev: D,
    opt: &EncoderOptions,
    cfgs: &[SessionConfig],
    device_timeout: f64,
) -> (D, Calibration) {
    let started = Instant::now();
    let usual = Kernels::usual(&dev);
    let give_up = |why: String, took| Calibration {
        chosen: usual.xf_blocks,
        usual: usual.xf_blocks,
        median_ms: Vec::new(),
        sad: usual.sad,
        sad_usual: usual.sad,
        sad_median_ms: Vec::new(),
        skipped: Some(why),
        took,
    };
    if !dev.real_time() {
        return (dev, give_up("not a card".into(), Duration::ZERO));
    }
    let mut mbs = 0u64;
    let some: Vec<SessionConfig> = cfgs
        .iter()
        .take_while(|c| {
            mbs += u64::from(c.w.div_ceil(16)) * u64::from(c.h.div_ceil(16));
            mbs <= MAX_MBS
        })
        .copied()
        .collect();
    let some = if some.is_empty() {
        cfgs.iter().take(1).copied().collect()
    } else {
        some
    };
    if some.is_empty() {
        return (dev, give_up("no sessions".into(), Duration::ZERO));
    }
    // No deadline in the timing: every picture is coded.
    let opt = EncoderOptions {
        force_shed: None,
        ..*opt
    };
    let tile = Tile::new();
    // The sizes of the transform kernel, with the usual form of the motion kernels.
    let sizes: Vec<Kernels> = XF_BLOCKS
        .iter()
        .map(|&xf_blocks| Kernels { xf_blocks, ..usual })
        .collect();
    let (dev, r) = time_stage(dev, &opt, &some, device_timeout, &sizes, &tile);
    let median_ms: Vec<(u32, f64)> = match r {
        Ok(ms) => XF_BLOCKS.iter().copied().zip(ms).collect(),
        Err(e) => return (dev, give_up(e, started.elapsed())),
    };
    let chosen = choose(usual.xf_blocks, &median_ms);
    // The forms of the motion kernels, with the size chosen.
    let sads = dev.sads();
    let (dev, sad_median_ms) = if sads.len() > 1 {
        let forms: Vec<Kernels> = sads
            .iter()
            .map(|&sad| Kernels {
                xf_blocks: chosen,
                sad,
            })
            .collect();
        let (dev, r) = time_stage(dev, &opt, &some, device_timeout, &forms, &tile);
        match r {
            Ok(ms) => (dev, sads.iter().copied().zip(ms).collect()),
            Err(e) => return (dev, give_up(e, started.elapsed())),
        }
    } else {
        (dev, Vec::new())
    };
    let sad = choose(usual.sad, &sad_median_ms);
    (
        dev,
        Calibration {
            chosen,
            usual: usual.xf_blocks,
            median_ms,
            sad,
            sad_usual: usual.sad,
            sad_median_ms,
            skipped: None,
            took: started.elapsed(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reference_adapter_is_not_timed() {
        let arenas = tb_device::ArenaSizes {
            device: 1 << 20,
            host: 1 << 20,
        };
        let dev = tb_device_ref::RefDevice::new(arenas).unwrap();
        let (_dev, c) = kernels(dev, &EncoderOptions::default(), &[], 1.0);
        assert_eq!(c.chosen, c.usual);
        assert_eq!(c.usual, XF_BLOCKS[0]);
        assert!(c.median_ms.is_empty());
        assert_eq!((c.sad, c.sad_usual), (Sad::Plain, Sad::Plain));
        assert!(c.sad_median_ms.is_empty());
        assert_eq!(c.skipped.as_deref(), Some("not a card"));
    }

    #[test]
    fn a_size_must_gain_three_percent_to_replace_the_usual_one() {
        let m = |v: [f64; 4]| -> Vec<(u32, f64)> { XF_BLOCKS.iter().copied().zip(v).collect() };
        // 64 is fastest, but by less than 3 % against the usual 8: 8 stays.
        assert_eq!(choose(8, &m([1.00, 1.01, 0.99, 0.98])), 8);
        // By a fifth: 64.
        assert_eq!(choose(8, &m([1.00, 0.90, 0.82, 0.80])), 64);
        // The usual size is itself the fastest.
        assert_eq!(choose(64, &m([1.45, 1.17, 1.02, 1.00])), 64);
        // A usual size that was not timed: the fastest.
        assert_eq!(choose(4, &m([1.00, 0.90, 0.95, 0.97])), 16);
        // Nothing timed: the usual size.
        assert_eq!(choose(32, &[]), 32);
        // The forms of the motion kernels by the same rule: the RTX 2000 Ada keeps the plain
        // one, the RTX 3090 takes the accumulated one.
        let (p, a) = (Sad::Plain, Sad::Accumulated);
        assert_eq!(choose(p, &[(p, 2.753), (a, 2.824)]), p);
        assert_eq!(choose(p, &[(p, 1.00), (a, 0.98)]), p);
        assert_eq!(choose(p, &[(p, 1.00), (a, 0.92)]), a);
        assert_eq!(choose(p, &[]), p);
    }

    #[test]
    fn the_picture_moves_and_fills_its_planes() {
        let tile = Tile::new();
        let (w, h) = (704usize, 480usize);
        let mut a = vec![0u8; w * h * 3 / 2];
        let mut b = a.clone();
        tile.frame(&mut a, w, h, 0);
        tile.frame(&mut b, w, h, 1);
        // frame 1 is frame 0 moved three pixels left and one line up
        assert_eq!(a[w + 3..2 * w], b[..w - 3]);
        assert_ne!(a, b);
        // every plane has texture
        for plane in [&a[..w * h], &a[w * h..w * h * 5 / 4], &a[w * h * 5 / 4..]] {
            assert!(plane.iter().any(|&p| p != plane[0]));
        }
    }
}
