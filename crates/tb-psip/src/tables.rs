//! One function per table. Each returns complete sections (CRC included) for a given version;
//! [`crate::version`] decides the versions.

use tb_ts::Pid;
use tb_ts::section::{Kind, Long, Section, TableId, Version};

use crate::Error;
use crate::descriptor::{self, Descriptor};
use crate::gps::{DaylightSaving, GpsSeconds};
use crate::lineup::{Carrier, EtmLocation, Program, SourceId, audio_lang};
use crate::text::{Description, Title};

fn pid13(top3: u8, p: Pid) -> [u8; 2] {
    let v = p.get();
    [(top3 << 5) | ((v >> 8) as u8 & 0x1F), v as u8]
}

fn len12(top4: u8, n: usize, what: &'static str) -> Result<[u8; 2], Error> {
    if n > 0x0FFF {
        return Err(Error::TooLong(what));
    }
    Ok([(top4 << 4) | ((n >> 8) as u8 & 0x0F), n as u8])
}

fn len10(n: usize, what: &'static str) -> Result<[u8; 2], Error> {
    if n > 0x03FF {
        return Err(Error::TooLong(what));
    }
    // reserved '111111' above 10 bits of length.
    Ok([0xFC | ((n >> 8) as u8 & 0x03), n as u8])
}

fn one(table_id: TableId, extension: u16, version: Version) -> Long {
    Long {
        table_id,
        extension,
        version,
        current: true,
        number: 0,
        last: 0,
    }
}

/// The PAT (Rec. Table 2-30, p.47): `transport_stream_id` and one entry per program. No
/// network PID entry (A/65 footnote 7).
pub fn pat(c: &Carrier, version: Version) -> Result<Section, Error> {
    let mut b = Vec::new();
    for p in c.programs() {
        b.extend_from_slice(&p.number.get().to_be_bytes());
        b.extend_from_slice(&pid13(0b111, p.pmt_pid.pid()));
    }
    Ok(Section::long(
        Kind::Psi,
        one(TableId::PAT, c.tsid(), version),
        &b,
    )?)
}

/// The PMT of one program (Rec. Table 2-33, p.50) with the descriptors of
/// `docs/notes/standards-digest.md` §4.2: `GA94` and the rating in the program loop; for video the
/// alignment descriptor (alignment_type 0x02, access unit, for both codecs: A/53-3 §5.4.1 and
/// its Amendment 1), the caption service descriptor when captions are carried (SCTE 54
/// §7.9.3.10; SCTE 128-2 §6.3.2.2), and the AVC descriptor for H.264; for each audio stream
/// the `AC-3` registration, its codec's descriptor (AC-3 0x81 or E-AC-3 0xCC), an ISO 639
/// descriptor and the component name when one is set. The PCR PID is the video PID.
pub fn pmt(p: &Program, version: Version) -> Result<Section, Error> {
    let mut prog = vec![Descriptor::Registration(*b"GA94")];
    if let Some(r) = &p.rating {
        prog.push(Descriptor::ContentAdvisory(r.clone()));
    }
    let prog = descriptor::write_all(&prog)?;
    let mut b = Vec::new();
    b.extend_from_slice(&pid13(0b111, p.video.pid.pid()));
    b.extend_from_slice(&len12(0xF, prog.len(), "program_info_length")?);
    b.extend_from_slice(&prog);

    let mut es = |st: u8, pid: Pid, ds: Vec<Descriptor>| -> Result<(), Error> {
        let d = descriptor::write_all(&ds)?;
        b.push(st);
        b.extend_from_slice(&pid13(0b111, pid));
        b.extend_from_slice(&len12(0xF, d.len(), "ES_info_length")?);
        b.extend_from_slice(&d);
        Ok(())
    };
    let mut vd = vec![Descriptor::VideoAlignment];
    if !p.video.captions.is_empty() {
        vd.push(Descriptor::CaptionService(p.video.captions.clone()));
    }
    if p.video.leak_valid {
        vd.push(Descriptor::Std { leak_valid: true });
    }
    if let crate::lineup::VideoCodec::H264 {
        profile_idc,
        constraint_flags,
        level_idc,
    } = p.video.codec
    {
        vd.push(Descriptor::AvcVideo {
            profile_idc,
            constraint_flags,
            level_idc,
        });
    }
    es(p.video.codec.stream_type(), p.video.pid.pid(), vd)?;
    for a in &p.audio {
        // The registration "AC-3" marks AC-3 and E-AC-3 alike (SCTE 54 §7.2.3, p.13; A/52
        // Annex G §2, p.259).
        let mut ad = vec![
            Descriptor::Registration(*b"AC-3"),
            a.codec.descriptor(),
            Descriptor::Iso639 {
                lang: a.codec.lang(),
                audio_type: a.audio_type,
            },
        ];
        if let Some(n) = &a.component_name {
            ad.push(Descriptor::ComponentName(n.clone()));
        }
        es(a.codec.stream_type(), a.pid.pid(), ad)?;
    }
    Ok(Section::long(
        Kind::Psi,
        one(TableId::PMT, p.number.get(), version),
        &b,
    )?)
}

/// The service location descriptor of a program, made from the same structure as its PMT
/// so that the two always agree (A/65 §6.9.5, p.72–73).
pub fn service_location(p: &Program) -> Descriptor {
    let mut elements = vec![(p.video.codec.stream_type(), p.video.pid.pid(), None)];
    elements.extend(
        p.audio
            .iter()
            .map(|a| (a.codec.stream_type(), a.pid.pid(), Some(audio_lang(a)))),
    );
    Descriptor::ServiceLocation {
        pcr_pid: p.video.pid.pid(),
        elements,
    }
}

