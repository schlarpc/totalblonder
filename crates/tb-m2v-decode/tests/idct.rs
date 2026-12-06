//! The accuracy test of IEEE Std 1180-1990, which H.262 Annex A requires of the IDCT: for
//! each range (L, H) of (256, 255), (5, 5) and (300, 300), and for the blocks and their
//! negations, 10 000 blocks of random integers in [-L, H] (the standard's generator) are
//! transformed forward in double precision, rounded and clipped to [-2048, 2047]; the
//! integer IDCT under test and the double-precision reference IDCT (rounded) are each
//! clipped to [-256, 255] and compared. Limits: peak error 1; mean square error per sample
//! 0.06 and overall 0.02; mean error per sample 0.015 and overall 0.0015. A zero block
//! transforms to zero.
#![allow(clippy::unwrap_used, reason = "tests")]

use tb_m2v_decode::idct::{idct, idct_reference};

/// The random generator of IEEE 1180 (its Annex A), in [-l, h].
struct Rand(i64);

impl Rand {
    fn next(&mut self, l: i64, h: i64) -> i64 {
        self.0 = (self.0.wrapping_mul(1_103_515_245) + 12345) & 0xFFFF_FFFF;
        let i = self.0 & 0x7FFF_FFFE;
        let mut x = i as f64 / f64::from(0x7FFF_FFFFu32);
        x *= (l + h + 1) as f64;
        (x as i64) - l
    }
}

fn forward(block: &[f64; 64]) -> [i32; 64] {
    let mut c = [[0f64; 8]; 8];
    for (k, row) in c.iter_mut().enumerate() {
        for (n, e) in row.iter_mut().enumerate() {
            let ck = if k == 0 { (0.5f64).sqrt() } else { 1.0 };
            *e = ck / 2.0 * (((2 * n + 1) * k) as f64 * std::f64::consts::PI / 16.0).cos();
        }
    }
    let mut out = [0i32; 64];
    for v in 0..8 {
        for u in 0..8 {
            let mut s = 0.0;
            for y in 0..8 {
                for x in 0..8 {
                    s += c[v][y] * c[u][x] * block[y * 8 + x];
                }
            }
            out[v * 8 + u] = (s.round() as i32).clamp(-2048, 2047);
        }
    }
    out
}

fn run(l: i64, h: i64, sign: i32) {
    let mut rng = Rand(1);
    let mut sq = [0f64; 64];
    let mut me = [0f64; 64];
    let mut peak = 0;
    let n = 10_000;
    for _ in 0..n {
        let mut b = [0f64; 64];
        for e in &mut b {
            *e = rng.next(l, h) as f64;
        }
        let mut coefs = forward(&b);
        for c in &mut coefs {
            *c *= sign;
        }
        let r = idct_reference(&coefs).map(|v| v.clamp(-256, 255));
        let mut t = coefs;
        idct(&mut t);
        for k in 0..64 {
            let e = t[k].clamp(-256, 255) - r[k];
            peak = peak.max(e.abs());
            sq[k] += f64::from(e * e);
            me[k] += f64::from(e);
        }
    }
    let nf = f64::from(n);
    let worst_mse = sq.iter().map(|s| s / nf).fold(0.0, f64::max);
    let all_mse = sq.iter().sum::<f64>() / nf / 64.0;
    let worst_me = me.iter().map(|s| (s / nf).abs()).fold(0.0, f64::max);
    let all_me = (me.iter().sum::<f64>() / nf / 64.0).abs();
    eprintln!(
        "L={l} H={h} sign={sign}: peak {peak}, pmse {worst_mse:.4}, omse {all_mse:.4}, pme {worst_me:.4}, ome {all_me:.5}"
    );
    assert!(peak <= 1, "peak error {peak}");
    assert!(
        worst_mse <= 0.06,
        "per-sample mean square error {worst_mse}"
    );
    assert!(all_mse <= 0.02, "overall mean square error {all_mse}");
    assert!(worst_me <= 0.015, "per-sample mean error {worst_me}");
    assert!(all_me <= 0.0015, "overall mean error {all_me}");
}

#[test]
fn ieee_1180_accuracy() {
    for (l, h) in [(256, 255), (5, 5), (300, 300)] {
        for sign in [1, -1] {
            run(l, h, sign);
        }
    }
}

#[test]
fn zero_in_zero_out() {
    let mut z = [0i32; 64];
    idct(&mut z);
    assert!(z.iter().all(|&v| v == 0));
}

#[test]
fn extreme_blocks_do_not_panic() {
    for v in [2047, -2048] {
        let mut b = [v; 64];
        idct(&mut b);
        let mut b = [0; 64];
        b[0] = v;
        b[63] = v;
        idct(&mut b);
    }
}
