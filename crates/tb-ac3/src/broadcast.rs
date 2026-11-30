//! What an AC-3 or E-AC-3 elementary stream must satisfy to go on air in a cable or ATSC
//! transport stream, and what the transport layer needs to know about it. Every constant and
//! rule carries the clause it comes from.
//!
//! The sources: A/53 Part 5:2014 (AC-3 in ATSC), A/53 Part 6:2013 (E-AC-3 in ATSC), A/52:2012
//! Annex A (AC-3 in the MPEG-2 multiplex), Annex E (E-AC-3, its substreams) and Annex G (E-AC-3
//! in the MPEG-2 multiplex), A/53 Part 3:2013 (service types, descriptors), and SCTE 54 2024,
//! which makes the ATSC rules the cable rules: AC-3 per A/53 Part 5 and E-AC-3 per A/53 Part 6
//! (SCTE 54 §7.3, p.13), the audio T-STD per A/52 Annex A §A4.4 and Annex G §G3.6.1 (SCTE 54
//! §7.1.2, p.12).
//!
//! # Substreams and 7.1
//!
//! An E-AC-3 stream can carry several substreams (A/52 §E2.3.1.2, p.160). What ATSC allows
//! depends on the service_type of the virtual channel ([`ServiceType`]):
//!
//! - **service_type 2 (digital television) and 3 (audio)**, what a cable channel normally is:
//!   the stream "shall consist of a single independent substream", strmtyp `00`,
//!   substreamid `000` (A/53 Part 6 §7.1.5, p.11), and "for a main audio service, the maximum
//!   number of audio channels shall be 5.1" (§7.1, p.11). No dependent substream, so no 7.1.
//!   ME as a main service is prohibited (§7.1.2).
//! - **service_type 7 (parameterized service, A/71)**: a main service of up to 7.1 (§7.2,
//!   p.11). At most four independent substreams, ids 0–3 (§7.2.8, §7.2.8.1); at most one
//!   dependent substream, id 0, which belongs to independent substream 0 (§7.2.8, §7.2.8.2).
//!   A main service of up to 5.1 has no dependent substream (§7.2.8.3). One of more than 5.1
//!   has independent substream 0 in 3/2 (acmod 7) carrying a downmix of the whole program, with
//!   lfeon 1, and the one dependent substream with the added channels (§7.2.8.4, p.13; the
//!   structure is §10.2–§10.3). An associated service in independent substream 1–3 has at most
//!   5.1 (§5.1, §7.2.8). Such a channel also needs A/71's component_list_descriptor in the VCT
//!   (§7.2.9), which is outside this crate.
//!
//! For every service type: 48 kHz, bsid 16 and six blocks in every frame (§5.1); all
//! substreams together from 32 to 3024 kbit/s (§5.1: the limit applies "regardless of the
//! substream configurations"); acmod 1–7 (§5.3). The access unit, 1536 samples of every
//! substream, goes whole into one PES packet, starting with independent substream 0 (A/52
//! §G3.3, p.259–260), and the audio buffer is 12896 bytes whatever the substreams
//! ([`EAC3_AUDIO_BUFFER_BYTES`]): BSdec is one access unit at 3024 kbit/s, so a stream within
//! the rate limit fits.
//!
//! A/53 Part 6 §7.2.8.4 says the dependent substream of 7.1 has acmod `010`; its own §10.2 and
//! A/52's chanmap example (§E2.3.1.8, p.163) put the four surround channels in it (acmod `110`,
//! chanmap Ls, Rs, Lrs/Rrs). The two cannot both hold, so [`check_access_unit`] limits what both
//! agree on: the program as a decoder outputs it has at most 7.1 channels with LFE
//! [inferred].
//!
//! [`check`] applies the rules to one frame that is a whole access unit: independent substream
//! 0 alone, which is what service types 2 and 3 allow. [`check_access_unit`] applies them to an
//! [`inspect_access_unit`](crate::inspect::inspect_access_unit)ed access unit for a given
//! service type. Rules about the stream over time (the same layout in every access unit) are
//! the caller's.

use crate::config::Codec;
use crate::eac3::parse::StreamType;
use crate::inspect::{AccessUnitInfo, FrameInfo};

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

/// E-AC-3, service_type 7: the most independent substreams, ids 0 to 3 (A/53 Part 6:2013
/// §7.2.8, §7.2.8.1, p.13).
pub const EAC3_MAX_INDEPENDENT_SUBSTREAMS: usize = 4;

