//! E-AC-3 7.1: encoder → access unit inspector and broadcast rules → strict parser → reference
//! decoder of both substreams, with no external tools.
#![allow(
    clippy::print_stdout,
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "tests: the tables are the report, helpers fail the test"
)]

mod common;

use common::{Signal, encode_all_any, snr_db};
use tb_ac3::broadcast::{self, ServiceType, Violation};
use tb_ac3::decode::ProgramDecoder;
use tb_ac3::eac3::parse::{StreamType, parse_frame, parse_header};
use tb_ac3::eac3::{SEVEN_ONE_CHANMAP, SEVEN_ONE_SURROUND_GAIN, split_seven_one_rate};
use tb_ac3::inspect::{self, Locations};
use tb_ac3::{
    AnyConfig, AnyEncoder, AudioCodingMode, BitstreamMode, Codec, ConfigError, Eac3BitRate,
    Eac3Config, Eac3SevenOneBuilder, Eac3SevenOneConfig, Eac3SevenOneEncoder, FRAME_SAMPLES,
    eac3_seven_one_silent_access_unit,
};

/// A different tone in each of the eight channels, so that a channel in the wrong place shows.
fn tones(len: usize) -> Vec<Vec<f32>> {
    [300.0, 450.0, 600.0, 750.0, 900.0, 1200.0, 1500.0, 60.0]
        .iter()
        .enumerate()
        .map(|(c, &f)| Signal::Sine(f, -12.0).generate(len, c))
        .collect()
}

/// Decodes a 7.1 stream with the reference decoder: both substreams (7.1) or independent
/// substream 0 alone (what a 5.1 decoder plays).
fn decode(stream: &[u8], both: bool) -> Vec<Vec<f32>> {
    let mut dec = ProgramDecoder::new();
    let mut out: Vec<Vec<f32>> = Vec::new();
    for au in inspect::access_units(stream) {
        let frames: Vec<_> = inspect::frames(au.unwrap())
            .map(|f| parse_frame(f.unwrap()).unwrap())
            .collect();
        let dependent = if both { frames.get(1) } else { None };
        let chans = dec.decode(&frames[0], dependent);
        out.resize(chans.len(), Vec::new());
        for (o, (_, pcm)) in out.iter_mut().zip(chans) {
            o.extend(pcm);
        }
    }
    out
}

/// The 5.1 downmix the independent substream should carry, in its order L, C, R, Ls, Rs, LFE.
fn downmix(x: &[Vec<f32>]) -> Vec<Vec<f32>> {
    let g = SEVEN_ONE_SURROUND_GAIN;
    let mix = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(p, q)| g * (p + q)).collect();
    vec![
        x[0].clone(),
        x[1].clone(),
        x[2].clone(),
        mix(&x[3], &x[5]),
        mix(&x[4], &x[6]),
        x[7].clone(),
    ]
}

#[test]
fn the_rate_split_rule() {
    // 5/9 of the words to the 5.1 downmix, rounded, the rest to the four surrounds: 768 kbit/s
    // is 426.5 + 341.5 kbit/s.
    for (kbps, core, ext) in [
        (768, 853, 683),
        (1024, 1138, 910),
        (640, 711, 569),
        (64, 64, 64),
        (2048, 2048, 2048),
    ] {
        let (c, e) = split_seven_one_rate(kbps * 2).unwrap();
        assert_eq!((c.frame_words(), e.frame_words()), (core, ext), "{kbps}");
        assert_eq!(c.frame_words() + e.frame_words(), kbps * 2);
    }
    // Near the top, the core is held to one frame's 2048 words.
    let (c, e) = split_seven_one_rate(4000).unwrap();
    assert_eq!((c.frame_words(), e.frame_words()), (2048, 1952));
    assert!(split_seven_one_rate(127).is_err());
    assert!(split_seven_one_rate(4097).is_err());
}

