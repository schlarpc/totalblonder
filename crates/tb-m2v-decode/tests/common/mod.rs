//! Helpers of the decoder's tests: decoding a whole stream, ffmpeg as a test-only oracle,
//! picture comparison.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::io::Write;
use std::process::{Command, Stdio};

use tb_m2v_decode::{Decoder, Frame, Options, y4m};

/// Every frame of an elementary stream, pushed in pieces of `piece` bytes.
pub fn decode(es: &[u8], piece: usize) -> (Vec<Frame>, tb_m2v_decode::Stats) {
    let mut d = Decoder::new(Options::default());
    let mut out = Vec::new();
    for c in es.chunks(piece.max(1)) {
        d.push(c, None);
        while let Some(f) = d.next_frame() {
            out.push(f);
        }
    }
    d.flush();
    while let Some(f) = d.next_frame() {
        out.push(f);
    }
    (out, d.stats())
}

/// The frames as cropped planar pictures (what y4m holds).
pub fn pictures(frames: &[Frame]) -> Vec<Vec<u8>> {
    frames
        .iter()
        .map(|f| {
            let b = y4m::frame_bytes(f);
            b[6..].to_vec()
        })
        .collect()
}

/// FNV-1a over every picture.
pub fn digest(pics: &[Vec<u8>]) -> u64 {
    let mut h = 0xCBF2_9CE4_8422_2325u64;
    for p in pics {
        for &b in p {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01B3);
        }
    }
    h
}

/// ffmpeg on PATH; otherwise the test is skipped where TB_ALLOW_SKIP is set (the Nix
/// sandbox) and fails elsewhere.
pub fn have_ffmpeg() -> bool {
    let ok = Command::new("ffmpeg")
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        let why = "ffmpeg not found: test skipped";
        assert!(
            std::env::var_os("TB_ALLOW_SKIP").is_some(),
            "this test cannot run here: {why} (TB_ALLOW_SKIP=1 lets it skip)"
        );
        eprintln!("SKIPPED, NOT A PASS: {why}");
    }
    ok
}

/// ffmpeg's decode of an elementary stream (`format` "mpegvideo") or a transport stream
/// ("mpegts"), every picture at its coded order of output, planar in `pix_fmt`.
pub fn ffmpeg_decode(data: &[u8], format: &str, pix_fmt: &str, frame_bytes: usize) -> Vec<Vec<u8>> {
    let mut child = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-f",
            format,
            "-i",
            "-",
            "-map",
            "0:v:0",
            "-fps_mode",
            "passthrough",
            "-f",
            "rawvideo",
            "-pix_fmt",
            pix_fmt,
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("ffmpeg");
    let mut stdin = child.stdin.take().unwrap();
    let input = data.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    out.stdout
        .chunks(frame_bytes)
        .filter(|c| c.len() == frame_bytes)
        .map(<[u8]>::to_vec)
        .collect()
}

/// PSNR (dB, 99 for identical) and the largest difference of two pictures.
pub fn psnr(a: &[u8], b: &[u8]) -> (f64, u8) {
    let mut se = 0u64;
    let mut max = 0u8;
    for (&x, &y) in a.iter().zip(b) {
        let d = x.abs_diff(y);
        max = max.max(d);
        se += u64::from(d) * u64::from(d);
    }
    if se == 0 {
        return (99.0, 0);
    }
    let mse = se as f64 / a.len().max(1) as f64;
    (10.0 * (255.0 * 255.0 / mse).log10(), max)
}

/// Compares two sequences of pictures: (frames compared, mean PSNR, worst PSNR, largest
/// difference).
pub fn compare(a: &[Vec<u8>], b: &[Vec<u8>]) -> (usize, f64, f64, u8) {
    let n = a.len().min(b.len());
    let mut sum = 0.0;
    let mut worst = 99.0f64;
    let mut max = 0u8;
    for (x, y) in a.iter().zip(b) {
        let (p, m) = psnr(x, y);
        sum += p;
        worst = worst.min(p);
        max = max.max(m);
    }
    (n, sum / n.max(1) as f64, worst, max)
}

/// The coded streams of the golden vectors: (case/session, bytes).
pub fn golden_streams() -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    for case in tb_golden::case_names() {
        let mut sessions: Vec<Vec<u8>> = Vec::new();
        for r in tb_golden::case(case).unwrap() {
            if r.kind() != "au" || !r.has("data") {
                continue;
            }
            let s = usize::try_from(r.int("s").unwrap()).unwrap();
            if sessions.len() <= s {
                sessions.resize(s + 1, Vec::new());
            }
            sessions[s].extend(r.bytes("data").unwrap());
        }
        for (s, d) in sessions.into_iter().enumerate() {
            if !d.is_empty() {
                out.push((format!("{case}/s{s}"), d));
            }
        }
    }
    out
}
