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
//!
//! **Programs join and leave** (SPEC §13.4). A reload's new program is held out of every
//! table until its first access unit ([`CarrierTables::hold_add`]): then the video hub
//! announces it ([`CarrierTables::announce`]), which stamps the PAT, its PMT and every other
//! table that changes with it under the lock and ties them to that access unit in the mux.
//! A program a reload takes off stays in every table until its streams have ended
//! ([`CarrierTables::hold_remove`]); then the hub retires it ([`CarrierTables::retire`]):
//! the PAT without it and the tables that change go once its last byte has gone.
//!
//! **One table change in flight at a time.** A change that goes with a stream (a video entry's
//! switch, an audio track's step, a program announced or retired) stamps the MGT and the
//! CVCT (and the PAT) and waits in the mux for its frame. Two in flight could reach the air
//! in the other order than stamped, a version going back. So each takes the carrier's slot
//! ([`CarrierTables::reserve`]) and holds it until the mux says it has taken effect
//! ([`CarrierTables::ack`], from `tb_mux::Mux::take_done`); a change that finds the slot taken
//! waits (the audio thread tries again with its next frame, the video hub does not start the
//! new stream). So a program's video and its audio may change in one reload: the steps go
//! one after the other.

use std::sync::atomic::{AtomicU64, Ordering};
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
    /// A reload's change of a program's audio tracks goes on air one track at a time, each at
    /// its frame (SPEC §13.4): by program number, the tracks as on air (their planned
    /// descriptors; `OnAir::audio` has the modes on air, by the same index), which every
    /// table build uses in place of the lineup's, and whether the last step has been made.
    /// Taken off once the table thread's lineup has the same tracks.
    pub held_audio: std::collections::BTreeMap<u16, (Vec<tb_psip::lineup::Audio>, bool)>,
    /// What the table thread's last build was made of ([`BuildInputs`]): a video entry's
    /// switch builds its MGT and CVCT from it, for exactly the entry it puts on air. `None`
    /// until the first build.
    pub inputs: Option<BuildInputs>,
    /// Programs a reload added, by number, not yet announced: out of every table until
    /// [`CarrierTables::announce`]; with their streams as on air at their start.
    pub adding: std::collections::BTreeMap<u16, OnAir>,
    /// Programs a reload took off, by number, still on air: in every table (as last built)
    /// until [`CarrierTables::retire`].
    pub removing: std::collections::BTreeMap<u16, Program>,
    /// The tag of the next change that takes the slot ([`CarrierTables::reserve`]).
    next_tag: u64,
}

/// The inputs of a carrier's table build but the streams on air and the versions: the
/// table thread's last (`tables::rebuild`). A switch of a program's video entry builds the
/// MGT and CVCT of its new entry from them under the lock, so its PMT and the tables that
/// describe the same entry are made together and go together (SPEC §7.8, §13.4).
#[derive(Debug, Clone)]
pub struct BuildInputs {
    /// The lineup, with each program's current rating.
    pub lineup: Carrier,
    /// The guide's schedules.
    pub schedules: Vec<tb_psip::guide::Schedule>,
    /// The table thread's lineup with every program a reload gave it (the programs on air
    /// are `lineup`'s): an added program's entry is taken from it when it is announced.
    pub full: Carrier,
    /// The guide's settings.
    pub guide: tb_psip::build::GuideConfig,
    /// The rating systems.
    pub ratings: Vec<tb_psip::rating::RatingSystem>,
    /// The build's time.
    pub now: tb_psip::gps::GpsSeconds,
    /// The leap seconds.
    pub leap: tb_psip::gps::LeapSeconds,
}

/// What a step of a reload's change of a program's audio tracks does to one track
/// ([`CarrierTables::switch_track`]).
#[derive(Debug, Clone)]
pub enum TrackStep {
    /// A new track: its mux stream, which the PMT lists from its first frame.
    Add(tb_mux::AudioConfig),
    /// A track coded anew on its PID (codec, layout, rate, language, input): the PMT changes
    /// at the new coding's first frame.
    Change(tb_ts::Pid),
    /// A track taken off: the PMT without it goes after its last frame.
    Remove(tb_ts::Pid),
}

impl TrackStep {
    /// The PID of the track.
    pub fn pid(&self) -> tb_ts::Pid {
        match self {
            TrackStep::Add(c) => c.pid,
            TrackStep::Change(p) | TrackStep::Remove(p) => *p,
        }
    }
}

/// A table's version as stamped.
type VersionStamp = (tb_psip::version::Key, tb_psip::version::Stored);

impl BuildInputs {
    /// The MGT and CVCT of the programs on air `programs` ([`Inner::programs`]) with their
    /// streams `on_air` (by place), built on a copy of `versions`, and the versions they took
    /// (to be recorded when they are sent, so the table thread's next build of the same
    /// content keeps them). `None` when the build fails.
    fn psip_tables(
        &self,
        programs: &[Program],
        on_air: &[OnAir],
        versions: &Versions,
    ) -> Option<(Vec<tb_psip::build::Table>, Vec<VersionStamp>)> {
        self.psip_tables_of(programs, on_air, versions, false)
    }

