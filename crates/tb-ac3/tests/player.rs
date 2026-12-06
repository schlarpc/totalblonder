//! The player decoder ([`tb_ac3::player`]) against the reference decoder
//! ([`tb_ac3::decode::ReferenceDecoder`], the f64 transcription of A/52 §7.9.4 with the IFFT as
//! its defining sum), against the standard's downmix and dynamic range equations computed here
//! in f64, and on damaged streams.
//!
//! The streams are the encoder's own: AC-3 and E-AC-3, 1/0, 2/0 (rematrixing), 3/2 with LFE,
//! with transients that switch blocks, and 7.1 (whose 5.1 core the player plays). The player
//! runs without dither (`dither: false`), so that zero-bit mantissas are zero in both.
#![allow(
    clippy::print_stdout,
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "tests: the tables are the report, helpers fail the test"
)]

mod common;

use common::{Signal, encode_all, encode_all_any};
use tb_ac3::bits::{BitReader, BitSink, BitWriter};
use tb_ac3::decode::ReferenceDecoder;
use tb_ac3::eac3::parse::StreamType;
use tb_ac3::player::{
    Channel, Decoder, Drc, Options, Output, Status, dynrng_gain, stereo_coefficients,
};
use tb_ac3::{
    AnyConfig, AudioCodingMode, BitRate, CenterMixLevel, Config, Eac3BitRate, Eac3Config,
    Eac3SevenOneConfig, FRAME_SAMPLES, SurroundMixLevel, crc, inspect, parse,
};

/// The player's options for comparison with the reference: every channel, no dither, no DRC.
const EXACT: Options = Options {
    output: Output::Channels,
    drc: Drc::Off,
    dither: false,
};

/// Decodes a whole stream; returns the channels de-interleaved and the layout.
fn player(stream: &[u8], opts: Options) -> (Vec<Vec<f32>>, &'static [Channel]) {
    let mut d = Decoder::new(opts);
    d.push(stream);
    let mut out: Vec<Vec<f32>> = Vec::new();
    let mut layout: &'static [Channel] = &[];
    while let Some(o) = d.pull() {
        assert_eq!(o.status, Status::Decoded);
        if out.is_empty() {
            out = vec![Vec::new(); o.channels.len()];
            layout = o.channels;
        }
        for frame in o.samples.chunks_exact(o.channels.len()) {
            for (c, &s) in out.iter_mut().zip(frame) {
                c.push(s);
            }
        }
    }
    assert_eq!(d.stats().concealed, 0);
    (out, layout)
}

/// The reference decoder on every frame of the stream that a 5.1 decoder plays: AC-3 frames,
/// and E-AC-3 frames of independent substream 0.
fn reference(stream: &[u8]) -> Vec<Vec<f32>> {
    let mut out: Vec<Vec<f32>> = Vec::new();
    let mut dec: Option<ReferenceDecoder> = None;
    for f in inspect::frames(stream) {
        let f = f.unwrap();
        if f[5] >> 3 <= 8 {
            let p = parse::parse_frame(f).unwrap();
            let n = p.header.bsi.channels();
            let d = dec.get_or_insert_with(|| ReferenceDecoder::new(n));
            out.resize(n, Vec::new());
            d.decode_frame(&p, &mut out);
        } else {
            let p = tb_ac3::eac3::parse::parse_frame(f).unwrap();
            if p.header.bsi.strmtyp == StreamType::Dependent {
                continue;
            }
            let n = p.header.bsi.channels();
            let d = dec.get_or_insert_with(|| ReferenceDecoder::new(n));
            out.resize(n, Vec::new());
            d.decode_eac3_frame(&p, &mut out);
        }
    }
    out
}

