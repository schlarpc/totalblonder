//! Film-mode programs through encoder session switches, offline: the server's own switches
//! (the experiment's `switch_every_s`, the step-down machinery) on a film-mode MPEG-2 program and,
//! where the encoder worker is built, a film-mode H.264 program, with captions from the
//! subtitle file of their live file input.
//! The carrier is read back: pictures go on to the end of the run, every presentation time is
//! on the field grid, the fields alternate in display order through every switch (H.262
//! §7.12, H.264 §D.2.3), and a caption cued after the switches reads back.
//!
//! Offline the live input is a synthetic film source (23.976 pictures a second, as an input
//! whose id ends in `24p` plays, `live::run_synthetic`): the programs show the slate, which film mode codes as pictures of three fields (a still), until the input is cut
//! to 3 s after it starts; the switches fall on either field parity, on the slate and on the
//! input. A film source's 3:2 cadence at every kind of switch is covered by the hub's unit
//! tests (`totalblonder::video` `film_tests`) and `tb_timeline::film`'s.
//!
//! Until 2026-12-01 a film-mode program's new session gave its pictures the presentation times
//! of the program's start: the mux refused them, and the program showed nothing after its
//! first switch (repeats of its last picture, with the guarantee of SPEC §6.6).
//!
//! The MPEG-2 encoder on the reference kernels codes about a second of this stream in 30 s,
//! so the test is not run by default: `cargo test --release -p totalblonder --test film --
//! --ignored`, with `TB_FILM_TEST_GPU=hip` (or `cuda`) to encode on a card, and
//! `TB_ENCWORKER` for the H.264 program.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stderr,
    reason = "tests"
)]

mod common;

use std::time::Duration;

use common::{Pes, demux, worker};
use tb_h264::au::{AccessUnit, Assembler};
use tb_h264::nal::{Nal, split_annex_b};

/// The field of the grid from `first` that `pts` is at: a field at 29.97 frames/s is 1501.5
/// ticks of 90 kHz, so presentation times are rounded, to within a tick (the mux's repeats
/// are timed on the 27 MHz clock from a time stamp already rounded).
fn on_field_grid(pts: i64, first: i64) -> Option<u64> {
    let d = pts - first;
    let u = (d * 2 + 1501) / 3003;
    let at = |u: i64| u * 3003 / 2;
    ((at(u) - d).abs() <= 1).then_some(u as u64)
}

/// One picture in display order: presentation time, fields, first field top.
#[derive(Debug, Clone, Copy)]
struct Shown {
    pts: i64,
    fields: u8,
    top: bool,
}

/// The display order checks: the fields alternate through every picture, every presentation
/// time is on the field grid, and the gaps in display time (between sessions without a fill)
/// are whole frame periods. Returns the gaps, in fields.
fn check_display(pid: u16, mut pics: Vec<Shown>) -> Vec<u64> {
    pics.sort_by_key(|p| p.pts);
    let first = pics[0].pts;
    let mut gaps = Vec::new();
    let mut end: Option<(u64, bool)> = None;
    for (k, p) in pics.iter().enumerate() {
        let near = &pics[k.saturating_sub(3)..(k + 2).min(pics.len())];
        let u = on_field_grid(p.pts, first)
            .unwrap_or_else(|| panic!("PID {pid:#x}: PTS {} off the field grid", p.pts));
        if let Some((e, last_top)) = end {
            assert!(
                u >= e,
                "PID {pid:#x}: PTS {} overlaps the picture before: {near:?}",
                p.pts
            );
            assert!(
                (u - e).is_multiple_of(2),
                "PID {pid:#x}: PTS {}: a gap of {} fields",
                p.pts,
                u - e
            );
            if u > e {
                gaps.push(u - e);
            }
            assert_ne!(
                p.top, last_top,
                "PID {pid:#x}: PTS {}: the first field repeats the parity of the last one: {near:?}",
                p.pts
            );
        }
        let last_top = if p.fields == 3 { p.top } else { !p.top };
        end = Some((u + u64::from(p.fields), last_top));
    }
    gaps
}

