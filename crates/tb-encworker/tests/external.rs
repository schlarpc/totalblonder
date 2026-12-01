//! Cross-checks against an independent decoder: FFmpeg's H.264 decoder decodes every stream
//! strictly (`-xerror`, `-err_detect explode`) with every picture, and its header trace and
//! `ffprobe` read the cable settings back.
//!
//! These need `ffmpeg` and `ffprobe`, which the Nix sandbox does not have, so they are
//! `#[ignore]`d. Run them with:
//!
//! ```text
//! nix shell --inputs-from . nixpkgs#ffmpeg -c nix develop -c \
//!   cargo test -p tb-encworker --test external -- --ignored --nocapture
//! ```
//!
//! `FFMPEG` / `FFPROBE` override the programs found on `PATH`; `TB_ENC_SCRATCH` sets the
//! scratch directory (default: under the system temp directory). A test whose tools are
//! missing prints a note and passes.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::*;
use tb_encoder_client::Sei;
use tb_encoder_client::proto::params::{FrameRate, Scan};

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
            let scratch = std::env::var_os("TB_ENC_SCRATCH")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    std::env::temp_dir().join(format!("tb-encworker-{}", std::process::id()))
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
                let why = String::from("SKIPPED: ffmpeg or ffprobe not found");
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

/// A1/53 `cc_data` in T.35, as captions arrive (two triplets per picture).
fn captions(i: u64) -> Vec<Sei> {
    let mut cc = vec![0xb5, 0x00, 0x31, b'G', b'A', b'9', b'4', 0x03, 0xc2, 0xff];
    cc.extend_from_slice(&[0xfc, 0x94, 0x20, 0xfd, 0x80 | (i as u8 & 0x7f), 0x80]);
    cc.push(0xff);
    vec![Sei {
        payload_type: 4,
        payload: cc,
    }]
}

/// Encodes `frames` pictures of a format into `<scratch>/<name>.h264`.
fn encode(
    t: &Tools,
    name: &str,
    (w, h, rate, scan, bps): (u32, u32, FrameRate, Scan, u64),
    frames: u64,
) -> PathBuf {
    let mut e = open(config(), params(w, h, rate, scan, bps));
    let src = Source::new(w, h);
    let r = run(&mut e, &src, frames, grid(rate, 0), captions, |_, _, _| {});
    let path = t.scratch.join(format!("{name}.h264"));
    let bytes: Vec<u8> = r.aus.iter().flat_map(|a| a.data.iter().copied()).collect();
    std::fs::write(&path, bytes).unwrap();
    path
}

