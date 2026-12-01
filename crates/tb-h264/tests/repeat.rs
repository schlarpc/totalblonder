//! Repeats of the last picture ([`tb_h264::repeat`]) after every access unit of the fixture
//! streams: the repeats parse as the pictures they should be (P slices, frame_num after the
//! last reference picture, order counts after every picture so far, the field parity going
//! on), the stream resumes at its next IDR picture, and the verifier finds nothing in the
//! spliced stream that it did not find in the original.
//!
//! With `TB_H264_REPEAT_OUT` set to a directory, the spliced streams are written there for a
//! decoder (see `external.rs`, `repeats_decode_as_copies`).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "tests"
)]

mod common;

use std::collections::BTreeMap;

use common::{assemble, au_nals, read, rule_counts, verify};
use tb_h264::repeat::{RepeatMaker, RepeatTiming, has_idr};
use tb_h264::verify::Config;

/// The fixture cut after `cut` access units, repeats in place of the access units up to its
/// next IDR picture (on the same decoding time grid, as the mux puts them; four when no IDR
/// picture follows), then the stream again from that IDR picture. Returns the stream and the
/// repeats' indices in it.
pub fn splice(stream: &[u8], cut: usize) -> (Vec<u8>, std::ops::Range<usize>) {
    let aus = au_nals(stream);
    let bytes = |a: &Vec<Vec<u8>>| {
        let mut b = Vec::new();
        tb_h264::write::annex_b_access_unit(a.iter().map(|n| n.as_slice()), &mut b);
        b
    };
    let resume = aus
        .iter()
        .enumerate()
        .skip(cut)
        .find(|(_, a)| has_idr(&bytes(a)))
        .map(|(k, _)| k);
    let n = resume.map_or(4, |r| r - cut);
    let mut out = Vec::new();
    let mut maker = RepeatMaker::new();
    for au in &aus[..cut] {
        let b = bytes(au);
        maker.push(&b);
        out.extend_from_slice(&b);
    }
    let (num, den) = maker.frame_period().unwrap();
    let period = 27_000_000 * num / den;
    for _ in 0..n {
        let r = maker
            .repeat(RepeatTiming {
                dts_step: period,
                three: false,
            })
            .unwrap_or_else(|e| panic!("cut {cut}: {e}"));
        maker.push(&r);
        out.extend_from_slice(&r);
    }
    for au in &aus[resume.unwrap_or(aus.len())..] {
        out.extend_from_slice(&bytes(au));
    }
    (out, cut..cut + n)
}