/// The component_list_descriptor()s of a program on a channel of service_type 0x07 (A/71 §4,
/// §6; A/53-6 §7.2.9), made from the program as on air, so that they follow its streams:
///
/// - the primary list (alternate `0`) names every stream type of the PMT: the video, then each
///   audio codec once (A/71 §6.1), in the PMT's order. MPEG-2 video and AC-3 are named
///   though A/71 §4 note 1 lets them be left out, so the list is the whole set a receiver
///   needs. E-AC-3 carries Table 7.1's details with max_channels the most of the program's
///   E-AC-3 tracks' [`Audio::max_channels`](crate::lineup::Audio::max_channels); the other
///   types carry none (length_of_details 0: no ATSC standard we hold defines theirs);
/// - an alternate list (alternate `1`) of the video and AC-3 alone, when the program has
///   E-AC-3 tracks and each has an AC-3 track of the same language and service type: the
///   E-AC-3 content is then also sent in another codec (A/71 §6: a second instance "when
///   content ... is simulcast on a second program element ... using a different codec"), so a
///   receiver that decodes AC-3 but not E-AC-3 may still present the channel (Annex B.1).
///
/// Empty for every other service type.
pub fn component_lists(p: &Program) -> Vec<descriptor::ComponentList> {
    use descriptor::{Component, ComponentList, StreamInfoDetails};
    if p.channel.service_type != crate::lineup::ServiceType::Parameterized {
        return Vec::new();
    }
    let video = Component {
        stream_type: p.video.codec.stream_type(),
        details: StreamInfoDetails::None,
    };
    let eac3_max = p
        .audio
        .iter()
        .filter(|a| a.codec.eac3().is_some())
        .map(|a| a.max_channels)
        .max();
    let mut primary = vec![video];
    for a in &p.audio {
        let st = a.codec.stream_type();
        if primary.iter().any(|c| c.stream_type == st) {
            continue;
        }
        let details = match (a.codec.eac3(), eac3_max) {
            (Some(_), Some(max_channels)) => StreamInfoDetails::Eac3 {
                sourcefscod: false,
                max_channels,
            },
            _ => StreamInfoDetails::None,
        };
        primary.push(Component {
            stream_type: st,
            details,
        });
    }
    let mut out: Vec<ComponentList> = ComponentList::new(false, primary).into_iter().collect();
    let eac3: Vec<_> = p
        .audio
        .iter()
        .filter(|a| a.codec.eac3().is_some())
        .collect();
    let simulcast = !eac3.is_empty()
        && eac3.iter().all(|e| {
            p.audio.iter().any(|a| {
                a.codec.ac3().is_some()
                    && a.codec.lang() == e.codec.lang()
                    && a.codec.service_type() == e.codec.service_type()
            })
        });
    if simulcast {
        let ac3 = Component {
            stream_type: 0x81,
            details: StreamInfoDetails::None,
        };
        out.extend(ComponentList::new(true, vec![video, ac3]));
    }
    out
}

fn cvct_channel(c: &Carrier, p: &Program, with_location: bool) -> Result<Vec<u8>, Error> {
    let ch = &p.channel;
    let mut b = Vec::with_capacity(64);
    b.extend_from_slice(&ch.short_name.field());
    let (maj, min) = (u32::from(ch.number.major()), u32::from(ch.number.minor()));
    // reserved '1111', major (10), minor (10), modulation_mode (8): 0x03, SCTE mode 2, 256-QAM.
    let w = (0xFu32 << 28) | (maj << 18) | (min << 8) | 0x03;
    b.extend_from_slice(&w.to_be_bytes());
    b.extend_from_slice(&0u32.to_be_bytes()); // carrier_frequency: zero (A/65 §6.3.1)
    b.extend_from_slice(&c.tsid().to_be_bytes()); // channel_TSID
    b.extend_from_slice(&p.number.get().to_be_bytes());
    // ETM_location (2), access_controlled 0, hidden, path_select 0, out_of_band 0, hide_guide,
    // reserved '111', service_type (6).
    let flags: u16 = (u16::from(ch.etm.code()) << 14)
        | (u16::from(ch.hidden) << 12)
        | (u16::from(ch.hide_guide) << 9)
        | (0b111 << 6)
        | u16::from(ch.service_type.code());
    b.extend_from_slice(&flags.to_be_bytes());
    b.extend_from_slice(&ch.source_id.get().to_be_bytes());
    let mut ds = Vec::new();
    if let Some(n) = &ch.long_name {
        ds.push(Descriptor::ExtendedChannelName(n.clone()));
    }
    if with_location {
        ds.push(service_location(p));
    }
    ds.extend(
        component_lists(p)
            .into_iter()
            .map(Descriptor::ComponentList),
    );
    let d = descriptor::write_all(&ds)?;
    b.extend_from_slice(&len10(d.len(), "descriptors_length")?);
    b.extend_from_slice(&d);
    Ok(b)
}

/// The CVCT (A/65 §6.3.2 Table 6.8, p.36) of the carrier's own programs (SPEC §7.1), in as
/// many sections as needed (at most 1,024 bytes each; a channel never spans sections).
/// `with_location` adds service location descriptors, optional on cable. A channel of
/// service_type 0x07 carries its [`component_lists`] (A/71 §4).
pub fn cvct(c: &Carrier, version: Version, with_location: bool) -> Result<Vec<Section>, Error> {
    // Header 8 + protocol_version 1 + num_channels 1, trailer 2 + CRC 4.
    const FIXED: usize = 8 + 2 + 2 + 4;
    let mut groups: Vec<Vec<Vec<u8>>> = vec![Vec::new()];
    let mut used = FIXED;
    for p in c.programs() {
        let ch = cvct_channel(c, p, with_location)?;
        if ch.len() + FIXED > 1024 {
            return Err(Error::TooLong("CVCT channel record"));
        }
        let fits = used + ch.len() <= 1024 && groups.last().is_some_and(|g| g.len() < 255);
        if !fits {
            groups.push(Vec::new());
            used = FIXED;
        }
        used += ch.len();
        if let Some(g) = groups.last_mut() {
            g.push(ch);
        }
    }
    let last = u8::try_from(groups.len() - 1).map_err(|_| Error::TooLong("CVCT sections"))?;
    let mut out = Vec::new();
    for (i, g) in groups.iter().enumerate() {
        let mut b = vec![0u8, g.len() as u8]; // protocol_version, num_channels_in_section
        for ch in g {
            b.extend_from_slice(ch);
        }
        b.extend_from_slice(&len10(0, "additional_descriptors_length")?);
        let h = Long {
            number: i as u8,
            last,
            ..one(TableId::CVCT, c.tsid(), version)
        };
        out.push(Section::long(Kind::Private1024, h, &b)?);
    }
    Ok(out)
}