/// Max absolute difference and SNR (dB) of `ours` against `reference`, over every channel.
fn agreement(ours: &[Vec<f32>], reference: &[Vec<f32>]) -> (f64, f64) {
    assert_eq!(ours.len(), reference.len());
    let (mut max, mut sig, mut err) = (0.0f64, 0.0f64, 0.0f64);
    for (a, b) in ours.iter().zip(reference) {
        assert_eq!(a.len(), b.len());
        for (&x, &y) in a.iter().zip(b) {
            let d = f64::from(x) - f64::from(y);
            max = max.max(d.abs());
            sig += f64::from(y).powi(2);
            err += d * d;
        }
    }
    (max, 10.0 * (sig / err.max(1e-300)).log10())
}

fn input(channels: usize, signal: Signal, frames: usize) -> Vec<Vec<f32>> {
    (0..channels)
        .map(|c| signal.generate(frames * FRAME_SAMPLES, c))
        .collect()
}

fn short_blocks(stream: &[u8]) -> usize {
    inspect::frames(stream)
        .map(|f| {
            let f = f.unwrap();
            let blocks = if f[5] >> 3 <= 8 {
                parse::parse_frame(f).unwrap().blocks
            } else {
                tb_ac3::eac3::parse::parse_frame(f).unwrap().blocks
            };
            blocks
                .iter()
                .map(|b| b.blksw.iter().filter(|&&s| s).count())
                .sum::<usize>()
        })
        .sum()
}

/// The agreement bound: f32 arithmetic against f64, on samples of at most about 1 (measured:
/// at most 2.4e-7 and at least 138.9 dB on these streams; 9.5e-7 with a +24 dB dynrng).
const MAX_ABS: f64 = 2e-6;
const MIN_SNR_DB: f64 = 130.0;

#[test]
fn agrees_with_the_reference_decoder() {
    let ac3 = |mode, lfe, kbps| {
        AnyConfig::Ac3(Config::new(mode, lfe, BitRate::from_kbps(kbps).unwrap()).unwrap())
    };
    let eac3 = |mode, lfe, kbps| {
        AnyConfig::Eac3(Eac3Config::new(mode, lfe, Eac3BitRate::from_kbps(kbps).unwrap()).unwrap())
    };
    let cases: Vec<(&str, AnyConfig, Signal)> = vec![
        (
            "AC-3 1/0 96",
            ac3(AudioCodingMode::Mono, false, 96),
            Signal::Pink(-15.0),
        ),
        (
            "AC-3 2/0 192",
            ac3(AudioCodingMode::STEREO, false, 192),
            Signal::Pink(-15.0),
        ),
        (
            "AC-3 2/0 192 clicks",
            ac3(AudioCodingMode::STEREO, false, 192),
            Signal::Clicks,
        ),
        (
            "AC-3 3/2+LFE 448",
            ac3(AudioCodingMode::THREE_TWO, true, 448),
            Signal::Pink(-15.0),
        ),
        (
            "AC-3 3/2+LFE 384 clicks",
            ac3(AudioCodingMode::THREE_TWO, true, 384),
            Signal::Clicks,
        ),
        (
            "AC-3 2/0 448 sweep",
            ac3(AudioCodingMode::STEREO, false, 448),
            Signal::Sweep(-3.0),
        ),
        (
            "E-AC-3 2/0 192",
            eac3(AudioCodingMode::STEREO, false, 192),
            Signal::Pink(-15.0),
        ),
        (
            "E-AC-3 2/0 96 clicks",
            eac3(AudioCodingMode::STEREO, false, 96),
            Signal::Clicks,
        ),
        (
            "E-AC-3 3/2+LFE 384",
            eac3(AudioCodingMode::THREE_TWO, true, 384),
            Signal::Pink(-15.0),
        ),
        (
            "E-AC-3 3/2+LFE 640 clicks",
            eac3(AudioCodingMode::THREE_TWO, true, 640),
            Signal::Clicks,
        ),
        (
            "E-AC-3 7.1 768 (5.1 core)",
            AnyConfig::Eac3SevenOne(Eac3SevenOneConfig::new(768).unwrap()),
            Signal::Pink(-15.0),
        ),
    ];
    println!("| stream | short blocks | max abs difference | SNR dB |");
    println!("|---|---|---|---|");
    let mut worst = (0.0f64, f64::INFINITY);
    for (name, cfg, signal) in cases {
        let x = input(cfg.channels(), signal, 24);
        let stream = encode_all_any(cfg, &x);
        let (ours, _) = player(&stream, EXACT);
        let theirs = reference(&stream);
        let (max, snr) = agreement(&ours, &theirs);
        let short = short_blocks(&stream);
        println!("| {name} | {short} | {max:.3e} | {snr:.1} |");
        if name.contains("clicks") {
            assert!(short > 0, "{name}: no block switching to test");
        }
        assert!(
            max <= MAX_ABS && snr >= MIN_SNR_DB,
            "{name}: {max:e}, {snr} dB"
        );
        worst = (worst.0.max(max), worst.1.min(snr));
    }
    println!("worst: max abs {:.3e}, SNR {:.1} dB", worst.0, worst.1);
}

