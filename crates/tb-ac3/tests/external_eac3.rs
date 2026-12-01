//! E-AC-3 cross-validation against FFmpeg's decoder and encoder.
//!
//! These tests need `ffmpeg` and `ffprobe`, which the Nix sandbox does not have, so they are
//! `#[ignore]`d. liba52 has no E-AC-3 decoder. Run them with:
//!
//! ```text
//! nix develop -c cargo nextest run -p tb-ac3 --release --test external_eac3 --run-ignored only \
//!   --no-capture
//! ```
//!
//! `FFMPEG` / `FFPROBE` override the programs found on `PATH`; `TB_AC3_SCRATCH` sets the scratch
//! directory. A test whose tools are missing prints a note and passes.
#![allow(
    clippy::print_stdout,
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "tests: the tables are the report, helpers fail the test"
)]

mod common;

use common::{Signal, encode_all_any, snr_db};
use std::path::{Path, PathBuf};
use std::process::Command;
use tb_ac3::decode::ReferenceDecoder;
use tb_ac3::{
    AnyConfig, AudioCodingMode, CenterMixLevel, Codec, Dialnorm, Eac3BitRate, Eac3Config,
    Eac3ConfigBuilder, FRAME_SAMPLES, SurroundMixLevel, broadcast, inspect,
};

fn find_tool(name: &str, env: &str) -> Option<PathBuf> {
    if let Some(p) = std::env::var_os(env) {
        let p = PathBuf::from(p);
        return p.is_file().then_some(p);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

struct Tools {
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
    scratch: PathBuf,
}

fn tools() -> Option<Tools> {
    match (
        find_tool("ffmpeg", "FFMPEG"),
        find_tool("ffprobe", "FFPROBE"),
    ) {
        (Some(ffmpeg), Some(ffprobe)) => {
            let scratch = std::env::var_os("TB_AC3_SCRATCH")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    std::env::temp_dir().join(format!("tb-eac3-{}", std::process::id()))
                });
            std::fs::create_dir_all(&scratch).unwrap();
            Some(Tools {
                ffmpeg,
                ffprobe,
                scratch,
            })
        }
        _ => {
            {
                let why =
                    String::from("SKIPPED: ffmpeg or ffprobe not found (set FFMPEG, FFPROBE)");
                assert!(
                    std::env::var_os("TB_ALLOW_SKIP").is_some(),
                    "this test cannot run here: {why} (TB_ALLOW_SKIP=1 lets it skip)"
                );
                eprintln!("SKIPPED, NOT A PASS: {why}")
            };
            None
        }
    }
}

fn all_modes() -> [AudioCodingMode; 7] {
    let c = CenterMixLevel::default();
    let s = SurroundMixLevel::default();
    [
        AudioCodingMode::Mono,
        AudioCodingMode::STEREO,
        AudioCodingMode::ThreeZero { center: c },
        AudioCodingMode::TwoOne { surround: s },
        AudioCodingMode::ThreeOne {
            center: c,
            surround: s,
        },
        AudioCodingMode::TwoTwo { surround: s },
        AudioCodingMode::ThreeTwo {
            center: c,
            surround: s,
        },
    ]
}

/// The position of each of our channels (A/52 order, LFE last) in FFmpeg's mask order.
fn ffmpeg_order(cfg: &AnyConfig) -> Vec<usize> {
    let bit = |name: &str| match name {
        "L" => 0,
        "R" => 1,
        "C" => 2,
        "LFE" => 3,
        "S" => 8,
        "SL" => 9,
        "SR" => 10,
        _ => 99,
    };
    let mut names: Vec<&str> = cfg.coding_mode().channel_names().to_vec();
    if cfg.lfe() {
        names.push("LFE");
    }
    let mut sorted: Vec<(usize, usize)> =
        names.iter().enumerate().map(|(i, n)| (bit(n), i)).collect();
    sorted.sort();
    let mut pos = vec![0; names.len()];
    for (ff, (_, ours)) in sorted.iter().enumerate() {
        pos[*ours] = ff;
    }
    pos
}

