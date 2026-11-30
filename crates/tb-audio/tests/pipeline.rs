//! The whole track: SPEC M9's loudness criteria, timing through the stages, the trim loop
//! against a producer whose clock is off, layouts.
//!
//! The long versions (10 minutes per input, as M9 states) are `#[ignore]`d because the sandbox
//! runs tests unoptimized; run them with
//! `nix develop -c cargo nextest run --release -p tb-audio --run-ignored all`.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

use tb_audio::clock::{AudioFrame, FRAME, Placement};
use tb_audio::layout::{InputLayout, OutputLayout};
use tb_audio::loudness::{LoudnessMeter, TruePeak};
use tb_audio::pipeline::{InputFormat, TrackConfig, TrackPipeline};
use tb_audio::resample::InputRate;
use tb_audio::signal::{program, sine};
use tb_timeline::{Source, Ticks27};

const P0: Ticks27 = Ticks27(90_000 * 300 * 7);
/// The jitter-buffer target: blocks are due 1 s after "arrival" (SPEC §5.3).
const J: i64 = 27_000_000;

/// A producer: `planes` at `rate`, whose clock runs `ppm` fast relative to ours (its samples
/// are due at `k / (rate · (1 + ppm))` of our seconds), delivered in `block`-sample pieces; the
/// mapper's skew is passed on when `tell_skew`. Returns the output planes and the pipeline.
struct Run {
    out: Vec<Vec<f32>>,
    track: TrackPipeline,
}

fn run(
    planes: &[Vec<f32>],
    rate: u32,
    in_layout: InputLayout,
    out_layout: OutputLayout,
    ppm: f64,
    tell_skew: bool,
) -> Run {
    run_stamped(planes, rate, in_layout, out_layout, ppm, tell_skew, true)
}

/// As [`run`]; `ms_stamps` rounds the stamps to whole milliseconds as RTMP does.
fn run_stamped(
    planes: &[Vec<f32>],
    rate: u32,
    in_layout: InputLayout,
    out_layout: OutputLayout,
    ppm: f64,
    tell_skew: bool,
    ms_stamps: bool,
) -> Run {
    let mut t = TrackPipeline::new(TrackConfig::new(P0, out_layout)).unwrap();
    t.open(
        Source::Live,
        InputFormat {
            rate: InputRate::new(rate).unwrap(),
            layout: in_layout,
        },
    )
    .unwrap();
    t.switch(Source::Live, P0);
    // out = offset + in · (1 + skew): our seconds per producer second.
    let skew = 1.0 / (1.0 + ppm * 1e-6) - 1.0;
    if tell_skew {
        t.set_skew(Source::Live, (skew * 1e9).round() as i64);
    }
    let mut out = vec![Vec::new(); out_layout.count()];
    let mut f = AudioFrame::new(out_layout);
    let n = planes[0].len();
    let mut sent = 0usize;
    let mut j = 0i64;
    let block = 1024;
    while sent < n {
        let k = block.min(n - sent);
        let refs: Vec<&[f32]> = planes.iter().map(|p| &p[sent..sent + k]).collect();
        let due = sent as f64 / (f64::from(rate) * (1.0 + ppm * 1e-6)) * 27e6;
        let due = if ms_stamps {
            (due / 27_000.0).round() * 27_000.0
        } else {
            due
        };
        let at = Ticks27(P0.0 + J + due as i64);
        // A producer on time is never dropped unprocessed: every block goes through the stages.
        assert_eq!(t.push(Source::Live, at, &refs).unwrap(), Placement::Inside);
        sent += k;
        // Pull the frames that are due once this block has "arrived" (J before it is due).
        while P0.0 + (j + 1) * 864_000 + J <= at.0 {
            t.next_frame(&mut f);
            for (o, p) in out.iter_mut().zip(f.planes().iter()) {
                o.extend_from_slice(p);
            }
            j += 1;
        }
    }
    assert_eq!(t.processed(Source::Live), n as u64);
    Run { out, track: t }
}

/// Integrated loudness of `planes` (A/52 order of `layout`) from sample `from`, and the true
/// peak of all of it.
fn measure(planes: &[Vec<f32>], layout: OutputLayout, from: usize) -> (f64, f64) {
    let mut m = LoudnessMeter::new(layout, false);
    let refs: Vec<&[f32]> = planes.iter().map(|p| &p[from..]).collect();
    m.push(&refs).unwrap();
    let mut t = TruePeak::new(planes.len());
    let all: Vec<&[f32]> = planes.iter().map(|p| p.as_slice()).collect();
    t.push(&all);
    (m.integrated().unwrap().0, t.max().0)
}