    /// [`BuildInputs::psip_tables`], with the EITs when `eit` (their events' caption services
    /// follow what the programs send, `OnAir::captions`).
    ///
    /// The programs are those on air now, not `lineup`'s: a program announced or retired
    /// since the table thread's last build is in them or not, as it is in the PAT on air.
    /// (Until 2026-12-09 this built from `lineup`: a switch between a program's announcement
    /// and the next build sent a CVCT and EITs without it, SCTE 54 §7.8.1.1, A/65 §5.2,
    /// §6.5.)
    fn psip_tables_of(
        &self,
        programs: &[Program],
        on_air: &[OnAir],
        versions: &Versions,
        eit: bool,
    ) -> Option<(Vec<tb_psip::build::Table>, Vec<VersionStamp>)> {
        let mut v = versions.clone();
        let lineup = Carrier::new(self.lineup.tsid(), programs.to_vec()).ok()?;
        let set = tb_psip::build::build_on_air(
            &lineup,
            on_air,
            &self.schedules,
            &self.guide,
            &self.ratings,
            self.now,
            self.leap,
            &mut v,
        )
        .ok()?;
        let tables = set
            .tables
            .into_iter()
            .filter(|t| {
                matches!(
                    t.kind,
                    tb_psip::build::TableKind::Mgt | tb_psip::build::TableKind::Cvct
                ) || (eit && matches!(t.kind, tb_psip::build::TableKind::Eit(_)))
            })
            .collect();
        // (the MGT, table_id 0xC7, and the CVCT, 0xC9, on the base PID; the EITs, 0xCB)
        let stamps = v
            .export()
            .into_iter()
            .filter(|(k, _)| {
                (k.pid == 0x1FFB && matches!(k.table_id, 0xC7 | 0xC9))
                    || (eit && k.table_id == 0xCB)
            })
            .collect();
        Some((tables, stamps))
    }
}

/// A change of the carrier's programs, built under the lock: the tables before and after.
struct Membership {
    /// The tables after the change, with the versions they took.
    after: tb_psip::build::TableSet,
    /// The versions after it.
    versions: Versions,
    /// The tables whose content the change makes new (not the PAT nor a PMT): MGT, CVCT, the
    /// guide's tables of the program's source.
    changed: Vec<tb_psip::build::Table>,
}

impl BuildInputs {
    /// The tables of the programs `members` (the on-air entries `on_air`, by place) built on
    /// a copy of `versions`, and which of them differ from the tables of `before`
    /// (`before_air`): what a program announced or taken off changes. `None` when either
    /// build fails.
    fn membership(
        &self,
        before: (&[Program], &[OnAir]),
        after: (&[Program], &[OnAir]),
        versions: &Versions,
    ) -> Option<Membership> {
        let build = |programs: &[Program], air: &[OnAir], v: &mut Versions| {
            let lineup = Carrier::new(self.lineup.tsid(), programs.to_vec()).ok()?;
            tb_psip::build::build_on_air(
                &lineup,
                air,
                &self.schedules,
                &self.guide,
                &self.ratings,
                self.now,
                self.leap,
                v,
            )
            .ok()
        };
        let old = build(before.0, before.1, &mut versions.clone())?;
        let mut v = versions.clone();
        let after = build(after.0, after.1, &mut v)?;
        let changed = after
            .tables
            .iter()
            .filter(|t| {
                !matches!(
                    t.kind,
                    tb_psip::build::TableKind::Pat | tb_psip::build::TableKind::Pmt(_)
                ) && !old
                    .tables
                    .iter()
                    .any(|o| o.pid == t.pid && o.kind == t.kind && o.version == t.version)
            })
            .cloned()
            .collect();
        Some(Membership {
            after,
            versions: v,
            changed,
        })
    }
}

