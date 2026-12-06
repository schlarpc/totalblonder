//! The player decoder ([`tb_ac3::player`]) on streams of FFmpeg's AC-3 and E-AC-3 encoders,
//! against FFmpeg's decoder: the paths this crate's encoder never writes (coupling, 44.1 and
//! 32 kHz).
//!
//! Needs `ffmpeg`, which the Nix sandbox does not have, so the test is `#[ignore]`d:
//!
//! ```text
//! cargo test -p tb-ac3 --release --test player_ffmpeg -- --ignored --nocapture
//! ```
//!
//! `FFMPEG` overrides the program found on `PATH`; `TB_AC3_SCRATCH` sets the scratch directory.
//!
//! The two decoders differ where they are free to: dither for zero-bit mantissas (any random
//! sequence, A/52 §7.3.4), which both run here, and rounding. The bound is therefore an SNR
//! over the coded band, not bit equality.
#![allow(
    clippy::print_stdout,
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "tests: the tables are the report, helpers fail the test"
)]

mod common;

use std::path::PathBuf;
use std::process::Command;
use tb_ac3::player::{Channel, Decoder, Drc, Options, Output, Status};

fn ffmpeg() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("FFMPEG") {
        return Some(PathBuf::from(p));
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join("ffmpeg"))
        .find(|p| p.is_file())
}

fn scratch() -> PathBuf {
    let d = std::env::var_os("TB_AC3_SCRATCH")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!("tb-ac3-player-{}", std::process::id()))
        });
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn run(cmd: &mut Command) {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn f32le(bytes: &[u8]) -> Vec<f32> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect()
}

/// FFmpeg's names for our channels in its native order of the layout.
fn ffmpeg_index(layout: &[Channel], name: Channel) -> usize {
    use Channel::*;
    let order: &[Channel] = match layout.len() {
        1 => &[C],
        2 => &[L, R],
        6 => &[L, R, C, Lfe, Ls, Rs],
        _ => panic!("layout {layout:?}"),
    };
    order.iter().position(|&c| c == name).unwrap()
}

/// SNR in dB of `ours` against `theirs`, after the best alignment within ±1536 samples.
fn snr(theirs: &[f32], ours: &[f32]) -> (f64, isize) {
    let mut best = (f64::NEG_INFINITY, 0isize);
    for lag in -1536isize..=1536 {
        let (mut sig, mut err) = (0.0f64, 0.0f64);
        for (n, &t) in theirs.iter().enumerate() {
            let m = n as isize + lag;
            if m < 0 || m as usize >= ours.len() {
                continue;
            }
            let o = ours[m as usize];
            sig += f64::from(t).powi(2);
            err += (f64::from(t) - f64::from(o)).powi(2);
        }
        let s = 10.0 * (sig / err.max(1e-300)).log10();
        if s > best.0 {
            best = (s, lag);
        }
    }
    best
}

