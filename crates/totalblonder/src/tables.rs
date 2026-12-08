//! The table builder: every carrier's PSI/PSIP rebuilt from its lineup on a fixed period and
//! sent to its mux, so the guide windows roll and content changes reach the air (SPEC §7).
//! Versions change only when content does (`tb_psip::version`). A carrier's versions and the
//! state of its streams on air are shared with the audio thread, which changes a PMT at a
//! frame (`crate::on_air`, SPEC §7.8): a build and its delivery happen under that lock.

use std::sync::mpsc::SyncSender;

use tb_psip::build::{GuideConfig, build_on_air};
use tb_psip::gps::{GpsSeconds, LeapSeconds};
use tb_psip::guide::Trimmed;
use tb_psip::lineup::Carrier;
use tb_psip::version::{Key, Stored, Versions};
use tb_ts::section::Version;

use crate::carrier::CarrierMsg;
use crate::time::{Clock, HZ};

/// One carrier's inputs to the builder.
pub struct TableTarget {
    /// The carrier.
    pub id: crate::ids::CarrierId,
    /// The lineup.
    pub lineup: Carrier,
    /// The mux queue.
    pub tx: SyncSender<CarrierMsg>,
    /// Versions (restored from persistence when available) and the streams on air.
    pub tables: std::sync::Arc<crate::on_air::CarrierTables>,
    /// The service id of each program, in lineup order (for the schedule file).
    pub services: Vec<String>,
}

/// What the server keeps across restarts, in one JSON file replaced atomically:
///
/// - `versions`: every carrier's table versions (SPEC §7.3: versions keep incrementing, so a
///   receiver never sees an old version number with new content);
/// - `source_ids`: the service each source_id was given to. A source_id keys the guide in
///   receivers (A/65 §6.3), so one that served another service is never given out again
///   ([`StateFile::claim_source_ids`]).
///
/// The file is `[state] file`, by default `$STATE_DIRECTORY/state.json` (the NixOS module's
/// unit has a state directory). Without one nothing is kept, and the server says so.
#[derive(Debug, Clone)]
pub struct StateFile {
    path: std::path::PathBuf,
}

/// The default name of the state file in the service's state directory.
pub const STATE_FILE_NAME: &str = "state.json";

/// Held while the state file is read, changed and written again: the table thread, the
/// start and the transform kernel's timing each change one member of it.
static STATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn state_lock() -> std::sync::MutexGuard<'static, ()> {
    STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

impl StateFile {
    /// The file at `path` (it need not exist yet).
    pub fn new(path: std::path::PathBuf) -> Self {
        StateFile { path }
    }