/// A carrier's table versions and the state of its streams on air, shared by the table thread
/// and the audio thread.
#[derive(Debug)]
pub struct CarrierTables {
    inner: Mutex<Inner>,
    /// The tag of the change in flight (0: none): see the module's documentation.
    inflight: AtomicU64,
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
                audio: p
                    .audio
                    .iter()
                    .zip(&lp.audio)
                    .map(|(a, la)| mode_codec(a, &la.codec, 2))
                    .collect(),
                captions: Some(Vec::new()),
                ..OnAir::default()
            })
            .collect();
        Arc::new(CarrierTables {
            inner: Mutex::new(Inner {
                versions,
                programs: plan.lineup.programs().to_vec(),
                on_air,
                held_video: std::collections::BTreeMap::new(),
                held_audio: std::collections::BTreeMap::new(),
                inputs: None,
                adding: std::collections::BTreeMap::new(),
                removing: std::collections::BTreeMap::new(),
                next_tag: 1,
            }),
            inflight: AtomicU64::new(0),
        })
    }

    /// Takes the carrier's slot for one change that goes with a stream (the module's
    /// documentation): its tag, or `None` while another change is in flight. The holder
    /// gives it to the change ([`CarrierTables::switch_video`], [`CarrierTables::announce`],
    /// [`CarrierTables::retire`]), or back with [`CarrierTables::release`].
    pub fn reserve(&self) -> Option<u64> {
        let tag = {
            let mut g = self.lock();
            let t = g.next_tag;
            g.next_tag += 1;
            t
        };
        self.inflight
            .compare_exchange(0, tag, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| tag)
    }

    /// Gives the slot back: the change tagged `tag` was not made, or has taken effect in the
    /// mux (the carrier thread's [`CarrierTables::ack`]).
    pub fn release(&self, tag: u64) {
        let _ = self
            .inflight
            .compare_exchange(tag, 0, Ordering::AcqRel, Ordering::Acquire);
    }

    /// The change tagged `tag` has taken effect in the mux (`tb_mux::Mux::take_done`).
    pub fn ack(&self, tag: u64) {
        self.release(tag);
    }

    /// Whether a change is in flight.
    pub fn busy(&self) -> bool {
        self.inflight.load(Ordering::Acquire) != 0
    }

    /// No change waits: no program held to be added or taken off, none in flight. (A
    /// carrier a reload took off ends only then, `carrier::CarrierState::finished`.)
    pub fn settled(&self) -> bool {
        let g = self.lock();
        g.adding.is_empty() && g.removing.is_empty() && !self.busy()
    }

    /// The slot for a change: `tag` if the caller holds it, else a new one if it is free.
    fn slot(&self, tag: Option<u64>) -> Option<u64> {
        match tag {
            Some(t) if self.inflight.load(Ordering::Acquire) == t => Some(t),
            Some(_) => None,
            None => self.reserve(),
        }
    }

    /// Holds a reload's new program numbered `number` out of every table until it is
    /// announced ([`CarrierTables::announce`]), with its streams as they will be on air at
    /// its start (`on`). The reload sets it before the table thread hears of the program.
    pub fn hold_add(&self, number: ProgramNumber, on: OnAir) {
        self.lock().adding.insert(number.get(), on);
    }

    /// Keeps the program numbered `number`, which a reload took off, in every table as last
    /// built until it is retired ([`CarrierTables::retire`]). The reload sets it before the
    /// table thread hears of the change.
    pub fn hold_remove(&self, number: ProgramNumber) {
        let mut g = self.lock();
        // (one not yet announced was never on air: it is only forgotten)
        if g.adding.remove(&number.get()).is_some() {
            return;
        }
        if let Some(p) = g.programs.iter().find(|p| p.number == number).cloned() {
            g.removing.insert(number.get(), p);
        }
    }

    /// Forgets a program added and taken off before it was announced: it was never on air.
    pub fn forget_add(&self, number: ProgramNumber) {
        self.lock().adding.remove(&number.get());
    }

    /// The programs on air of a build whose lineup is `full`: its programs but those not yet
    /// announced, and those being taken off in the places they had. `full` itself when no
    /// program is being added or taken off.
    pub fn members(inner: &Inner, full: &Carrier) -> Vec<Program> {
        let mut v: Vec<Program> = full
            .programs()
            .iter()
            .filter(|p| {
                !inner.adding.contains_key(&p.number.get())
                    && !inner.removing.contains_key(&p.number.get())
            })
            .cloned()
            .collect();
        for (n, p) in &inner.removing {
            // (after the program before it on air, if that one is still there)
            let before: Vec<u16> = inner
                .programs
                .iter()
                .map(|q| q.number.get())
                .take_while(|m| m != n)
                .collect();
            let at = before
                .iter()
                .rev()
                .find_map(|m| v.iter().position(|q| q.number.get() == *m).map(|k| k + 1))
                .unwrap_or(0);
            v.insert(at.min(v.len()), p.clone());
        }
        v
    }

    /// Makes the state's programs `members`: each keeps its streams on air (by number), a new
    /// one takes its own from when it was held ([`CarrierTables::hold_add`]).
    pub fn realign(inner: &mut Inner, members: &[Program]) {
        if inner.programs.len() == members.len()
            && inner
                .programs
                .iter()
                .zip(members)
                .all(|(a, b)| a.number == b.number)
        {
            inner.programs = members.to_vec();
            return;
        }
        let old: Vec<(u16, OnAir)> = inner
            .programs
            .iter()
            .map(|p| p.number.get())
            .zip(std::mem::take(&mut inner.on_air))
            .collect();
        inner.on_air = members
            .iter()
            .map(|p| {
                let n = p.number.get();
                old.iter()
                    .find(|(m, _)| *m == n)
                    .map(|(_, o)| o.clone())
                    .or_else(|| inner.adding.get(&n).cloned())
                    // (no caption service announced before the program says it sends one)
                    .unwrap_or_else(|| OnAir {
                        captions: Some(Vec::new()),
                        ..OnAir::default()
                    })
            })
            .collect();
        inner.programs = members.to_vec();
    }

    /// Whether the program numbered `number` can be announced now: the table thread has
    /// built with a lineup that has it, it goes with the programs on air (none being taken
    /// off has its number, PIDs, channel or source_id: a program moved on its carrier, or
    /// taken off and added again, waits for the old one's tables to go), and no other change
    /// is in flight (or the caller holds the slot, `tag`).
    pub fn can_announce(&self, number: ProgramNumber, tag: Option<u64>) -> bool {
        let slot = match tag {
            Some(t) => self.inflight.load(Ordering::Acquire) == t,
            None => !self.busy(),
        };
        let g = self.lock();
        if !slot || !g.adding.contains_key(&number.get()) {
            return false;
        }
        let Some(p) = g.inputs.as_ref().and_then(|i| {
            i.full
                .programs()
                .iter()
                .find(|p| p.number == number)
                .cloned()
        }) else {
            return false;
        };
        let tsid = g.inputs.as_ref().map_or(0, |i| i.lineup.tsid());
        let mut members = g.programs.clone();
        members.push(p);
        Carrier::new(tsid, members).is_ok()
    }

    /// Announces program `program` (numbered `number`), held out until now
    /// ([`CarrierTables::hold_add`]): with the tables of the carrier with it, stamped under
    /// the lock, the mux adds it (`cfg`) and ties its PAT, its PMT and the tables that change
    /// with it to its first access unit (`tb_mux::Mux::add_program`); every later build has
    /// it. `tag`: the slot the caller holds ([`CarrierTables::reserve`]), given back by the
    /// mux's acknowledgment. False, with nothing changed, when the tables cannot be built,
    /// the lineup the table thread built last does not have the program yet, the caller
    /// does not hold the slot, or the carrier's queue is full: the caller tries again.
    pub fn announce(
        &self,
        program: crate::ids::ProgramId,
        number: ProgramNumber,
        cfg: tb_mux::ProgramConfig,
        tag: u64,
        tx: &SyncSender<CarrierMsg>,
    ) -> bool {
        if self.inflight.load(Ordering::Acquire) != tag {
            return false;
        }
        let mut g = self.lock();
        let (Some(inputs), Some(on)) = (g.inputs.clone(), g.adding.get(&number.get()).cloned())
        else {
            return false;
        };
        let Some(p) = inputs
            .full
            .programs()
            .iter()
            .find(|p| p.number == number)
            .cloned()
        else {
            return false;
        };
        // (in the place the lineup gives it, after the programs before it there)
        let mut members = g.programs.clone();
        let place = inputs
            .full
            .programs()
            .iter()
            .take_while(|q| q.number != number)
            .filter_map(|q| members.iter().position(|m| m.number == q.number))
            .max()
            .map_or(0, |k| k + 1);
        members.insert(place, p);
        let mut air = g.on_air.clone();
        air.insert(place.min(air.len()), on);
        let Some(m) = inputs.membership((&g.programs, &g.on_air), (&members, &air), &g.versions)
        else {
            tracing::error!(
                program = number.get(),
                "announce: the tables cannot be built"
            );
            return false;
        };
        let pick = |k: tb_psip::build::TableKind| m.after.tables.iter().find(|t| t.kind == k);
        let (Some(pat), Some(pmt)) = (
            pick(tb_psip::build::TableKind::Pat).cloned(),
            pick(tb_psip::build::TableKind::Pmt(number)).cloned(),
        ) else {
            return false;
        };
        let msg = CarrierMsg::Tagged(
            Box::new(CarrierMsg::AddProgram(program, cfg, pat, pmt, m.changed)),
            tag,
        );
        if tx.try_send(msg).is_err() {
            return false;
        }
        g.versions = m.versions;
        g.programs = members;
        g.on_air = air;
        g.adding.remove(&number.get());
        true
    }

    /// Whether the program numbered `number` is a program a reload added that is not yet
    /// announced ([`CarrierTables::hold_add`]): the mux does not know it, and refuses its
    /// streams' access units. Once false, the mux's queue has its [`CarrierMsg::AddProgram`]
    /// ahead of anything sent after.
    pub fn held_out(&self, number: ProgramNumber) -> bool {
        self.lock().adding.contains_key(&number.get())
    }

    /// Whether the program numbered `number` can be retired now: it is held on air
    /// ([`CarrierTables::hold_remove`]), the table thread has built, and the caller holds
    /// the slot (`tag`).
    pub fn can_retire(&self, number: ProgramNumber, tag: u64) -> bool {
        let g = self.lock();
        self.inflight.load(Ordering::Acquire) == tag
            && g.removing.contains_key(&number.get())
            && g.inputs.is_some()
    }

    /// Retires program `program` (numbered `number`), whose streams have ended: the PAT
    /// without it and the tables that change with it are stamped under the lock and go once
    /// its last byte has gone (`tb_mux::Mux::remove_program`); every later build is without
    /// it. `tag` as for [`CarrierTables::announce`]. False, with nothing changed, as there.
    pub fn retire(
        &self,
        program: crate::ids::ProgramId,
        number: ProgramNumber,
        tag: u64,
        tx: &SyncSender<CarrierMsg>,
    ) -> bool {
        if self.inflight.load(Ordering::Acquire) != tag {
            return false;
        }
        let mut g = self.lock();
        let Some(inputs) = g.inputs.clone() else {
            return false;
        };
        if !g.removing.contains_key(&number.get()) {
            return false;
        }
        let keep: Vec<bool> = g.programs.iter().map(|p| p.number != number).collect();
        let members: Vec<Program> = g
            .programs
            .iter()
            .zip(&keep)
            .filter(|(_, k)| **k)
            .map(|(p, _)| p.clone())
            .collect();
        let air: Vec<OnAir> = g
            .on_air
            .iter()
            .zip(&keep)
            .filter(|(_, k)| **k)
            .map(|(o, _)| o.clone())
            .collect();
        let Some(m) = inputs.membership((&g.programs, &g.on_air), (&members, &air), &g.versions)
        else {
            tracing::error!(program = number.get(), "retire: the tables cannot be built");
            return false;
        };
        let Some(pat) = m
            .after
            .tables
            .iter()
            .find(|t| t.kind == tb_psip::build::TableKind::Pat)
            .cloned()
        else {
            return false;
        };
        let msg = CarrierMsg::Tagged(
            Box::new(CarrierMsg::RemoveProgram(program, pat, m.changed)),
            tag,
        );
        if tx.try_send(msg).is_err() {
            return false;
        }
        g.versions = m.versions;
        g.programs = members;
        g.on_air = air;
        g.removing.remove(&number.get());
        true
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
    /// `base`'s: the PMT (the program as on air with that entry) is stamped and tied to that
    /// access unit (`CarrierMsg::PmtAt`) with the MGT and CVCT of the same entry, built here
    /// from the table thread's last inputs ([`BuildInputs`]), and the tables keep it from now
    /// on. `base` is the program as the reload described it (the table thread may not have
    /// its lineup yet). The PMT never goes without its MGT and CVCT: false, with nothing
    /// changed, when they cannot be built or the carrier's queue is full, and the caller
    /// tries again with its next access unit. A video hub asks
    /// [`CarrierTables::can_switch`] before it starts the new stream, so this does not fail
    /// for want of tables. `tag`: the carrier's slot the hub holds for the switch
    /// ([`CarrierTables::reserve`]; `None`: taken here if it is free), given back by the mux
    /// once the switch has taken effect.
    pub fn switch_video(
        &self,
        program: crate::ids::ProgramId,
        base: &Program,
        tag: Option<u64>,
        tx: &SyncSender<CarrierMsg>,
    ) -> bool {
        let Some(slot) = self.slot(tag) else {
            return false;
        };
        let sent = self.switch_video_in(program, base, slot, tx);
        if !sent && tag.is_none() {
            self.release(slot);
        }
        sent
    }

    fn switch_video_in(
        &self,
        program: crate::ids::ProgramId,
        base: &Program,
        slot: u64,
        tx: &SyncSender<CarrierMsg>,
    ) -> bool {
        let mut g = self.lock();
        let Inner {
            versions,
            programs,
            on_air,
            held_video,
            inputs,
            ..
        } = &mut *g;
        let number = base.number;
        // the program as on air: the reload's description, the current event's rating, the
        // audio tracks' modes on air
        let mut p = base.clone();
        let i = programs.iter().position(|q| q.number == number);
        if let Some(q) = i.and_then(|i| programs.get(i)) {
            p.rating = q.rating.clone();
        }
        // (the new entry is on air from here: the PMT, the MGT and CVCT, and every later
        // audio switch, say it)
        let entry_before = i
            .and_then(|i| on_air.get_mut(i))
            .map(|o| o.video_entry.replace(base.video.clone()));
        let p = match i.and_then(|i| on_air.get(i)) {
            Some(o) => o.apply(&p),
            None => p,
        };
        let saved = versions.clone();
        let also = inputs
            .as_ref()
            .and_then(|b| b.psip_tables(programs, on_air, versions));
        let sent = match (also, pmt_table(&p, versions)) {
            (Some((also, stamps)), Ok((t, _))) => {
                let ok = tx
                    .try_send(CarrierMsg::Tagged(
                        Box::new(CarrierMsg::PmtAt(program, Stream::Video, t, also)),
                        slot,
                    ))
                    .is_ok();
                if ok {
                    for (k, s) in stamps {
                        versions.put(k, s);
                    }
                }
                ok
            }
            (None, _) => {
                tracing::error!(
                    program = number.get(),
                    "PMT switch of the video: its MGT and CVCT cannot be built"
                );
                false
            }
            (_, Err(e)) => {
                tracing::error!(program = number.get(), "PMT switch of the video: {e}");
                false
            }
        };
        if sent {
            held_video.insert(number.get(), (base.video.clone(), true));
        } else {
            if let (Some(before), Some(o)) = (entry_before, i.and_then(|i| on_air.get_mut(i))) {
                o.video_entry = before;
            }
            *versions = saved;
        }
        sent
    }

    /// From the next access unit of program `program`'s video on, its PMT and its EIT events
    /// announce the caption services `captions` (A/65 §6.9.2; a new version of each table
    /// whose content changes, H.222.0 §2.4.4.9 and A/65 §6.3): the PMT is stamped and tied to
    /// that access unit (`CarrierMsg::PmtAt`), sent once every byte of the video before it
    /// has gone (`tb_mux::Mux::pmt_at`), with the MGT, CVCT and EITs of the same state, and
    /// every later build keeps it. A service no longer listed is kept in the EIT events that
    /// began before `unix` (seconds), when it stopped (`OnAir::captions_ended`). The caption
    /// feed (`crate::captions`) calls it before the first picture with a new service's bytes,
    /// and after the access units of the last picture with an old one's bytes have gone to
    /// the carrier. It takes the carrier's slot for itself; false, with nothing changed, when
    /// the slot is taken, the program is not on air in the tables (not announced yet), the
    /// table thread has not built, the tables cannot be built or the carrier's queue is full:
    /// the caller tries again with its next picture.
    pub fn switch_captions(
        &self,
        program: crate::ids::ProgramId,
        number: ProgramNumber,
        captions: Vec<tb_psip::descriptor::CaptionService>,
        unix: i64,
        tx: &SyncSender<CarrierMsg>,
    ) -> bool {
        let Some(slot) = self.reserve() else {
            return false;
        };
        let sent = self.switch_captions_in(program, number, captions, unix, slot, tx);
        if !sent {
            self.release(slot);
        }
        sent
    }

    fn switch_captions_in(
        &self,
        program: crate::ids::ProgramId,
        number: ProgramNumber,
        captions: Vec<tb_psip::descriptor::CaptionService>,
        unix: i64,
        slot: u64,
        tx: &SyncSender<CarrierMsg>,
    ) -> bool {
        let mut g = self.lock();
        let Inner {
            versions,
            programs,
            on_air,
            inputs,
            ..
        } = &mut *g;
        let Some(inputs) = inputs.as_ref() else {
            return false;
        };
        let Some(i) = programs.iter().position(|q| q.number == number) else {
            return false;
        };
        let (Some(base), Some(o)) = (programs.get(i), on_air.get_mut(i)) else {
            return false;
        };
        let before = o.clone();
        let now = tb_psip::gps::GpsSeconds::from_unix(unix, inputs.leap).unwrap_or(inputs.now);
        let old = o
            .captions
            .clone()
            .unwrap_or_else(|| base.video.captions.clone());
        for c in old {
            if !captions.contains(&c) {
                o.captions_ended.push((c, now));
            }
        }
        // (a day is longer than any event; a service sent again is listed as sent)
        o.captions_ended
            .retain(|(c, t)| !captions.contains(c) && now.0.saturating_sub(t.0) < 86_400);
        let excess = o.captions_ended.len().saturating_sub(32);
        o.captions_ended.drain(..excess);
        o.captions = Some(captions);
        let p = o.apply(base);
        let saved = versions.clone();
        let also = inputs.psip_tables_of(programs, on_air, versions, true);
        let sent = match (also, pmt_table(&p, versions)) {
            (Some((also, stamps)), Ok((t, _))) => {
                let ok = tx
                    .try_send(CarrierMsg::Tagged(
                        Box::new(CarrierMsg::PmtAt(program, Stream::Video, t, also)),
                        slot,
                    ))
                    .is_ok();
                if ok {
                    for (k, s) in stamps {
                        versions.put(k, s);
                    }
                }
                ok
            }
            (None, _) => {
                tracing::error!(
                    program = number.get(),
                    "PMT switch of the captions: its MGT, CVCT and EITs cannot be built"
                );
                false
            }
            (_, Err(e)) => {
                tracing::error!(program = number.get(), "PMT switch of the captions: {e}");
                false
            }
        };
        if !sent {
            on_air[i] = before;
            *versions = saved;
        }
        sent
    }

    /// Whether the program numbered `number` can switch its video entry to `video` now: the
    /// MGT and CVCT of that entry can be built ([`CarrierTables::switch_video`] needs them).
    /// A video hub asks this before it starts the new stream, and waits while it is false
    /// (before the table thread's first build, or while a build would fail); it never starts
    /// a new entry's stream without them.
    pub fn can_switch(&self, number: ProgramNumber, video: &Video, tag: Option<u64>) -> bool {
        let free = match tag {
            Some(t) => self.inflight.load(Ordering::Acquire) == t,
            None => !self.busy(),
        };
        if !free {
            return false;
        }
        let g = self.lock();
        let Some(inputs) = g.inputs.as_ref() else {
            return false;
        };
        let mut on = g.on_air.clone();
        if let Some(o) = g
            .programs
            .iter()
            .position(|p| p.number == number)
            .and_then(|i| on.get_mut(i))
        {
            o.video_entry = Some(video.clone());
        }
        inputs.psip_tables(&g.programs, &on, &g.versions).is_some()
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
        // (the audio tracks likewise: [`CarrierTables::hold_audio`])
        inner.held_audio.retain(|n, (a, done)| {
            !(*done
                && lineup
                    .programs()
                    .iter()
                    .any(|p| p.number.get() == *n && p.audio == *a))
        });
        for (o, p) in inner.on_air.iter_mut().zip(lineup.programs()) {
            o.video_entry = inner
                .held_video
                .get(&p.number.get())
                .map(|(v, _)| v.clone());
            o.audio_entries = inner
                .held_audio
                .get(&p.number.get())
                .map(|(a, _)| a.clone());
        }
    }

    /// Until its last step, the program numbered `number` keeps its audio tracks as on air
    /// (`audio`: the running plan's, unless a change is already held) in every table,
    /// whatever the lineup says: a reload changed them, and each track's change goes on air
    /// at its frame ([`CarrierTables::switch_track`]). The reload sets it before the table
    /// thread or the audio thread hear of the change.
    pub fn hold_audio(&self, number: ProgramNumber, audio: Vec<tb_psip::lineup::Audio>) {
        let mut g = self.lock();
        let on = match g.held_audio.get(&number.get()) {
            Some((a, _)) => a.clone(),
            None => audio,
        };
        g.held_audio.insert(number.get(), (on, false));
    }

    /// The audio tracks of the program at place `i` as on air: a held change's, else the
    /// table thread's lineup's.
    fn tracks_on_air(inner: &Inner, i: usize) -> Vec<tb_psip::lineup::Audio> {
        let Some(p) = inner.programs.get(i) else {
            return Vec::new();
        };
        match inner.held_audio.get(&p.number.get()) {
            Some((a, _)) => a.clone(),
            None => p.audio.clone(),
        }
    }

    /// One step of a reload's change of program `program`'s audio tracks (SPEC §13.4): its
    /// tracks become `after` (planned descriptors; `mode` is the descriptor on air of the
    /// track `step` starts, when its mode says more than its plan, an auto E-AC-3 track).
    /// The program's PMT as on air with them is stamped, with the MGT and CVCT of the same
    /// streams (the CVCT's service location lists every PID, A/65 §6.9.5; a parameterized
    /// service's component list its codecs), and handed to the mux tied to `step`'s frame:
    /// the first frame of a new or changed track's stream, or the end of a removed one's.
    /// `last`: the change is complete. False, with nothing changed, when the tables cannot
    /// be built (no table build yet, or an intermediate state the lineup's rules refuse:
    /// `tb_psip::build::pmt_table` checks them) or the carrier's queue is full; the caller
    /// tries again with its next frame.
    #[allow(clippy::too_many_arguments, reason = "one step: what, where and how")]
    pub fn switch_track(
        &self,
        program: crate::ids::ProgramId,
        number: ProgramNumber,
        step: TrackStep,
        after: Vec<tb_psip::lineup::Audio>,
        mode: Option<AudioCodec>,
        last: bool,
        (tag, tx): (Option<u64>, &SyncSender<CarrierMsg>),
    ) -> bool {
        let Some(slot) = self.slot(tag) else {
            return false;
        };
        let sent = self.switch_track_in(program, number, (step, after, mode, last), slot, tx);
        if !sent && tag.is_none() {
            self.release(slot);
        }
        sent
    }

    fn switch_track_in(
        &self,
        program: crate::ids::ProgramId,
        number: ProgramNumber,
        (step, after, mode, last): (
            TrackStep,
            Vec<tb_psip::lineup::Audio>,
            Option<AudioCodec>,
            bool,
        ),
        slot: u64,
        tx: &SyncSender<CarrierMsg>,
    ) -> bool {
        let mut g = self.lock();
        let Some(i) = g.programs.iter().position(|p| p.number == number) else {
            return false;
        };
        let before_tracks = Self::tracks_on_air(&g, i);
        let Inner {
            versions,
            programs,
            on_air,
            held_video,
            held_audio,
            inputs,
            ..
        } = &mut *g;
        let (Some(base), Some(o)) = (programs.get(i), on_air.get_mut(i)) else {
            return false;
        };
        let saved_air = o.clone();
        // the modes on air, by PID, into the new order; the stepped track's from `mode`
        let pid = step.pid();
        o.audio = after
            .iter()
            .map(|a| {
                if a.pid.pid() == pid {
                    mode.clone()
                } else {
                    before_tracks
                        .iter()
                        .position(|b| b.pid == a.pid)
                        .and_then(|k| saved_air.audio.get(k).cloned().flatten())
                }
            })
            .collect();
        o.audio_entries = Some(after.clone());
        let mut q = o.apply(base);
        if let Some((v, _)) = held_video.get(&number.get()) {
            q.video = v.clone();
        }
        let saved = versions.clone();
        let also = inputs
            .as_ref()
            .and_then(|b| b.psip_tables(programs, on_air, versions));
        let sent = match (also, pmt_table(&q, versions)) {
            (Some((also, stamps)), Ok((t, _))) => {
                let msg = match step {
                    TrackStep::Add(cfg) => CarrierMsg::AddAudio(program, cfg, t, also),
                    TrackStep::Change(pid) => {
                        CarrierMsg::PmtAt(program, Stream::Audio(pid), t, also)
                    }
                    TrackStep::Remove(pid) => CarrierMsg::EndAudio(program, pid, t, also),
                };
                let ok = tx.try_send(CarrierMsg::Tagged(Box::new(msg), slot)).is_ok();
                if ok {
                    for (k, s) in stamps {
                        versions.put(k, s);
                    }
                }
                ok
            }
            (None, _) => {
                tracing::error!(
                    program = number.get(),
                    "audio track step: the MGT and CVCT cannot be built"
                );
                false
            }
            (_, Err(e)) => {
                tracing::error!(program = number.get(), "audio track step: {e}");
                false
            }
        };
        if sent {
            held_audio.insert(number.get(), (after, last));
        } else {
            if let Some(o) = on_air.get_mut(i) {
                *o = saved_air;
            }
            *versions = saved;
        }
        sent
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
        let Some(i) = g.programs.iter().position(|p| p.number == number) else {
            return false;
        };
        let tracks = Self::tracks_on_air(&g, i);
        let Inner {
            versions,
            programs,
            on_air,
            held_video,
            ..
        } = &mut *g;
        let (Some(p), Some(o)) = (programs.get(i), on_air.get_mut(i)) else {
            return false;
        };
        let Some(k) = tracks.iter().position(|a| a.pid.pid() == track.pid) else {
            return false;
        };
        // (a track a reload added has no mode on air yet)
        if o.audio.len() < tracks.len() {
            o.audio.resize(tracks.len(), None);
        }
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
        Self::for_track(tables, plan, la, track, number)
    }

    /// [`TrackSwitch::new`] of a track whose planned descriptor is `la` (a reload's new
    /// track, not yet in the table thread's lineup).
    pub fn for_track(
        tables: Arc<CarrierTables>,
        plan: &AudioPlan,
        la: &AudioCodec,
        track: TrackId,
        number: ProgramNumber,
    ) -> Option<Self> {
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
        plant_with(audio, "format = \"480i\", max_kbps = 4000")
    }

    fn plant_with(audio: &str, video: &str) -> crate::config::Plant {
        let text = format!(
            "[[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n[[carrier.program]]\nnumber = 1\nid = \"s\"\nshort_name = \"S\"\nvirtual_channel = \"20.1\"\nsource_id = 1\nvideo = {{ {video} }}\naudio = [ {audio} ]\n"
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

    /// A carrier made anew (SPEC §13.4: taken off and added in one reload, a modulation
    /// change) starts with no program, and its programs are announced one by one as their
    /// first access units come. A change that goes with a stream (here the program's caption
    /// services, as when its input's captions start) between an announcement and the table
    /// thread's next build carries the MGT, the CVCT and the EITs of the programs on air: the
    /// announced program among them. SCTE 54 §7.8.1.1 (p.17) and A/65 §5.2 (p.23): the VCT
    /// describes every program of the PAT; A/65 §6.5 (p.40): every channel has its instance
    /// in every EIT. Production on nixark, 2026-12-09, a carrier made anew with two programs:
    /// `S3 VCT-COVERAGE ... program 2 of the PAT has no virtual channel`, then `S3
    /// EIT-INSTANCE ... EIT-7 has no instance for source_id 19`: the caption switch's CVCT
    /// was built from the table thread's last lineup, from before the announcements, and
    /// had no channel; it was on air until the next build, up to 10 s.
    #[test]
    fn a_switch_after_an_announcement_describes_the_program() {
        use tb_psip::descriptor::{CaptionKind, CaptionService};
        let p = plant("{ rate_kbps = 192 }");
        let c = &p.carriers[0];
        let empty = CarrierPlan {
            programs: Vec::new(),
            lineup: Carrier::new(c.lineup.tsid(), Vec::new()).unwrap(),
            ..c.clone()
        };
        let t = CarrierTables::new(&empty, Versions::new());
        let (id, number) = (c.programs[0].id, c.programs[0].psip.number);
        t.hold_add(
            number,
            OnAir {
                captions: Some(Vec::new()),
                ..OnAir::default()
            },
        );
        let (tx, rx) = std::sync::mpsc::sync_channel(16);
        let mut targets = vec![crate::tables::TableTarget {
            id: c.id,
            lineup: c.lineup.clone(),
            tx: tx.clone(),
            tables: t.clone(),
            services: c.programs.iter().map(|q| q.service.clone()).collect(),
        }];
        let unix = 1_800_000_000;
        let rebuild = |targets: &mut Vec<crate::tables::TableTarget>| {
            crate::tables::rebuild(
                targets, &p.guide, &p.ratings, p.leap, p.dst, unix, None, None,
            );
        };
        // the table thread's first build: the program held out
        rebuild(&mut targets);
        assert!(matches!(rx.try_recv(), Ok(CarrierMsg::Tables(..))));
        // its first access unit: announced
        let tag = t.reserve().unwrap();
        let cfg = crate::carrier::program_config(&c.programs[0], 30, false);
        assert!(t.announce(id, number, cfg, tag, &tx));
        assert!(matches!(
            rx.try_recv(),
            Ok(CarrierMsg::Tagged(m, _)) if matches!(*m, CarrierMsg::AddProgram(..))
        ));
        t.ack(tag);
        // its captions start before the table thread builds again
        let cc1 = CaptionService {
            lang: tb_psip::text::Lang::ENG,
            kind: CaptionKind::Line21 { field2: false },
            easy_reader: false,
            wide: true,
        };
        assert!(t.switch_captions(id, number, vec![cc1], unix, &tx));
        let also = match rx.try_recv() {
            Ok(CarrierMsg::Tagged(m, _)) => match *m {
                CarrierMsg::PmtAt(_, Stream::Video, _, also) => also,
                _ => panic!("not a PMT switch"),
            },
            _ => panic!("nothing sent"),
        };
        let cvct = also
            .iter()
            .find(|x| x.kind == tb_psip::build::TableKind::Cvct)
            .expect("the switch's CVCT");
        // (num_channels_in_section, after the long header and protocol_version)
        assert_eq!(cvct.sections[0].bytes()[9], 1, "the CVCT's channels");
        for eit in also
            .iter()
            .filter(|x| matches!(x.kind, tb_psip::build::TableKind::Eit(_)))
        {
            assert_eq!(eit.sections.len(), 1, "{:?}: its instances", eit.kind);
        }
        // and the table thread's next build agrees with what went on air
        let mut before = t.lock().versions.clone();
        rebuild(&mut targets);
        let mut after = t.lock().versions.clone();
        assert_eq!(
            before.export(),
            after.export(),
            "the next build steps no version"
        );
    }

    /// The slow-table path: a video entry's switch before the table thread has built anything
    /// (or while its build would fail) is refused whole, so the hub does not start the new
    /// stream; once a build has been made, the switch carries the MGT and CVCT of exactly its
    /// entry, each one version on, and the table thread's next build keeps those versions.
    #[test]
    fn a_video_switch_never_goes_without_its_tables() {
        let p = plant("{ rate_kbps = 192 }");
        let c = &p.carriers[0];
        let h264 = plant_with(
            "{ rate_kbps = 192 }",
            "format = \"480i\", max_kbps = 4000, codec = \"h264\"",
        );
        let new = h264.carriers[0].lineup.programs()[0].clone();
        assert_ne!(new.video, c.lineup.programs()[0].video);
        let t = CarrierTables::new(c, Versions::new());
        let id = c.programs[0].id;
        let (tx, rx) = std::sync::mpsc::sync_channel(4);
        t.hold_video(new.number, c.lineup.programs()[0].video.clone());
        // no build yet: refused, nothing sent, nothing changed
        assert!(!t.can_switch(new.number, &new.video, None));
        assert!(!t.switch_video(id, &new, None, &tx));
        assert!(rx.try_recv().is_err());
        assert_eq!(t.lock().on_air[0].video_entry, None);
        assert_eq!(t.lock().held_video.get(&1).map(|h| h.1), Some(false));
        // the table thread's build (of the new lineup, the old entry held)
        let build = |t: &CarrierTables, lineup: &Carrier| {
            let mut g = t.lock();
            CarrierTables::apply_holds(&mut g, lineup);
            g.programs = lineup.programs().to_vec();
            let Inner {
                versions, on_air, ..
            } = &mut *g;
            let now = tb_psip::gps::GpsSeconds(1_400_000_000);
            let set = tb_psip::build::build_on_air(
                lineup,
                on_air,
                &[],
                &p.guide,
                &[],
                now,
                p.leap,
                versions,
            )
            .unwrap();
            g.inputs = Some(BuildInputs {
                lineup: lineup.clone(),
                full: lineup.clone(),
                schedules: Vec::new(),
                guide: p.guide,
                ratings: Vec::new(),
                now,
                leap: p.leap,
            });
            set
        };
        let version = |tables: &[tb_psip::build::Table], kind: tb_psip::build::TableKind| {
            tables
                .iter()
                .find(|t| t.kind == kind)
                .map(|t| t.version.get())
        };
        let lineup = &h264.carriers[0].lineup;
        let first = build(&t, lineup);
        let cvct0 = version(&first.tables, tb_psip::build::TableKind::Cvct).unwrap();
        assert!(t.can_switch(new.number, &new.video, None));
        assert!(t.switch_video(id, &new, None, &tx));
        // (it holds the carrier's slot until the mux says it has taken effect)
        assert!(t.busy());
        let (msg, tag) = match rx.try_recv().unwrap() {
            CarrierMsg::Tagged(m, tag) => (*m, tag),
            _ => panic!("not tagged"),
        };
        assert!(!t.can_switch(new.number, &new.video, None));
        t.ack(tag);
        assert!(!t.busy());
        match msg {
            CarrierMsg::PmtAt(_, Stream::Video, pmt, also) => {
                assert_eq!(pmt.version.get(), 1);
                assert_eq!(
                    version(&also, tb_psip::build::TableKind::Cvct),
                    Some((cvct0 + 1) % 32)
                );
                assert!(version(&also, tb_psip::build::TableKind::Mgt).is_some());
                assert_eq!(also.len(), 2);
            }
            _ => panic!("not a video switch"),
        }
        // the next build describes the same entry with the same versions
        let next = build(&t, lineup);
        assert_eq!(
            version(&next.tables, tb_psip::build::TableKind::Cvct),
            Some((cvct0 + 1) % 32)
        );
        assert!(t.lock().held_video.is_empty());
    }
}