/// E-AC-3, service_type 7: the most dependent substreams, one, id 0, of independent substream 0
/// (A/53 Part 6:2013 §7.2.8, §7.2.8.2, p.13).
pub const EAC3_MAX_DEPENDENT_SUBSTREAMS: usize = 1;

/// E-AC-3: the most channels of a main service on service_type 2 and 3, 5.1 (A/53 Part 6:2013
/// §7.1, p.11), and of an associated service in its own independent substream on any service
/// type (§5.1, §7.2.8). LFE counts as one.
pub const EAC3_MAX_CHANNELS_5_1: usize = 6;

/// E-AC-3: the most channels of a main service on service_type 7, 7.1 (A/53 Part 6:2013 §7.2,
/// §7.2.8.4, p.11–13). LFE counts as one.
pub const EAC3_MAX_CHANNELS_7_1: usize = 8;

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

/// The ATSC service_type of the virtual channel that carries a program (A/53 Part 3:2013
/// §5.1.3, p.10–11; A/65 Table 6.7). It decides which E-AC-3 substreams a stream may have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ServiceType {
    /// 0x02, ATSC digital television (A/53 Part 3 §5.1.3.1). One independent substream, up to
    /// 5.1 (A/53 Part 6 §7.1).
    DigitalTelevision,
    /// 0x03, ATSC audio (A/53 Part 3 §5.1.3.2). The same E-AC-3 rules as 0x02.
    Audio,
    /// 0x07, parameterized service (A/71; A/53 Part 3 §5.1.3.3). Up to 7.1 with a dependent
    /// substream, and associated services in independent substreams 1–3 (A/53 Part 6 §7.2).
    Parameterized,
}

impl ServiceType {
    /// The service_type code.
    pub fn code(self) -> u8 {
        match self {
            ServiceType::DigitalTelevision => 0x02,
            ServiceType::Audio => 0x03,
            ServiceType::Parameterized => 0x07,
        }
    }

    /// The most channels of the main service, LFE counted as one: 6 (5.1) or 8 (7.1).
    pub fn max_main_channels(self) -> usize {
        match self {
            ServiceType::DigitalTelevision | ServiceType::Audio => EAC3_MAX_CHANNELS_5_1,
            ServiceType::Parameterized => EAC3_MAX_CHANNELS_7_1,
        }
    }
}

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
    /// strmtyp 2 (converted from AC-3), which no service type allows.
    #[error(
        "E-AC-3 strmtyp 2 (converted from AC-3); every substream must be strmtyp 0 or 1 (A/53 \
         Part 6 §7.1.5, §7.2.8.1, §7.2.8.2)"
    )]
    ConvertedSubstream,
    /// Service types 2 and 3: more than one substream.
    #[error(
        "E-AC-3 with {independent} independent and {dependent} dependent substreams; service_type \
         2 and 3 allow independent substream 0 alone (A/53 Part 6 §7.1.5)"
    )]
    SingleSubstreamOnly {
        /// Independent substreams in the access unit.
        independent: usize,
        /// Dependent substreams in the access unit.
        dependent: usize,
    },
    /// Service type 7: more than four independent substreams.
    #[error("E-AC-3 with {0} independent substreams; at most 4 (A/53 Part 6 §7.2.8)")]
    TooManyIndependent(usize),
    /// Service type 7: more than one dependent substream.
    #[error("E-AC-3 with {0} dependent substreams; at most 1 (A/53 Part 6 §7.2.8)")]
    TooManyDependent(usize),
    /// Service type 7: a dependent substream that belongs to an independent substream other
    /// than 0.
    #[error(
        "a dependent substream of independent substream {0}; only substream 0 may have one \
         (A/53 Part 6 §7.2.8)"
    )]
    DependentOfAssociated(u8),
    /// The main service has more channels than the service type allows.
    #[error(
        "main service of {channels} channels; service_type {service:#04x} allows {max} \
         (A/53 Part 6 §7.1, §7.2)"
    )]
    MainChannels {
        /// Channels a decoder of the whole program outputs, LFE included.
        channels: usize,
        /// The limit.
        max: usize,
        /// The service_type code.
        service: u8,
    },
    /// A dependent substream that adds no channel: a main service of up to 5.1 has none.
    #[error(
        "a dependent substream on a main service of {0} channels; up to 5.1 has none \
         (A/53 Part 6 §7.2.8.3)"
    )]
    DependentWithoutExtension(usize),
    /// More than 5.1 channels with independent substream 0 not in 3/2 with LFE.
    #[error(
        "more than 5.1 channels needs independent substream 0 in 3/2 with LFE; it has acmod \
         {acmod}, lfeon {lfeon} (A/53 Part 6 §7.2.8.4)"
    )]
    ExtensionCore {
        /// acmod of independent substream 0.
        acmod: u8,
        /// lfeon of independent substream 0.
        lfeon: bool,
    },
    /// All substreams together outside 32–3024 kbit/s.
    #[error(
        "E-AC-3 access unit at {0} bit/s; all substreams together must be 32000..=3024000 \
         (A/53 Part 6 §5.1)"
    )]
    TotalBitRate(u32),
    /// Music and effects as the main service where the service type prohibits it.
    #[error(
        "bsmod 1 (music and effects) is prohibited for service_type 2 and 3 (A/53 Part 6 §7.1.2)"
    )]
    MusicAndEffects,
    /// dialnorm 0, which is reserved, so the frame does not say its loudness.
    #[error(
        "dialnorm 0 is reserved (A/52 §5.4.2.8); the stream must state its loudness (A/53 Part 5 §5.5, Part 6 §5.5)"
    )]
    Dialnorm,
}

