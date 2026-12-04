//! The descriptors we emit, each from its syntax table (citations per type). Every descriptor
//! is written as tag, length, body; a body over 255 bytes is an error.

use tb_ts::Pid;

use crate::Error;
use crate::rating::Advisory;
use crate::text::{Lang, Mss};

/// A descriptor to write.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Descriptor {
    /// `registration_descriptor` (H.222.0 Table 2-51, p.74): tag 0x05 and a format identifier
    /// such as `GA94` or `AC-3`.
    Registration([u8; 4]),
    /// `data_stream_alignment_descriptor` (tag 0x06) with alignment_type 0x02 (access unit),
    /// required for video on ATSC (A/53-3 §5.4.1, p.12).
    VideoAlignment,
    /// `ISO_639_language_descriptor` (H.222.0 Table 2-64, tag 0x0A) for one language with an
    /// `audio_type` (0x00 undefined, 0x03 visual impaired commentary; Table 2-60, p.78).
    Iso639 {
        /// Language.
        lang: Lang,
        /// audio_type.
        audio_type: u8,
    },
    /// AC-3 audio descriptor (A/52 Annex A Table A4.1, p.116), tag 0x81.
    Ac3(Ac3Descriptor),
    /// E-AC-3 audio descriptor (A/52 Annex G Table G.1, p.262-263), tag 0xCC, required for
    /// every stream of stream_type 0x87 (A/53-3 §5.8.1.3; SCTE 54 §7.9.3.3).
    Eac3(Eac3Descriptor),
    /// `caption_service_descriptor` (A/65 §6.9.2 Table 6.26, p.69), tag 0x86.
    CaptionService(Vec<CaptionService>),
    /// `content_advisory_descriptor` (A/65 §6.9.3 Table 6.27, p.70), tag 0x87, for region 0x01
    /// with no description text (CTA-766-D §4.1, p.6).
    ContentAdvisory(Advisory),
    /// `genre_descriptor` (A/65 §6.9.13 Table 6.38, p.79), tag 0xAB, in an EIT event's
    /// descriptor loop.
    Genre(crate::genre::Genres),
    /// `extended_channel_name_descriptor` (A/65 §6.9.4 Table 6.28, p.71), tag 0xA0.
    ExtendedChannelName(Mss),
    /// `service_location_descriptor` (A/65 §6.9.5 Table 6.29, p.72), tag 0xA1.
    ServiceLocation {
        /// PCR_PID of the program.
        pcr_pid: Pid,
        /// (stream_type, elementary_PID, language or none).
        elements: Vec<(u8, Pid, Option<Lang>)>,
    },
    /// `component_name_descriptor` (A/65 §6.9.7 Table 6.32, p.74), tag 0xA3.
    ComponentName(Mss),
    /// `STD_descriptor` (H.222.0 §2.6.32), tag 0x11: reserved '1111111' and leak_valid_flag.
    Std {
        /// leak_valid_flag: the T-STD uses the leak method for this stream.
        leak_valid: bool,
    },
    /// `AVC_video_descriptor` (H.222.0 Table 2-89, p.96), tag 0x28, with AVC_still_present 0
    /// and AVC_24_hour_picture_flag 0: the stream has no still pictures and no 24-hour
    /// pictures (H.222.0 §2.6.65, p.97; SCTE 128-2 §6.3.2.1), and
    /// Frame_Packing_SEI_not_present_flag 1: nothing is said about frame packing SEI.
    AvcVideo {
        /// profile_idc.
        profile_idc: u8,
        /// constraint_set0..5 flags (6 bits) and AVC_compatible_flags (2 bits), as one byte.
        constraint_flags: u8,
        /// level_idc.
        level_idc: u8,
    },
    /// `component_list_descriptor()` (A/71 §6 Table 6.1, p.8), tag 0xBB, in the VCT entry of a
    /// channel of service_type 0x07: the stream types a receiver must decode to present the
    /// channel. Made by [`crate::tables::component_lists`].
    ComponentList(ComponentList),
}

/// The `format_identifier` of a component: `GA94`, since every stream type we send is one
/// whose use ATSC standardizes (A/71 §6, p.8: "0x4741 3934 ... unless the applicable ATSC
/// standard specifies a different value").
pub const GA94: [u8; 4] = *b"GA94";

