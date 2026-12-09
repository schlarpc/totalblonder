//! Time stretch that keeps the pitch: waveform-similarity overlap-add (WSOLA; Verhelst and
//! Roelands, 1993), for an input played at another speed (film mode, the server's
//! `crate::speed`): `n` samples of input become `n · den / num` samples of output at the same
//! rate, and a tone keeps its frequency.
//!
//! The output is made of frames of [`FRAME`] samples, windowed (Hann) and overlapped by half,
//! one every [`HOP`] samples. Output frame `m` starts at output sample `m · HOP` and is taken
//! from the input near `x_m = ⌊m · HOP · num / den⌋`, the input sample that output sample
//! shows at the speed; where exactly, within [`SEARCH`] samples of `x_m`, is chosen so that
//! the frame continues the waveform of the frame before (the offset at which the input
//! correlates best with the natural continuation of the previous frame). So the output never
//! drifts from the speed's exact ratio (the positions are whole-number functions of `m`, not
//! sums), and the waveform has no seam at the overlaps.
//!
//! Whole numbers hold the bounds and floating point only proposes (CLAUDE.md rule 14): the
//! positions, the search window and the buffer's extent are [`Schedule`]'s (no floating-point
//! arithmetic there); the correlation that proposes an offset and the overlap-add of the
//! samples are `f32`. Whatever the correlation proposes, the frame is taken within the search
//! window and within the samples buffered, and output sample `j` stays within [`SEARCH`]
//! samples of input sample `j · num / den`.

pub use schedule::Schedule;

/// Samples of one frame: 1024, 21 ms at 48 kHz.
pub const FRAME: usize = 1024;
/// Output samples from one frame to the next: half a frame.
pub const HOP: usize = FRAME / 2;
/// How far from its ideal place a frame may be taken, samples either way: 5.3 ms at 48 kHz,
/// more than half the period of any tone above 94 Hz.
pub const SEARCH: usize = 256;

mod schedule {
    //! The whole-number part of the stretch: where each frame comes from.
    #![deny(clippy::float_arithmetic, clippy::float_cmp)]

    use super::{FRAME, HOP, SEARCH};

    /// The positions of a stretch by `den / num` (output over input).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Schedule {
        num: u64,
        den: u64,
    }

    impl Schedule {
        /// A stretch of output over input `den / num` (`num`, `den` ≥ 1).
        pub fn new(num: u32, den: u32) -> Self {
            Schedule {
                num: u64::from(num.max(1)),
                den: u64::from(den.max(1)),
            }
        }

        /// The input sample output frame `m` would start at exactly: `⌊m · HOP · num / den⌋`.
        pub fn ideal(&self, m: u64) -> u64 {
            let v = u128::from(m) * HOP as u128 * u128::from(self.num) / u128::from(self.den);
            u64::try_from(v).unwrap_or(u64::MAX)
        }

        /// Input samples needed for frame `m`: up to the end of its search window.
        pub fn needed(&self, m: u64) -> u64 {
            self.ideal(m).saturating_add((SEARCH + FRAME) as u64)
        }

        /// Where frame `m` is taken: the proposed offset from its ideal place, kept within
        /// the search window and within the buffered input `[base, end)`.
        pub fn take(&self, m: u64, proposed: i64, base: u64, end: u64) -> u64 {
            let x = self.ideal(m);
            let s = SEARCH as i64;
            let lo = x.saturating_sub(SEARCH as u64).max(base);
            let hi = x
                .saturating_add(SEARCH as u64)
                .min(end.saturating_sub(FRAME as u64))
                .max(lo);
            let at = i128::from(x) + i128::from(proposed.clamp(-s, s));
            u64::try_from(at.clamp(i128::from(lo), i128::from(hi))).unwrap_or(lo)
        }

        /// The first input sample a later frame may need, once frame `m` was taken at `at`:
        /// the next frame's search window and the continuation of this one.
        pub fn keep_from(&self, m: u64, at: u64) -> u64 {
            self.ideal(m + 1)
                .saturating_sub(SEARCH as u64)
                .min(at.saturating_add(HOP as u64))
        }
    }
}

/// A stretch of planar audio by `den / num`, kept from block to block.
#[derive(Clone, Debug)]
pub struct Stretch {
    sched: Schedule,
    /// The speed, `num / den`.
    ratio: (u32, u32),
    channels: usize,
    window: Vec<f32>,
    /// The input buffered, per channel, from absolute input sample `base`.
    input: Vec<Vec<f32>>,
    /// Its mix to one channel, which the search reads.
    mono: Vec<f32>,
    base: u64,
    /// Input samples pushed.
    pushed: u64,
    /// The overlap-add of the frames, per channel, from output sample `m · HOP`.
    acc: Vec<Vec<f32>>,
    /// The next frame.
    m: u64,
    /// Where the frame before was taken.
    prev: Option<u64>,
}

