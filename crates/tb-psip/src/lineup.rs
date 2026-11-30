//! A carrier's programs, validated as a whole.
//!
//! The rules checked when a [`Carrier`] is made:
//! - PMT and elementary PIDs in 0x0030–0x1FEF (SCTE 54-2024 §7.9.4, p.23), all distinct;
//! - program numbers non-zero and distinct (Rec. §2.4.4.3; A/65 footnote 7);
//! - virtual channel numbers two-part, 1–999 each, distinct (A/65 §6.3.2, p.35; SCTE 54
//!   §7.8.1.1, p.17);
//! - source ids 0x0001–0x0FFF and distinct (A/65 §6.3.2, p.37);
//! - at most three audio streams per program (the modulator's MPTS limit, manual §4.2), AC-3
//!   or E-AC-3, with at least one complete main service (SCTE 54 §7.3, p.14), at most one
//!   stream labeled primary (A/53-3 §5.8.1.4; SCTE 54 §7.9.3.6), distinct mainid values on
//!   the main services of both codecs (A/53-3 §5.4.2; SCTE 54 §7.6, p.15); audio streams that
//!   share language and service type (bsmod or audio_service_type) carry a component name
//!   (A/65 §6.9.7, p.74; SCTE 54 §7.9.3.9);
//! - on service_type 0x02 and 0x03, an AC-3 complete main service in every program with
//!   audio (A/53-3 §5.1.3.1, §5.1.3.2, p.10-11; [`check_service_audio`]);
//! - E-AC-3 of more than 5.1 only on a channel of service_type 0x07 (A/53-6 §7.1, §7.2;
//!   [`check_service_audio`]), and no track's descriptor saying more channels than its
//!   [`Audio::max_channels`], which the component_list_descriptor of a 0x07 channel announces;
//! - H.264 video at High or Main profile, Level 3.0, 4.0 or 4.2 (SCTE 128-1 §7.2, Table 6,
//!   p.10-11);
//! - every PMT one section of at most 1,024 bytes ([`PMT_MAX`]) with the longest rating its program can
//!   have: the longest US rating always, and the rating systems of our own through
//!   [`Carrier::check_ratings`].

use std::collections::HashSet;

use tb_ts::Pid;
use tb_ts::section::Version;

use crate::Error;
use crate::descriptor::{Ac3Descriptor, CaptionService, Descriptor, Eac3Descriptor, MaxChannels};
use crate::rating::{Advisory, RatingSystem, UsRating};
use crate::text::{Lang, Mss, ShortName};

/// A `program_number`, never 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProgramNumber(u16);

impl ProgramNumber {
    /// `n` if non-zero.
    pub const fn new(n: u16) -> Option<Self> {
        if n == 0 { None } else { Some(Self(n)) }
    }
    /// The number.
    pub const fn get(self) -> u16 {
        self.0
    }
}

/// A PID allowed for PMTs and elementary streams on cable: 0x0030–0x1FEF.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EsPid(Pid);

impl EsPid {
    /// `v` if in range.
    pub fn new(v: u16) -> Result<Self, Error> {
        if (0x0030..=0x1FEF).contains(&v) {
            Pid::new(v).map(EsPid).map_err(|_| Error::Invalid("PID"))
        } else {
            Err(Error::Lineup(format!("PID {v:#x} outside 0x0030-0x1FEF")))
        }
    }
    /// The PID.
    pub const fn pid(self) -> Pid {
        self.0
    }
}

/// A `source_id` we allocate: 0x0001–0x0FFF.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SourceId(u16);

impl SourceId {
    /// `v` if in range.
    pub const fn new(v: u16) -> Option<Self> {
        if v >= 1 && v <= 0x0FFF {
            Some(Self(v))
        } else {
            None
        }
    }
    /// The value.
    pub const fn get(self) -> u16 {
        self.0
    }
}

/// A two-part virtual channel number, `major.minor`, each 1–999.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChannelNumber {
    major: u16,
    minor: u16,
}