/// A/71 §6 (p.8): at most 36 components in one component_list_descriptor.
pub const MAX_COMPONENTS: usize = 36;

/// One `component_list_descriptor()`: the set of stream types that, if a receiver supports
/// them, let it present the channel (A/71 §6). Valid by construction: 1 to
/// [`MAX_COMPONENTS`] components, each stream_type once (§6.1).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ComponentList {
    alternate: bool,
    components: Vec<Component>,
}

impl ComponentList {
    /// The list, or `None` when it is empty, too long, or names a stream_type twice
    /// (A/71 §6, §6.1). `alternate` marks the second, "alternate" set of a channel that has two
    /// (§6: one alone has it `0`).
    pub fn new(alternate: bool, components: Vec<Component>) -> Option<Self> {
        let n = components.len();
        let unique = components.iter().enumerate().all(|(i, c)| {
            components[..i]
                .iter()
                .all(|d| d.stream_type != c.stream_type)
        });
        ((1..=MAX_COMPONENTS).contains(&n) && unique).then_some(ComponentList {
            alternate,
            components,
        })
    }

    /// The alternate flag.
    pub fn alternate(&self) -> bool {
        self.alternate
    }

    /// The components, in order.
    pub fn components(&self) -> &[Component] {
        &self.components
    }
}

/// One component of a [`ComponentList`]: a stream_type with format_identifier [`GA94`] and its
/// `stream_info_details()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Component {
    /// stream_type.
    pub stream_type: u8,
    /// stream_info_details(), as the standard of the stream_type defines it.
    pub details: StreamInfoDetails,
}

/// A component's `stream_info_details()` (A/71 §6, p.9: "as specified in the standard
/// defining the meaning of the value in the stream_type field").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamInfoDetails {
    /// None: length_of_details 0. No ATSC standard we hold defines a structure for MPEG-2
    /// video (0x02), AVC video (0x1B) or AC-3 (0x81); A/71 §4 note 1 says MPEG-2 video and
    /// AC-3 as A/53 constrains them need no signaling at all.
    None,
    /// E-AC-3, stream_type 0x87 on service_type 7 (A/53-6 §7.2.9 Table 7.1, p.14): one byte
    /// of fscod '00' (48 kHz, the only rate A/53-6 §5.1 allows), sourcefscod, reserved '1'
    /// and max_channels.
    Eac3 {
        /// sourcefscod (A/52 §E2.3.1.63): the source was sampled at twice 48 kHz. Our encoder
        /// codes 48 kHz sources: false.
        sourcefscod: bool,
        /// max_channels: the most channels the service might carry, LFE counted.
        max_channels: MaxChannels,
    },
}

/// A channel count 1..=8 (mono to 7.1, LFE counted as one), the most an E-AC-3 main service
/// carries (A/53-6 §7.2, p.11).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MaxChannels(u8);

impl MaxChannels {
    /// `n` if in 1..=8.
    pub const fn new(n: u8) -> Option<Self> {
        if n >= 1 && n <= 8 {
            Some(Self(n))
        } else {
            None
        }
    }

    /// The count.
    pub const fn get(self) -> u8 {
        self.0
    }

    /// The channels an E-AC-3 descriptor's number_of_channels says at most (A/52 Table G.3):
    /// 1 for mono, 2 for stereo, 6 for up to 3/2 + LFE, 8 for more (7.1 is the most A/53-6
    /// §7.2 allows). `None` for 1+1 and reserved codes.
    pub const fn of_eac3_code(number_of_channels: u8) -> Option<Self> {
        match number_of_channels {
            0 => Some(Self(1)),
            2 | 3 => Some(Self(2)),
            4 => Some(Self(6)),
            5 => Some(Self(8)),
            _ => None,
        }
    }
}