fn run(cmd: &mut Command) -> (bool, Vec<u8>, String) {
    match cmd.output() {
        Ok(o) => (
            o.status.success(),
            o.stdout,
            String::from_utf8_lossy(&o.stderr).into_owned(),
        ),
        Err(e) => (false, Vec::new(), e.to_string()),
    }
}

/// Decodes with FFmpeg in its strictest mode (`format` "eac3" or "ac3"); returns channels in
/// our order, or the error.
fn ffmpeg_decode(
    t: &Tools,
    file: &Path,
    format: &str,
    cfg: &AnyConfig,
    extra: &[&str],
) -> Result<Vec<Vec<f32>>, String> {
    let mut cmd = Command::new(&t.ffmpeg);
    cmd.args([
        "-v",
        "error",
        "-err_detect",
        "crccheck+bitstream+buffer+explode",
    ]);
    cmd.args(extra);
    cmd.args(["-f", format, "-i"])
        .arg(file)
        .args(["-f", "f32le", "-"]);
    let (ok, out, err) = run(&mut cmd);
    if !ok || !err.trim().is_empty() {
        return Err(format!("ffmpeg: ok={ok} stderr={err}"));
    }
    let nch = cfg.channels();
    let samples: Vec<f32> = out
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c))
        .collect();
    let pos = ffmpeg_order(cfg);
    Ok((0..nch)
        .map(|c| samples.iter().skip(pos[c]).step_by(nch).copied().collect())
        .collect())
}

fn ffprobe_stream(t: &Tools, file: &Path) -> String {
    let (_, out, _) = run(Command::new(&t.ffprobe)
        .args(["-v", "error", "-show_entries"])
        .arg("stream=codec_name,sample_rate,channels")
        .args(["-of", "compact=p=0"])
        .arg(file));
    String::from_utf8_lossy(&out).trim().to_string()
}

fn input_for(cfg: &AnyConfig, signal: Signal, len: usize) -> Vec<Vec<f32>> {
    (0..cfg.channels())
        .map(|c| {
            if c == cfg.nfchans() && signal != Signal::Silence {
                Signal::Sine(50.0, -10.0)
            } else {
                signal
            }
            .generate(len, c)
        })
        .collect()
}

fn mean_snr(input: &[Vec<f32>], out: &[Vec<f32>], nf: usize, delay: usize) -> f64 {
    (0..nf)
        .map(|c| snr_db(&input[c], &out[c], delay))
        .sum::<f64>()
        / nf as f64
}

/// The delay of `decoded` against `reference` in 0..=2048 samples, by least squares over an
/// excerpt, the one that fits the whole signal among near-equal candidates.
fn find_delay(reference: &[f32], decoded: &[f32]) -> usize {
    let start = reference.len() / 3;
    let len = 9600.min(reference.len() - start);
    let err = |d: usize, skip: usize, take: usize| -> f64 {
        reference
            .iter()
            .enumerate()
            .skip(skip)
            .take(take)
            .map(|(n, &r)| {
                (f64::from(r) - f64::from(decoded.get(n + d).copied().unwrap_or(0.0))).powi(2)
            })
            .sum()
    };
    let errors: Vec<f64> = (0..=2048).map(|d| err(d, start, len)).collect();
    let min = errors.iter().copied().fold(f64::INFINITY, f64::min);
    (0..errors.len())
        .filter(|&d| errors[d] <= min * 1.5 + 1e-12)
        .map(|d| (err(d, 0, usize::MAX), d))
        .fold((f64::INFINITY, 0), |a, b| if b.0 < a.0 { b } else { a })
        .1
}

/// The reference decoder's output for a stream of our frames of either syntax.
fn reference_decode(stream: &[u8], cfg: &AnyConfig) -> Vec<Vec<f32>> {
    let mut dec = ReferenceDecoder::new(cfg.channels());
    let mut out = vec![Vec::new(); cfg.channels()];
    for frame in stream.chunks(cfg.frame_bytes()) {
        match cfg {
            AnyConfig::Ac3(_) => {
                dec.decode_frame(&tb_ac3::parse::parse_frame(frame).unwrap(), &mut out)
            }
            AnyConfig::Eac3(_) => {
                dec.decode_eac3_frame(&tb_ac3::eac3::parse::parse_frame(frame).unwrap(), &mut out)
            }
            AnyConfig::Eac3SevenOne(_) => unimplemented!("7.1: see the 7.1 tests below"),
        }
    }
    out
}

