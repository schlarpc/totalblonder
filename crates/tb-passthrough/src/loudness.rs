//! Dialnorm verified by measurement: the default policy of a passed track
//! ([`crate::DialnormPolicy::Measured`]).
//!
//! # The rule
//!
//! A/53 Part 5 §5.5: "The value of the dialnorm parameter in the AC-3 elementary bit stream
//! shall indicate the loudness of the encoded audio content ... using LKFS units", measured by
//! BS.1770 Annex 1. Any value from 1 to 31 is legal if it is true (A/85 §7.3: "compliance with
//! A/53 requires the operator to employ a value equal to the loudness of the encoded audio
//! content"). A/85 says how that loudness is measured, and leaves choices; ours, each the
//! conservative one (when in doubt the track goes through the encoder, which normalizes the
//! sound to −24 LKFS and says dialnorm 24, and costs nothing but an encoder):
//!
//! 1. **What is measured: the full program mix.** A/85 measures the Anchor Element (dialog)
//!    when it can be isolated (§5.2.1, §5.2.3), else "the long term integrated (or average)
//!    loudness of the full program mix" (§5.2.3); short-form content is always measured over
//!    its full mix (§5.2.4, Annex J.4). Downstream, where neither the anchor nor the content's
//!    boundaries can be found, measurements are made with BS.1770 directly (§5.2.7). We are
//!    downstream: the decoded track, every channel but the LFE with BS.1770-4's weights
//!    (Annex 1 Table 3), gated as BS.1770-4 gates (400 ms blocks every 100 ms, absolute gate
//!    −70 LKFS, relative gate −10 LU; Annex 1 eqs. (3) to (7)). Without the decoder's dynamic
//!    range control (dynrng, compr): dialnorm states the loudness of the coded content, and
//!    the control is the receiver's (A/85 §9). A full-mix measure of a wide dynamic range
//!    program reads louder than its dialog (A/85 Annex A.2); such a program whose dialnorm
//!    states its dialog is transcoded when the difference passes the tolerance.
//! 2. **Over what: the content since its dialnorm last changed.** Agile dialnorm changes at
//!    content boundaries (A/85 §3.4, §7.5), and content is measured over its duration
//!    (§5.2.3, §5.2.4), so a change of dialnorm starts a new measurement (an *epoch*). The
//!    relative gate is that of the epoch's last [`Measure::gate_span`] (30 minutes): BS.1770
//!    gates a measurement by its own interval, here the content, so a quiet passage within it
//!    is gated out as in a whole-program measure, not judged as content of its own.
//! 3. **How much before a verdict: [`Measure::entry`] (3 minutes) of gated audio.** Short-form
//!    content is "less than approximately two to three minutes" (A/85 §3.4); taking the upper
//!    end, a short-form piece is measured whole before a track is trusted. Meanwhile the track
//!    goes on through the encoder (it is on air already; waiting costs nothing).
//! 4. **Then a running measure over the epoch's last [`Measure::window`] (10 minutes).** Long
//!    enough that scenes of a program do not decide (A/85 §5.2.3: momentary and short-term
//!    loudness of long-form content "are not expected to be one constant value"), short enough
//!    that a wrong dialnorm is found within a program: 2 dB is passed after 3.9 minutes of
//!    content 4 dB too loud, and after 4.9 minutes of content 6 dB too quiet.
//! 5. **Tolerance ±2 dB** ([`Measure::tolerance`]): "minor measurement variations of up to
//!    approximately ±2 dB ... are acceptable" (A/85 §6, §7.1), dialnorm being a whole number of
//!    dB. A/85 says not to "intentionally operate at the high or low side of this range"; the
//!    measure cannot know intent, so the whole range is accepted.
//! 6. **Silence and quiet passages decide nothing.** Blocks below the gates are not counted. A
//!    window with less than [`Measure::entry`] of gated audio has no verdict: a passing track
//!    stays, a waiting one waits.
//! 7. **Leaving.** A passing track leaves on a measure outside the tolerance, on a change of
//!    dialnorm (a new epoch has no measure yet), and when the measure is more than
//!    [`Measure::max_lag`] behind the frames it vouches for (the decoder stopped). After
//!    a refusal by measure the measurement starts again, so it is judged again on fresh
//!    evidence, not on the window that refused it.
//!
//! The track's audio is decoded whether it passes or not (only the video decoder rests while
//! the video passes, SPEC §9.4), so measuring costs the meter alone: two second-order filters
//! a sample and channel.