/// The fields of an AC-3 audio descriptor that vary (A/52 Table A4.1; values for us in
/// `docs/notes/standards-digest.md` §4.3–4.4).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Ac3Descriptor {
    /// Index 0..=18 of the exact bit rate (A/52 Table A4.3: 32, 40, 48, 56, 64, 80, 96, 112,
    /// 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640 kbit/s). ATSC allows at most
    /// index 15, 448 kbit/s (A/53-3 §5.8.1.1).
    pub bit_rate_index: u8,
    /// surround_mode (dsurmod), usually 0.
    pub surround_mode: u8,
    /// bsmod (0 complete main, 2 visually impaired, ...).
    pub bsmod: u8,
    /// acmod (1..=7; 0, dual mono, is prohibited on cable).
    pub acmod: u8,
    /// `bit_rate_index` is the upper limit of a rate that varies (MSB 1, A/52 Table A4.3;
    /// A/53-3 §5.8.1.1 allows '100000' to '101111').
    pub rate_upper_limit: bool,
    /// A stream whose coding mode follows its source: `num_channels` says "at most this many
    /// channels", LFE counted (1..=6; A/52 Table A4.5, MSB 1), and `acmod` is not sent.
    pub max_channels: Option<u8>,
    /// mainid, for bsmod < 2.
    pub mainid: u8,
    /// priority (1 primary, 2 other, 3 unspecified), for bsmod < 2.
    pub priority: u8,
    /// asvcflags, for bsmod >= 2.
    pub asvcflags: u8,
    /// The language, always sent on cable.
    pub lang: Lang,
}

/// The fields of an E-AC-3 audio descriptor that vary (A/52 Annex G Table G.1, p.262-263),
/// for the one kind of E-AC-3 stream a program of service_type 0x02 or 0x03 may carry: a
/// single independent substream 0 (A/53-6 §7.1.5, p.11) at 48 kHz with `bsid` 16
/// (A/53-6 §5.1, p.8) holding a complete program mix.
///
/// What is written: `bsid_flag` 1 with `bsid` 16; `full_service_flag` 1 (A/53-6 §7.1.1-§7.1.4
/// make CM, VI and HI complete mixes); no `mixinfoexists` and no substream fields (one
/// independent substream; the dependent substream of 7.1 has none either: substream1–3
/// describe independent substreams 1–3, A/52 §G3.5 p.264); `language_flag` 1 with the language, always sent on cable
/// (SCTE 54 §7.9.3.6; A/53-3 §5.8.1.4); `language_flag_2` 0 (no 1+1 mode, A/53-6 §5.3).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Eac3Descriptor {
    /// audio_service_type (Table G.2): 0 complete main (CM), 2 visually impaired (VI),
    /// 3 hearing impaired (HI). Only these three are allowed for service_type 0x02 and 0x03
    /// (A/53-6 §7.1.1-§7.1.4, p.11). It equals the bsmod of independent substream 0
    /// (A/53-3 §5.8.1.3, p.16).
    pub audio_service_type: u8,
    /// number_of_channels (Table G.3): 0 mono, 2 stereo, 3 Dolby Surround stereo, 4 more
    /// than two and up to 3/2 + LFE, 5 more than 3/2 + LFE (7.1: independent substream 0 with
    /// its dependent substream, A/52 §G3.5 p.265), which Table G.3 allows only for a complete
    /// main service. 1 (1+1) is prohibited (A/53-6 §5.3). 5 is not allowed on service_type
    /// 0x02 and 0x03 (A/53-6 §7.1, §7.1.5, p.11): the lineup refuses it there
    /// ([`crate::lineup::check_service_audio`]).
    pub number_of_channels: u8,
    /// `mainid_flag` 1 with this mainid (0..=7) and priority (1 primary, 2 other,
    /// 3 unspecified; A/52 Table A4.6). A program with several E-AC-3 streams shall send it
    /// (A/52 §G3.5, p.266), mainid unique among the program's main services of both codecs
    /// (A/53-3 §5.4.2; SCTE 54 §7.6). `None` sends no mainid.
    pub main: Option<(u8, u8)>,
    /// `asvc_flag` 1 with this asvc byte: the main services (bit k: mainid k) this associated
    /// service goes with (A/52 §G3.5, p.266). `None` sends none.
    pub asvc: Option<u8>,
    /// The language, always sent on cable.
    pub lang: Lang,
}

