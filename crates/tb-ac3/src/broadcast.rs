//! What an AC-3 or E-AC-3 elementary stream must satisfy to go on air in a cable or ATSC
//! transport stream, and what the transport layer needs to know about it. Every constant and
//! rule carries the clause it comes from.
//!
//! The sources: A/53 Part 5:2014 (AC-3 in ATSC), A/53 Part 6:2013 (E-AC-3 in ATSC), A/52:2012
//! Annex A (AC-3 in the MPEG-2 multiplex) and Annex G (E-AC-3 in the MPEG-2 multiplex), A/53
//! Part 3:2013 (descriptors), and SCTE 54 2024, which makes the ATSC rules the cable rules:
//! AC-3 per A/53 Part 5 and E-AC-3 per A/53 Part 6 (SCTE 54 §7.3, p.13), the audio T-STD per
//! A/52 Annex A §A4.4 and Annex G §G3.6.1 (SCTE 54 §7.1.2, p.12).
//!
//! [`check`] applies the per-frame rules to the facts of an [`inspect`](crate::inspect)ed frame.
//! Rules about the stream as a whole (the same layout in every frame, which substreams appear,
//! the PES packing) are the caller's: they are listed here as constants and notes.

use crate::config::Codec;
use crate::eac3::parse::StreamType;
use crate::inspect::FrameInfo;

/// The only sample rate: 48 kHz, fscod `00` (A/53 Part 5:2014 §5.1, p.6; A/53 Part 6:2013
/// §5.1, p.8).
pub const SAMPLE_RATE_HZ: u32 = 48_000;

/// Samples per channel in one access unit, both syntaxes: six blocks of 256. An E-AC-3 PES
/// packet holds whole access units of six blocks from every substream (A/52 §G3.3, p.259).
pub const ACCESS_UNIT_SAMPLES: usize = 1536;

/// `stream_id` of the PES packets of both syntaxes: private_stream_1 (A/52 §A3.2 and §G3.2,
/// p.259; A/53 Part 3:2013 §5.5.2; SCTE 54 §7.7.1, p.16).
pub const PES_STREAM_ID: u8 = 0xBD;

/// AC-3: stream_type 0x81 (A/53 Part 3:2013 §5.7.1; SCTE 54 Table 3 and §7.9.2.2, p.19).
pub const AC3_STREAM_TYPE: u8 = 0x81;

/// AC-3: bsid `01000` (A/53 Part 5:2014 §5.1, p.6). Streams of the alternate syntax with
/// bsid 6 (A/52 Annex D) do not meet this rule.
pub const AC3_BSID: u8 = 8;

/// AC-3: the most a main service, or an associated service that is a complete service, may use:
/// 448 kbit/s (A/53 Part 5:2014 §5.1, §5.3, p.6–7).
pub const AC3_MAX_BIT_RATE: u32 = 448_000;

/// AC-3: the main audio buffer of the T-STD, BSn = 2592 bytes (A/53 Part 5:2014 §5.7, p.7;
/// A/52 §A4.4, p.120).
pub const AC3_AUDIO_BUFFER_BYTES: usize = 2592;

/// AC-3: AC-3_audio_stream_descriptor tag (A/52 §A4.3; SCTE 54 §7.9.3.1, p.19).
pub const AC3_DESCRIPTOR_TAG: u8 = 0x81;

/// E-AC-3: stream_type 0x87 (A/52 §G3.1, p.259; SCTE 54 Table 3 and §7.9.2.2, p.19).
pub const EAC3_STREAM_TYPE: u8 = 0x87;

/// E-AC-3: bsid `10000` (A/53 Part 6:2013 §5.1, p.8).
pub const EAC3_BSID: u8 = 16;

/// E-AC-3: numblkscod `11`, six blocks per syncframe (A/53 Part 6:2013 §5.1, p.8).
pub const EAC3_NUMBLKSCOD: u8 = 3;

/// E-AC-3: six audio blocks per syncframe (A/53 Part 6:2013 §5.1, p.8).
pub const EAC3_BLOCKS: u8 = 6;

/// E-AC-3: the least data rate of a stream, 32 kbit/s (A/53 Part 6:2013 §5.1, p.8).
pub const EAC3_MIN_BIT_RATE: u32 = 32_000;

/// E-AC-3: the most data rate of a stream, all substreams together, 3024 kbit/s (A/53 Part
/// 6:2013 §5.1, p.8).
pub const EAC3_MAX_BIT_RATE: u32 = 3_024_000;

/// E-AC-3: the largest syncframe, 2048 words (frmsiz is 11 bits, A/52 §E2.3.1.3, p.161). At six
/// blocks and 48 kHz that is 1024 kbit/s for one substream.
pub const EAC3_MAX_FRAME_BYTES: usize = 4096;

