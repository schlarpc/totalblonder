//! Cross-checks against FFmpeg: the parser's facts against `ffmpeg -bsf:v trace_headers`
//! (FFmpeg's independent header parser), the output order and scan against `ffprobe
//! -show_frames`, and the writers' caption and AFD SEI against what FFmpeg's decoder
//! extracts.
//!
//! These tests need `ffmpeg` and `ffprobe`, which the Nix sandbox does not have, so they are
//! `#[ignore]`d. Run them with:
//!
//! ```text
//! nix shell --inputs-from . nixpkgs#ffmpeg -c \
//!   nix develop -c cargo nextest run -p tb-h264 --test external --run-ignored only --no-capture
//! ```
//!
//! `FFMPEG` and `FFPROBE` override the programs found on `PATH`; `TB_H264_SCRATCH` sets the
//! scratch directory (default: a directory under the system temp directory). A test whose
//! tools are missing prints a note and passes.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "tests: the output is the report, helpers fail the test"
)]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::{join, paff_pics, paff_sps, synth_aus, synth_pps};
use tb_h264::order::{OrderKey, order_run};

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
            let scratch = std::env::var_os("TB_H264_SCRATCH")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    std::env::temp_dir().join(format!("tb-h264-{}", std::process::id()))
                });
            std::fs::create_dir_all(&scratch).ok()?;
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

/// One slice header as trace_headers prints it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct TraceSlice {
    nal_unit_type: i64,
    first_mb_in_slice: i64,
    slice_type: i64,
    frame_num: i64,
    field_pic_flag: i64,
    bottom_field_flag: i64,
    pic_order_cnt_lsb: i64,
    delta_pic_order_cnt_bottom: i64,
}