#[test]
fn configuration_rules() {
    let cfg = Eac3SevenOneConfig::new(768).unwrap();
    assert_eq!(cfg.channels(), 8);
    assert_eq!(cfg.access_unit_bytes(), 1536 * 2);
    assert_eq!(cfg.bps(), 768_000);
    assert_eq!(cfg.core().chanmap(), None);
    assert_eq!(cfg.extension().chanmap(), Some(SEVEN_ONE_CHANMAP));
    assert_eq!(
        (cfg.extension().coding_mode().acmod(), cfg.extension().lfe()),
        (6, false)
    );
    let any = AnyConfig::from(cfg);
    assert_eq!(
        (any.codec(), any.channels(), any.nfchans()),
        (Codec::Eac3, 8, 7)
    );
    assert_eq!((any.frame_bytes(), any.bit_rate_bps()), (3072, 768_000));
    assert_eq!(any.coding_mode().acmod(), 7);
    // The core must be 3/2 with LFE, complete main.
    let mut b = Eac3SevenOneBuilder::new(768).unwrap();
    b.core.lfe = false;
    assert!(matches!(b.build(), Err(ConfigError::SevenOneCore { .. })));
    let mut b = Eac3SevenOneBuilder::new(768).unwrap();
    b.core.coding_mode = AudioCodingMode::STEREO;
    assert!(matches!(b.build(), Err(ConfigError::SevenOneCore { .. })));
    let mut b = Eac3SevenOneBuilder::new(768).unwrap();
    b.core.bitstream_mode = BitstreamMode::VisuallyImpaired;
    assert!(matches!(b.build(), Err(ConfigError::SevenOneService(_))));
    assert!(Eac3SevenOneConfig::new(63).is_err());
    assert!(Eac3SevenOneConfig::new(2049).is_err());
    assert!(Eac3SevenOneConfig::new(64).is_ok());
    assert!(Eac3SevenOneConfig::new(2048).is_ok());
}

/// Every access unit: two frames, CRCs, A/52 substream order, the service type 7 rules, the
/// fields of the dependent substream, and every frame parsed to its last mantissa.
#[test]
fn access_units_are_valid_7_1() {
    for kbps in [64, 192, 384, 640, 768, 1024, 1536, 2048] {
        let cfg = Eac3SevenOneConfig::new(kbps).unwrap();
        let x: Vec<Vec<f32>> = (0..8)
            .map(|c| Signal::Pink(-14.0).generate(FRAME_SAMPLES * 3, c))
            .collect();
        let stream = encode_all_any(cfg.into(), &x);
        let aus: Vec<&[u8]> = inspect::access_units(&stream).map(Result::unwrap).collect();
        assert_eq!(aus.len(), 4);
        for au in aus {
            assert_eq!(au.len(), cfg.access_unit_bytes());
            let info = inspect::inspect_access_unit(au).unwrap();
            assert_eq!(info.frames().len(), 2);
            assert_eq!(info.bit_rate(), kbps * 1000);
            let program = info.program(0).unwrap();
            assert_eq!((program.dependents, program.channels()), (1, 8));
            assert_eq!(
                broadcast::check_access_unit(&info, ServiceType::Parameterized),
                Ok(())
            );
            assert!(matches!(
                broadcast::check_access_unit(&info, ServiceType::DigitalTelevision),
                Err(Violation::SingleSubstreamOnly { .. })
            ));
            // The core alone is a valid 5.1 frame on any service type.
            assert_eq!(broadcast::check(info.main()), Ok(()));
            let d = broadcast::eac3_program_descriptor_fields(
                info.main().bsmod.unwrap(),
                info.main().acmod,
                info.main().dsurmod,
                program.channels(),
            )
            .unwrap();
            assert_eq!((d.number_of_channels, d.audio_service_type), (0b101, 0));
            let dep = &info.frames()[1];
            let h = parse_header(&au[info.frames()[0].frame_bytes..])
                .unwrap()
                .bsi;
            assert_eq!((h.strmtyp, h.substreamid), (StreamType::Dependent, 0));
            assert_eq!((h.acmod, h.lfeon, h.chanmap), (6, false, Some(0x1A00)));
            assert_eq!(h.compr, Some(0));
            assert_eq!((h.bsid, h.fscod, h.numblkscod), (16, 0, 3));
            assert!(h.mixing.is_none() && h.info.is_none());
            assert_eq!(dep.locations(), Locations(SEVEN_ONE_CHANMAP));
            for f in inspect::frames(au) {
                let p = parse_frame(f.unwrap()).unwrap();
                assert_eq!(p.blocks.len(), 6);
            }
        }
    }
}

#[test]
fn seven_one_round_trip() {
    let len = 48_000 / 2;
    let x = tones(len);
    for kbps in [640, 1024] {
        let cfg: AnyConfig = Eac3SevenOneConfig::new(kbps).unwrap().into();
        let stream = encode_all_any(cfg, &x);
        let y = decode(&stream, true);
        assert_eq!(y.len(), 8);
        let snr: Vec<f64> = x
            .iter()
            .zip(&y)
            .map(|(a, b)| snr_db(a, b, AnyEncoder::DELAY_SAMPLES))
            .collect();
        println!("7.1 at {kbps} kbit/s, SNR per channel L C R Ls Rs Lrs Rrs LFE: {snr:.1?}");
        assert!(snr.iter().all(|&s| s > 35.0), "{snr:?}");
    }
}