impl ChannelNumber {
    /// `major.minor` if both are in 1..=999.
    pub const fn new(major: u16, minor: u16) -> Option<Self> {
        if major >= 1 && major <= 999 && minor >= 1 && minor <= 999 {
            Some(Self { major, minor })
        } else {
            None
        }
    }
    /// Parses `"20.1"` or `"20-1"`.
    pub fn parse(s: &str) -> Option<Self> {
        let (a, b) = s.split_once(['.', '-'])?;
        Self::new(a.trim().parse().ok()?, b.trim().parse().ok()?)
    }
    /// major_channel_number.
    pub const fn major(self) -> u16 {
        self.major
    }
    /// minor_channel_number.
    pub const fn minor(self) -> u16 {
        self.minor
    }
}

impl std::fmt::Display for ChannelNumber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// `service_type` (A/53-3 §5.1.3, `docs/notes/standards-digest.md` §2.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ServiceType {
    /// 0x02: ATSC digital television: MPEG-2 or AVC video (A/53-3 Amendment 1 §1.2-1.3) with
    /// AC-3 or E-AC-3 audio. A program with audio "shall" have an AC-3 complete main
    /// service (A/53-3 §5.1.3.1, p.10). The clause is not limited to terrestrial use, and
    /// cable takes it too: SCTE 54 §7.3 holds E-AC-3 to A/53-6, whose §7.1 adds E-AC-3 only
    /// beside that AC-3 one. E-AC-3 alone needs [`ServiceType::Parameterized`].
    DigitalTv,
    /// 0x03: ATSC audio only. The same AC-3 complete main rule (A/53-3 §5.1.3.2, p.11).
    AudioOnly,
    /// 0x07: parameterized service (A/71 §4; A/53-3 §5.1.3.3). Its VCT entry carries
    /// component_list_descriptor()s naming the stream types a receiver must decode
    /// ([`crate::tables::component_lists`]); an E-AC-3 main service may be up to 7.1, as
    /// independent substream 0 (a 5.1 downmix) with dependent substream 0 (A/53-6 §7.2,
    /// §7.2.8.4). A receiver that does not know 0x07, or lacks a decoder the descriptor names,
    /// does not offer the channel (A/71 Annex B.1).
    Parameterized,
}

impl ServiceType {
    /// The 6-bit code.
    pub const fn code(self) -> u8 {
        match self {
            ServiceType::DigitalTv => 0x02,
            ServiceType::AudioOnly => 0x03,
            ServiceType::Parameterized => 0x07,
        }
    }

    /// The most channels of an E-AC-3 main service, LFE counted: 6 (5.1) on 0x02 and 0x03
    /// (A/53-6 §7.1, p.11), 8 (7.1) on 0x07 (§7.2).
    pub const fn max_audio_channels(self) -> u8 {
        match self {
            ServiceType::DigitalTv | ServiceType::AudioOnly => 6,
            ServiceType::Parameterized => 8,
        }
    }
}

/// The video codec and its PMT signaling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    /// MPEG-2 video, stream_type 0x02.
    Mpeg2,
    /// H.264, stream_type 0x1B (SCTE 128-2 §6.3.1; A/53-3 Amendment 1 §5.7.4), with the AVC
    /// video descriptor's fields. The whole stream conforms to them: a stream may use a lower
    /// level or a subset of the profile's tools, never more (H.222.0 §2.6.65, p.97). So a
    /// program whose video may come from several sources (its encoder, a passed-through
    /// input) states the most that any of them uses.
    ///
    /// The stream carries VUI with timing information in every SPS (SCTE 128-1 Table 6), so no
    /// AVC_timing_and_HRD_descriptor is needed (H.222.0 §2.6.66, p.97) and the T-STD uses the
    /// leak method (H.222.0 §2.14.3.1, p.138).
    H264 {
        /// profile_idc: 100 High or 77 Main (SCTE 128-1 Table 6, p.11).
        profile_idc: u8,
        /// constraint_set0..5 flags and AVC_compatible_flags as in the SPS byte.
        /// constraint_set1_flag is 1 for Main and 0 for High (SCTE 128-1 Table 6).
        constraint_flags: u8,
        /// level_idc: 30, 40 or 42 (SCTE 128-1 §7.2, Tables 9A-9C).
        level_idc: u8,
    },
}