/// E-AC-3 T-STD: BSmux, 736 bytes (A/52 §G3.6.1, p.269).
pub const EAC3_BS_MUX: usize = 736;
/// E-AC-3 T-STD: BSpad, 64 bytes, for PES overhead and multiplexing (A/52 §G3.6.1, p.269).
pub const EAC3_BS_PAD: usize = 64;
/// E-AC-3 T-STD: BSdec, 12096 bytes: 1536 samples at 3024 kbit/s, whatever the stream's own rate
/// (A/52 §G3.6.1, p.269).
pub const EAC3_BS_DEC: usize = 12_096;
/// E-AC-3 T-STD: the audio buffer BSn = BSmux + BSpad + BSdec = 12896 bytes (A/52 §G3.6.1,
/// p.269; A/53 Part 3:2013 §5.1.2; SCTE 54 §7.1.2, p.12).
pub const EAC3_AUDIO_BUFFER_BYTES: usize = EAC3_BS_MUX + EAC3_BS_PAD + EAC3_BS_DEC;

/// E-AC-3: E-AC-3_audio_descriptor tag (A/52 §G3.5, p.263; A/53 Part 3:2013 §5.8.1.3;
/// SCTE 54 §7.9.3.3, p.20). It goes in the ES_info loop of the stream in the PMT, and must be
/// there for every stream of stream_type 0x87.
pub const EAC3_DESCRIPTOR_TAG: u8 = 0xCC;

/// A frame fact that breaks a broadcast rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Violation {
    /// Not 48 kHz.
    #[error("sample rate {0} Hz; ATSC and cable allow only 48000 (A/53 Part 5 §5.1, Part 6 §5.1)")]
    SampleRate(u32),
    /// AC-3 bsid other than 8.
    #[error("AC-3 bsid {0}; A/53 Part 5 §5.1 requires 8")]
    Ac3Bsid(u8),
    /// E-AC-3 bsid other than 16.
    #[error("E-AC-3 bsid {0}; A/53 Part 6 §5.1 requires 16")]
    Eac3Bsid(u8),
    /// 1+1 (dual mono).
    #[error("acmod 0 (1+1) is prohibited (A/53 Part 5 §5.4, Part 6 §5.3)")]
    DualMono,
    /// AC-3 above 448 kbit/s.
    #[error("AC-3 at {0} bit/s; the limit is 448000 (A/53 Part 5 §5.3)")]
    Ac3BitRate(u32),
    /// E-AC-3 outside 32–3024 kbit/s.
    #[error("E-AC-3 at {0} bit/s; the range is 32000..=3024000 (A/53 Part 6 §5.1)")]
    Eac3BitRate(u32),
    /// E-AC-3 not six blocks per syncframe.
    #[error("E-AC-3 with {0} blocks per syncframe; A/53 Part 6 §5.1 requires 6")]
    Eac3Blocks(u8),
    /// E-AC-3 not independent substream 0.
    #[error(
        "E-AC-3 substream {stream_type:?} {id}; a service of type 2 or 3 is one independent \
         substream 0 (A/53 Part 6 §7.1.5)"
    )]
    Eac3Substream {
        /// strmtyp.
        stream_type: StreamType,
        /// substreamid.
        id: u8,
    },
    /// dialnorm 0, which is reserved, so the frame does not say its loudness.
    #[error(
        "dialnorm 0 is reserved (A/52 §5.4.2.8); the stream must state its loudness (A/53 Part 5 §5.5, Part 6 §5.5)"
    )]
    Dialnorm,
}

