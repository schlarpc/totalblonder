//! A carrier: its mux, the queue that feeds it, and the loop that keeps the pacer supplied
//! (SPEC §6.1). The mux core is pure (`tb-mux`); this is the thread around it.

use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::Duration;

use tb_mux::{
    AudioAu, AudioConfig, Mux, MuxConfig, Periods, ProgramConfig, SttConfig, VideoAu, WallClock,
};
use tb_psip::build::TableSet;
use tb_psip::gps::{DstRule, LeapSeconds};
use tb_ts::{Packet, Stc};

use crate::config::{CarrierPlan, OutputPlan};
use crate::ids::{CarrierId, ProgramId, TrackId};
use crate::metrics::{Counter, Gauge, Reading};
use crate::time::{Clock, HZ};

/// What reaches a carrier's mux. Programs and tracks are named by their ids (`crate::ids`).
pub enum CarrierMsg {
    /// A video access unit of program `.0`.
    Video(ProgramId, VideoAu),
    /// An audio frame of track `.0`.
    Audio(TrackId, AudioAu),
    /// A new table set, and the STT's daylight-saving rule (a reload may change it).
    Tables(TableSet, tb_psip::gps::DstRule),
    /// Program `.0`'s video delivery rate (transport bit/s), from the statmux.
    VideoRate(ProgramId, u64),
    /// Program `.0`'s video stream ends with what was sent before (the end of the run): no
    /// repeat follows it (`tb_mux::Mux::end_video`).
    VideoEnd(ProgramId),
    /// An access unit of program `.0` was lost on its way: the next one waits for a key frame
    /// (`tb_mux::Mux::video_lost`).
    VideoLost(ProgramId),
    /// Whether the mux keeps program `.0`'s video PID from running dry (production: always;
    /// an experiment may ask for the hole, GUIDE §13; `tb_mux::Mux::set_dry_guard`).
    DryGuard(ProgramId, bool),
    /// Each video stream change is logged at `info` (an experiment is on, GUIDE §13).
    SwitchLog(bool),
    /// From the next access unit of stream `.1` of program `.0` on, the program's PMT is
    /// `.2` (SPEC §7.8; `crate::on_air`), and the tables `.3` (the MGT and CVCT that describe
    /// a new video entry) go right after it (`tb_mux::Mux::pmt_at_with`).
    PmtAt(
        ProgramId,
        tb_mux::Stream,
        tb_psip::build::Table,
        Vec<tb_psip::build::Table>,
    ),
    /// A reload's new audio track `.1` on program `.0` (`tb_mux::Mux::add_audio`), whose
    /// PMT `.2` (with the MGT and CVCT `.3`) is tied to its first frame.
    AddAudio(
        ProgramId,
        tb_mux::AudioConfig,
        tb_psip::build::Table,
        Vec<tb_psip::build::Table>,
    ),
    /// A reload takes program `.0`'s audio track on PID `.1` off: its PMT `.2` (with the MGT
    /// and CVCT `.3`) goes after its last frame (`tb_mux::Mux::end_audio`).
    EndAudio(
        ProgramId,
        tb_ts::Pid,
        tb_psip::build::Table,
        Vec<tb_psip::build::Table>,
    ),
    /// A reload's new program `.0` (`.1`): its PAT `.2`, its PMT `.3` and the tables that
    /// change with it `.4` go with its first video access unit (`tb_mux::Mux::add_program`).
    AddProgram(
        ProgramId,
        tb_mux::ProgramConfig,
        tb_psip::build::Table,
        tb_psip::build::Table,
        Vec<tb_psip::build::Table>,
    ),
    /// A reload takes program `.0` off: once its last byte has gone, the PAT `.1` without it
    /// and the tables that change with it `.2` (`tb_mux::Mux::remove_program`).
    RemoveProgram(ProgramId, tb_psip::build::Table, Vec<tb_psip::build::Table>),
    /// Track `.0` has had its last frame (its program is being taken off,
    /// `tb_mux::Mux::audio_done`).
    AudioDone(TrackId),
    /// A change of the carrier's tables that holds its slot (`crate::on_air`): the mux says
    /// when it has taken effect, and the slot `.1` is given back then (or at once, if the mux
    /// refuses the change).
    Tagged(Box<CarrierMsg>, u64),
    /// A reload takes the carrier off (SPEC §13.4): once its programs have gone (each taken
    /// off as a reload takes a program off) and its tables have no change waiting, it sends
    /// [`CarrierState::TAIL`] more of its tables and ends ([`CarrierState::finished`]).
    End,
}

/// The mux configuration of a carrier.
pub fn mux_config(
    c: &CarrierPlan,
    o: &OutputPlan,
    stc0: u64,
    leap: LeapSeconds,
    dst: DstRule,
    statmux: bool,
) -> MuxConfig {
    MuxConfig {
        rate: c.rate,
        stc0: Stc(stc0),
        programs: c
            .programs
            .iter()
            .map(|p| program_config(p, o.pcr_interval_ms, statmux))
            .collect(),
        periods: Periods::default(),
        stt: Some(SttConfig { leap, dst }),
        queue_limit: 256,
        token_depth: 4,
    }
}

