//! What a carrier's streams are on air, where it differs from the lineup, and the one place
//! its table versions are kept (SPEC §7.8, §8.3).
//!
//! An `auto` E-AC-3 track codes mono, stereo or 5.1 as its source is (and 7.1 on a
//! parameterized service), and its PMT descriptor's `number_of_channels` must say which
//! (A/53-3 §5.8.1.3; A/52 Table G.3 has no "at most" form; `101` for 7.1). So the PMT changes with the frame where the mode does: the audio thread makes the
//! new PMT and ties it to that frame (`tb_mux::Mux::pmt_at`), and the table thread's later
//! builds describe the same state. Both stamp versions from the same [`Versions`] under one
//! lock, and each sends to the carrier's queue while it holds the lock, so the order of the
//! messages in the queue is the order of the versions, and the mux applies them in that
//! order (a table set that comes after a switch waits for it).
//!
//! The EIT keeps the lineup's descriptor, the widest mode: it describes the event as
//! planned (A/65 §6.9.1.2), and an event's source may change its layout during it. The CVCT
//! of a parameterized service is built from the streams on air (`tb_psip::build`), but its
//! component_list_descriptor's E-AC-3 max_channels is the track's most
//! (`tb_psip::lineup::Audio::max_channels`), so a mode switch leaves it as it is.

use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex, MutexGuard};

use tb_mux::Stream;
use tb_psip::build::{OnAir, pmt_table};
use tb_psip::descriptor::Eac3Descriptor;
use tb_psip::lineup::{AudioCodec, Carrier, Program, ProgramNumber, Video};
use tb_psip::version::Versions;

use crate::carrier::CarrierMsg;
use crate::config::{AudioPlan, CarrierPlan};
use crate::ids::TrackId;

/// The state behind the lock.
#[derive(Debug)]
pub struct Inner {
    /// Every table version of the carrier (persisted by the table thread).
    pub versions: Versions,
    /// The programs as the table thread last built them (the lineup with the current
    /// event's rating): a switch's PMT is made from them.
    pub programs: Vec<Program>,
    /// Per program, its streams as on air.
    pub on_air: Vec<OnAir>,
    /// A reload's change of a program's video entry (its codec, its level, its captions,
    /// SPEC §13.4) waits for its frame: by program number, the video entry as on air, which
    /// every table build uses in place of the lineup's ([`CarrierTables::lineup_on_air`]),
    /// and whether the switch to the lineup's has been made. Taken off once the table
    /// thread's lineup has the entry on air.
    pub held_video: std::collections::BTreeMap<u16, (Video, bool)>,
    /// For a held video entry not yet switched, by program number: the entry the lineup has,
    /// and the MGT and CVCT as they will be once it is on air (the CVCT's
    /// service_location_descriptor names the video's stream_type), built by the table thread
    /// on a copy of the versions, so their versions are those its next build gives them. The
    /// switch sends them right after its PMT (`tb_mux::Mux::pmt_at_with`).
    pub next_tables: std::collections::BTreeMap<u16, NextTables>,
}

/// The MGT and CVCT of a held video entry's switch ([`Inner::next_tables`]).
#[derive(Debug, Clone)]
pub struct NextTables {
    /// The entry they describe.
    pub video: Video,
    /// The tables.
    pub tables: Vec<tb_psip::build::Table>,
    /// Their versions as stamped on the copy, recorded in the carrier's versions when the
    /// switch sends them (so the table thread's next build of the same content keeps them).
    pub stamps: Vec<(tb_psip::version::Key, tb_psip::version::Stored)>,
}

/// A carrier's table versions and the state of its streams on air, shared by the table thread
/// and the audio thread.
#[derive(Debug)]
pub struct CarrierTables {
    inner: Mutex<Inner>,
}