fn check(name: &str) {
    let stream = read(name);
    let base = rule_counts(&verify(&stream, Config::default()));
    let total = assemble(&stream).len();
    for cut in 1..total {
        let (s, reps) = splice(&stream, cut);
        let aus = assemble(&s);
        let before: Vec<_> = aus[..reps.start].to_vec();
        let max_frame_num = before[0].sps.as_ref().unwrap().max_frame_num();
        let last_ref = before
            .iter()
            .rev()
            .find(|a| a.picture.as_ref().unwrap().nal_ref_idc != 0)
            .unwrap();
        let mut frame_num = last_ref.picture.as_ref().unwrap().frame_num;
        let since_idr = before.iter().rposition(|a| a.is_idr()).unwrap_or(0);
        let mut top = before[since_idr..]
            .iter()
            .filter_map(|a| a.picture.as_ref())
            .map(|p| p.poc.pic_order_cnt())
            .max()
            .unwrap();
        for (k, a) in aus[reps.clone()].iter().enumerate() {
            let p = a
                .picture
                .as_ref()
                .unwrap_or_else(|| panic!("{name} cut {cut}"));
            assert!(p.slice_types.p && !p.slice_types.i && !p.slice_types.b);
            assert!(!p.idr && p.nal_ref_idc != 0);
            frame_num = (frame_num + 1) % max_frame_num;
            assert_eq!(p.frame_num, frame_num, "{name} cut {cut} repeat {k}");
            assert!(p.poc.pic_order_cnt() > top, "{name} cut {cut} repeat {k}");
            top = p.poc.pic_order_cnt();
            assert!(
                a.problems.is_empty() && a.order_violations.is_empty(),
                "{name} cut {cut}: {:?}",
                a.problems
            );
        }
        // nothing the verifier did not find in the stream as it was
        let verdicts = verify(&s, Config::default());
        // (a cut after an anchor picture whose B pictures are not sent leaves a gap in the
        // output before that picture, at its own access unit: the cut's, not the repeats')
        let mut new: BTreeMap<&str, u64> = BTreeMap::new();
        for f in verdicts.iter().flat_map(|v| &v.findings) {
            let id = f.rule.info().id;
            let cut_gap = id == "SEI-OUTPUT-TIMING" && f.au < reps.start as u64;
            if !base.contains_key(id) && !cut_gap {
                *new.entry(id).or_default() += 1;
            }
        }
        if !new.is_empty() {
            common::print_findings(&verdicts);
        }
        assert!(new.is_empty(), "{name} cut {cut}: {new:?}");
        if let Some(dir) = std::env::var_os("TB_H264_REPEAT_OUT") {
            let p = std::path::PathBuf::from(dir).join(format!("{name}.cut{cut}.264"));
            std::fs::write(&p, &s).unwrap();
            std::fs::write(p.with_extension("n"), reps.len().to_string()).unwrap();
        }
    }
}

#[test]
fn cabac_ibbp_with_hrd() {
    check("sd_ibbp_hrd.264");
}

#[test]
fn cabac_mbaff_with_pic_struct() {
    check("hd1080i_mbaff.264");
}

#[test]
fn cabac_progressive_23976() {
    check("sd_23976p.264");
}

#[test]
fn cavlc_without_b_pictures() {
    check("hd720p_baseline.264");
}

#[test]
fn open_gop() {
    check("sd_opengop.264");
}

/// Every spliced stream decodes with FFmpeg's strict error detection, and each repeat is
/// the picture shown before it, pixel for pixel (framemd5 in output order). Needs `ffmpeg`
/// (or `FFMPEG`), which the Nix sandbox does not have:
///
/// ```text
/// nix shell --inputs-from . nixpkgs#ffmpeg -c \
///   nix develop -c cargo nextest run -p tb-h264 --test repeat --run-ignored only
/// ```
#[test]
#[ignore = "needs ffmpeg"]
fn repeats_decode_as_copies() {
    let ffmpeg = std::env::var_os("FFMPEG").unwrap_or_else(|| "ffmpeg".into());
    let dir = std::env::temp_dir().join(format!("tb-h264-repeat-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut checked = 0;
    for name in [
        "sd_ibbp_hrd.264",
        "hd1080i_mbaff.264",
        "sd_23976p.264",
        "hd720p_baseline.264",
        "sd_opengop.264",
    ] {
        let stream = read(name);
        for cut in 1..assemble(&stream).len() {
            let (s, reps) = splice(&stream, cut);
            let f = dir.join("s.264");
            std::fs::write(&f, &s).unwrap();
            let out = std::process::Command::new(&ffmpeg)
                .args(["-hide_banner", "-loglevel", "error", "-xerror"])
                .args(["-err_detect", "explode", "-i"])
                .arg(&f)
                .args(["-fps_mode", "passthrough", "-f", "framemd5", "-"])
                .output()
                .unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.success() && err.is_empty(),
                "{name} cut {cut}: {err}"
            );
            let md5: Vec<String> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter(|l| !l.starts_with('#'))
                .filter_map(|l| l.rsplit(',').next().map(|x| x.trim().to_string()))
                .collect();
            for k in reps.clone() {
                assert_eq!(md5[k], md5[reps.start - 1], "{name} cut {cut}: repeat {k}");
            }
            checked += 1;
        }
    }
    println!("{checked} spliced streams decoded");
}