impl VideoCodec {
    /// The PMT stream_type.
    pub const fn stream_type(self) -> u8 {
        match self {
            VideoCodec::Mpeg2 => 0x02,
            VideoCodec::H264 { .. } => 0x1B,
        }
    }
}

/// The video elementary stream of a program. It is also the PCR PID.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Video {
    /// The PID.
    pub pid: EsPid,
    /// The codec.
    pub codec: VideoCodec,
    /// Caption services in the picture user data (empty: no caption descriptor).
    pub captions: Vec<CaptionService>,
    /// Send an STD_descriptor with leak_valid_flag 1 (H.222.0 §2.6.32): the receiver's
    /// T-STD moves this stream's data from MBn to EBn by the leak method even when its
    /// pictures carry a coded vbv_delay (MPEG-2 passed through from an input that codes one;
    /// `tb_passthrough::VbvDelay`). Without it, H.222.0 §2.4.2.3 has such a stream use the
    /// vbv_delay method, a schedule the multiplexer's delivery does not follow.
    pub leak_valid: bool,
}

/// The codec of an audio elementary stream, with its descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AudioCodec {
    /// AC-3, stream_type 0x81 (A/53-3 §5.7.1; A/52 Annex A), with its AC-3 audio descriptor.
    Ac3(Ac3Descriptor),
    /// E-AC-3, stream_type 0x87 (A/53-3 §5.7.3; A/52 Annex G §G3.1), with its E-AC-3 audio
    /// descriptor.
    Eac3(Eac3Descriptor),
}

impl AudioCodec {
    /// The PMT stream_type: 0x81 or 0x87.
    pub const fn stream_type(&self) -> u8 {
        match self {
            AudioCodec::Ac3(_) => 0x81,
            AudioCodec::Eac3(_) => 0x87,
        }
    }

    /// The language in the descriptor.
    pub const fn lang(&self) -> Lang {
        match self {
            AudioCodec::Ac3(a) => a.lang,
            AudioCodec::Eac3(e) => e.lang,
        }
    }

    /// The type of service: bsmod (AC-3) or audio_service_type (E-AC-3). Their values mean
    /// the same: 0 complete main, 2 visually impaired, and so on (A/52 Table 5.7, Table G.2).
    pub const fn service_type(&self) -> u8 {
        match self {
            AudioCodec::Ac3(a) => a.bsmod,
            AudioCodec::Eac3(e) => e.audio_service_type,
        }
    }

    /// The mainid of a main service: AC-3 with bsmod below 2, or E-AC-3 that sends one.
    pub fn mainid(&self) -> Option<u8> {
        match self {
            AudioCodec::Ac3(a) => (a.bsmod < 2).then_some(a.mainid),
            AudioCodec::Eac3(e) => e.main.map(|(m, _)| m),
        }
    }

    /// Labeled primary (priority 01, A/52 Table A4.6).
    pub fn primary(&self) -> bool {
        match self {
            AudioCodec::Ac3(a) => a.bsmod < 2 && a.priority == 1,
            AudioCodec::Eac3(e) => e.primary(),
        }
    }

    /// A complete main service: bsmod or audio_service_type 0 (always a full service here).
    pub const fn complete_main(&self) -> bool {
        self.service_type() == 0
    }

    /// The descriptor for the PMT and for EIT events.
    pub fn descriptor(&self) -> Descriptor {
        match self {
            AudioCodec::Ac3(a) => Descriptor::Ac3(a.clone()),
            AudioCodec::Eac3(e) => Descriptor::Eac3(e.clone()),
        }
    }

    /// The AC-3 descriptor, for an AC-3 stream.
    pub const fn ac3(&self) -> Option<&Ac3Descriptor> {
        match self {
            AudioCodec::Ac3(a) => Some(a),
            AudioCodec::Eac3(_) => None,
        }
    }

    /// The E-AC-3 descriptor, for an E-AC-3 stream.
    pub const fn eac3(&self) -> Option<&Eac3Descriptor> {
        match self {
            AudioCodec::Ac3(_) => None,
            AudioCodec::Eac3(e) => Some(e),
        }
    }
}