impl CarrierTables {
    /// The carrier of `plan` with `versions`, every auto E-AC-3 track on air in its stereo mode
    /// (the slate is stereo).
    pub fn new(plan: &CarrierPlan, versions: Versions) -> Arc<Self> {
        let on_air = plan
            .programs
            .iter()
            .zip(plan.lineup.programs())
            .map(|(p, lp)| OnAir {
                video: None,
                video_entry: None,
                audio: p
                    .audio
                    .iter()
                    .zip(&lp.audio)
                    .map(|(a, la)| mode_codec(a, &la.codec, 2))
                    .collect(),
            })
            .collect();
        Arc::new(CarrierTables {
            inner: Mutex::new(Inner {
                versions,
                programs: plan.lineup.programs().to_vec(),
                on_air,
                held_video: std::collections::BTreeMap::new(),
                next_tables: std::collections::BTreeMap::new(),
            }),
        })
    }

    /// The state, locked. A thread that panicked while holding it left nothing half-made
    /// that matters here (versions are stamped whole), so a poisoned lock is taken as is.
    pub fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Until its switch, the program numbered `number` keeps `video` (its entry as on air) in
    /// every table, whatever the lineup says: a reload changed its video entry, and the PMT
    /// changes at the new stream's first access unit ([`CarrierTables::switch_video`]). The
    /// reload sets it before the table thread or the video hub hear of the change.
    pub fn hold_video(&self, number: ProgramNumber, video: Video) {
        let mut g = self.lock();
        // The entry on air: a hold's (switched or not: a reload's change may still wait for
        // its frame), else the table thread's last lineup (with no hold it is on air), else
        // the running plan's (`video`).
        let on = match g.held_video.get(&number.get()) {
            Some((v, _)) => v.clone(),
            None => g
                .programs
                .iter()
                .find(|p| p.number == number)
                .map_or(video, |p| p.video.clone()),
        };
        g.held_video.insert(number.get(), (on, false));
    }

    /// From the next access unit of program `program`'s video on, its video entry is
    /// `video`: the PMT (the program as on air with that entry) is stamped and tied to that
    /// access unit (`CarrierMsg::PmtAt`), and the tables keep it from now on. `base` is the
    /// program as the reload described it (the table thread may not have its lineup yet).
    /// False when the carrier's queue is full: nothing changed, and the caller tries again
    /// with its next access unit.
    pub fn switch_video(
        &self,
        program: crate::ids::ProgramId,
        base: &Program,
        tx: &SyncSender<CarrierMsg>,
    ) -> bool {
        let mut g = self.lock();
        let Inner {
            versions,
            programs,
            on_air,
            held_video,
            next_tables,
        } = &mut *g;
        let number = base.number;
        // the program as on air: the reload's description, the current event's rating, the
        // audio tracks' modes on air
        let mut p = base.clone();
        let i = programs.iter().position(|q| q.number == number);
        if let Some(q) = i.and_then(|i| programs.get(i)) {
            p.rating = q.rating.clone();
        }
        // (the new entry is on air from here: the PMT, and every later audio switch, say it)
        let entry_before = i
            .and_then(|i| on_air.get_mut(i))
            .map(|o| o.video_entry.replace(base.video.clone()));
        let p = match i.and_then(|i| on_air.get(i)) {
            Some(o) => o.apply(&p),
            None => p,
        };
        let saved = versions.clone();
        let before = held_video.get(&number.get()).cloned();
        held_video.insert(number.get(), (base.video.clone(), true));
        // (the MGT and CVCT of the new entry, when the table thread made them for it)
        let next = next_tables
            .get(&number.get())
            .filter(|n| n.video == base.video)
            .cloned();
        let also = next.as_ref().map_or_else(Vec::new, |n| n.tables.clone());
        let sent = match pmt_table(&p, versions) {
            Ok((t, _)) => tx
                .try_send(CarrierMsg::PmtAt(program, Stream::Video, t, also))
                .is_ok(),
            Err(e) => {
                tracing::error!(program = number.get(), "PMT switch of the video: {e}");
                false
            }
        };
        if sent {
            next_tables.remove(&number.get());
            for (k, s) in next.into_iter().flat_map(|n| n.stamps) {
                versions.put(k, s);
            }
        } else {
            if let (Some(before), Some(o)) = (entry_before, i.and_then(|i| on_air.get_mut(i))) {
                o.video_entry = before;
            }
            *versions = saved;
            match before {
                Some(b) => held_video.insert(number.get(), b),
                None => held_video.remove(&number.get()),
            };
        }
        sent
    }

