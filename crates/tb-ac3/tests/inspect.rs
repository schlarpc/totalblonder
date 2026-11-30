//! The passthrough inspector against real frames from both encoders, and against damaged and
//! random input: truncations, every single-bit flip, random bytes, and random payloads behind a
//! valid header and CRC. Nothing may panic, and every damaged frame must be refused.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "tests: helpers fail the test"
)]

mod common;

use common::{Rng, Signal};
use tb_ac3::bits::{BitSink, BitWriter};
use tb_ac3::eac3::parse::StreamType;
use tb_ac3::inspect::{self, FrameLength, InspectError, Substream, frame_length, frames};
use tb_ac3::{
    AnyConfig, AnyEncoder, AudioCodingMode, BitRate, BitstreamMode, Codec, Config, ConfigBuilder,
    Dialnorm, DolbySurroundMode, Eac3BitRate, Eac3Config, Eac3ConfigBuilder, FRAME_SAMPLES, crc,
};

/// A few frames of noise from an encoder of `cfg`.
fn frames_of(cfg: AnyConfig, n: usize) -> Vec<Vec<u8>> {
    let mut enc = AnyEncoder::new(cfg);
    let chans: Vec<Vec<f32>> = (0..cfg.channels())
        .map(|c| Signal::Pink(-15.0).generate(FRAME_SAMPLES * n, c))
        .collect();
    (0..n)
        .map(|f| {
            let refs: Vec<&[f32]> = chans
                .iter()
                .map(|c| &c[f * FRAME_SAMPLES..(f + 1) * FRAME_SAMPLES])
                .collect();
            enc.encode_frame(&refs).unwrap().to_vec()
        })
        .collect()
}

fn configs() -> Vec<AnyConfig> {
    let mut v: Vec<AnyConfig> = Vec::new();
    for (mode, lfe, rate) in [
        (AudioCodingMode::Mono, false, BitRate::Kbps96),
        (AudioCodingMode::STEREO, false, BitRate::Kbps192),
        (AudioCodingMode::THREE_TWO, true, BitRate::Kbps448),
    ] {
        v.push(Config::new(mode, lfe, rate).unwrap().into());
        v.push(Eac3Config::new(mode, lfe, rate.into()).unwrap().into());
    }
    v.push(
        Eac3Config::new(
            AudioCodingMode::THREE_TWO,
            true,
            Eac3BitRate::from_kbps(1024).unwrap(),
        )
        .unwrap()
        .into(),
    );
    v
}

#[test]
fn facts_of_encoded_frames() {
    let ac3 = ConfigBuilder {
        dialnorm: Dialnorm::new(20).unwrap(),
        bitstream_mode: BitstreamMode::VisuallyImpaired,
        ..ConfigBuilder::new(
            AudioCodingMode::Stereo {
                surround: DolbySurroundMode::DolbySurround,
            },
            false,
            BitRate::Kbps192,
        )
    };
    let eac3 = Eac3ConfigBuilder::from(ac3);
    for cfg in [
        AnyConfig::from(ac3.build().unwrap()),
        AnyConfig::from(eac3.build().unwrap()),
    ] {
        let frame = &frames_of(cfg, 1)[0];
        let info = inspect::inspect(frame).unwrap();
        assert_eq!(info.codec, cfg.codec());
        assert_eq!(info.bsid, if cfg.codec() == Codec::Ac3 { 8 } else { 16 });
        assert_eq!((info.sample_rate, info.frame_bytes), (48_000, 768));
        assert_eq!((info.bit_rate, info.acmod, info.lfeon), (192_000, 2, false));
        assert_eq!(
            (info.dialnorm, info.bsmod, info.dsurmod),
            (20, Some(2), Some(2))
        );
        assert_eq!((info.blocks, info.samples(), info.channels()), (6, 1536, 2));
        let sub = (cfg.codec() == Codec::Eac3).then_some(Substream {
            stream_type: StreamType::Independent,
            id: 0,
        });
        assert_eq!(info.substream, sub);
        assert_eq!(inspect::read_info(&frame[..100]).unwrap(), info);
    }
    for cfg in configs() {
        for frame in frames_of(cfg, 3) {
            let info = inspect::inspect(&frame).unwrap();
            assert_eq!(info.bit_rate, cfg.bit_rate_bps());
            assert_eq!(usize::from(info.acmod), cfg.coding_mode().acmod() as usize);
            assert_eq!(info.channels(), cfg.channels());
        }
    }
}