#[test]
#[ignore = "needs ffmpeg and ffprobe; see the module documentation"]
fn ffmpeg_accepts_every_frame() {
    let Some(t) = tools() else { return };
    let signals = [
        Signal::Pink(-20.0),
        Signal::Clicks,
        Signal::Sweep(-6.0),
        Signal::Silence,
    ];
    let rates = [32, 96, 192, 384, 640, 1024];
    let (mut cases, mut frames_total, mut probed) = (0, 0, 0);
    let mut worst_match = f64::INFINITY;
    for mode in all_modes() {
        for lfe in [false, true] {
            for kbps in rates {
                let cfg: AnyConfig =
                    Eac3Config::new(mode, lfe, Eac3BitRate::from_kbps(kbps).unwrap())
                        .unwrap()
                        .into();
                for (si, sig) in signals.iter().enumerate() {
                    let input = input_for(&cfg, *sig, 48_000);
                    let stream = encode_all_any(cfg, &input);
                    let frames = stream.len() / cfg.frame_bytes();
                    for f in inspect::frames(&stream) {
                        let info = inspect::inspect(f.unwrap()).unwrap();
                        assert_eq!(broadcast::check(&info), Ok(()));
                    }
                    let file = t.scratch.join(format!(
                        "accept-{}-{}-{kbps}-{si}.eac3",
                        mode.acmod(),
                        u8::from(lfe)
                    ));
                    std::fs::write(&file, &stream).unwrap();
                    let decoded = ffmpeg_decode(&t, &file, "eac3", &cfg, &[])
                        .unwrap_or_else(|e| panic!("{file:?}: {e}"));
                    assert_eq!(decoded[0].len(), frames * FRAME_SAMPLES, "{file:?}");
                    if si == 0 {
                        // FFmpeg and the reference decoder decode the same signal. FFmpeg
                        // dithers bins with bap 0 (A/52 §7.3.4) and the reference decoder does
                        // not, so they are compared on a sine, and the bound holds from
                        // 192 kbit/s. Below, many bins have bap 0 (at the lowest rates all of
                        // them: the reference decoder outputs zeros, FFmpeg dither); the same
                        // comparison on AC-3 at the same rate is printed beside it.
                        let sine = input_for(&cfg, Signal::Sine(1000.0, -10.0), 24_000);
                        let agreement = |c: AnyConfig| -> f64 {
                            let s = encode_all_any(c, &sine);
                            let (f, fmt) = match c {
                                AnyConfig::Ac3(_) => (t.scratch.join("match.ac3"), "ac3"),
                                AnyConfig::Eac3(_) | AnyConfig::Eac3SevenOne(_) => {
                                    (t.scratch.join("match.eac3"), "eac3")
                                }
                            };
                            std::fs::write(&f, &s).unwrap();
                            let ff = ffmpeg_decode(&t, &f, fmt, &c, &[]).unwrap();
                            let reference = reference_decode(&s, &c);
                            reference
                                .iter()
                                .zip(&ff)
                                .take(c.nfchans())
                                .map(|(a, b)| snr_db(a, b, 0))
                                .fold(f64::INFINITY, f64::min)
                        };
                        let m = agreement(cfg);
                        if kbps >= 192 {
                            worst_match = worst_match.min(m);
                        } else if let Some(r) = tb_ac3::BitRate::from_kbps(kbps) {
                            let ac3 = tb_ac3::Config::new(mode, lfe, r).unwrap().into();
                            let a = agreement(ac3);
                            println!(
                                "{} {} {kbps} kbit/s: ffmpeg vs reference, E-AC-3 {m:.1} dB, \
                                 AC-3 {a:.1} dB",
                                mode.acmod(),
                                u8::from(lfe)
                            );
                        }
                        let probe = ffprobe_stream(&t, &file);
                        assert_eq!(
                            probe,
                            format!(
                                "codec_name=eac3|sample_rate=48000|channels={}",
                                cfg.channels()
                            ),
                            "{file:?}"
                        );
                        probed += 1;
                    }
                    cases += 1;
                    frames_total += frames;
                }
            }
        }
    }
    println!(
        "accepted: {cases} streams, {frames_total} frames, by ffmpeg \
         (crccheck+bitstream+buffer+explode) with no error; ffprobe checked on {probed} streams; \
         ffmpeg vs reference decoder from 192 kbit/s: worst channel {worst_match:.1} dB"
    );
    assert!(worst_match > 50.0);
}