fn out(cmd: &mut Command) -> (bool, String, String) {
    let o = cmd.output().unwrap();
    (
        o.status.success(),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

/// Strict decode: no error, every picture.
fn strict_decode(t: &Tools, f: &Path, frames: u64) {
    let (ok, stdout, stderr) = out(Command::new(&t.ffmpeg).args([
        "-hide_banner",
        "-v",
        "error",
        "-xerror",
        "-err_detect",
        "crccheck+bitstream+buffer+explode",
        "-i",
        f.to_str().unwrap(),
        "-f",
        "framecrc",
        "-",
    ]));
    assert!(ok && stderr.trim().is_empty(), "{}: {stderr}", f.display());
    let decoded = stdout.lines().filter(|l| !l.starts_with('#')).count() as u64;
    assert_eq!(decoded, frames, "{}", f.display());
}

/// `ffprobe`'s view of the stream.
fn probe(t: &Tools, f: &Path) -> String {
    let (ok, stdout, stderr) = out(Command::new(&t.ffprobe).args([
        "-hide_banner",
        "-v",
        "error",
        "-show_streams",
        "-select_streams",
        "v",
        f.to_str().unwrap(),
    ]));
    assert!(ok, "{stderr}");
    stdout
}

/// The header trace of `trace_headers`.
fn trace(t: &Tools, f: &Path) -> String {
    let (ok, _, stderr) = out(Command::new(&t.ffmpeg).args([
        "-hide_banner",
        "-i",
        f.to_str().unwrap(),
        "-c",
        "copy",
        "-bsf:v",
        "trace_headers",
        "-f",
        "null",
        "-",
    ]));
    assert!(ok, "{stderr}");
    stderr
}

/// The values a syntax element takes in the trace (`[trace_headers @ 0x..] <bit position>
/// <name> <bits> = <value>`).
fn values(trace: &str, name: &str) -> Vec<i64> {
    trace
        .lines()
        .filter(|l| l.split_whitespace().nth(4) == Some(name))
        .filter_map(|l| l.rsplit('=').next()?.trim().parse().ok())
        .collect()
}

/// Every value of a syntax element in the trace is `v`, and there is at least one.
fn all_eq(trace: &str, name: &str, v: i64) -> usize {
    let vs = values(trace, name);
    assert!(!vs.is_empty(), "{name} not in the trace");
    assert!(vs.iter().all(|x| *x == v), "{name}: {vs:?}, expected {v}");
    vs.len()
}

fn has(p: &str, kv: &str) -> bool {
    p.lines().any(|l| l.trim() == kv)
}

#[test]
#[ignore = "needs ffmpeg and ffprobe"]
fn ffmpeg_decodes_1080i_strictly_and_reads_the_settings() {
    let Some(t) = tools() else { return };
    let f = encode(
        &t,
        "1080i",
        (
            1920,
            1080,
            FrameRate::Fps29_97,
            Scan::InterlacedTff,
            12_000_000,
        ),
        60,
    );
    strict_decode(&t, &f, 60);
    let p = probe(&t, &f);
    eprintln!("{p}");
    for kv in [
        "profile=High",
        "level=40",
        "width=1920",
        "height=1080",
        "pix_fmt=yuv420p",
        "field_order=tt",
        "color_primaries=bt709",
        "color_transfer=bt709",
        "color_space=bt709",
        "sample_aspect_ratio=1:1",
    ] {
        assert!(has(&p, kv), "{kv} not in the probe");
    }
    // the A/53 captions reach the decoder as caption data of every picture
    let (ok, frames, _) = out(Command::new(&t.ffprobe).args([
        "-v",
        "error",
        "-show_frames",
        "-show_entries",
        "frame=side_data_list",
        f.to_str().unwrap(),
    ]));
    assert!(ok);
    let cc = frames
        .lines()
        .filter(|l| l.contains("ATSC A53 Part 4 Closed Captions"))
        .count();
    assert_eq!(cc, 60);
    let tr = trace(&t, &f);
    all_eq(&tr, "pic_struct", 3);
    all_eq(&tr, "max_dec_frame_buffering", 4);
    all_eq(&tr, "fixed_frame_rate_flag", 1);
    all_eq(&tr, "time_scale", 60_000);
    all_eq(&tr, "num_units_in_tick", 1001);
    all_eq(&tr, "nal_hrd_parameters_present_flag", 0);
    all_eq(&tr, "frame_crop_bottom_offset", 2);
    all_eq(&tr, "aspect_ratio_idc", 1);
    all_eq(&tr, "colour_primaries", 1);
    all_eq(&tr, "matrix_coefficients", 1);
    all_eq(&tr, "profile_idc", 100);
    all_eq(&tr, "level_idc", 40);
    // an access unit delimiter for each picture; SPS and PPS for each IDR picture
    assert_eq!(values(&tr, "primary_pic_type").len(), 60);
    assert!(values(&tr, "seq_parameter_set_id").len() >= 4);
}

#[test]
#[ignore = "needs ffmpeg and ffprobe"]
fn ffmpeg_decodes_720p60_and_480i_strictly() {
    let Some(t) = tools() else { return };
    let f = encode(
        &t,
        "720p",
        (1280, 720, FrameRate::Fps59_94, Scan::Progressive, 8_000_000),
        90,
    );
    strict_decode(&t, &f, 90);
    let p = probe(&t, &f);
    // (a raw stream's r_frame_rate is FFmpeg's tick rate, time_scale / num_units_in_tick:
    // 120000/1001 here; the trace below reads the VUI)
    for kv in ["profile=High", "level=40", "field_order=progressive"] {
        assert!(has(&p, kv), "{kv} not in the probe:\n{p}");
    }
    let tr = trace(&t, &f);
    all_eq(&tr, "time_scale", 120_000);
    all_eq(&tr, "pic_struct", 0);
    let f = encode(
        &t,
        "480i",
        (
            704,
            480,
            FrameRate::Fps29_97,
            Scan::InterlacedBff,
            3_000_000,
        ),
        60,
    );
    strict_decode(&t, &f, 60);
    let p = probe(&t, &f);
    for kv in [
        "level=30",
        "field_order=bb",
        "color_primaries=smpte170m",
        "color_space=smpte170m",
        "sample_aspect_ratio=10:11",
        "display_aspect_ratio=4:3",
    ] {
        assert!(has(&p, kv), "{kv} not in the probe:\n{p}");
    }
    let tr = trace(&t, &f);
    all_eq(&tr, "pic_struct", 4);
    all_eq(&tr, "max_dec_frame_buffering", 6);
    all_eq(&tr, "aspect_ratio_idc", 3);
    all_eq(&tr, "colour_primaries", 6);
    all_eq(&tr, "transfer_characteristics", 6);
    all_eq(&tr, "matrix_coefficients", 6);
    all_eq(&tr, "level_idc", 30);
}