    /// Whether the table thread has made the MGT and CVCT for the program numbered `number`
    /// with `video` on air ([`Inner::next_tables`]): its switch waits for them (a switch
    /// without them would leave the CVCT describing the old entry until the next build).
    pub fn prepared(&self, number: ProgramNumber, video: &Video) -> bool {
        self.lock()
            .next_tables
            .get(&number.get())
            .is_some_and(|n| n.video == *video)
    }

    /// Puts each held video entry ([`CarrierTables::hold_video`]) into the streams on air
    /// of `lineup`'s programs (`OnAir::video_entry`): the PMT and the CVCT describe it, the EIT
    /// the lineup's. A switched entry the lineup now has is let go.
    pub fn apply_holds(inner: &mut Inner, lineup: &Carrier) {
        inner.held_video.retain(|n, (v, switched)| {
            !(*switched
                && lineup
                    .programs()
                    .iter()
                    .any(|p| p.number.get() == *n && p.video == *v))
        });
        Self::holds_into(&inner.held_video, &mut inner.on_air, lineup, None);
    }

    /// The held entries into `on_air` (in `lineup`'s order), but for the program numbered
    /// `but`.
    fn holds_into(
        held: &std::collections::BTreeMap<u16, (Video, bool)>,
        on_air: &mut [OnAir],
        lineup: &Carrier,
        but: Option<u16>,
    ) {
        for (o, p) in on_air.iter_mut().zip(lineup.programs()) {
            o.video_entry = match held.get(&p.number.get()) {
                Some((v, _)) if Some(p.number.get()) != but => Some(v.clone()),
                _ => None,
            };
        }
    }

    /// For each held video entry not yet switched whose lineup entry differs, the MGT and
    /// CVCT as they will be once the lineup's is on air ([`Inner::next_tables`]): `build`
    /// makes a table set of a lineup on a copy of the versions.
    pub fn prepare_next(
        inner: &mut Inner,
        lineup: &Carrier,
        mut build: impl FnMut(
            &[OnAir],
            &mut tb_psip::version::Versions,
        ) -> Option<tb_psip::build::TableSet>,
    ) {
        inner.next_tables.clear();
        let pending: Vec<(u16, Video)> = lineup
            .programs()
            .iter()
            .filter_map(|p| match inner.held_video.get(&p.number.get()) {
                Some((v, false)) if *v != p.video => Some((p.number.get(), p.video.clone())),
                _ => None,
            })
            .collect();
        for (n, video) in pending {
            let mut on = inner.on_air.clone();
            Self::holds_into(&inner.held_video, &mut on, lineup, Some(n));
            let mut v = inner.versions.clone();
            if let Some(set) = build(&on, &mut v) {
                let tables: Vec<tb_psip::build::Table> = set
                    .tables
                    .into_iter()
                    .filter(|t| {
                        matches!(
                            t.kind,
                            tb_psip::build::TableKind::Mgt | tb_psip::build::TableKind::Cvct
                        )
                    })
                    .collect();
                // (the MGT, table_id 0xC7, and the CVCT, 0xC9, on the base PID)
                let stamps = v
                    .export()
                    .into_iter()
                    .filter(|(k, _)| k.pid == 0x1FFB && matches!(k.table_id, 0xC7 | 0xC9))
                    .collect();
                inner.next_tables.insert(
                    n,
                    NextTables {
                        video,
                        tables,
                        stamps,
                    },
                );
            }
        }
    }