use std::collections::VecDeque;

use tb_audio::layout::OutputLayout;
use tb_audio::loudness::{BlockMeter, Loudness};
use tb_timeline::Ticks27;

/// 27 MHz ticks per 48 kHz sample, times two (one sample is 562.5 ticks).
const TICKS_PER_2_SAMPLES: i64 = 1_125;

/// 27 MHz ticks of one 100 ms step.
const STEP_TICKS: i64 = 2_700_000;

/// The absolute gate (BS.1770-4 Annex 1: −70 LKFS).
const ABSOLUTE_GATE: f64 = -70.0;

/// The relative gate below the absolute-gated loudness (BS.1770-4 Annex 1: −10 LU).
const RELATIVE_GATE: f64 = -10.0;

/// How dialnorm is verified by measurement (module documentation). The defaults are the
/// rule's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Measure {
    /// Gated audio of an epoch needed before a verdict (default 180 s).
    pub entry: Ticks27,
    /// The running measure's window (default 600 s).
    pub window: Ticks27,
    /// The span the relative gate is taken over (default 1,800 s; at least `window`).
    pub gate_span: Ticks27,
    /// The tolerance, tenths of a dB (default 20: ±2 dB).
    pub tolerance: u16,
    /// How far the measured audio may be behind a passing frame (default 10 s).
    pub max_lag: Ticks27,
}

impl Default for Measure {
    fn default() -> Self {
        Self {
            entry: Ticks27::from_secs(180),
            window: Ticks27::from_secs(600),
            gate_span: Ticks27::from_secs(1_800),
            tolerance: 20,
            max_lag: Ticks27::from_secs(10),
        }
    }
}

impl Measure {
    /// Whether the settings can be worked with: positive times, `entry ≤ window ≤ gate_span`
    /// (each at most a day), and a tolerance of at most 10 dB.
    pub fn valid(&self) -> bool {
        let day = Ticks27::from_secs(86_400).0;
        self.entry.0 > 0
            && self.entry.0 <= self.window.0
            && self.window.0 <= self.gate_span.0
            && self.gate_span.0 <= day
            && self.max_lag.0 > 0
            && self.tolerance <= 100
    }

    fn blocks(t: Ticks27) -> usize {
        usize::try_from(t.0.max(0) / STEP_TICKS).unwrap_or(usize::MAX)
    }
}

/// What the measure says now.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Verdict {
    /// Less than [`Measure::entry`] of gated audio in the window.
    Pending,
    /// The measure agrees with dialnorm within the tolerance.
    Agrees,
    /// It does not.
    Disagrees,
}

/// The state of a track's measurement, for the status.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoudnessStatus {
    /// The dialnorm of the epoch (the stream's now).
    pub dialnorm: u8,
    /// The measured loudness over the window, LKFS (`None` until a block passed the gates).
    pub lkfs: Option<f64>,
    /// Gated audio in the window, seconds.
    pub gated_s: f64,
    /// Audio measured in the epoch, seconds (up to the gate span).
    pub measured_s: f64,
    /// The verdict.
    pub verdict: Verdict,
}

/// What the measurement makes of an access unit with its dialnorm.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Judgment {
    /// Measured and agreeing (or, for a passing track, nothing against it).
    Ok,
    /// Not enough measured yet: the track waits (observed, required).
    Pending(String, String),
    /// Refused (observed, required).
    Refuse(String, String),
}