/// An audio elementary stream: AC-3 (stream_type 0x81) or E-AC-3 (0x87).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Audio {
    /// The PID.
    pub pid: EsPid,
    /// The codec and its descriptor. The language is also sent in an ISO 639 descriptor.
    pub codec: AudioCodec,
    /// ISO 639 audio_type (0x00, or 0x03 for described video).
    pub audio_type: u8,
    /// A component name, required when two tracks share language and service type.
    pub component_name: Option<Mss>,
    /// The most channels the track may carry in any of its modes, LFE counted. On a channel
    /// of service_type 0x07 it is the max_channels of the E-AC-3 component (A/53-6 §7.2.9
    /// Table 7.1: "the maximum number of audio channels which might be carried"), so it stays
    /// as configured while an `auto` track changes its mode. Every descriptor of the track,
    /// the lineup's and each one on air, says at most this many.
    pub max_channels: MaxChannels,
}

/// Where the extended text of a channel or event is (A/65 Table 6.6, p.33).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum EtmLocation {
    /// No ETM.
    #[default]
    None,
    /// In this transport stream.
    Here,
}

impl EtmLocation {
    /// The 2-bit code.
    pub const fn code(self) -> u8 {
        match self {
            EtmLocation::None => 0,
            EtmLocation::Here => 1,
        }
    }
}

/// How a program appears in the channel map.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Channel {
    /// The number the viewer tunes.
    pub number: ChannelNumber,
    /// short_name.
    pub short_name: ShortName,
    /// extended_channel_name, if any.
    pub long_name: Option<Mss>,
    /// The service's stable identity.
    pub source_id: SourceId,
    /// service_type.
    pub service_type: ServiceType,
    /// Hidden from surfing and direct entry.
    pub hidden: bool,
    /// Hidden from the guide too (meaningful only when hidden).
    pub hide_guide: bool,
    /// Where the channel's own ETM is.
    pub etm: EtmLocation,
}

/// One program.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Program {
    /// program_number.
    pub number: ProgramNumber,
    /// The PMT's PID.
    pub pmt_pid: EsPid,
    /// Video, also the PCR PID.
    pub video: Video,
    /// Audio streams, at most three.
    pub audio: Vec<Audio>,
    /// The current event's rating, if rated (PMT program loop, SCTE 54 §7.9.3.11).
    pub rating: Option<Advisory>,
    /// The channel map entry.
    pub channel: Channel,
}

/// The longest PMT section: 1,024 bytes (Rec. §2.4.4.9, `section_length` at most 1,021),
/// over as many transport packets as it takes. The modulator reads every PMT, and was seen to
/// read whole ones of two, three and five packets (226, 522 and 903 bytes; 2026-11-28,
/// `docs/EQAM-420B.md`). A lineup guarantees that no PMT is longer whatever its events are
/// rated, so that the limit is met when the configuration is read and not when a rating
/// arrives.
pub const PMT_MAX: usize = 1024;

/// A carrier's transport stream: its id and programs. Valid by construction: the rules of
/// [`Carrier::new`] hold, and every PMT fits its section whatever US rating the current
/// event has.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Carrier {
    tsid: u16,
    programs: Vec<Program>,
}