#[test]
fn a_mixed_payload_is_cut_into_its_frames() {
    let mut payload = Vec::new();
    let mut lengths = Vec::new();
    for cfg in configs() {
        for f in frames_of(cfg, 2) {
            lengths.push(f.len());
            payload.extend_from_slice(&f);
        }
    }
    let cut: Vec<&[u8]> = frames(&payload).map(Result::unwrap).collect();
    assert_eq!(cut.iter().map(|f| f.len()).collect::<Vec<_>>(), lengths);
    for f in &cut {
        inspect::inspect(f).unwrap();
    }
    // A payload that ends inside a frame: the frames before it, then the error, then nothing.
    let short = &payload[..payload.len() - 1];
    let items: Vec<_> = frames(short).collect();
    assert_eq!(items.len(), lengths.len());
    assert!(matches!(
        items.last(),
        Some(Err(InspectError::Truncated { .. }))
    ));
}

#[test]
fn every_truncation_is_refused() {
    for cfg in configs() {
        let frame = &frames_of(cfg, 1)[0];
        for n in 0..frame.len() {
            let head = &frame[..n];
            assert!(inspect::inspect(head).is_err(), "{n} bytes accepted");
            if n >= inspect::HEAD_BYTES {
                assert_eq!(
                    frame_length(head),
                    Ok(FrameLength {
                        codec: cfg.codec(),
                        bytes: frame.len()
                    })
                );
            }
            let _ = inspect::read_info(head);
            let _ = frames(head).count();
        }
        // One byte too many is refused too.
        let mut long = frame.clone();
        long.push(0);
        assert!(matches!(
            inspect::inspect(&long),
            Err(InspectError::Length { .. })
        ));
    }
}

/// A CRC-16 detects every single-bit error, so every flip must be refused, by the CRC or by the
/// framing it breaks. The deep parsers must not panic on any of them. Every bit of the first and
/// last 64 bytes (header, audfrm, trailer) is flipped, and every 13th bit between them.
#[test]
fn single_bit_flips_are_refused() {
    for cfg in configs() {
        let frame = &frames_of(cfg, 1)[0];
        let mut damaged = frame.clone();
        let n = frame.len() * 8;
        let bits = (0..n).filter(|&b| b < 512 || b >= n - 512 || b % 13 == 0);
        for bit in bits {
            damaged[bit / 8] ^= 0x80 >> (bit % 8);
            assert!(
                inspect::inspect(&damaged).is_err(),
                "{:?}: flip of bit {bit} accepted",
                cfg.codec()
            );
            let _ = tb_ac3::parse::parse_frame(&damaged);
            let _ = tb_ac3::eac3::parse::parse_frame(&damaged);
            damaged[bit / 8] ^= 0x80 >> (bit % 8);
        }
        assert_eq!(&damaged, frame);
    }
}

/// Random bytes, often with a syncword and a plausible bsid in front.
#[test]
fn random_bytes_never_panic() {
    let mut rng = Rng::new(0x5eed);
    let mut byte = || ((rng.uniform() + 1.0) * 128.0) as u8;
    for i in 0..20_000 {
        let len = usize::from(byte()) * 16 + usize::from(byte()) % 16;
        let mut buf: Vec<u8> = (0..len).map(|_| byte()).collect();
        if i % 2 == 0 && buf.len() >= 6 {
            buf[0] = 0x0B;
            buf[1] = 0x77;
            if i % 4 == 0 {
                buf[5] = (buf[5] & 0x07) | (if i % 8 == 0 { 8 } else { 16 }) << 3;
            }
        }
        let _ = inspect::inspect(&buf);
        let _ = inspect::read_info(&buf);
        let _ = inspect::check_crc(&buf);
        let steps = frames(&buf).count();
        assert!(steps <= buf.len() / inspect::HEAD_BYTES + 1);
        let _ = tb_ac3::parse::parse_frame(&buf);
        let _ = tb_ac3::eac3::parse::parse_frame(&buf);
        let _ = tb_ac3::eac3::parse::parse_header(&buf);
    }
}