#[test]
#[ignore = "needs ffmpeg"]
fn agrees_with_ffmpeg_on_its_own_streams() {
    let Some(ff) = ffmpeg() else {
        assert!(
            std::env::var_os("TB_ALLOW_SKIP").is_some(),
            "this test cannot run here: ffmpeg not found (TB_ALLOW_SKIP=1 lets it skip)"
        );
        eprintln!("SKIPPED, NOT A PASS: ffmpeg not found");
        return;
    };
    let dir = scratch();
    // (codec, rate, channels, kbit/s, coupling)
    let cases = [
        ("ac3", 48_000u32, 6usize, 384u32, 1i32),
        ("ac3", 44_100, 6, 384, 1),
        ("ac3", 32_000, 6, 320, 1),
        ("ac3", 44_100, 2, 128, 1),
        ("ac3", 32_000, 2, 96, 1),
        ("ac3", 48_000, 1, 64, 0),
        ("eac3", 48_000, 6, 256, 1),
        ("eac3", 48_000, 2, 96, 1),
    ];
    println!(
        "| codec | kHz | ch | kbit/s | coupling | SNR dB vs ffmpeg per channel | Lo/Ro SNR dB | \
         ours, dither on vs off, worst channel |"
    );
    println!("|---|---|---|---|---|---|---|---|");
    for (codec, rate, nch, kbps, cpl) in cases {
        let len = rate as usize * 2;
        // Tones in every channel, different in each, below and above any coupling start, so
        // that coupling has work to do. Tones and not noise: a zero-bit mantissa next to a
        // tone has a small exponent, so the two decoders' different dither is far below the
        // signal (with noise it is not, and the SNR measures dither).
        let x: Vec<Vec<f32>> = (0..nch)
            .map(|c| {
                let tones = [440.0, 1250.0, 3100.0, 7300.0, 11_500.0, 14_200.0];
                (0..len)
                    .map(|n| {
                        let t = n as f64 / f64::from(rate);
                        let v: f64 = tones
                            .iter()
                            .enumerate()
                            .map(|(k, f)| {
                                let f = f * (1.0 + 0.031 * c as f64);
                                0.08 * (2.0 * std::f64::consts::PI * f * t + k as f64).sin()
                            })
                            .sum();
                        v as f32
                    })
                    .collect()
            })
            .collect();
        let mut raw = Vec::with_capacity(len * nch * 4);
        for n in 0..len {
            for ch in &x {
                raw.extend_from_slice(&ch[n].to_le_bytes());
            }
        }
        let tag = format!("{codec}-{rate}-{nch}-{kbps}");
        let pcm = dir.join(format!("{tag}.f32"));
        let stream = dir.join(format!("{tag}.{codec}"));
        std::fs::write(&pcm, &raw).unwrap();
        let layout = match nch {
            1 => "mono",
            2 => "stereo",
            _ => "5.1(side)",
        };
        run(Command::new(&ff)
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args([
                "-f",
                "f32le",
                "-ar",
                &rate.to_string(),
                "-ch_layout",
                layout,
                "-i",
                pcm.to_str().unwrap(),
                "-c:a",
                codec,
                "-b:a",
                &format!("{kbps}k"),
                "-channel_coupling",
                &cpl.to_string(),
                stream.to_str().unwrap(),
            ]));
        let bytes = std::fs::read(&stream).unwrap();
        let decode = |extra: &[&str]| -> Vec<f32> {
            let out = dir.join(format!("{tag}-ffmpeg.f32"));
            run(Command::new(&ff)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-drc_scale",
                    "0",
                ])
                .args(extra)
                .args([
                    "-i",
                    stream.to_str().unwrap(),
                    "-f",
                    "f32le",
                    "-c:a",
                    "pcm_f32le",
                ])
                .arg(&out));
            f32le(&std::fs::read(&out).unwrap())
        };
        let theirs = decode(&[]);
        let theirs_stereo = decode(&["-downmix", "stereo"]);

        let ours = |output, dither| {
            let mut d = Decoder::new(Options {
                output,
                drc: Drc::Off,
                dither,
            });
            d.push(&bytes);
            let mut v = Vec::new();
            let mut names: &[Channel] = &[];
            while let Some(o) = d.pull() {
                assert_eq!(o.status, Status::Decoded, "{tag}");
                assert_eq!(o.sample_rate, rate);
                names = o.channels;
                v.extend_from_slice(o.samples);
            }
            (v, names)
        };
        let (all, names) = ours(Output::Channels, true);
        let (stereo, _) = ours(Output::Stereo, true);
        // What dither alone changes: our output with and without it.
        let (plain, _) = ours(Output::Channels, false);
        let mut dither_snr = f64::INFINITY;
        let n = names.len();
        let mut worst = f64::INFINITY;
        let mut row = String::new();
        for (i, &name) in names.iter().enumerate() {
            let j = ffmpeg_index(names, name);
            let t: Vec<f32> = theirs.iter().skip(j).step_by(n).copied().collect();
            let o: Vec<f32> = all.iter().skip(i).step_by(n).copied().collect();
            let (s, lag) = snr(&t, &o);
            assert_eq!(lag, 0, "{tag} {name:?}");
            row += &format!("{name:?} {s:.1}; ");
            if name != Channel::Lfe {
                worst = worst.min(s);
                let p: Vec<f32> = plain.iter().skip(i).step_by(n).copied().collect();
                dither_snr = dither_snr.min(snr(&p, &o).0);
            }
        }
        let mut st = f64::INFINITY;
        if n > 2 {
            for side in 0..2 {
                let t: Vec<f32> = theirs_stereo
                    .iter()
                    .skip(side)
                    .step_by(2)
                    .copied()
                    .collect();
                let o: Vec<f32> = stereo.iter().skip(side).step_by(2).copied().collect();
                st = st.min(snr(&t, &o).0);
            }
        }
        println!(
            "| {codec} | {} | {nch} | {kbps} | {cpl} | {row} | {st:.1} | {dither_snr:.1} |",
            f64::from(rate) / 1000.0
        );
        // The decoders differ by about what dither alone makes (two independent dithers: 3 dB
        // more than one).
        assert!(
            worst > 30.0 && worst > dither_snr - 6.0,
            "{tag}: {worst} dB"
        );
        if n > 2 {
            assert!(st > 30.0, "{tag}: Lo/Ro {st} dB");
        }
    }
}