/// Checks a program's audio against its service_type.
///
/// Refuses an E-AC-3 stream of more than 5.1 channels (descriptor number_of_channels `101`,
/// a dependent substream) on a program whose service_type does not allow it: on 0x02 and
/// 0x03 an E-AC-3 stream "shall consist of a single independent substream" and a main service
/// has at most 5.1 (A/53-6 §7.1, §7.1.5, p.11). 7.1 needs service_type 0x07 (A/53-6 §7.2) with
/// A/71's component_list_descriptor in the VCT (§7.2.9), which this crate does not make. The
/// lineup ([`Carrier::new`]) and every PMT made for a stream on air
/// ([`crate::build::pmt_table`]) are checked with it.
///
/// It also refuses a track whose descriptor says more channels than its
/// [`Audio::max_channels`] (what the VCT of a 0x07 channel announces), or whose
/// `max_channels` is more than the service type allows.
///
/// On 0x02 and 0x03 it refuses a program with audio but no AC-3 complete main service (bsmod
/// 0): "There shall be at least one audio elementary stream that is an AC-3 complete main
/// audio service (CM)" (A/53-3 §5.1.3.1, §5.1.3.2, p.10-11; A/53-6 §7.1 note). A VI or HI
/// AC-3 track does not count. On 0x07 any number of audio services of either codec is
/// allowed (A/53-6 §7.2).
pub fn check_service_audio(p: &Program) -> Result<(), Error> {
    let n = p.number.get();
    let st = p.channel.service_type;
    let beyond_5_1 = p
        .audio
        .iter()
        .any(|a| a.codec.eac3().is_some_and(|e| e.number_of_channels == 5));
    if beyond_5_1 && st != ServiceType::Parameterized {
        return Err(Error::Lineup(format!(
            "program {n}: E-AC-3 of more than 5.1 channels on service_type 0x{:02X}, which \
             allows one independent substream of at most 5.1 (A/53-6 §7.1, §7.1.5); 7.1 \
             needs service_type 0x07 (A/53-6 §7.2)",
            st.code()
        )));
    }
    for a in &p.audio {
        let max = a.max_channels.get();
        if max > st.max_audio_channels() {
            return Err(Error::Lineup(format!(
                "program {n}: an audio track of up to {max} channels on service_type \
                 0x{:02X}, which allows {} (A/53-6 §7.1, §7.2)",
                st.code(),
                st.max_audio_channels()
            )));
        }
        let says = match &a.codec {
            AudioCodec::Eac3(e) => MaxChannels::of_eac3_code(e.number_of_channels),
            // acmod 1..=7 with LFE at most 3/2 + LFE; "at most n" forms say n (Table A4.5).
            AudioCodec::Ac3(d) => MaxChannels::new(d.max_channels.unwrap_or(match d.acmod {
                1 => 1,
                2 => 2,
                _ => 6,
            })),
        };
        if says.is_some_and(|c| c > a.max_channels) {
            return Err(Error::Lineup(format!(
                "program {n}: an audio descriptor says more channels than the track's most, \
                 {max} (A/53-6 §7.2.9)"
            )));
        }
    }
    let ac3_main = p
        .audio
        .iter()
        .any(|a| a.codec.ac3().is_some() && a.codec.complete_main());
    if st != ServiceType::Parameterized && !p.audio.is_empty() && !ac3_main {
        return Err(Error::Lineup(format!(
            "program {n}: no AC-3 complete main audio service on service_type 0x{:02X}, \
             which needs one (A/53-3 §5.1.3.1, §5.1.3.2); a parameterized service (0x07) \
             may carry E-AC-3-only audio (A/53-6 §7.2)",
            st.code()
        )));
    }
    Ok(())
}