/// What a 5.1 decoder plays: independent substream 0 alone decodes to the 5.1 downmix of the
/// 7.1 input (A/53 Part 6 §10.4.2).
#[test]
fn the_core_alone_is_the_5_1_downmix() {
    let len = 48_000 / 2;
    let x = tones(len);
    let want = downmix(&x);
    for kbps in [640, 1024] {
        let cfg: AnyConfig = Eac3SevenOneConfig::new(kbps).unwrap().into();
        let stream = encode_all_any(cfg, &x);
        let y = decode(&stream, false);
        assert_eq!(y.len(), 6);
        let snr: Vec<f64> = want
            .iter()
            .zip(&y)
            .map(|(a, b)| snr_db(a, b, AnyEncoder::DELAY_SAMPLES))
            .collect();
        println!("7.1 at {kbps} kbit/s, 5.1 core vs downmix L C R Ls' Rs' LFE: {snr:.1?}");
        assert!(snr.iter().all(|&s| s > 35.0), "{snr:?}");
        // The core is what a 5.1 encoder at the core's rate makes from the downmix.
        let AnyConfig::Eac3SevenOne(c) = cfg else {
            unreachable!()
        };
        let alone = encode_all_any((*c.core()).into(), &want);
        let core_frames: Vec<u8> = inspect::access_units(&stream)
            .flat_map(|au| {
                inspect::frames(au.unwrap())
                    .next()
                    .unwrap()
                    .unwrap()
                    .to_vec()
            })
            .collect();
        assert_eq!(core_frames, alone);
    }
}

#[test]
fn silence_is_an_access_unit_of_zeros() {
    let cfg = Eac3SevenOneConfig::new(768).unwrap();
    let au = eac3_seven_one_silent_access_unit(&cfg);
    assert_eq!(au.len(), cfg.access_unit_bytes());
    assert_eq!(AnyConfig::from(cfg).silent_frame(), au);
    let info = inspect::inspect_access_unit(&au).unwrap();
    assert_eq!(
        broadcast::check_access_unit(&info, ServiceType::Parameterized),
        Ok(())
    );
    let y = decode(&au, true);
    assert_eq!(y.len(), 8);
    assert!(
        y.iter()
            .all(|c| c.len() == FRAME_SAMPLES && c.iter().all(|&v| v == 0.0))
    );
    let mut enc = Eac3SevenOneEncoder::new(cfg);
    let z = [0.0f32; FRAME_SAMPLES];
    for _ in 0..3 {
        assert_eq!(enc.encode_frame(&[&z[..]; 8]).unwrap(), &au[..]);
    }
}

#[test]
fn input_shape_is_checked() {
    let cfg = Eac3SevenOneConfig::new(768).unwrap();
    let mut enc = AnyEncoder::new(cfg);
    let z = [0.0f32; FRAME_SAMPLES];
    assert!(enc.encode_frame(&[&z[..]; 6]).is_err());
    let short = [0.0f32; 100];
    let mut v: Vec<&[f32]> = vec![&z; 8];
    v[5] = &short;
    assert!(enc.encode_frame(&v).is_err());
    let nan = [f32::NAN; FRAME_SAMPLES];
    let all_nan: Vec<&[f32]> = vec![&nan; 8];
    let au = enc.encode_frame(&all_nan).unwrap().to_vec();
    assert!(inspect::inspect_access_unit(&au).is_ok());
    assert_eq!(enc.config(), AnyConfig::from(cfg));
    assert_eq!(enc.last_stats().frame_bits, cfg.core().frame_bytes() * 8);
}

/// A 5.1 configuration is unchanged by 7.1: still one independent substream.
#[test]
fn five_one_has_no_dependent_substream() {
    let cfg = Eac3Config::new(
        AudioCodingMode::THREE_TWO,
        true,
        Eac3BitRate::from_kbps(384).unwrap(),
    )
    .unwrap();
    let au = AnyConfig::from(cfg).silent_frame();
    let info = inspect::inspect_access_unit(&au).unwrap();
    assert_eq!(
        (info.frames().len(), info.program(0).unwrap().channels()),
        (1, 6)
    );
    assert_eq!(
        broadcast::check_access_unit(&info, ServiceType::DigitalTelevision),
        Ok(())
    );
}
