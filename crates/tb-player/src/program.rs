//! What the program's PMT says about its tracks: each audio elementary stream the player
//! decodes (AC-3 and E-AC-3, as `tb_tsin::codec::classify` finds them) with its language and
//! role, and the caption services the `caption_service_descriptor` announces.
//!
//! **Audio** (in PMT order; the first is the program's main audio, the player's default):
//! - Language: the AC-3 descriptor's `language` (A/52 Annex A Table A4.1) or the E-AC-3
//!   descriptor's (Annex G Table G.1), which cable sends always (SCTE 54 §7.9.3.1 item 4,
//!   §7.9.3.6); else the ISO 639 language descriptor's (H.222.0 §2.6.18).
//! - Role: the AC-3 descriptor's `bsmod` (A/52 Table 5.7: CM, ME, VI, HI, D, C, E, and VO or
//!   karaoke by acmod) or the E-AC-3 descriptor's `audio_service_type` (Table G.2), as A/53
//!   Part 3 §5.8.1.2 tells receivers to use it; else the ISO 639 descriptor's `audio_type`
//!   (H.222.0 Table 2-60: clean effects, hearing impaired, visual impaired commentary), which
//!   SCTE 54 §8.1 says deployed set-top boxes go by. A complete main service (CM) that is not
//!   the program's first audio is a second audio program (A/53 Part 5 §7.1.1: a CM in
//!   another language).
//! - Name: the `component_name_descriptor` (A/65 §6.9.7) when there is one, which A/65 asks
//!   for when two tracks share a language and a role; else the language and the role.
//!
//! **Captions**: the `caption_service_descriptor` of the video's descriptor loop (A/65
//! §6.9.2: "it shall be placed in the descriptor loop for the video program element"), or of
//! the program's loop if the video's has none. A CEA-708 entry gives its service a language,
//! easy reader and 16:9 authoring; a CEA-608 entry says only that a CEA-608 data stream is
//! there, its language having "no meaning" (A/65 §6.9.2; CTA-708-E §4.5).

use std::fmt::Write as _;

use tb_captions::descriptor::{CaptionService, ServiceKind, parse_caption_service_descriptor};
use tb_media::CodecId;
use tb_tsin::codec::{StreamKind, classify};
use tb_tsin::psi::{Descriptor, Pmt};

use crate::captions::{Service, json_string};

/// ISO 639 language descriptor (H.222.0 §2.6.18).
const ISO_639: u8 = 0x0A;
/// AC-3 audio descriptor (A/52 Annex A §A4.3).
const AC3: u8 = 0x81;
/// E-AC-3 audio descriptor (A/52 Annex G §G3.5).
const EAC3: u8 = 0xCC;
/// caption_service_descriptor (A/65 §6.9.2).
const CAPTION_SERVICE: u8 = 0x86;
/// component_name_descriptor (A/65 §6.9.7).
const COMPONENT_NAME: u8 = 0xA3;

/// What an audio service is for (A/52 Table 5.7 and Table G.2; H.222.0 Table 2-60).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// Complete main (CM): the program's main audio.
    Main,
    /// A complete main service beside the program's first: a second audio program.
    SecondAudio,
    /// Music and effects (ME).
    MusicAndEffects,
    /// Visually impaired (VI): described video.
    DescribedVideo,
    /// Hearing impaired (HI).
    HearingImpaired,
    /// Dialogue (D).
    Dialogue,
    /// Commentary (C).
    Commentary,
    /// Emergency (E).
    Emergency,
    /// Voice over (VO).
    VoiceOver,
    /// Karaoke.
    Karaoke,
    /// Clean effects (ISO 639 audio_type 0x01).
    CleanEffects,
}