impl Stretch {
    /// A stretch of `channels` channels: input at speed `num / den` (each input sample becomes
    /// `den / num` output samples).
    pub fn new(channels: usize, num: u32, den: u32) -> Self {
        // the periodic Hann window: two of them half a frame apart sum to 1
        let window = (0..FRAME)
            .map(|i| {
                let x = std::f64::consts::PI * i as f64 / FRAME as f64;
                (x.sin() * x.sin()) as f32
            })
            .collect();
        Stretch {
            sched: Schedule::new(num, den),
            ratio: (num.max(1), den.max(1)),
            channels: channels.max(1),
            window,
            input: vec![Vec::new(); channels.max(1)],
            mono: Vec::new(),
            base: 0,
            pushed: 0,
            acc: vec![vec![0.0; FRAME]; channels.max(1)],
            m: 0,
            prev: None,
        }
    }

    /// Channels.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Input samples taken so far (per channel).
    pub fn input_samples(&self) -> u64 {
        self.pushed
    }

    /// Output samples given so far (per channel).
    pub fn output_samples(&self) -> u64 {
        self.m * HOP as u64
    }

    /// Takes a block of planar input (`planes[c]`, all of one length; missing channels are
    /// silence) and appends the output that is complete to `out` (one vector per channel).
    pub fn push(&mut self, planes: &[Vec<f32>], out: &mut [Vec<f32>]) {
        let n = planes.iter().map(Vec::len).max().unwrap_or(0);
        for c in 0..self.channels {
            match planes.get(c) {
                Some(p) => {
                    self.input[c].extend_from_slice(p);
                    let len = self.input[c].len() + n - p.len();
                    self.input[c].resize(len, 0.0);
                }
                None => {
                    let len = self.input[c].len() + n;
                    self.input[c].resize(len, 0.0);
                }
            }
        }
        let scale = 1.0 / self.channels as f32;
        for i in 0..n {
            let s: f32 = planes
                .iter()
                .map(|p| p.get(i).copied().unwrap_or(0.0))
                .sum();
            self.mono.push(s * scale);
        }
        self.pushed += n as u64;
        while self.sched.needed(self.m) <= self.pushed {
            self.frame(out);
        }
    }

    /// One output frame: where it is taken (proposed by the correlation, held by the
    /// schedule), added in, and the half that is complete given out.
    fn frame(&mut self, out: &mut [Vec<f32>]) {
        let end = self.pushed;
        let proposed = match self.prev {
            None => 0,
            Some(p) => self.best_offset(p + HOP as u64),
        };
        let at = self.sched.take(self.m, proposed, self.base, end);
        let off = usize::try_from(at - self.base).unwrap_or(0);
        let first = self.prev.is_none();
        for ((acc, input), o) in self.acc.iter_mut().zip(&self.input).zip(out.iter_mut()) {
            let src = &input[off..off + FRAME];
            for (i, (a, &x)) in acc.iter_mut().zip(src).enumerate() {
                // (the very first frame starts at full level: no fade in)
                let w = if first && i < HOP {
                    1.0
                } else {
                    self.window[i]
                };
                *a += w * x;
            }
            o.extend_from_slice(&acc[..HOP]);
            acc.copy_within(HOP.., 0);
            acc[FRAME - HOP..].fill(0.0);
        }
        self.prev = Some(at);
        let keep = self.sched.keep_from(self.m, at).max(self.base);
        let drop = usize::try_from(keep - self.base).unwrap_or(0);
        for c in 0..self.channels {
            self.input[c].drain(..drop);
        }
        self.mono.drain(..drop);
        self.base = keep;
        self.m += 1;
    }

    /// The offset from frame `m`'s ideal place at which the input is most like the natural
    /// continuation of the frame before (`cont`, an absolute input position): the largest
    /// normalized correlation over the overlap.
    fn best_offset(&self, cont: u64) -> i64 {
        let x = self.sched.ideal(self.m);
        let len = HOP;
        let at = |p: u64| usize::try_from(p.saturating_sub(self.base)).unwrap_or(usize::MAX);
        let c0 = at(cont);
        let Some(target) = self.mono.get(c0..c0 + len) else {
            return 0;
        };
        let mut best = (f32::MIN, 0i64);
        let s = SEARCH as i64;
        for d in -s..=s {
            let Some(p) = x.checked_add_signed(d) else {
                continue;
            };
            if p < self.base {
                continue;
            }
            let i = at(p);
            let Some(cand) = self.mono.get(i..i + len) else {
                break;
            };
            let (mut xy, mut yy) = (0.0f32, 0.0f32);
            for (a, b) in target.iter().zip(cand) {
                xy += a * b;
                yy += b * b;
            }
            let score = xy / (yy + 1e-9).sqrt();
            if score > best.0 {
                best = (score, d);
            }
        }
        best.1
    }