impl Eac3Descriptor {
    /// Whether it is labeled primary (priority 01).
    pub fn primary(&self) -> bool {
        self.main.is_some_and(|(_, p)| p == 1)
    }
}

/// One caption service of a caption service descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CaptionService {
    /// Language.
    pub lang: Lang,
    /// Which kind of service.
    pub kind: CaptionKind,
    /// easy_reader.
    pub easy_reader: bool,
    /// wide_aspect_ratio: 16:9 display intended.
    pub wide: bool,
}

/// A CEA-608 line-21 service or a CEA-708 service number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CaptionKind {
    /// digital_cc 0 with line21_field (receivers ignore it; 0 is the usual value).
    Line21 {
        /// line21_field.
        field2: bool,
    },
    /// digital_cc 1 with caption_service_number 1..=63.
    Digital(ServiceNumber),
}

/// A CEA-708 caption service number, 1..=63 (0 is prohibited; A/65 §6.9.2, p.69).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ServiceNumber(u8);

impl ServiceNumber {
    /// `n` if in 1..=63.
    pub const fn new(n: u8) -> Option<Self> {
        if n >= 1 && n <= 63 {
            Some(Self(n))
        } else {
            None
        }
    }
    /// The number.
    pub const fn get(self) -> u8 {
        self.0
    }
}

fn pid13(top3: u8, p: Pid) -> [u8; 2] {
    let v = p.get();
    [(top3 << 5) | ((v >> 8) as u8 & 0x1F), v as u8]
}

impl Descriptor {
    /// The descriptor's tag.
    pub fn tag(&self) -> u8 {
        match self {
            Descriptor::Registration(_) => 0x05,
            Descriptor::VideoAlignment => 0x06,
            Descriptor::Iso639 { .. } => 0x0A,
            Descriptor::Std { .. } => 0x11,
            Descriptor::AvcVideo { .. } => 0x28,
            Descriptor::Ac3(_) => 0x81,
            Descriptor::Eac3(_) => 0xCC,
            Descriptor::CaptionService(_) => 0x86,
            Descriptor::ContentAdvisory(_) => 0x87,
            Descriptor::Genre(_) => 0xAB,
            Descriptor::ExtendedChannelName(_) => 0xA0,
            Descriptor::ServiceLocation { .. } => 0xA1,
            Descriptor::ComponentName(_) => 0xA3,
            Descriptor::ComponentList(_) => 0xBB,
        }
    }