/// A `table_type` of the MGT (A/65 Table 6.3, p.27).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TableType {
    /// 0x0002: the current CVCT.
    CvctCurrent,
    /// 0x0004: the channel ETT.
    ChannelEtt,
    /// 0x0100 + k: EIT-k, k < 128.
    Eit(u8),
    /// 0x0200 + k: event ETT-k, k < 128.
    EventEtt(u8),
    /// 0x0300 + r: the RRT of rating region r, r ≥ 1.
    Rrt(u8),
}

impl TableType {
    /// The 16-bit code, or `None` for k ≥ 128.
    pub fn code(self) -> Option<u16> {
        match self {
            TableType::CvctCurrent => Some(0x0002),
            TableType::ChannelEtt => Some(0x0004),
            TableType::Eit(k) if k < 128 => Some(0x0100 + u16::from(k)),
            TableType::EventEtt(k) if k < 128 => Some(0x0200 + u16::from(k)),
            TableType::Rrt(r) if r >= 1 => Some(0x0300 + u16::from(r)),
            _ => None,
        }
    }
}

/// One MGT entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MgtEntry {
    /// What the table is.
    pub table_type: TableType,
    /// Where it is.
    pub pid: Pid,
    /// Its version (equal to the version in its sections).
    pub version: Version,
    /// Total bytes of all its sections (A/65 §6.2: number_bytes).
    pub number_bytes: u32,
}

/// The MGT (A/65 §6.2 Table 6.2, p.26), one section. The STT is never listed.
pub fn mgt(entries: &[MgtEntry], version: Version) -> Result<Section, Error> {
    let n = u16::try_from(entries.len()).map_err(|_| Error::TooLong("tables_defined"))?;
    let mut b = vec![0u8]; // protocol_version
    b.extend_from_slice(&n.to_be_bytes());
    for e in entries {
        let tt = e
            .table_type
            .code()
            .ok_or(Error::Invalid("table type index"))?;
        b.extend_from_slice(&tt.to_be_bytes());
        b.extend_from_slice(&pid13(0b111, e.pid));
        b.push(0xE0 | e.version.get());
        b.extend_from_slice(&e.number_bytes.to_be_bytes());
        b.extend_from_slice(&len12(0xF, 0, "table_type_descriptors_length")?);
    }
    b.extend_from_slice(&len12(0xF, 0, "descriptors_length")?);
    Ok(Section::long(
        Kind::Private,
        one(TableId::MGT, 0, version),
        &b,
    )?)
}

/// The RRT of a rating system of our own (A/65 §6.4, Table 6.10): one section of at most 1024
/// bytes on the base PID, `table_id_extension` 0xFF00 + the region, no descriptors. Value 0 of
/// each dimension gets the null string (an empty multiple-string structure, A/65 §6.10).
pub fn rrt(sys: &crate::rating::RatingSystem, version: Version) -> Result<Section, Error> {
    use crate::text::Mss;
    let text = |b: &mut Vec<u8>, m: &Mss, what: &'static str| -> Result<(), Error> {
        let t = m.to_bytes()?;
        b.push(u8::try_from(t.len()).map_err(|_| Error::TooLong(what))?);
        b.extend_from_slice(&t);
        Ok(())
    };
    let mut b = vec![0u8]; // protocol_version
    text(&mut b, &Mss::eng(sys.name()), "rating_region_name_text")?;
    let dims = sys.dimensions();
    b.push(u8::try_from(dims.len()).map_err(|_| Error::TooLong("dimensions_defined"))?);
    for d in dims {
        text(&mut b, &Mss::eng(&d.name), "dimension_name_text")?;
        // values_defined counts value 0
        let n = d.values.len() + 1;
        if n > 15 {
            return Err(Error::TooLong("values_defined"));
        }
        // reserved '111', graduated_scale, values_defined
        b.push(0xE0 | (u8::from(d.graduated) << 4) | n as u8);
        text(&mut b, &Mss::default(), "abbrev_rating_value_text")?;
        text(&mut b, &Mss::default(), "rating_value_text")?;
        for v in &d.values {
            text(&mut b, &Mss::eng(&v.abbrev), "abbrev_rating_value_text")?;
            text(&mut b, &Mss::eng(&v.text), "rating_value_text")?;
        }
    }
    // reserved '111111', descriptors_length 0
    b.extend_from_slice(&[0xFC, 0x00]);
    Ok(Section::long(
        Kind::Private1024,
        one(TableId::RRT, 0xFF00 | u16::from(sys.region()), version),
        &b,
    )?)
}

/// The STT (A/65 §6.1 Table 6.1, p.24): extension 0, version 0, no descriptors.
pub fn stt(time: GpsSeconds, gps_utc_offset: u8, ds: DaylightSaving) -> Result<Section, Error> {
    let mut b = vec![0u8]; // protocol_version
    b.extend_from_slice(&time.0.to_be_bytes());
    b.push(gps_utc_offset);
    b.extend_from_slice(&ds.bytes());
    Ok(Section::long(
        Kind::Private1024,
        one(TableId::STT, 0, Version::new(0)),
        &b,
    )?)
}

/// A 14-bit `event_id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EventId(u16);