    /// From the next frame of `track` (of the program numbered `number`) on, the track is on
    /// air as `codec`: its PMT is stamped and tied to that frame (`CarrierMsg::PmtAt`). False
    /// when the carrier's queue is full: nothing changed, and the caller keeps its mode and
    /// tries again with a later frame. False too when the carrier has no such program or
    /// track (a reload took it off).
    pub fn switch_audio(
        &self,
        track: TrackId,
        number: ProgramNumber,
        codec: AudioCodec,
        tx: &SyncSender<CarrierMsg>,
    ) -> bool {
        let mut g = self.lock();
        let Inner {
            versions,
            programs,
            on_air,
            held_video,
            ..
        } = &mut *g;
        let Some(i) = programs.iter().position(|p| p.number == number) else {
            return false;
        };
        let (Some(p), Some(o)) = (programs.get(i), on_air.get_mut(i)) else {
            return false;
        };
        let Some(k) = p.audio.iter().position(|a| a.pid.pid() == track.pid) else {
            return false;
        };
        let Some(slot) = o.audio.get_mut(k) else {
            return false;
        };
        let before = slot.replace(codec);
        let saved = versions.clone();
        // (with the video entry as on air, if a reload's switch of it is pending or made)
        let mut q = o.apply(p);
        if let Some((v, _)) = held_video.get(&number.get()) {
            q.video = v.clone();
        }
        let sent = match pmt_table(&q, versions) {
            Ok((t, _)) => tx
                .try_send(CarrierMsg::PmtAt(
                    track.program,
                    Stream::Audio(track.pid),
                    t,
                    Vec::new(),
                ))
                .is_ok(),
            Err(e) => {
                tracing::error!(program = number.get(), "PMT switch: {e}");
                false
            }
        };
        if !sent {
            *versions = saved;
            if let Some(slot) = o.audio.get_mut(k) {
                *slot = before;
            }
        }
        sent
    }
}

/// The descriptor of a track's mode for `channels` (1, 2, 6 or 8) when it differs by mode:
/// an `auto` E-AC-3 track, whose `number_of_channels` is that of the mode's coding (A/52 Table
/// G.3; `101` for 7.1). `None` for every other track: its lineup descriptor holds for every
/// frame (an AC-3 `auto` track says "at most 6 channels", A/52 Table A4.5).
pub fn mode_codec(plan: &AudioPlan, lineup: &AudioCodec, channels: usize) -> Option<AudioCodec> {
    if !plan.auto {
        return None;
    }
    let AudioCodec::Eac3(d) = lineup else {
        return None;
    };
    let f = plan.eac3_fields(channels)?;
    Some(AudioCodec::Eac3(Eac3Descriptor {
        audio_service_type: f.audio_service_type,
        number_of_channels: f.number_of_channels,
        ..d.clone()
    }))
}

/// An auto E-AC-3 track's way to change its PMT with its mode.
#[derive(Debug, Clone)]
pub struct TrackSwitch {
    tables: Arc<CarrierTables>,
    track: TrackId,
    number: ProgramNumber,
    /// Each mode (1, 2, 6 and, where 7.1 is allowed, 8 channels) with its descriptor.
    codecs: Vec<(usize, AudioCodec)>,
}

impl TrackSwitch {
    /// The switch of `track` of the program numbered `number` in `lineup`, when its
    /// descriptor depends on its mode ([`mode_codec`]).
    pub fn new(
        tables: Arc<CarrierTables>,
        lineup: &Carrier,
        plan: &AudioPlan,
        track: TrackId,
        number: ProgramNumber,
    ) -> Option<Self> {
        let la = &lineup
            .programs()
            .iter()
            .find(|p| p.number == number)?
            .audio
            .iter()
            .find(|a| a.pid.pid() == track.pid)?
            .codec;
        let codecs = plan
            .modes()
            .iter()
            .map(|&c| mode_codec(plan, la, c).map(|d| (c, d)))
            .collect::<Option<Vec<_>>>()?;
        Some(TrackSwitch {
            tables,
            track,
            number,
            codecs,
        })
    }