    /// Appends tag, length and body to `out`.
    pub fn write(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        let mut b: Vec<u8> = Vec::new();
        match self {
            Descriptor::Registration(id) => b.extend_from_slice(id),
            Descriptor::VideoAlignment => b.push(0x02),
            Descriptor::Iso639 { lang, audio_type } => {
                b.extend_from_slice(&lang.bytes());
                b.push(*audio_type);
            }
            Descriptor::Std { leak_valid } => b.push(0xFE | u8::from(*leak_valid)),
            Descriptor::AvcVideo {
                profile_idc,
                constraint_flags,
                level_idc,
            } => {
                // AVC_still_present 0, AVC_24_hour_picture_flag 0,
                // Frame_Packing_SEI_not_present_flag 1, reserved '11111'.
                b.extend_from_slice(&[*profile_idc, *constraint_flags, *level_idc, 0x3F]);
            }
            Descriptor::Ac3(a) => {
                if a.bit_rate_index > 18
                    || a.acmod == 0
                    || a.acmod > 7
                    || a.bsmod > 7
                    || a.max_channels.is_some_and(|n| !(1..=6).contains(&n))
                {
                    return Err(Error::Invalid("AC-3 descriptor field out of range"));
                }
                // MSB 0 and acmod, or MSB 1 and the largest channel count less one.
                let num_channels = match a.max_channels {
                    None => a.acmod & 7,
                    Some(n) => 0x08 | (n - 1),
                };
                // sample_rate_code '000' (48 kHz), bsid 8 (A/52 Table A4.2; digest §4.4).
                b.push(0x08);
                // bit_rate_code: MSB 0 exact, 1 upper limit (Table A4.3); surround_mode.
                let code = a.bit_rate_index | if a.rate_upper_limit { 0x20 } else { 0 };
                b.push((code << 2) | (a.surround_mode & 3));
                // bsmod, num_channels, full_svc 1.
                b.push((a.bsmod << 5) | (num_channels << 1) | 1);
                // langcod: reserved, 0xFF on cable (SCTE 54 §7.9.3.1 item 3).
                b.push(0xFF);
                if a.bsmod < 2 {
                    b.push(((a.mainid & 7) << 5) | ((a.priority & 3) << 3) | 0x07);
                } else {
                    b.push(a.asvcflags);
                }
                // textlen 0, text_code 1 (Latin-1).
                b.push(0x01);
                // language_flag 1, language_flag_2 0, reserved '111111'.
                b.push(0xBF);
                b.extend_from_slice(&a.lang.bytes());
            }
            Descriptor::Eac3(e) => {
                // number_of_channels 101 only for complete main (A/52 Table G.3).
                if !matches!(e.audio_service_type, 0 | 2 | 3)
                    || !matches!(
                        (e.number_of_channels, e.audio_service_type),
                        (0 | 2 | 3 | 4, _) | (5, 0)
                    )
                    || e.main.is_some_and(|(m, p)| m > 7 || !(1..=3).contains(&p))
                {
                    return Err(Error::Invalid("E-AC-3 descriptor field out of range"));
                }
                // reserved '1', bsid_flag 1, mainid_flag, asvc_flag, mixinfoexists 0,
                // substream1..3_flag 0.
                b.push(
                    0xC0 | (u8::from(e.main.is_some()) << 5) | (u8::from(e.asvc.is_some()) << 4),
                );
                // reserved '1', full_service_flag 1, audio_service_type, number_of_channels.
                b.push(0xC0 | (e.audio_service_type << 3) | e.number_of_channels);
                // language_flag 1, language_flag_2 0, reserved '1', bsid 16 (A/53-6 §5.1).
                b.push(0xA0 | 16);
                if let Some((mainid, priority)) = e.main {
                    // reserved '111', priority, mainid.
                    b.push(0xE0 | (priority << 3) | mainid);
                }
                if let Some(a) = e.asvc {
                    b.push(a);
                }
                b.extend_from_slice(&e.lang.bytes());
            }
            Descriptor::CaptionService(svcs) => {
                if svcs.is_empty() || svcs.len() > 16 {
                    return Err(Error::Invalid("number_of_services must be 1..=16"));
                }
                b.push(0xE0 | svcs.len() as u8);
                for s in svcs {
                    b.extend_from_slice(&s.lang.bytes());
                    let (digital, low6) = match s.kind {
                        CaptionKind::Line21 { field2 } => (0u8, 0x3E | u8::from(field2)),
                        CaptionKind::Digital(n) => (1u8, n.get()),
                    };
                    // digital_cc, reserved '1', then line21 bits or caption_service_number.
                    b.push((digital << 7) | 0x40 | low6);
                    // easy_reader, wide_aspect_ratio, 14 reserved bits of 1.
                    b.push((u8::from(s.easy_reader) << 7) | (u8::from(s.wide) << 6) | 0x3F);
                    b.push(0xFF);
                }
            }
            Descriptor::ContentAdvisory(a) => {
                a.check()?;
                let count = usize::from(a.us.is_some()) + a.regions.len();
                // reserved '11', rating_region_count.
                b.push(0xC0 | count as u8);
                if let Some(us) = a.us {
                    let dims = us.dimensions();
                    b.push(0x01); // rating_region: US
                    b.push(dims.len() as u8);
                    for (d, v) in dims {
                        b.push(d);
                        b.push(0xF0 | (v & 0x0F));
                    }
                    b.push(0); // rating_description_length 0 (CTA-766-D §4.1)
                }
                for r in &a.regions {
                    b.push(r.region);
                    b.push(
                        u8::try_from(r.values.len())
                            .map_err(|_| Error::TooLong("rated_dimensions"))?,
                    );
                    for &(d, v) in &r.values {
                        b.push(d);
                        b.push(0xF0 | (v & 0x0F));
                    }
                    if r.description.is_empty() {
                        b.push(0);
                    } else {
                        let t = crate::text::Mss::eng(&r.description).to_bytes()?;
                        // rating_description_length: 0 to 80 (A/65 §6.9.3)
                        if t.len() > 80 {
                            return Err(Error::TooLong("rating_description_text"));
                        }
                        b.push(t.len() as u8);
                        b.extend_from_slice(&t);
                    }
                }
            }
            Descriptor::Genre(g) => b.extend_from_slice(&g.body()),
            Descriptor::ExtendedChannelName(m) | Descriptor::ComponentName(m) => m.write(&mut b)?,
            Descriptor::ServiceLocation { pcr_pid, elements } => {
                b.extend_from_slice(&pid13(0b111, *pcr_pid));
                b.push(
                    u8::try_from(elements.len()).map_err(|_| Error::TooLong("number_elements"))?,
                );
                for (st, pid, lang) in elements {
                    b.push(*st);
                    b.extend_from_slice(&pid13(0b111, *pid));
                    b.extend_from_slice(&lang.map_or([0; 3], Lang::bytes));
                }
            }
            Descriptor::ComponentList(l) => {
                // alternate, component_count (1..=36 by construction).
                b.push((u8::from(l.alternate) << 7) | (l.components.len() as u8 & 0x7F));
                for c in &l.components {
                    b.push(c.stream_type);
                    b.extend_from_slice(&GA94);
                    match c.details {
                        StreamInfoDetails::None => b.push(0),
                        StreamInfoDetails::Eac3 {
                            sourcefscod,
                            max_channels,
                        } => {
                            // length_of_details 1 (A/53-6 §7.2.9); fscod '00', sourcefscod,
                            // reserved '1', max_channels.
                            b.push(1);
                            b.push((u8::from(sourcefscod) << 5) | 0x10 | max_channels.get());
                        }
                    }
                }
                // descriptor_length at most 253 (A/71 §6).
                if b.len() > 253 {
                    return Err(Error::TooLong("component_list_descriptor"));
                }
            }
        }
        let len = u8::try_from(b.len()).map_err(|_| Error::TooLong("descriptor"))?;
        out.push(self.tag());
        out.push(len);
        out.extend_from_slice(&b);
        Ok(())
    }
}