/// The mux configuration of program `p` (a PCR every `pcr_ms`; with the statmux it starts at
/// its floor).
pub fn program_config(p: &crate::config::ProgramPlan, pcr_ms: u64, statmux: bool) -> ProgramConfig {
    let ms = HZ / 1000;
    ProgramConfig {
        key: p.id.mux(),
        number: p.psip.number.get(),
        // The decoder model of the program's codec and format, D = vbv / max (SPEC
        // §8.2). With the statmux every program starts at its floor; the controller
        // raises them from the pool at start.
        video: p.mux_video(if statmux {
            p.ts_bps_for(p.min_bps, pcr_ms)
        } else {
            p.video_ts_bps(pcr_ms)
        }),
        audio: p
            .psip
            .audio
            .iter()
            // The main buffer of the track's codec (A/52 §A4.4, §G3.6.1).
            .map(|a| match a.codec {
                tb_psip::lineup::AudioCodec::Ac3(_) => AudioConfig::ac3(a.pid.pid()),
                tb_psip::lineup::AudioCodec::Eac3(_) => AudioConfig::eac3(a.pid.pid()),
            })
            .collect(),
        pcr_interval: pcr_ms * ms,
    }
}

/// A carrier's mux and its input queue.
pub struct CarrierState {
    /// The carrier's id.
    pub id: CarrierId,
    /// The mux.
    pub mux: Mux,
    /// The carrier's STC offset from process time.
    pub stc0: u64,
    rx: Receiver<CarrierMsg>,
    /// Access units the mux refused.
    pub refused: Counter,
    last_wall: Option<u64>,
    /// Each video stream change is logged at `info` (an experiment is on, GUIDE §13);
    /// otherwise at `debug`.
    pub switch_log: bool,
    /// The carrier's tables, told when a change holding its slot has taken effect.
    pub tables: Option<std::sync::Arc<crate::on_air::CarrierTables>>,
    /// A reload takes it off ([`CarrierMsg::End`]).
    ending: bool,
    /// Process time since which it has had no program and no table change waiting.
    empty_since: Option<u64>,
}

impl CarrierState {
    /// A carrier with its queue; the sender goes to the producers.
    pub fn new(id: CarrierId, mux: Mux, stc0: u64) -> (Self, SyncSender<CarrierMsg>) {
        let (tx, rx) = sync_channel(4096);
        (
            CarrierState {
                id,
                mux,
                stc0,
                rx,
                refused: Counter::default(),
                last_wall: None,
                switch_log: false,
                tables: None,
                ending: false,
                empty_since: None,
            },
            tx,
        )
    }

    /// How long a carrier taken off goes on once its programs have gone: its PAT without
    /// them, its MGT and CVCT (each at least every 150 ms, SPEC §7.6) go out a few times.
    pub const TAIL: u64 = HZ / 2;

    /// A carrier a reload took off ([`CarrierMsg::End`]) is done at process time `t`: it has
    /// no program, its tables have no change waiting (no program held to be added or taken
    /// off, no change in flight) and it has gone on for [`CarrierState::TAIL`] so. Its output
    /// then ends after what it has made.
    pub fn finished(&mut self, t: u64) -> bool {
        if !self.ending {
            return false;
        }
        let settled = self.tables.as_ref().is_none_or(|x| x.settled());
        if self.mux.programs().next().is_some() || !settled {
            self.empty_since = None;
            return false;
        }
        let since = *self.empty_since.get_or_insert(t);
        t >= since + Self::TAIL
    }

    /// Moves everything queued into the mux, and tells the tables which of their changes
    /// have taken effect.
    pub fn drain(&mut self) {
        while let Ok(m) = self.rx.try_recv() {
            self.take(m);
        }
        if let Some(t) = &self.tables {
            for tag in self.mux.take_done() {
                t.ack(tag);
            }
        }
    }

    fn take(&mut self, m: CarrierMsg) {
        {
            let r = match m {
                CarrierMsg::Tagged(inner, tag) => {
                    let key = match &*inner {
                        CarrierMsg::PmtAt(p, ..)
                        | CarrierMsg::AddAudio(p, ..)
                        | CarrierMsg::EndAudio(p, ..)
                        | CarrierMsg::AddProgram(p, ..)
                        | CarrierMsg::RemoveProgram(p, ..) => Some(p.mux()),
                        _ => None,
                    };
                    let before = self.refused.get();
                    self.take(*inner);
                    // (a change the mux refused takes no effect: its slot is free at once)
                    let tagged = self.refused.get() == before
                        && key.is_some_and(|k| self.mux.tag_last(k, tag));
                    if !tagged && let Some(t) = &self.tables {
                        t.release(tag);
                    }
                    return;
                }
                CarrierMsg::AddProgram(p, cfg, pat, pmt, also) => {
                    self.mux.add_program(cfg, pat, pmt, also).map_err(|e| {
                        tracing::error!(
                            carrier = self.id.get(),
                            program = p.get(),
                            "the mux refused a new program: {e}"
                        );
                        tb_mux::PushError::NoStream
                    })
                }
                CarrierMsg::RemoveProgram(p, pat, also) => {
                    self.mux.remove_program(p.mux(), pat, also)
                }
                CarrierMsg::AudioDone(t) => {
                    self.mux.audio_done(t.program.mux(), t.pid);
                    Ok(())
                }
                CarrierMsg::Video(p, au) => self.mux.push_video(p.mux(), au),
                CarrierMsg::Audio(t, au) => self.mux.push_audio(t.program.mux(), t.pid, au),
                CarrierMsg::Tables(t, dst) => {
                    self.mux.set_tables(&t);
                    self.mux.set_dst(dst);
                    Ok(())
                }
                CarrierMsg::VideoRate(p, bps) => {
                    self.mux.set_video_rate(p.mux(), bps);
                    Ok(())
                }
                CarrierMsg::PmtAt(p, s, t, also) => self.mux.pmt_at_with(p.mux(), s, t, also),
                CarrierMsg::AddAudio(p, cfg, t, also) => {
                    let pid = cfg.pid;
                    self.mux.add_audio(p.mux(), cfg).and_then(|()| {
                        self.mux
                            .pmt_at_with(p.mux(), tb_mux::Stream::Audio(pid), t, also)
                    })
                }
                CarrierMsg::EndAudio(p, pid, t, also) => self.mux.end_audio(p.mux(), pid, t, also),
                CarrierMsg::VideoLost(p) => {
                    self.mux.video_lost(p.mux());
                    Ok(())
                }
                CarrierMsg::DryGuard(p, on) => {
                    self.mux.set_dry_guard(p.mux(), on);
                    Ok(())
                }
                CarrierMsg::SwitchLog(on) => {
                    self.switch_log = on;
                    Ok(())
                }
                CarrierMsg::VideoEnd(p) => {
                    self.mux.end_video(p.mux());
                    Ok(())
                }
                CarrierMsg::End => {
                    self.ending = true;
                    Ok(())
                }
            };
            if let Err(e) = r {
                self.refused.inc();
                tracing::debug!(carrier = self.id.get(), "mux refused: {e}");
            }
        }
    }

