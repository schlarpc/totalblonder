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
                AnyConfig::Eac3(_) => {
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