/// The rules every frame of either syntax meets: 48 kHz; acmod 1..=7; dialnorm not 0.
fn check_common(info: &FrameInfo) -> Result<(), Violation> {
    if info.sample_rate != SAMPLE_RATE_HZ {
        return Err(Violation::SampleRate(info.sample_rate));
    }
    if info.acmod == 0 {
        return Err(Violation::DualMono);
    }
    if info.dialnorm == 0 {
        return Err(Violation::Dialnorm);
    }
    Ok(())
}

/// The rules every E-AC-3 frame meets, whatever its substream: [`check_common`], bsid 16, six
/// blocks (A/53 Part 6 §5.1), strmtyp 0 or 1 (§7.1.5, §7.2.8.1, §7.2.8.2).
fn check_eac3_frame(info: &FrameInfo) -> Result<(), Violation> {
    check_common(info)?;
    if info.codec != Codec::Eac3 || info.bsid != EAC3_BSID {
        return Err(Violation::Eac3Bsid(info.bsid));
    }
    if info.blocks != EAC3_BLOCKS {
        return Err(Violation::Eac3Blocks(info.blocks));
    }
    if info
        .substream
        .is_some_and(|s| s.stream_type == StreamType::ConvertedFromAc3)
    {
        return Err(Violation::ConvertedSubstream);
    }
    Ok(())
}

