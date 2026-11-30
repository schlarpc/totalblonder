//! E-AC-3: encoder → strict parser → reference decoder, with no external tools.
#![allow(
    clippy::print_stdout,
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "tests: the tables are the report, helpers fail the test"
)]

mod common;

use common::{Signal, encode_all_any, snr_db};
use tb_ac3::decode::ReferenceDecoder;
use tb_ac3::eac3::parse::{self, StreamType, parse_frame};
use tb_ac3::{
    AnyConfig, AnyEncoder, AudioCodingMode, AudioProduction, BitRate, BitstreamMode,
    CenterMixLevel, Config, Dialnorm, DolbySurroundMode, Eac3BitRate, Eac3Config,
    Eac3ConfigBuilder, Eac3Encoder, FRAME_SAMPLES, MixLevel, RoomType, SurroundMixLevel,
    eac3_silent_frame,
};

fn modes() -> [AudioCodingMode; 7] {
    [
        AudioCodingMode::Mono,
        AudioCodingMode::STEREO,
        AudioCodingMode::ThreeZero {
            center: Default::default(),
        },
        AudioCodingMode::TwoOne {
            surround: Default::default(),
        },
        AudioCodingMode::ThreeOne {
            center: Default::default(),
            surround: Default::default(),
        },
        AudioCodingMode::TwoTwo {
            surround: Default::default(),
        },
        AudioCodingMode::THREE_TWO,
    ]
}

fn rate(kbps: u32) -> Eac3BitRate {
    Eac3BitRate::from_kbps(kbps).unwrap()
}

/// Decodes a stream of frames of either syntax with the reference decoder.
fn decode_all(stream: &[u8], cfg: &AnyConfig) -> Vec<Vec<f32>> {
    let fb = cfg.frame_bytes();
    let mut dec = ReferenceDecoder::new(cfg.channels());
    let mut out = vec![Vec::new(); cfg.channels()];
    for frame in stream.chunks(fb) {
        match cfg {
            AnyConfig::Ac3(_) => {
                dec.decode_frame(&tb_ac3::parse::parse_frame(frame).unwrap(), &mut out)
            }
            AnyConfig::Eac3(_) => dec.decode_eac3_frame(&parse_frame(frame).unwrap(), &mut out),
            AnyConfig::Eac3SevenOne(_) => unimplemented!("7.1: see roundtrip_seven_one.rs"),
        }
    }
    out
}

fn roundtrip_snr(cfg: AnyConfig, signal: Signal, seconds: f64) -> Vec<f64> {
    let len = (seconds * 48_000.0) as usize;
    let input: Vec<Vec<f32>> = (0..cfg.channels())
        .map(|c| {
            if c == cfg.nfchans() {
                Signal::Sine(50.0, -10.0)
            } else {
                signal
            }
            .generate(len, c)
        })
        .collect();
    let stream = encode_all_any(cfg, &input);
    let decoded = decode_all(&stream, &cfg);
    input
        .iter()
        .zip(&decoded)
        .map(|(i, d)| snr_db(i, d, AnyEncoder::DELAY_SAMPLES))
        .collect()
}

#[test]
fn every_layout_and_a_spread_of_rates_make_valid_frames() {
    for kbps in [32, 40, 64, 96, 128, 192, 256, 384, 448, 640, 1024] {
        for mode in modes() {
            for lfe in [false, true] {
                let cfg = Eac3Config::new(mode, lfe, rate(kbps)).unwrap();
                let input: Vec<Vec<f32>> = (0..cfg.channels())
                    .map(|c| Signal::White(-10.0).generate(FRAME_SAMPLES * 2, c))
                    .collect();
                let stream = encode_all_any(cfg.into(), &input);
                assert_eq!(stream.len(), 3 * cfg.frame_bytes());
                for frame in stream.chunks(cfg.frame_bytes()) {
                    let h = parse::parse_header(frame).unwrap().bsi;
                    assert_eq!(h.bit_rate(), kbps * 1000);
                    assert_eq!((h.strmtyp, h.substreamid), (StreamType::Independent, 0));
                    assert_eq!((h.fscod, h.numblkscod, h.bsid), (0, 3, 16));
                    assert_eq!((h.acmod, h.lfeon, h.dialnorm), (mode.acmod(), lfe, 24));
                    let f = parse_frame(frame).unwrap();
                    // The optional tools are off and the stream says so.
                    assert!(f.audfrm.expstre && f.audfrm.bamode && f.audfrm.dithflage);
                    assert_eq!(f.audfrm.snroffststr, 0);
                }
            }
        }
    }
}

/// Half-kbit/s rates (an odd number of words) are legal E-AC-3 frames.
#[test]
fn odd_word_frames() {
    let r = Eac3BitRate::from_frame_words(385).unwrap();
    let cfg = Eac3Config::new(AudioCodingMode::STEREO, false, r).unwrap();
    let snr = roundtrip_snr(cfg.into(), Signal::Sine(1000.0, -10.0), 0.3);
    assert!(snr.iter().all(|&s| s > 40.0), "{snr:?}");
    assert_eq!(eac3_silent_frame(&cfg).len(), 770);
}

