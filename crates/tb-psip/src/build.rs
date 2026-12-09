//! The complete table set of one carrier: PAT, PMTs, CVCT, EIT-0…EIT-(n−1), event ETTs and the
//! MGT that describes them (computed last, from the sections actually built, so its PIDs,
//! versions and byte counts are right by construction). The STT is not here: its content
//! depends on the moment it is sent, so the mux makes it ([`crate::tables::stt`]).
//!
//! A program's PMT and the CVCT describe its streams as they are on air ([`OnAir`]), which may
//! differ from the lineup (an `auto` E-AC-3 track's channels follow its source, SPEC §8.3);
//! the EIT describes the event as the lineup plans it (A/65 §6.9.1). [`pmt_table`] makes a
//! program's PMT alone, stamped from the same versions, for a switch tied to an access unit
//! (SPEC §7.8).
//!
//! The guide cannot stop the set. Its text and times are bounded by their types
//! ([`crate::guide`]); what can still fail for one event (its descriptors) costs that event,
//! and what can fail for one table costs that table, each counted in [`Skipped`]. The PAT, the
//! PMTs, the CVCT and the MGT depend on the lineup alone, except for the rating of the current
//! event in a PMT, which is left out if the PMT cannot carry it.

use tb_ts::Pid;
use tb_ts::section::{Section, TableId, Version};

use crate::Error;
use crate::descriptor::Descriptor;
use crate::gps::{GpsSeconds, LeapSeconds};
use crate::guide::{Schedule, Window, events_in};
use crate::lineup::{AudioCodec, Carrier, Program, ProgramNumber, VideoCodec};
use crate::tables::{self, EtmId, MgtEntry, TableType};
use crate::text::Description;
use crate::version::{Key, Versions};

type SectionsFn = Box<dyn Fn(Version) -> Result<Vec<Section>, Error>>;

/// Guide settings (SPEC §7.5, `[psip]` of the configuration).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuideConfig {
    /// EIT windows sent, 1..=128 (the default 8 covers 24 hours). At least EIT-0 is always
    /// sent: an MGT listing the CVCT alone is an open question of the standard
    /// (`docs/notes/standards-digest.md` "Open questions" 2).
    pub windows: u8,
    /// Each ETT instance on a PID gets its own `ETT_table_id_extension` (1, 2, …) as A/65
    /// §6.6 requires; `false` sends 0 everywhere, which some receivers need (footnote 13).
    pub ett_unique_extension: bool,
    /// Windows with no scheduled event get one event titled with the service name.
    pub placeholders: bool,
    /// Send service location descriptors in the CVCT (optional on cable).
    pub service_location: bool,
}

impl Default for GuideConfig {
    fn default() -> Self {
        GuideConfig {
            windows: 8,
            ett_unique_extension: true,
            placeholders: true,
            service_location: true,
        }
    }
}

/// What a table is, for the carousel's periods.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TableKind {
    /// PAT.
    Pat,
    /// The PMT of a program.
    Pmt(ProgramNumber),
    /// MGT.
    Mgt,
    /// CVCT.
    Cvct,
    /// EIT-k.
    Eit(u8),
    /// Event ETT-k.
    EventEtt(u8),
    /// The RRT of a rating region of our own.
    Rrt(u8),
}

/// One table: its PID, kind, version and sections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    /// The PID.
    pub pid: Pid,
    /// What it is.
    pub kind: TableKind,
    /// Its version.
    pub version: Version,
    /// Its sections, in order.
    pub sections: Vec<Section>,
}

impl Table {
    /// Total bytes.
    pub fn bytes(&self) -> u32 {
        self.sections.iter().map(|s| s.len() as u32).sum()
    }
}

/// What a program's streams are on air where it differs from the lineup: the PMT and the CVCT
/// describe this; the EIT keeps the lineup's plan for the event (A/65 §6.9.1.1, §6.9.1.2:
/// the audio "planned for or present as an element of the event").
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct OnAir {
    /// The video's codec and its signaling, if not the lineup's.
    pub video: Option<VideoCodec>,
    /// The video's whole entry (codec, captions, STD_descriptor), if not the lineup's: a
    /// change of it waits for its frame while the EIT already describes the event as planned.
    pub video_entry: Option<crate::lineup::Video>,
    /// Per audio track (in the order of the tracks on air: `audio_entries`, else the
    /// lineup's), its codec and descriptor, if not as listed. A track beyond the vector is as
    /// listed.
    pub audio: Vec<Option<AudioCodec>>,
    /// The program's whole list of audio tracks, if not the lineup's: a change of the tracks
    /// goes on air one track at a time, each at its frame, while the EIT already describes
    /// the event as planned.
    pub audio_entries: Option<Vec<crate::lineup::Audio>>,
    /// The caption services the program sends now, if not the lineup's: its PMT's
    /// caption_service_descriptor, and the EIT's (A/65 §6.9.2). A program whose caption source
    /// changes in its running stream announces what it sends (the lineup's entry is then the
    /// most it may announce, for the PMT's size).
    pub captions: Option<Vec<crate::descriptor::CaptionService>>,
    /// Caption services it sent and sends no more, each with the time it stopped: an EIT
    /// event that began before then had it "during some portion of the event", and keeps it in
    /// its descriptor (A/65 §6.9.2).
    pub captions_ended: Vec<(crate::descriptor::CaptionService, GpsSeconds)>,
}

impl OnAir {
    /// `p` as it is on air. The PIDs, languages and the rest stay the lineup's, but for the
    /// audio tracks when `audio_entries` lists them.
    pub fn apply(&self, p: &Program) -> Program {
        let mut q = p.clone();
        if let Some(v) = self.video {
            q.video.codec = v;
        }
        if let Some(v) = &self.video_entry {
            q.video = v.clone();
        }
        if let Some(a) = &self.audio_entries {
            q.audio = a.clone();
        }
        if let Some(c) = &self.captions {
            q.video.captions = c.clone();
        }
        for (a, on) in q.audio.iter_mut().zip(&self.audio) {
            if let Some(c) = on {
                a.codec = c.clone();
            }
        }
        q
    }
}

