//! Decode speed of the player decoder ([`tb_ac3::player`]), natively, on one thread: the
//! budget a browser's WebAssembly build has to fit in.
//!
//! ```text
//! cargo run --release -p tb-ac3 --example player_throughput [seconds]
//! ```
//!
//! The streams are the encoder's: pink noise with bursts (so blocks switch), 2/0 and 3/2+LFE,
//! AC-3 and E-AC-3. Each is decoded to Lo/Ro with the defaults (dither, line-mode DRC) and to
//! every channel. Prints syncframes per second and the multiple of real time (one syncframe is
//! 32 ms at 48 kHz).
#![allow(clippy::print_stdout)]

use std::time::Instant;
use tb_ac3::player::{Decoder, Options, Output};
use tb_ac3::{
    AnyConfig, AnyEncoder, AudioCodingMode, BitRate, Config, Eac3BitRate, Eac3Config, FRAME_SAMPLES,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let seconds: f64 = std::env::args()
        .nth(1)
        .map(|s| s.parse())
        .transpose()?
        .unwrap_or(30.0);
    let frames = (seconds * 48_000.0 / FRAME_SAMPLES as f64).ceil() as usize;
    let cases: [(&str, AnyConfig); 4] = [
        (
            "AC-3 2/0 192",
            Config::new(AudioCodingMode::STEREO, false, BitRate::Kbps192)?.into(),
        ),
        (
            "AC-3 3/2+LFE 448",
            Config::new(AudioCodingMode::THREE_TWO, true, BitRate::Kbps448)?.into(),
        ),
        (
            "E-AC-3 2/0 128",
            Eac3Config::new(AudioCodingMode::STEREO, false, Eac3BitRate::from_kbps(128)?)?.into(),
        ),
        (
            "E-AC-3 3/2+LFE 384",
            Eac3Config::new(
                AudioCodingMode::THREE_TWO,
                true,
                Eac3BitRate::from_kbps(384)?,
            )?
            .into(),
        ),
    ];
    println!("| stream | output | frames/s | × real time | µs per frame |");
    println!("|---|---|---|---|---|");
    for (name, cfg) in cases {
        let nch = cfg.channels();
        let mut enc = AnyEncoder::new(cfg);
        let mut stream = Vec::new();
        let mut seed = 0x1234_5678u32;
        let mut pink = vec![0.0f32; nch];
        for f in 0..frames {
            let chunk: Vec<Vec<f32>> = (0..nch)
                .map(|c| {
                    (0..FRAME_SAMPLES)
                        .map(|i| {
                            seed ^= seed << 13;
                            seed ^= seed >> 17;
                            seed ^= seed << 5;
                            let w = seed as f32 / u32::MAX as f32 - 0.5;
                            pink[c] = 0.98 * pink[c] + 0.1 * w;
                            let n = f * FRAME_SAMPLES + i;
                            let burst = if n % 4800 < 200 { 0.5 * w } else { 0.0 };
                            pink[c] + burst
                        })
                        .collect()
                })
                .collect();
            let refs: Vec<&[f32]> = chunk.iter().map(Vec::as_slice).collect();
            stream.extend_from_slice(enc.encode_frame(&refs)?);
        }
        for output in [Output::Stereo, Output::Channels] {
            let mut dec = Decoder::new(Options {
                output,
                ..Options::default()
            });
            let t = Instant::now();
            dec.push(&stream);
            let mut n = 0usize;
            let mut sink = 0.0f32;
            while let Some(o) = dec.pull() {
                sink += o.samples[0];
                n += 1;
            }
            let dt = t.elapsed().as_secs_f64();
            assert_eq!(n, frames);
            let fps = n as f64 / dt;
            println!(
                "| {name} | {output:?} | {fps:.0} | {:.0} | {:.1} |{}",
                fps * FRAME_SAMPLES as f64 / 48_000.0,
                dt / n as f64 * 1e6,
                if sink.is_nan() { " NaN" } else { "" }
            );
        }
    }
    Ok(())
}
