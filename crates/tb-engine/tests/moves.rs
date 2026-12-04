//! Sessions moved between extents while they code (SPEC §13.4), with the real kernels: every
//! session's coded stream is, byte for byte, that of the same run in which nothing moves.
//!
//! A move copies what a session keeps on the device from tick to tick (its ring of input
//! frames, its reference pictures and their reduced copies, the motion of its previous
//! picture) into a slot of another batch between two ticks. The streams here are interlaced
//! with field prediction, B pictures and the temporal candidate, from moving pictures, so
//! every one of those copies is read by a later picture: one that was wrong would change the
//! bytes.
//!
//! On the reference adapter in every test run. On a card, where it is:
//!
//! ```sh
//! cargo nextest run -p tb-engine --test moves --run-ignored ignored-only hip::
//! ```
#![allow(clippy::unwrap_used, reason = "a test file: the helpers fail the test")]

use tb_device::{ArenaSizes, DevBuf};
use tb_device_gpu::{Cuda, GpuDevice, Hip, Runtime};
use tb_device_ref::RefDevice;
use tb_engine::{Engine, TickDevice};
use tb_m2v_encoder::layout::BatchLayout;
use tb_m2v_encoder::{EncoderOptions, ExtentSpec, FrameSource, SessionConfig, SessionId};

/// Sessions to an extent, and extents.
const QUANTUM: u32 = 3;
const CAP: usize = 4;

fn format((w, h): (u32, u32)) -> SessionConfig {
    SessionConfig {
        w,
        h,
        fps_n: 30000,
        fps_d: 1001,
        interlaced: true,
        tff: true,
        gop: 15,
        m: 3,
        bitrate: 1_500_000,
        max_bitrate: 3_000_000,
        vbv_bits: 1_835_008,
        field_pred: true,
        field_dct: true,
        tpred: true,
        profile: tb_m2v_encoder::Profile::H262,
        ..SessionConfig::default()
    }
}

/// The extents' sizes for [`QUANTUM`] sessions of [`format`] and no more.
fn sizes(opt: &EncoderOptions, size: (u32, u32)) -> (u64, u64, ArenaSizes) {
    let c = format(size);
    let lay = |n| BatchLayout::new(&c, n, opt.keep_recon).unwrap();
    let ext_len = ((lay(QUANTUM).dev_bytes + lay(QUANTUM + 1).dev_bytes) / 2).div_ceil(4096) * 4096;
    let slab_len = 4 * lay(QUANTUM + 1).host_bytes;
    let base = ArenaSizes {
        device: 1 << 20,
        host: (1 << 20) + CAP as u64 * slab_len,
    };
    assert_eq!(
        tb_m2v_encoder::tick::quantum(&c, opt, ext_len, slab_len)
            .unwrap()
            .0,
        QUANTUM
    );
    (ext_len, slab_len, base)
}

/// Frame `n` of session `seed`: a pattern that moves a little each frame, with texture, so
/// that the search finds vectors and the pictures are not trivial.
fn frame(out: &mut [u8], w: usize, h: usize, seed: u64, n: u64) {
    let (dx, dy) = ((n * (1 + seed % 3)) as usize, (n / 2) as usize);
    for y in 0..h {
        for x in 0..w {
            let (u, v) = (x + dx, y + dy);
            let tex = ((u * 7) ^ (v * 13)) & 31;
            let ramp = (u / 2 + v / 3 + seed as usize * 9) & 127;
            out[y * w + x] = (48 + ramp + tex) as u8;
        }
    }
    let (cw, ch) = (w / 2, h / 2);
    for p in 0..2 {
        let at = w * h + p * cw * ch;
        for y in 0..ch {
            for x in 0..cw {
                out[at + y * cw + x] = (96 + ((x + dx / 2 + p * 40 + y / 2) & 63)) as u8;
            }
        }
    }
}

/// One run: seven sessions over three extents, each at its own place in its GOP, two of them
/// closed after `close_at` ticks (a session is then moved), the rest coded for `ticks` ticks
/// in all; every session's access units, and the moves made.
fn run<D: TickDevice>(
    eng: &mut Engine<D>,
    size: (u32, u32),
    budget: u64,
    (close_at, ticks): (u64, u64),
) -> (Vec<Vec<Vec<u8>>>, u64) {
    let c = format(size);
    eng.enc_mut().set_move_budget(budget);
    let all: Vec<SessionId> = (0..7)
        .map(|k| {
            eng.enc_mut()
                .open(&SessionConfig { gop_phase: k, ..c })
                .unwrap()
        })
        .collect();
    assert_eq!(eng.enc().extent_stats().unwrap().spare, 1);
    eng.settle().unwrap();
    let mut open = all.clone();
    let mut sent = vec![0u64; all.len()];
    let mut out: Vec<Vec<Vec<u8>>> = vec![Vec::new(); all.len()];
    let (w, h) = (c.w as usize, c.h as usize);
    let mut scratch = vec![0u8; w * h * 3 / 2];
    let mut closing: Vec<SessionId> = Vec::new();
    for t in 0..ticks + 40 {
        if t == close_at {
            for s in [all[0], all[2]] {
                eng.enc_mut().close(s).unwrap();
                open.retain(|x| *x != s);
                closing.push(s);
            }
        }
        if t == ticks {
            for s in open.drain(..) {
                eng.enc_mut().close(s).unwrap();
                closing.push(s);
            }
        }
        for s in &open {
            let k = s.0 as usize;
            frame(&mut scratch, w, h, u64::from(s.0), sent[k]);
            let buf = eng.enc().frame_buffer(*s).unwrap();
            buf.of_mut(eng.host_mut())
                .unwrap()
                .copy_from_slice(&scratch);
            eng.enc_mut()
                .submit(*s, FrameSource::Host, sent[k] as i64 * 3003, &[])
                .unwrap();
            sent[k] += 1;
        }
        eng.tick(None).unwrap();
        for s in &all {
            while let Some(au) = eng.enc_mut().take_output(*s) {
                out[s.0 as usize].push(au.data);
            }
        }
        closing.retain(|s| {
            if eng.enc().is_closed(*s).unwrap() {
                eng.enc_mut().release(*s).unwrap();
                false
            } else {
                true
            }
        });
        if t > ticks && closing.is_empty() {
            break;
        }
    }
    assert!(closing.is_empty(), "every session ends");
    (out, eng.enc().extent_stats().unwrap().moves)
}