/// Random audio data behind an intact start and a correct CRC reaches the deep parsers' block
/// syntax, which must refuse it or read it, never panic.
#[test]
fn random_payloads_with_valid_crcs_never_panic() {
    let mut rng = Rng::new(77);
    for cfg in configs() {
        let frame = &frames_of(cfg, 1)[0];
        for _ in 0..300 {
            let mut f = frame.clone();
            for b in &mut f[8..] {
                *b = ((rng.uniform() + 1.0) * 128.0) as u8;
            }
            match cfg {
                AnyConfig::Ac3(c) => {
                    crc::seal_frame(&mut f, c.bit_rate().five_eighths_bytes());
                    assert!(inspect::check_crc(&f).is_ok());
                    let _ = tb_ac3::parse::parse_frame(&f);
                }
                AnyConfig::Eac3(_) | AnyConfig::Eac3SevenOne(_) => {
                    crc::seal_whole_frame(&mut f);
                    assert!(inspect::check_crc(&f).is_ok());
                    let _ = tb_ac3::eac3::parse::parse_frame(&f);
                }
            }
            let _ = inspect::inspect(&f);
        }
    }
}

/// A hand-built E-AC-3 header: `strmtyp`, `substreamid`, 64-byte frame, fscod 0, `numblkscod`,
/// 2/0, bsid 16, dialnorm 27, no metadata. Sealed with a correct CRC.
fn eac3_header(strmtyp: u32, substreamid: u32, numblkscod: u32) -> Vec<u8> {
    let mut buf = vec![0u8; 64];
    let mut w = BitWriter::new(&mut buf);
    w.put(16, 0x0B77);
    w.put(2, strmtyp);
    w.put(3, substreamid);
    w.put(11, 31); // frmsiz: 32 words
    w.put(2, 0); // fscod
    w.put(2, numblkscod);
    w.put(3, 2); // acmod
    w.put(1, 0); // lfeon
    w.put(5, 16); // bsid
    w.put(5, 27); // dialnorm
    w.put(1, 0); // compre
    if strmtyp == 1 {
        w.put(1, 0); // chanmape
    }
    w.put(1, 0); // mixmdate
    w.put(1, 0); // infomdate
    if strmtyp == 0 && numblkscod != 3 {
        w.put(1, 1); // convsync
    }
    w.put(1, 0); // addbsie
    w.finish();
    crc::seal_whole_frame(&mut buf);
    buf
}

#[test]
fn substreams_and_block_counts_are_reported() {
    for (strmtyp, id, numblkscod, blocks, rate) in [
        (0, 0, 3, 6, 16_000),
        (1, 0, 3, 6, 16_000),
        (0, 2, 3, 6, 16_000),
        (0, 0, 0, 1, 96_000),
        (2, 0, 1, 2, 48_000),
    ] {
        let f = eac3_header(strmtyp, id, numblkscod);
        let info = inspect::inspect(&f).unwrap();
        let st = [
            StreamType::Independent,
            StreamType::Dependent,
            StreamType::ConvertedFromAc3,
        ][strmtyp as usize];
        assert_eq!(
            info.substream,
            Some(Substream {
                stream_type: st,
                id: id as u8
            })
        );
        assert_eq!((info.blocks, info.bit_rate), (blocks, rate));
        assert_eq!((info.dialnorm, info.bsmod), (27, None));
    }
    // strmtyp 3 is reserved.
    let f = eac3_header(3, 0, 3);
    assert!(matches!(inspect::inspect(&f), Err(InspectError::Header(_))));
}