#[derive(Debug)]
struct Epoch {
    dialnorm: u8,
    /// Input time (27 MHz) from which decoded audio belongs to the epoch.
    start: i64,
    meter: Option<BlockMeter>,
    channels: usize,
    /// The 400 ms block powers of the epoch, one per 100 ms step, newest last, at most the
    /// gate span's.
    powers: VecDeque<f64>,
    /// Blocks since the measure was last worked out.
    fresh: u32,
    /// Input time just past the last sample measured.
    measured_to: Option<i64>,
    /// The epoch's measure has agreed (since it began or since a refusal started it again).
    vouched: bool,
    /// The measure as last worked out: the loudness, gated blocks in the window.
    lkfs: Option<f64>,
    gated: usize,
}

impl Epoch {
    fn new(dialnorm: u8, start: i64) -> Self {
        Self {
            dialnorm,
            start,
            meter: None,
            channels: 0,
            powers: VecDeque::new(),
            fresh: 0,
            measured_to: None,
            vouched: false,
            lkfs: None,
            gated: 0,
        }
    }
}

/// A track's measurement (module documentation): its epoch, fed the decoded audio.
#[derive(Debug)]
pub(crate) struct Meter {
    cfg: Measure,
    epoch: Option<Epoch>,
}

/// The layout of `channels` decoded channels in A/52 order (the decoder worker's), LFE last.
fn layout_of(channels: usize) -> Option<OutputLayout> {
    match channels {
        1 => Some(OutputLayout::Mono),
        2 => Some(OutputLayout::Stereo),
        6 => Some(OutputLayout::FivePointOne),
        8 => Some(OutputLayout::SevenPointOne),
        _ => None,
    }
}

fn lkfs(v: f64) -> String {
    format!("{v:.1} LKFS")
}

fn secs(blocks: usize) -> String {
    format!("{:.0} s", blocks as f64 / 10.0)
}

impl Meter {
    pub(crate) fn new(cfg: Measure) -> Self {
        Self { cfg, epoch: None }
    }

    /// A new input session: nothing measured.
    pub(crate) fn reset(&mut self) {
        self.epoch = None;
    }

    /// Decoded audio of the track at 48 kHz: `planes` (A/52 order, LFE last), the first
    /// sample at input time `pts` (27 MHz). Audio of before the epoch is not counted.
    pub(crate) fn push(&mut self, pts: i64, planes: &[&[f32]]) {
        let Some(e) = self.epoch.as_mut() else {
            return;
        };
        let n = planes.first().map_or(0, |p| p.len());
        if n == 0 || planes.iter().any(|p| p.len() != n) {
            return;
        }
        // (half a frame of slack: the decoder's time stamps are the packets', rescaled)
        if pts < e.start.saturating_sub(crate::FRAME_TICKS / 2) {
            return;
        }
        let Some(layout) = layout_of(planes.len()) else {
            return;
        };
        let end = pts.saturating_add(
            i64::try_from(n)
                .unwrap_or(i64::MAX / TICKS_PER_2_SAMPLES)
                .saturating_mul(TICKS_PER_2_SAMPLES)
                / 2,
        );
        // a gap or an overlap of more than a frame, or another layout: the blocks start
        // again (none straddles it)
        let joined = e
            .measured_to
            .is_some_and(|m| (pts - m).abs() <= crate::FRAME_TICKS);
        if !joined || e.channels != planes.len() || e.meter.is_none() {
            e.meter = Some(BlockMeter::new(layout));
            e.channels = planes.len();
        }
        e.measured_to = Some(end);
        let Some(meter) = e.meter.as_mut() else {
            return;
        };
        let span = Measure::blocks(self.cfg.gate_span).max(1);
        let mut off = 0;
        while off < n {
            let k = meter.until_step().min(n - off);
            if meter.feed(planes, off, k)
                && let Some(p) = meter.mean_of_last(4)
            {
                e.powers.push_back(p);
                while e.powers.len() > span {
                    e.powers.pop_front();
                }
                e.fresh += 1;
            }
            off += k;
        }
        // worked out once a second of blocks
        if e.fresh >= 10 {
            e.fresh = 0;
            let (l, g) = measure(&e.powers, Measure::blocks(self.cfg.window));
            e.lkfs = l;
            e.gated = g;
        }
    }