/// Lo/Ro from the standard's equations (A/52 §7.8.2; one surround and a lone center at −3 dB,
/// §7.8.1), with clev and slev from Tables 5.9 and 5.10, scaled so that the larger sum of
/// coefficients is 1 (§7.8.1), computed here in f64 from the player's unmixed channels.
fn standard_loro(ch: &[Vec<f32>], layout: &[Channel], clev: f64, slev: f64) -> [Vec<f64>; 2] {
    let m3 = 0.5f64.sqrt();
    let has = |c| layout.contains(&c);
    let (cl, sl) = (clev, slev);
    let sum =
        1.0 + if has(Channel::C) && has(Channel::L) {
            cl
        } else {
            0.0
        } + if has(Channel::S) { m3 * sl } else { 0.0 }
            + if has(Channel::Ls) { sl } else { 0.0 };
    let k = if has(Channel::L) {
        1.0 / sum.max(1.0)
    } else {
        1.0
    };
    let get = |c: Channel, n: usize| -> f64 {
        layout
            .iter()
            .position(|&x| x == c)
            .map_or(0.0, |i| f64::from(ch[i][n]))
    };
    let n = ch[0].len();
    let mut lo = vec![0.0; n];
    let mut ro = vec![0.0; n];
    for i in 0..n {
        if !has(Channel::L) {
            // 1/0: C to both at −3 dB (§7.8.1, output_nfront 2, input_nfront 1).
            lo[i] = m3 * get(Channel::C, i);
            ro[i] = lo[i];
            continue;
        }
        let (l, c, r) = (get(Channel::L, i), get(Channel::C, i), get(Channel::R, i));
        let s = get(Channel::S, i);
        lo[i] = k * (l + cl * c + m3 * sl * s + sl * get(Channel::Ls, i));
        ro[i] = k * (r + cl * c + m3 * sl * s + sl * get(Channel::Rs, i));
    }
    [lo, ro]
}