/// AC-3 at 44.1 kHz is framed and described, though broadcast allows only 48 kHz.
#[test]
fn ac3_at_44_1_khz() {
    // frmsizecod 21 at 44.1 kHz: 192 kbit/s, 418 words (A/52 Table 5.18).
    let mut f = vec![0u8; 836];
    let mut w = BitWriter::new(&mut f);
    w.put(16, 0x0B77);
    w.put(16, 0); // crc1
    w.put(2, 1); // fscod 44.1 kHz
    w.put(6, 21);
    w.put(5, 8); // bsid
    w.put(3, 0); // bsmod
    w.put(3, 1); // acmod 1/0
    w.put(1, 0); // lfeon
    w.put(5, 31); // dialnorm
    w.finish();
    crc::seal_frame(&mut f, (418 / 2 + 418 / 8) * 2);
    let info = inspect::inspect(&f).unwrap();
    assert_eq!(
        (info.sample_rate, info.frame_bytes, info.bit_rate),
        (44_100, 836, 192_000)
    );
    assert_eq!((info.acmod, info.dialnorm), (1, 31));
}

/// Frames of both encoders meet the per-frame broadcast rules, and the E-AC-3 descriptor
/// fields follow from their facts. Frames that break a rule are refused with it.
#[test]
fn encoded_frames_meet_the_broadcast_rules() {
    use tb_ac3::broadcast::{self, Violation};
    for cfg in configs() {
        for frame in frames_of(cfg, 2) {
            let info = inspect::inspect(&frame).unwrap();
            assert_eq!(broadcast::check(&info), Ok(()), "{cfg:?}");
            if cfg.codec() == Codec::Eac3 {
                let d = broadcast::eac3_descriptor_fields(
                    info.bsmod.unwrap(),
                    info.acmod,
                    info.dsurmod,
                )
                .unwrap();
                assert_eq!((d.bsid, d.audio_service_type), (16, 0));
                assert!(d.full_service_flag && !d.mixinfoexists);
                let channels = match info.acmod {
                    1 => 0,
                    2 => 2,
                    _ => 4,
                };
                assert_eq!(d.number_of_channels, channels);
            }
        }
    }
    // The hand-built frames are 64 bytes: 16 kbit/s at six blocks, below the floor.
    let small = inspect::inspect(&eac3_header(0, 0, 3)).unwrap();
    assert_eq!(
        broadcast::check(&small),
        Err(Violation::Eac3BitRate(16_000))
    );
    let legal_rate = |f: &[u8]| inspect::FrameInfo {
        bit_rate: 192_000,
        ..inspect::inspect(f).unwrap()
    };
    assert_eq!(broadcast::check(&legal_rate(&eac3_header(0, 0, 3))), Ok(()));
    assert!(matches!(
        broadcast::check(&legal_rate(&eac3_header(1, 0, 3))),
        Err(Violation::Eac3Substream { .. })
    ));
    assert!(matches!(
        broadcast::check(&legal_rate(&eac3_header(0, 1, 3))),
        Err(Violation::Eac3Substream { .. })
    ));
    assert_eq!(
        broadcast::check(&legal_rate(&eac3_header(0, 0, 0))),
        Err(Violation::Eac3Blocks(1))
    );
}