#[test]
#[ignore = "needs ffmpeg; see the module documentation"]
fn ffmpeg_reads_dialnorm() {
    let Some(t) = tools() else { return };
    let rate = Eac3BitRate::from_kbps(192).unwrap();
    let base = Eac3ConfigBuilder::new(AudioCodingMode::STEREO, false, rate);
    let input = input_for(&base.build().unwrap().into(), Signal::Pink(-20.0), 48_000);
    for d in [1u8, 20, 24, 27, 31] {
        let cfg: AnyConfig = Eac3ConfigBuilder {
            dialnorm: Dialnorm::new(d).unwrap(),
            ..base
        }
        .build()
        .unwrap()
        .into();
        let file = t.scratch.join(format!("dialnorm-{d}.eac3"));
        std::fs::write(&file, encode_all_any(cfg, &input)).unwrap();
        let plain = ffmpeg_decode(&t, &file, "eac3", &cfg, &[]).unwrap();
        let target = ffmpeg_decode(&t, &file, "eac3", &cfg, &["-target_level", "-31"]).unwrap();
        let rms = |x: &[f32]| {
            (x.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>() / x.len() as f64).sqrt()
        };
        let gain_db = 20.0 * (rms(&target[0]) / rms(&plain[0])).log10();
        let inferred = 31.0 + gain_db * 6.0 / (20.0 * 2f64.log10());
        println!(
            "E-AC-3 dialnorm {d}: ffmpeg gain at target −31 = {gain_db:.3} dB → dialnorm {inferred:.2}"
        );
        assert!((inferred - f64::from(d)).abs() < 0.05);
    }
}

/// Encodes with FFmpeg's `eac3` (or `ac3`) encoder; returns the stream.
fn ffmpeg_encode(
    t: &Tools,
    cfg: &AnyConfig,
    input: &[Vec<f32>],
    codec: &str,
    tag: &str,
) -> Vec<u8> {
    let layout = match (cfg.coding_mode().acmod(), cfg.lfe()) {
        (1, false) => "mono",
        (2, false) => "stereo",
        (7, false) => "5.0(side)",
        _ => "5.1(side)",
    };
    let pos = ffmpeg_order(cfg);
    let nch = cfg.channels();
    let mut raw = vec![0u8; input[0].len() * nch * 4];
    for (c, ch) in input.iter().enumerate() {
        for (n, s) in ch.iter().enumerate() {
            let at = (n * nch + pos[c]) * 4;
            raw[at..at + 4].copy_from_slice(&s.to_le_bytes());
        }
    }
    let raw_file = t.scratch.join(format!("{tag}.f32"));
    let out_file = t.scratch.join(format!("{tag}-ffmpeg.{codec}"));
    std::fs::write(&raw_file, &raw).unwrap();
    let (ok, _, err) = run(Command::new(&t.ffmpeg)
        .args(["-v", "error", "-y", "-f", "f32le", "-ar", "48000"])
        .args(["-ch_layout", layout, "-i"])
        .arg(&raw_file)
        .args(["-c:a", codec, "-b:a"])
        .arg(format!("{}k", cfg.bit_rate_bps() / 1000))
        .args(["-f", codec])
        .arg(&out_file));
    assert!(ok, "ffmpeg encode: {err}");
    std::fs::read(&out_file).unwrap()
}