    /// The end of the input (a discontinuity, the stream stops): the output that is still in
    /// the overlap (half a frame, fading out) to `out`, and the stretch starts again.
    pub fn flush(&mut self, out: &mut [Vec<f32>]) {
        if self.prev.is_some() {
            for (acc, o) in self.acc.iter().zip(out.iter_mut()) {
                o.extend_from_slice(&acc[..HOP]);
            }
        }
        *self = Stretch::new(self.channels, self.ratio.0, self.ratio.1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The frequency of a tone from its zero crossings (rising, linearly interpolated).
    fn frequency(y: &[f32], rate: f64) -> f64 {
        let mut first: Option<f64> = None;
        let mut last = 0.0;
        let mut n = 0u64;
        for i in 1..y.len() {
            if y[i - 1] < 0.0 && y[i] >= 0.0 {
                let t = (i - 1) as f64 + f64::from(-y[i - 1]) / f64::from(y[i] - y[i - 1]);
                if first.is_none() {
                    first = Some(t);
                } else {
                    n += 1;
                }
                last = t;
            }
        }
        n as f64 * rate / (last - first.unwrap_or(0.0))
    }

    fn run(s: &mut Stretch, input: &[Vec<f32>], block: usize) -> Vec<Vec<f32>> {
        let mut out = vec![Vec::new(); s.channels()];
        let len = input[0].len();
        let mut i = 0;
        while i < len {
            let j = (i + block).min(len);
            let planes: Vec<Vec<f32>> = input.iter().map(|p| p[i..j].to_vec()).collect();
            s.push(&planes, &mut out);
            i = j;
        }
        out
    }

    /// Film speed (960/1001): 20 s of a 1 kHz tone become 20.854 s of a 1 kHz tone (to within a
    /// frame), in blocks of any size; plain resampling would have made it 959 Hz.
    #[test]
    fn film_speed_keeps_the_pitch() {
        let rate = 48_000;
        let n = 20 * rate as usize;
        let tone = crate::signal::sine(1000.0, 0.5, rate, n, 0.0);
        let input = vec![tone.clone(), tone];
        for block in [1536, 1001, 4096] {
            let mut s = Stretch::new(2, 960, 1001);
            let out = run(&mut s, &input, block);
            let want = n as f64 * 1001.0 / 960.0;
            let got = out[0].len() as f64;
            assert!(
                (got - want).abs() <= (FRAME + SEARCH) as f64,
                "{got} of {want}"
            );
            assert_eq!(out[0].len() as u64, s.output_samples());
            let f = frequency(&out[0][rate as usize..], f64::from(rate));
            assert!((f - 1000.0).abs() < 1.0, "block {block}: {f} Hz");
            // (and the level: no seams, no gaps)
            let body = &out[0][rate as usize..out[0].len() - rate as usize];
            let peak = body.iter().fold(0.0f32, |m, x| m.max(x.abs()));
            let (amp, resid) = crate::signal::fit_sine(body, 1000.0, f64::from(rate));
            assert!((peak - 0.5).abs() < 0.02, "peak {peak}");
            assert!(
                (amp - 0.5).abs() < 0.02 && resid < 0.02,
                "amp {amp}, residual {resid}"
            );
        }
    }

    /// A faster speed shortens by the same rule; the output is where the schedule says.
    #[test]
    fn faster_and_slower() {
        for (num, den) in [(1001u32, 960u32), (24, 25), (25, 24)] {
            let mut s = Stretch::new(1, num, den);
            let n = 48_000 * 5;
            let input = vec![crate::signal::sine(440.0, 0.3, 48_000, n, 0.3)];
            let out = run(&mut s, &input, 2000);
            let want = n as f64 * f64::from(den) / f64::from(num);
            assert!((out[0].len() as f64 - want).abs() <= (FRAME + SEARCH) as f64);
            let f = frequency(&out[0][4800..], 48_000.0);
            assert!((f - 440.0).abs() < 1.0, "{num}/{den}: {f} Hz");
        }
    }

    /// The schedule: exact positions for any frame, offsets held to the window and the buffer.
    #[test]
    fn the_schedule_holds_the_bounds() {
        let s = Schedule::new(960, 1001);
        assert_eq!(s.ideal(0), 0);
        assert_eq!(s.ideal(1001), 960 * HOP as u64);
        assert_eq!(
            s.ideal(1_000_000_000_000),
            1_000_000_000_000 * HOP as u64 * 960 / 1001
        );
        let x = s.ideal(5000);
        assert_eq!(s.take(5000, i64::MAX, 0, u64::MAX), x + SEARCH as u64);
        assert_eq!(s.take(5000, i64::MIN, 0, u64::MAX), x - SEARCH as u64);
        assert_eq!(s.take(5000, 7, 0, u64::MAX), x + 7);
        assert_eq!(
            s.take(5000, -(SEARCH as i64), x - 3, u64::MAX),
            x - 3,
            "not before the buffer"
        );
        assert_eq!(
            s.take(5000, SEARCH as i64, 0, x + FRAME as u64 + 5),
            x + 5,
            "nor past it"
        );
    }
}