/// Integrated loudness of all of `planes`.
fn integrated(planes: &[Vec<f32>], layout: OutputLayout) -> f64 {
    let mut m = LoudnessMeter::new(layout, false);
    let refs: Vec<&[f32]> = planes.iter().map(|p| p.as_slice()).collect();
    m.push(&refs).unwrap();
    m.integrated().unwrap().0
}

/// Program noise scaled to `lufs` integrated (measured at 48 kHz).
fn program_at(lufs: f64, channels: usize, secs: usize, seed: u64) -> Vec<Vec<f32>> {
    let mut x = program(seed, channels, 48_000 * secs);
    let layout = if channels == 2 {
        OutputLayout::Stereo
    } else {
        OutputLayout::FivePointOne
    };
    let l = integrated(&x, layout);
    let g = 10f32.powf(((lufs - l) / 20.0) as f32);
    for p in &mut x {
        for v in p.iter_mut() {
            *v *= g;
        }
    }
    x
}

/// SPEC M9: inputs at −10, −24 and −35 LKFS come out at −24 ± 2 LKFS, true peak ≤ −2 dBTP.
fn m9(secs: usize, settle: usize) {
    for (lufs, seed) in [(-10.0, 1), (-24.0, 2), (-35.0, 3)] {
        let x = program_at(lufs, 2, secs, seed);
        let lin = integrated(&x, OutputLayout::Stereo);
        let r = run(
            &x,
            48_000,
            InputLayout::default_for(2).unwrap(),
            OutputLayout::Stereo,
            40.0,
            true,
        );
        let (l, tp_all) = measure(&r.out, OutputLayout::Stereo, 48_000 * settle);
        eprintln!(
            "M9 {secs} s: input {lin:.2} LUFS -> output {l:.2} LUFS (from {settle} s), \
             true peak {tp_all:.2} dBTP, gain {:.2} dB",
            r.track.gain_db(Source::Live).unwrap()
        );
        assert!(
            (l + 24.0).abs() <= 2.0,
            "input {lin:.2} LUFS: output {l:.2} LUFS"
        );
        // Our own, tighter expectation for a stationary program.
        assert!(
            (l + 24.0).abs() <= 0.5,
            "input {lin:.2} LUFS: output {l:.2} LUFS"
        );
        assert!(tp_all <= -2.0, "true peak {tp_all:.2} dBTP");
        let c = r.track.source_counters(Source::Live);
        assert_eq!(c.discontinuities, 0);
        assert_eq!(c.late, 0);
    }
}

#[test]
fn m9_loudness_one_minute() {
    m9(60, 20);
}

/// The M9 criterion as written: 10 minutes per input.
#[test]
#[ignore = "10 minutes of audio per level: run with --release --run-ignored all"]
fn m9_loudness_ten_minutes() {
    m9(600, 30);
}

/// A step from a quiet program to a loud one: within a few seconds the output is back near
/// the target, and the limiter holds the peaks meanwhile.
#[test]
fn program_change_from_quiet_to_loud() {
    let mut x = program_at(-35.0, 2, 40, 4);
    let y = program_at(-10.0, 2, 40, 5);
    for (a, b) in x.iter_mut().zip(&y) {
        a.extend_from_slice(b);
    }
    let r = run(
        &x,
        48_000,
        InputLayout::default_for(2).unwrap(),
        OutputLayout::Stereo,
        0.0,
        true,
    );
    // From 5 s after the change.
    let from = 48_000 * 45;
    let (l, tp_all) = measure(&r.out, OutputLayout::Stereo, from);
    assert!((l + 24.0).abs() <= 1.0, "{l:.2}");
    assert!(tp_all <= -2.0, "{tp_all:.2}");
}