/// A hand-built E-AC-3 frame of `words` 16-bit words: `strmtyp`, `substreamid`, `acmod`,
/// `lfeon`, `chanmap` (dependent substreams), six blocks, bsid 16, dialnorm 27, bsmod `bsmod`
/// in the informational metadata. The audio blocks are zeros; the CRC is correct.
fn eac3_frame(
    strmtyp: u32,
    substreamid: u32,
    acmod: u32,
    lfeon: bool,
    chanmap: Option<u16>,
    bsmod: u32,
    words: usize,
) -> Vec<u8> {
    let mut buf = vec![0u8; words * 2];
    let mut w = BitWriter::new(&mut buf);
    w.put(16, 0x0B77);
    w.put(2, strmtyp);
    w.put(3, substreamid);
    w.put(11, words as u32 - 1);
    w.put(2, 0); // fscod
    w.put(2, 3); // numblkscod
    w.put(3, acmod);
    w.put(1, u32::from(lfeon));
    w.put(5, 16); // bsid
    w.put(5, 27); // dialnorm
    w.put(1, 0); // compre
    if strmtyp == 1 {
        match chanmap {
            Some(m) => {
                w.put(1, 1);
                w.put(16, u32::from(m));
            }
            None => w.put(1, 0),
        }
    }
    w.put(1, 0); // mixmdate
    w.put(1, 1); // infomdate
    w.put(3, bsmod);
    w.put(1, 0); // copyrightb
    w.put(1, 1); // origbs
    if acmod == 2 {
        w.put(4, 0); // dsurmod, dheadphonmod
    }
    if acmod >= 6 {
        w.put(2, 0); // dsurexmod
    }
    w.put(1, 0); // audprodie
    w.put(1, 0); // sourcefscod
    w.put(1, 0); // addbsie
    w.finish();
    crc::seal_whole_frame(&mut buf);
    buf
}

/// The chanmap of the four surrounds of home 7.1: Ls, Rs, Lrs/Rrs (A/52 Table E2.5).
const SURROUNDS_7_1: u16 =
    inspect::Locations::LS | inspect::Locations::RS | inspect::Locations::LRS_RRS;

/// Independent substream 0 in 5.1 and dependent substream 0 with the four surrounds: 7.1 as
/// A/53 Part 6 §10.2 builds it. 768 + 512 words: 640 kbit/s together.
fn seven_one_au() -> Vec<u8> {
    let mut au = eac3_frame(0, 0, 7, true, None, 0, 768);
    au.extend(eac3_frame(1, 0, 6, false, Some(SURROUNDS_7_1), 0, 512));
    au
}

#[test]
fn access_units_are_cut_and_read() {
    use inspect::{Locations, access_units, inspect_access_unit};
    let i1 = eac3_frame(0, 1, 2, false, None, 2, 256);
    let mut payload = seven_one_au();
    payload.extend(&i1);
    let mut second = seven_one_au();
    second.extend(&i1);
    payload.extend(&second);
    let aus: Vec<&[u8]> = access_units(&payload).map(Result::unwrap).collect();
    assert_eq!(aus.len(), 2);
    assert_eq!(aus[0], &second[..]);
    let au = inspect_access_unit(aus[0]).unwrap();
    assert_eq!(au.frames().len(), 3);
    assert_eq!(
        (au.independent_substreams(), au.dependent_substreams()),
        (2, 1)
    );
    assert_eq!(au.bytes(), (768 + 512 + 256) * 2);
    assert_eq!(au.bit_rate(), 768_000);
    assert_eq!(au.samples(), 1536);
    let main = au.program(0).unwrap();
    assert_eq!((main.dependents, main.channels()), (1, 8));
    assert_eq!(
        main.locations,
        Locations(Locations::of_acmod(7, true).0 | Locations::LRS_RRS)
    );
    assert_eq!(au.frames()[1].chanmap, Some(SURROUNDS_7_1));
    assert_eq!(au.frames()[1].locations().channels(), 4);
    let assoc = au.program(1).unwrap();
    assert_eq!((assoc.dependents, assoc.channels()), (0, 2));
    assert!(au.program(2).is_none());
    // A stream of one substream: each frame is an access unit.
    let one = eac3_frame(0, 0, 2, false, None, 0, 384);
    let two = [one.clone(), one.clone()].concat();
    assert_eq!(access_units(&two).count(), 2);
    let a = inspect_access_unit(&one).unwrap();
    assert_eq!((a.frames().len(), a.program(0).unwrap().channels()), (1, 2));
    // Every frame's CRC is checked.
    let mut bad = seven_one_au();
    let n = bad.len();
    bad[n - 100] ^= 1;
    assert_eq!(inspect_access_unit(&bad), Err(InspectError::Crc));
}