/// For each time in `close_at` (the move falls on another picture of the moved session's GOP
/// each time: before an I, a P or a B picture, with one or both references in use), the run
/// with moves against the run without.
fn compare<D: TickDevice>(mut make: impl FnMut() -> Engine<D>, size: (u32, u32), close_at: &[u64]) {
    for &at in close_at {
        let (moved, n) = run(&mut make(), size, 1 << 30, (at, at + 24));
        let (still, none) = run(&mut make(), size, 0, (at, at + 24));
        assert_eq!(none, 0);
        assert!(n >= 1, "a session was moved");
        for (s, (a, b)) in moved.iter().zip(&still).enumerate() {
            assert!(a.len() >= 8, "session {s} coded {} pictures", a.len());
            assert_eq!(a.len(), b.len(), "session {s}");
            for (k, (x, y)) in a.iter().zip(b).enumerate() {
                assert!(
                    x == y,
                    "closing at {at}: session {s}, picture {k}: the moved run's bytes differ"
                );
            }
        }
    }
}

fn spec(range: DevBuf, ext_len: u64, slab_len: u64) -> ExtentSpec {
    ExtentSpec {
        device: range,
        ext_len,
        slab_len,
        cap: CAP,
        slabs: None,
    }
}

fn ref_engine(opt: EncoderOptions, size: (u32, u32)) -> Engine<RefDevice> {
    let (ext_len, slab_len, base) = sizes(&opt, size);
    let mut dev = RefDevice::new(base).unwrap();
    let range = dev.set_extents(ext_len, CAP).unwrap();
    for k in 0..CAP {
        assert!(dev.extent_adopt(k));
    }
    let mut eng = Engine::new(dev, opt, 5.0);
    eng.enc_mut()
        .set_extents(spec(range, ext_len, slab_len))
        .unwrap();
    for k in 0..CAP {
        assert!(eng.enc_mut().extent_map(k));
    }
    eng
}

/// (Small pictures, and the overlapped upload the server runs with: the reference kernels
/// are slow. The model device's test has both uploads, the card's test the larger picture
/// and every place in the GOP.)
#[test]
fn moved_sessions_code_the_same_bytes_on_the_reference_adapter() {
    const SIZE: (u32, u32) = (176, 144);
    let opt = EncoderOptions {
        overlap: true,
        ..EncoderOptions::default()
    };
    compare(|| ref_engine(opt, SIZE), SIZE, &[10]);
}

fn on_a_card<R: Runtime>() {
    const SIZE: (u32, u32) = (352, 240);
    let opt = EncoderOptions {
        overlap: true,
        ..EncoderOptions::default()
    };
    let (ext_len, slab_len, base) = sizes(&opt, SIZE);
    let make = || {
        let mut dev = GpuDevice::<R>::new(0, base, &R::IMAGE).unwrap();
        let range = dev.set_extents(ext_len, CAP).unwrap();
        let mut maker = dev.extent_maker().unwrap();
        for k in 0..CAP {
            let mem = maker.alloc(ext_len).unwrap();
            assert!(dev.extent_adopt(k, mem).is_ok());
        }
        let mut eng = Engine::new(dev, opt, 5.0);
        eng.enc_mut()
            .set_extents(spec(range, ext_len, slab_len))
            .unwrap();
        for k in 0..CAP {
            assert!(eng.enc_mut().extent_map(k));
        }
        eng
    };
    compare(make, SIZE, &[8, 9, 10, 11, 12, 13, 14, 15]);
}

mod cuda {
    #[test]
    #[ignore = "needs an NVIDIA card and its driver"]
    fn moved_sessions_code_the_same_bytes() {
        super::on_a_card::<super::Cuda>();
    }
}

mod hip {
    #[test]
    #[ignore = "needs an AMD card and ROCm"]
    fn moved_sessions_code_the_same_bytes() {
        super::on_a_card::<super::Hip>();
    }
}
