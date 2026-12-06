//! The inverse DCT of H.262 Annex A in integer arithmetic.
//!
//! The 8x8 inverse transform is separable: eight one-dimensional transforms on the rows, then
//! eight on the columns. Each one-dimensional transform is the factorization of Loeffler,
//! Ligtenberg and Moschytz (an even part of three multiplications and an odd part of nine),
//! with the cosines as 13-bit fixed-point constants. The rows keep two more fractional bits
//! than the input (`PASS1_BITS`) and the columns round once at the end. The accuracy is that of
//! IEEE Std 1180-1990, which Annex A requires: `tests/idct.rs` runs the standard's procedure
//! (10 000 random blocks for each of the three ranges and both signs, the five error limits,
//! and a zero block giving zero).
//!
//! Arithmetic wraps (`Wrapping<i32>`): for any block the inverse quantizer can produce
//! (coefficients in [-2048, 2047]) the values stay far inside `i32`, but a damaged stream must
//! not panic a debug build either.

use std::num::Wrapping as W;

const CONST_BITS: u32 = 13;
const PASS1_BITS: u32 = 2;

// cos(k pi / 16) * sqrt(2) and the LLM rotation constants, times 2^13, rounded.
const FIX_0_298631336: i32 = 2446;
const FIX_0_390180644: i32 = 3196;
const FIX_0_541196100: i32 = 4433;
const FIX_0_765366865: i32 = 6270;
const FIX_0_899976223: i32 = 7373;
const FIX_1_175875602: i32 = 9633;
const FIX_1_501321110: i32 = 12299;
const FIX_1_847759065: i32 = 15137;
const FIX_1_961570560: i32 = 16069;
const FIX_2_053119869: i32 = 16819;
const FIX_2_562915447: i32 = 20995;
const FIX_3_072711026: i32 = 25172;

#[inline(always)]
fn descale(x: W<i32>, n: u32) -> W<i32> {
    (x + W(1 << (n - 1))) >> n as usize
}

/// One-dimensional transform of `x` (eight values, `step` apart), results scaled by
/// 2^CONST_BITS before the caller's descale.
#[inline(always)]
fn idct_1d(x: [W<i32>; 8]) -> [W<i32>; 8] {
    // even part
    let z2 = x[2];
    let z3 = x[6];
    let z1 = (z2 + z3) * W(FIX_0_541196100);
    let tmp2 = z1 - z3 * W(FIX_1_847759065);
    let tmp3 = z1 + z2 * W(FIX_0_765366865);
    let tmp0 = (x[0] + x[4]) << CONST_BITS as usize;
    let tmp1 = (x[0] - x[4]) << CONST_BITS as usize;
    let tmp10 = tmp0 + tmp3;
    let tmp13 = tmp0 - tmp3;
    let tmp11 = tmp1 + tmp2;
    let tmp12 = tmp1 - tmp2;
    // odd part
    let mut t0 = x[7];
    let mut t1 = x[5];
    let mut t2 = x[3];
    let mut t3 = x[1];
    let mut z1 = t0 + t3;
    let mut z2 = t1 + t2;
    let mut z3 = t0 + t2;
    let mut z4 = t1 + t3;
    let z5 = (z3 + z4) * W(FIX_1_175875602);
    t0 *= W(FIX_0_298631336);
    t1 *= W(FIX_2_053119869);
    t2 *= W(FIX_3_072711026);
    t3 *= W(FIX_1_501321110);
    z1 *= W(-FIX_0_899976223);
    z2 *= W(-FIX_2_562915447);
    z3 *= W(-FIX_1_961570560);
    z4 *= W(-FIX_0_390180644);
    z3 += z5;
    z4 += z5;
    t0 += z1 + z3;
    t1 += z2 + z4;
    t2 += z2 + z3;
    t3 += z1 + z4;
    [
        tmp10 + t3,
        tmp11 + t2,
        tmp12 + t1,
        tmp13 + t0,
        tmp13 - t0,
        tmp12 - t1,
        tmp11 - t2,
        tmp10 - t3,
    ]
}

/// The inverse transform of `block` (F\[v\]\[u\] in raster order, v * 8 + u) in place, giving
/// f\[y\]\[x\] rounded to integers.
pub fn idct(block: &mut [i32; 64]) {
    let mut ws = [W(0i32); 64];
    // rows: F[v][*] -> intermediate[v][x]
    for v in 0..8 {
        let r = &block[v * 8..v * 8 + 8];
        let out = &mut ws[v * 8..v * 8 + 8];
        if r[1..].iter().all(|&c| c == 0) {
            let dc = W(r[0]) << PASS1_BITS as usize;
            out.fill(dc);
            continue;
        }
        let x = [
            W(r[0]),
            W(r[1]),
            W(r[2]),
            W(r[3]),
            W(r[4]),
            W(r[5]),
            W(r[6]),
            W(r[7]),
        ];
        let y = idct_1d(x);
        for (o, v) in out.iter_mut().zip(y) {
            *o = descale(v, CONST_BITS - PASS1_BITS);
        }
    }
    // columns
    for u in 0..8 {
        let x = [
            ws[u],
            ws[8 + u],
            ws[16 + u],
            ws[24 + u],
            ws[32 + u],
            ws[40 + u],
            ws[48 + u],
            ws[56 + u],
        ];
        let y = idct_1d(x);
        for (k, v) in y.into_iter().enumerate() {
            block[k * 8 + u] = descale(v, CONST_BITS + PASS1_BITS + 3).0;
        }
    }
}

/// The reference transform of IEEE 1180 (the "double-precision" IDCT, rounded): for the
/// accuracy test and for comparisons only.
pub fn idct_reference(block: &[i32; 64]) -> [i32; 64] {
    let mut c = [[0f64; 8]; 8];
    for (k, row) in c.iter_mut().enumerate() {
        for (n, e) in row.iter_mut().enumerate() {
            let ck = if k == 0 { (0.5f64).sqrt() } else { 1.0 };
            *e = ck / 2.0 * (((2 * n + 1) * k) as f64 * std::f64::consts::PI / 16.0).cos();
        }
    }
    let mut out = [0i32; 64];
    for y in 0..8 {
        for x in 0..8 {
            let mut s = 0.0;
            for v in 0..8 {
                for u in 0..8 {
                    s += c[v][y] * c[u][x] * f64::from(block[v * 8 + u]);
                }
            }
            out[y * 8 + x] = s.round() as i32;
        }
    }
    out
}