impl Carrier {
    /// Validates and builds the lineup: numbers, channels, source ids and PIDs used once, at
    /// most three audio streams with one primary, names where streams share a language, and a
    /// PMT of at most [`PMT_MAX`] bytes for every program when it carries the longest US rating
    /// ([`UsRating::LONGEST`]; `rating` of a program is not looked at, since it changes with
    /// the current event).
    pub fn new(tsid: u16, programs: Vec<Program>) -> Result<Carrier, Error> {
        let mut pids = HashSet::new();
        let mut numbers = HashSet::new();
        let mut channels = HashSet::new();
        let mut sources = HashSet::new();
        let dup = |what: &str, v: String| Error::Lineup(format!("duplicate {what} {v}"));
        for p in &programs {
            if !numbers.insert(p.number) {
                return Err(dup("program_number", p.number.get().to_string()));
            }
            if !channels.insert(p.channel.number) {
                return Err(dup("channel", p.channel.number.to_string()));
            }
            if !sources.insert(p.channel.source_id) {
                return Err(dup("source_id", p.channel.source_id.get().to_string()));
            }
            for pid in std::iter::once(p.pmt_pid)
                .chain(std::iter::once(p.video.pid))
                .chain(p.audio.iter().map(|a| a.pid))
            {
                if !pids.insert(pid) {
                    return Err(dup("PID", format!("{:#x}", pid.pid().get())));
                }
            }
            let n = p.number.get();
            if let VideoCodec::H264 {
                profile_idc,
                constraint_flags,
                level_idc,
            } = p.video.codec
            {
                // SCTE 128-1 Table 6: constraint_set0, 2 and 3 are 0; constraint_set1 is 0
                // for High and 1 for Main.
                let sets = constraint_flags & 0xF0;
                if !matches!((profile_idc, sets), (100, 0x00) | (77, 0x40))
                    || !matches!(level_idc, 30 | 40 | 42)
                {
                    return Err(Error::Lineup(format!(
                        "program {n}: H.264 must be High (100) or Main (77 with constraint_set1), \
                         constraint_set0, 2 and 3 clear, at level 3.0, 4.0 or 4.2 \
                         (SCTE 128-1 §7.2, Table 6)"
                    )));
                }
            }
            if p.audio.len() > 3 {
                return Err(Error::Lineup(format!(
                    "program {n} has more than 3 audio streams"
                )));
            }
            if !p.audio.is_empty() && !p.audio.iter().any(|a| a.codec.complete_main()) {
                return Err(Error::Lineup(format!(
                    "program {n} has no complete main audio service (SCTE 54 §7.3)"
                )));
            }
            if p.audio.iter().filter(|a| a.codec.primary()).count() > 1 {
                return Err(Error::Lineup(format!(
                    "program {n} has two primary audio streams"
                )));
            }
            check_service_audio(p)?;
            let mut mainids = HashSet::new();
            for (i, a) in p.audio.iter().enumerate() {
                if let AudioCodec::Ac3(d) = &a.codec
                    && d.bit_rate_index > 15
                {
                    return Err(Error::Lineup(
                        "AC-3 above 448 kbit/s (A/53-3 §5.8.1.1)".into(),
                    ));
                }
                if let Some(m) = a.codec.mainid()
                    && !mainids.insert(m)
                {
                    return Err(Error::Lineup(format!(
                        "program {n}: two main audio services with mainid {m} (SCTE 54 §7.6)"
                    )));
                }
                let shared = p.audio.iter().enumerate().any(|(j, b)| {
                    j != i
                        && b.codec.lang() == a.codec.lang()
                        && b.codec.service_type() == a.codec.service_type()
                });
                if shared && a.component_name.is_none() {
                    return Err(Error::Lineup(format!(
                        "program {n}: audio streams share language and service type without a \
                         component name"
                    )));
                }
            }
        }
        let c = Carrier { tsid, programs };
        c.check_pmts(&Advisory::from(UsRating::LONGEST))?;
        Ok(c)
    }

    /// Whether the PMT of every program fits its section when it carries `rating`.
    fn check_pmts(&self, rating: &Advisory) -> Result<(), Error> {
        for p in &self.programs {
            let rated = Program {
                rating: Some(rating.clone()),
                ..p.clone()
            };
            let n = p.number.get();
            let pmt = crate::tables::pmt(&rated, Version::new(0))
                .map_err(|e| Error::Lineup(format!("program {n}: its PMT with a rating: {e}")))?;
            if pmt.len() > PMT_MAX {
                return Err(Error::Lineup(format!(
                    "program {n}: its PMT with the longest rating is {} bytes, and a PMT section \
                     holds {PMT_MAX}: fewer audio streams or captions, shorter audio \
                     names, or fewer rating systems",
                    pmt.len()
                )));
            }
        }
        Ok(())
    }

    /// Whether every PMT still fits its section when events are rated in `systems`, the
    /// rating systems of our own, as well as with a US rating: tried with the longest advisory
    /// they allow ([`Advisory::longest`]). The configuration calls this once; a schedule rated
    /// in the same systems then cannot make a longer PMT.
    pub fn check_ratings(&self, systems: &[RatingSystem]) -> Result<(), Error> {
        self.check_pmts(&Advisory::longest(systems))
    }

    /// transport_stream_id.
    pub fn tsid(&self) -> u16 {
        self.tsid
    }

    /// The programs, in the order given.
    pub fn programs(&self) -> &[Program] {
        &self.programs
    }
}

/// Languages of the audio streams of a program, for the service location descriptor.
pub(crate) fn audio_lang(a: &Audio) -> Lang {
    a.codec.lang()
}
