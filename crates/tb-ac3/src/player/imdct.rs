//! The inverse transform of A/52 §7.9.4 (p.98–102) in f32, with the complex IFFT of step 3
//! computed by a radix-2 FFT instead of its defining double sum.
//!
//! Steps 2, 4 and 5 (pre-twiddle, post-twiddle, windowing with de-interleaving) are the
//! standard's, term for term, with their cosines and the window precomputed; step 3 is the
//! same N/4-point (long, 128) or N/8-point (short, 64) IFFT, `z[n] = Σ Z[k]·e^{+j2πkn/M}`,
//! unnormalized, in O(M log M). The factor 2 of step 6 is folded into the window. The 256-sample
//! transforms (blksw = 1) use the same 64-point FFT twice.

use crate::mdct::kbd_window_half;
use crate::tables::N_COEFS;

type C = (f32, f32);

/// An in-place radix-2 decimation-in-time complex FFT with the positive exponent of A/52 step 3.
#[derive(Debug, Clone)]
struct Fft {
    rev: Vec<u16>,
    /// e^{+j2πk/M}, k in 0..M/2.
    tw: Vec<C>,
}

impl Fft {
    fn new(m: usize) -> Self {
        let bits = m.trailing_zeros();
        let rev = (0..m)
            .map(|i| (i.reverse_bits() >> (usize::BITS - bits)) as u16)
            .collect();
        let tw = (0..m / 2)
            .map(|k| {
                let a = 2.0 * std::f64::consts::PI * k as f64 / m as f64;
                (a.cos() as f32, a.sin() as f32)
            })
            .collect();
        Self { rev, tw }
    }

    fn run(&self, z: &mut [C]) {
        let m = z.len();
        for i in 0..m {
            let j = usize::from(self.rev[i]);
            if i < j {
                z.swap(i, j);
            }
        }
        let mut half = 1;
        while half < m {
            let step = m / (2 * half);
            for base in (0..m).step_by(2 * half) {
                for k in 0..half {
                    let (wr, wi) = self.tw[k * step];
                    let (br, bi) = z[base + k + half];
                    let t = (br * wr - bi * wi, br * wi + bi * wr);
                    let a = z[base + k];
                    z[base + k] = (a.0 + t.0, a.1 + t.1);
                    z[base + k + half] = (a.0 - t.0, a.1 - t.1);
                }
            }
            half *= 2;
        }
    }
}

/// The fast IMDCT with its tables.
#[derive(Debug, Clone)]
pub(crate) struct Imdct {
    /// `2·w[n]`, n in 0..512 (Table 7.33 used back to back; step 6's factor 2 folded in).
    window: [f32; 512],
    /// `(xcos1[k], xsin1[k])`, k in 0..128 (§7.9.4.1 step 2).
    long: [C; 128],
    /// `(xcos2[k], xsin2[k])`, k in 0..64 (§7.9.4.2 step 2).
    short: [C; 64],
    fft128: Fft,
    fft64: Fft,
}

impl Default for Imdct {
    fn default() -> Self {
        Self::new()
    }
}

impl Imdct {
    /// The tables, computed in f64 and rounded once.
    pub(crate) fn new() -> Self {
        const N: f64 = 512.0;
        let half = kbd_window_half();
        let window = std::array::from_fn(|n| {
            let w = if n < 256 { half[n] } else { half[511 - n] };
            (2.0 * w) as f32
        });
        let tw = |k: usize, div: f64| {
            let a = 2.0 * std::f64::consts::PI * (8.0 * k as f64 + 1.0) / div;
            (-a.cos() as f32, -a.sin() as f32)
        };
        Self {
            window,
            long: std::array::from_fn(|k| tw(k, 8.0 * N)),
            short: std::array::from_fn(|k| tw(k, 4.0 * N)),
            fft128: Fft::new(128),
            fft64: Fft::new(64),
        }
    }