impl EventId {
    /// `v` if below 2^14.
    pub const fn new(v: u16) -> Option<Self> {
        if v < 0x4000 { Some(Self(v)) } else { None }
    }
    /// The low 14 bits of `v`.
    pub const fn wrapping(v: u32) -> Self {
        Self((v & 0x3FFF) as u16)
    }
    /// The value.
    pub const fn get(self) -> u16 {
        self.0
    }
}

/// An event's `length_in_seconds`: 1 to 2^20 − 1, the range of the 20-bit field (A/65 §6.5
/// Table 6.11). Every value fits the field, so writing one cannot fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EventLength(u32);

impl EventLength {
    /// The longest event: 2^20 − 1 seconds, a little over 12 days.
    pub const MAX: EventLength = EventLength((1 << 20) - 1);

    /// `seconds`, or the nearest length the field holds: 0 becomes 1 and anything longer than
    /// [`EventLength::MAX`] becomes that.
    pub const fn clamped(seconds: u32) -> Self {
        if seconds == 0 {
            Self(1)
        } else if seconds > Self::MAX.0 {
            Self::MAX
        } else {
            Self(seconds)
        }
    }

    /// The seconds.
    pub const fn get(self) -> u32 {
        self.0
    }
}

/// One event of an EIT instance.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EitEvent {
    /// event_id, stable for the event's life.
    pub id: EventId,
    /// start_time.
    pub start: GpsSeconds,
    /// length_in_seconds.
    pub length: EventLength,
    /// Where its ETM is.
    pub etm: EtmLocation,
    /// title_text.
    pub title: Title,
    /// Event descriptors: AC-3, caption service, content advisory (A/65 Table 6.25b).
    pub descriptors: Vec<Descriptor>,
}

/// One event's record. The title and the length cannot fail ([`Title`], [`EventLength`]); the
/// descriptors can.
pub(crate) fn eit_event(e: &EitEvent) -> Result<Vec<u8>, Error> {
    let mut b = Vec::new();
    b.extend_from_slice(&(0xC000 | e.id.get()).to_be_bytes());
    b.extend_from_slice(&e.start.0.to_be_bytes());
    // reserved '11', ETM_location (2), length_in_seconds (20).
    let w = (0b11u32 << 22) | (u32::from(e.etm.code()) << 20) | e.length.get();
    b.extend_from_slice(&w.to_be_bytes()[1..]);
    let t = e.title.to_bytes();
    b.push(u8::try_from(t.len()).map_err(|_| Error::TooLong("title_length"))?);
    b.extend_from_slice(&t);
    let d = descriptor::write_all(&e.descriptors)?;
    b.extend_from_slice(&len12(0xF, d.len(), "descriptors_length")?);
    b.extend_from_slice(&d);
    Ok(b)
}

/// The EIT instance of one source in one window (A/65 §6.5 Table 6.11, p.40–43): events in
/// start order, not overlapping, never split across sections; an instance with no events is
/// one section with `num_events_in_section` 0 (p.40).
pub fn eit(source: SourceId, version: Version, events: &[EitEvent]) -> Result<Vec<Section>, Error> {
    for w in events.windows(2) {
        if u64::from(w[1].start.0) < u64::from(w[0].start.0) + u64::from(w[0].length.get()) {
            return Err(Error::Invalid("EIT events overlap or are out of order"));
        }
    }
    // Header 8 + protocol_version + num_events + CRC 4.
    const FIXED: usize = 8 + 2 + 4;
    let mut groups: Vec<Vec<Vec<u8>>> = vec![Vec::new()];
    let mut used = FIXED;
    for e in events {
        let r = eit_event(e)?;
        if r.len() + FIXED > 4096 {
            return Err(Error::TooLong("EIT event"));
        }
        if used + r.len() > 4096 || groups.last().is_some_and(|g| g.len() == 255) {
            groups.push(Vec::new());
            used = FIXED;
        }
        used += r.len();
        if let Some(g) = groups.last_mut() {
            g.push(r);
        }
    }
    let last = u8::try_from(groups.len() - 1).map_err(|_| Error::TooLong("EIT sections"))?;
    let mut out = Vec::new();
    for (i, g) in groups.iter().enumerate() {
        let mut b = vec![0u8, g.len() as u8];
        for r in g {
            b.extend_from_slice(r);
        }
        let h = Long {
            number: i as u8,
            last,
            ..one(TableId::EIT, source.get(), version)
        };
        out.push(Section::long(Kind::Private, h, &b)?);
    }
    Ok(out)
}

/// An `ETM_id` (A/65 Table 6.14, p.45).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EtmId {
    /// A channel's ETM: `source_id << 16`.
    Channel(SourceId),
    /// An event's ETM: `source_id << 16 | event_id << 2 | 0b10`.
    Event(SourceId, EventId),
}

impl EtmId {
    /// The 32-bit value.
    pub fn value(self) -> u32 {
        match self {
            EtmId::Channel(s) => u32::from(s.get()) << 16,
            EtmId::Event(s, e) => (u32::from(s.get()) << 16) | (u32::from(e.get()) << 2) | 0b10,
        }
    }
}