/// Quality through FFmpeg's decoder, against FFmpeg's own E-AC-3 encoder at the same rate.
/// FFmpeg's encoder uses coupling in stereo and multichannel, which this encoder does not; the
/// table shows the cost. Silence must decode to exact zeros.
#[test]
#[ignore = "needs ffmpeg; see the module documentation"]
fn quality_against_ffmpeg_encoder() {
    let Some(t) = tools() else { return };
    let signals = [
        Signal::Sine(1000.0, -6.0),
        Signal::Sine(10_000.0, -12.0),
        Signal::Sweep(-12.0),
        Signal::Pink(-20.0),
        Signal::Clicks,
    ];
    let configs: Vec<AnyConfig> = [
        (AudioCodingMode::Mono, false, 96),
        (AudioCodingMode::STEREO, false, 96),
        (AudioCodingMode::STEREO, false, 192),
        (AudioCodingMode::STEREO, false, 384),
        (AudioCodingMode::THREE_TWO, true, 384),
        (AudioCodingMode::THREE_TWO, true, 640),
    ]
    .into_iter()
    .map(|(m, l, k)| {
        Eac3Config::new(m, l, Eac3BitRate::from_kbps(k).unwrap())
            .unwrap()
            .into()
    })
    .collect();
    let len = 96_000;
    let mut table = String::from(
        "| config | signal | ours (ffmpeg decode) | ffmpeg eac3 | frames of ffmpeg's eac3 our parser reads |\n|---|---|---|---|---|\n",
    );
    for cfg in &configs {
        let input = input_for(cfg, Signal::Silence, len);
        let file = t.scratch.join("silence.eac3");
        std::fs::write(&file, encode_all_any(*cfg, &input)).unwrap();
        let dec = ffmpeg_decode(&t, &file, "eac3", cfg, &[]).unwrap();
        let peak = dec.iter().flatten().fold(0.0f32, |m, v| m.max(v.abs()));
        assert_eq!(peak, 0.0, "silence {cfg:?}");
        let nf = cfg.nfchans();
        let name = format!(
            "{} {} kbit/s",
            match (nf, cfg.lfe()) {
                (1, _) => "1/0",
                (2, _) => "2/0",
                (_, true) => "3/2+LFE",
                _ => "3/2",
            },
            cfg.bit_rate_bps() / 1000
        );
        for (si, sig) in signals.iter().enumerate() {
            let input = input_for(cfg, *sig, len);
            let tag = format!(
                "q-{}-{}-{si}",
                cfg.coding_mode().acmod(),
                cfg.bit_rate_bps()
            );
            let file = t.scratch.join(format!("{tag}.eac3"));
            std::fs::write(&file, encode_all_any(*cfg, &input)).unwrap();
            let ours = ffmpeg_decode(&t, &file, "eac3", cfg, &[]).unwrap();
            let ff_stream = ffmpeg_encode(&t, cfg, &input, "eac3", &tag);
            let ff_file = t.scratch.join(format!("{tag}-ffmpeg.eac3"));
            let ff = ffmpeg_decode(&t, &ff_file, "eac3", cfg, &[]).unwrap();
            // FFmpeg's frames: the inspector reads them all and they meet the broadcast rules;
            // the strict parser reads those that use no Annex E tool.
            let (mut n, mut parsed) = (0, 0);
            for f in inspect::frames(&ff_stream) {
                let f = f.unwrap();
                let info = inspect::inspect(f).unwrap();
                assert_eq!(info.codec, Codec::Eac3);
                assert_eq!(broadcast::check(&info), Ok(()));
                n += 1;
                parsed += usize::from(tb_ac3::eac3::parse::parse_frame(f).is_ok());
            }
            let ff_snr = (0..nf)
                .map(|c| snr_db(&input[c], &ff[c], find_delay(&input[c], &ff[c])))
                .sum::<f64>()
                / nf as f64;
            table += &format!(
                "| {name} | {} | {:.1} | {ff_snr:.1} | {parsed}/{n} |\n",
                sig.name(),
                mean_snr(&input, &ours, nf, tb_ac3::DELAY_SAMPLES),
            );
        }
    }
    println!("{table}");
    std::fs::write(t.scratch.join("quality-eac3.md"), &table).ok();
}