/// The MPEG-2 pictures of a PID (picture_coding_extension: top_field_first,
/// repeat_first_field), the sequences, and CEA-608 field 1 of the captions in display order.
fn mpeg2(pes: &[Pes]) -> (Vec<Shown>, usize, String) {
    let mut pics = Vec::new();
    let mut sequences = 0;
    let mut cc: Vec<(i64, u8)> = Vec::new();
    for p in pes {
        let d = &p.data;
        let mut i = 0;
        while i + 4 < d.len() {
            if d[i..i + 3] != [0, 0, 1] {
                i += 1;
                continue;
            }
            match d[i + 3] {
                0xB3 => sequences += 1,
                0xB5 if d.get(i + 4).is_some_and(|b| b >> 4 == 8) && i + 9 <= d.len() => {
                    let flags = d[i + 7];
                    pics.push(Shown {
                        pts: p.pts,
                        fields: if flags & 0x02 != 0 { 3 } else { 2 },
                        top: flags & 0x80 != 0,
                    });
                }
                // ATSC A/53 Part 4 cc_data(): 'GA94', type 3
                0xB2 if d[i + 4..].starts_with(b"GA94\x03") && i + 11 <= d.len() => {
                    let n = usize::from(d[i + 9] & 0x1F);
                    for k in 0..n {
                        let at = i + 11 + 3 * k;
                        let Some(t) = d.get(at..at + 3) else { break };
                        // cc_valid, cc_type 0 (field 1)
                        if t[0] & 0x07 == 0x04 {
                            cc.extend([(p.pts, t[1]), (p.pts, t[2])]);
                        }
                    }
                }
                _ => {}
            }
            i += 4;
        }
    }
    cc.sort_by_key(|c| c.0);
    let text = shown_cc1(cc.iter().map(|c| c.1));
    (pics, sequences, text)
}

/// CEA-608 field 1 bytes (in pairs, display order) read as a receiver reads CC1: each text it
/// shows, a line each. (Not the printable bytes run together: a pop-on load may carry the
/// caption before's EDM between its characters, since EDM acts on displayed memory and the
/// load on non-displayed memory, CTA-608-E B.8.3, and the captioner places fixed codes first
/// and the load around them, `tb_captions::schedule`.)
fn shown_cc1(bytes: impl Iterator<Item = u8>) -> String {
    let bytes: Vec<u8> = bytes.collect();
    let mut d = tb_captions::cea608::decode::Decoder::new(tb_captions::cea608::Channel::Cc1);
    let mut shown = Vec::new();
    for p in bytes.as_chunks::<2>().0 {
        if d.feed(*p) {
            shown.push(d.text().trim().to_owned());
        }
    }
    shown.join("\n")
}

/// The H.264 pictures of a PID (pic_struct of the picture timing SEI, H.264 Table D-1), the
/// IDR pictures, and CEA-608 field 1 of the captions in display order.
fn h264(pes: &[Pes]) -> (Vec<Shown>, usize, String) {
    let mut asm = Assembler::new();
    let mut aus: Vec<AccessUnit> = Vec::new();
    for p in pes {
        let (nals, _) = split_annex_b(&p.data);
        for n in nals {
            if let Ok(n) = Nal::new(n.to_vec()) {
                aus.extend(asm.push(n));
            }
        }
    }
    aus.extend(asm.finish());
    assert_eq!(aus.len(), pes.len(), "one access unit per PES");
    let mut pics = Vec::new();
    let mut idr = 0;
    let mut cc: Vec<(i64, u8)> = Vec::new();
    for (a, p) in aus.iter().zip(pes) {
        idr += usize::from(a.picture.as_ref().is_some_and(|p| p.idr));
        let ps = a.sei.pic_timing.as_ref().and_then(|t| t.pic_struct);
        let (fields, top) = match ps {
            Some(3) => (2, true),
            Some(4) => (2, false),
            Some(5) => (3, true),
            Some(6) => (3, false),
            other => panic!("pic_struct {other:?} in a 480i film stream"),
        };
        pics.push(Shown {
            pts: p.pts,
            fields,
            top,
        });
        for c in a.sei.captions() {
            for x in &c.constructs {
                if x.valid && x.cc_type == 0 {
                    cc.extend([(p.pts, x.data[0]), (p.pts, x.data[1])]);
                }
            }
        }
    }
    cc.sort_by_key(|c| c.0);
    let text = shown_cc1(cc.iter().map(|c| c.1));
    (pics, idr, text)
}