/// A new session of the same input (a reconnect, a loop, a new channel count) keeps the gain
/// in use: the first seconds after the reopen are near the target, not at the input's level.
#[test]
fn a_reopened_source_keeps_its_gain() {
    let x = program_at(-10.0, 2, 40, 6);
    let fmt = InputFormat {
        rate: InputRate::new(48_000).unwrap(),
        layout: InputLayout::default_for(2).unwrap(),
    };
    let mut t = TrackPipeline::new(TrackConfig::new(P0, OutputLayout::Stereo)).unwrap();
    t.open(Source::Live, fmt).unwrap();
    t.switch(Source::Live, P0);
    let mut out = vec![Vec::new(); 2];
    let mut f = AudioFrame::new(OutputLayout::Stereo);
    let (mut sent, mut j) = (0usize, 0i64);
    let reopen_at = 48_000 * 20;
    let (mut reopened, mut reopen_out) = (false, 0);
    while sent < x[0].len() {
        if !reopened && sent >= reopen_at {
            t.end_session(Source::Live);
            t.open(Source::Live, fmt).unwrap();
            reopened = true;
            reopen_out = sent + 48_000; // the output runs J behind the input
        }
        let k = 1024.min(x[0].len() - sent);
        let refs: Vec<&[f32]> = x.iter().map(|p| &p[sent..sent + k]).collect();
        let at = Ticks27(P0.0 + J + (sent as f64 / 48_000.0 * 27e6) as i64);
        t.push(Source::Live, at, &refs).unwrap();
        sent += k;
        while P0.0 + (j + 1) * 864_000 + J <= at.0 {
            t.next_frame(&mut f);
            for (o, p) in out.iter_mut().zip(f.planes().iter()) {
                o.extend_from_slice(p);
            }
            j += 1;
        }
    }
    // The 2 s that follow the reopen in the output.
    let window: Vec<Vec<f32>> = out
        .iter()
        .map(|p| p[reopen_out..reopen_out + 48_000 * 2].to_vec())
        .collect();
    let l = integrated(&window, OutputLayout::Stereo);
    assert!(
        (l + 24.0).abs() <= 2.0,
        "{l:.2} LKFS right after the reopen"
    );
}

/// 44.1 kHz 5.1 input to a stereo track: downmixed, resampled, normalized.
#[test]
fn five_one_at_44_1_to_stereo() {
    let x = program_at(-30.0, 6, 40, 6);
    let r = run(
        &x,
        44_100,
        InputLayout::default_for(6).unwrap(),
        OutputLayout::Stereo,
        -25.0,
        true,
    );
    let (l, tp) = measure(&r.out, OutputLayout::Stereo, 48_000 * 15);
    assert!((l + 24.0).abs() <= 1.0, "{l:.2}");
    assert!(tp <= -2.0);
    assert_eq!(r.track.source_counters(Source::Live).discontinuities, 0);
}

/// Mono 32 kHz into a 5.1 track: the center carries it, the rest is silent.
#[test]
fn mono_to_five_one() {
    let x = vec![sine(440.0, 0.1, 32_000, 32_000 * 10, 0.0)];
    let r = run(
        &x,
        32_000,
        InputLayout::default_for(1).unwrap(),
        OutputLayout::FivePointOne,
        0.0,
        true,
    );
    let e = |p: &[f32]| p[48_000 * 5..].iter().map(|v| v * v).sum::<f32>();
    assert!(e(&r.out[1]) > 1.0);
    for c in [0, 2, 3, 4, 5] {
        assert_eq!(e(&r.out[c]), 0.0, "channel {c}");
    }
}

/// 7.1 at 44.1 kHz in the WAVE order into a 7.1 track: eight planes in A/52 order, normalized
/// and limited like any other track, and a tone in the back left lands in Lrs alone.
#[test]
fn seven_one_through_the_track() {
    let secs = 30;
    let mut x = program(9, 8, 44_100 * secs);
    for p in &mut x {
        for v in p.iter_mut() {
            *v *= 0.2;
        }
    }
    let r = run(
        &x,
        44_100,
        InputLayout::default_for(8).unwrap(),
        OutputLayout::SevenPointOne,
        0.0,
        true,
    );
    assert_eq!(r.out.len(), 8);
    let (l, tp) = measure(&r.out, OutputLayout::SevenPointOne, 48_000 * 15);
    assert!((l + 24.0).abs() <= 1.0, "{l:.2}");
    assert!(tp <= -2.0, "{tp:.2}");
    // A tone in BL (WAVE plane 4) only: Lrs (A/52 plane 5) carries it, nothing else does.
    let n = 32_000 * 10;
    let mut y = vec![vec![0.0f32; n]; 8];
    y[4] = sine(440.0, 0.1, 32_000, n, 0.0);
    let r = run(
        &y,
        32_000,
        InputLayout::default_for(8).unwrap(),
        OutputLayout::SevenPointOne,
        0.0,
        true,
    );
    let e = |p: &[f32]| p[48_000 * 5..].iter().map(|v| v * v).sum::<f32>();
    assert!(e(&r.out[5]) > 1.0);
    for c in [0, 1, 2, 3, 4, 6, 7] {
        assert_eq!(e(&r.out[c]), 0.0, "channel {c}");
    }
}