/// The bytes of a descriptor loop.
pub fn write_all(ds: &[Descriptor]) -> Result<Vec<u8>, Error> {
    let mut v = Vec::new();
    for d in ds {
        d.write(&mut v)?;
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rating::{Dlsv, UsRating};

    fn bytes(d: Descriptor) -> Vec<u8> {
        let mut v = Vec::new();
        d.write(&mut v).unwrap();
        v
    }

    /// A/65 Table 6.38: tag 0xAB, length, `111` and the count, the codes.
    #[test]
    fn genre() {
        use crate::genre::{Genre, Genres};
        let g = Genres::new([Genre::MOVIE, Genre::named("Western").unwrap()]).unwrap();
        assert_eq!(bytes(Descriptor::Genre(g)), [0xAB, 0x03, 0xE2, 0x22, 0x7F]);
    }

    /// A/71 Table 6.1 with A/53-6 Table 7.1: H.264 with no details, E-AC-3 of at most 7.1.
    #[test]
    fn component_list() {
        let l = ComponentList::new(
            false,
            vec![
                Component {
                    stream_type: 0x1B,
                    details: StreamInfoDetails::None,
                },
                Component {
                    stream_type: 0x87,
                    details: StreamInfoDetails::Eac3 {
                        sourcefscod: false,
                        max_channels: MaxChannels::new(8).unwrap(),
                    },
                },
            ],
        )
        .unwrap();
        assert_eq!(
            bytes(Descriptor::ComponentList(l)),
            vec![
                0xBB, 14, 0x02, 0x1B, b'G', b'A', b'9', b'4', 0, 0x87, b'G', b'A', b'9', b'4', 1,
                0x18
            ]
        );
        let alt = ComponentList::new(
            true,
            vec![Component {
                stream_type: 0x81,
                details: StreamInfoDetails::None,
            }],
        )
        .unwrap();
        assert_eq!(
            bytes(Descriptor::ComponentList(alt)),
            vec![0xBB, 7, 0x81, 0x81, b'G', b'A', b'9', b'4', 0]
        );
        let c = Component {
            stream_type: 0x87,
            details: StreamInfoDetails::None,
        };
        assert!(ComponentList::new(false, vec![]).is_none());
        assert!(ComponentList::new(false, vec![c, c]).is_none());
        assert!(MaxChannels::new(0).is_none() && MaxChannels::new(9).is_none());
        assert_eq!(MaxChannels::of_eac3_code(5).map(MaxChannels::get), Some(8));
        assert_eq!(MaxChannels::of_eac3_code(1), None);
    }

    /// H.222.0 §2.6.32: tag 17, one byte of '1111111' and leak_valid_flag.
    #[test]
    fn std_descriptor() {
        assert_eq!(
            bytes(Descriptor::Std { leak_valid: true }),
            vec![0x11, 1, 0xFF]
        );
        assert_eq!(
            bytes(Descriptor::Std { leak_valid: false }),
            vec![0x11, 1, 0xFE]
        );
    }

    #[test]
    fn ac3_full_form() {
        let d = Descriptor::Ac3(Ac3Descriptor {
            bit_rate_index: 10, // 192 kbit/s
            surround_mode: 0,
            bsmod: 0,
            acmod: 2,
            max_channels: None,
            rate_upper_limit: false,
            mainid: 0,
            priority: 1,
            asvcflags: 0,
            lang: Lang::ENG,
        });
        assert_eq!(
            bytes(d),
            vec![
                0x81, 10, 0x08, 0x28, 0x05, 0xFF, 0x0F, 0x01, 0xBF, b'e', b'n', b'g'
            ]
        );
    }

    /// A/52 Table A4.5: MSB 1 and "≤6" is '1101'; with bsmod 0 and full_svc 1 the byte is
    /// 0b000_1101_1. Out-of-range counts are refused.
    #[test]
    fn ac3_up_to_six_channels() {
        let a = Ac3Descriptor {
            bit_rate_index: 14, // 384 kbit/s
            surround_mode: 0,
            bsmod: 0,
            acmod: 7,
            max_channels: Some(6),
            rate_upper_limit: false,
            mainid: 0,
            priority: 1,
            asvcflags: 0,
            lang: Lang::ENG,
        };
        assert_eq!(bytes(Descriptor::Ac3(a.clone()))[4], 0x1B);
        // bit_rate_code '101110': at most 384 kbit/s.
        let mut upto = a.clone();
        upto.rate_upper_limit = true;
        assert_eq!(bytes(Descriptor::Ac3(upto))[3] >> 2, 0b10_1110);
        let mut two = a.clone();
        two.max_channels = Some(2);
        assert_eq!(bytes(Descriptor::Ac3(two))[4], 0b0001_0011);
        let mut bad = a;
        bad.max_channels = Some(7);
        assert!(Descriptor::Ac3(bad).write(&mut Vec::new()).is_err());
    }

    /// A/52 Table G.1: flags byte 1 1 1 0 0 0 0 0 with a mainid and no asvc; full service,
    /// CM, stereo; language present with bsid 16; priority 01 and mainid 1; "eng".
    #[test]
    fn eac3_main_service() {
        let e = Eac3Descriptor {
            audio_service_type: 0,
            number_of_channels: 2,
            main: Some((1, 1)),
            asvc: None,
            lang: Lang::ENG,
        };
        assert!(e.primary());
        assert_eq!(
            bytes(Descriptor::Eac3(e.clone())),
            vec![0xCC, 7, 0xE0, 0xC2, 0xB0, 0xE9, b'e', b'n', b'g']
        );
        // A described-video service with asvc, no mainid: 5.1 channels.
        let vi = Eac3Descriptor {
            audio_service_type: 2,
            number_of_channels: 4,
            main: None,
            asvc: Some(0x01),
            ..e.clone()
        };
        assert_eq!(
            bytes(Descriptor::Eac3(vi)),
            vec![0xCC, 7, 0xD0, 0xD4, 0xB0, 0x01, b'e', b'n', b'g']
        );
        // More than 5.1 (7.1) in a complete main service: number_of_channels 101.
        let seven = Eac3Descriptor {
            number_of_channels: 5,
            ..e.clone()
        };
        assert_eq!(
            bytes(Descriptor::Eac3(seven)),
            vec![0xCC, 7, 0xE0, 0xC5, 0xB0, 0xE9, b'e', b'n', b'g']
        );
        // ME, 1+1, more than 5.1 other than complete main, and a bad priority are refused.
        for bad in [
            Eac3Descriptor {
                audio_service_type: 1,
                ..e.clone()
            },
            Eac3Descriptor {
                number_of_channels: 1,
                ..e.clone()
            },
            Eac3Descriptor {
                number_of_channels: 5,
                audio_service_type: 2,
                ..e.clone()
            },
            Eac3Descriptor {
                main: Some((1, 0)),
                ..e.clone()
            },
        ] {
            assert!(Descriptor::Eac3(bad).write(&mut Vec::new()).is_err());
        }
    }

    #[test]
    fn caption_service_two_entries() {
        let d = Descriptor::CaptionService(vec![
            CaptionService {
                lang: Lang::ENG,
                kind: CaptionKind::Line21 { field2: false },
                easy_reader: false,
                wide: true,
            },
            CaptionService {
                lang: Lang::ENG,
                kind: CaptionKind::Digital(ServiceNumber::new(1).unwrap()),
                easy_reader: false,
                wide: true,
            },
        ]);
        assert_eq!(
            bytes(d),
            vec![
                0x86, 13, 0xE2, b'e', b'n', b'g', 0x7E, 0x7F, 0xFF, b'e', b'n', b'g', 0xC1, 0x7F,
                0xFF
            ]
        );
        assert!(ServiceNumber::new(0).is_none());
        assert!(ServiceNumber::new(64).is_none());
    }

    #[test]
    fn content_advisory_tv14_lv() {
        let r = UsRating::Tv14(Dlsv {
            l: true,
            v: true,
            ..Dlsv::default()
        });
        assert_eq!(
            bytes(Descriptor::ContentAdvisory(r.into())),
            vec![0x87, 10, 0xC1, 0x01, 3, 0, 0xF4, 2, 0xF1, 4, 0xF1, 0]
        );
    }

    /// A US rating and one of our own regions, with its description text.
    #[test]
    fn content_advisory_with_a_region_of_our_own() {
        use crate::rating::{Advisory, RegionRating};
        let a = Advisory {
            us: Some(UsRating::Tv14(Dlsv::default())),
            regions: vec![RegionRating {
                region: 0x10,
                values: vec![(1, 3)],
                description: "R15+".into(),
            }],
        };
        let mut want = vec![0x87, 0, 0xC2, 0x01, 1, 0, 0xF4, 0];
        want.extend_from_slice(&[0x10, 1, 1, 0xF3]);
        // the description: one English string, one segment, Latin-1
        let mss = [1, b'e', b'n', b'g', 1, 0, 0, 4, b'R', b'1', b'5', b'+'];
        want.push(mss.len() as u8);
        want.extend_from_slice(&mss);
        want[1] = (want.len() - 2) as u8;
        assert_eq!(bytes(Descriptor::ContentAdvisory(a.clone())), want);
        // nine regions cannot be written
        let mut nine = a;
        nine.regions = (3..11)
            .map(|region| RegionRating {
                region,
                values: vec![],
                description: "x".into(),
            })
            .collect();
        assert!(
            Descriptor::ContentAdvisory(nine)
                .write(&mut Vec::new())
                .is_err()
        );
    }

    #[test]
    fn service_location() {
        let d = Descriptor::ServiceLocation {
            pcr_pid: Pid::new(0x31).unwrap(),
            elements: vec![
                (0x02, Pid::new(0x31).unwrap(), None),
                (0x81, Pid::new(0x34).unwrap(), Some(Lang::ENG)),
            ],
        };
        assert_eq!(
            bytes(d),
            vec![
                0xA1, 15, 0xE0, 0x31, 2, 0x02, 0xE0, 0x31, 0, 0, 0, 0x81, 0xE0, 0x34, b'e', b'n',
                b'g'
            ]
        );
    }
}