    /// The mode (1, 2, 6 or 8 channels) whose descriptor says this E-AC-3 access unit (its
    /// number_of_channels, A/52 Table G.3: that of independent substream 0, or `101` with a
    /// dependent substream that makes more than 5.1, §G3.5): the mode a passed access unit
    /// goes on air in.
    pub fn mode_of(&self, au: &[u8]) -> Option<usize> {
        let a = tb_ac3::inspect::inspect_access_unit(au).ok()?;
        let i = a.main();
        let channels = a.program(0)?.channels();
        let f = tb_ac3::broadcast::eac3_program_descriptor_fields(
            i.bsmod.unwrap_or(0),
            i.acmod,
            i.dsurmod,
            channels,
        )
        .ok()?;
        self.codecs.iter().find_map(|(c, d)| match d {
            AudioCodec::Eac3(d) if d.number_of_channels == f.number_of_channels => Some(*c),
            _ => None,
        })
    }

    /// The track goes to the mode for `channels` (1, 2, 6 or 8) from its next frame
    /// ([`CarrierTables::switch_audio`]). False: it stays in its mode for now, as it does
    /// for a mode it does not have.
    pub fn switch(&self, channels: usize, tx: &SyncSender<CarrierMsg>) -> bool {
        let Some((_, codec)) = self.codecs.iter().find(|(c, _)| *c == channels) else {
            return false;
        };
        self.tables
            .switch_audio(self.track, self.number, codec.clone(), tx)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]
mod tests {
    use super::*;

    /// Track `k` of the first program of `c` and that program's number.
    fn track(c: &CarrierPlan, k: usize) -> (TrackId, ProgramNumber) {
        let p = &c.programs[0];
        let pid = p.psip.audio[k].pid.pid();
        (TrackId { program: p.id, pid }, p.psip.number)
    }

    fn plant(audio: &str) -> crate::config::Plant {
        let text = format!(
            "[[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n[[carrier.program]]\nnumber = 1\nid = \"s\"\nshort_name = \"S\"\nvirtual_channel = \"20.1\"\nsource_id = 1\nvideo = {{ format = \"480i\", max_kbps = 4000 }}\naudio = [ {audio} ]\n"
        );
        crate::config::load(&text).unwrap()
    }

    /// On a parameterized service an auto E-AC-3 track has four modes, and the mode of a
    /// passed access unit is read from its substreams: a 7.1 access unit (independent
    /// substream 0 in 3/2 + LFE and a dependent substream) is mode 8, its core alone mode 6,
    /// stereo mode 2. The switch to 8 says `101`.
    #[test]
    fn a_passed_access_unit_has_its_mode() {
        let text = "[[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n[[carrier.program]]\nnumber = 1\nid = \"s\"\nshort_name = \"S\"\nvirtual_channel = \"20.1\"\nsource_id = 1\nvideo = { format = \"480i\", max_kbps = 4000 }\naudio = [ { codec = \"eac3\", layout = \"auto\", rate_kbps = 768 } ]\nservice_type = \"parameterized\"\n";
        let p = crate::config::load(text).unwrap();
        let c = &p.carriers[0];
        let plan = &c.programs[0].audio[0];
        let t = CarrierTables::new(c, Versions::new());
        let s = TrackSwitch::new(t.clone(), &c.lineup, plan, track(c, 0).0, track(c, 0).1).unwrap();
        let au = |channels: usize| {
            let cfg = plan.encoder_config(channels).unwrap();
            let mut e = tb_ac3::AnyEncoder::new(cfg);
            let x = vec![0.0f32; 1536];
            let planes = vec![&x[..]; channels];
            e.encode_frame(&planes).unwrap().to_vec()
        };
        let seven = au(8);
        assert_eq!(s.mode_of(&seven), Some(8));
        let core = tb_ac3::inspect::frame_length(&seven).unwrap().bytes;
        assert_eq!(s.mode_of(&seven[..core]), Some(6));
        assert_eq!(s.mode_of(&au(2)), Some(2));
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        assert!(s.switch(8, &tx));
        assert!(matches!(
            rx.try_recv(),
            Ok(CarrierMsg::PmtAt(_, Stream::Audio(_), _, _))
        ));
        let on = t.lock().on_air[0].audio[0].clone();
        assert_eq!(
            on.and_then(|c| c.eac3().map(|d| d.number_of_channels)),
            Some(5)
        );
    }