#[test]
fn stereo_downmix_is_the_standards_lo_ro() {
    let clevs = [
        (CenterMixLevel::Minus3Db, 0.707),
        (CenterMixLevel::Minus4_5Db, 0.595),
        (CenterMixLevel::Minus6Db, 0.5),
    ];
    let slevs = [
        (SurroundMixLevel::Minus3Db, 0.707),
        (SurroundMixLevel::Minus6Db, 0.5),
        (SurroundMixLevel::Zero, 0.0),
    ];
    let mut modes = vec![
        (AudioCodingMode::Mono, 1.0, 1.0),
        (AudioCodingMode::STEREO, 1.0, 1.0),
    ];
    for (i, &(c, cv)) in clevs.iter().enumerate() {
        let (s, sv) = slevs[i];
        modes.push((AudioCodingMode::ThreeZero { center: c }, cv, 0.0));
        modes.push((AudioCodingMode::TwoOne { surround: s }, 0.0, sv));
        modes.push((
            AudioCodingMode::ThreeOne {
                center: c,
                surround: s,
            },
            cv,
            sv,
        ));
        modes.push((AudioCodingMode::TwoTwo { surround: s }, 0.0, sv));
        modes.push((
            AudioCodingMode::ThreeTwo {
                center: c,
                surround: s,
            },
            cv,
            sv,
        ));
    }
    let mut worst = 0.0f64;
    for (mode, clev, slev) in modes {
        for (lfe, eac3) in [(false, false), (true, false), (true, true)] {
            let cfg = if eac3 {
                AnyConfig::Eac3(
                    Eac3Config::new(mode, lfe, Eac3BitRate::from_kbps(384).unwrap()).unwrap(),
                )
            } else {
                AnyConfig::Ac3(Config::new(mode, lfe, BitRate::Kbps384).unwrap())
            };
            let x = input(cfg.channels(), Signal::Pink(-12.0), 6);
            let stream = encode_all_any(cfg, &x);
            let (all, layout) = player(&stream, EXACT);
            let (stereo, names) = player(
                &stream,
                Options {
                    output: Output::Stereo,
                    ..EXACT
                },
            );
            assert_eq!(names, &[Channel::L, Channel::R]);
            let want = standard_loro(&all, layout, clev, slev);
            for (got, want) in stereo.iter().zip(&want) {
                for (g, w) in got.iter().zip(want) {
                    worst = worst.max((f64::from(*g) - w).abs());
                }
            }
        }
    }
    println!("Lo/Ro: max difference from the f64 equations {worst:.3e}");
    assert!(worst < 1e-6, "{worst}");
}

#[test]
fn downmix_cannot_clip_full_scale_channels() {
    // Every coefficient set, every level: the coefficients of one output sum to at most 1.
    for acmod in 0..8u8 {
        for clev in [1.414f32, 1.189, 1.0, 0.841, 0.707, 0.595, 0.5, 0.0] {
            for slev in [0.841f32, 0.707, 0.595, 0.5, 0.0] {
                let m = stereo_coefficients(acmod, true, clev, slev);
                for side in 0..2 {
                    let s: f32 = m.iter().map(|c| c[side].abs()).sum();
                    assert!(s <= 1.0 + 1e-6, "acmod {acmod} {clev} {slev}: {s}");
                }
            }
        }
    }
    // End to end: 3/2 at −3 dB levels with every channel the same tone in phase near full
    // scale: the downmix peak is no higher than the channels' peak.
    let cfg = Config::new(
        AudioCodingMode::ThreeTwo {
            center: CenterMixLevel::Minus3Db,
            surround: SurroundMixLevel::Minus3Db,
        },
        true,
        BitRate::Kbps448,
    )
    .unwrap();
    let tone: Vec<f32> = (0..FRAME_SAMPLES * 8)
        .map(|n| (0.97 * (2.0 * std::f64::consts::PI * 997.0 * n as f64 / 48_000.0).sin()) as f32)
        .collect();
    let stream = encode_all(cfg, &vec![tone; 6]);
    let (all, _) = player(&stream, EXACT);
    let (stereo, _) = player(
        &stream,
        Options {
            output: Output::Stereo,
            ..EXACT
        },
    );
    let peak = |v: &[Vec<f32>]| v.iter().flatten().fold(0.0f32, |a, &b| a.max(b.abs()));
    let (pin, pout) = (peak(&all[..5]), peak(&stereo));
    println!("in-phase 3/2: channel peak {pin}, Lo/Ro peak {pout}");
    assert!(pout <= pin * (1.0 + 1e-5), "{pout} > {pin}");
    assert!(
        pout > 0.9 * pin,
        "normalization by the mode's own sum: {pout}"
    );
}