    /// The file's path.
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// The whole file: an empty object when there is none; a damaged one is reported and
    /// taken as empty (versions then start again; source ids are checked from scratch).
    fn read(&self) -> serde_json::Map<String, serde_json::Value> {
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return serde_json::Map::new();
        };
        match serde_json::from_str(&text) {
            Ok(serde_json::Value::Object(m)) => m,
            Ok(_) | Err(_) => {
                tracing::warn!(path = %self.path.display(), "state file unreadable: ignored");
                serde_json::Map::new()
            }
        }
    }

    fn write(&self, root: serde_json::Map<String, serde_json::Value>) -> std::io::Result<()> {
        let tmp = self.path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::Value::Object(root).to_string())?;
        std::fs::rename(&tmp, &self.path)
    }

    /// The member `key` of the file, if it has one.
    pub fn get(&self, key: &str) -> Option<serde_json::Value> {
        let _l = state_lock();
        self.read().remove(key)
    }

    /// Replaces the member `key` with what `f` makes of it (`None`: it has none); the other
    /// members are kept.
    pub fn update(
        &self,
        key: &str,
        f: impl FnOnce(Option<serde_json::Value>) -> serde_json::Value,
    ) -> std::io::Result<()> {
        let _l = state_lock();
        let mut root = self.read();
        let v = f(root.remove(key));
        root.insert(key.to_owned(), v);
        self.write(root)
    }

    /// The stored versions of the carrier with `tsid` (empty when there are none).
    pub fn load(&self, tsid: u16) -> Versions {
        let root = self.read();
        let entries = root
            .get("versions")
            .and_then(|v| v.get(tsid.to_string()))
            .and_then(|e| e.as_array())
            .cloned()
            .unwrap_or_default();
        Versions::import(entries.iter().filter_map(|e| {
            let a = e.as_array()?;
            let n = |i: usize| a.get(i).and_then(serde_json::Value::as_u64);
            let ext = a.get(2).and_then(serde_json::Value::as_i64)?;
            Some((
                Key {
                    pid: u16::try_from(n(0)?).ok()?,
                    table_id: u8::try_from(n(1)?).ok()?,
                    extension: u16::try_from(ext).ok(),
                },
                Stored {
                    version: Version::new(u8::try_from(n(3)?).ok()?),
                    digest: n(4)?,
                },
            ))
        }))
    }

    /// Writes the versions of the carriers in `all`; those of other carriers (one a reload
    /// took off, one not in this run) are kept, so a carrier that comes back goes on from its
    /// last versions (SPEC §7.3). The source ids are kept as they are.
    pub fn save(&self, all: &mut [(u16, &mut Versions)]) -> std::io::Result<()> {
        let _l = state_lock();
        let mut root = self.read();
        let mut versions = root
            .get("versions")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        for (tsid, v) in all.iter_mut() {
            let rows: Vec<serde_json::Value> = v
                .export()
                .into_iter()
                .map(|(k, s)| {
                    serde_json::json!([
                        k.pid,
                        k.table_id,
                        k.extension.map_or(-1, i64::from),
                        s.version.get(),
                        s.digest
                    ])
                })
                .collect();
            versions.insert(tsid.to_string(), serde_json::Value::Array(rows));
        }
        root.insert("versions".into(), serde_json::Value::Object(versions));
        self.write(root)
    }

    /// The source ids given out, each with the service it was given to (never given to
    /// another: [`StateFile::claim_source_ids`]).
    pub fn source_ids(&self) -> std::collections::BTreeMap<u16, String> {
        self.read()
            .get("source_ids")
            .and_then(|v| v.as_object())
            .map(|o| {
                o.iter()
                    .filter_map(|(k, v)| Some((k.parse().ok()?, v.as_str()?.to_owned())))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The source ids given out before that the plant would give to another service now:
    /// `(source_id, the service it had, the service that wants it)`.
    pub fn reused_source_ids(&self, plant: &[(u16, String)]) -> Vec<(u16, String, String)> {
        let root = self.read();
        let had = root.get("source_ids").and_then(|v| v.as_object());
        plant
            .iter()
            .filter_map(|(sid, svc)| {
                let before = had?.get(&sid.to_string())?.as_str()?;
                (before != svc).then(|| (*sid, before.to_owned(), svc.clone()))
            })
            .collect()
    }

    /// Records the plant's source ids, after checking that none of them served another service
    /// before (A/65 §6.3: receivers key the guide on it; the docs promise "never reused").
    /// Source ids no longer in the plant stay recorded: they are never given out again.
    pub fn claim_source_ids(&self, plant: &[(u16, String)]) -> Result<(), String> {
        if let Some((sid, before, now)) = self.reused_source_ids(plant).into_iter().next() {
            return Err(format!(
                "source_id {sid} was service {before:?}'s, and is now given to {now:?}: a \
                 source_id is never reused (receivers keep the guide by it). Give {now:?} a \
                 source_id that no service had, or give {before:?} back its own ({})",
                self.path.display()
            ));
        }
        let _l = state_lock();
        let mut root = self.read();
        let ids = root
            .entry("source_ids")
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        if let serde_json::Value::Object(m) = ids {
            for (sid, svc) in plant {
                m.insert(sid.to_string(), serde_json::Value::String(svc.clone()));
            }
        }
        self.write(root)
            .map_err(|e| format!("{}: {e}", self.path.display()))
    }
}

impl StateFile {
    /// Takes in everything the state file `from` holds, for a server that moves its state
    /// here (a reload of `[state] file`, SPEC §13.4): each of its members replaces this
    /// file's, key by key (the versions of each transport stream, each source id), and what
    /// only this file holds is kept. `Err`, with nothing written: a source id that this file
    /// gives to one service and `from` to another (the two were never the same plant's), or
    /// the file cannot be written. Without `from`, the file is only written as it is, which
    /// shows that it can be.
    pub fn adopt(&self, from: Option<&StateFile>) -> Result<(), String> {
        let _l = state_lock();
        let mut root = self.read();
        for (key, theirs) in from.map(StateFile::read).unwrap_or_default() {
            match (root.get_mut(&key), theirs) {
                (Some(serde_json::Value::Object(have)), serde_json::Value::Object(theirs)) => {
                    for (k, v) in theirs {
                        if key == "source_ids"
                            && let Some(mine) = have.get(&k)
                            && *mine != v
                        {
                            return Err(format!(
                                "{}: source_id {k} is {mine}'s there, and {v}'s in the state \
                                 this server runs with: a source_id is never reused (receivers \
                                 keep the guide by it). Name a state file of this plant, or one \
                                 that does not exist yet",
                                self.path.display()
                            ));
                        }
                        have.insert(k, v);
                    }
                }
                (_, theirs) => {
                    root.insert(key, theirs);
                }
            }
        }
        self.write(root)
            .map_err(|e| format!("{}: {e}", self.path.display()))
    }
}

/// The state file of a running server, as its users reach it: the table thread (versions),
/// the video hub's memory thread (what the decoders were measured to take), the kernel
/// timing, the reload (source ids). A reload moves it, turns it on or turns it off (`[state]
/// file`, SPEC §13.4, class *beside*), so each user asks for the file when it writes
/// ([`StateSlot::with`]) and none keeps a path.
///
/// A move loses nothing, in two steps. [`StateSlot::prepare`] writes the new file with
/// everything the old one holds (which shows the new one can be written; on an error
/// nothing has changed). The commit, under the slot's lock, takes the old file's content in
/// once more (what was saved between the steps) and then names the new file; the table
/// thread saves every version it holds to it at once. A writer holds the same lock while it
/// writes, so no write goes to the old file after the move.
#[derive(Debug, Clone, Default)]
pub struct StateSlot {
    file: std::sync::Arc<std::sync::Mutex<Option<StateFile>>>,
    /// Set by a move: the table thread saves every carrier's versions to the file of now.
    resave: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// A state file written for a move that is not made yet: removed again, if the move made
/// it, unless the move takes it.
struct Staged {
    file: Option<StateFile>,
    made: bool,
}

impl Drop for Staged {
    fn drop(&mut self) {
        if let Some(f) = self.file.take()
            && self.made
        {
            let _ = std::fs::remove_file(f.path());
        }
    }
}

impl StateSlot {
    /// The state file at `path` (`None`: nothing is kept).
    pub fn new(path: Option<std::path::PathBuf>) -> Self {
        StateSlot {
            file: std::sync::Arc::new(std::sync::Mutex::new(path.map(StateFile::new))),
            resave: std::sync::Arc::default(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<StateFile>> {
        self.file.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Runs `f` with the state file of now (`None`: there is none), which does not change
    /// while `f` runs: for a read or a write of the file.
    pub fn with<R>(&self, f: impl FnOnce(Option<&StateFile>) -> R) -> R {
        f(self.lock().as_ref())
    }

    /// The file's path now.
    pub fn path(&self) -> Option<std::path::PathBuf> {
        self.lock().as_ref().map(|f| f.path().to_owned())
    }

    /// Whether a move asked for every version to be saved; asking clears it.
    pub fn take_resave(&self) -> bool {
        self.resave
            .swap(false, std::sync::atomic::Ordering::Relaxed)
    }

    /// The first step of a move to `new` (`None`: the state is no longer kept) by a server
    /// whose services hold the source ids `ids`: the new file is checked as a start checks
    /// it (none of `ids` was another service's there), takes in the old file's content
    /// ([`StateFile::adopt`]) and records `ids`. `Err`: why not; the server goes on with the
    /// old file, and a file this step made is removed. The commit names the new file.
    pub fn prepare(
        &self,
        new: Option<std::path::PathBuf>,
        ids: &[(u16, String)],
    ) -> Result<crate::reload::beside::Commit, String> {
        let staged = match new {
            None => Staged {
                file: None,
                made: false,
            },
            Some(path) => {
                let made = !path.exists();
                let staged = Staged {
                    file: Some(StateFile::new(path)),
                    made,
                };
                if let Some(f) = &staged.file {
                    f.adopt(self.lock().as_ref())?;
                    f.claim_source_ids(ids)?;
                }
                staged
            }
        };
        let me = self.clone();
        let mut staged = staged;
        Ok(Box::new(move || {
            let mut now = me.lock();
            let new = staged.file.take();
            match (&*now, &new) {
                (old, Some(f)) => {
                    // (what the old file took between the two steps)
                    if let Err(e) = f.adopt(old.as_ref()) {
                        tracing::warn!("state file: the last of the old file's content: {e}");
                    }
                    tracing::info!(
                        file = %f.path().display(),
                        from = ?old.as_ref().map(|o| o.path().display().to_string()),
                        "state file: moved by a reload; the old file is left as it is"
                    );
                }
                (Some(old), None) => tracing::warn!(
                    file = %old.path().display(),
                    "state file: turned off by a reload: table versions and source ids are \
                     no longer kept across restarts"
                ),
                (None, None) => {}
            }
            *now = new;
            me.resave.store(true, std::sync::atomic::Ordering::Relaxed);
        }))
    }
}

/// Saves every carrier's versions to `f`.
fn save_versions(targets: &[TableTarget], f: &StateFile) -> std::io::Result<()> {
    let mut locked: Vec<_> = targets
        .iter()
        .map(|c| (c.lineup.tsid(), c.tables.lock()))
        .collect();
    let mut all: Vec<(u16, &mut Versions)> = locked
        .iter_mut()
        .map(|(t, g)| (*t, &mut g.versions))
        .collect();
    f.save(&mut all)
}

/// Reports what a build left out of the tables of carrier `tsid` (`tb_psip::build::Skipped`):
/// counted on the cycle's event, which is then a warning.
fn report_skipped(cycle: &tb_telemetry::Wide, tsid: u16, s: tb_psip::build::Skipped) {
    if !s.any() {
        return;
    }
    tracing::warn!(
        tsid,
        events = s.events,
        descriptions = s.descriptions,
        tables = s.tables,
        pmt_ratings = s.pmt_ratings,
        "tables: guide content that cannot be written was left out"
    );
    cycle
        .add("guide.events_skipped", u64::from(s.events))
        .add("guide.descriptions_skipped", u64::from(s.descriptions))
        .add("guide.tables_skipped", u64::from(s.tables))
        .add("guide.pmt_ratings_skipped", u64::from(s.pmt_ratings))
        .level(tracing::Level::WARN);
}

/// Where a reload leaves what the table thread builds from (SPEC §13.4): taken at the
/// thread's next second, and the tables rebuilt then.
pub type TablesMailbox = std::sync::Arc<std::sync::Mutex<Option<crate::reload::TablesChange>>>;

/// Carriers a reload adds, for the table thread (SPEC §13.4): taken before the mailbox's
/// change, each built from then on. A carrier whose mux has gone (its queue closed: one a
/// reload took off, ended) is dropped by the thread.
pub type TableJoins = std::sync::Arc<std::sync::Mutex<Vec<TableTarget>>>;

/// Makes the schedule file's reader for a path, the rating systems and whether the plant has
/// an HLS input (`None`: no schedule), with the HLS inputs' guide feeds and the plant's
/// services: at start, and when a reload changes any of them.
pub type MakeSchedule = Box<
    dyn Fn(
            Option<std::path::PathBuf>,
            &[tb_psip::rating::RatingSystem],
            bool,
        ) -> Option<crate::schedule::ScheduleFile>
        + Send,
>;

/// The table thread's settings besides the carriers ([`TableTarget`]).
pub struct TablesSetup {
    /// The guide's settings.
    pub guide: GuideConfig,
    /// The rating systems of our own.
    pub ratings: Vec<tb_psip::rating::RatingSystem>,
    /// The schedule file's path.
    pub schedule: Option<std::path::PathBuf>,
    /// Whether the plant has an HLS input (whose events the guide reads).
    pub hls: bool,
    /// GPS − UTC.
    pub leap: LeapSeconds,
    /// The STT's daylight-saving rule (`[guide] daylight_saving`), sent to each carrier with
    /// its tables (a reload changes it).
    pub dst: tb_psip::gps::DstRule,
    /// How often the tables are rebuilt, process ticks (at least a second).
    pub period: u64,
    /// Where the versions are kept (a reload moves it).
    pub file: StateSlot,
    /// The schedule's reader, made again when a reload changes its path or the ratings.
    pub make_schedule: MakeSchedule,
    /// A reload's changes, if the server takes reloads.
    pub reload: Option<TablesMailbox>,
    /// Carriers a reload adds, if the server takes reloads.
    pub joins: Option<TableJoins>,
    /// Where each rebuild's guide is published, for its readers (`GET /guide.xml`).
    pub published: Option<crate::guide::GuideSlot>,
}

/// Rebuilds every `period` of process time until the clock stops, saving versions to the
/// state file whenever one changed. Every 50 ms it looks for a reload's changes
/// ([`TablesSetup::reload`]): the lineups' names, the guide's settings, the ratings and the
/// schedule file are replaced and the tables rebuilt at once, so each table whose content
/// changed takes the next version (`tb_psip::version`: versions change only with content).
/// Without a reload the rebuilds are at the same times as ever.
pub fn run(mut targets: Vec<TableTarget>, setup: TablesSetup, clock: &dyn Clock) {
    let TablesSetup {
        mut guide,
        mut ratings,
        schedule: mut schedule_path,
        mut hls,
        leap,
        mut dst,
        period,
        file,
        make_schedule,
        reload,
        joins,
        published,
    } = setup;
    let mut schedule = make_schedule(schedule_path.clone(), &ratings, hls);
    let mut t = clock.now();
    let mut due = t;
    loop {
        // (carriers a reload added: before its change, which names them)
        let joined: Vec<TableTarget> = joins
            .as_ref()
            .map(|j| std::mem::take(&mut *j.lock().unwrap_or_else(|e| e.into_inner())))
            .unwrap_or_default();
        if !joined.is_empty() {
            for j in &joined {
                tracing::info!(carrier = j.id.get(), "tables: a carrier joins");
            }
            targets.extend(joined);
            due = t;
        }
        if let Some(c) = reload
            .as_ref()
            .and_then(|m| m.lock().unwrap_or_else(|e| e.into_inner()).take())
        {
            for target in targets.iter_mut() {
                if let Some((_, l)) = c.lineups.iter().find(|(id, _)| *id == target.id) {
                    target.lineup = l.clone();
                }
                if let Some((_, s)) = c.services.iter().find(|(x, _)| *x == target.id) {
                    target.services = s.clone();
                }
            }
            guide = c.guide;
            dst = c.dst;
            if c.schedule != schedule_path || c.ratings != ratings || c.hls != hls {
                schedule = make_schedule(c.schedule.clone(), &c.ratings, c.hls);
            }
            schedule_path = c.schedule;
            hls = c.hls;
            ratings = c.ratings;
            tracing::info!("tables: a reload's changes taken; rebuilt now");
            due = t;
        }
        // (a reload moved the state file: every version this thread holds goes to it now)
        if file.take_resave() {
            file.with(|f| {
                if let Some(f) = f
                    && let Err(e) = save_versions(&targets, f)
                {
                    tracing::warn!("saving table versions to the new state file: {e}");
                }
            });
        }
        if t >= due {
            let unix = clock.unix_nanos_at(t).div_euclid(1_000_000_000) as i64;
            // (the file does not change during the build and its save)
            let built = file.with(|f| {
                rebuild(
                    &mut targets,
                    &guide,
                    &ratings,
                    leap,
                    dst,
                    unix,
                    f,
                    schedule.as_mut(),
                )
            });
            if let (Some(slot), Some(g)) = (&published, built) {
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::sync::Arc::new(g));
            }
            due = t + period.max(HZ);
        }
        t = (t + HZ / 20).min(due);
        if !clock.sleep_until(t) {
            return;
        }
    }
}

/// One rebuild of every carrier's tables at Unix time `unix` (seconds), each set sent to its
/// carrier with the STT's daylight-saving rule `dst`, and the versions saved to `file` when
/// one changed.
#[allow(
    clippy::too_many_arguments,
    reason = "the table thread's state, passed as it is"
)]
pub fn rebuild(
    targets: &mut Vec<TableTarget>,
    guide: &GuideConfig,
    ratings: &[tb_psip::rating::RatingSystem],
    leap: LeapSeconds,
    dst: tb_psip::gps::DstRule,
    unix: i64,
    file: Option<&StateFile>,
    mut schedule: Option<&mut crate::schedule::ScheduleFile>,
) -> Option<crate::guide::Guide> {
    // One wide event per rebuild: what was read, built and handed over, and how long it took.
    let cycle = tb_telemetry::wide!("tables.cycle", carriers = targets.len());
    if let Some(s) = schedule.as_mut() {
        let ok = s.reload(leap);
        cycle
            .set("schedule.ok", ok)
            .set("schedule.services", s.services());
        if !ok {
            cycle.level(tracing::Level::WARN);
        }
    }
    let mut gone = Vec::new();
    // The guide of every carrier's channels, from what the sources give now: the one model
    // the EITs, the PMTs' ratings and the XMLTV document are made from (`crate::guide`).
    let model = GpsSeconds::from_unix(unix, leap).map(|now| {
        let schedule = schedule.as_deref();
        crate::guide::Guide::new(
            now,
            leap,
            guide,
            ratings,
            targets.iter().flat_map(|c| {
                let tsid = c.lineup.tsid();
                c.services
                    .iter()
                    .zip(c.lineup.programs())
                    .map(move |(id, p)| {
                        let programs = schedule.map(|s| s.programs(id)).unwrap_or_default();
                        (crate::guide::Channel::of(id, tsid, p), programs)
                    })
            }),
        )
    });
    if let Some(model) = &model {
        let now = model.now;
        if model.left_out > 0 {
            cycle.add("guide.programs_left_out", u64::from(model.left_out));
        }
        for c in targets.iter_mut() {
            let tsid = c.lineup.tsid();
            // The PMT carries the current event's rating (SCTE 54 §7.9.3.11).
            let programs: Vec<_> = c
                .lineup
                .programs()
                .iter()
                .zip(&c.services)
                .map(|(p, id)| {
                    let mut p = p.clone();
                    p.rating = model.current_rating(tsid, id, now);
                    p
                })
                .collect();
            let lineup =
                tb_psip::lineup::Carrier::new(tsid, programs).unwrap_or_else(|_| c.lineup.clone());
            let (schedules, trimmed) = model.eit_schedules(tsid);
            if trimmed != Trimmed::default() {
                cycle
                    .add("guide.events_trimmed", u64::from(trimmed.events))
                    .add(
                        "guide.descriptions_trimmed",
                        u64::from(trimmed.descriptions),
                    );
            }
            // Built and handed over under the lock, so a PMT switch of the audio thread is
            // either before this set in the queue, and in it, or after it (SPEC §7.8).
            let mut shared = c.tables.lock();
            // (the programs on air: a reload's new program is out until it is announced, one
            // it took off in until it is retired; the lineup itself when neither waits)
            let members = crate::on_air::CarrierTables::members(&shared, &lineup);
            let full = lineup;
            let lineup = if members.len() == full.programs().len()
                && members.iter().zip(full.programs()).all(|(a, b)| a == b)
            {
                full.clone()
            } else {
                match tb_psip::lineup::Carrier::new(full.tsid(), members) {
                    Ok(l) => l,
                    Err(e) => {
                        tracing::error!(tsid = full.tsid(), "tables: the programs on air: {e}");
                        cycle.add("failed", 1u64).level(tracing::Level::ERROR);
                        continue;
                    }
                }
            };
            crate::on_air::CarrierTables::realign(&mut shared, lineup.programs());
            // (a video entry a reload changed stays as on air until its frame; its switch
            // builds its MGT and CVCT from this build's inputs)
            crate::on_air::CarrierTables::apply_holds(&mut shared, &lineup);
            let crate::on_air::Inner {
                versions, on_air, ..
            } = &mut *shared;
            let built = build_on_air(
                &lineup, on_air, &schedules, guide, ratings, now, leap, versions,
            );
            if built.is_ok() {
                shared.inputs = Some(crate::on_air::BuildInputs {
                    lineup,
                    full,
                    schedules,
                    guide: *guide,
                    ratings: ratings.to_vec(),
                    now,
                    leap,
                });
            }
            match built {
                Ok(set) => {
                    report_skipped(&cycle, c.lineup.tsid(), set.skipped);
                    match c.tx.try_send(CarrierMsg::Tables(set, dst)) {
                        Ok(()) => {
                            cycle.add("delivered", 1u64);
                        }
                        Err(std::sync::mpsc::TrySendError::Full(_)) => {
                            tracing::warn!(
                                tsid = c.lineup.tsid(),
                                "table set not delivered: queue full"
                            );
                            cycle.add("queue_full", 1u64).level(tracing::Level::WARN);
                        }
                        // (a carrier a reload took off has ended: it is dropped below)
                        Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                            gone.push((c.id, c.tables.clone()));
                        }
                    }
                }
                Err(e) => {
                    tracing::error!(tsid = c.lineup.tsid(), "tables: {e}");
                    cycle.add("failed", 1u64).level(tracing::Level::ERROR);
                }
            }
        }
    }
    if !gone.is_empty() {
        for (id, _) in &gone {
            tracing::info!(carrier = id.get(), "tables: a carrier has ended");
        }
        // (that carrier, not its id: a carrier a reload made anew has the id of the one
        // that ended, and may be served for the first time by this very build)
        targets.retain(|c| {
            !gone
                .iter()
                .any(|(_, t)| std::sync::Arc::ptr_eq(t, &c.tables))
        });
    }
    if let Some(f) = file
        && targets.iter().any(|c| c.tables.lock().versions.dirty > 0)
    {
        cycle.set("versions_saved", true);
        if let Err(e) = save_versions(targets, f) {
            tracing::warn!("saving table versions: {e}");
            cycle.error(format!("saving table versions: {e}"));
        }
    }
    drop(cycle);
    model
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SPEC §13.4 ("A running carrier made anew"): a carrier taken off and one added with
    /// its id are two carriers to the table thread. When the build that first serves the
    /// new one is also the one that finds the old one's queue closed, only the old one is
    /// dropped: the new carrier keeps its tables (its programs are announced, its versions
    /// saved). In real time that is the usual order: the old stream ends between two
    /// builds, and the carrier added is what asks for the next.
    #[test]
    fn a_carrier_made_anew_keeps_its_table_target() {
        let plant = crate::config::load(crate::config::tests::EXAMPLE).unwrap();
        let c = &plant.carriers[0];
        let target = |tx| TableTarget {
            id: c.id,
            lineup: c.lineup.clone(),
            tx,
            tables: crate::on_air::CarrierTables::new(c, Versions::new()),
            services: c.programs.iter().map(|p| p.service.clone()).collect(),
        };
        let (old_tx, old_rx) = std::sync::mpsc::sync_channel(4);
        let (new_tx, new_rx) = std::sync::mpsc::sync_channel(4);
        drop(old_rx);
        let mut targets = vec![target(old_tx), target(new_tx)];
        let kept = targets[1].tables.clone();
        rebuild(
            &mut targets,
            &plant.guide,
            &plant.ratings,
            plant.leap,
            plant.dst,
            1_800_000_000,
            None,
            None,
        );
        assert_eq!(targets.len(), 1, "the carrier that ended is dropped, alone");
        assert!(std::sync::Arc::ptr_eq(&targets[0].tables, &kept));
        assert!(matches!(new_rx.try_recv(), Ok(CarrierMsg::Tables(..))));
    }

    /// One rebuild makes one guide: the carrier's EIT and the XMLTV document are made from
    /// it, and list the same program the sources gave.
    #[test]
    fn a_rebuild_returns_the_guide_its_tables_were_built_from() {
        let plant = crate::config::load(crate::config::tests::EXAMPLE).unwrap();
        let c = &plant.carriers[0];
        let (tx, rx) = std::sync::mpsc::sync_channel(4);
        let mut targets = vec![TableTarget {
            id: c.id,
            lineup: c.lineup.clone(),
            tx,
            tables: crate::on_air::CarrierTables::new(c, Versions::new()),
            services: c.programs.iter().map(|p| p.service.clone()).collect(),
        }];
        let unix = 1_800_000_000;
        let service = c.programs[0].service.clone();
        let feeds = crate::schedule::Feeds::default();
        let program = crate::schedule::entry(
            crate::guide::Draft {
                start_unix: unix - 60,
                seconds: 1800,
                title: "Fed & shown",
                categories: vec!["Soccer"],
                ..Default::default()
            },
            Some("TV-PG"),
            plant.leap,
        )
        .unwrap();
        feeds.lock().unwrap().insert(service.clone(), vec![program]);
        let mut schedule = crate::schedule::ScheduleFile::feeds_only(feeds);
        let g = rebuild(
            &mut targets,
            &plant.guide,
            &plant.ratings,
            plant.leap,
            plant.dst,
            unix,
            None,
            Some(&mut schedule),
        )
        .unwrap();
        assert!(matches!(rx.try_recv(), Ok(CarrierMsg::Tables(..))));
        let tsid = c.lineup.tsid();
        let (s, _) = g.eit_schedules(tsid);
        assert_eq!(s[0].events()[0].title.as_str(), "Fed & shown");
        // the genre descriptor (A/65 §6.9.13): the basic Sports, then Soccer
        assert!(s[0].events()[0].descriptors.iter().any(|d| matches!(
            d,
            tb_psip::descriptor::Descriptor::Genre(g)
                if g.genres().iter().map(|x| x.code()).collect::<Vec<_>>() == [0x25, 0xA9]
        )));
        assert!(g.current_rating(tsid, &service, g.now).is_some());
        let doc = crate::xmltv::document(&g);
        assert!(
            doc.contains("<title lang=\"en\">Fed &amp; shown</title>"),
            "{doc}"
        );
        assert!(doc.contains("<value>TV-PG</value>"), "{doc}");
    }

    #[test]
    fn versions_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let f = StateFile::new(dir.path().join("state.json"));
        let mut v = Versions::new();
        let k = Key {
            pid: 0x1FFB,
            table_id: 0xC9,
            extension: Some(0x101),
        };
        let build = |c: u8| {
            move |ver: Version| {
                let h = tb_ts::section::Long {
                    table_id: tb_ts::section::TableId::CVCT,
                    extension: 0x101,
                    version: ver,
                    current: true,
                    number: 0,
                    last: 0,
                };
                Ok(vec![tb_ts::section::Section::long(
                    tb_ts::section::Kind::Private1024,
                    h,
                    &[c],
                )?])
            }
        };
        v.stamp(k, build(1)).unwrap();
        v.stamp(k, build(2)).unwrap();
        f.save(&mut [(0x101, &mut v)]).unwrap();
        let mut w = f.load(0x101);
        assert_eq!(w.stamp(k, build(2)).unwrap().0.get(), 1);
        assert_eq!(w.stamp(k, build(3)).unwrap().0.get(), 2);
        assert!(f.load(0x999).export().is_empty());
    }

    /// SPEC §13.4, class *beside*: the state file moves with nothing lost. The new file
    /// takes the old one's versions and source ids and keeps what only it held; a save
    /// between the two steps is carried by the commit; after it the slot names the new file
    /// and asks for every version to be saved. A new file that gives a source id to another
    /// service is refused with nothing changed, and a file made for a move that is not
    /// committed is removed.
    #[test]
    fn the_state_file_moves_with_nothing_lost() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.json"), dir.path().join("b.json"));
        let ids = vec![(1u16, "news".to_owned())];
        let old = StateFile::new(a.clone());
        old.claim_source_ids(&[(1, "news".into()), (7, "gone".into())])
            .unwrap();
        old.update(
            "versions",
            |_| serde_json::json!({"257": [[1, 2, 3, 4, 5]]}),
        )
        .unwrap();
        old.update("kernels", |_| serde_json::json!({"x": 1}))
            .unwrap();
        // the new file exists, with another carrier's versions and a source id of its own
        let new = StateFile::new(b.clone());
        new.claim_source_ids(&[(9, "other".into())]).unwrap();
        new.update(
            "versions",
            |_| serde_json::json!({"999": [[9, 9, 9, 9, 9]]}),
        )
        .unwrap();
        let slot = StateSlot::new(Some(a.clone()));
        let commit = slot.prepare(Some(b.clone()), &ids).unwrap();
        assert_eq!(slot.path(), Some(a.clone()), "not moved before the commit");
        // (a save to the old file between the steps)
        old.update(
            "versions",
            |_| serde_json::json!({"257": [[1, 2, 3, 5, 6]]}),
        )
        .unwrap();
        commit();
        assert_eq!(slot.path(), Some(b.clone()));
        assert!(slot.take_resave() && !slot.take_resave());
        let got = new.get("versions").unwrap();
        assert_eq!(got["257"], serde_json::json!([[1, 2, 3, 5, 6]]));
        assert_eq!(got["999"], serde_json::json!([[9, 9, 9, 9, 9]]));
        let sids = new.get("source_ids").unwrap();
        assert_eq!(
            (&sids["1"], &sids["7"], &sids["9"]),
            (
                &serde_json::json!("news"),
                &serde_json::json!("gone"),
                &serde_json::json!("other")
            )
        );
        assert_eq!(new.get("kernels"), Some(serde_json::json!({"x": 1})));
        assert!(a.exists(), "the old file is left");

        // a file that gives one of the running ids to another service: refused, untouched
        let c = dir.path().join("c.json");
        let other = StateFile::new(c.clone());
        other.claim_source_ids(&[(1, "sports".into())]).unwrap();
        let before = std::fs::read_to_string(&c).unwrap();
        let e = slot.prepare(Some(c.clone()), &ids).err().unwrap();
        assert!(e.contains("source_id 1"), "{e}");
        assert_eq!(std::fs::read_to_string(&c).unwrap(), before);
        // one that gives a source id no longer in the plant to another service: refused too
        std::fs::write(&c, r#"{"source_ids":{"7":"sports"}}"#).unwrap();
        let e = slot.prepare(Some(c.clone()), &ids).err().unwrap();
        assert!(e.contains("source_id 7"), "{e}");
        assert_eq!(slot.path(), Some(b.clone()));
        // a directory that cannot be written: refused
        let e = slot.prepare(Some(dir.path().join("none/d.json")), &ids);
        assert!(e.is_err());
        // made and not committed: the file is removed; one that was there is left
        let d = dir.path().join("d.json");
        drop(slot.prepare(Some(d.clone()), &ids).unwrap());
        assert!(!d.exists());
        drop(slot.prepare(Some(a.clone()), &ids).unwrap());
        assert!(a.exists());
        // off, and on again where nothing was kept
        slot.prepare(None, &ids).unwrap()();
        assert_eq!(slot.path(), None);
        slot.prepare(Some(d.clone()), &ids).unwrap()();
        assert_eq!(slot.path(), Some(d.clone()));
        assert_eq!(
            StateFile::new(d).get("source_ids"),
            Some(serde_json::json!({"1": "news"}))
        );
    }

    /// A source_id once given to a service is never given to another (it was not recorded
    /// anywhere). Its own service may keep it, and the versions are kept beside it.
    #[test]
    fn a_source_id_is_never_reused() {
        let dir = tempfile::tempdir().unwrap();
        let f = StateFile::new(dir.path().join("state.json"));
        let plant = |v: &[(u16, &str)]| -> Vec<(u16, String)> {
            v.iter().map(|(s, n)| (*s, (*n).to_owned())).collect()
        };
        f.claim_source_ids(&plant(&[(1, "wall"), (2, "bars")]))
            .unwrap();
        let mut v = Versions::new();
        f.save(&mut [(0x101, &mut v)]).unwrap();
        // bars goes away; news takes its source_id: refused, naming both
        let e = f
            .claim_source_ids(&plant(&[(1, "wall"), (2, "news")]))
            .unwrap_err();
        assert!(e.contains("\"bars\"") && e.contains("\"news\""), "{e}");
        // news with a new one is fine, and bars's stays reserved
        f.claim_source_ids(&plant(&[(1, "wall"), (3, "news")]))
            .unwrap();
        assert_eq!(
            f.reused_source_ids(&plant(&[(2, "other")])),
            vec![(2, "bars".to_owned(), "other".to_owned())]
        );
        // saving versions keeps the source ids
        f.save(&mut [(0x101, &mut v)]).unwrap();
        assert!(!f.reused_source_ids(&plant(&[(2, "x")])).is_empty());
    }
}