impl Role {
    /// Its name in the readouts.
    pub fn id(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::SecondAudio => "second-audio",
            Self::MusicAndEffects => "music-and-effects",
            Self::DescribedVideo => "described-video",
            Self::HearingImpaired => "hearing-impaired",
            Self::Dialogue => "dialogue",
            Self::Commentary => "commentary",
            Self::Emergency => "emergency",
            Self::VoiceOver => "voice-over",
            Self::Karaoke => "karaoke",
            Self::CleanEffects => "clean-effects",
        }
    }

    /// Its words in a track's label (none for the main audio).
    fn words(self) -> Option<&'static str> {
        Some(match self {
            Self::Main => return None,
            Self::SecondAudio => "SAP",
            Self::MusicAndEffects => "music and effects",
            Self::DescribedVideo => "described video",
            Self::HearingImpaired => "hearing impaired",
            Self::Dialogue => "dialogue",
            Self::Commentary => "commentary",
            Self::Emergency => "emergency",
            Self::VoiceOver => "voice over",
            Self::Karaoke => "karaoke",
            Self::CleanEffects => "clean effects",
        })
    }
}

/// One audio track the player can play.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioTrack {
    /// Its PID (the demuxer's stream index).
    pub pid: u16,
    /// AC-3 or E-AC-3.
    pub codec: CodecId,
    /// ISO 639-2 language, if the descriptors give one.
    pub language: Option<[u8; 3]>,
    /// Its role.
    pub role: Role,
    /// The component_name_descriptor's text, if any.
    pub name: Option<String>,
    /// What the viewer is shown.
    pub label: String,
}

/// The audio tracks of a PMT, in its order, labeled (labels made unique by a number).
pub fn audio_tracks(pmt: &Pmt) -> Vec<AudioTrack> {
    let mut out: Vec<AudioTrack> = Vec::new();
    for es in &pmt.streams {
        let codec = match classify(es, &pmt.descriptors) {
            StreamKind::Codec(c @ (CodecId::Ac3 | CodecId::Eac3)) => c,
            _ => continue,
        };
        let d = &es.descriptors;
        let iso = find(d, ISO_639).filter(|b| b.len() >= 4);
        let (atsc_language, atsc_role) = match find(d, AC3) {
            Some(b) => ac3_descriptor(b),
            None => find(d, EAC3).map_or((None, None), eac3_descriptor),
        };
        let language = atsc_language.or_else(|| iso.and_then(|b| letters([b[0], b[1], b[2]])));
        let mut role = atsc_role
            .or_else(|| {
                iso.and_then(|b| match b[3] {
                    0x01 => Some(Role::CleanEffects),
                    0x02 => Some(Role::HearingImpaired),
                    0x03 => Some(Role::DescribedVideo),
                    _ => None,
                })
            })
            .unwrap_or(Role::Main);
        if role == Role::Main && !out.is_empty() {
            role = Role::SecondAudio;
        }
        let name = find(d, COMPONENT_NAME).and_then(mss_first);
        let label = match &name {
            Some(n) => n.clone(),
            None => {
                let lang = language.map_or_else(|| "Audio".to_owned(), language_name);
                match role.words() {
                    Some(w) => format!("{lang} ({w})"),
                    None => lang,
                }
            }
        };
        out.push(AudioTrack {
            pid: es.pid.get(),
            codec,
            language,
            role,
            name,
            label,
        });
    }
    // the same label twice: numbered in PMT order
    for i in 0..out.len() {
        let same: Vec<usize> = (0..out.len())
            .filter(|&j| out[j].label == out[i].label)
            .collect();
        if same.len() > 1 {
            for (n, j) in same.into_iter().enumerate() {
                let l = format!("{} {}", out[j].label, n + 1);
                out[j].label = l;
            }
        }
    }
    out
}

/// The caption services the PMT announces.
pub fn caption_services(pmt: &Pmt) -> Vec<CaptionService> {
    let video = pmt.streams.iter().find(|es| {
        matches!(
            classify(es, &pmt.descriptors),
            StreamKind::Codec(CodecId::Mpeg2Video | CodecId::H264)
        )
    });
    video
        .and_then(|es| find(&es.descriptors, CAPTION_SERVICE))
        .or_else(|| find(&pmt.descriptors, CAPTION_SERVICE))
        .map(parse_caption_service_descriptor)
        .unwrap_or_default()
}

/// One caption service the viewer may choose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptionEntry {
    /// The service.
    pub service: Service,
    /// Its language (CEA-708 services the PMT announces).
    pub language: Option<[u8; 3]>,
    /// Easy reader (CEA-708, announced).
    pub easy_reader: bool,
    /// Authored for 16:9 (CEA-708, announced).
    pub wide: bool,
    /// The PMT announces it.
    pub announced: bool,
    /// The pictures carry it.
    pub present: bool,
    /// What the viewer is shown.
    pub label: String,
}

