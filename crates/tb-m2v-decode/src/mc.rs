//! Forming one prediction block (H.262 7.6.4): samples read from a reference field or frame
//! at an offset of half samples, with the half-sample interpolation of 7.6.4 (averages
//! rounded half up, the "//" of 4.1), written into a block or averaged into one already formed
//! (7.6.7: the second prediction of a bidirectional or dual-prime macroblock).
//!
//! A reference is addressed as a [`Src`]: a plane, the offset of its first line and the step
//! between its lines (the stride for a frame, twice it for a field). Reads that a vector
//! carries outside the reference (which a conforming stream never asks for, 7.6.3.8, but a
//! damaged one may) take the nearest sample of the edge, so nothing reads out of bounds.

/// A reference field or frame of one component.
#[derive(Clone, Copy)]
pub(crate) struct Src<'a> {
    pub(crate) data: &'a [u8],
    /// Index of sample (0, 0).
    pub(crate) offset: usize,
    /// Distance between lines.
    pub(crate) step: usize,
    /// Width and height in samples (lines of the field for a field).
    pub(crate) w: i32,
    pub(crate) h: i32,
}

/// A destination block: lines `step` apart from `offset`.
pub(crate) struct Dst<'a> {
    pub(crate) data: &'a mut [u8],
    pub(crate) offset: usize,
    pub(crate) step: usize,
}

/// Forms the prediction of the `bw` x `bh` block at (`x`, `y`) of the reference with the
/// vector (`vx`, `vy`) in half samples, into `dst` (or averaged into it when `avg`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn predict(
    dst: &mut Dst<'_>,
    src: Src<'_>,
    x: i32,
    y: i32,
    bw: usize,
    bh: usize,
    vx: i32,
    vy: i32,
    avg: bool,
) {
    // int_vec is DIV 2 (towards minus infinity), half_flag the remainder (7.6.4)
    let ix = x + (vx >> 1);
    let iy = y + (vy >> 1);
    let hx = (vx & 1) as usize;
    let hy = (vy & 1) as usize;
    let inside = ix >= 0
        && iy >= 0
        && ix + bw as i32 + hx as i32 <= src.w
        && iy + bh as i32 + hy as i32 <= src.h;
    if inside {
        let base = src.offset + iy as usize * src.step + ix as usize;
        fast(dst, src.data, base, src.step, bw, bh, hx, hy, avg);
    } else {
        slow(dst, src, ix, iy, bw, bh, hx, hy, avg);
    }
}

#[inline(always)]
fn put(d: &mut u8, v: u8, avg: bool) {
    *d = if avg {
        ((u16::from(*d) + u16::from(v) + 1) >> 1) as u8
    } else {
        v
    };
}

#[allow(clippy::too_many_arguments)]
fn fast(
    dst: &mut Dst<'_>,
    data: &[u8],
    base: usize,
    step: usize,
    bw: usize,
    bh: usize,
    hx: usize,
    hy: usize,
    avg: bool,
) {
    for j in 0..bh {
        let s0 = base + j * step;
        let Some(r0) = data.get(s0..s0 + bw + hx) else {
            return;
        };
        let r1 = if hy == 1 {
            let s1 = s0 + step;
            match data.get(s1..s1 + bw + hx) {
                Some(r) => r,
                None => return,
            }
        } else {
            r0
        };
        let d0 = dst.offset + j * dst.step;
        let Some(d) = dst.data.get_mut(d0..d0 + bw) else {
            return;
        };
        match (hx, hy, avg) {
            (0, 0, false) => d.copy_from_slice(&r0[..bw]),
            (0, 0, true) => {
                for (o, &a) in d.iter_mut().zip(&r0[..bw]) {
                    *o = ((u16::from(*o) + u16::from(a) + 1) >> 1) as u8;
                }
            }
            (1, 0, _) => {
                for (k, o) in d.iter_mut().enumerate() {
                    let v = ((u16::from(r0[k]) + u16::from(r0[k + 1]) + 1) >> 1) as u8;
                    put(o, v, avg);
                }
            }
            (0, 1, _) => {
                for (k, o) in d.iter_mut().enumerate() {
                    let v = ((u16::from(r0[k]) + u16::from(r1[k]) + 1) >> 1) as u8;
                    put(o, v, avg);
                }
            }
            _ => {
                for (k, o) in d.iter_mut().enumerate() {
                    let v = ((u16::from(r0[k])
                        + u16::from(r0[k + 1])
                        + u16::from(r1[k])
                        + u16::from(r1[k + 1])
                        + 2)
                        >> 2) as u8;
                    put(o, v, avg);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn slow(
    dst: &mut Dst<'_>,
    src: Src<'_>,
    ix: i32,
    iy: i32,
    bw: usize,
    bh: usize,
    hx: usize,
    hy: usize,
    avg: bool,
) {
    let at = |xx: i32, yy: i32| -> u16 {
        let xx = xx.clamp(0, (src.w - 1).max(0)) as usize;
        let yy = yy.clamp(0, (src.h - 1).max(0)) as usize;
        u16::from(
            src.data
                .get(src.offset + yy * src.step + xx)
                .copied()
                .unwrap_or(128),
        )
    };
    for j in 0..bh {
        let yy = iy + j as i32;
        let d0 = dst.offset + j * dst.step;
        let Some(d) = dst.data.get_mut(d0..d0 + bw) else {
            return;
        };
        for (k, o) in d.iter_mut().enumerate() {
            let xx = ix + k as i32;
            let v = match (hx, hy) {
                (0, 0) => at(xx, yy),
                (1, 0) => (at(xx, yy) + at(xx + 1, yy) + 1) >> 1,
                (0, 1) => (at(xx, yy) + at(xx, yy + 1) + 1) >> 1,
                _ => (at(xx, yy) + at(xx + 1, yy) + at(xx, yy + 1) + at(xx + 1, yy + 1) + 2) >> 2,
            } as u8;
            put(o, v, avg);
        }
    }
}
