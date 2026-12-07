//! The decoder on real streams: the golden vectors (our encoder), dvd_like.m2v (mpeg2enc and
//! ffmpeg, interlaced and soft-telecined film), and every file of the directory named by
//! `TB_M2V_DECODE_STREAMS` (for example the ISO/IEC 13818-4 conformance bitstreams of the
//! FATE suite: sony-ct3.bs, tcela-6.bits, hhi_burst_422_short.bits, or transport streams).
//!
//! Without ffmpeg (the Nix sandbox) the decode is checked on its own: no syntax error, no
//! concealment, the frame count, and a digest of every picture pinned here. With ffmpeg as a
//! test-only oracle (never in the decoder or the server), the pictures are compared: our
//! IDCT and ffmpeg's are both within IEEE 1180 but not the same, so a P-chain drifts by a
//! sample or two; anything larger is a wrong prediction or a wrong coefficient.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

mod common;

use common::{compare, decode, digest, ffmpeg_decode, golden_streams, have_ffmpeg, pictures};

/// The drift two compliant IDCTs may show over a GOP: limits of the comparison with ffmpeg.
const MIN_MEAN_PSNR: f64 = 55.0;
const MIN_WORST_PSNR: f64 = 50.0;
const MAX_DIFF: u8 = 12;

fn frame_bytes(f: &tb_m2v_decode::Frame) -> usize {
    let (w, h) = (f.width as usize, f.height as usize);
    let c = match f.chroma_format {
        1 => w.div_ceil(2) * h.div_ceil(2),
        2 => w.div_ceil(2) * h,
        _ => w * h,
    };
    w * h + 2 * c
}

#[test]
fn golden_streams_decode_cleanly() {
    let mut lines = String::new();
    for (name, es) in golden_streams() {
        let au = {
            // one access unit per picture start code
            es.windows(4).filter(|w| *w == [0, 0, 1, 0]).count()
        };
        let (frames, st) = decode(&es, 1500);
        assert_eq!(st.syntax_errors, 0, "{name}");
        assert_eq!(st.concealed, 0, "{name}");
        assert_eq!(st.skipped, 0, "{name}");
        assert_eq!(frames.len(), au, "{name}: frames");
        // pushed whole, the same pictures
        let (whole, _) = decode(&es, es.len());
        assert_eq!(
            digest(&pictures(&frames)),
            digest(&pictures(&whole)),
            "{name}"
        );
        lines.push_str(&format!("{name} {:016x}\n", digest(&pictures(&frames))));
    }
    let pinned = include_str!("golden_digests.txt");
    if std::env::var_os("TB_SNAPSHOT_WRITE").is_some() {
        std::fs::write(
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden_digests.txt"),
            &lines,
        )
        .unwrap();
        return;
    }
    assert_eq!(pinned, lines, "the decoded pictures changed");
}

#[test]
fn golden_streams_match_ffmpeg() {
    if !have_ffmpeg() {
        return;
    }
    for (name, es) in golden_streams() {
        let (frames, _) = decode(&es, 4096);
        let ours = pictures(&frames);
        let theirs = ffmpeg_decode(&es, "mpegvideo", "yuv420p", frame_bytes(&frames[0]));
        assert_eq!(ours.len(), theirs.len(), "{name}: frame count");
        let (n, mean, worst, max) = compare(&ours, &theirs);
        eprintln!(
            "{name}: {n} frames, PSNR mean {mean:.2} worst {worst:.2}, largest difference {max}"
        );
        assert!(
            mean >= MIN_MEAN_PSNR && worst >= MIN_WORST_PSNR && max <= MAX_DIFF,
            "{name}: PSNR mean {mean:.2} worst {worst:.2}, largest difference {max}"
        );
    }
}

/// The caption constructs of each picture's user data (A/53 Part 4 §6.2.3) come out with its
/// frame, in display order: the encoder's golden cases with captions, whose frame `disp` was
/// submitted with the constructs `cc` (their first CEA-608 pair counts the frames), coded
/// with B-pictures (reordered) and, in `interlaced`, as interlaced frames.
#[test]
fn caption_data_comes_with_its_frame_in_display_order() {
    for case in ["cbr", "interlaced"] {
        let records = tb_golden::case(case).unwrap();
        let mut es = Vec::new();
        let mut submitted = Vec::new();
        for r in &records {
            match r.kind() {
                "au" if r.has("data") => es.extend(r.bytes("data").unwrap()),
                "submit" => {
                    let disp = usize::try_from(r.int("disp").unwrap()).unwrap();
                    assert_eq!(disp, submitted.len(), "{case}: frames submitted in order");
                    submitted.push(r.bytes("cc").unwrap());
                }
                _ => {}
            }
        }
        let (frames, st) = decode(&es, 1000);
        assert_eq!(st.skipped, 0);
        let got: Vec<Vec<u8>> = frames.into_iter().map(|f| f.cc_data).collect();
        assert!(submitted.iter().all(|c| !c.is_empty()), "{case}");
        assert_eq!(got, submitted, "{case}");
    }
}