/// Correlated side and back surrounds near full scale (each at −1 dBFS, a 997 Hz burst every
/// second in SL and BL over quiet program) sum to about +2 dB in the 5.1 downmix that E-AC-3
/// independent substream 0 carries, `Ls' = 0.707·(Ls + Lrs)`. The track's limiter holds that
/// downmix, computed from the track's output, at or below −2 dBTP, as it does every channel.
#[test]
fn seven_one_downmix_is_limited() {
    let secs = 12;
    let n = 48_000 * secs;
    let mut x = program(3, 8, n);
    for p in &mut x {
        for v in p.iter_mut() {
            *v *= 0.05;
        }
    }
    let burst = sine(997.0, 10f64.powf(-1.0 / 20.0), 48_000, n, 0.0);
    for (i, b) in burst.iter().enumerate() {
        if i % 48_000 < 9_600 {
            // WAVE order: BL is plane 4, SL plane 6.
            x[4][i] = *b;
            x[6][i] = *b;
        }
    }
    let downmix = |ls: &[f32], lrs: &[f32]| -> Vec<f32> {
        ls.iter()
            .zip(lrs)
            .map(|(a, b)| std::f32::consts::FRAC_1_SQRT_2 * (a + b))
            .collect()
    };
    let tp = |p: Vec<f32>| {
        let mut t = TruePeak::new(1);
        t.push(&[p.as_slice()]);
        t.max().0
    };
    let tp_in = tp(downmix(&x[6], &x[4]));
    assert!(tp_in > 1.0, "{tp_in:.2}");
    let r = run(
        &x,
        48_000,
        InputLayout::default_for(8).unwrap(),
        OutputLayout::SevenPointOne,
        0.0,
        true,
    );
    // A/52 order: Ls plane 3, Lrs plane 5.
    let tp_out = tp(downmix(&r.out[3], &r.out[5]));
    let (_, tp_channels) = measure(&r.out, OutputLayout::SevenPointOne, 0);
    eprintln!("downmix in {tp_in:.2} dBTP, out {tp_out:.2}; channels {tp_channels:.2}");
    assert!(tp_out <= -2.0, "downmix {tp_out:.2} dBTP");
    assert!(tp_channels <= -2.0);
}

/// A tone burst at a known input time comes out at the sample its stamp says, through the
/// resampler and the limiter's delay (the pipeline accounts for both).
#[test]
fn timing_through_the_stages() {
    for rate in [44_100u32, 48_000, 96_000] {
        let n = rate as usize * 4;
        let mut x = vec![0.0f32; n];
        let k0 = rate as usize * 2 + 123;
        let len = rate as usize / 100;
        for i in 0..len {
            let w = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / len as f64).cos();
            x[k0 + i] = (0.5
                * w
                * (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / f64::from(rate)).sin())
                as f32;
        }
        let r = run_stamped(
            &[x.clone(), x],
            rate,
            InputLayout::default_for(2).unwrap(),
            OutputLayout::Stereo,
            0.0,
            true,
            false,
        );
        // Expected center: the burst's center input time, as an output sample.
        let center_in = k0 as f64 + len as f64 / 2.0;
        let expect = (J as f64 / 27e6 + center_in / f64::from(rate)) * 48_000.0;
        // The output's energy centroid.
        let p = &r.out[0];
        let (mut sw, mut s) = (0.0, 0.0);
        for (i, v) in p.iter().enumerate() {
            let e = f64::from(v * v);
            sw += e * i as f64;
            s += e;
        }
        let got = sw / s;
        assert!(
            (got - expect).abs() < 0.5,
            "{rate} Hz: burst at {got:.2}, expected {expect:.2}"
        );
    }
}

/// A producer 300 ppm fast whose skew the pipeline is not told: the drift loop alone keeps
/// the count on the stamps (no discontinuity), at a steady drift of a few ms; told the skew,
/// the drift is near zero.
#[test]
fn trim_loop_follows_a_fast_producer() {
    let x = program_at(-24.0, 2, 60, 7);
    for (tell, bound) in [(false, 400.0), (true, 30.0)] {
        let r = run(
            &x,
            48_000,
            InputLayout::default_for(2).unwrap(),
            OutputLayout::Stereo,
            300.0,
            tell,
        );
        let c = r.track.source_counters(Source::Live);
        assert_eq!(c.discontinuities, 0, "told {tell}");
        let d = r.track.clock().drift(Source::Live).unwrap();
        eprintln!("trim loop, skew told {tell}: drift {d:.1} samples");
        assert!(d.abs() < bound, "told {tell}: drift {d:.1} samples");
        let trim = r.track.trim(Source::Live).unwrap().ppb();
        assert!(
            (trim - 300_000).abs() < 30_000,
            "told {tell}: trim {trim} ppb"
        );
        assert_eq!(r.out[0].len() % FRAME, 0);
    }
}