/// One ETT instance (A/65 §6.6 Table 6.13, p.44): one section, which every [`Description`]
/// fits.
pub fn ett(
    extension: u16,
    version: Version,
    id: EtmId,
    text: &Description,
) -> Result<Section, Error> {
    let mut b = vec![0u8];
    b.extend_from_slice(&id.value().to_be_bytes());
    text.write(&mut b);
    Ok(Section::long(
        Kind::Private,
        one(TableId::ETT, extension, version),
        &b,
    )?)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The RRT parsed back by the layout of A/65 Table 6.10.
    #[test]
    fn rrt_of_a_system_of_our_own() {
        use crate::text::parse_mss;
        let sys = crate::rating::tests::cursed();
        let sec = rrt(&sys, Version::new(3)).unwrap();
        let p = Parsed::parse(sec.bytes()).unwrap();
        assert_eq!(sec.bytes()[0], 0xCA);
        assert_eq!(p.header.extension, 0xFF10);
        assert_eq!(p.header.version.get(), 3);
        assert!(sec.bytes().len() <= 1024);
        let b = p.body;
        assert_eq!(b[0], 0); // protocol_version
        let mut i = 1;
        let text = |i: &mut usize| {
            let n = usize::from(b[*i]);
            let (s, used) = parse_mss(&b[*i + 1..*i + 1 + n]).unwrap();
            assert_eq!(used, n);
            *i += 1 + n;
            s.into_iter().map(|(_, t)| t).collect::<Vec<_>>()
        };
        assert_eq!(text(&mut i), ["Schlarp Broadcasting Standards"]);
        assert_eq!(b[i], 2); // dimensions_defined
        i += 1;
        assert_eq!(text(&mut i), ["Cursed"]);
        assert_eq!(b[i], 0xE0 | 0x10 | 3); // graduated, values 0..=2
        i += 1;
        // value 0: null strings
        assert!(text(&mut i).is_empty());
        assert!(text(&mut i).is_empty());
        assert_eq!(text(&mut i), ["C1"]);
        assert_eq!(text(&mut i), ["Mildly cursed"]);
        assert_eq!(text(&mut i), ["C3"]);
        assert_eq!(text(&mut i), ["Moderately cursed: contains Garfield"]);
        assert_eq!(text(&mut i), ["Eirin"]);
        assert_eq!(b[i] & 0x0F, 5);
        i += 1;
        for want in [
            vec![],
            vec![],
            vec!["G".to_string()],
            vec!["Eirin G".to_string()],
        ] {
            assert_eq!(text(&mut i), want);
        }
        for _ in 0..6 {
            text(&mut i);
        }
        assert_eq!(&b[i..], [0xFC, 0x00]);
        assert_eq!(TableType::Rrt(0x10).code(), Some(0x0310));
    }
    use crate::descriptor::{Ac3Descriptor, CaptionKind, CaptionService, ServiceNumber};
    use crate::lineup::*;
    use crate::text::{Lang, Mss, ShortName};
    use tb_ts::section::Parsed;

    pub(crate) fn program(n: u16) -> Program {
        let base = 0x30 + 0x10 * (n - 1);
        Program {
            number: ProgramNumber::new(n).unwrap(),
            pmt_pid: EsPid::new(base).unwrap(),
            video: Video {
                pid: EsPid::new(base + 1).unwrap(),
                codec: VideoCodec::Mpeg2,
                captions: vec![CaptionService {
                    lang: Lang::ENG,
                    kind: CaptionKind::Digital(ServiceNumber::new(1).unwrap()),
                    easy_reader: false,
                    wide: true,
                }],
                leak_valid: false,
            },
            audio: vec![Audio {
                pid: EsPid::new(base + 4).unwrap(),
                codec: AudioCodec::Ac3(Ac3Descriptor {
                    bit_rate_index: 10,
                    surround_mode: 0,
                    bsmod: 0,
                    acmod: 2,
                    max_channels: None,
                    rate_upper_limit: false,
                    mainid: 0,
                    priority: 1,
                    asvcflags: 0,
                    lang: Lang::ENG,
                }),
                audio_type: 0,
                component_name: None,
                max_channels: crate::descriptor::MaxChannels::new(6).unwrap(),
            }],
            rating: None,
            channel: Channel {
                number: ChannelNumber::new(20, n).unwrap(),
                short_name: ShortName::new(&format!("TB{n}")).unwrap(),
                long_name: Some(Mss::eng("Totalblonder")),
                source_id: SourceId::new(n).unwrap(),
                service_type: ServiceType::DigitalTv,
                hidden: false,
                hide_guide: false,
                etm: EtmLocation::None,
            },
        }
    }

    pub(crate) fn carrier() -> Carrier {
        Carrier::new(0x0101, (1..=6).map(program).collect()).unwrap()
    }

    #[test]
    fn pat_lists_programs() {
        let s = pat(&carrier(), Version::new(1)).unwrap();
        let p = Parsed::parse(s.bytes()).unwrap();
        assert_eq!(p.header.extension, 0x0101);
        assert!(!p.private);
        assert_eq!(p.body.len(), 24);
        assert_eq!(&p.body[..4], &[0x00, 0x01, 0xE0, 0x30]);
    }

    #[test]
    fn pmt_fields() {
        let s = pmt(&program(2), Version::new(0)).unwrap();
        let p = Parsed::parse(s.bytes()).unwrap();
        assert_eq!(p.header.extension, 2);
        // PCR_PID = video 0x41.
        assert_eq!(&p.body[..2], &[0xE0, 0x41]);
        let pil = usize::from(u16::from_be_bytes([p.body[2] & 0x0F, p.body[3]]));
        assert_eq!(&p.body[4..4 + pil], &[0x05, 4, b'G', b'A', b'9', b'4']);
        let es = &p.body[4 + pil..];
        assert_eq!(es[0], 0x02);
        assert_eq!(&es[1..3], &[0xE0, 0x41]);
    }

    #[test]
    fn cvct_layout() {
        let secs = cvct(&carrier(), Version::new(4), true).unwrap();
        assert_eq!(secs.len(), 1);
        let p = Parsed::parse(secs[0].bytes()).unwrap();
        assert_eq!(p.header.extension, 0x0101);
        assert_eq!((p.body[0], p.body[1]), (0, 6));
        let ch = &p.body[2..];
        assert_eq!(&ch[..6], &[0, b'T', 0, b'B', 0, b'1']);
        // major 20, minor 1, modulation 0x03.
        let w = u32::from_be_bytes([ch[14], ch[15], ch[16], ch[17]]);
        assert_eq!(
            (w >> 28, (w >> 18) & 0x3FF, (w >> 8) & 0x3FF, w & 0xFF),
            (0xF, 20, 1, 3)
        );
        assert_eq!(u16::from_be_bytes([ch[22], ch[23]]), 0x0101); // channel_TSID
        assert_eq!(u16::from_be_bytes([ch[24], ch[25]]), 1); // program_number
        assert_eq!(ch[27] & 0x3F, 0x02); // service_type
        assert_eq!(u16::from_be_bytes([ch[28], ch[29]]), 1); // source_id
    }

    #[test]
    fn lineup_rules() {
        let mut ps: Vec<Program> = (1..=2).map(program).collect();
        ps[1].channel.number = ps[0].channel.number;
        assert!(Carrier::new(1, ps).is_err());
        let mut ps: Vec<Program> = (1..=2).map(program).collect();
        ps[1].video.pid = ps[0].audio[0].pid;
        assert!(Carrier::new(1, ps).is_err());
        assert!(EsPid::new(0x20).is_err());
        assert!(EsPid::new(0x1FF0).is_err());
        let mut p = program(1);
        p.audio.push(p.audio[0].clone());
        p.audio[1].pid = EsPid::new(0x35).unwrap();
        second_main(&mut p.audio[1], 1);
        assert!(
            Carrier::new(1, vec![p.clone()]).is_err(),
            "same language and bsmod need names"
        );
        p.audio[1].component_name = Some(Mss::eng("Commentary"));
        p.audio[0].component_name = Some(Mss::eng("Main"));
        assert!(Carrier::new(1, vec![p]).is_ok());
    }

    /// Makes `a`, a copy of an AC-3 main service, a second main service: not primary, and
    /// its own mainid (SCTE 54 §7.6).
    fn second_main(a: &mut Audio, mainid: u8) {
        if let AudioCodec::Ac3(d) = &mut a.codec {
            d.priority = 2;
            d.mainid = mainid;
        }
    }

    fn eac3(lang: Lang, main: Option<(u8, u8)>, service: u8) -> AudioCodec {
        AudioCodec::Eac3(crate::descriptor::Eac3Descriptor {
            audio_service_type: service,
            number_of_channels: 2,
            main,
            asvc: None,
            lang,
        })
    }

    /// An E-AC-3 stream: stream_type 0x87 with the `AC-3` registration, the E-AC-3 descriptor
    /// and the ISO 639 descriptor in the PMT; 0x87 in the service location descriptor; the
    /// E-AC-3 descriptor in the events' defaults.
    #[test]
    fn eac3_audio_in_pmt_sld_and_events() {
        let mut p = program(1);
        p.audio[0].codec = eac3(Lang::ENG, Some((0, 1)), 0);
        let s = pmt(&p, Version::new(0)).unwrap();
        let b = Parsed::parse(s.bytes()).unwrap().body.to_vec();
        let pil = usize::from(u16::from_be_bytes([b[2] & 0x0F, b[3]]));
        let mut es = &b[4 + pil..];
        let mut found = None;
        while es.len() >= 5 {
            let len = usize::from(u16::from_be_bytes([es[3] & 0x0F, es[4]]));
            if es[0] == 0x87 {
                found = Some(es[5..5 + len].to_vec());
            }
            es = &es[5 + len..];
        }
        let d = found.expect("an ES of stream_type 0x87");
        assert_eq!(&d[..6], &[0x05, 4, b'A', b'C', b'-', b'3']);
        assert_eq!(&d[6..8], &[0xCC, 7]);
        assert_eq!(&d[15..21], &[0x0A, 4, b'e', b'n', b'g', 0]);
        let Descriptor::ServiceLocation { elements, .. } = service_location(&p) else {
            panic!()
        };
        assert_eq!(elements[1].0, 0x87);
        let ev = crate::build::event_defaults(&p);
        assert_eq!(ev[0].tag(), 0xCC);
    }

    /// The audio rules hold across codecs: one primary, distinct mainids, a complete main
    /// service, names where language and service type are shared.
    #[test]
    fn audio_rules_across_codecs() {
        let base = |second: AudioCodec| {
            let mut p = program(1);
            p.audio.push(p.audio[0].clone());
            p.audio[1].pid = EsPid::new(0x35).unwrap();
            p.audio[1].codec = second;
            p
        };
        // A Spanish E-AC-3 main service beside the English AC-3 one.
        assert!(Carrier::new(1, vec![base(eac3(Lang::SPA, Some((1, 2)), 0))]).is_ok());
        // Two primaries.
        assert!(Carrier::new(1, vec![base(eac3(Lang::SPA, Some((1, 1)), 0))]).is_err());
        // The same mainid as the AC-3 main service.
        assert!(Carrier::new(1, vec![base(eac3(Lang::SPA, Some((0, 2)), 0))]).is_err());
        // English and a complete main service on both: names needed.
        let mut p = base(eac3(Lang::ENG, Some((1, 2)), 0));
        assert!(Carrier::new(1, vec![p.clone()]).is_err());
        p.audio[0].component_name = Some(Mss::eng("Main"));
        p.audio[1].component_name = Some(Mss::eng("Main, E-AC-3"));
        assert!(Carrier::new(1, vec![p]).is_ok());
        // No complete main service at all.
        let mut vi = program(1);
        vi.audio[0].codec = eac3(Lang::ENG, None, 2);
        assert!(Carrier::new(1, vec![vi]).is_err());
    }

    /// On service_type 0x02 a program with audio needs an AC-3 complete main service (A/53-3
    /// §5.1.3.1): E-AC-3 alone, or E-AC-3 beside an AC-3 VI track, is refused; on 0x07 E-AC-3
    /// alone is accepted (A/53-6 §7.2).
    #[test]
    fn an_ordinary_channel_needs_an_ac3_main_service() {
        use crate::lineup::ServiceType;
        let mut p = program(1);
        p.audio[0].codec = eac3(Lang::ENG, Some((0, 1)), 0);
        let e = Carrier::new(1, vec![p.clone()]).unwrap_err().to_string();
        assert!(e.contains("A/53-3 §5.1.3.1") && e.contains("0x07"), "{e}");
        // An AC-3 visually impaired track does not count.
        let mut q = p.clone();
        q.audio.push(program(1).audio[0].clone());
        q.audio[1].pid = EsPid::new(0x35).unwrap();
        if let AudioCodec::Ac3(d) = &mut q.audio[1].codec {
            d.bsmod = 2;
            d.priority = 2;
        }
        let e = Carrier::new(1, vec![q]).unwrap_err().to_string();
        assert!(e.contains("A/53-3 §5.1.3.1"), "{e}");
        p.channel.service_type = ServiceType::Parameterized;
        assert!(Carrier::new(1, vec![p]).is_ok());
    }

    /// The descriptor loop of the first channel of a CVCT section.
    fn first_channel_descriptors(sec: &Section) -> Vec<u8> {
        let p = Parsed::parse(sec.bytes()).unwrap();
        let ch = &p.body[2..];
        let len = usize::from(u16::from_be_bytes([ch[30] & 0x03, ch[31]]));
        ch[32..32 + len].to_vec()
    }

    /// A channel of service_type 0x07 (A/71 §4): service_type 7 in the CVCT and one
    /// component_list_descriptor naming the video and each audio codec once, E-AC-3 with
    /// Table 7.1's details (A/53-6 §7.2.9); a second, alternate one when every E-AC-3 track is
    /// also sent as AC-3; none on 0x02. 7.1 is accepted there, and a descriptor saying more
    /// than the track's most, or a most above 5.1 on 0x02, is refused.
    #[test]
    fn parameterized_channel() {
        use crate::descriptor::MaxChannels;
        use crate::lineup::ServiceType;
        let mut p = program(1);
        p.channel.service_type = ServiceType::Parameterized;
        p.audio[0].codec = eac3(Lang::ENG, Some((0, 1)), 0);
        if let AudioCodec::Eac3(d) = &mut p.audio[0].codec {
            d.number_of_channels = 5;
        }
        p.audio[0].max_channels = MaxChannels::new(8).unwrap();
        let c = Carrier::new(1, vec![p.clone()]).unwrap();
        let secs = cvct(&c, Version::new(0), false).unwrap();
        let ch = &Parsed::parse(secs[0].bytes()).unwrap().body[2..];
        assert_eq!(ch[27] & 0x3F, 0x07);
        let d = first_channel_descriptors(&secs[0]);
        // The extended channel name first, then the list.
        let at = 2 + usize::from(d[1]);
        assert_eq!(
            &d[at..],
            &[
                0xBB, 14, 0x02, 0x02, b'G', b'A', b'9', b'4', 0, 0x87, b'G', b'A', b'9', b'4', 1,
                0x18
            ]
        );
        // An AC-3 track of the same language and service: the alternate set.
        let mut q = p.clone();
        q.audio.push(program(1).audio[0].clone());
        q.audio[1].pid = EsPid::new(0x35).unwrap();
        second_main(&mut q.audio[1], 1);
        q.audio[0].component_name = Some(Mss::eng("7.1"));
        q.audio[1].component_name = Some(Mss::eng("5.1"));
        let lists = component_lists(&q);
        assert_eq!(lists.len(), 2);
        assert!(!lists[0].alternate() && lists[1].alternate());
        let types = |l: &crate::descriptor::ComponentList| {
            l.components()
                .iter()
                .map(|c| c.stream_type)
                .collect::<Vec<_>>()
        };
        assert_eq!(types(&lists[0]), vec![0x02, 0x87, 0x81]);
        assert_eq!(types(&lists[1]), vec![0x02, 0x81]);
        // In another language it is not the same content: no alternate.
        if let AudioCodec::Ac3(d) = &mut q.audio[1].codec {
            d.lang = Lang::SPA;
        }
        assert_eq!(component_lists(&q).len(), 1);
        assert!(component_lists(&program(1)).is_empty());
        // The track's most is less than its descriptor says.
        let mut r = p.clone();
        r.audio[0].max_channels = MaxChannels::new(6).unwrap();
        assert!(Carrier::new(1, vec![r]).is_err());
        // 7.1 and a most of 8 are refused on 0x02.
        let mut r = p.clone();
        r.channel.service_type = ServiceType::DigitalTv;
        assert!(Carrier::new(1, vec![r.clone()]).is_err());
        if let AudioCodec::Eac3(d) = &mut r.audio[0].codec {
            d.number_of_channels = 4;
        }
        assert!(Carrier::new(1, vec![r.clone()]).is_err());
        // 5.1 passes the channel rules, but E-AC-3 alone lacks the AC-3 complete main
        // service 0x02 needs (A/53-3 §5.1.3.1).
        r.audio[0].max_channels = MaxChannels::new(6).unwrap();
        let e = Carrier::new(1, vec![r]).unwrap_err().to_string();
        assert!(e.contains("A/53-3 §5.1.3.1"), "{e}");
    }

    /// H.264 on cable: High or Main at level 3.0, 4.0 or 4.2 (SCTE 128-1 §7.2).
    #[test]
    fn h264_profiles_and_levels() {
        let with = |profile_idc, constraint_flags, level_idc| {
            let mut p = program(1);
            p.video.codec = VideoCodec::H264 {
                profile_idc,
                constraint_flags,
                level_idc,
            };
            Carrier::new(1, vec![p])
        };
        assert!(with(100, 0, 40).is_ok());
        assert!(with(100, 0, 42).is_ok());
        assert!(with(77, 0x40, 30).is_ok());
        assert!(with(77, 0, 30).is_err(), "Main without constraint_set1");
        assert!(with(100, 0, 41).is_err(), "level 4.1");
        assert!(with(66, 0xC0, 30).is_err(), "Baseline");
        assert!(with(100, 0x80, 40).is_err(), "constraint_set0");
        assert!(with(77, 0x50, 30).is_err(), "constraint_set3");
        assert!(
            with(100, 0x0C, 40).is_ok(),
            "constraint_set4 and 5 are free"
        );
    }

    /// A lineup guarantees a PMT that fits its 1,024-byte section. A program with three audio
    /// streams of the longest names and the longest US rating (TV-14-DLSV) takes several
    /// transport packets and is accepted. Rating systems of our own are checked on top: the
    /// lineup is refused when their longest advisory would not fit beside those names.
    #[test]
    fn a_lineup_keeps_every_pmt_in_its_section() {
        use crate::rating::{Advisory, UsRating};
        let three = |names: [&str; 3]| {
            let mut p = program(1);
            for (k, name) in names.iter().enumerate() {
                if k > 0 {
                    p.audio.push(p.audio[0].clone());
                    p.audio[k].pid = EsPid::new(0x34 + k as u16).unwrap();
                    second_main(&mut p.audio[k], k as u8);
                }
                p.audio[k].component_name = Some(Mss::eng(name));
            }
            p
        };
        let names = ["n".repeat(247), "o".repeat(247), "p".repeat(247)];
        let long = three([&names[0], &names[1], &names[2]]);
        let c = Carrier::new(1, vec![long.clone()]).unwrap();
        let rated = Program {
            rating: Some(UsRating::LONGEST.into()),
            ..long
        };
        let s = pmt(&rated, Version::new(0)).unwrap();
        assert!(s.len() <= PMT_MAX && s.packets() > 2, "{}", s.len());

        let system = |region| {
            crate::rating::RatingSystem::new(
                region,
                "R",
                vec![crate::rating::RatingDimension {
                    name: "D".into(),
                    graduated: true,
                    values: vec![crate::rating::RatingValue {
                        abbrev: "A".into(),
                        text: "a".into(),
                    }],
                }],
            )
            .unwrap()
        };
        assert!(c.check_ratings(&[]).is_ok());
        let e = c
            .check_ratings(&[system(16), system(17), system(18)])
            .unwrap_err();
        assert!(e.to_string().contains("its PMT with a rating"), "{e}");
        let sys = [crate::rating::tests::cursed()];
        let one = Carrier::new(1, vec![program(1)]).unwrap();
        one.check_ratings(&sys).unwrap();
        let worst = Program {
            rating: Some(Advisory::longest(&sys)),
            ..program(1)
        };
        assert_eq!(pmt(&worst, Version::new(0)).unwrap().packets(), 1);
        // Two such systems are more than a PMT holds beside anything.
        let two = [sys[0].clone(), sys[0].clone()];
        assert!(one.check_ratings(&two).is_err());
    }

    #[test]
    fn eit_rules() {
        let src = SourceId::new(1).unwrap();
        let ev = |id: u16, start: u32, len: u32| EitEvent {
            id: EventId::new(id).unwrap(),
            start: GpsSeconds(start),
            length: EventLength::clamped(len),
            etm: EtmLocation::None,
            title: Title::new("Show"),
            descriptors: vec![],
        };
        let s = eit(src, Version::new(0), &[]).unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(Parsed::parse(s[0].bytes()).unwrap().body, &[0, 0]);
        assert!(eit(src, Version::new(0), &[ev(1, 100, 50), ev(2, 120, 10)]).is_err());
        let s = eit(src, Version::new(0), &[ev(1, 100, 50), ev(2, 150, 10)]).unwrap();
        let p = Parsed::parse(s[0].bytes()).unwrap();
        assert_eq!(p.header.extension, 1);
        assert_eq!(p.body[1], 2);
        // Many events split into sections of at most 4096 bytes.
        let many: Vec<EitEvent> = (0..400).map(|i| ev(i, u32::from(i) * 60, 60)).collect();
        let s = eit(src, Version::new(0), &many).unwrap();
        assert!(s.len() > 1);
        assert!(s.iter().all(|x| x.len() <= 4096));
    }

    /// The hostile events of the audit, as the types hold them: a title and a description
    /// longer than their fields and a length past 20 bits. Each still makes a section.
    #[test]
    fn hostile_event_text_and_length_still_make_sections() {
        let src = SourceId::new(1).unwrap();
        for text in ["x".repeat(5000), "\u{65e5}".repeat(5000)] {
            let e = EitEvent {
                id: EventId::new(1).unwrap(),
                start: GpsSeconds(100),
                length: EventLength::clamped(u32::MAX),
                etm: EtmLocation::Here,
                title: Title::new(&text),
                descriptors: vec![],
            };
            assert_eq!(e.length, EventLength::MAX);
            let s = eit(src, Version::new(0), std::slice::from_ref(&e)).unwrap();
            let p = Parsed::parse(s[0].bytes()).unwrap();
            // reserved '11', ETM_location 1, length_in_seconds all ones.
            assert_eq!(&p.body[8..11], &[0xDF, 0xFF, 0xFF]);
            let text = Description::new(&text);
            let etm = ett(1, Version::new(0), EtmId::Event(src, e.id), &text).unwrap();
            assert!(etm.len() <= 4096);
        }
        assert_eq!(EventLength::clamped(0).get(), 1);
        assert_eq!(EventLength::clamped(1 << 20), EventLength::MAX);
        assert_eq!(EventLength::clamped(3600).get(), 3600);
    }

    #[test]
    fn etm_ids() {
        let s = SourceId::new(3).unwrap();
        assert_eq!(EtmId::Channel(s).value(), 0x0003_0000);
        assert_eq!(
            EtmId::Event(s, EventId::new(5).unwrap()).value(),
            0x0003_0016
        );
    }

    #[test]
    fn stt_bytes() {
        let s = stt(GpsSeconds(0x5000_0000), 18, DaylightSaving::default()).unwrap();
        let p = Parsed::parse(s.bytes()).unwrap();
        assert_eq!(p.body, &[0, 0x50, 0, 0, 0, 18, 0x60, 0]);
        assert_eq!(s.table_id(), 0xCD);
    }
}