#[test]
fn silence_decodes_to_exact_zeros() {
    for mode in [
        AudioCodingMode::Mono,
        AudioCodingMode::STEREO,
        AudioCodingMode::THREE_TWO,
    ] {
        for lfe in [false, true] {
            let cfg = Eac3Config::new(mode, lfe, rate(192)).unwrap();
            let frame = eac3_silent_frame(&cfg);
            assert_eq!(frame.len(), cfg.frame_bytes());
            assert_eq!(AnyConfig::from(cfg).silent_frame(), frame);
            let parsed = parse_frame(&frame).unwrap();
            for blk in &parsed.blocks {
                assert!(blk.dithflag.iter().all(|d| !d), "dither on in silence");
                assert!(blk.coefs.iter().all(|c| c.iter().all(|&v| v == 0.0)));
            }
            let mut dec = ReferenceDecoder::new(cfg.channels());
            let mut out = vec![Vec::new(); cfg.channels()];
            dec.decode_eac3_frame(&parsed, &mut out);
            assert!(out.iter().all(|c| c.iter().all(|&v| v == 0.0)));
            let mut enc = Eac3Encoder::new(cfg);
            let z = [0.0f32; FRAME_SAMPLES];
            let refs: Vec<&[f32]> = (0..cfg.channels()).map(|_| &z[..]).collect();
            for _ in 0..3 {
                assert_eq!(enc.encode_frame(&refs).unwrap(), &frame[..]);
            }
        }
    }
}

#[test]
fn bsi_carries_the_configuration() {
    let b = Eac3ConfigBuilder {
        dialnorm: Dialnorm::new(27).unwrap(),
        bitstream_mode: BitstreamMode::Commentary,
        copyright: true,
        original: false,
        audio_production: Some(AudioProduction {
            mix_level: MixLevel::new(25).unwrap(),
            room_type: RoomType::SmallRoom,
        }),
        ..Eac3ConfigBuilder::new(
            AudioCodingMode::ThreeTwo {
                center: CenterMixLevel::Minus3Db,
                surround: SurroundMixLevel::Zero,
            },
            true,
            rate(384),
        )
    };
    let cfg = b.build().unwrap();
    let bsi = parse::parse_header(&eac3_silent_frame(&cfg)).unwrap().bsi;
    assert_eq!(
        (bsi.bsid, bsi.dialnorm, bsi.acmod, bsi.frmsiz),
        (16, 27, 7, 767)
    );
    let m = bsi.mixing.unwrap();
    assert_eq!(m.dmixmod, Some(0));
    assert_eq!(m.center, Some((4, 4)));
    assert_eq!(m.surround, Some((7, 7)));
    assert_eq!(
        (m.lfemixlevcod, m.pgmscl, m.extpgmscl, m.mixdef),
        (None, None, None, 0)
    );
    let i = bsi.info.unwrap();
    assert_eq!(i.bsmod, 5);
    assert!(i.copyright && !i.original);
    assert_eq!(i.audio_production, Some((25, 2, false)));
    assert_eq!(
        (i.dsurmod, i.dsurexmod, i.sourcefscod),
        (None, Some(0), Some(false))
    );

    let stereo = Eac3ConfigBuilder::new(
        AudioCodingMode::Stereo {
            surround: DolbySurroundMode::DolbySurround,
        },
        false,
        rate(96),
    )
    .build()
    .unwrap();
    let bsi = parse::parse_header(&eac3_silent_frame(&stereo))
        .unwrap()
        .bsi;
    assert!(bsi.mixing.is_none());
    assert_eq!(bsi.info.unwrap().dsurmod, Some(2));
}

#[test]
fn sine_round_trip_snr() {
    let cfg = Eac3Config::new(AudioCodingMode::STEREO, false, rate(192)).unwrap();
    for (f, l) in [(1000.0, -10.0), (100.0, -20.0), (5000.0, -6.0)] {
        let snr = roundtrip_snr(cfg.into(), Signal::Sine(f, l), 0.5);
        println!("E-AC-3 sine {f} Hz {l} dBFS: {snr:?}");
        assert!(snr.iter().all(|&s| s > 40.0), "{snr:?}");
    }
}

#[test]
fn noise_and_transients_round_trip() {
    let cfg = Eac3Config::new(AudioCodingMode::THREE_TWO, true, rate(384)).unwrap();
    for sig in [Signal::Pink(-20.0), Signal::Clicks, Signal::Sweep(-12.0)] {
        let snr = roundtrip_snr(cfg.into(), sig, 0.5);
        println!("E-AC-3 {}: {snr:?}", sig.name());
        assert!(snr.iter().all(|&s| s > 5.0), "{snr:?}");
    }
}