    /// Refreshes the STC-to-UTC relation once a second of process time.
    pub fn wall(&mut self, t: u64, unix_nanos: i128) {
        if self.last_wall.is_none_or(|l| t >= l + HZ) {
            self.mux.set_wall_clock(WallClock {
                stc: self.stc0 + t,
                unix_nanos,
            });
            self.last_wall = Some(t);
        }
    }

    /// Produces every slot that starts before process time `t` (offline mode).
    pub fn produce_until(&mut self, t: u64, out: &mut dyn FnMut(&Packet)) {
        loop {
            let at = self.mux.clock().stc(self.mux.slot()).0 - self.stc0;
            if at >= t {
                break;
            }
            let (_, p) = self.mux.next_slot();
            out(&p);
        }
    }
}

/// Gauges a carrier publishes for the control API (SPEC §11.3), refreshed by its thread.
pub struct CarrierGauges {
    /// Slots produced.
    pub slots: Gauge,
    /// Null packets.
    pub nulls: Gauge,
    /// Slots skipped because the pacer went ahead.
    pub skipped: Gauge,
    /// Table packets.
    pub tables: Gauge,
    /// Table instances that overran their period.
    pub table_overruns: Gauge,
    /// Table instances the tables' share of the carrier had no room for.
    pub table_deferrals: Gauge,
    /// Datagrams the pacer sent as nulls because the mux was late.
    pub underruns: Gauge,
    /// Send errors.
    pub send_errors: Gauge,
    /// Datagrams the pacer never sent: it came to them after their send window had closed.
    pub skipped_datagrams: Gauge,
    /// Worst pacer lateness, µs.
    pub late_max_us: Gauge,
    /// Per program, by id ([`ProgramGauges`]).
    pub programs: Vec<(ProgramId, ProgramGauges)>,
    /// The pacer's counters.
    pub tx: Option<std::sync::Arc<tb_output::pacer::TxStats>>,
    /// Self-check findings by severity S1–S4 (SPEC §11.2).
    pub findings: [Gauge; 4],
    /// Where the self-check's findings are recorded for the watcher's alarm, which names
    /// them (`crate::selfcheck`).
    pub notes: Option<crate::selfcheck::Notes>,
    /// The start's time line ([`StartLine`]): a carrier of the start, or one a reload adds.
    pub start: Option<StartLine>,
    /// Where the programs' series are: a program a reload adds gets its own there, one it
    /// takes off loses them (SPEC §13.4).
    group: crate::control::SeriesGroup,
    /// The carrier.
    carrier: CarrierId,
}

impl CarrierGauges {
    /// [`CarrierGauges::register`] into `group` (a carrier a reload adds).
    pub fn register_in(group: &crate::control::SeriesGroup, c: &CarrierPlan) -> Self {
        let mut reg = crate::control::Registry::default();
        let mut g = Self::register(&mut reg, c);
        group.add(reg.series());
        g.group = group.clone();
        g
    }

    /// Retires every series of the carrier and of its programs (it has ended).
    pub fn retire(&mut self) {
        use crate::control::Value;
        let mut values: Vec<Value> = [
            &self.slots,
            &self.nulls,
            &self.skipped,
            &self.tables,
            &self.table_overruns,
            &self.table_deferrals,
            &self.underruns,
            &self.send_errors,
            &self.skipped_datagrams,
            &self.late_max_us,
        ]
        .into_iter()
        .chain(&self.findings)
        .chain(
            self.start
                .iter()
                .flat_map(|s| [&s.first_datagram, &s.first_picture]),
        )
        .map(|g| Value::Gauge(g.clone()))
        .collect();
        for (_, g) in self.programs.drain(..) {
            values.extend(Self::values(&g));
        }
        self.group.retire_values(&values);
    }
}

/// One program's series on its carrier.
pub struct ProgramGauges {
    /// Video AUs, video dropped, audio AUs, audio dropped, sent late, by how much (µs),
    /// model late, by how much (µs).
    counts: [Gauge; 8],
    /// The longest PCR interval, µs: nothing until two PCRs were sent.
    pcr_gap_max_us: Reading,
    /// The least DTS margin of the access units sent since the last update, µs: nothing
    /// until one was sent (then kept while none is).
    dts_margin_min_us: Reading,
    /// How far its video PID came from running dry, and the repeats the mux sent so that it
    /// did not (SPEC §6.6).
    dry: DryGauges,
}