/// Checks one frame's facts against the per-frame rules for a service of ATSC service_type 2
/// or 3 (digital television, audio), which is what a cable channel carries:
///
/// - both: 48 kHz; acmod 1..=7; dialnorm not 0;
/// - AC-3: bsid 8, at most 448 kbit/s (A/53 Part 5 §5.1, §5.3);
/// - E-AC-3: bsid 16, six blocks, 32..=3024 kbit/s, strmtyp 0 with substreamid 0 (A/53 Part 6
///   §5.1, §7.1.5).
///
/// The first broken rule is returned.
pub fn check(info: &FrameInfo) -> Result<(), Violation> {
    if info.sample_rate != SAMPLE_RATE_HZ {
        return Err(Violation::SampleRate(info.sample_rate));
    }
    if info.acmod == 0 {
        return Err(Violation::DualMono);
    }
    if info.dialnorm == 0 {
        return Err(Violation::Dialnorm);
    }
    match info.codec {
        Codec::Ac3 => {
            if info.bsid != AC3_BSID {
                return Err(Violation::Ac3Bsid(info.bsid));
            }
            if info.bit_rate > AC3_MAX_BIT_RATE {
                return Err(Violation::Ac3BitRate(info.bit_rate));
            }
        }
        Codec::Eac3 => {
            if info.bsid != EAC3_BSID {
                return Err(Violation::Eac3Bsid(info.bsid));
            }
            if info.blocks != EAC3_BLOCKS {
                return Err(Violation::Eac3Blocks(info.blocks));
            }
            if !(EAC3_MIN_BIT_RATE..=EAC3_MAX_BIT_RATE).contains(&info.bit_rate) {
                return Err(Violation::Eac3BitRate(info.bit_rate));
            }
            match info.substream {
                Some(s) if s.stream_type == StreamType::Independent && s.id == 0 => {}
                Some(s) => {
                    return Err(Violation::Eac3Substream {
                        stream_type: s.stream_type,
                        id: s.id,
                    });
                }
                None => {}
            }
        }
    }
    Ok(())
}

/// The fields of the E-AC-3_audio_descriptor (tag 0xCC, A/52 Table G.1, p.262–263) that follow
/// from the stream (independent substream 0). The rest is the program's: language, mainid and
/// priority, asvc, and the substream1–3 fields, which stay absent for a stream of one
/// independent substream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Eac3DescriptorFields {
    /// bsid, for the optional bsid field (bsid_flag 1): 16.
    pub bsid: u8,
    /// audio_service_type (Table G.2, p.265): the bsmod of independent substream 0, as A/53
    /// Part 3:2013 §5.8.1.3 requires. 7 is voice-over in 1/0 and karaoke above.
    pub audio_service_type: u8,
    /// number_of_channels (Table G.3, p.266): `000` mono, `010` stereo, `011` stereo with
    /// dsurmod `10` (Dolby Surround encoded), `100` more than two channels up to 3/2 + LFE.
    pub number_of_channels: u8,
    /// full_service_flag: what Table G.2 requires for the service type (1 for CM, E and
    /// karaoke, 0 for ME, D and VO), and 1 for VI, HI and C, whose streams this server makes
    /// as complete mixes.
    pub full_service_flag: bool,
    /// mixinfoexists (A/52 §G3.5, p.264): 0, because a stream of one complete service carries
    /// no mixing metadata for another stream (pgmscle, extpgmscle, mixdef, paninfoe all 0).
    pub mixinfoexists: bool,
}

/// Why the descriptor fields of a stream cannot be filled in validly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DescriptorError {
    /// 1+1 is prohibited (A/53 Part 6 §5.3) and has its own number_of_channels code.
    #[error("1+1 (acmod 0) is prohibited (A/53 Part 6 §5.3)")]
    DualMono,
    /// Table G.2 requires number_of_channels `000` (mono) for commentary, emergency and
    /// voice-over services.
    #[error("bsmod {bsmod} requires a mono stream in the E-AC-3 descriptor (A/52 Table G.2)")]
    MonoOnly {
        /// The service type.
        bsmod: u8,
    },
}