/// At the same rate E-AC-3 codes the same blocks as AC-3 with a few dozen more header bits
/// and no 5/8 rule, and one SNR offset per frame instead of per block: quality is within
/// about a decibel either way.
#[test]
fn quality_matches_ac3_at_the_same_rate() {
    for (mode, lfe, r) in [
        (AudioCodingMode::STEREO, false, BitRate::Kbps192),
        (AudioCodingMode::THREE_TWO, true, BitRate::Kbps384),
        (AudioCodingMode::Mono, false, BitRate::Kbps64),
    ] {
        let ac3 = Config::new(mode, lfe, r).unwrap();
        let eac3 = Eac3Config::new(mode, lfe, r.into()).unwrap();
        let sig = Signal::Pink(-20.0);
        let mean = |v: Vec<f64>| v.iter().take(mode.nfchans()).sum::<f64>() / mode.nfchans() as f64;
        let a = mean(roundtrip_snr(ac3.into(), sig, 0.5));
        let e = mean(roundtrip_snr(eac3.into(), sig, 0.5));
        println!(
            "{mode:?} {} kbit/s pink: AC-3 {a:.2} dB, E-AC-3 {e:.2} dB",
            r.kbps()
        );
        assert!((e - a).abs() < 1.5, "AC-3 {a} E-AC-3 {e}");
    }
}

#[test]
fn transients_use_short_blocks_and_switching_can_be_off() {
    let x = Signal::Clicks.generate(FRAME_SAMPLES * 10, 0);
    for switching in [true, false] {
        let cfg = Eac3ConfigBuilder {
            block_switching: switching,
            ..Eac3ConfigBuilder::new(AudioCodingMode::Mono, false, rate(96))
        }
        .build()
        .unwrap();
        let mut enc = Eac3Encoder::new(cfg);
        let mut short = 0;
        for f in x.chunks(FRAME_SAMPLES) {
            let frame = enc.encode_frame(&[f]).unwrap().to_vec();
            short += enc.last_stats().short_blocks;
            let p = parse_frame(&frame).unwrap();
            assert_eq!(p.audfrm.blkswe, switching);
            let parsed_short: usize = p
                .blocks
                .iter()
                .map(|b| b.blksw.iter().filter(|&&s| s).count())
                .sum();
            assert_eq!(parsed_short, enc.last_stats().short_blocks);
        }
        if switching {
            assert!(short >= 3, "{short} short blocks");
        } else {
            assert_eq!(short, 0);
        }
    }
}

/// The bit allocation fills the frame. With one SNR offset per frame, the last fine step moves
/// the allocation of every channel in every block at once (300–600 bits in 5.1 at 384 kbit/s),
/// and in small frames a step moves many bins at once: up to 10 % of the frame can be left as
/// aux filler (8.2 % measured, mono 64 kbit/s; 4.7 % in 5.1 at 384), where AC-3's per-block
/// offsets leave under 2 %. The offset is still the largest that fits (a unit test in
/// `encoder.rs` checks that one step more overflows). The quality cost is about 0.1 dB
/// (`quality_matches_ac3_at_the_same_rate`).
#[test]
fn frames_are_filled() {
    for (mode, lfe, kbps) in [
        (AudioCodingMode::STEREO, false, 192),
        (AudioCodingMode::THREE_TWO, true, 384),
        (AudioCodingMode::Mono, false, 64),
    ] {
        let cfg = Eac3Config::new(mode, lfe, rate(kbps)).unwrap();
        let mut enc = Eac3Encoder::new(cfg);
        let chans: Vec<Vec<f32>> = (0..cfg.channels())
            .map(|c| Signal::Pink(-12.0).generate(FRAME_SAMPLES * 8, c))
            .collect();
        for f in 0..8 {
            let refs: Vec<&[f32]> = chans
                .iter()
                .map(|c| &c[f * FRAME_SAMPLES..(f + 1) * FRAME_SAMPLES])
                .collect();
            enc.encode_frame(&refs).unwrap();
            let s = enc.last_stats();
            assert_eq!(s.skip_bytes, 0);
            assert!(
                s.aux_bits * 10 < s.frame_bits,
                "{mode:?} {kbps} frame {f}: {s:?}"
            );
        }
    }
}

/// One encoder type for both syntaxes: the same calls, the right frames.
#[test]
fn any_encoder_holds_either_syntax() {
    let ac3: AnyConfig = Config::new(AudioCodingMode::STEREO, false, BitRate::Kbps192)
        .unwrap()
        .into();
    let eac3: AnyConfig = Eac3Config::new(AudioCodingMode::STEREO, false, rate(192))
        .unwrap()
        .into();
    let x = Signal::Sine(440.0, -10.0).generate(FRAME_SAMPLES, 0);
    for cfg in [ac3, eac3] {
        let mut enc = AnyEncoder::new(cfg);
        assert_eq!(enc.config(), cfg);
        let frame = enc.encode_frame(&[&x, &x]).unwrap().to_vec();
        assert_eq!(frame.len(), 768);
        let info = tb_ac3::inspect::inspect(&frame).unwrap();
        assert_eq!(info.codec, cfg.codec());
        assert!(enc.encode_frame(&[&x]).is_err());
    }
}