/// FFmpeg's AC-3 frames pass the inspector and the broadcast rules too.
#[test]
#[ignore = "needs ffmpeg; see the module documentation"]
fn inspector_reads_ffmpeg_ac3() {
    let Some(t) = tools() else { return };
    let cfg: AnyConfig =
        tb_ac3::Config::new(AudioCodingMode::THREE_TWO, true, tb_ac3::BitRate::Kbps384)
            .unwrap()
            .into();
    let input = input_for(&cfg, Signal::Pink(-20.0), 48_000);
    let stream = ffmpeg_encode(&t, &cfg, &input, "ac3", "ac3-inspect");
    let mut n = 0;
    for f in inspect::frames(&stream) {
        let info = inspect::inspect(f.unwrap()).unwrap();
        assert_eq!(
            (info.codec, info.bit_rate, info.acmod),
            (Codec::Ac3, 384_000, 7)
        );
        assert_eq!(broadcast::check(&info), Ok(()));
        n += 1;
    }
    println!("inspector: {n} ffmpeg AC-3 frames read, all within the broadcast rules");
    assert!(n > 30);
}

/// FFmpeg's decoded output as a WAV file: its channel mask (WAVE_FORMAT_EXTENSIBLE) and its
/// planes in mask order.
struct Wav {
    mask: u32,
    planes: Vec<Vec<f32>>,
}