/// The captions, on the live input's clock: it is cut to 3 s after it starts
/// (`source::FallbackTimes::promote_after`).
const SUBS: &str = "1\n00:00:04,300 --> 00:00:05,100\nBefore\n\n\
                    2\n00:00:05,600 --> 00:00:06,600\nAfter the switches\n";

/// Film-mode programs switched every 1.5 s for 9 s: their pictures go on to the end, on the
/// field grid, with the fields alternating through every switch, and the captions go on.
#[test]
#[ignore = "slow on the reference kernels (3 minutes): run by hand, see the module documentation"]
fn film_programs_keep_going_through_switches() {
    let h264_worker = worker().filter(|w| {
        tb_encoder_client::EncoderPool::new(tb_encoder_client::EncoderConfig::new(w))
            .map_err(|e| {
                let why = format!("H.264 program skipped: {e}");
                assert!(
                    std::env::var_os("TB_ALLOW_SKIP").is_some(),
                    "this test cannot run here: {why} (TB_ALLOW_SKIP=1 lets it skip)"
                );
                eprintln!("SKIPPED, NOT A PASS: {why}")
            })
            .is_ok()
    });
    if h264_worker.is_none() {
        {
            let why = String::from("H.264 program skipped: no tb-encworker (set TB_ENCWORKER)");
            assert!(
                std::env::var_os("TB_ALLOW_SKIP").is_some(),
                "this test cannot run here: {why} (TB_ALLOW_SKIP=1 lets it skip)"
            );
            eprintln!("SKIPPED, NOT A PASS: {why}")
        };
    }
    let dir = tempfile::tempdir().unwrap();
    let subs = dir.path().join("subs.srt");
    std::fs::write(&subs, SUBS).unwrap();
    let out = dir.path().join("out");
    let program = |n: u16, id: &str, codec: &str| {
        format!(
            "[[carrier.program]]\nnumber = {n}\nid = \"{id}\"\nshort_name = \"{id}\"\n\
             virtual_channel = \"20.{n}\"\nsource_id = {n}\nlive_input = \"f24p\"\n\
             video = {{ format = \"480i\", codec = \"{codec}\", max_kbps = 4000, film = true, \
             raster = \"format\", aspect = \"4:3\" }}\n\
             audio = [ {{ rate_kbps = 192 }} ]\n\
             captions = {{ from = \"input_subtitles\" }}\n"
        )
    };
    let gpu = std::env::var("TB_FILM_TEST_GPU").unwrap_or_else(|_| "ref".into());
    // (the card for the whole test: several processes on it at once stall it)
    let _card = common::card(gpu != "ref");
    let mut text = format!(
        "[tuning.gpu]\nkind = \"{gpu}\"\n[control]\nbind = \"127.0.0.1:0\"\n[statmux]\nenabled = false\n\
         [[input.file]]\nid = \"f24p\"\npath = \"{d}/f.ts\"\nsubtitles = [ {{ path = \"{s}\" }} ]\n\
         [[carrier]]\nid = 1\ndestination = \"file:{d}/c1.ts\"\n{m}",
        d = dir.path().display(),
        s = subs.display(),
        m = program(1, "m", "mpeg2"),
    );
    let mut services = vec!["\"m\""];
    if h264_worker.is_some() {
        text.push_str(&program(2, "h", "h264"));
        services.push("\"h\"");
    }
    let mut plant = totalblonder::config::load(&text).unwrap();
    // (the switches on a schedule: an experiment, from its own file, GUIDE §13)
    plant.experiment = totalblonder::config::load_experiment(
        &format!(
            "services = [{}]\nswitch_every_s = 1.5\n",
            services.join(", ")
        ),
        &plant,
    )
    .unwrap();
    // (frame 0 is presented after the start's preamble, SPEC §5.6)
    let p0_s = totalblonder::runtime::StartTimes::of(&plant).p0 as f64 / 27e6;
    let tel = tb_telemetry::init(&tb_telemetry::Config::default()).unwrap();
    let seconds = 9.0;
    totalblonder::runtime::run(
        plant,
        totalblonder::runtime::Mode::Offline {
            duration: Duration::from_secs_f64(seconds),
            dir: out.clone(),
            unix0: None,
            synthetic_inputs: true,
        },
        &tel,
    )
    .unwrap();
    let ts = std::fs::read(out.join("carrier-1.ts")).unwrap();
    // tb-ts-verify: nothing at S1 to S3, but for the end of the run: the H.264 program's last
    // pictures are still in the worker when the run stops, so its PID has no PTS for its last
    // few hundred ms (PTS-REPETITION, TR 101 290 2.5, in the last second)
    let report = tb_ts_verify::check(
        &ts,
        &tb_ts_verify::Options {
            rate: Some(38_600_000.0),
            ..tb_ts_verify::Options::default()
        },
    );
    let last_s = (ts.len() as f64 * 8.0 / 38_600_000.0) - 1.0;
    let bad: Vec<String> = report
        .findings
        .iter()
        .filter(|f| f.rule.info().severity <= tb_ts_verify::Severity::S3)
        .filter(|f| !(f.rule.info().id == "PTS-REPETITION" && f.time.is_some_and(|t| t >= last_s)))
        .map(tb_ts_verify::Finding::line)
        .collect();
    assert!(bad.is_empty(), "tb-ts-verify:\n{}", bad.join("\n"));
    // the pictures are presented from frame 0 (`p0_s`) to the end of the run
    let end_90k = |pics: &[Shown]| {
        let first = pics.iter().map(|p| p.pts).min().unwrap();
        let last = pics.iter().map(|p| p.pts).max().unwrap();
        (last - first) as f64 / 90_000.0
    };
    let want_s = seconds - p0_s - 0.5;
    // MPEG-2: the switch fill bridges every switch, so display time has no gap
    let pes = demux(&ts, 0x31);
    let es: Vec<u8> = pes.iter().flat_map(|p| p.data.iter().copied()).collect();
    let report = tb_m2v_verify::verify(
        &es,
        &tb_m2v_verify::Options {
            profile: tb_m2v_verify::Profile::Scte43Qam256,
            ..tb_m2v_verify::Options::default()
        },
    );
    let s123: u64 = [
        tb_m2v_verify::Severity::S1,
        tb_m2v_verify::Severity::S2,
        tb_m2v_verify::Severity::S3,
    ]
    .into_iter()
    .map(|s| report.count_severity(s))
    .sum();
    assert_eq!(
        s123,
        0,
        "tb-m2v-verify: {:?}",
        report
            .rules()
            .iter()
            .map(|r| r.info().id)
            .collect::<Vec<_>>()
    );
    let (pics, sequences, captions) = mpeg2(&pes);
    assert!(
        sequences >= 4,
        "MPEG-2: {sequences} sequences: the switches were made"
    );
    assert!(
        end_90k(&pics) >= want_s,
        "MPEG-2: pictures to {:.2} s of {want_s:.2}",
        end_90k(&pics)
    );
    let gaps = check_display(0x31, pics);
    assert!(gaps.is_empty(), "MPEG-2: display gaps {gaps:?}");
    assert!(captions.contains("Before"), "MPEG-2 captions: {captions:?}");
    assert!(
        captions.contains("After the switches"),
        "MPEG-2 captions: {captions:?}"
    );
    // H.264: the new session starts a few frame periods after the old one ends
    if h264_worker.is_some() {
        let pes = demux(&ts, 0x41);
        let (pics, idr, captions) = h264(&pes);
        assert!(idr >= 4, "H.264: {idr} IDR pictures");
        assert!(
            end_90k(&pics) >= want_s,
            "H.264: pictures to {:.2} s of {want_s:.2}",
            end_90k(&pics)
        );
        let gaps = check_display(0x41, pics);
        assert!(gaps.len() >= 3, "H.264: gaps at the switches {gaps:?}");
        assert!(captions.contains("Before"), "H.264 captions: {captions:?}");
        assert!(
            captions.contains("After the switches"),
            "H.264 captions: {captions:?}"
        );
    }
}