/// The caption services to offer: those the pictures carry and those the PMT announces (a
/// CEA-608 entry stands for CC1 until the pictures say which channels there are), CEA-608
/// channels first, then the CEA-708 services by number.
pub fn caption_entries(announced: &[CaptionService], seen: &[Service]) -> Vec<CaptionEntry> {
    let mut services: Vec<Service> = seen.to_vec();
    let any_608_seen = seen.iter().any(|s| matches!(s, Service::Cc(_)));
    for a in announced {
        let s = match a.kind {
            ServiceKind::Line21(_) if any_608_seen => continue,
            ServiceKind::Line21(_) => Service::Cc(1),
            ServiceKind::Digital { service, .. } => Service::Dtvcc(service.get()),
        };
        if !services.contains(&s) {
            services.push(s);
        }
    }
    services.sort();
    services
        .into_iter()
        .map(|s| {
            let entry = announced.iter().find(|a| match (a.kind, s) {
                (ServiceKind::Digital { service, .. }, Service::Dtvcc(n)) => service.get() == n,
                (ServiceKind::Line21(_), Service::Cc(_)) => true,
                _ => false,
            });
            let (language, easy_reader, wide) = match entry.map(|a| (a.language, a.kind)) {
                Some((
                    l,
                    ServiceKind::Digital {
                        easy_reader, wide, ..
                    },
                )) => (letters(l), easy_reader, wide),
                _ => (None, false, false),
            };
            let mut label = match s {
                Service::Cc(n) => format!("CC{n}"),
                Service::Dtvcc(n) => format!("Service {n}"),
            };
            let mut notes: Vec<String> = language.map(language_name).into_iter().collect();
            if easy_reader {
                notes.push("easy reader".to_owned());
            }
            if !notes.is_empty() {
                let _ = write!(label, " ({})", notes.join(", "));
            }
            CaptionEntry {
                service: s,
                language,
                easy_reader,
                wide,
                announced: entry.is_some(),
                present: seen.contains(&s),
                label,
            }
        })
        .collect()
}