const DVD: &[u8] = tb_golden::DVD_LIKE;

#[test]
fn dvd_like_decodes_cleanly() {
    let (frames, st) = decode(DVD, 2048);
    assert_eq!(st.syntax_errors, 0);
    assert_eq!(st.concealed, 0);
    assert_eq!(st.skipped, 0);
    let pics = DVD.windows(4).filter(|w| *w == [0, 0, 1, 0]).count();
    assert_eq!(frames.len(), pics);
    // soft telecine: progressive frames with repeat_first_field
    assert!(
        frames
            .iter()
            .any(|f| f.repeat_first_field && f.progressive_frame)
    );
    assert!(
        frames
            .iter()
            .any(|f| !f.progressive_frame && f.top_field_first)
    );
    assert_eq!(
        digest(&pictures(&frames)),
        0x2ab1_fb1b_03cb_a7e5,
        "the pictures changed"
    );
}

#[test]
fn dvd_like_matches_ffmpeg() {
    if !have_ffmpeg() {
        return;
    }
    let (frames, _) = decode(DVD, 2048);
    let ours = pictures(&frames);
    let theirs = ffmpeg_decode(DVD, "mpegvideo", "yuv420p", frame_bytes(&frames[0]));
    assert_eq!(ours.len(), theirs.len());
    let (n, mean, worst, max) = compare(&ours, &theirs);
    eprintln!(
        "dvd_like: {n} frames, PSNR mean {mean:.2} worst {worst:.2}, largest difference {max}"
    );
    assert!(mean >= MIN_MEAN_PSNR && worst >= MIN_WORST_PSNR && max <= MAX_DIFF);
}

/// Elementary streams of a transport stream file, through tb-tsin's demuxer (the player's).
fn video_of_ts(data: &[u8]) -> Vec<u8> {
    use tb_media::{CodecId, InputEvent};
    let mut d = tb_tsin::Demuxer::new(tb_tsin::DemuxConfig::default());
    d.push_bytes(data);
    d.flush();
    let mut video = None;
    let mut es = Vec::new();
    for ev in d.take_events() {
        match ev.event {
            InputEvent::Streams(s) => {
                video = s
                    .iter()
                    .find(|s| s.codec == CodecId::Mpeg2Video)
                    .map(|s| s.index);
            }
            InputEvent::Packet(p) if Some(p.stream) == video => es.extend_from_slice(&p.data),
            _ => {}
        }
    }
    es
}

#[test]
fn external_streams_match_ffmpeg() {
    let Some(dir) = std::env::var_os("TB_M2V_DECODE_STREAMS") else {
        eprintln!("TB_M2V_DECODE_STREAMS not set: no external streams");
        return;
    };
    if !have_ffmpeg() {
        return;
    }
    let mut failures = Vec::new();
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    entries.sort();
    for path in entries {
        let data = std::fs::read(&path).unwrap();
        let ts = data.first() == Some(&0x47) && data.get(188) == Some(&0x47);
        let es = if ts { video_of_ts(&data) } else { data };
        if es.is_empty() {
            continue;
        }
        let (frames, st) = decode(&es, 4096);
        let Some(first) = frames.first() else {
            failures.push(format!("{}: no frame", path.display()));
            continue;
        };
        let pix = if first.chroma_format == 2 {
            "yuv422p"
        } else {
            "yuv420p"
        };
        let ours = pictures(&frames);
        let theirs = ffmpeg_decode(&es, "mpegvideo", pix, frame_bytes(first));
        // a damaged picture is concealed differently by each decoder: compare the clean ones
        let (n, mean, worst, max) = compare(&ours, &theirs);
        eprintln!(
            "{}: {} frames (ffmpeg {}), {} concealed macroblocks, {} skipped; PSNR mean {mean:.2} worst {worst:.2}, largest difference {max}",
            path.display(),
            ours.len(),
            theirs.len(),
            st.concealed,
            st.skipped
        );
        if st.concealed == 0
            && st.skipped == 0
            && (ours.len() != theirs.len()
                || mean < MIN_MEAN_PSNR
                || worst < MIN_WORST_PSNR
                || max > MAX_DIFF)
        {
            failures.push(format!("{}: {n} frames compared, PSNR mean {mean:.2} worst {worst:.2}, largest difference {max}", path.display()));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