#[test]
fn access_unit_structure_is_checked() {
    use inspect::{access_units, inspect_access_unit};
    let i0 = eac3_frame(0, 0, 7, true, None, 0, 256);
    let d0 = eac3_frame(1, 0, 6, false, Some(SURROUNDS_7_1), 0, 128);
    let d1 = eac3_frame(1, 1, 2, false, None, 0, 128);
    let i1 = eac3_frame(0, 1, 2, false, None, 0, 128);
    let i2 = eac3_frame(0, 2, 1, false, None, 0, 128);
    let structure = |parts: &[&Vec<u8>]| {
        let au: Vec<u8> = parts.iter().flat_map(|p| p.iter().copied()).collect();
        inspect_access_unit(&au)
    };
    assert!(structure(&[&i0, &d0, &d1, &i1, &i2]).is_ok());
    for bad in [
        vec![&d0, &i0],
        vec![&i1],
        vec![&i0, &d1],
        vec![&i0, &i2],
        vec![&i0, &i1, &i1],
        vec![&i0, &i0],
    ] {
        assert!(
            matches!(structure(&bad), Err(InspectError::Structure(_))),
            "{:?}",
            structure(&bad)
        );
    }
    // A chanmap that counts three channels for a 2/2 substream.
    let wrong = eac3_frame(
        1,
        0,
        6,
        false,
        Some(inspect::Locations::LS | inspect::Locations::LRS_RRS),
        0,
        128,
    );
    assert!(matches!(
        structure(&[&i0, &wrong]),
        Err(InspectError::Structure(_))
    ));
    // A dependent substream may not start a payload.
    let lone = [d0.clone(), i0.clone()].concat();
    assert!(matches!(
        access_units(&lone).next(),
        Some(Err(InspectError::Structure(_)))
    ));
    // Too many frames in one access unit, in a valid order: 17.
    let mut many = i0.clone();
    for k in 0..8u32 {
        many.extend(eac3_frame(1, k, 2, false, None, 0, 32));
    }
    many.extend(&i1);
    for k in 0..7u32 {
        many.extend(eac3_frame(1, k, 2, false, None, 0, 32));
    }
    assert_eq!(
        access_units(&many).next(),
        Some(Err(InspectError::TooManyFrames))
    );
    assert_eq!(inspect_access_unit(&many), Err(InspectError::TooManyFrames));
}