    /// Steps 2–5 for one block: `x[0..512]`, windowed, times 2.
    pub(crate) fn transform(&self, coefs: &[f32; N_COEFS], short: bool, x: &mut [f32; 512]) {
        const N: usize = 512;
        let w = &self.window;
        if !short {
            let mut z = [(0.0f32, 0.0f32); 128];
            for (k, zk) in z.iter_mut().enumerate() {
                let (re, im) = (coefs[N / 2 - 2 * k - 1], coefs[2 * k]);
                let (c, s) = self.long[k];
                *zk = (re * c - im * s, im * c + re * s);
            }
            self.fft128.run(&mut z);
            let mut y = [(0.0f32, 0.0f32); 128];
            for (n, yn) in y.iter_mut().enumerate() {
                let (zr, zi) = z[n];
                let (c, s) = self.long[n];
                *yn = (zr * c - zi * s, zi * c + zr * s);
            }
            for n in 0..N / 8 {
                x[2 * n] = -y[N / 8 + n].1 * w[2 * n];
                x[2 * n + 1] = y[N / 8 - n - 1].0 * w[2 * n + 1];
                x[N / 4 + 2 * n] = -y[n].0 * w[N / 4 + 2 * n];
                x[N / 4 + 2 * n + 1] = y[N / 4 - n - 1].1 * w[N / 4 + 2 * n + 1];
                x[N / 2 + 2 * n] = -y[N / 8 + n].0 * w[N / 2 - 2 * n - 1];
                x[N / 2 + 2 * n + 1] = y[N / 8 - n - 1].1 * w[N / 2 - 2 * n - 2];
                x[3 * N / 4 + 2 * n] = y[n].1 * w[N / 4 - 2 * n - 1];
                x[3 * N / 4 + 2 * n + 1] = -y[N / 4 - n - 1].0 * w[N / 4 - 2 * n - 2];
            }
        } else {
            // §7.9.4.2: X1 = even coefficients, X2 = odd ones, 128 each.
            let mut y = [[(0.0f32, 0.0f32); 64]; 2];
            for (half, yh) in y.iter_mut().enumerate() {
                let xk = |k: usize| coefs[2 * k + half];
                let mut z = [(0.0f32, 0.0f32); 64];
                for (k, zk) in z.iter_mut().enumerate() {
                    let (re, im) = (xk(N / 4 - 2 * k - 1), xk(2 * k));
                    let (c, s) = self.short[k];
                    *zk = (re * c - im * s, im * c + re * s);
                }
                self.fft64.run(&mut z);
                for (n, yn) in yh.iter_mut().enumerate() {
                    let (zr, zi) = z[n];
                    let (c, s) = self.short[n];
                    *yn = (zr * c - zi * s, zi * c + zr * s);
                }
            }
            let (y1, y2) = (&y[0], &y[1]);
            for n in 0..N / 8 {
                x[2 * n] = -y1[n].1 * w[2 * n];
                x[2 * n + 1] = y1[N / 8 - n - 1].0 * w[2 * n + 1];
                x[N / 4 + 2 * n] = -y1[n].0 * w[N / 4 + 2 * n];
                x[N / 4 + 2 * n + 1] = y1[N / 8 - n - 1].1 * w[N / 4 + 2 * n + 1];
                x[N / 2 + 2 * n] = -y2[n].0 * w[N / 2 - 2 * n - 1];
                x[N / 2 + 2 * n + 1] = y2[N / 8 - n - 1].1 * w[N / 2 - 2 * n - 2];
                x[3 * N / 4 + 2 * n] = y2[n].1 * w[N / 4 - 2 * n - 1];
                x[3 * N / 4 + 2 * n + 1] = -y2[N / 8 - n - 1].0 * w[N / 4 - 2 * n - 2];
            }
        }
    }

    /// Steps 2–6: one block of `coefs` overlapped with `delay` into `pcm`; `delay` becomes the
    /// block's second half.
    pub(crate) fn block(
        &self,
        coefs: &[f32; N_COEFS],
        short: bool,
        delay: &mut [f32; 256],
        pcm: &mut [f32; 256],
    ) {
        let mut x = [0.0f32; 512];
        self.transform(coefs, short, &mut x);
        for n in 0..256 {
            pcm[n] = x[n] + delay[n];
            delay[n] = x[256 + n];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::ReferenceDecoder;

    /// The FFT gives the defining sum of A/52 step 3.
    #[test]
    fn fft_is_the_defining_sum() {
        for m in [64usize, 128] {
            let fft = Fft::new(m);
            let input: Vec<C> = (0..m)
                .map(|k| {
                    (
                        ((k * 7 + 3) % 11) as f32 - 5.0,
                        ((k * 5 + 1) % 13) as f32 - 6.0,
                    )
                })
                .collect();
            let mut z = input.clone();
            fft.run(&mut z);
            for (n, got) in z.iter().enumerate() {
                let mut acc = (0.0f64, 0.0f64);
                for (k, &(r, i)) in input.iter().enumerate() {
                    let a = 2.0 * std::f64::consts::PI * (k * n) as f64 / m as f64;
                    acc.0 += f64::from(r) * a.cos() - f64::from(i) * a.sin();
                    acc.1 += f64::from(r) * a.sin() + f64::from(i) * a.cos();
                }
                assert!((f64::from(got.0) - acc.0).abs() < 1e-3, "m {m} n {n}");
                assert!((f64::from(got.1) - acc.1).abs() < 1e-3, "m {m} n {n}");
            }
        }
    }

    /// Long and short blocks in every order agree with the reference decoder's f64 transform
    /// to f32 precision.
    #[test]
    fn agrees_with_the_reference_transform() {
        let imdct = Imdct::new();
        let mut reference = ReferenceDecoder::new(1);
        let mut out = vec![Vec::new()];
        let mut delay = [0.0f32; 256];
        let mut ours = Vec::new();
        let mut s = 7u32;
        let pattern = [false, true, true, false, true, false, false];
        for b in 0..40 {
            let coefs: [f32; N_COEFS] = std::array::from_fn(|_| {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                ((s >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 0.5
            });
            let short = pattern[b % pattern.len()];
            let c64: [f64; 256] = std::array::from_fn(|k| f64::from(coefs[k]));
            reference.decode_block(&[c64], &[short], &mut out);
            let mut pcm = [0.0f32; 256];
            imdct.block(&coefs, short, &mut delay, &mut pcm);
            ours.extend_from_slice(&pcm);
        }
        let err = ours
            .iter()
            .zip(&out[0])
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(err < 2e-6, "max difference {err}");
    }
}