impl CarrierGauges {
    /// One program's gauges, labeled with its program number, registered in `reg`.
    fn program(
        reg: &mut crate::control::Registry,
        carrier: CarrierId,
        number: u16,
    ) -> ProgramGauges {
        let pl = || {
            vec![
                ("carrier", carrier.to_string()),
                ("program", number.to_string()),
            ]
        };
        ProgramGauges {
            counts: [
                reg.gauge("video_access_units_total", pl()),
                reg.gauge("late_au_total", pl()),
                reg.gauge("audio_frames_total", pl()),
                reg.gauge("late_audio_frames_total", pl()),
                reg.gauge("video_sent_late_total", pl()),
                reg.gauge("video_sent_late_max_microseconds", pl()),
                reg.gauge("video_model_late_total", pl()),
                reg.gauge("video_model_late_max_microseconds", pl()),
            ],
            pcr_gap_max_us: reg.reading("pcr_interval_max_microseconds", pl()),
            dts_margin_min_us: reg.reading("video_dts_margin_min_microseconds", pl()),
            dry: DryGauges::register(reg, pl()),
        }
    }

    /// The values of a program's series (to retire them).
    fn values(g: &ProgramGauges) -> Vec<crate::control::Value> {
        use crate::control::Value;
        let d = &g.dry;
        g.counts
            .iter()
            .chain([&d.over, &d.refused, &d.resync_dropped, &d.end_codes_moved])
            .chain(d.repeats.iter())
            .chain(d.passed.1.iter().chain(d.encoded.1.iter()))
            .map(|x| Value::Gauge(x.clone()))
            .chain(
                [&g.pcr_gap_max_us, &g.dts_margin_min_us, &d.margin_us]
                    .into_iter()
                    .chain(d.passed.0.iter().chain(d.encoded.0.iter()))
                    .map(|x| Value::Reading(x.clone())),
            )
            .collect()
    }

    /// Follows the mux's programs: a new one's gauges are made, a gone one's retired.
    fn sync(&mut self, c: &CarrierState) {
        let keys: Vec<tb_mux::ProgramKey> = c.mux.programs().collect();
        let mut gone = Vec::new();
        self.programs.retain(|(id, g)| {
            let keep = keys.contains(&id.mux());
            if !keep {
                gone.extend(Self::values(g));
            }
            keep
        });
        if !gone.is_empty() {
            self.group.retire_values(&gone);
        }
        for k in keys {
            if self.programs.iter().any(|(id, _)| id.mux() == k) {
                continue;
            }
            let number = c.mux.program_number(k).unwrap_or(0);
            let mut reg = crate::control::Registry::default();
            let g = Self::program(&mut reg, self.carrier, number);
            self.group.add(reg.series());
            self.programs.push((ProgramId::new(k.0), g));
        }
    }
}

/// One program's gauges of the guarantee that its video PID never runs dry (SPEC §6.6,
/// §10.5).
pub struct DryGauges {
    /// The least margin since the last update: the largest DTS sent before a video PES less
    /// the slot of its first packet, µs (0: at or past the modulator's edge). Nothing until
    /// a PES started; then kept while none starts.
    margin_us: Reading,
    /// PES that started less than `tb_mux::VIDEO_DRY_MARGIN` before it.
    over: Gauge,
    /// Repeats by cause: missing, waiting, late, resync.
    repeats: [Gauge; 4],
    /// Repeats the stream's syntax did not allow.
    refused: Gauge,
    /// Access units dropped after repeats up to a key frame.
    resync_dropped: Gauge,
    /// End codes moved to the next sequence's start.
    end_codes_moved: Gauge,
    /// The distribution of the margin over the last minute ([`DryWindow`]), of a passed
    /// stream's PES and of the encoders'.
    window: DryWindow,
    passed: MarginGauges,
    encoded: MarginGauges,
}

/// One kind's margin over the window: its least and its first percentile, µs (nothing when
/// the window has no PES of the kind: an encoder's minute while its program passes is no
/// "zero margin"), and the PES counted.
type MarginGauges = ([Reading; 2], [Gauge; 1]);

/// The margins of a program's PES over the last minute (SPEC §6.6, §11.3), from the mux's
/// histograms ([`tb_mux::Mux::take_dry_histograms`]) kept in buckets of
/// [`DryWindow::BUCKET_UPDATES`] updates (5 s at the gauges' two a second): a passed stream's
/// and the encoders' apart, so an operator sees how close a passed channel runs to the
/// modulator's edge (its first percentile) and how close it came (its least).
#[derive(Default)]
pub struct DryWindow {
    /// Full buckets, oldest first; each the passed stream's and the encoders' histograms.
    buckets: std::collections::VecDeque<[tb_mux::DryHistogram; 2]>,
    /// The bucket being filled, and how many updates it holds.
    current: [tb_mux::DryHistogram; 2],
    updates: u32,
}

impl DryWindow {
    /// Updates per bucket: 5 s at two a second.
    pub const BUCKET_UPDATES: u32 = 10;
    /// Buckets kept: with the one being filled, about a minute.
    pub const BUCKETS: usize = 11;

    /// Adds one update's histograms (the passed stream's, the encoders').
    pub fn push(&mut self, h: (tb_mux::DryHistogram, tb_mux::DryHistogram)) {
        self.current[0].merge(&h.0);
        self.current[1].merge(&h.1);
        self.updates += 1;
        if self.updates >= Self::BUCKET_UPDATES {
            if self.buckets.len() >= Self::BUCKETS {
                self.buckets.pop_front();
            }
            self.buckets.push_back(std::mem::take(&mut self.current));
            self.updates = 0;
        }
    }

    /// The window's histogram of kind `k` (0: passed, 1: encoded).
    pub fn total(&self, k: usize) -> tb_mux::DryHistogram {
        let mut out = tb_mux::DryHistogram::new();
        for b in self.buckets.iter().chain(std::iter::once(&self.current)) {
            out.merge(&b[k]);
        }
        out
    }
}