/// Rewrites an AC-3 stream with a dynrng word in every block where `codes` has one: each
/// block's dynrnge bit (after blksw and dithflag, A/52 Table 5.3) becomes 1 followed by the
/// 8-bit value. The frame grows to the next frame size code (zeros as aux data) and both CRCs
/// are sealed again.
fn with_dynrng(stream: &[u8], codes: &[Option<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    for f in inspect::frames(stream) {
        let f = f.unwrap();
        let p = parse::parse_frame(f).unwrap();
        let nf = p.header.bsi.nfchans();
        let code = p.header.syncinfo.frmsizecod + 2;
        let bytes = tb_ac3::tables::WORDS_PER_FRAME_48K[(code >> 1) as usize] as usize * 2;
        let mut buf = vec![0u8; bytes];
        let mut w = BitWriter::new(&mut buf);
        let mut r = BitReader::new(f);
        let copy = |r: &mut BitReader<'_>, w: &mut BitWriter<'_>, n: usize| {
            for _ in 0..n {
                w.put(1, r.get(1).unwrap());
            }
        };
        copy(&mut r, &mut w, 34);
        r.get(6).unwrap();
        w.put(6, code);
        copy(&mut r, &mut w, p.header.bits - 40);
        for (b, blk) in p.blocks.iter().enumerate() {
            assert_eq!(r.position(), blk.start_bit);
            copy(&mut r, &mut w, 2 * nf);
            assert_eq!(r.get(1).unwrap(), 0, "the encoder writes no dynrng");
            match codes[(i + b) % codes.len()] {
                Some(c) => {
                    w.put(1, 1);
                    w.put(8, u32::from(c));
                }
                None => w.put(1, 0),
            }
            let rest = blk.end_bit - r.position();
            copy(&mut r, &mut w, rest);
        }
        i += p.blocks.len();
        w.zero_fill_to(bytes * 8);
        w.finish();
        let p58 = tb_ac3::tables::words_five_eighths((bytes / 2) as u32) as usize * 2;
        crc::seal_frame(&mut buf, p58);
        out.extend_from_slice(&buf);
    }
    out
}

/// The gain of a dynrng code from A/52 Table 7.29 and §7.7.1.2, in f64: X0X1X2 is a signed
/// integer X giving (X + 1)·6.02 dB as arithmetic shifts, Y3..Y7 the fraction 0.1Y (binary).
fn table_7_29(code: u8) -> f64 {
    let x = i32::from(code >> 5);
    let x = if x >= 4 { x - 8 } else { x };
    let y = 0.5 + f64::from(code & 0x1f) / 64.0;
    2f64.powi(x + 1) * y
}

#[test]
fn dynamic_range_follows_dynrng_block_by_block() {
    let cfg = Config::new(AudioCodingMode::STEREO, false, BitRate::Kbps192).unwrap();
    let x = input(2, Signal::Pink(-20.0), 12);
    let stream = encode_all(cfg, &x);
    // Known values, some blocks without (the previous block's value holds; block 0 of a frame
    // without one is 0 dB, §7.7.1.2).
    let codes = [
        Some(0x00),
        Some(0x20),
        None,
        Some(0xe0),
        Some(0x7f),
        Some(0x80),
        Some(0x1f),
        None,
        None,
        Some(0xc5),
        Some(0x40),
        None,
        Some(0xff),
    ];
    let drc_stream = with_dynrng(&stream, &codes);
    assert_eq!(table_7_29(0x00), 1.0);
    assert!((20.0 * table_7_29(0x7f).log10() - 23.95).abs() < 0.01);
    assert!((20.0 * table_7_29(0x80).log10() + 24.08).abs() < 0.01);

    // The reference: the original stream's coefficients times each block's gain.
    let mut gains = Vec::new();
    let mut i = 0;
    for f in inspect::frames(&stream) {
        let p = parse::parse_frame(f.unwrap()).unwrap();
        let mut g = 1.0;
        for b in 0..p.blocks.len() {
            match codes[(i + b) % codes.len()] {
                Some(c) => g = table_7_29(c),
                None if b == 0 => g = 1.0,
                None => {}
            }
            gains.push(g);
        }
        i += p.blocks.len();
    }
    let mut reference = ReferenceDecoder::new(2);
    let mut want = vec![Vec::new(); 2];
    let mut blk = 0;
    for f in inspect::frames(&stream) {
        let p = parse::parse_frame(f.unwrap()).unwrap();
        for b in &p.blocks {
            let mut b = b.clone();
            for c in &mut b.coefs {
                for v in c.iter_mut() {
                    *v = (f64::from(*v) * gains[blk]) as f32;
                }
            }
            reference.decode_blocks(2, std::slice::from_ref(&b), &mut want);
            blk += 1;
        }
    }
    let (got, _) = player(
        &drc_stream,
        Options {
            drc: Drc::default(),
            ..EXACT
        },
    );
    let (max, snr) = agreement(&got, &want);
    println!("dynrng: max abs difference {max:.3e}, SNR {snr:.1} dB");
    assert!(max <= MAX_ABS && snr >= MIN_SNR_DB, "{max:e}, {snr} dB");

    // Line mode with no cut and no boost, and DRC off, play the program unchanged.
    let (plain, _) = player(&stream, EXACT);
    for drc in [
        Drc::Off,
        Drc::Line {
            cut: 0.0,
            boost: 0.0,
        },
    ] {
        let (got, _) = player(&drc_stream, Options { drc, ..EXACT });
        assert_eq!(got, plain, "{drc:?}");
    }
    // Partial compression (§7.7.1.2): the signed fraction scaled. Half the cut of −24.08 dB
    // (0x80, −128/128) is 0xc0 (−64/128), −12.04 dB.
    let half = Drc::Line {
        cut: 0.5,
        boost: 1.0,
    };
    assert_eq!(half.gain(0x80, None), dynrng_gain(0xc0));
    assert!((f64::from(half.gain(0x80, None)) - table_7_29(0xc0)).abs() < 1e-7);
    assert_eq!(half.gain(0x40, None), dynrng_gain(0x40));
}

/// Decodes `stream` pushed in pieces; returns the output frames with their status, and the
/// stats.
fn frames_of(stream: &[u8], piece: usize) -> (Vec<(Status, Vec<f32>)>, tb_ac3::player::Stats) {
    let mut d = Decoder::new(EXACT);
    let mut out = Vec::new();
    for chunk in stream.chunks(piece.max(1)) {
        d.push(chunk);
        while let Some(o) = d.pull() {
            out.push((o.status, o.samples.to_vec()));
        }
    }
    (out, d.stats())
}

#[test]
fn damage_is_concealed_and_skipped() {
    let cfg = Config::new(AudioCodingMode::STEREO, false, BitRate::Kbps192).unwrap();
    let stream = encode_all(cfg, &input(2, Signal::Pink(-15.0), 12));
    let fb = cfg.frame_bytes();
    let (clean, stats) = frames_of(&stream, stream.len());
    assert_eq!(stats.decoded as usize, stream.len() / fb);

    // Any cut of the bytes gives the same output.
    for piece in [1, 7, 500, 4096] {
        let (out, _) = frames_of(&stream, piece);
        assert_eq!(out, clean, "pieces of {piece}");
    }

    // Garbage before the first frame is passed over and counted.
    let mut g = vec![0x0b, 0x77, 0x12, 0x34, 0x00, 0x40, 1, 2, 3, 0x0b];
    g.extend_from_slice(&stream);
    let (out, stats) = frames_of(&g, 100);
    assert_eq!(out, clean);
    assert_eq!(stats.skipped_bytes, 10);

    // A damaged byte in frame 4: frame 4 is silence of its length, frame 5 starts from silence,
    // the rest is as before.
    let mut d = stream.clone();
    d[4 * fb + 300] ^= 0x10;
    let (out, stats) = frames_of(&d, 333);
    assert_eq!((stats.concealed, stats.resyncs), (1, 0));
    assert_eq!(out.len(), clean.len());
    assert!(matches!(out[4].0, Status::Concealed(_)));
    assert_eq!(out[4].1, vec![0.0; FRAME_SAMPLES * 2]);
    assert_eq!(
        out[5].1[512..],
        clean[5].1[512..],
        "blocks 1–5 of the next frame"
    );
    assert_eq!(out[6..], clean[6..]);

    // 300 bytes lost from the middle of frame 6: the decoder, locked, takes a frame's length
    // from frame 6's header (its rest and the start of frame 7), which fails its CRC and is
    // concealed; what follows is not a syncframe, so it searches, passes over the rest of
    // frame 7 (counted), and frame 8 starts from silence.
    let mut l = stream.clone();
    l.drain(6 * fb + 100..6 * fb + 400);
    let (out, stats) = frames_of(&l, 1000);
    assert_eq!((stats.resyncs, stats.concealed), (1, 1));
    assert_eq!(stats.skipped_bytes as usize, fb - 300);
    assert_eq!(out.len(), clean.len() - 1);
    assert_eq!(out[..6], clean[..6]);
    assert!(matches!(out[6].0, Status::Concealed(_)));
    assert_eq!(out[7].1[512..], clean[8].1[512..]);
    assert_eq!(out[8..], clean[9..]);
}

#[test]
fn seven_one_plays_the_core_and_counts_the_dependent_substream() {
    let cfg = AnyConfig::Eac3SevenOne(Eac3SevenOneConfig::new(768).unwrap());
    let x = input(8, Signal::Pink(-15.0), 6);
    let stream = encode_all_any(cfg, &x);
    let mut d = Decoder::new(Options::default());
    d.push(&stream);
    let mut n = 0;
    while let Some(o) = d.pull() {
        assert_eq!(o.channels, &[Channel::L, Channel::R]);
        assert_eq!(o.frames(), FRAME_SAMPLES);
        n += 1;
    }
    let s = d.stats();
    assert_eq!((s.decoded, s.ignored, s.concealed), (n, n, 0));
}

/// Damage that passes the CRC (bits flipped, then the CRCs sealed again) reaches the block
/// decoder itself: every frame decodes or is concealed, never a panic, and the output keeps
/// its length and stays finite.
#[test]
fn garbage_with_valid_crcs_never_panics() {
    let ac3 = Config::new(AudioCodingMode::THREE_TWO, true, BitRate::Kbps384).unwrap();
    let eac3 = Eac3Config::new(
        AudioCodingMode::STEREO,
        false,
        Eac3BitRate::from_kbps(192).unwrap(),
    )
    .unwrap();
    let mut rng = common::Rng::new(77);
    let (mut decoded, mut concealed) = (0, 0);
    for cfg in [AnyConfig::Ac3(ac3), AnyConfig::Eac3(eac3)] {
        let stream = encode_all_any(cfg, &input(cfg.channels(), Signal::Clicks, 4));
        let frames: Vec<Vec<u8>> = inspect::frames(&stream)
            .map(|f| f.unwrap().to_vec())
            .collect();
        let mut d = Decoder::new(Options::default());
        for trial in 0..3000 {
            let mut f = frames[trial % frames.len()].clone();
            let flips = 1 + (rng.uniform().abs() * 8.0) as usize;
            for _ in 0..flips {
                // After the frame size fields, so that the frame keeps its length.
                let bit = 48 + (rng.uniform().abs() * ((f.len() - 8) * 8) as f64) as usize;
                f[bit / 8] ^= 0x80 >> (bit % 8);
            }
            let n = f.len();
            if matches!(cfg, AnyConfig::Ac3(_)) {
                let p58 = tb_ac3::tables::words_five_eighths((n / 2) as u32) as usize * 2;
                crc::seal_frame(&mut f, p58);
            } else {
                crc::seal_whole_frame(&mut f);
            }
            if let Some(o) = d.decode_frame(&f) {
                assert_eq!(o.frames() % 256, 0);
                assert!(o.samples.iter().all(|s| s.is_finite()));
                match o.status {
                    Status::Decoded => decoded += 1,
                    Status::Concealed(_) => concealed += 1,
                }
            }
        }
    }
    println!("damaged frames with valid CRCs: {decoded} decoded, {concealed} concealed");
    assert!(concealed > 0);
}