#[test]
fn access_unit_broadcast_rules() {
    use tb_ac3::broadcast::{self, ServiceType, Violation};
    use tb_ac3::inspect::inspect_access_unit;
    let tv = ServiceType::DigitalTelevision;
    let param = ServiceType::Parameterized;
    let check = |au: &[u8], s| broadcast::check_access_unit(&inspect_access_unit(au).unwrap(), s);
    let seven = seven_one_au();
    assert_eq!(check(&seven, param), Ok(()));
    assert_eq!(
        check(&seven, tv),
        Err(Violation::SingleSubstreamOnly {
            independent: 1,
            dependent: 1
        })
    );
    assert!(check(&seven, ServiceType::Audio).is_err());
    // 5.1 alone is fine on both; ME is not a main service on 2 and 3.
    let five = eac3_frame(0, 0, 7, true, None, 0, 768);
    assert_eq!(check(&five, tv), Ok(()));
    assert_eq!(check(&five, param), Ok(()));
    let me = eac3_frame(0, 0, 7, true, None, 1, 768);
    assert_eq!(check(&me, tv), Err(Violation::MusicAndEffects));
    assert_eq!(check(&me, param), Ok(()));
    // The core of 7.1 must be 3/2 with LFE.
    let mut no_lfe = eac3_frame(0, 0, 7, false, None, 0, 768);
    no_lfe.extend(eac3_frame(1, 0, 6, false, Some(SURROUNDS_7_1), 0, 512));
    assert!(matches!(
        check(&no_lfe, param),
        Err(Violation::ExtensionCore {
            acmod: 7,
            lfeon: false
        })
    ));
    // A dependent substream that only replaces (chanmape 0) adds nothing: not allowed.
    let mut replace = eac3_frame(0, 0, 7, true, None, 0, 768);
    replace.extend(eac3_frame(1, 0, 6, false, None, 0, 512));
    assert_eq!(
        check(&replace, param),
        Err(Violation::DependentWithoutExtension(6))
    );
    // More than 7.1: Lrs/Rrs and Lw/Rw on top of 5.1.
    let mut nine = eac3_frame(0, 0, 7, true, None, 0, 768);
    nine.extend(eac3_frame(
        1,
        0,
        6,
        false,
        Some(inspect::Locations::LRS_RRS | inspect::Locations::LW_RW),
        0,
        512,
    ));
    assert!(matches!(
        check(&nine, param),
        Err(Violation::MainChannels {
            channels: 10,
            max: 8,
            ..
        })
    ));
    // Two dependent substreams; a dependent of substream 1; five independent substreams.
    let mut two_dep = seven_one_au();
    two_dep.extend(eac3_frame(
        1,
        1,
        1,
        false,
        Some(inspect::Locations::CS),
        0,
        64,
    ));
    assert_eq!(check(&two_dep, param), Err(Violation::TooManyDependent(2)));
    let mut dep_of_1 = eac3_frame(0, 0, 7, true, None, 0, 768);
    dep_of_1.extend(eac3_frame(0, 1, 2, false, None, 0, 256));
    dep_of_1.extend(eac3_frame(1, 0, 6, false, Some(SURROUNDS_7_1), 0, 256));
    assert_eq!(
        check(&dep_of_1, param),
        Err(Violation::DependentOfAssociated(1))
    );
    let mut five_ind = eac3_frame(0, 0, 2, false, None, 0, 256);
    for id in 1..5 {
        five_ind.extend(eac3_frame(0, id, 1, false, None, 0, 64));
    }
    assert_eq!(
        check(&five_ind, param),
        Err(Violation::TooManyIndependent(5))
    );
    // The rate limit is for all substreams together: two frames of 2048 words each are
    // 2048 kbit/s, legal; four are 4096 kbit/s, not.
    let mut big = eac3_frame(0, 0, 7, true, None, 0, 2048);
    big.extend(eac3_frame(1, 0, 6, false, Some(SURROUNDS_7_1), 0, 2048));
    assert_eq!(check(&big, param), Ok(()));
    big.extend(eac3_frame(0, 1, 7, true, None, 0, 2048));
    big.extend(eac3_frame(0, 2, 7, true, None, 0, 2048));
    assert_eq!(check(&big, param), Err(Violation::TotalBitRate(4_096_000)));
    // The descriptor of 7.1: number_of_channels '101', complete main only (A/52 Table G.3).
    let f = broadcast::eac3_program_descriptor_fields(0, 7, None, 8).unwrap();
    assert_eq!((f.number_of_channels, f.full_service_flag), (0b101, true));
    assert_eq!(
        broadcast::eac3_program_descriptor_fields(0, 7, None, 6)
            .unwrap()
            .number_of_channels,
        0b100
    );
    assert_eq!(
        broadcast::eac3_program_descriptor_fields(3, 7, None, 8),
        Err(broadcast::DescriptorError::ExtendedNotCompleteMain { bsmod: 3 })
    );
}