/// The descriptor fields for a stream of independent substream 0 with this `bsmod`, `acmod` and
/// `dsurmod` (A/52 Tables G.2, G.3, p.265–266). An E-AC-3 stream sends bsmod only with its
/// informational metadata ([`FrameInfo::bsmod`] is `None` without it); the standard gives no
/// default, so such a stream's service type is the caller's decision.
///
/// Note 3 of Table G.3 says dsurmod `011`; dsurmod `11` is reserved and Dolby Surround is `10`
/// (A/52 Table 5.11, p.40), so `10` is taken. The mono-only restriction for commentary is read
/// from the column layout of Table G.2.
pub fn eac3_descriptor_fields(
    bsmod: u8,
    acmod: u8,
    dsurmod: Option<u8>,
) -> Result<Eac3DescriptorFields, DescriptorError> {
    let number_of_channels = match acmod {
        0 => return Err(DescriptorError::DualMono),
        1 => 0b000,
        2 if dsurmod == Some(2) => 0b011,
        2 => 0b010,
        _ => 0b100,
    };
    let bsmod = bsmod & 7;
    let karaoke = bsmod == 7 && acmod >= 2;
    // Commentary and emergency must be mono; voice-over is bsmod 7 in 1/0 only.
    if matches!(bsmod, 5 | 6) && acmod != 1 {
        return Err(DescriptorError::MonoOnly { bsmod });
    }
    let full_service_flag = match bsmod {
        1 | 4 => false, // ME, D
        7 => karaoke,   // VO 0, karaoke 1
        _ => true,      // CM, E (must be 1); VI, HI, C (complete mixes)
    };
    Ok(Eac3DescriptorFields {
        bsid: EAC3_BSID,
        audio_service_type: bsmod,
        number_of_channels,
        full_service_flag,
        mixinfoexists: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inspect::Substream;

    fn eac3_info() -> FrameInfo {
        FrameInfo {
            codec: Codec::Eac3,
            bsid: 16,
            sample_rate: 48_000,
            frame_bytes: 768,
            bit_rate: 192_000,
            acmod: 2,
            lfeon: false,
            dialnorm: 24,
            bsmod: Some(0),
            dsurmod: Some(0),
            blocks: 6,
            substream: Some(Substream {
                stream_type: StreamType::Independent,
                id: 0,
            }),
        }
    }

    #[test]
    fn buffer_sizes() {
        assert_eq!(EAC3_AUDIO_BUFFER_BYTES, 12_896);
        // BSdec is one access unit at the maximum rate: 3024 kbit/s × 32 ms / 8.
        assert_eq!(EAC3_BS_DEC as u32, EAC3_MAX_BIT_RATE / 1000 * 32 / 8);
        // The AC-3 buffer is BSmux + BSpad + one 448 kbit/s frame (1792 bytes).
        assert_eq!(AC3_AUDIO_BUFFER_BYTES, 736 + 64 + 1792);
        assert_eq!(EAC3_MAX_FRAME_BYTES, 2048 * 2);
    }

    #[test]
    fn frame_rules() {
        let ok = eac3_info();
        assert_eq!(check(&ok), Ok(()));
        let dep = FrameInfo {
            substream: Some(Substream {
                stream_type: StreamType::Dependent,
                id: 0,
            }),
            ..ok
        };
        assert!(matches!(check(&dep), Err(Violation::Eac3Substream { .. })));
        let three_blocks = FrameInfo { blocks: 3, ..ok };
        assert_eq!(check(&three_blocks), Err(Violation::Eac3Blocks(3)));
        let rate = FrameInfo {
            bit_rate: 3_100_000,
            ..ok
        };
        assert_eq!(check(&rate), Err(Violation::Eac3BitRate(3_100_000)));
        let fs = FrameInfo {
            sample_rate: 44_100,
            ..ok
        };
        assert_eq!(check(&fs), Err(Violation::SampleRate(44_100)));
        let ac3 = FrameInfo {
            codec: Codec::Ac3,
            bsid: 6,
            substream: None,
            ..ok
        };
        assert_eq!(check(&ac3), Err(Violation::Ac3Bsid(6)));
        let ac3_fast = FrameInfo {
            bsid: 8,
            bit_rate: 640_000,
            ..ac3
        };
        assert_eq!(check(&ac3_fast), Err(Violation::Ac3BitRate(640_000)));
        assert_eq!(
            check(&FrameInfo { dialnorm: 0, ..ok }),
            Err(Violation::Dialnorm)
        );
        assert_eq!(
            check(&FrameInfo { acmod: 0, ..ok }),
            Err(Violation::DualMono)
        );
    }

    #[test]
    fn descriptor_fields_follow_tables_g2_g3() {
        let f = eac3_descriptor_fields(0, 7, None).unwrap();
        assert_eq!(
            (
                f.audio_service_type,
                f.number_of_channels,
                f.full_service_flag
            ),
            (0, 4, true)
        );
        assert_eq!(
            eac3_descriptor_fields(0, 2, Some(2))
                .unwrap()
                .number_of_channels,
            3
        );
        assert_eq!(
            eac3_descriptor_fields(0, 2, Some(1))
                .unwrap()
                .number_of_channels,
            2
        );
        assert_eq!(
            eac3_descriptor_fields(0, 1, None)
                .unwrap()
                .number_of_channels,
            0
        );
        assert!(
            !eac3_descriptor_fields(1, 7, None)
                .unwrap()
                .full_service_flag
        ); // ME
        assert!(
            eac3_descriptor_fields(2, 2, None)
                .unwrap()
                .full_service_flag
        ); // VI
        assert!(
            !eac3_descriptor_fields(7, 1, None)
                .unwrap()
                .full_service_flag
        ); // VO
        assert!(
            eac3_descriptor_fields(7, 2, None)
                .unwrap()
                .full_service_flag
        ); // karaoke
        assert_eq!(
            eac3_descriptor_fields(5, 2, None),
            Err(DescriptorError::MonoOnly { bsmod: 5 })
        );
        assert_eq!(
            eac3_descriptor_fields(0, 0, None),
            Err(DescriptorError::DualMono)
        );
    }
}