impl DryGauges {
    fn register(reg: &mut crate::control::Registry, labels: Vec<(&'static str, String)>) -> Self {
        let with = |cause: &str| {
            let mut l = labels.clone();
            l.push(("cause", cause.to_string()));
            l
        };
        DryGauges {
            margin_us: reg.reading("video_buffer_dry_margin_microseconds", labels.clone()),
            over: reg.gauge("video_buffer_dry_over_total", labels.clone()),
            repeats: ["missing", "waiting", "late", "resync"]
                .map(|c| reg.gauge("video_repeats_total", with(c))),
            refused: reg.gauge("video_repeats_refused_total", labels.clone()),
            resync_dropped: reg.gauge("video_resync_dropped_total", labels.clone()),
            end_codes_moved: reg.gauge("video_end_codes_moved_total", labels.clone()),
            window: DryWindow::default(),
            passed: Self::kind(reg, &labels, "passed"),
            encoded: Self::kind(reg, &labels, "encoded"),
        }
    }

    fn kind(
        reg: &mut crate::control::Registry,
        labels: &[(&'static str, String)],
        stream: &str,
    ) -> MarginGauges {
        let mut l = labels.to_vec();
        l.push(("stream", stream.to_string()));
        (
            [
                reg.reading("video_dry_margin_least_microseconds", l.clone()),
                reg.reading("video_dry_margin_p1_microseconds", l.clone()),
            ],
            [reg.gauge("video_dry_pes", l)],
        )
    }

    fn update(&mut self, c: &mut CarrierState, id: ProgramId, number: u16) {
        if let Some(p) = c.mux.program_stats(id.mux()) {
            let r = p.repeats;
            for (g, n) in self
                .repeats
                .iter()
                .zip([r.missing, r.waiting, r.late, r.resync])
            {
                g.set(n);
            }
            if p.repeats_refused > self.refused.get() {
                tracing::warn!(
                    carrier = c.id.get(),
                    program = number,
                    refused = p.repeats_refused - self.refused.get(),
                    "video: a repeat was due and the stream's syntax allowed none: the PID ran dry"
                );
            }
            self.over.set(p.dry_over);
            self.refused.set(p.repeats_refused);
            self.resync_dropped.set(p.resync_dropped);
            self.end_codes_moved.set(p.end_codes_moved);
        }
        // (kept when no PES started since the last update)
        if let Some(d) = c.mux.take_dry(id.mux()) {
            self.margin_us.set((-d).max(0) as u64 / 27);
        }
        if let Some(h) = c.mux.take_dry_histograms(id.mux()) {
            self.window.push(h);
        }
        self.publish_window();
    }

    /// Sets the window's series from the window.
    fn publish_window(&self) {
        for (k, (m, n)) in [&self.passed, &self.encoded].into_iter().enumerate() {
            let h = self.window.total(k);
            // (no PES in the window: nothing measured, not a margin of 0)
            m[0].set_opt(h.worst().map(|w| (-w).max(0) as u64 / 27));
            m[1].set_opt(h.margin_quantile(0.01).map(|m| m / 27));
            n[0].set(h.count());
        }
    }
}

impl CarrierGauges {
    /// Registers a carrier's gauges, each program's labeled with its program number.
    pub fn register(reg: &mut crate::control::Registry, c: &CarrierPlan) -> Self {
        let id = c.id;
        let l = || vec![("carrier", id.to_string())];
        let programs = c
            .programs
            .iter()
            .map(|p| (p.id, Self::program(reg, id, p.psip.number.get())))
            .collect();
        CarrierGauges {
            group: reg.handle(),
            carrier: id,
            slots: reg.gauge("mux_slots_total", l()),
            nulls: reg.gauge("mux_null_packets_total", l()),
            skipped: reg.gauge("mux_underrun_slots_total", l()),
            tables: reg.gauge("mux_table_packets_total", l()),
            table_overruns: reg.gauge("mux_table_overruns_total", l()),
            table_deferrals: reg.gauge("mux_table_deferrals_total", l()),
            underruns: reg.gauge("null_datagrams_total", l()),
            send_errors: reg.gauge("send_errors_total", l()),
            skipped_datagrams: reg.gauge("skipped_datagrams_total", l()),
            late_max_us: reg.gauge("send_lateness_max_microseconds", l()),
            programs,
            tx: None,
            start: None,
            notes: None,
            findings: ["S1", "S2", "S3", "S4"].map(|sev| {
                reg.gauge(
                    "selfcheck_findings_total",
                    vec![("carrier", id.to_string()), ("severity", sev.into())],
                )
            }),
        }
    }

    /// Copies the current values in.
    pub fn update(&mut self, c: &mut CarrierState) {
        self.sync(c);
        if let Some(s) = &mut self.start {
            s.update(c);
        }
        use std::sync::atomic::Ordering::Relaxed;
        let s = c.mux.stats();
        self.slots.set(s.slots);
        self.nulls.set(s.null_packets);
        self.skipped.set(s.skipped);
        self.tables.set(s.table_packets);
        self.table_overruns.set(c.mux.table_overruns());
        self.table_deferrals.set(c.mux.table_deferrals());
        if let Some(tx) = &self.tx {
            self.underruns.set(tx.underruns.load(Relaxed));
            self.send_errors.set(tx.send_errors.load(Relaxed));
            self.skipped_datagrams.set(tx.skipped.load(Relaxed));
            self.late_max_us.set(tx.late_max_ns.load(Relaxed) / 1000);
        }
        for (id, pg) in &mut self.programs {
            let g = &pg.counts;
            let number = c.mux.program_number(id.mux()).unwrap_or(0);
            if let Some(p) = c.mux.program_stats(id.mux()) {
                g[0].set(p.video_aus);
                if p.video_dropped > g[1].get()
                    && let Some(l) = p.last_late
                {
                    // (a late picture costs the viewer up to a GOP: never silent)
                    tracing::warn!(
                        carrier = c.id.get(),
                        program = number,
                        dropped = p.video_dropped - g[1].get(),
                        bytes = l.bytes,
                        keyframe = l.keyframe,
                        dts_in_ms = l.dts_in as f64 / 27_000.0,
                        needs_ms = l.needs as f64 / 27_000.0,
                        rate_bps = l.rate_bps,
                        queued = l.queued,
                        "video access units dropped as late"
                    );
                }
                g[1].set(p.video_dropped);
                g[2].set(p.audio_aus);
                g[3].set(p.audio_dropped);
                pg.pcr_gap_max_us.set_opt(p.max_pcr_gap.map(|t| t / 27));
                g[4].set(p.video_sent_late);
                g[5].set(p.max_sent_late / 27);
                g[6].set(p.video_model_late);
                g[7].set(p.max_model_late / 27);
            }
            // (the least margin of the access units sent since the last update; kept when
            // none was sent)
            if let Some(m) = c.mux.take_dts_margin(id.mux()) {
                pg.dts_margin_min_us.set(m / 27);
            }
            pg.dry.update(c, *id, number);
        }
    }
}

/// A carrier's start, from the process's start (SPEC §5.6): when its first datagram and its
/// first picture (the first packet of its first video PES) went, by their slot times. Logged
/// once both are known, and exported as `start_first_datagram_milliseconds` and
/// `start_first_picture_milliseconds`.
pub struct StartLine {
    /// The process time 0 (the epoch), ms after the process started.
    epoch_ms: f64,
    first_datagram: Gauge,
    first_picture: Gauge,
    logged: bool,
}

impl StartLine {
    /// The start line of carrier `c` whose time base began `epoch_ms` after the process (a
    /// carrier a reload adds: the running time base's, so its times are from the process's
    /// start too).
    pub fn register(reg: &mut crate::control::Registry, c: &CarrierPlan, epoch_ms: f64) -> Self {
        let l = || vec![("carrier", c.id.to_string())];
        StartLine {
            epoch_ms,
            first_datagram: reg.gauge("start_first_datagram_milliseconds", l()),
            first_picture: reg.gauge("start_first_picture_milliseconds", l()),
            logged: false,
        }
    }

    fn update(&mut self, c: &CarrierState) {
        if self.logged {
            return;
        }
        let s = c.mux.stats();
        let at = |slot: u64| {
            let t = c.mux.clock().stc(slot).0.saturating_sub(c.stc0);
            self.epoch_ms + t as f64 / (HZ / 1000) as f64
        };
        let (Some(d), Some(p)) = (s.first_slot.map(at), s.first_video_slot.map(at)) else {
            return;
        };
        self.first_datagram.set(d.round() as u64);
        self.first_picture.set(p.round() as u64);
        self.logged = true;
        tracing::info!(
            carrier = c.id.get(),
            first_datagram_ms = (d * 10.0).round() / 10.0,
            first_picture_ms = (p * 10.0).round() / 10.0,
            "start: from the process's start to the carrier's first datagram and first picture"
        );
    }
}

/// The independent checker on a carrier's own output (SPEC §11.2): a different implementation
/// from the mux (`tb-ts-verify`), so one misreading cannot hide in both.
pub fn self_checker(
    rate: u64,
    tsid: u16,
    start: crate::runtime::StartTimes,
) -> tb_ts_verify::Checker {
    tb_ts_verify::Checker::new(tb_ts_verify::Options {
        rate: Some(rate as f64),
        tsid: Some(tsid),
        events_capacity: 256,
        // (a start's preamble of tables and PCR, SPEC §5.6: the streams begin after it)
        stream_start_s: start.stream_start_s(),
        ..tb_ts_verify::Options::default()
    })
}

/// The real-time loop of a carrier: keep the pacer's queue filled until the clock stops,
/// checking every packet on the way when `checker` is given, and showing it to the virtual
/// tuner's viewers of the carrier through `tap`.
#[allow(clippy::too_many_arguments, reason = "one mux thread's whole setup")]
pub fn run_realtime(
    mut c: CarrierState,
    mut feeder: tb_output::pacer::Feeder,
    clock: &dyn Clock,
    mut gauges: CarrierGauges,
    mut checker: Option<tb_ts_verify::Checker>,
    mut tap: Option<tb_output::tap::Port>,
    producers_stopped: &std::sync::atomic::AtomicBool,
    drained: &std::sync::atomic::AtomicBool,
) -> Option<CarrierState> {
    let mut last = 0u64;
    let mut logged_in_window = 0u32;
    let mut window = 0u64;
    while !clock.stopping() {
        // (read before the queue is drained: once it is set, everything the producers gave
        // is in the queue, and so in the mux after this drain)
        let stopped = producers_stopped.load(std::sync::atomic::Ordering::Relaxed);
        c.drain();
        let t = clock.now();
        // A carrier a reload took off: its last packets are queued; the pacer sends them,
        // then takes it out and closes its socket. Its series go.
        if c.finished(t) {
            gauges.update(&mut c);
            log_stats(&c);
            if let Some(s) = &gauges.tx {
                use std::sync::atomic::Ordering::Relaxed;
                tracing::info!(
                    carrier = c.id.get(),
                    sent = s.sent.load(Relaxed),
                    underruns = s.underruns.load(Relaxed),
                    stale = s.stale.load(Relaxed),
                    skipped = s.skipped.load(Relaxed),
                    send_errors = s.send_errors.load(Relaxed),
                    late_max_us = s.late_max_ns.load(Relaxed) / 1000,
                    "pacer of a carrier taken off"
                );
            }
            gauges.retire();
            drained.store(true, std::sync::atomic::Ordering::Relaxed);
            feeder.finish();
            tracing::info!(
                carrier = c.id.get(),
                "carrier taken off: its stream has ended"
            );
            return None;
        }
        c.wall(t, clock.unix_nanos_at(t));
        // The virtual tuner's viewers of this carrier (SPEC §13.6): taken in, let go, once a
        // pump; each packet is copied to them without waiting or allocating.
        let watched = tap.as_mut().is_some_and(tb_output::tap::Port::poll);
        match (checker.as_mut(), tap.as_mut().filter(|_| watched)) {
            (None, None) => feeder.pump(&mut c.mux),
            (mut k, mut v) => feeder.pump_tap(&mut c.mux, &mut |p| {
                if let Some(k) = k.as_mut() {
                    k.push(p);
                }
                if let Some(v) = v.as_mut() {
                    v.feed(p);
                }
            }),
        };
        if t >= last + HZ / 2 {
            gauges.update(&mut c);
            log_switches(&mut c, &|t| clock.unix_nanos_at(t));
            if let Some(k) = checker.as_mut() {
                let mut by = [0u64; 4];
                for (rule, n) in k.counts() {
                    by[rule.info().severity as usize] += n;
                }
                for (g, n) in gauges.findings.iter().zip(by) {
                    g.set(n);
                }
                // At most 20 lines a minute, so a broken stream cannot flood the log.
                if t >= window + 60 * HZ {
                    window = t;
                    logged_in_window = 0;
                }
                for f in k.drain_events() {
                    if let Some(n) = &gauges.notes {
                        n.record(c.id, &f, std::time::Instant::now());
                    }
                    if logged_in_window < 20 {
                        tracing::warn!(carrier = c.id.get(), "self-check: {}", f.line());
                        logged_in_window += 1;
                    }
                }
            }
            last = t;
        }
        // At a stop: once the producers have finished and everything queued has been sent,
        // the carrier's output ends there, with its streams' ends (its tables do not go on
        // alone while the other carriers finish: the PIDs its PMT names would lapse, TR 101
        // 290 items 1.6 and 2.5), and it says so.
        if stopped && c.mux.idle() {
            gauges.update(&mut c);
            if let Some(k) = checker.as_mut() {
                for f in k.drain_events() {
                    if let Some(n) = &gauges.notes {
                        n.record(c.id, &f, std::time::Instant::now());
                    }
                    tracing::warn!(carrier = c.id.get(), "self-check: {}", f.line());
                }
            }
            drained.store(true, std::sync::atomic::Ordering::Relaxed);
            feeder.finish();
            return Some(c);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    Some(c)
}

/// Logs each video stream change the mux completed (`tb_mux::SwitchReport`): one line with
/// what is needed to find it in a capture of the RF and to correlate it with what the
/// modulator or a receiver did. `wall` maps process time to Unix nanoseconds. Times on the
/// line: `*_wall_ms` Unix milliseconds of the slot a packet was scheduled in (the pacer sends
/// it then); PTS, DTS and the slot's STC (the PCR a packet there carries) in ms of the 27 MHz
/// STC; leads (DTS less the end of the access unit's last packet) in ms.
pub fn log_switches(c: &mut CarrierState, wall: &dyn Fn(u64) -> i128) {
    let reports = c.mux.take_switch_reports();
    let ms = |t: u64| t as f64 / 27_000.0;
    let lead = |a: &tb_mux::AuDelivery| (a.lead() as f64 / 27_000.0 * 10.0).round() / 10.0;
    let entry = |a: &tb_mux::AuDelivery| (a.entry_lead() as f64 / 27_000.0 * 10.0).round() / 10.0;
    for r in reports {
        let wall_ms = |stc: u64| wall(stc.saturating_sub(c.stc0)) as f64 / 1e6;
        let (old, new) = (r.old.last(), r.new.first());
        let leads =
            |v: &[tb_mux::AuDelivery]| format!("{:?}", v.iter().map(lead).collect::<Vec<_>>());
        let entries =
            |v: &[tb_mux::AuDelivery]| format!("{:?}", v.iter().map(entry).collect::<Vec<_>>());
        macro_rules! line {
            ($lvl:expr) => {
                tracing::event!(
                    $lvl,
                    carrier = c.id.get(),
                    program = r.number,
                    old_last_wall_ms = old.map(|a| wall_ms(a.last.0)),
                    new_first_wall_ms = new.map(|a| wall_ms(a.first.0)),
                    old_last_pts_ms = old.map(|a| ms(a.pts.0)),
                    old_last_dts_ms = old.map(|a| ms(a.dts.0)),
                    old_last_pcr_ms = old.map(|a| ms(a.last.0)),
                    new_first_pts_ms = new.map(|a| ms(a.pts.0)),
                    new_first_dts_ms = new.map(|a| ms(a.dts.0)),
                    new_first_pcr_ms = new.map(|a| ms(a.first.0)),
                    gap_dts_ms = match (old, new) {
                        (Some(o), Some(n)) => Some(ms(n.dts.0.saturating_sub(o.dts.0))),
                        _ => None,
                    },
                    gap_packets_ms = match (old, new) {
                        (Some(o), Some(n)) => Some(ms(n.first.0.saturating_sub(o.last.0))),
                        _ => None,
                    },
                    old_leads_ms = %leads(&r.old),
                    new_leads_ms = %leads(&r.new),
                    old_entry_leads_ms = %entries(&r.old),
                    new_entry_leads_ms = %entries(&r.new),
                    rate_before_bps = r.rate_bps.0,
                    rate_after_bps = r.rate_bps.1,
                    d_before_ms = ms(r.buffer_delay.0),
                    d_after_ms = ms(r.buffer_delay.1),
                    rx_before_bps = r.rx_bps.0,
                    rx_after_bps = r.rx_bps.1,
                    not_before_ms = r.not_before.map(|t| ms(t.0)),
                    "video switch on the carrier"
                )
            };
        }
        if c.switch_log {
            line!(tracing::Level::INFO);
        } else {
            line!(tracing::Level::DEBUG);
        }
    }
}

/// Logs a carrier's counters.
pub fn log_stats(c: &CarrierState) {
    let s = c.mux.stats();
    tracing::info!(
        carrier = c.id.get(),
        slots = s.slots,
        skipped = s.skipped,
        nulls = s.null_packets,
        tables = s.table_packets,
        table_overruns = c.mux.table_overruns(),
        table_deferrals = c.mux.table_deferrals(),
        refused = c.refused.get(),
        "carrier"
    );
    for k in c.mux.programs().collect::<Vec<_>>() {
        if let Some(p) = c.mux.program_stats(k) {
            tracing::info!(
                carrier = c.id.get(),
                program = c.mux.program_number(k).unwrap_or(0),
                video_aus = p.video_aus,
                video_dropped = p.video_dropped,
                audio_aus = p.audio_aus,
                audio_dropped = p.audio_dropped,
                pcr_only = p.pcr_only_packets,
                max_pcr_gap_ms = p.max_pcr_gap.map(|t| t as f64 / 27_000.0),
                min_dts_margin_ms = p.min_dts_margin.map(|m| m as f64 / 27_000.0),
                dry_max_ms = p.dry_max.map(|d| d as f64 / 27_000.0),
                dry_over = p.dry_over,
                repeats_missing = p.repeats.missing,
                repeats_waiting = p.repeats.waiting,
                repeats_late = p.repeats.late,
                repeats_resync = p.repeats.resync,
                repeats_refused = p.repeats_refused,
                resync_dropped = p.resync_dropped,
                end_codes_moved = p.end_codes_moved,
                "program"
            );
        }
    }
}

/// An audio frame for the queue (helper for producers).
pub fn audio_msg(track: TrackId, au: AudioAu) -> CarrierMsg {
    CarrierMsg::Audio(track, au)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The window keeps about a minute: a PES 5 ms from the edge is seen for that long, then
    /// forgotten; the passed stream's and the encoders' stay apart.
    #[test]
    fn the_dry_window_keeps_a_minute() {
        let ms = 27_000i64;
        let mut w = DryWindow::default();
        let mut close = tb_mux::DryHistogram::new();
        close.record(-5 * ms);
        let mut far = tb_mux::DryHistogram::new();
        far.record(-200 * ms);
        w.push((close, far.clone()));
        let per = DryWindow::BUCKET_UPDATES as usize;
        let updates = per * (DryWindow::BUCKETS + 1);
        for k in 1..updates {
            assert_eq!(w.total(0).worst(), Some(-5 * ms), "update {k}");
            assert_eq!(w.total(1).worst(), Some(-200 * ms));
            w.push((tb_mux::DryHistogram::new(), far.clone()));
        }
        assert_eq!(w.total(0).worst(), None);
        assert_eq!(w.total(1).count(), (updates - per) as u64);
    }

    /// A minute with no PES of a kind (an encoder while its program passes) exports no
    /// margin for it: no series, not a margin of 0. Its PES count is 0.
    #[test]
    fn an_empty_window_exports_no_margin() {
        let ms = 27_000i64;
        let mut reg = crate::control::Registry::default();
        let mut d = DryGauges::register(&mut reg, vec![("program", "1".to_owned())]);
        let line = |text: &str, name: &str, stream: &str| {
            text.lines()
                .find(|l| l.starts_with(&format!("{name}{{program=\"1\",stream=\"{stream}\"}}")))
                .map(str::to_owned)
        };
        // nothing yet: no margin series at all, the counts 0
        d.publish_window();
        let text = reg.prometheus();
        for s in ["passed", "encoded"] {
            assert_eq!(line(&text, "video_dry_margin_least_microseconds", s), None);
            assert_eq!(line(&text, "video_dry_margin_p1_microseconds", s), None);
            assert!(line(&text, "video_dry_pes", s).is_some_and(|l| l.ends_with(" 0")));
        }
        assert!(!text.contains("video_buffer_dry_margin_microseconds"));
        // a minute of passed PES only
        let mut passed = tb_mux::DryHistogram::new();
        passed.record(-80 * ms);
        d.window.push((passed, tb_mux::DryHistogram::new()));
        d.publish_window();
        let text = reg.prometheus();
        let least = line(&text, "video_dry_margin_least_microseconds", "passed");
        assert!(least.is_some_and(|l| l.ends_with(" 80000")), "{text}");
        assert!(line(&text, "video_dry_margin_p1_microseconds", "passed").is_some());
        assert_eq!(
            line(&text, "video_dry_margin_least_microseconds", "encoded"),
            None
        );
        assert_eq!(
            line(&text, "video_dry_margin_p1_microseconds", "encoded"),
            None
        );
        assert!(line(&text, "video_dry_pes", "encoded").is_some_and(|l| l.ends_with(" 0")));
        // the passed PES age out: the passed margin goes too
        let updates = DryWindow::BUCKET_UPDATES as usize * (DryWindow::BUCKETS + 1);
        for _ in 0..updates {
            d.window
                .push((tb_mux::DryHistogram::new(), tb_mux::DryHistogram::new()));
        }
        d.publish_window();
        let text = reg.prometheus();
        assert_eq!(
            line(&text, "video_dry_margin_least_microseconds", "passed"),
            None
        );
        assert!(!reg.json().contains("video_dry_margin_least"));
    }
}