/// The run lengths (fields) of the pictures presented from `from_s` seconds after the first,
/// in display order.
fn fields_from(mut pics: Vec<Shown>, from_s: f64) -> Vec<u8> {
    pics.sort_by_key(|p| p.pts);
    let first = pics[0].pts;
    pics.iter()
        .filter(|p| (p.pts - first) as f64 / 90_000.0 >= from_s)
        .map(|p| p.fields)
        .collect()
}

/// Frame-rate conversion through the whole server (SPEC §5.4): a 25 frames/s input and a 50
/// fields/s one on 480i programs, offline. From 25p, a film-mode program's pictures (MPEG-2
/// repeat_first_field, H.264 pic_struct) are each shown for two or three fields, in the
/// cadence of `R = 2400/1001` (never two threes in a row, never three twos: 2,2,3,2,3 with a
/// three fewer every 1001 pictures), the fields alternating through them (H.262 §7.12, H.264
/// §D.2.3); a program without film mode codes those fields as frames. From 50i the program's
/// frames are made of its fields. The carrier passes `tb-ts-verify`, the MPEG-2 streams
/// `tb-m2v-verify` (SCTE 43 at 256-QAM), the H.264 stream the cable verifier.
#[test]
#[ignore = "slow on the reference kernels: run by hand, see the module documentation"]
fn inputs_at_25p_and_50i_are_shown_by_the_cadence() {
    let h264_worker = worker().filter(|w| {
        tb_encoder_client::EncoderPool::new(tb_encoder_client::EncoderConfig::new(w)).is_ok()
    });
    if h264_worker.is_none() {
        let why = "H.264 program skipped: no tb-encworker (set TB_ENCWORKER)";
        assert!(
            std::env::var_os("TB_ALLOW_SKIP").is_some(),
            "this test cannot run here: {why} (TB_ALLOW_SKIP=1 lets it skip)"
        );
        eprintln!("SKIPPED, NOT A PASS: {why}");
    }
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    let program = |n: u16, id: &str, input: &str, codec: &str, film: bool| {
        format!(
            "[[carrier.program]]\nnumber = {n}\nid = \"{id}\"\nshort_name = \"{id}\"\n\
             virtual_channel = \"20.{n}\"\nsource_id = {n}\nlive_input = \"{input}\"\n\
             video = {{ format = \"480i\", codec = \"{codec}\", max_kbps = 4000, film = {film}, \
             raster = \"format\", aspect = \"4:3\" }}\n\
             audio = [ {{ rate_kbps = 192 }} ]\n"
        )
    };
    let gpu = std::env::var("TB_FILM_TEST_GPU").unwrap_or_else(|_| "ref".into());
    let _card = common::card(gpu != "ref");
    let mut text = format!(
        "[tuning.gpu]\nkind = \"{gpu}\"\n[control]\nbind = \"127.0.0.1:0\"\n[statmux]\nenabled = false\n\
         [[input.file]]\nid = \"f25p\"\npath = \"{d}/f.ts\"\n\
         [[input.file]]\nid = \"f50i\"\npath = \"{d}/g.ts\"\n\
         [[carrier]]\nid = 1\ndestination = \"file:{d}/c1.ts\"\n{m}{i}{p}",
        d = dir.path().display(),
        m = program(1, "m", "f25p", "mpeg2", true),
        i = program(3, "i", "f50i", "mpeg2", false),
        p = program(4, "p", "f25p", "mpeg2", false),
    );
    if h264_worker.is_some() {
        text.push_str(&program(2, "h", "f25p", "h264", true));
    }
    let plant = totalblonder::config::load(&text).unwrap();
    let tel = tb_telemetry::init(&tb_telemetry::Config::default()).unwrap();
    let seconds = 11.0;
    totalblonder::runtime::run(
        plant,
        totalblonder::runtime::Mode::Offline {
            duration: Duration::from_secs_f64(seconds),
            dir: out.clone(),
            unix0: None,
            synthetic_inputs: true,
        },
        &tel,
    )
    .unwrap();
    let ts = std::fs::read(out.join("carrier-1.ts")).unwrap();
    let last_s = (ts.len() as f64 * 8.0 / 38_600_000.0) - 1.0;
    let report = tb_ts_verify::check(
        &ts,
        &tb_ts_verify::Options {
            rate: Some(38_600_000.0),
            ..tb_ts_verify::Options::default()
        },
    );
    let bad: Vec<String> = report
        .findings
        .iter()
        .filter(|f| f.rule.info().severity <= tb_ts_verify::Severity::S3)
        .filter(|f| !(f.rule.info().id == "PTS-REPETITION" && f.time.is_some_and(|t| t >= last_s)))
        .map(tb_ts_verify::Finding::line)
        .collect();
    assert!(bad.is_empty(), "tb-ts-verify:\n{}", bad.join("\n"));
    let m2v = |pid: u16| {
        let pes = demux(&ts, pid);
        let es: Vec<u8> = pes.iter().flat_map(|p| p.data.iter().copied()).collect();
        let report = tb_m2v_verify::verify(
            &es,
            &tb_m2v_verify::Options {
                profile: tb_m2v_verify::Profile::Scte43Qam256,
                ..tb_m2v_verify::Options::default()
            },
        );
        let s123: u64 = [
            tb_m2v_verify::Severity::S1,
            tb_m2v_verify::Severity::S2,
            tb_m2v_verify::Severity::S3,
        ]
        .into_iter()
        .map(|s| report.count_severity(s))
        .sum();
        assert_eq!(
            s123,
            0,
            "PID {pid:#x}: tb-m2v-verify: {:?}",
            report
                .rules()
                .iter()
                .map(|r| r.info().id)
                .collect::<Vec<_>>()
        );
        mpeg2(&pes).0
    };
    // the live input is on air from 3 s after it starts (`promote_after`) at a key frame,
    // after the start's preamble: from 5.5 s
    let cadence = |what: &str, fields: &[u8]| {
        assert!(fields.len() > 30, "{what}: {} pictures", fields.len());
        assert!(
            fields.iter().all(|&f| f == 2 || f == 3),
            "{what}: {fields:?}"
        );
        let s = fields
            .iter()
            .map(|f| char::from(b'0' + f))
            .collect::<String>();
        assert!(!s.contains("33") && !s.contains("222"), "{what}: {s}");
        let threes = fields.iter().filter(|&&f| f == 3).count() as f64 / fields.len() as f64;
        assert!(
            (0.3..0.5).contains(&threes),
            "{what}: {threes} of the pictures of three fields"
        );
    };
    let m = m2v(0x31);
    let gaps = check_display(0x31, m.clone());
    assert!(gaps.is_empty(), "MPEG-2: display gaps {gaps:?}");
    cadence("MPEG-2, 25p", &fields_from(m, 5.5));
    // without film mode: ordinary frames of two fields each, top first
    let p = m2v(0x61);
    assert!(
        fields_from(p, 5.5).iter().all(|&f| f == 2),
        "frames of two fields"
    );
    // 50i: frames of two fields
    let i = m2v(0x51);
    assert!(
        fields_from(i, 5.5).iter().all(|&f| f == 2),
        "frames of two fields"
    );
    if h264_worker.is_some() {
        let pes = demux(&ts, 0x41);
        let r = common::check_h264(&pes);
        assert!(r.bad.is_empty(), "H.264: {:?}", r.bad);
        let (pics, _, _) = h264(&pes);
        cadence("H.264, 25p", &fields_from(pics, 5.5));
    }
}