/// The PMT of `p` (a program as on air, [`OnAir::apply`]) with its version from `versions`,
/// under the key a build uses, so a PMT made here and one a later build makes for the same
/// content have the same version. A rating the PMT cannot carry is left out (the second value
/// is then true), as a build does.
pub fn pmt_table(p: &Program, versions: &mut Versions) -> Result<(Table, bool), Error> {
    crate::lineup::check_service_audio(p)?;
    let pid = p.pmt_pid.pid();
    let key = Key {
        pid: pid.get(),
        table_id: 0x02,
        extension: Some(p.number.get()),
    };
    // The rating is the one part of a PMT that comes from the schedule. The lineup holds
    // every PMT to its section for the ratings it was checked with (`Carrier::new`,
    // `Carrier::check_ratings`); a rating outside those is left out here.
    let fits = |p: &Program| {
        tables::pmt(p, Version::new(0)).is_ok_and(|s| s.len() <= crate::lineup::PMT_MAX)
    };
    let bare;
    let (p, skipped) = if p.rating.is_some() && !fits(p) {
        bare = Program {
            rating: None,
            ..p.clone()
        };
        (&bare, true)
    } else {
        (p, false)
    };
    let (v, s) = versions.stamp(key, |v| tables::pmt(p, v).map(|s| vec![s]))?;
    Ok((
        Table {
            pid,
            kind: TableKind::Pmt(p.number),
            version: v,
            sections: s,
        },
        skipped,
    ))
}

/// What a build left out because it could not be written. All zero in a healthy plant; the
/// caller reports anything else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Skipped {
    /// Events left out of an EIT instance (their descriptors do not fit or are not valid), once
    /// per window they are in.
    pub events: u32,
    /// Event descriptions left out of an ETT, once per window; the event stays in the EIT
    /// without one.
    pub descriptions: u32,
    /// EIT instances sent empty and whole EIT-k or ETT-k tables left out.
    pub tables: u32,
    /// PMTs sent without the current event's rating.
    pub pmt_ratings: u32,
}

impl Skipped {
    /// Whether anything was left out.
    pub fn any(&self) -> bool {
        *self != Skipped::default()
    }
}

/// A carrier's tables.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TableSet {
    /// Every table but the STT.
    pub tables: Vec<Table>,
    /// What could not be written and was left out.
    pub skipped: Skipped,
}

/// The descriptors every EIT event of a program carries when the EIT is present on cable
/// (A/65 Table 6.25b, p.67): one AC-3 or E-AC-3 descriptor per audio service (A/65 §6.9.1.1,
/// §6.9.1.2, p.68) and the caption service descriptor when captions are carried.
pub fn event_defaults(p: &Program) -> Vec<Descriptor> {
    let mut d: Vec<Descriptor> = p.audio.iter().map(|a| a.codec.descriptor()).collect();
    if !p.video.captions.is_empty() {
        d.push(Descriptor::CaptionService(p.video.captions.clone()));
    }
    d
}

/// The event's own descriptors, then each default whose tag the event's own do not have. The
/// tags are those of the event's own descriptors only: a program with two audio streams
/// gives every event two audio descriptors (A/65 §6.9.1.1 asks for one per audio service).
fn with_defaults(mut own: Vec<Descriptor>, defaults: &[Descriptor]) -> Vec<Descriptor> {
    let tags: Vec<u8> = own.iter().map(Descriptor::tag).collect();
    for d in defaults {
        if !tags.contains(&d.tag()) {
            own.push(d.clone());
        }
    }
    own
}

/// Builds every table of `carrier` at time `now`, with versions from `versions`.
pub fn build(
    carrier: &Carrier,
    schedules: &[Schedule],
    guide: &GuideConfig,
    now: GpsSeconds,
    leap: LeapSeconds,
    versions: &mut Versions,
) -> Result<TableSet, Error> {
    build_with_ratings(carrier, schedules, guide, &[], now, leap, versions)
}

/// [`build`], and the RRT of each rating system of our own in `ratings`, listed in the MGT.
/// A/65 §6.4 asks for the RRT of every region an advisory in use refers to; sending one for a
/// region nothing refers to is allowed.
///
/// An error is a fault of the lineup, of `guide` or of `ratings` (the configuration); no
/// schedule causes one.
pub fn build_with_ratings(
    carrier: &Carrier,
    schedules: &[Schedule],
    guide: &GuideConfig,
    ratings: &[crate::rating::RatingSystem],
    now: GpsSeconds,
    leap: LeapSeconds,
    versions: &mut Versions,
) -> Result<TableSet, Error> {
    build_on_air(carrier, &[], schedules, guide, ratings, now, leap, versions)
}