/// (slices, SPS fields) from `ffmpeg -bsf:v trace_headers`.
fn trace(t: &Tools, file: &Path) -> (Vec<TraceSlice>, Vec<(String, i64)>) {
    let out = Command::new(&t.ffmpeg)
        .args(["-hide_banner", "-i"])
        .arg(file)
        .args(["-c", "copy", "-bsf:v", "trace_headers", "-f", "null", "-"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stderr);
    let mut slices = Vec::new();
    let mut sps = Vec::new();
    let mut cur: Option<TraceSlice> = None;
    let mut nal_type = 0;
    let mut in_sps = false;
    for line in text.lines() {
        let Some(rest) = line.split("] ").nth(1) else {
            continue;
        };
        if rest.contains("Sequence Parameter Set") {
            in_sps = true;
        } else if rest.contains("Picture Parameter Set") || rest.contains("Slice Header") {
            in_sps = false;
        }
        let words: Vec<&str> = rest.split_whitespace().collect();
        if words.len() < 4 || words[words.len() - 2] != "=" {
            continue;
        }
        let name = words[1];
        let Ok(value) = words[words.len() - 1].parse::<i64>() else {
            continue;
        };
        if name == "nal_unit_type" {
            nal_type = value;
            if let Some(s) = cur.take() {
                slices.push(s);
            }
        }
        if in_sps {
            sps.push((name.to_string(), value));
        }
        match name {
            "first_mb_in_slice" => {
                if let Some(s) = cur.take() {
                    slices.push(s);
                }
                cur = Some(TraceSlice {
                    nal_unit_type: nal_type,
                    first_mb_in_slice: value,
                    ..TraceSlice::default()
                });
            }
            "slice_type"
            | "frame_num"
            | "field_pic_flag"
            | "bottom_field_flag"
            | "pic_order_cnt_lsb"
            | "delta_pic_order_cnt_bottom" => {
                if let Some(s) = cur.as_mut() {
                    let v = match name {
                        "slice_type" => &mut s.slice_type,
                        "frame_num" => &mut s.frame_num,
                        "field_pic_flag" => &mut s.field_pic_flag,
                        "bottom_field_flag" => &mut s.bottom_field_flag,
                        "pic_order_cnt_lsb" => &mut s.pic_order_cnt_lsb,
                        _ => &mut s.delta_pic_order_cnt_bottom,
                    };
                    *v = value;
                }
            }
            _ => {}
        }
    }
    if let Some(s) = cur.take() {
        slices.push(s);
    }
    (slices, sps)
}

/// Our slices, as trace_headers would print them.
fn ours(stream: &[u8]) -> Vec<TraceSlice> {
    let aus = common::assemble(stream);
    let mut v = Vec::new();
    for au in &aus {
        let p = au.picture.as_ref().unwrap();
        let s = &p.first_slice;
        for first in &p.first_mbs {
            v.push(TraceSlice {
                nal_unit_type: if p.idr { 5 } else { 1 },
                first_mb_in_slice: i64::from(*first),
                slice_type: i64::from(s.slice_type),
                frame_num: i64::from(s.frame_num),
                field_pic_flag: i64::from(s.field_pic),
                bottom_field_flag: i64::from(s.bottom_field),
                pic_order_cnt_lsb: i64::from(s.pic_order_cnt_lsb),
                delta_pic_order_cnt_bottom: i64::from(s.delta_pic_order_cnt_bottom),
            });
        }
    }
    v
}

fn streams(t: &Tools) -> Vec<(String, PathBuf, Vec<u8>)> {
    let mut v = Vec::new();
    for name in [
        "sd_ibbp_hrd.264",
        "hd1080i_mbaff.264",
        "hd1080i_mbaff_poc_mismatch.264",
        "sd_23976p.264",
        "sd_opengop.264",
        "hd720p_baseline.264",
        "cif_baseline.264",
    ] {
        v.push((name.to_string(), common::fixture(name), common::read(name)));
    }
    let paff = join(&synth_aus(&paff_sps(), &synth_pps(0), &paff_pics(0, true)));
    let path = t.scratch.join("paff.264");
    std::fs::write(&path, &paff).unwrap();
    v.push(("synthetic PAFF".to_string(), path, paff));
    v
}

#[test]
#[ignore = "needs ffmpeg"]
fn slice_headers_match_trace_headers() {
    let Some(t) = tools() else { return };
    for (name, path, data) in streams(&t) {
        let (theirs, sps) = trace(&t, &path);
        let mine = ours(&data);
        println!("{name}: {} slices", mine.len());
        assert_eq!(mine.len(), theirs.len(), "{name}");
        for (k, (a, b)) in mine.iter().zip(theirs.iter()).enumerate() {
            assert_eq!(a, b, "{name}: slice {k}");
        }
        // SPS fields
        let aus = common::assemble(&data);
        let s = aus[0].sps.clone().unwrap();
        let get = |n: &str| sps.iter().find(|(k, _)| k == n).map(|(_, v)| *v);
        assert_eq!(get("profile_idc"), Some(i64::from(s.profile_idc)), "{name}");
        assert_eq!(get("level_idc"), Some(i64::from(s.level_idc)), "{name}");
        assert_eq!(
            get("pic_width_in_mbs_minus1"),
            Some(i64::from(s.pic_width_in_mbs) - 1),
            "{name}"
        );
        assert_eq!(
            get("pic_height_in_map_units_minus1"),
            Some(i64::from(s.pic_height_in_map_units) - 1),
            "{name}"
        );
        assert_eq!(
            get("frame_mbs_only_flag"),
            Some(i64::from(s.frame_mbs_only)),
            "{name}"
        );
        assert_eq!(
            get("max_num_ref_frames"),
            Some(i64::from(s.max_num_ref_frames)),
            "{name}"
        );
        if let Some((n, ts)) = s.timing() {
            assert_eq!(get("num_units_in_tick"), Some(i64::from(n)), "{name}");
            assert_eq!(get("time_scale"), Some(i64::from(ts)), "{name}");
        }
    }
}

#[test]
#[ignore = "needs ffprobe"]
fn output_order_and_scan_match_ffprobe() {
    let Some(t) = tools() else { return };
    for (name, path, data) in streams(&t) {
        if name.contains("PAFF") {
            // fake slice data: FFmpeg's decoder cannot decode it
            continue;
        }
        let out = Command::new(&t.ffprobe)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-show_entries",
                "frame=pict_type,interlaced_frame,top_field_first",
                "-of",
                "csv=p=0",
            ])
            .arg(&path)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let frames: Vec<Vec<&str>> = text
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| l.split(',').collect())
            .collect();
        let aus = common::assemble(&data);
        let keys: Vec<OrderKey> = aus.iter().map(|a| OrderKey::of(a).unwrap()).collect();
        let order = order_run(&keys);
        let mine: Vec<String> = order
            .output_order
            .iter()
            .map(|&i| aus[i].picture.as_ref().unwrap().slice_types.letters())
            .collect();
        let theirs: Vec<String> = frames.iter().map(|f| f[0].to_string()).collect();
        println!("{name}: {}", theirs.join(""));
        assert_eq!(mine, theirs, "{name}: output order of picture types");
        let interlaced = aus
            .iter()
            .any(|a| a.picture.as_ref().unwrap().structure != tb_h264::au::PictureStructure::Frame);
        let ff_interlaced = frames.iter().any(|f| f.get(1) == Some(&"1"));
        assert_eq!(interlaced, ff_interlaced, "{name}: interlaced");
    }
}

#[test]
#[ignore = "needs ffprobe"]
fn written_captions_and_afd_are_read_by_ffmpeg() {
    let Some(t) = tools() else { return };
    let mut aus = common::au_nals(&common::read("sd_ibbp_hrd.264"));
    let mut cc = vec![[0x04u8, 0x94, 0x2C], [0x01, 0x80, 0x80]];
    while cc.len() < 20 {
        cc.push([0x02, 0, 0]);
    }
    let cc_payload = tb_h264::write::t35_cc_data(&cc, true).unwrap();
    let afd = tb_h264::write::t35_afd(Some(0b1001)).unwrap();
    for au in aus.iter_mut() {
        let i = au
            .iter()
            .position(|n| matches!(n[0] & 0x1F, 1 | 5))
            .unwrap();
        au.insert(i, tb_h264::write::sei_nal(&[(4, &cc_payload), (4, &afd)]));
    }
    let path = t.scratch.join("captions.264");
    std::fs::write(&path, join(&aus)).unwrap();
    let out = Command::new(&t.ffprobe)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-show_frames",
            "-show_entries",
            "frame_side_data=side_data_type,active_format",
            "-of",
            "flat",
        ])
        .arg(&path)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let cc_frames = text.matches("ATSC A53 Part 4 Closed Captions").count();
    let afd_frames = text.matches("active_format=9").count();
    println!("{cc_frames} frames with captions, {afd_frames} with AFD 9");
    assert_eq!(cc_frames, 45);
    assert_eq!(afd_frames, 45);
}