/// Blocks that lie wholly outside the clock's buffer (stale, or stamped beyond it) reach no
/// stage: the work done for the source is the samples of the blocks that could be kept,
/// whatever else is sent. They are counted, late or early.
#[test]
fn blocks_outside_the_buffer_are_not_processed() {
    for rate in [8_000u32, 44_100, 48_000, 192_000] {
        let mut t = TrackPipeline::new(TrackConfig::new(P0, OutputLayout::Stereo)).unwrap();
        t.open(
            Source::Live,
            InputFormat {
                rate: InputRate::new(rate).unwrap(),
                layout: InputLayout::default_for(2).unwrap(),
            },
        )
        .unwrap();
        let mut f = AudioFrame::new(OutputLayout::Stereo);
        for _ in 0..100 {
            t.next_frame(&mut f);
        }
        let now = P0.0 + 100 * 864_000;
        let x = vec![0.25f32; 16_384];
        let secs = |n: usize| (n as i64 * 27_000_000) / i64::from(rate);
        let mut sent = 0u64;
        for i in 0..2_000usize {
            let n = [1, 256, 1024, 16_384][i % 4];
            // Ending 50 ms before the play head or earlier; starting 50 ms past the buffer's
            // end (2.5 s) or later.
            let (at, want) = if i % 2 == 0 {
                let back = 1_350_000 + (i as i64 % 97) * 27_000_000;
                (now - secs(n) - back, Placement::Late)
            } else {
                let ahead = 67_500_000 + 1_350_000 + (i as i64 % 89) * 27_000_000;
                (now + ahead, Placement::Early)
            };
            let got = t.push(Source::Live, Ticks27(at), &[&x[..n], &x[..n]]);
            assert_eq!(got.unwrap(), want, "{rate} Hz, block {i}");
            sent += n as u64;
        }
        assert_eq!(t.processed(Source::Live), 0, "{rate} Hz");
        let c = t.source_counters(Source::Live);
        assert!(c.late > 0 && c.early > 0);
        // Counted in output samples: the input's count at 48 kHz, to the rounding of a block.
        let want = sent * 48_000 / u64::from(rate);
        assert_eq!(c.late + c.early, c.received);
        assert!(
            c.received >= want && c.received <= want + want / 1000 + 4 * 2_000,
            "{rate} Hz"
        );
        // A block that straddles the play head is kept in part, so it is processed.
        let at = Ticks27(now - secs(512));
        let got = t.push(Source::Live, at, &[&x[..1024], &x[..1024]]);
        assert_eq!(got.unwrap(), Placement::Inside);
        assert_eq!(t.processed(Source::Live), 1024);
    }
}

/// A block dropped unprocessed is a lost block: what follows starts a new segment at its own
/// stamp, from a silent history, and fades in. Nothing of the audio before the drop is played
/// at the new place.
#[test]
fn a_dropped_block_breaks_continuity() {
    let mut t = TrackPipeline::new(TrackConfig::new(P0, OutputLayout::Stereo)).unwrap();
    t.open(
        Source::Live,
        InputFormat {
            rate: InputRate::HZ_48000,
            layout: InputLayout::default_for(2).unwrap(),
        },
    )
    .unwrap();
    t.switch(Source::Live, P0);
    let loud = vec![0.5f32; 4_800];
    let quiet = vec![-0.01f32; 4_800];
    let at = |s: i64| Ticks27(P0.0 + s * 1125 / 2);
    let mut f = AudioFrame::new(OutputLayout::Stereo);
    for _ in 0..2 {
        t.next_frame(&mut f);
    }
    // Loud audio at 0.1 s; a stale block; then quiet audio at 1 s.
    t.push(Source::Live, at(4_800), &[&loud, &loud]).unwrap();
    let stale = t.push(Source::Live, at(-48_000), &[&loud, &loud]).unwrap();
    assert_eq!(stale, Placement::Late);
    assert_eq!(t.clock().depth(Source::Live), None);
    t.push(Source::Live, at(48_000), &[&quiet, &quiet]).unwrap();
    assert_eq!(t.processed(Source::Live), 9_600);
    let mut out = Vec::new();
    for _ in 2..40 {
        t.next_frame(&mut f);
        out.extend_from_slice(f.plane(0));
    }
    // The quiet segment holds only quiet audio: no tail of the loud block from the limiter's
    // look-ahead or the resampler's history is played in front of it.
    let seg = &out[47_000 - 2 * FRAME..][..6_000];
    assert!(seg.iter().any(|&v| v != 0.0));
    assert!(seg.iter().all(|&v| v <= 0.0 && v > -0.2), "loud tail");
}