/// [`build_with_ratings`] with the programs' streams as `on_air` says (one per program, in
/// the carrier's order; a program beyond it is as the lineup says): the PMTs and the CVCT's
/// service location descriptors describe them, the EIT the lineup but for its caption
/// services, which are those sent ([`OnAir::captions`]; with [`OnAir::captions_ended`] in the
/// events that began before they ended, A/65 §6.9.2).
#[allow(
    clippy::too_many_arguments,
    reason = "the whole input of a carrier's tables"
)]
pub fn build_on_air(
    carrier: &Carrier,
    on_air: &[OnAir],
    schedules: &[Schedule],
    guide: &GuideConfig,
    ratings: &[crate::rating::RatingSystem],
    now: GpsSeconds,
    leap: LeapSeconds,
    versions: &mut Versions,
) -> Result<TableSet, Error> {
    let aired: Vec<Program> = carrier
        .programs()
        .iter()
        .enumerate()
        .map(|(i, p)| on_air.get(i).map_or_else(|| p.clone(), |o| o.apply(p)))
        .collect();
    if guide.windows == 0 || guide.windows > 128 {
        return Err(Error::Invalid("guide windows must be 1..=128"));
    }
    let mut out = Vec::new();
    let mut skipped = Skipped::default();
    let tsid = carrier.tsid();
    let one = |s: Section| vec![s];

    let (v, s) = versions.stamp(
        Key {
            pid: 0,
            table_id: 0x00,
            extension: Some(tsid),
        },
        |v| tables::pat(carrier, v).map(one),
    )?;
    out.push(Table {
        pid: Pid::PAT,
        kind: TableKind::Pat,
        version: v,
        sections: s,
    });

    for p in &aired {
        let (t, bare) = pmt_table(p, versions)?;
        skipped.pmt_ratings += u32::from(bare);
        out.push(t);
    }

    let mut mgt = Vec::new();
    let key = Key {
        pid: Pid::PSIP_BASE.get(),
        table_id: TableId::CVCT.get(),
        extension: Some(tsid),
    };
    // The service location descriptors name each stream's stream_type (A/65 §6.9.5): as on air.
    let aired_carrier = Carrier::new(tsid, aired.clone())?;
    let (v, s) = versions.stamp(key, |v| {
        tables::cvct(&aired_carrier, v, guide.service_location)
    })?;
    let cvct = Table {
        pid: Pid::PSIP_BASE,
        kind: TableKind::Cvct,
        version: v,
        sections: s,
    };
    mgt.push(MgtEntry {
        table_type: TableType::CvctCurrent,
        pid: cvct.pid,
        version: v,
        number_bytes: cvct.bytes(),
    });
    let mut psip = vec![cvct];

    let w0 = Window::of(now, leap);
    for k in 0..guide.windows {
        let w = w0.plus(u32::from(k));
        let mut eit_sections: Vec<SectionsFn> = Vec::new();
        let mut all_etms: Vec<(EtmId, Description)> = Vec::new();
        for (i, p) in carrier.programs().iter().enumerate() {
            let src = p.channel.source_id;
            let empty;
            let sched = match schedules.iter().find(|s| s.source() == src) {
                Some(s) => s,
                None => {
                    empty = Schedule::empty(src, &p.channel.short_name.text());
                    &empty
                }
            };
            // The caption services of each event: those sent now, and those that ended after
            // it began (A/65 §6.9.2: "one or more closed captioning services during some
            // portion of the event").
            let air = on_air.get(i);
            let now_caps = air
                .and_then(|o| o.captions.clone())
                .unwrap_or_else(|| p.video.captions.clone());
            let ended = air.map_or(&[][..], |o| &o.captions_ended[..]);
            let mut bare = p.clone();
            bare.video.captions = Vec::new();
            let base = event_defaults(&bare);
            let mut evs = events_in(sched, w, leap, guide.placeholders, &base);
            for (e, _) in &mut evs {
                let mut caps = now_caps.clone();
                for (c, until) in ended {
                    if e.start < *until && !caps.contains(c) && caps.len() < 16 {
                        caps.push(*c);
                    }
                }
                let mut defaults = base.clone();
                if !caps.is_empty() {
                    defaults.push(Descriptor::CaptionService(caps));
                }
                e.descriptors = with_defaults(std::mem::take(&mut e.descriptors), &defaults);
            }
            // An event whose record cannot be written (its descriptors) is left out alone.
            let before = evs.len();
            evs.retain(|(e, _)| tables::eit_event(e).is_ok());
            skipped.events += (before - evs.len()) as u32;
            // A description that cannot be written leaves its event without one.
            let mut etms = Vec::new();
            for (e, d) in &mut evs {
                let Some(text) = d.take() else {
                    continue;
                };
                let id = EtmId::Event(src, e.id);
                if tables::ett(0, Version::new(0), id, &text).is_ok() {
                    etms.push((id, text));
                } else {
                    e.etm = crate::lineup::EtmLocation::None;
                    skipped.descriptions += 1;
                }
            }
            let mut evs: Vec<_> = evs.into_iter().map(|(e, _)| e).collect();
            // An instance that cannot be written is sent with no events (A/65 §6.5, p.40:
            // every channel has an instance in every EIT).
            if tables::eit(src, Version::new(0), &evs).is_err() {
                evs.clear();
                etms.clear();
                skipped.tables += 1;
            }
            all_etms.extend(etms);
            eit_sections.push(Box::new(move |v| tables::eit(src, v, &evs)));
        }
        let pid = w.eit_pid();
        let key = Key {
            pid: pid.get(),
            table_id: TableId::EIT.get(),
            extension: None,
        };
        let stamped = versions.stamp(key, |v| {
            let mut all = Vec::new();
            for f in &eit_sections {
                all.extend(f(v)?);
            }
            Ok(all)
        });
        // Not reached: every instance was written once above. A table that fails is left out
        // of the set and of the MGT, with its ETT.
        let Ok((v, s)) = stamped else {
            skipped.tables += 1;
            continue;
        };
        let t = Table {
            pid,
            kind: TableKind::Eit(k),
            version: v,
            sections: s,
        };
        mgt.push(MgtEntry {
            table_type: TableType::Eit(k),
            pid,
            version: v,
            number_bytes: t.bytes(),
        });
        psip.push(t);

        if !all_etms.is_empty() {
            let pid = w.ett_pid();
            let key = Key {
                pid: pid.get(),
                table_id: TableId::ETT.get(),
                extension: None,
            };
            let unique = guide.ett_unique_extension;
            let stamped = versions.stamp(key, |v| {
                all_etms
                    .iter()
                    .enumerate()
                    .map(|(i, (id, text))| {
                        let ext = if unique { (i + 1) as u16 } else { 0 };
                        tables::ett(ext, v, *id, text)
                    })
                    .collect()
            });
            let Ok((v, s)) = stamped else {
                skipped.tables += 1;
                continue;
            };
            let t = Table {
                pid,
                kind: TableKind::EventEtt(k),
                version: v,
                sections: s,
            };
            mgt.push(MgtEntry {
                table_type: TableType::EventEtt(k),
                pid,
                version: v,
                number_bytes: t.bytes(),
            });
            psip.push(t);
        }
    }

    for sys in ratings {
        let ext = 0xFF00 | u16::from(sys.region());
        let key = Key {
            pid: Pid::PSIP_BASE.get(),
            table_id: TableId::RRT.get(),
            extension: Some(ext),
        };
        let (v, s) = versions.stamp(key, |v| tables::rrt(sys, v).map(one))?;
        let t = Table {
            pid: Pid::PSIP_BASE,
            kind: TableKind::Rrt(sys.region()),
            version: v,
            sections: s,
        };
        mgt.push(MgtEntry {
            table_type: TableType::Rrt(sys.region()),
            pid: t.pid,
            version: v,
            number_bytes: t.bytes(),
        });
        psip.push(t);
    }

    let key = Key {
        pid: Pid::PSIP_BASE.get(),
        table_id: TableId::MGT.get(),
        extension: Some(0),
    };
    let (v, s) = versions.stamp(key, |v| tables::mgt(&mgt, v).map(one))?;
    out.push(Table {
        pid: Pid::PSIP_BASE,
        kind: TableKind::Mgt,
        version: v,
        sections: s,
    });
    out.extend(psip);
    Ok(TableSet {
        tables: out,
        skipped,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tables::tests::carrier;
    use tb_ts::section::Parsed;

    const LEAP: LeapSeconds = LeapSeconds(18);

    /// Every audio service's descriptor reaches the event, two of the same tag included; an
    /// event's own descriptor of a tag replaces the defaults of that tag.
    #[test]
    fn events_get_one_audio_descriptor_per_service() {
        let c = carrier();
        let p = &c.programs()[0];
        let a = p.audio[0].codec.descriptor();
        let two = [a.clone(), a.clone()];
        assert_eq!(with_defaults(vec![], &two).len(), 2);
        assert_eq!(with_defaults(vec![a], &two).len(), 1);
    }

    fn now() -> GpsSeconds {
        GpsSeconds::from_unix(1_795_660_000, LEAP).unwrap()
    }

    /// A rating system of our own: its RRT on the base PID, listed in the MGT with its bytes
    /// and version.
    #[test]
    fn rrt_is_built_and_listed() {
        let mut v = Versions::new();
        let sys = crate::rating::tests::cursed();
        let set = build_with_ratings(
            &carrier(),
            &[],
            &GuideConfig::default(),
            std::slice::from_ref(&sys),
            now(),
            LEAP,
            &mut v,
        )
        .unwrap();
        let rrt = set
            .tables
            .iter()
            .find(|t| t.kind == TableKind::Rrt(0x10))
            .unwrap();
        assert_eq!(rrt.pid, Pid::PSIP_BASE);
        let mgt = set
            .tables
            .iter()
            .find(|t| t.kind == TableKind::Mgt)
            .unwrap();
        let p = Parsed::parse(mgt.sections[0].bytes()).unwrap();
        let n = usize::from(u16::from_be_bytes([p.body[1], p.body[2]]));
        let mut found = false;
        let mut i = 3;
        for _ in 0..n {
            let e = &p.body[i..i + 11];
            if u16::from_be_bytes([e[0], e[1]]) == 0x0310 {
                found = true;
                assert_eq!(u16::from_be_bytes([e[2], e[3]]) & 0x1FFF, 0x1FFB);
                assert_eq!(e[4] & 0x1F, rrt.version.get());
                assert_eq!(u32::from_be_bytes([e[5], e[6], e[7], e[8]]), rrt.bytes());
            }
            i += 11 + usize::from(u16::from_be_bytes([e[9], e[10]]) & 0x0FFF);
        }
        assert!(found, "the MGT lists the RRT");
    }

    /// The guide of the audit: titles and descriptions longer than their fields, a length
    /// past the 20-bit field, overlapping events, and an event whose descriptors cannot be
    /// written. The set is built; the base tables are the ones a build with no guide makes;
    /// the one bad event is left out and counted, and the others are in the EIT.
    #[test]
    fn a_hostile_guide_does_not_stop_the_set() {
        use crate::descriptor::Descriptor;
        use crate::guide::Event;
        use crate::rating::{Advisory, RegionRating};
        use crate::tables::{EventId, EventLength};
        use crate::text::{Description, Title};

        let c = carrier();
        let cfg = GuideConfig::default();
        let base = build(&c, &[], &cfg, now(), LEAP, &mut Versions::new()).unwrap();
        let t = now().0;
        let ev = |id: u16, start: u32, length: u32, text: &str| Event {
            id: EventId::new(id).unwrap(),
            start: GpsSeconds(start),
            length: EventLength::clamped(length),
            title: Title::new(text),
            description: Some(Description::new(text)),
            descriptors: vec![],
        };
        // Nine rating regions: more than a content advisory descriptor carries.
        let unwritable = Descriptor::ContentAdvisory(Advisory {
            us: None,
            regions: (3..12)
                .map(|region| RegionRating {
                    region,
                    values: vec![],
                    description: "x".into(),
                })
                .collect(),
        });
        let mut bad = ev(5, t + 1500, 60, "bad");
        bad.descriptors.push(unwritable);
        let (hostile, trimmed) = Schedule::new(
            c.programs()[0].channel.source_id,
            "TB1",
            vec![
                ev(1, t - 600, 900, &"x".repeat(248)),
                ev(2, t + 300, 600, &"\u{65e5}".repeat(124)),
                ev(3, t + 900, 600, &"d".repeat(5000)),
                bad,
                // Overlaps event 3.
                ev(4, t + 1000, 60, "overlap"),
                // Longer than the 20-bit field holds.
                ev(6, t + 1600, u32::MAX, "forever"),
            ],
            LEAP,
        );
        assert_eq!(trimmed.events, 1);
        let set = build(&c, &[hostile], &cfg, now(), LEAP, &mut Versions::new()).unwrap();
        // The bad event is in EIT-0 only; nothing else was left out.
        assert_eq!(
            set.skipped,
            Skipped {
                events: 1,
                ..Skipped::default()
            }
        );
        let table = |s: &TableSet, k: TableKind| s.tables.iter().find(|t| t.kind == k).cloned();
        let mut kinds = vec![TableKind::Pat, TableKind::Cvct];
        kinds.extend(c.programs().iter().map(|p| TableKind::Pmt(p.number)));
        for k in kinds {
            assert_eq!(table(&set, k), table(&base, k), "{k:?}");
            assert!(table(&set, k).is_some(), "{k:?}");
        }
        assert!(table(&set, TableKind::Mgt).is_some());
        // EIT-0 of the hostile service lists the four good events, the last to the field's end.
        let eit0 = table(&set, TableKind::Eit(0)).unwrap();
        let p = Parsed::parse(eit0.sections[0].bytes()).unwrap();
        assert_eq!(p.header.extension, 1);
        assert_eq!(p.body[1], 4);
        for k in 0..cfg.windows {
            let eit = table(&set, TableKind::Eit(k)).unwrap();
            assert_eq!(eit.sections.len(), 6);
            assert!(table(&set, TableKind::EventEtt(k)).is_some());
        }
    }

    /// A rating the PMT cannot carry (nine regions), or cannot carry in its section (seven
    /// regions with descriptions, which the lineup was not checked for), is left out of the
    /// PMT and counted; the PMT is sent without it.
    #[test]
    fn a_pmt_is_sent_without_a_rating_it_cannot_carry() {
        use crate::rating::{Advisory, RegionRating};
        let c = carrier();
        let cfg = GuideConfig::default();
        let base = build(&c, &[], &cfg, now(), LEAP, &mut Versions::new()).unwrap();
        for regions in [9, 7] {
            let mut ps = c.programs().to_vec();
            ps[0].rating = Some(Advisory {
                us: None,
                regions: (3..3 + regions)
                    .map(|region| RegionRating {
                        region,
                        values: vec![],
                        // sixteen characters of four bytes each
                        description: "\u{1F4FA}".repeat(16),
                    })
                    .collect(),
            });
            let rated = Carrier::new(c.tsid(), ps).unwrap();
            let set = build(&rated, &[], &cfg, now(), LEAP, &mut Versions::new()).unwrap();
            assert_eq!(set.skipped.pmt_ratings, 1);
            assert_eq!(set.tables, base.tables);
        }
        // The longest US rating is carried: the lineup made room for it.
        let mut ps = c.programs().to_vec();
        ps[0].rating = Some(crate::rating::UsRating::LONGEST.into());
        let rated = Carrier::new(c.tsid(), ps).unwrap();
        let set = build(&rated, &[], &cfg, now(), LEAP, &mut Versions::new()).unwrap();
        assert_eq!(set.skipped.pmt_ratings, 0);
        let pmts = set
            .tables
            .iter()
            .filter(|t| matches!(t.kind, TableKind::Pmt(_)));
        assert!(
            pmts.clone()
                .all(|t| t.sections.len() == 1 && t.sections[0].packets() == 1)
        );
        assert_eq!(pmts.count(), 6);
    }

    /// An E-AC-3 descriptor in `channels` (A/52 Table G.3).
    fn eac3(channels: u8) -> crate::lineup::AudioCodec {
        crate::lineup::AudioCodec::Eac3(crate::descriptor::Eac3Descriptor {
            audio_service_type: 0,
            number_of_channels: channels,
            main: Some((0, 1)),
            asvc: None,
            lang: crate::text::Lang::ENG,
        })
    }

    /// 7.1 E-AC-3 (number_of_channels 101) is refused on a service_type 0x02 program, in the
    /// lineup and in a PMT for a stream on air (A/53-6 §7.1, §7.1.5), and so is E-AC-3 with
    /// no AC-3 complete main service (A/53-3 §5.1.3.1).
    #[test]
    fn seven_one_is_refused_on_service_type_2() {
        let mut ps = carrier().programs().to_vec();
        ps[0].audio[0].codec = eac3(5);
        assert!(matches!(
            Carrier::new(0x0101, ps.clone()),
            Err(Error::Lineup(m)) if m.contains("A/53-6 §7.1")
        ));
        assert!(pmt_table(&ps[0], &mut Versions::new()).is_err());
        // 5.1 E-AC-3 alone on 0x02 lacks the AC-3 complete main service (A/53-3 §5.1.3.1);
        // on 0x07 it is fine.
        ps[0].audio[0].codec = eac3(4);
        assert!(matches!(
            pmt_table(&ps[0], &mut Versions::new()),
            Err(Error::Lineup(m)) if m.contains("A/53-3 §5.1.3.1")
        ));
        ps[0].channel.service_type = crate::lineup::ServiceType::Parameterized;
        assert!(pmt_table(&ps[0], &mut Versions::new()).is_ok());
    }

    /// On a channel of service_type 0x07 the CVCT's component list follows the codecs on
    /// air, and an `auto` track's change of mode, which keeps its most channels, leaves the
    /// CVCT as it was (A/53-6 §7.2.9: max_channels is what the service "might" carry).
    #[test]
    fn a_parameterized_channel_cvct_follows_its_codecs() {
        let mut ps = carrier().programs().to_vec();
        ps[0].channel.service_type = crate::lineup::ServiceType::Parameterized;
        ps[0].audio[0].codec = eac3(5);
        ps[0].audio[0].max_channels = crate::descriptor::MaxChannels::new(8).unwrap();
        let c = Carrier::new(0x0101, ps).unwrap();
        let cfg = GuideConfig::default();
        let mut v = Versions::new();
        let cvct = |on: OnAir, v: &mut Versions| {
            build_on_air(&c, &[on], &[], &cfg, &[], now(), LEAP, v)
                .unwrap()
                .tables
                .into_iter()
                .find(|t| t.kind == TableKind::Cvct)
                .unwrap()
        };
        let a = cvct(OnAir::default(), &mut v);
        let stereo = OnAir {
            video_entry: None,
            audio_entries: None,
            video: None,
            audio: vec![Some(eac3(2))],
            ..OnAir::default()
        };
        assert_eq!(cvct(stereo, &mut v), a);
        let h264 = OnAir {
            video_entry: None,
            audio_entries: None,
            video: Some(VideoCodec::H264 {
                profile_idc: 100,
                constraint_flags: 0,
                level_idc: 40,
            }),
            audio: vec![],
            ..OnAir::default()
        };
        let b = cvct(h264, &mut v);
        assert_eq!(b.version.get(), a.version.get() + 1);
        assert_ne!(b.sections, a.sections);
    }

    /// The caption services sent are the PMT's and the EIT's (A/65 §6.9.2): a service sent
    /// now is in every event; one that ended stays in the events that began before it ended
    /// ("during some portion of the event") and is in no later one; the PMT lists only what
    /// is sent, and its version steps with each change.
    #[test]
    fn captions_sent_are_announced_in_the_pmt_and_the_eit() {
        use crate::descriptor::{CaptionKind, CaptionService, ServiceNumber};
        use crate::text::Lang;
        let c = carrier();
        let cfg = GuideConfig::default();
        let cc1 = CaptionService {
            lang: Lang::ENG,
            kind: CaptionKind::Line21 { field2: false },
            easy_reader: false,
            wide: true,
        };
        let svc1 = CaptionService {
            kind: CaptionKind::Digital(ServiceNumber::new(1).unwrap()),
            ..cc1
        };
        let bytes = |caps: Vec<CaptionService>| {
            let mut b = Vec::new();
            Descriptor::CaptionService(caps).write(&mut b).unwrap();
            b
        };
        let has = |t: &Table, d: &[u8]| {
            t.sections
                .iter()
                .any(|s| s.bytes().windows(d.len()).any(|w| w == d))
        };
        // (a descriptor of one or two services: tag, length, '111' and number_of_services)
        let any_caption = |t: &Table| has(t, &[0x86, 7, 0xE1]) || has(t, &[0x86, 13, 0xE2]);
        // (the carrier's other programs send none)
        let all = |o: OnAir| {
            let mut a = vec![o];
            a.resize(
                c.programs().len(),
                OnAir {
                    captions: Some(vec![]),
                    ..OnAir::default()
                },
            );
            a
        };
        let mut v = Versions::new();
        let pmt = TableKind::Pmt(c.programs()[0].number);
        let get = |set: &TableSet, k: TableKind| set.tables.iter().find(|t| t.kind == k).cloned();
        // nothing sent: no descriptor in the PMT or the events
        let none = OnAir {
            captions: Some(vec![]),
            ..OnAir::default()
        };
        let a = build_on_air(&c, &all(none), &[], &cfg, &[], now(), LEAP, &mut v).unwrap();
        assert!(!any_caption(&get(&a, pmt).unwrap()));
        assert!(!any_caption(&get(&a, TableKind::Eit(0)).unwrap()));
        // CC1 and service 1 sent
        let both = OnAir {
            captions: Some(vec![cc1, svc1]),
            ..OnAir::default()
        };
        let b = build_on_air(&c, &all(both), &[], &cfg, &[], now(), LEAP, &mut v).unwrap();
        let d2 = bytes(vec![cc1, svc1]);
        assert!(has(&get(&b, pmt).unwrap(), &d2));
        assert_eq!(get(&b, pmt).unwrap().version.get(), 1);
        for k in 0..2 {
            assert!(has(&get(&b, TableKind::Eit(k)).unwrap(), &d2), "EIT-{k}");
        }
        // service 1 ended now: the PMT has CC1 alone; EIT-0's event (begun before now) keeps
        // both, EIT-1's (later) has CC1 alone
        let ended = OnAir {
            captions: Some(vec![cc1]),
            captions_ended: vec![(svc1, now())],
            ..OnAir::default()
        };
        let e = build_on_air(&c, &all(ended), &[], &cfg, &[], now(), LEAP, &mut v).unwrap();
        let d1 = bytes(vec![cc1]);
        assert!(has(&get(&e, pmt).unwrap(), &d1));
        assert!(!has(&get(&e, pmt).unwrap(), &d2));
        assert_eq!(get(&e, pmt).unwrap().version.get(), 2);
        assert!(has(&get(&e, TableKind::Eit(0)).unwrap(), &d2));
        assert!(has(&get(&e, TableKind::Eit(1)).unwrap(), &d1));
        assert!(!has(&get(&e, TableKind::Eit(1)).unwrap(), &d2));
    }

    /// One program's caption services change on a carrier of three. What steps is what A/65
    /// and H.222.0 version, and nothing else:
    ///
    /// - its PMT, alone of the PMTs (H.222.0 §2.4.4.9: the version "refers to the definition
    ///   of a single program");
    /// - every EIT-k, as one table (A/65 §6.5: "the version number of EIT-i [...] shall be
    ///   incremented by 1 modulo 32 when any field in the EIT-i changes [...] identical to
    ///   that of the corresponding entry in the MGT"): every instance on its PID takes the
    ///   new version, the other programs' with their content as it was, byte for byte but
    ///   the version_number and the CRC;
    /// - the MGT, whose EIT-k entries carry those versions (§6.2: "incremented by 1 modulo
    ///   32 when any field in the table_types defined in the loop [...] changes"; the
    ///   table_type_version_number "shall be the same as the version_number [...] in the
    ///   actual EIT-3").
    ///
    /// The PAT and the CVCT, which do not carry captions, keep theirs; so does every table at
    /// a build with the same state after.
    #[test]
    fn a_caption_change_steps_its_pmt_every_eit_and_the_mgt() {
        use crate::descriptor::{CaptionKind, CaptionService};
        use crate::text::Lang;
        let c = carrier();
        let c = Carrier::new(c.tsid(), c.programs()[..3].to_vec()).unwrap();
        let cfg = GuideConfig::default();
        let cc1 = CaptionService {
            lang: Lang::ENG,
            kind: CaptionKind::Line21 { field2: false },
            easy_reader: false,
            wide: true,
        };
        let air = |caps0: Vec<CaptionService>| {
            let none = OnAir {
                captions: Some(vec![]),
                ..OnAir::default()
            };
            vec![
                OnAir {
                    captions: Some(caps0),
                    ..OnAir::default()
                },
                none.clone(),
                none,
            ]
        };
        let mut v = Versions::new();
        let a = build_on_air(&c, &air(vec![]), &[], &cfg, &[], now(), LEAP, &mut v).unwrap();
        let b = build_on_air(&c, &air(vec![cc1]), &[], &cfg, &[], now(), LEAP, &mut v).unwrap();
        let again = build_on_air(&c, &air(vec![cc1]), &[], &cfg, &[], now(), LEAP, &mut v).unwrap();
        assert_eq!(again, b, "the same state steps nothing");
        fn get(s: &TableSet, k: TableKind) -> &Table {
            s.tables.iter().find(|t| t.kind == k).unwrap()
        }
        let src0 = c.programs()[0].channel.source_id.get();
        let mut eits = 0;
        for t in &a.tables {
            let u = get(&b, t.kind);
            match t.kind {
                TableKind::Pmt(n) if n == c.programs()[0].number => {
                    assert_eq!(u.version.get(), t.version.get() + 1, "{:?}", t.kind);
                }
                TableKind::Eit(_) => {
                    eits += 1;
                    assert_eq!(u.version.get(), t.version.get() + 1, "{:?}", t.kind);
                    assert_eq!(u.sections.len(), t.sections.len());
                    for (x, y) in t.sections.iter().zip(&u.sections) {
                        let (x, y) = (
                            Parsed::parse(x.bytes()).unwrap(),
                            Parsed::parse(y.bytes()).unwrap(),
                        );
                        assert_eq!(
                            y.header.version, u.version,
                            "every instance of {:?}",
                            t.kind
                        );
                        assert_eq!(x.header.extension, y.header.extension);
                        if x.header.extension == src0 {
                            assert_ne!(x.body, y.body, "{:?} of the program changed", t.kind);
                        } else {
                            assert_eq!(x.body, y.body, "{:?} of a program that did not", t.kind);
                        }
                    }
                }
                TableKind::Mgt => {
                    assert_eq!(u.version.get(), t.version.get() + 1, "{:?}", t.kind);
                }
                _ => assert_eq!(u, t, "{:?}", t.kind),
            }
        }
        assert_eq!(eits, cfg.windows);
        // the MGT's entries are the versions of the tables built
        let mgt = Parsed::parse(get(&b, TableKind::Mgt).sections[0].bytes()).unwrap();
        let n = usize::from(u16::from_be_bytes([mgt.body[1], mgt.body[2]]));
        for e in mgt.body[3..3 + 11 * n].chunks(11) {
            let pid = u16::from_be_bytes([e[2] & 0x1F, e[3]]);
            let t = b
                .tables
                .iter()
                .find(|t| t.pid.get() == pid && t.kind != TableKind::Mgt)
                .unwrap();
            assert_eq!(e[4] & 0x1F, t.version.get(), "{:?}", t.kind);
        }
    }

    /// A stream's state on air changes the PMT alone: a switch's PMT made by `pmt_table` gets
    /// the next version, a build with the same state afterwards makes the same table with
    /// that version, and the EIT, the CVCT and the MGT keep theirs (the EIT describes the
    /// lineup's plan). With no override the PMT is the lineup's (here the same content as the
    /// switch's); a change after that takes the version after.
    #[test]
    fn on_air_streams_change_the_pmt_alone() {
        let mut ps = carrier().programs().to_vec();
        // E-AC-3 alone needs service_type 0x07 (A/53-3 §5.1.3.1).
        ps[0].channel.service_type = crate::lineup::ServiceType::Parameterized;
        ps[0].audio[0].codec = eac3(4);
        let c = Carrier::new(0x0101, ps).unwrap();
        let cfg = GuideConfig::default();
        let mut v = Versions::new();
        let stereo = OnAir {
            video_entry: None,
            audio_entries: None,
            video: None,
            audio: vec![Some(eac3(2))],
            ..OnAir::default()
        };
        let a = build_on_air(
            &c,
            std::slice::from_ref(&stereo),
            &[],
            &cfg,
            &[],
            now(),
            LEAP,
            &mut v,
        )
        .unwrap();
        let table = |s: &TableSet, k: TableKind| s.tables.iter().find(|t| t.kind == k).cloned();
        let pmt1 = TableKind::Pmt(c.programs()[0].number);
        assert_eq!(table(&a, pmt1).unwrap().version.get(), 0);
        let surround = OnAir {
            video_entry: None,
            audio_entries: None,
            video: None,
            audio: vec![Some(eac3(4))],
            ..OnAir::default()
        };
        let (switch, bare) = pmt_table(&surround.apply(&c.programs()[0]), &mut v).unwrap();
        assert!(!bare);
        assert_eq!(switch.version.get(), 1);
        let b = build_on_air(&c, &[surround], &[], &cfg, &[], now(), LEAP, &mut v).unwrap();
        assert_eq!(table(&b, pmt1), Some(switch));
        for t in &a.tables {
            if t.kind != pmt1 {
                assert_eq!(table(&b, t.kind).as_ref(), Some(t), "{:?}", t.kind);
            }
        }
        // The EIT's audio descriptor is the lineup's (more than two channels).
        let eit = table(&b, TableKind::Eit(0)).unwrap();
        let d = crate::descriptor::write_all(&[eac3(4).descriptor()]).unwrap();
        let bytes = eit.sections[0].bytes();
        assert!(bytes.windows(d.len()).any(|w| w == d.as_slice()));
        // No override: the lineup's content, which is the switch's.
        let c2 = build_on_air(&c, &[], &[], &cfg, &[], now(), LEAP, &mut v).unwrap();
        assert_eq!(table(&c2, pmt1).unwrap().version.get(), 1);
        let d2 = build_on_air(&c, &[stereo], &[], &cfg, &[], now(), LEAP, &mut v).unwrap();
        assert_eq!(table(&d2, pmt1).unwrap().version.get(), 2);
    }

    #[test]
    fn mgt_describes_what_was_built() {
        let mut v = Versions::new();
        let set = build(
            &carrier(),
            &[],
            &GuideConfig::default(),
            now(),
            LEAP,
            &mut v,
        )
        .unwrap();
        let mgt = set
            .tables
            .iter()
            .find(|t| t.kind == TableKind::Mgt)
            .unwrap();
        let p = Parsed::parse(mgt.sections[0].bytes()).unwrap();
        let n = usize::from(u16::from_be_bytes([p.body[1], p.body[2]]));
        assert_eq!(n, 1 + 8); // CVCT + EIT-0..7 (placeholders carry no ETM)
        let mut i = 3;
        for _ in 0..n {
            let e = &p.body[i..i + 11];
            let tt = u16::from_be_bytes([e[0], e[1]]);
            let pid = u16::from_be_bytes([e[2] & 0x1F, e[3]]);
            let ver = e[4] & 0x1F;
            let nb = u32::from_be_bytes([e[5], e[6], e[7], e[8]]);
            let t = set
                .tables
                .iter()
                .find(|t| t.pid.get() == pid && t.kind != TableKind::Mgt)
                .unwrap();
            assert_eq!(ver, t.version.get());
            assert_eq!(nb, t.bytes(), "number_bytes of table type {tt:#x}");
            i += 11;
        }
        // Every service has an instance in every EIT (A/65 §6.5).
        for t in set
            .tables
            .iter()
            .filter(|t| matches!(t.kind, TableKind::Eit(_)))
        {
            assert_eq!(t.sections.len(), 6);
        }
    }

    /// The MGT of a carrier with no program (one just added, or one whose last program a
    /// reload took off). A/65 §6.5 (p.40): EIT-k has one instance per virtual channel, so
    /// with none it has no section; A/65 §6.2 (p.27-28): a cable MGT lists 2 to 370 table
    /// types, and number_bytes is the bytes a table type uses. So each EIT-k is listed with 0
    /// bytes and sends nothing, and with the CVCT the MGT has the two table types cable asks
    /// for (an MGT of the CVCT alone, tables_defined 1, is outside the range). Every table
    /// type is listed with the bytes the set has on its PID. (2026-12-09: the self-check
    /// reported the empty EITs' PIDs as missing; the checker's fault, `tb-ts-verify`'s
    /// `empty_table_type`.) With its program the same carrier's EITs have their bytes.
    #[test]
    fn an_empty_carrier_lists_its_eits_with_no_bytes() {
        let mgt_entries = |set: &TableSet| -> Vec<(u16, u16, u32)> {
            let mgt = set
                .tables
                .iter()
                .find(|t| t.kind == TableKind::Mgt)
                .unwrap();
            let p = Parsed::parse(mgt.sections[0].bytes()).unwrap();
            let n = usize::from(u16::from_be_bytes([p.body[1], p.body[2]]));
            let mut i = 3;
            let mut out = Vec::new();
            for _ in 0..n {
                let e = &p.body[i..i + 11];
                let tt = u16::from_be_bytes([e[0], e[1]]);
                let pid = u16::from_be_bytes([e[2] & 0x1F, e[3]]);
                let nb = u32::from_be_bytes([e[5], e[6], e[7], e[8]]);
                let dl = usize::from(u16::from_be_bytes([e[9] & 0x0F, e[10]]));
                out.push((tt, pid, nb));
                i += 11 + dl;
            }
            out
        };
        let sent = |set: &TableSet, pid: u16| -> u32 {
            set.tables
                .iter()
                .filter(|t| t.pid.get() == pid && t.kind != TableKind::Mgt)
                .map(Table::bytes)
                .sum()
        };
        let is_eit = |tt: u16| (0x0100..=0x017F).contains(&tt);
        let windows = usize::from(GuideConfig::default().windows);
        let mut v = Versions::new();
        let empty = Carrier::new(0x0101, Vec::new()).unwrap();
        let set = build(&empty, &[], &GuideConfig::default(), now(), LEAP, &mut v).unwrap();
        let listed = mgt_entries(&set);
        assert!((2..=370).contains(&listed.len()), "{listed:?}");
        for (tt, pid, nb) in &listed {
            assert_eq!(*nb, sent(&set, *pid), "table type {tt:#06x} on {pid:#06x}");
        }
        let eits: Vec<_> = listed.iter().filter(|(tt, _, _)| is_eit(*tt)).collect();
        assert_eq!(eits.len(), windows);
        assert!(eits.iter().all(|(_, _, nb)| *nb == 0), "{eits:?}");
        // the same carrier with its program: every EIT has its instance and its bytes
        let full = carrier();
        let set = build(&full, &[], &GuideConfig::default(), now(), LEAP, &mut v).unwrap();
        let eits = mgt_entries(&set)
            .into_iter()
            .filter(|(tt, pid, nb)| is_eit(*tt) && *nb > 0 && *nb == sent(&set, *pid))
            .count();
        assert_eq!(eits, windows);
    }

    #[test]
    fn versions_stable_then_bump_on_change() {
        let mut v = Versions::new();
        let c = carrier();
        let a = build(&c, &[], &GuideConfig::default(), now(), LEAP, &mut v).unwrap();
        let b = build(&c, &[], &GuideConfig::default(), now(), LEAP, &mut v).unwrap();
        assert_eq!(a, b);
        let mut ps = c.programs().to_vec();
        ps[0].channel.short_name = crate::text::ShortName::new("NEW").unwrap();
        let c2 = Carrier::new(c.tsid(), ps).unwrap();
        let d = build(&c2, &[], &GuideConfig::default(), now(), LEAP, &mut v).unwrap();
        let ver = |s: &TableSet, k: TableKind| {
            s.tables.iter().find(|t| t.kind == k).unwrap().version.get()
        };
        assert_eq!(ver(&d, TableKind::Cvct), ver(&a, TableKind::Cvct) + 1);
        assert_eq!(ver(&d, TableKind::Mgt), ver(&a, TableKind::Mgt) + 1);
        assert_eq!(ver(&d, TableKind::Pat), ver(&a, TableKind::Pat));
    }
}