/// Random sequences of substream frames, and damaged copies of them: the access unit cutter and
/// inspector never panic, every step makes progress, and an access unit never has more than
/// the frame limit.
#[test]
fn random_substream_payloads_never_panic() {
    use inspect::{MAX_ACCESS_UNIT_FRAMES, access_units, inspect_access_unit};
    let mut rng = Rng::new(0xac71);
    let mut pick = |n: usize| ((rng.uniform() + 1.0) * 0.5 * n as f64) as usize % n.max(1);
    let ac3 = Config::new(AudioCodingMode::STEREO, false, BitRate::Kbps96).unwrap();
    let pieces = [
        eac3_frame(0, 0, 7, true, None, 0, 200),
        eac3_frame(1, 0, 6, false, Some(SURROUNDS_7_1), 0, 150),
        eac3_frame(1, 1, 2, false, Some(inspect::Locations::LW_RW), 0, 40),
        eac3_frame(0, 1, 2, false, None, 2, 90),
        eac3_frame(0, 2, 1, false, None, 7, 33),
        eac3_frame(2, 0, 2, false, None, 0, 64),
        eac3_header(0, 0, 0),
        frames_of(ac3.into(), 1).remove(0),
    ];
    let mut whole = 0;
    for round in 0..4000 {
        let mut payload = Vec::new();
        for _ in 0..pick(24) {
            payload.extend(&pieces[pick(pieces.len())]);
        }
        if round % 3 == 1 && !payload.is_empty() {
            let at = pick(payload.len());
            payload[at] ^= 1 << pick(8);
        }
        if round % 5 == 2 {
            payload.truncate(pick(payload.len() + 1));
        }
        let mut consumed = 0;
        let mut steps = 0;
        for au in access_units(&payload) {
            steps += 1;
            let Ok(au) = au else { break };
            consumed += au.len();
            if let Ok(info) = inspect_access_unit(au) {
                whole += 1;
                assert!(info.frames().len() <= MAX_ACCESS_UNIT_FRAMES);
                assert_eq!(info.bytes(), au.len());
                assert!(info.main().starts_access_unit());
                for s in [
                    tb_ac3::broadcast::ServiceType::DigitalTelevision,
                    tb_ac3::broadcast::ServiceType::Parameterized,
                ] {
                    let _ = tb_ac3::broadcast::check_access_unit(&info, s);
                }
                let _ = info.program(0).map(|p| p.channels());
            }
        }
        assert!(consumed <= payload.len());
        assert!(steps <= payload.len() / inspect::HEAD_BYTES + 1);
    }
    // The random sequences do reach the deep checks.
    assert!(whole > 1000, "{whole} access units read");
}

/// Encoded 7.1 access units: every truncation and every sampled single-bit flip is refused by
/// the access unit inspector, and random audio data behind the dependent substream's header,
/// with a correct CRC, never makes the deep parser panic.
#[test]
fn damaged_seven_one_access_units_are_refused() {
    use inspect::inspect_access_unit;
    let cfg = tb_ac3::Eac3SevenOneConfig::new(384).unwrap();
    let au = frames_of(cfg.into(), 2).remove(1);
    let info = inspect_access_unit(&au).unwrap();
    assert_eq!(info.frames().len(), 2);
    for n in 0..au.len() {
        // A cut inside the dependent frame or the core is refused; a cut exactly after the core
        // is a valid 5.1 access unit.
        let r = inspect_access_unit(&au[..n]);
        if n == cfg.core().frame_bytes() {
            assert_eq!(r.unwrap().frames().len(), 1);
        } else {
            assert!(r.is_err(), "{n} bytes accepted");
        }
    }
    let mut damaged = au.clone();
    let bits = au.len() * 8;
    for bit in (0..bits).filter(|b| b % 7 == 0 || *b < 256) {
        damaged[bit / 8] ^= 0x80 >> (bit % 8);
        assert!(inspect_access_unit(&damaged).is_err(), "flip of bit {bit}");
        for f in inspect::frames(&damaged).flatten() {
            let _ = tb_ac3::eac3::parse::parse_frame(f);
        }
        damaged[bit / 8] ^= 0x80 >> (bit % 8);
    }
    let core = cfg.core().frame_bytes();
    let mut rng = Rng::new(71);
    for _ in 0..300 {
        let mut d = au[core..].to_vec();
        for b in &mut d[12..] {
            *b = ((rng.uniform() + 1.0) * 128.0) as u8;
        }
        crc::seal_whole_frame(&mut d);
        assert!(inspect::check_crc(&d).is_ok());
        let _ = tb_ac3::eac3::parse::parse_frame(&d);
        let mut whole = au[..core].to_vec();
        whole.extend(&d);
        let _ = inspect_access_unit(&whole);
    }
}