    /// The verdict of the measure as last worked out.
    fn verdict(&self, e: &Epoch) -> Verdict {
        if e.gated < Measure::blocks(self.cfg.entry).max(1) {
            return Verdict::Pending;
        }
        match e.lkfs {
            Some(l) => {
                let off = l + f64::from(e.dialnorm);
                if off.abs() * 10.0 <= f64::from(self.cfg.tolerance) + 1e-9 {
                    Verdict::Agrees
                } else {
                    Verdict::Disagrees
                }
            }
            None => Verdict::Pending,
        }
    }

    /// An access unit at input time `pts` (27 MHz; `None`: the input gives none) with
    /// `dialnorm`, of a track that is passing or not.
    pub(crate) fn judge(&mut self, pts: Option<i64>, dialnorm: u8, passing: bool) -> Judgment {
        let Some(pts) = pts else {
            return Judgment::Pending(
                "no time stamps: the decoded sound cannot be tied to the frames".into(),
                "loudness measured (A/53-5 §5.5)".into(),
            );
        };
        let before = self.epoch.as_ref().map(|e| e.dialnorm);
        if before != Some(dialnorm) {
            self.epoch = Some(Epoch::new(dialnorm, pts));
        }
        let cfg = self.cfg;
        let Some(e) = self.epoch.as_ref() else {
            return Judgment::Ok;
        };
        let required = format!(
            "dialnorm {d} stating the measured loudness: {} within ±{:.1} dB (A/53-5 §5.5; A/85 \
             §6, §7.1); BS.1770-4 gated full mix, at least {} gated, then over the last {}",
            lkfs(-f64::from(dialnorm)),
            f64::from(cfg.tolerance) / 10.0,
            secs(Measure::blocks(cfg.entry)),
            secs(Measure::blocks(cfg.window)),
            d = dialnorm,
        );
        if let Some(b) = before
            && b != dialnorm
            && passing
        {
            return Judgment::Refuse(
                format!("dialnorm changed from {b} to {dialnorm}: new content, measured anew"),
                required,
            );
        }
        let stale = e
            .measured_to
            .is_none_or(|m| pts.saturating_sub(m) > cfg.max_lag.0);
        let measured = format!(
            "{} over {} of the content since dialnorm became {dialnorm} ({} of it above the \
             gates)",
            e.lkfs.map_or("no loudness".into(), lkfs),
            secs(e.powers.len().min(Measure::blocks(cfg.window))),
            secs(e.gated),
        );
        let verdict = self.verdict(e);
        let so_far = format!(
            "{} over {} of the content since dialnorm became {dialnorm}, {} of it above the \
             gates, of the {} needed",
            e.lkfs.map_or("no loudness yet".into(), lkfs),
            secs(e.powers.len().min(Measure::blocks(cfg.window))),
            secs(e.gated),
            secs(Measure::blocks(cfg.entry)),
        );
        if passing {
            if stale {
                let behind = e.measured_to.map_or("nothing measured".into(), |m| {
                    format!(
                        "the sound measured up to {:.1} s before this frame",
                        (pts - m) as f64 / 27e6
                    )
                });
                return Judgment::Refuse(behind, required);
            }
            return match verdict {
                Verdict::Disagrees => {
                    self.restart(pts);
                    Judgment::Refuse(measured, required)
                }
                // (quiet: no verdict; a passing track stays)
                Verdict::Agrees | Verdict::Pending if e.vouched => Judgment::Ok,
                Verdict::Agrees | Verdict::Pending => Judgment::Refuse(measured, required),
            };
        }
        match verdict {
            Verdict::Disagrees => {
                self.restart(pts);
                Judgment::Refuse(measured, required)
            }
            Verdict::Agrees if !stale => {
                if let Some(e) = self.epoch.as_mut() {
                    e.vouched = true;
                }
                Judgment::Ok
            }
            Verdict::Agrees | Verdict::Pending => Judgment::Pending(so_far, required),
        }
    }