/// Decodes a 7.1 stream with FFmpeg in its strictest mode, to 32-bit float WAV, so that the
/// output carries its own channel count and mask.
fn ffmpeg_decode_wav(t: &Tools, file: &Path, extra: &[&str]) -> Result<Wav, String> {
    let mut cmd = Command::new(&t.ffmpeg);
    cmd.args([
        "-v",
        "error",
        "-err_detect",
        "crccheck+bitstream+buffer+explode",
    ]);
    cmd.args(extra);
    cmd.args(["-f", "eac3", "-i"])
        .arg(file)
        .args(["-c:a", "pcm_f32le", "-f", "wav", "-"]);
    let (ok, out, err) = run(&mut cmd);
    if !ok || !err.trim().is_empty() {
        return Err(format!("ffmpeg: ok={ok} stderr={err}"));
    }
    let u16_at = |i: usize| u16::from_le_bytes([out[i], out[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes([out[i], out[i + 1], out[i + 2], out[i + 3]]);
    let mut pos = 12;
    let (mut channels, mut mask) = (0usize, 0u32);
    while pos + 8 <= out.len() {
        let id = &out[pos..pos + 4];
        let size = u32_at(pos + 4) as usize;
        let body = pos + 8;
        if id == b"fmt " {
            channels = usize::from(u16_at(body + 2));
            if u16_at(body) == 0xFFFE {
                mask = u32_at(body + 20);
            }
        } else if id == b"data" {
            let samples: Vec<f32> = out[body..]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c))
                .collect();
            let planes = (0..channels)
                .map(|c| samples.iter().skip(c).step_by(channels).copied().collect())
                .collect();
            return Ok(Wav { mask, planes });
        }
        pos = body + size + (size & 1);
    }
    Err("no data chunk".into())
}

/// WAVE channel mask bits.
const FL: u32 = 0x1;
const FR: u32 = 0x2;
const FC: u32 = 0x4;
const LFE: u32 = 0x8;
const BL: u32 = 0x10;
const BR: u32 = 0x20;
const SL: u32 = 0x200;
const SR: u32 = 0x400;

/// The plane of `wav` at the speaker `bit`, if the mask has it.
fn plane(wav: &Wav, bit: u32) -> Option<&Vec<f32>> {
    if wav.mask & bit == 0 {
        return None;
    }
    let index = (wav.mask & (bit - 1)).count_ones() as usize;
    wav.planes.get(index)
}

/// Tones of different frequency per channel, L C R Ls Rs Lrs Rrs LFE.
fn seven_one_tones(len: usize) -> Vec<Vec<f32>> {
    [300.0, 450.0, 600.0, 750.0, 900.0, 1200.0, 1500.0, 60.0]
        .iter()
        .enumerate()
        .map(|(c, &f)| Signal::Sine(f, -12.0).generate(len, c))
        .collect()
}

/// The reference decoder's 7.1 (both substreams) or 5.1 (independent substream 0 only).
fn reference_program(stream: &[u8], both: bool) -> Vec<Vec<f32>> {
    let mut dec = tb_ac3::decode::ProgramDecoder::new();
    let mut out: Vec<Vec<f32>> = Vec::new();
    for au in inspect::access_units(stream) {
        let frames: Vec<_> = inspect::frames(au.unwrap())
            .map(|f| tb_ac3::eac3::parse::parse_frame(f.unwrap()).unwrap())
            .collect();
        let chans = dec.decode(&frames[0], if both { frames.get(1) } else { None });
        out.resize(chans.len(), Vec::new());
        for (o, (_, pcm)) in out.iter_mut().zip(chans) {
            o.extend(pcm);
        }
    }
    out
}

/// FFmpeg decodes our 7.1 strictly (CRC, bitstream and buffer checks, any error fatal) to eight
/// channels in the 7.1 layout, each channel where it belongs and equal to the reference
/// decoder's; ffprobe reports the stream as 7.1.
#[test]
#[ignore = "needs ffmpeg and ffprobe; see the module documentation"]
fn ffmpeg_decodes_7_1() {
    let Some(t) = tools() else { return };
    // Ours L C R Ls Rs Lrs Rrs LFE at FFmpeg's FL FC FR SL SR BL BR LFE.
    let speakers = [FL, FC, FR, SL, SR, BL, BR, LFE];
    let mut table = String::from(
        "| kbit/s | signal | AUs | ffmpeg vs reference, steady part, min over channels (dB) \
         | ffmpeg vs input, steady part, per channel L C R Ls Rs Lrs Rrs LFE (dB) |\n\
         |---|---|---|---|---|\n",
    );
    for kbps in [128, 384, 640, 768, 1024, 1536, 2048] {
        let cfg: AnyConfig = tb_ac3::Eac3SevenOneConfig::new(kbps).unwrap().into();
        for (name, input) in [
            ("tones", seven_one_tones(48_000)),
            (
                "pink",
                (0..8)
                    .map(|c| Signal::Pink(-20.0).generate(48_000, c))
                    .collect(),
            ),
        ] {
            let stream = encode_all_any(cfg, &input);
            let aus = inspect::access_units(&stream).count();
            let file = t.scratch.join(format!("seven-one-{kbps}-{name}.eac3"));
            std::fs::write(&file, &stream).unwrap();
            let probe = run(Command::new(&t.ffprobe)
                .args(["-v", "error", "-show_entries"])
                .arg("stream=codec_name,sample_rate,channels,channel_layout")
                .args(["-of", "compact=p=0"])
                .arg(&file));
            let probe = String::from_utf8_lossy(&probe.1).trim().to_string();
            assert_eq!(
                probe, "codec_name=eac3|sample_rate=48000|channels=8|channel_layout=7.1",
                "{file:?}"
            );
            let wav = ffmpeg_decode_wav(&t, &file, &[]).unwrap_or_else(|e| panic!("{file:?}: {e}"));
            assert_eq!(wav.planes.len(), 8);
            assert_eq!(wav.mask, FL | FR | FC | LFE | BL | BR | SL | SR);
            assert_eq!(wav.planes[0].len(), aus * FRAME_SAMPLES);
            let reference = reference_program(&stream, true);
            let ff: Vec<&Vec<f32>> = speakers.iter().map(|&b| plane(&wav, b).unwrap()).collect();
            // FFmpeg 6.1 and the reference decoder differ in the channels of independent
            // substream 0 for a block or two where the signal stops at the end of the clip
            // (short blocks), and only when the dependent substream is decoded too: FFmpeg
            // decodes those blocks the same as the reference when given the independent
            // substream alone (`ffmpeg_core_only_is_the_5_1_downmix`). The steady part, all but
            // the last two access units, is compared; the whole length is printed.
            let steady = input[0].len() - 2 * FRAME_SAMPLES;
            let agree_at = |n: usize| -> Vec<f64> {
                reference
                    .iter()
                    .zip(&ff)
                    .map(|(r, f)| snr_db(&r[..n], &f[..n], 0))
                    .collect()
            };
            let whole = agree_at(reference[0].len());
            println!("{kbps} {name}: ffmpeg vs reference per channel, whole {whole:.1?}");
            let agree = agree_at(steady).into_iter().fold(f64::INFINITY, f64::min);
            let vs_input: Vec<String> = input
                .iter()
                .zip(&ff)
                .map(|(i, f)| {
                    let d = find_delay(i, f);
                    format!("{:.1}", snr_db(&i[..steady - d], f, d))
                })
                .collect();
            table += &format!(
                "| {kbps} | {name} | {aus} | {agree:.1} | {} |\n",
                vs_input.join(" ")
            );
            if name == "tones" && kbps >= 384 {
                // FFmpeg dithers bins with bap 0 and the reference decoder does not; on tones
                // at these rates few bins have bap 0.
                assert!(agree > 40.0, "{kbps}: ffmpeg vs reference {agree:.1} dB");
            }
        }
    }
    println!("{table}");
    std::fs::write(t.scratch.join("seven-one-ffmpeg.md"), &table).ok();
}

/// A 5.1 decoder of a 7.1 stream decodes independent substream 0 alone (A/53 Part 6 §10.4.2):
/// FFmpeg asked for 5.1 gives six channels equal to the reference decoder's core, which is the
/// 5.1 downmix of the input.
#[test]
#[ignore = "needs ffmpeg; see the module documentation"]
fn ffmpeg_core_only_is_the_5_1_downmix() {
    let Some(t) = tools() else { return };
    let input = seven_one_tones(48_000);
    let g = tb_ac3::eac3::SEVEN_ONE_SURROUND_GAIN;
    let mix =
        |a: &[f32], b: &[f32]| -> Vec<f32> { a.iter().zip(b).map(|(p, q)| g * (p + q)).collect() };
    let downmix = [
        input[0].clone(),
        input[1].clone(),
        input[2].clone(),
        mix(&input[3], &input[5]),
        mix(&input[4], &input[6]),
        input[7].clone(),
    ];
    for kbps in [640, 1024] {
        let cfg: AnyConfig = tb_ac3::Eac3SevenOneConfig::new(kbps).unwrap().into();
        let stream = encode_all_any(cfg, &input);
        let file = t.scratch.join(format!("seven-one-core-{kbps}.eac3"));
        std::fs::write(&file, &stream).unwrap();
        // FFmpeg's decoder has no core-only switch: `-downmix 5.1` is ignored (it downmixes to
        // mono and stereo only), so a 5.1 decoder is shown by giving FFmpeg the stream without
        // its dependent frames, which is what A/53 Part 6 §10.4.2 says a 5.1 decoder reads.
        let asked = ffmpeg_decode_wav(&t, &file, &["-downmix", "5.1"]).unwrap();
        println!(
            "{kbps} kbit/s, -downmix 5.1: {} channels, mask {:#x}",
            asked.planes.len(),
            asked.mask
        );
        let core: Vec<u8> = inspect::access_units(&stream)
            .flat_map(|au| {
                inspect::frames(au.unwrap())
                    .next()
                    .unwrap()
                    .unwrap()
                    .to_vec()
            })
            .collect();
        let core_file = t.scratch.join(format!("seven-one-core-only-{kbps}.eac3"));
        std::fs::write(&core_file, &core).unwrap();
        let wav =
            ffmpeg_decode_wav(&t, &core_file, &[]).unwrap_or_else(|e| panic!("{core_file:?}: {e}"));
        assert_eq!(wav.planes.len(), 6);
        let surround = |side: u32, back: u32| plane(&wav, side).or_else(|| plane(&wav, back));
        let ff = [
            plane(&wav, FL),
            plane(&wav, FC),
            plane(&wav, FR),
            surround(SL, BL),
            surround(SR, BR),
            plane(&wav, LFE),
        ]
        .map(Option::unwrap);
        let reference = reference_program(&stream, false);
        let agree: Vec<String> = reference
            .iter()
            .zip(&ff)
            .map(|(r, f)| format!("{:.1}", snr_db(r, f, 0)))
            .collect();
        let vs_downmix: Vec<f64> = downmix
            .iter()
            .zip(&ff)
            .map(|(d, f)| snr_db(d, f, find_delay(d, f)))
            .collect();
        println!(
            "{kbps} kbit/s core: ffmpeg vs reference core [{}] dB; ffmpeg vs downmix of the \
             input {vs_downmix:.1?} dB",
            agree.join(", ")
        );
        assert!(vs_downmix.iter().all(|&s| s > 30.0), "{vs_downmix:?}");
    }
}