/// The readouts' JSON of the tracks: `{"audio":[{"pid","codec","language","role","label"}],
/// "audioSelected":pid|null,"captions":[{"id","label","language","kind","present",
/// "announced","easyReader","wide"}],"captionSelected":id|null}`.
pub fn tracks_json(
    audio: &[AudioTrack],
    audio_selected: Option<u16>,
    captions: &[CaptionEntry],
    caption_selected: Option<Service>,
) -> String {
    let mut s = String::from(r#"{"audio":["#);
    for (k, t) in audio.iter().enumerate() {
        if k > 0 {
            s.push(',');
        }
        let codec = if t.codec == CodecId::Eac3 {
            "E-AC-3"
        } else {
            "AC-3"
        };
        let _ = write!(s, r#"{{"pid":{},"codec":"{codec}","language":"#, t.pid);
        opt_language(&mut s, t.language);
        let _ = write!(s, r#","role":"{}","label":"#, t.role.id());
        json_string(&mut s, &t.label);
        s.push('}');
    }
    s.push_str(r#"],"audioSelected":"#);
    match audio_selected {
        Some(p) => {
            let _ = write!(s, "{p}");
        }
        None => s.push_str("null"),
    }
    s.push_str(r#","captions":["#);
    for (k, c) in captions.iter().enumerate() {
        if k > 0 {
            s.push(',');
        }
        let kind = match c.service {
            Service::Cc(_) => "608",
            Service::Dtvcc(_) => "708",
        };
        let _ = write!(s, r#"{{"id":"{}","kind":"{kind}","label":"#, c.service.id());
        json_string(&mut s, &c.label);
        s.push_str(r#","language":"#);
        opt_language(&mut s, c.language);
        let _ = write!(
            s,
            r#","present":{},"announced":{},"easyReader":{},"wide":{}}}"#,
            c.present, c.announced, c.easy_reader, c.wide
        );
    }
    s.push_str(r#"],"captionSelected":"#);
    match caption_selected {
        Some(c) => {
            let _ = write!(s, r#""{}""#, c.id());
        }
        None => s.push_str("null"),
    }
    s.push('}');
    s
}

fn opt_language(s: &mut String, l: Option<[u8; 3]>) {
    match l {
        Some(l) => json_string(s, &String::from_utf8_lossy(&l)),
        None => s.push_str("null"),
    }
}

fn find(d: &[Descriptor], tag: u8) -> Option<&[u8]> {
    d.iter().find(|x| x.tag == tag).map(|x| x.data.as_slice())
}

/// A language code of three letters (ISO 639-2/B codes are lower case Latin letters).
fn letters(l: [u8; 3]) -> Option<[u8; 3]> {
    l.iter()
        .all(u8::is_ascii_alphabetic)
        .then(|| l.map(|c| c.to_ascii_lowercase()))
}

/// The language and role of an AC-3 descriptor's body (A/52 Annex A Table A4.1). It may end
/// after any field (the table's "allowable termination points").
fn ac3_descriptor(b: &[u8]) -> (Option<[u8; 3]>, Option<Role>) {
    let Some(&b2) = b.get(2) else {
        return (None, None);
    };
    let bsmod = b2 >> 5;
    let num_channels = (b2 >> 1) & 0x0F;
    // A/52 Table 5.7: bsmod 7 is voice over with acmod 1 (1/0), karaoke with 2 to 7;
    // num_channels with its MSB 0 is acmod (Table A4.5), with its MSB 1 a most: one channel
    // ('1000') is the voice over's 1/0
    let role = Some(match bsmod {
        0 => Role::Main,
        1 => Role::MusicAndEffects,
        2 => Role::DescribedVideo,
        3 => Role::HearingImpaired,
        4 => Role::Dialogue,
        5 => Role::Commentary,
        6 => Role::Emergency,
        _ if num_channels == 1 || num_channels == 0x08 => Role::VoiceOver,
        _ => Role::Karaoke,
    });
    // langcod, langcod2 (1+1), mainid/priority or asvcflags, textlen and text
    let mut i = 4 + usize::from(num_channels == 0) + 1;
    let Some(&t) = b.get(i) else {
        return (None, role);
    };
    i += 1 + usize::from(t >> 1);
    let language = match b.get(i) {
        Some(&flags) if flags & 0x80 != 0 => b
            .get(i + 1..i + 4)
            .and_then(|l| letters([l[0], l[1], l[2]])),
        _ => None,
    };
    (language, role)
}

/// The language and role of an E-AC-3 descriptor's body (A/52 Annex G Table G.1).
fn eac3_descriptor(b: &[u8]) -> (Option<[u8; 3]>, Option<Role>) {
    let (Some(&f), Some(&b1)) = (b.first(), b.get(1)) else {
        return (None, None);
    };
    let full_service = b1 & 0x40 != 0;
    let service_type = (b1 >> 3) & 7;
    // Table G.2: 111 is voice over (full_service 0) or karaoke (1)
    let role = Some(match service_type {
        0 => Role::Main,
        1 => Role::MusicAndEffects,
        2 => Role::DescribedVideo,
        3 => Role::HearingImpaired,
        4 => Role::Dialogue,
        5 => Role::Commentary,
        6 => Role::Emergency,
        _ if full_service => Role::Karaoke,
        _ => Role::VoiceOver,
    });
    let Some(&b2) = b.get(2) else {
        return (None, role);
    };
    // mainid, asvc, substream1 to substream3 (one byte each when flagged), then language
    let flagged = [0x20, 0x10, 0x04, 0x02, 0x01]
        .iter()
        .filter(|&&m| f & m != 0)
        .count();
    let i = 3 + flagged;
    let language = if b2 & 0x80 != 0 {
        b.get(i..i + 3).and_then(|l| letters([l[0], l[1], l[2]]))
    } else {
        None
    };
    (language, role)
}

/// The first string of a multiple_string_structure (A/65 §6.10 Table 6.39), its segments of
/// no compression in modes 0x00 to 0x33 (one byte, the high byte the mode) and 0x3F (UTF-16);
/// None when empty or in a form not read here (Huffman, other modes).
fn mss_first(b: &[u8]) -> Option<String> {
    if *b.first()? == 0 {
        return None;
    }
    let segments = usize::from(*b.get(4)?);
    let mut i = 5;
    let mut out = String::new();
    for _ in 0..segments {
        let (compression, mode, n) = (*b.get(i)?, *b.get(i + 1)?, usize::from(*b.get(i + 2)?));
        let bytes = b.get(i + 3..i + 3 + n)?;
        i += 3 + n;
        if compression != 0 {
            return None;
        }
        match mode {
            0x00..=0x33 => out.extend(
                bytes
                    .iter()
                    .filter_map(|&c| char::from_u32(u32::from(mode) << 8 | u32::from(c))),
            ),
            0x3F => {
                let units: Vec<u16> = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_be_bytes(*c))
                    .collect();
                out.extend(char::decode_utf16(units).filter_map(Result::ok));
            }
            _ => return None,
        }
    }
    let t = out.trim();
    (!t.is_empty()).then(|| t.to_owned())
}

/// The English name of an ISO 639-2 language (the B codes, and the T codes where they
/// differ), for the languages a US cable plant carries; else the code itself.
pub fn language_name(l: [u8; 3]) -> String {
    let code = String::from_utf8_lossy(&l).to_ascii_lowercase();
    let name = match code.as_str() {
        "eng" => "English",
        "spa" => "Spanish",
        "fre" | "fra" => "French",
        "ger" | "deu" => "German",
        "ita" => "Italian",
        "por" => "Portuguese",
        "chi" | "zho" => "Chinese",
        "yue" => "Cantonese",
        "cmn" => "Mandarin",
        "jpn" => "Japanese",
        "kor" => "Korean",
        "vie" => "Vietnamese",
        "tgl" | "fil" => "Tagalog",
        "rus" => "Russian",
        "ara" => "Arabic",
        "hin" => "Hindi",
        "pol" => "Polish",
        "gre" | "ell" => "Greek",
        "heb" => "Hebrew",
        "hat" => "Haitian Creole",
        "nav" => "Navajo",
        "dut" | "nld" => "Dutch",
        "swe" => "Swedish",
        "nor" => "Norwegian",
        "dan" => "Danish",
        "fin" => "Finnish",
        "tur" => "Turkish",
        "per" | "fas" => "Persian",
        "urd" => "Urdu",
        "ben" => "Bengali",
        "pan" => "Punjabi",
        "tam" => "Tamil",
        "tha" => "Thai",
        "khm" => "Khmer",
        "lao" => "Lao",
        "hmn" => "Hmong",
        "ukr" => "Ukrainian",
        "arm" | "hye" => "Armenian",
        "und" => "Undetermined",
        _ => return code,
    };
    name.to_owned()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]
mod tests {
    use super::*;
    use tb_tsin::psi::parse_pmt;

    /// An elementary stream entry of a PMT (H.222.0 Table 2-33).
    fn es(stream_type: u8, pid: u16, descriptors: &[&[u8]]) -> Vec<u8> {
        let d: Vec<u8> = descriptors.concat();
        let mut v = vec![stream_type, 0xE0 | (pid >> 8) as u8, pid as u8];
        v.extend([0xF0 | (d.len() >> 8) as u8, d.len() as u8]);
        v.extend(d);
        v
    }

    fn pmt(entries: &[Vec<u8>]) -> Pmt {
        // PCR_PID 0x31, program_info: registration "GA94"
        let mut body = vec![0xE0, 0x31, 0xF0, 6, 0x05, 4, b'G', b'A', b'9', b'4'];
        body.extend(entries.concat());
        parse_pmt(&body).unwrap()
    }

    /// An ISO 639 language descriptor (H.222.0 §2.6.18) of one language.
    fn iso(lang: &[u8; 3], audio_type: u8) -> Vec<u8> {
        vec![0x0A, 4, lang[0], lang[1], lang[2], audio_type]
    }

    /// An AC-3 descriptor as cable sends it (A/52 Table A4.1, SCTE 54 §7.9.3.1): 48 kHz, bsid
    /// 8, 192 kbit/s, `bsmod`, 2/0, full_svc, langcod 0xFF, mainid and priority (bsmod < 2)
    /// or asvcflags, no text, the language.
    fn ac3(bsmod: u8, priority_or_asvc: u8, lang: &[u8; 3]) -> Vec<u8> {
        let b = if bsmod < 2 {
            0x07 | (priority_or_asvc << 3)
        } else {
            priority_or_asvc
        };
        vec![
            0x81,
            10,
            0x08,
            0x28,
            (bsmod << 5) | (2 << 1) | 1,
            0xFF,
            b,
            0x01,
            0xBF,
            lang[0],
            lang[1],
            lang[2],
        ]
    }

    /// The program the server makes for an English main track, a Spanish one, and described
    /// video on E-AC-3 (its descriptors as `tb_psip` writes them, SCTE 54 §8.2's labeling:
    /// bsmod 2 with ISO 639 audio_type 0x03), with CEA-608 and CEA-708 services 1 and 2
    /// announced; and the forms the standards allow beside it.
    #[test]
    fn tracks_named_by_language_and_role() {
        let caption_service = [
            0x86, 19, 0xE3, //
            b'e', b'n', b'g', 0x7E, 0x3F, 0xFF, // CEA-608
            b'e', b'n', b'g', 0xC1, 0x7F, 0xFF, // service 1, 16:9
            b's', b'p', b'a', 0xC2, 0xFF, 0xFF, // service 2, easy reader, 16:9
        ];
        let p = pmt(&[
            es(0x02, 0x31, &[&[0x02, 1, 0x02], &caption_service]),
            es(0x81, 0x34, &[&ac3(0, 1, b"eng"), &iso(b"eng", 0)]),
            es(0x81, 0x35, &[&ac3(0, 2, b"spa"), &iso(b"spa", 0)]),
            // E-AC-3, VI, asvc 0x01, English (A/52 Table G.1)
            es(
                0x87,
                0x36,
                &[
                    &[0xCC, 7, 0xD0, 0xD4, 0xB0, 0x01, b'e', b'n', b'g'],
                    &iso(b"eng", 0x03),
                ],
            ),
            // a component name (A/65 §6.9.7: one string, "eng", one segment, Latin-1)
            es(
                0x81,
                0x37,
                &[
                    &ac3(0, 2, b"eng"),
                    &[
                        0xA3, 13, 1, b'e', b'n', b'g', 1, 0, 0, 5, b'C', b'o', b'a', b'c', b'h',
                    ],
                ],
            ),
            // DVB AC-3 (stream_type 0x06, EN 300 468 Annex D): no ATSC role, ISO 639's
            es(0x06, 0x38, &[&[0x6A, 1, 0x00], &iso(b"fre", 0x02)]),
            // bsmod says complete main; ISO 639 says visual impaired commentary: bsmod rules
            // (A/53 Part 3 §5.8.1.2)
            es(0x81, 0x39, &[&ac3(0, 3, b"ger"), &iso(b"ger", 0x03)]),
            // not audio the player plays
            es(0x0F, 0x3A, &[&iso(b"eng", 0)]),
        ]);
        let t = audio_tracks(&p);
        let got: Vec<(u16, &str, Role, Option<&[u8; 3]>)> = t
            .iter()
            .map(|t| (t.pid, t.label.as_str(), t.role, t.language.as_ref()))
            .collect();
        assert_eq!(
            got,
            [
                (0x34, "English", Role::Main, Some(b"eng")),
                (0x35, "Spanish (SAP)", Role::SecondAudio, Some(b"spa")),
                (
                    0x36,
                    "English (described video)",
                    Role::DescribedVideo,
                    Some(b"eng")
                ),
                (0x37, "Coach", Role::SecondAudio, Some(b"eng")),
                (
                    0x38,
                    "French (hearing impaired)",
                    Role::HearingImpaired,
                    Some(b"fre")
                ),
                (0x39, "German (SAP)", Role::SecondAudio, Some(b"ger")),
            ]
        );
        assert_eq!(t[2].codec, CodecId::Eac3);

        let announced = caption_services(&p);
        assert_eq!(announced.len(), 3);
        // nothing seen yet: CC1 for the CEA-608 data stream, without its language (A/65
        // §6.9.2: "this field has no meaning"), and the services announced
        let e = caption_entries(&announced, &[]);
        let labels: Vec<(&str, bool, bool)> = e
            .iter()
            .map(|e| (e.label.as_str(), e.announced, e.present))
            .collect();
        assert_eq!(
            labels,
            [
                ("CC1", true, false),
                ("Service 1 (English)", true, false),
                ("Service 2 (Spanish, easy reader)", true, false),
            ]
        );
        assert_eq!(e[0].language, None);
        assert!(e[1].wide);
        // the pictures say which CEA-608 channels there are, and carry service 3 unannounced
        let seen = [Service::Cc(1), Service::Cc(3), Service::Dtvcc(3)];
        let e = caption_entries(&announced, &seen);
        let labels: Vec<(&str, bool, bool)> = e
            .iter()
            .map(|e| (e.label.as_str(), e.announced, e.present))
            .collect();
        assert_eq!(
            labels,
            [
                ("CC1", true, true),
                ("CC3", true, true),
                ("Service 1 (English)", true, false),
                ("Service 2 (Spanish, easy reader)", true, false),
                ("Service 3", false, true),
            ]
        );

        let json = tracks_json(&t[..2], Some(0x35), &e[..1], Some(Service::Cc(1)));
        assert_eq!(
            json,
            concat!(
                r#"{"audio":[{"pid":52,"codec":"AC-3","language":"eng","role":"main","label":"English"},"#,
                r#"{"pid":53,"codec":"AC-3","language":"spa","role":"second-audio","label":"Spanish (SAP)"}],"#,
                r#""audioSelected":53,"captions":[{"id":"cc1","kind":"608","label":"CC1","language":null,"#,
                r#""present":true,"announced":true,"easyReader":false,"wide":false}],"captionSelected":"cc1"}"#
            )
        );
    }

    /// Descriptors cut at the termination points A/52 allows (Table A4.1's lines), a 1+1
    /// stream's second langcod, karaoke and voice over by the channels (Table 5.7, Table G.2),
    /// labels made unique, no language at all.
    #[test]
    fn short_and_unusual_descriptors() {
        let p = pmt(&[
            // ends after full_svc: CM, no language
            es(0x81, 0x40, &[&[0x81, 3, 0x08, 0x28, 0x05]]),
            // 1+1 (num_channels 0): langcod2 before mainid; language "eng"
            es(
                0x81,
                0x41,
                &[&[
                    0x81, 11, 0x08, 0x28, 0x01, 0xFF, 0xFF, 0x0F, 0x01, 0xBF, b'e', b'n', b'g',
                ]],
            ),
            // bsmod 7 with 1/0: voice over; with 3/2: karaoke; text "ab" before the language
            es(
                0x81,
                0x42,
                &[&[
                    0x81, 9, 0x08, 0x28, 0xE3, 0xFF, 0x01, 0x05, b'a', b'b', 0x00,
                ]],
            ),
            es(0x81, 0x43, &[&[0x81, 3, 0x08, 0x28, 0xEF]]),
            // E-AC-3 voice over (type 111, full_service 0), no language flag
            es(0x87, 0x44, &[&[0xCC, 3, 0x80, 0x38, 0x30]]),
            // two English main tracks after the first: numbered
            es(0x81, 0x45, &[&ac3(0, 2, b"eng")]),
            es(0x81, 0x46, &[&ac3(0, 2, b"eng")]),
        ]);
        let t = audio_tracks(&p);
        let got: Vec<(&str, Role)> = t.iter().map(|t| (t.label.as_str(), t.role)).collect();
        assert_eq!(
            got,
            [
                ("Audio", Role::Main),
                ("English (SAP) 1", Role::SecondAudio),
                ("Audio (voice over) 1", Role::VoiceOver),
                ("Audio (karaoke)", Role::Karaoke),
                ("Audio (voice over) 2", Role::VoiceOver),
                ("English (SAP) 2", Role::SecondAudio),
                ("English (SAP) 3", Role::SecondAudio),
            ]
        );
    }
}