    /// The measurement starts again from input time `pts` (after a refusal by measure).
    fn restart(&mut self, pts: i64) {
        if let Some(e) = self.epoch.as_mut() {
            *e = Epoch::new(e.dialnorm, pts);
        }
    }

    /// The state now (`None` before the first access unit).
    pub(crate) fn status(&self) -> Option<LoudnessStatus> {
        let e = self.epoch.as_ref()?;
        Some(LoudnessStatus {
            dialnorm: e.dialnorm,
            lkfs: e.lkfs,
            gated_s: e.gated as f64 / 10.0,
            measured_s: e.powers.len() as f64 / 10.0,
            verdict: self.verdict(e),
        })
    }
}

/// The gated loudness of the last `window` blocks of `powers`, the relative gate taken over
/// all of `powers` (BS.1770-4 Annex 1 eqs. (5) to (7), the gate's interval being the epoch's
/// gate span), and how many of the window's blocks are above the gates.
fn measure(powers: &VecDeque<f64>, window: usize) -> (Option<f64>, usize) {
    let abs = Loudness(ABSOLUTE_GATE).to_power();
    let (mut s, mut c) = (0.0, 0usize);
    for &p in powers {
        if p > abs {
            s += p;
            c += 1;
        }
    }
    if c == 0 {
        return (None, 0);
    }
    let rel = Loudness(Loudness::from_power(s / c as f64).0 + RELATIVE_GATE).to_power();
    let gate = abs.max(rel);
    let (mut s, mut c) = (0.0, 0usize);
    for &p in powers.iter().skip(powers.len().saturating_sub(window)) {
        if p > gate {
            s += p;
            c += 1;
        }
    }
    if c == 0 {
        return (None, 0);
    }
    (Some(Loudness::from_power(s / c as f64).0), c)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use super::*;

    /// A stereo 1 kHz sine of peak `10^(lkfs/20)` in both channels, which reads `lkfs`
    /// (EBU Tech 3341 case 1: K-weighting adds 0.691 dB at 1 kHz).
    fn tone(lkfs: f64, n: usize, k0: usize) -> Vec<Vec<f32>> {
        let a = 10f64.powf(lkfs / 20.0) as f32;
        let ch: Vec<f32> = (0..n)
            .map(|i| a * ((k0 + i) as f32 * 2.0 * std::f32::consts::PI * 1000.0 / 48_000.0).sin())
            .collect();
        vec![ch.clone(), ch]
    }

    fn feed(m: &mut Meter, t0: i64, secs: f64, lkfs: f64) -> i64 {
        let frames = (secs * 48_000.0 / 1536.0) as usize;
        let mut t = t0;
        for f in 0..frames {
            let pl = tone(lkfs, 1536, f * 1536);
            let r: Vec<&[f32]> = pl.iter().map(Vec::as_slice).collect();
            m.push(t, &r);
            t += crate::FRAME_TICKS;
        }
        t
    }

    #[test]
    fn the_measure_of_a_tone_is_its_loudness() {
        let mut m = Meter::new(Measure::default());
        assert!(matches!(m.judge(Some(0), 24, false), Judgment::Pending(..)));
        let t = feed(&mut m, 0, 200.0, -24.0);
        let st = m.status().unwrap();
        assert!((st.lkfs.unwrap() + 24.0).abs() < 0.15, "{st:?}");
        assert_eq!(m.judge(Some(t), 24, false), Judgment::Ok);
        // a new dialnorm is a new epoch: nothing measured of it yet
        assert!(matches!(m.judge(Some(t), 20, false), Judgment::Pending(..)));
        assert_eq!(m.status().unwrap().gated_s, 0.0);
    }

    /// Settings that cannot be worked with are refused.
    #[test]
    fn measure_settings() {
        assert!(Measure::default().valid());
        let bad = Measure {
            entry: Ticks27::from_secs(700),
            ..Measure::default()
        };
        assert!(!bad.valid());
    }
}