    /// An auto E-AC-3 track starts on air in stereo while the lineup (and so the EIT) plans
    /// 5.1; each switch ties the next PMT version to the next frame; the table thread's next
    /// build has the same version. AC-3 and fixed tracks never switch.
    #[test]
    fn an_auto_eac3_track_switches_its_pmt() {
        let p = plant(
            "{ codec = \"eac3\", layout = \"auto\", rate_kbps = 448 }, \
             { language = \"spa\", layout = \"auto\", rate_kbps = 384 }, \
             { language = \"fra\", codec = \"eac3\", layout = \"5.1\", rate_kbps = 384 }",
        );
        let c = &p.carriers[0];
        let t = CarrierTables::new(c, Versions::new());
        let channels = |o: &Option<AudioCodec>| {
            o.as_ref()
                .and_then(|c| c.eac3())
                .map(|d| d.number_of_channels)
        };
        {
            let g = t.lock();
            assert_eq!(channels(&g.on_air[0].audio[0]), Some(2));
            assert_eq!(g.on_air[0].audio[1], None);
            assert_eq!(g.on_air[0].audio[2], None);
        }
        assert_eq!(
            c.lineup.programs()[0].audio[0]
                .codec
                .eac3()
                .unwrap()
                .number_of_channels,
            4
        );
        let plan = &c.programs[0].audio;
        assert!(
            TrackSwitch::new(t.clone(), &c.lineup, &plan[1], track(c, 1).0, track(c, 1).1)
                .is_none()
        );
        assert!(
            TrackSwitch::new(t.clone(), &c.lineup, &plan[2], track(c, 2).0, track(c, 2).1)
                .is_none()
        );
        let s =
            TrackSwitch::new(t.clone(), &c.lineup, &plan[0], track(c, 0).0, track(c, 0).1).unwrap();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let build = |t: &CarrierTables| {
            let mut g = t.lock();
            let Inner {
                versions, on_air, ..
            } = &mut *g;
            tb_psip::build::build_on_air(
                &c.lineup,
                on_air,
                &[],
                &p.guide,
                &[],
                tb_psip::gps::GpsSeconds(1_400_000_000),
                p.leap,
                versions,
            )
            .unwrap()
        };
        let pmt_version = |s: &tb_psip::build::TableSet| {
            s.tables
                .iter()
                .find(|t| matches!(t.kind, tb_psip::build::TableKind::Pmt(_)))
                .unwrap()
                .version
                .get()
        };
        assert_eq!(pmt_version(&build(&t)), 0);
        for (k, ch) in [(1u8, 1usize), (2, 6)] {
            assert!(s.switch(ch, &tx));
            match rx.try_recv().unwrap() {
                CarrierMsg::PmtAt(_, Stream::Audio(_), table, _) => {
                    assert_eq!(table.version.get(), k)
                }
                _ => panic!("not a switch"),
            }
            assert_eq!(pmt_version(&build(&t)), k);
        }
        // A full queue: nothing changes, not even the version.
        tx.try_send(CarrierMsg::VideoRate(crate::ids::ProgramId::new(1), 0))
            .unwrap();
        assert!(!s.switch(2, &tx));
        assert_eq!(channels(&t.lock().on_air[0].audio[0]), Some(4));
        assert_eq!(pmt_version(&build(&t)), 2);
    }
}