/// Checks one frame that is a whole access unit, against the rules for a service of ATSC
/// service_type 2 or 3 (digital television, audio), which is what a cable channel carries:
///
/// - both: 48 kHz; acmod 1..=7; dialnorm not 0;
/// - AC-3: bsid 8, at most 448 kbit/s (A/53 Part 5 §5.1, §5.3);
/// - E-AC-3: bsid 16, six blocks, 32..=3024 kbit/s, strmtyp 0 with substreamid 0 (A/53 Part 6
///   §5.1, §7.1.5).
///
/// A frame of any other substream fails with [`Violation::Eac3Substream`]: on service types 2
/// and 3 it is not allowed at all, and on service type 7 it is judged with the frames around
/// it by [`check_access_unit`]. The first broken rule is returned.
pub fn check(info: &FrameInfo) -> Result<(), Violation> {
    check_common(info)?;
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

/// Checks an access unit, every substream of it, against the rules for `service`. An access
/// unit of one AC-3 frame is judged by [`check`] (A/53 Part 5). For E-AC-3:
///
/// - every frame: 48 kHz, bsid 16, six blocks, acmod 1..=7, dialnorm not 0, strmtyp 0 or 1
///   (A/53 Part 6 §5.1, §5.3, §7.1.5, §7.2.8.1–2); no AC-3 frame inside (bsid 16, §5.1);
/// - all substreams together: 32..=3024 kbit/s (§5.1);
/// - service_type 2 and 3: independent substream 0 alone (§7.1.5), not music and effects when
///   the stream says its bsmod (§7.1.2);
/// - service_type 7: at most four independent substreams and one dependent substream, the
///   dependent one of independent substream 0 (§7.2.8);
/// - the main service (independent substream 0 with its dependents) at most 5.1 on service
///   type 2 and 3, 7.1 on 7 (§7.1, §7.2); with a dependent substream, more than 5.1, with
///   independent substream 0 in 3/2 with LFE (§7.2.8.3, §7.2.8.4).
///
/// An associated service in independent substream 1–3 has no dependent substream, so it has at
/// most 3/2 + LFE, the 5.1 of §5.1, by its acmod. The order of the substreams is checked by
/// [`inspect_access_unit`](crate::inspect::inspect_access_unit). The first broken rule is
/// returned.
pub fn check_access_unit(au: &AccessUnitInfo, service: ServiceType) -> Result<(), Violation> {
    let frames = au.frames();
    let main = au.main();
    if frames.len() == 1 && main.codec == Codec::Ac3 {
        return check(main);
    }
    for f in frames {
        check_eac3_frame(f)?;
    }
    let rate = au.bit_rate();
    if !(EAC3_MIN_BIT_RATE..=EAC3_MAX_BIT_RATE).contains(&rate) {
        return Err(Violation::TotalBitRate(rate));
    }
    let independent = au.independent_substreams();
    let dependent = au.dependent_substreams();
    match service {
        ServiceType::DigitalTelevision | ServiceType::Audio => {
            if independent != 1 || dependent != 0 {
                return Err(Violation::SingleSubstreamOnly {
                    independent,
                    dependent,
                });
            }
            if main.bsmod == Some(1) {
                return Err(Violation::MusicAndEffects);
            }
        }
        ServiceType::Parameterized => {
            if independent > EAC3_MAX_INDEPENDENT_SUBSTREAMS {
                return Err(Violation::TooManyIndependent(independent));
            }
            if dependent > EAC3_MAX_DEPENDENT_SUBSTREAMS {
                return Err(Violation::TooManyDependent(dependent));
            }
            // The dependent substreams of substream 0 come right after it; any later one
            // belongs to the independent substream before it.
            let mut owner = 0u8;
            for f in frames {
                match f.substream {
                    Some(s) if s.stream_type == StreamType::Dependent => {
                        if owner != 0 {
                            return Err(Violation::DependentOfAssociated(owner));
                        }
                    }
                    Some(s) => owner = s.id,
                    None => owner = 0,
                }
            }
        }
    }
    let program = au.program(0).ok_or(Violation::Eac3Substream {
        stream_type: StreamType::Independent,
        id: 0,
    })?;
    let channels = program.channels();
    let max = service.max_main_channels();
    if channels > max {
        return Err(Violation::MainChannels {
            channels,
            max,
            service: service.code(),
        });
    }
    if program.dependents > 0 {
        if channels <= EAC3_MAX_CHANNELS_5_1 {
            return Err(Violation::DependentWithoutExtension(channels));
        }
        let core = program.independent;
        if core.acmod != 7 || !core.lfeon {
            return Err(Violation::ExtensionCore {
                acmod: core.acmod,
                lfeon: core.lfeon,
            });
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
    /// Table G.3 allows number_of_channels `101` (more than 5.1) only for a complete main
    /// service.
    #[error(
        "bsmod {bsmod} with more than 5.1 channels; number_of_channels '101' requires complete \
         main (A/52 Table G.3)"
    )]
    ExtendedNotCompleteMain {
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

/// The descriptor fields of a program of `channels` channels, LFE counted as one, whose
/// independent substream 0 has `bsmod`, `acmod` and `dsurmod`: [`eac3_descriptor_fields`] for
/// up to 5.1, and for more (a 7.1 program of independent substream 0 with a dependent
/// substream) number_of_channels `101`, which Table G.3 (A/52 p.266) allows only with
/// audio_service_type `000` (complete main) and full_service_flag 1. number_of_channels
/// describes "independent substream 0 (and any dependent substreams associated with
/// independent substream 0)" (A/52 §G3.5, p.265); `channels` is
/// [`ProgramInfo::channels`](crate::inspect::ProgramInfo::channels) of program 0.
pub fn eac3_program_descriptor_fields(
    bsmod: u8,
    acmod: u8,
    dsurmod: Option<u8>,
    channels: usize,
) -> Result<Eac3DescriptorFields, DescriptorError> {
    let mut f = eac3_descriptor_fields(bsmod, acmod, dsurmod)?;
    if channels > EAC3_MAX_CHANNELS_5_1 {
        if f.audio_service_type != 0 {
            return Err(DescriptorError::ExtendedNotCompleteMain {
                bsmod: f.audio_service_type,
            });
        }
        f.number_of_channels = 0b101;
    }
    Ok(f)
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
            chanmap: None,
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
