//! The multiplexer of one carrier (SPEC §6).
//!
//! Each call to [`Mux::next_slot`] fills the next slot with the first of these that has something to
//! send (SPEC §6.3), a later class never delaying an earlier one and each class bounded by its
//! own model so it cannot starve the classes below:
//!
//! 1. **PCR due** for a program (`pcr_interval` after its last): on that program's next
//!    video packet if one may go now, else on an adaptation-only packet of the video PID;
//! 2. **tables**, from the carousel ([`crate::carousel`]);
//! 3. **audio**: a frame may start `lead` before its PTS, if its transport buffer (512 bytes at
//!    2 Mbit/s) and the main buffer (AC-3 2,592 bytes, A/53-5 §5.7; E-AC-3 12,896 bytes, A/52
//!    §G3.6.1) admit it; earliest PTS first;
//! 4. **video**: an access unit may start at `DTS − D` (never earlier: that is the encoder's
//!    buffer contract, `tb_m2v_rate::vbv`), delivered through a
//!    token bucket at the program's delivery rate (which keeps its credit while the program
//!    waits for a slot: [`crate::bucket::Tokens`]) and admitted by its transport buffer and,
//!    when configured, its multiplexing buffer MBn; earliest DTS first;
//! 5. **null**.
//!
//! An access unit that can no longer be delivered by its decoding time is dropped, and with it
//! every picture up to the next key frame (SPEC §6.6). Late audio frames are dropped alone.
//!
//! **PMT switches** (SPEC §7.8). [`Mux::pmt_at`] ties a program's new PMT to the next access
//! unit pushed on one of its streams: "from this access unit on, the program's PMT is this
//! one". When that access unit reaches the head of its queue with the access unit before it
//! sent whole, the mux sends the PMT at once ([`Carousel::switch`]) and holds the access unit
//! until the PMT is valid, that is until its last byte has left Bsys (H.222.0 §2.4.4, p.46).
//! So every byte of the stream before the access unit arrives under the old PMT and every
//! byte from it on under the new one. Changes of a program's PMT take effect in the order they
//! were given: a table set's PMT given after a switch waits for it.

use std::collections::VecDeque;

use tb_psip::build::{Table, TableKind, TableSet};
use tb_ts::packet::{Adaptation, MAX_PAYLOAD};
use tb_ts::pes::{self, Cursor, StreamId, VideoStreamNumber};
use tb_ts::{Cc, Packet, Pid, STC_HZ, Stc};

use crate::bucket::{Leaky, Tokens};
use crate::carousel::{Carousel, Periods, SttConfig, TableStat, WallClock};
use crate::clock::{SlotClock, TsRate};
use crate::tstd::{AC3_BUFFER_BYTES, EAC3_BUFFER_BYTES, Multiplex, VideoCodec, VideoTstd};

const MS: u64 = STC_HZ / 1000;

/// A program's video stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoConfig {
    /// The PID (also the PCR PID).
    pub pid: Pid,
    /// The transport buffer's drain rate Rx, bit/s: 1.2 × Rmax of the profile and level for
    /// MPEG-2 (96 Mbit/s at MP@HL, 18 Mbit/s at MP@ML; Rec. §2.4.2.3), 1.2 × the CPB rate for
    /// H.264 (Rec. §2.14.3.1). [`VideoTstd`] computes it.
    pub rx_bps: u64,
    /// Delivery rate at transport level, bit/s: the token bucket's rate. Must cover the
    /// encoder's rate plus packetization ([`ts_rate_for`]).
    pub rate_bps: u64,
    /// The encoder's buffer delay D, ticks: an access unit enters the decoder's buffer no
    /// earlier than `DTS − D`. At most [`VideoCodec::max_buffer_delay`] (1 s for MPEG-2, 10 s
    /// for H.264).
    pub buffer_delay: u64,
    /// Set `elementary_stream_priority_indicator` at key frames, on the packet that carries the
    /// key picture's first slice: H.222.0 allows the flag only on packets with bytes of an
    /// intra-coded slice (Rec. §2.4.3.5, p.26), and SCTE 128-2 §6.4.2.1 (p.11) asks for it
    /// there for H.264, which is the first packet or the one after it when the access unit's
    /// leading NAL units are short enough.
    pub es_priority_on_key: bool,
    /// The codec: decides where `elementary_stream_priority_indicator` goes and the longest
    /// buffer delay.
    pub codec: VideoCodec,
    /// The multiplexing buffer MBn, when the mux is to keep it from overflowing (Rec.
    /// §2.4.2.3; §2.14.3.1): a video packet's payload waits until it fits. `None`: not
    /// modeled (the configuration of the MPEG-2 programs before this was added).
    pub mb: Option<Multiplex>,
}

impl VideoConfig {
    /// The video stream on `pid` with the decoder model `tstd` (Rx, MBn, codec), delivered at
    /// `rate_bps` from `DTS − buffer_delay`. `elementary_stream_priority_indicator` is set at
    /// key frames for H.264 (SCTE 128-2 §6.4.2.1) and not for MPEG-2.
    pub fn new(pid: Pid, tstd: &VideoTstd, rate_bps: u64, buffer_delay: u64) -> Self {
        VideoConfig {
            pid,
            rx_bps: tstd.rx_bps,
            rate_bps,
            buffer_delay,
            es_priority_on_key: tstd.codec == VideoCodec::H264,
            codec: tstd.codec,
            mb: Some(tstd.mb),
        }
    }
}

/// One audio stream of a program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioConfig {
    /// The PID.
    pub pid: Pid,
    /// How long before its PTS a frame may start, ticks (SPEC §6.3: 40 ms).
    pub lead: u64,
    /// The decoder's main buffer, bytes: 2,592 for AC-3 (A/53-5 §5.7; A/52 Annex A §A4.4),
    /// 12,896 for E-AC-3 (A/52 Annex G §G3.6.1).
    pub buffer_bytes: u64,
}

impl AudioConfig {
    /// AC-3 on `pid` with SPEC's defaults.
    pub fn ac3(pid: Pid) -> Self {
        AudioConfig {
            pid,
            lead: 40 * MS,
            buffer_bytes: AC3_BUFFER_BYTES,
        }
    }

    /// E-AC-3 on `pid` with SPEC's defaults. Its PES rules are AC-3's: stream_id 0xBD
    /// (A/53-3 §5.5.2; A/52 §G3.2), and each PES holds whole access units of 1,536 samples,
    /// the first syncframe independent substream 0 (A/52 §G3.3). The caller gives one access
    /// unit per [`AudioAu`]: with six blocks per syncframe (A/53-6 §5.1) and one independent
    /// substream (A/53-6 §7.1.5) that is one syncframe; for 7.1 it is the syncframe of
    /// independent substream 0 followed by that of its dependent substream (A/53-6 §10.3), and
    /// the mux puts both in one PES. The buffer is the same: BSdec is an access unit at the
    /// 3,024 kbit/s limit of all substreams together (A/52 §G3.6.1).
    pub fn eac3(pid: Pid) -> Self {
        AudioConfig {
            pid,
            lead: 40 * MS,
            buffer_bytes: EAC3_BUFFER_BYTES,
        }
    }
}

/// One program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramConfig {
    /// Its program number (to find its PMT in table sets).
    pub number: u16,
    /// Video.
    pub video: VideoConfig,
    /// Audio streams.
    pub audio: Vec<AudioConfig>,
    /// PCR interval, ticks (SPEC §6.3: 30 ms; at most 100 ms).
    pub pcr_interval: u64,
}

/// The mux of one carrier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MuxConfig {
    /// The constant output rate.
    pub rate: TsRate,
    /// STC of slot 0.
    pub stc0: Stc,
    /// Programs.
    pub programs: Vec<ProgramConfig>,
    /// Table periods.
    pub periods: Periods,
    /// STT settings; `None` sends no STT.
    pub stt: Option<SttConfig>,
    /// Access units held per stream before pushes are refused.
    pub queue_limit: usize,
    /// Depth of the video token buckets, packets (SPEC §6.3: 2).
    pub token_depth: u64,
}

/// A configuration the mux refuses.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// A PID is reserved or used twice.
    #[error("PID {0} reserved or used twice")]
    Pid(Pid),
    /// The PCR interval is zero or above 100 ms (Rec. §2.7.2).
    #[error("PCR interval must be in (0, 100 ms]")]
    PcrInterval,
    /// The video delivery rates exceed the carrier rate.
    #[error("video rates {0} bit/s exceed the carrier rate {1} bit/s")]
    Overbooked(u64, u64),
    /// A rate is zero.
    #[error("zero rate")]
    ZeroRate,
    /// The buffer delay D is longer than the codec allows (1 s for MPEG-2, 10 s for H.264).
    #[error("buffer delay {0} ticks is longer than the codec allows")]
    BufferDelay(u64),
}

/// The transport-level rate needed to deliver `es_bps` of video in access units of
/// `au_per_sec` (numerator/denominator): payload at 188/184, plus per access unit a PES header
/// (19 bytes) and up to one packet of stuffing, plus a PCR adaptation field (8 bytes) every
/// `pcr_ms`. A conservative bound, not an estimate.
pub fn ts_rate_for(es_bps: u64, au_num: u64, au_den: u64, pcr_ms: u64) -> u64 {
    let payload = (u128::from(es_bps) * 188).div_ceil(184);
    let per_au = u128::from(au_num) * (19 + 184) * 8 * 188 / 184;
    let per_au = per_au.div_ceil(u128::from(au_den.max(1)));
    let pcr = (8u128 * 8 * 1000).div_ceil(u128::from(pcr_ms.max(1)));
    (payload + per_au + pcr) as u64
}

/// The offset in an access unit of the byte after the start code prefix 0x000001 of its first
/// slice: for H.264 (byte stream format, Annex B) the NAL header of the first NAL unit of type
/// 1 to 5 (H.264 Table 7-1); for MPEG-2 the first slice_start_code 0x01 to 0xAF (H.262
/// Table 6-1).
fn first_slice(data: &[u8], codec: VideoCodec) -> Option<usize> {
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            let h = data[i + 3];
            let slice = match codec {
                VideoCodec::H264 => h & 0x80 == 0 && (1..=5).contains(&(h & 0x1F)),
                VideoCodec::Mpeg2 => (0x01..=0xAF).contains(&h),
            };
            if slice {
                return Some(i + 3);
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    None
}

/// One coded picture with times on the carrier's STC.
///
/// Access units come in decoding order: DTS increases from one to the next, while PTS may
/// jump ahead (reordering: an MPEG-2 I or P picture is shown after the B pictures that follow
/// it, an H.264 picture up to several pictures later). The mux schedules and judges lateness
/// by DTS alone; PTS only goes into the PES header. Each access unit gets a PES packet with a
/// PTS, and a DTS when it differs (A/53-3 §5.5.1; SCTE 128-2 §6.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoAu {
    /// The bytes of the access unit. For H.264, an access unit in byte stream format beginning
    /// with its access unit delimiter (Rec. §2.14.1).
    pub data: Vec<u8>,
    /// Presentation time.
    pub pts: Stc,
    /// Decoding time (equal to `pts` for B pictures and when there is no reordering).
    pub dts: Stc,
    /// A random access point (MPEG-2: closed-GOP I picture with sequence header; H.264: an
    /// SRAP, an I or IDR picture with its SPS and PPS, SCTE 128-2 §6.4.1). The packet with its
    /// PES header sets `random_access_indicator` (Rec. §2.4.3.5; SCTE 128-2 §6.4.2.1).
    pub keyframe: bool,
    /// The first access unit of a stream in another format (a program stepped to another
    /// resolution): the video stream's parameters from this access unit on. Applied when it
    /// reaches the head of the queue, so every access unit before it has been sent or dropped
    /// under the old ones. Its [`VideoReconfig::not_before`] keeps the new stream's bytes out
    /// of the decoder's buffers until the old stream has left them.
    pub reconfig: Option<VideoReconfig>,
}

/// New parameters of a program's video stream (see [`VideoAu::reconfig`]): a stream stepped
/// to another format, or a passed-through input taking over from the encoder or giving back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoReconfig {
    /// The transport buffer's drain rate Rx, bit/s ([`VideoConfig::rx_bps`]).
    pub rx_bps: u64,
    /// The encoder's buffer delay D, ticks ([`VideoConfig::buffer_delay`]). A longer delay
    /// than the codec allows is shortened to its limit.
    pub buffer_delay: u64,
    /// Delivery rate at transport level, bit/s ([`VideoConfig::rate_bps`]); `None` keeps the
    /// rate [`Mux::set_video_rate`] set last. A stream whose rate the statmux grants as it goes
    /// (a passed-through input, whose rate rises before its access units need it) takes
    /// `None`, so that a grant made while the access unit waited in the queue is not undone
    /// when it reaches the head.
    pub rate_bps: Option<u64>,
    /// The codec from here on ([`VideoConfig::codec`]). A change also sets
    /// [`VideoConfig::es_priority_on_key`] as [`VideoConfig::new`] does.
    pub codec: VideoCodec,
    /// MBn from here on ([`VideoConfig::mb`]). It starts empty: nothing of the old stream is
    /// in the buffers when the new one enters them ([`VideoReconfig::not_before`]).
    pub mb: Option<Multiplex>,
    /// No byte of the new stream is delivered before this time (each access unit starts at
    /// `max(DTS − D, not_before)` at the earliest). The caller sets it at or after the old
    /// stream's last DTS: the old stream's last access unit has then left the decoder's
    /// buffer (EBn) and MBn before the new stream's first byte enters them, so the two never
    /// share a buffer (H.222.0 Annex K.3.3: no more bytes in the T-STD than either stream
    /// alone puts there), whatever their levels and rates. The new stream's encoder or
    /// verifier counts on delivery from this time (SPEC §12.1). `None`: from `DTS − D`.
    pub not_before: Option<Stc>,
}

impl VideoReconfig {
    /// The parameters of a stream with the decoder model `tstd`, delivered at `rate_bps` from
    /// `DTS − buffer_delay`.
    pub fn new(tstd: &VideoTstd, rate_bps: u64, buffer_delay: u64) -> Self {
        VideoReconfig {
            rx_bps: tstd.rx_bps,
            buffer_delay,
            rate_bps: Some(rate_bps),
            codec: tstd.codec,
            mb: Some(tstd.mb),
            not_before: None,
        }
    }
}

/// One coded audio frame (one access unit: 1,536 samples).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioAu {
    /// The bytes of the frame.
    pub data: Vec<u8>,
    /// Presentation time.
    pub pts: Stc,
    /// The first frame of a stream in another coding (AC-3 and E-AC-3 at a frame boundary
    /// where a passed-through input takes over from the encoder or gives back): the stream's
    /// parameters from this frame on. Applied when it reaches the head of the queue, so every
    /// frame before it has been sent or dropped under the old ones. Frames of the old stream
    /// still in the decoder's buffer model stay counted until their PTS. A change of frame
    /// size or bit rate alone needs none: the mux takes each frame as it comes.
    pub reconfig: Option<AudioReconfig>,
}

/// New parameters of an audio stream (see [`AudioAu::reconfig`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioReconfig {
    /// How long before its PTS a frame may start, ticks ([`AudioConfig::lead`]).
    pub lead: u64,
    /// The decoder's main buffer, bytes ([`AudioConfig::buffer_bytes`]).
    pub buffer_bytes: u64,
}

impl AudioReconfig {
    /// The parameters of `cfg` (its PID stays the stream's).
    pub fn of(cfg: &AudioConfig) -> Self {
        AudioReconfig {
            lead: cfg.lead,
            buffer_bytes: cfg.buffer_bytes,
        }
    }
}

/// One elementary stream of a program, for [`Mux::pmt_at`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stream {
    /// Its video.
    Video,
    /// Its audio track `.0`.
    Audio(usize),
}

/// Why an access unit was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PushError {
    /// No such program or track.
    #[error("no such stream")]
    NoStream,
    /// The queue is full.
    #[error("queue full")]
    Full,
    /// Decoding times must increase and DTS ≤ PTS < DTS + 1 s.
    #[error("time stamps out of order")]
    Order,
    /// Empty or too long for a PES packet.
    #[error("bad access unit: {0}")]
    Pes(#[from] tb_ts::pes::PesError),
    /// A PMT switch whose table is not the program's PMT.
    #[error("not the program's PMT")]
    NotPmt,
}

/// Counters of one program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProgramStats {
    /// Video packets sent.
    pub video_packets: u64,
    /// Adaptation-only PCR packets sent.
    pub pcr_only_packets: u64,
    /// Audio packets sent.
    pub audio_packets: u64,
    /// Access units dropped as late (and the pictures after them up to a key frame).
    pub video_dropped: u64,
    /// Audio frames dropped as late.
    pub audio_dropped: u64,
    /// Video access units fully sent.
    pub video_aus: u64,
    /// Audio frames fully sent.
    pub audio_aus: u64,
    /// Longest PCR interval, ticks.
    pub max_pcr_gap: u64,
    /// Smallest margin between the end of an access unit's delivery and its DTS, ticks.
    pub min_dts_margin: Option<u64>,
    /// Video streams started in another format ([`VideoAu::reconfig`]).
    pub reconfigs: u64,
    /// The last access unit found late (the first of a run of dropped ones).
    pub last_late: Option<LateAu>,
    /// Access units whose last packet went after their decoding time.
    pub video_sent_late: u64,
    /// The most an access unit's last packet went after its decoding time, ticks.
    pub max_sent_late: u64,
    /// Access units that would have ended after their decoding time on the channel the
    /// encoder counts on (each at the delivery rate from `DTS − D` or from the end of the
    /// one before): the encoder made them too large for its rate.
    pub video_model_late: u64,
    /// The most by which one did, ticks.
    pub max_model_late: u64,
    /// PMT switches that took effect ([`Mux::pmt_at`]).
    pub pmt_switches: u64,
    /// The longest an access unit waited for its PMT switch to become valid, ticks: from the
    /// first slot it could otherwise have started in.
    pub max_switch_wait: u64,
    /// Audio streams started in another coding ([`AudioAu::reconfig`]).
    pub audio_reconfigs: u64,
    /// H.264 random access points whose first slice did not start in the first or the second
    /// packet of the access unit, so `elementary_stream_priority_indicator` could not follow
    /// `random_access_indicator` at once as SCTE 128-2 §6.4.2.1 asks (the leading NAL units,
    /// SEI most often, are too long; the flag is still set on the slice's packet), or that had
    /// no slice at all.
    pub srap_slice_late: u64,
    /// Slots in which a video packet of the program could have gone but MBn had no room for
    /// it ([`VideoConfig::mb`]).
    pub mb_waits: u64,
}

/// An access unit that could no longer be delivered by its decoding time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LateAu {
    /// Its size, bytes.
    pub bytes: usize,
    /// A key frame.
    pub keyframe: bool,
    /// Its decoding time less the time it reached the head of the queue, ticks (negative:
    /// already past).
    pub dts_in: i64,
    /// The time its delivery needs at the program's rate, ticks.
    pub needs: u64,
    /// The program's delivery rate then, bit/s.
    pub rate_bps: u64,
    /// Access units queued behind it.
    pub queued: usize,
}

/// How one video access unit left the mux, for a [`SwitchReport`]. Times are the STC of
/// the slots (the PCR a packet in that slot would carry).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuDelivery {
    /// Presentation time.
    pub pts: Stc,
    /// Decoding time.
    pub dts: Stc,
    /// Bytes of the PES packet.
    pub bytes: usize,
    /// The slot of its first packet.
    pub first: Stc,
    /// The end of the slot of its last packet (its last byte has arrived).
    pub last: Stc,
}

impl AuDelivery {
    /// Its lead: DTS less the end of its last packet, ticks (negative: late).
    pub fn lead(&self) -> i64 {
        self.dts.0 as i64 - self.last.0 as i64
    }

    /// Its lead at entry: DTS less its first packet's slot, ticks.
    pub fn entry_lead(&self) -> i64 {
        self.dts.0 as i64 - self.first.0 as i64
    }
}

/// How many access units of each side a [`SwitchReport`] holds.
pub const SWITCH_REPORT_AUS: usize = 5;

/// What the mux saw of one video stream change ([`VideoAu::reconfig`]): the old stream's last
/// access units and the new stream's first, as they left, and the parameters on each side.
/// Kept for correlation with what a receiver or the modulator does at the switch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchReport {
    /// The program's index.
    pub program: usize,
    /// The old stream's last access units ([`SWITCH_REPORT_AUS`] at most), in order.
    pub old: Vec<AuDelivery>,
    /// The new stream's first access units ([`SWITCH_REPORT_AUS`] at most), in order.
    pub new: Vec<AuDelivery>,
    /// Delivery rate before and after the change, bit/s (transport).
    pub rate_bps: (u64, u64),
    /// Buffer delay D before and after, ticks.
    pub buffer_delay: (u64, u64),
    /// Rx before and after, bit/s.
    pub rx_bps: (u64, u64),
    /// The new stream's [`VideoReconfig::not_before`], if it had one.
    pub not_before: Option<Stc>,
}

/// Switch reports a mux keeps until they are taken ([`Mux::take_switch_reports`]).
const SWITCH_REPORTS_MAX: usize = 64;

/// Counters of the carrier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MuxStats {
    /// Slots produced.
    pub slots: u64,
    /// Slots skipped because the pacer went ahead.
    pub skipped: u64,
    /// Table packets.
    pub table_packets: u64,
    /// Null packets.
    pub null_packets: u64,
}

/// An access unit in a queue, and the PMT switches it starts, in order (ids in its program's
/// `changes`). It starts more than one only when switches given for its stream found no
/// access unit before it (one refused, or given up as late): each still takes effect, one
/// after the other before it, so the PMT's version on air steps by one at every switch.
struct Queued<T> {
    au: T,
    switch: Vec<u64>,
}

impl<T> std::ops::Deref for Queued<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.au
    }
}

impl<T> std::ops::DerefMut for Queued<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.au
    }
}

/// Moves the switches of an access unit given up to the one after it (or, with none queued,
/// to the next pushed), before that one's own: the stream's state from there on is the one
/// they describe, and none of them is lost.
fn pass_switch<T>(q: &mut VecDeque<Queued<T>>, next: &mut Vec<u64>, s: Vec<u64>) {
    if s.is_empty() {
        return;
    }
    let to = match q.front_mut() {
        Some(h) => &mut h.switch,
        None => next,
    };
    let own = std::mem::replace(to, s);
    to.extend(own);
}

/// A change of a program's PMT, in the order given.
enum PmtChange {
    /// From the access unit tagged `id` on: `table`. `sent` once given to the carousel;
    /// `valid` the STC from which it is valid, once known; `ready` the first slot time its
    /// access unit could otherwise have gone.
    Switch {
        id: u64,
        table: Table,
        sent: bool,
        valid: Option<u64>,
        ready: Option<u64>,
    },
    /// A table set's PMT that came after a switch still waiting.
    Set(Table),
}

/// Applies the table sets' PMTs at the front of `changes`: no switch is waiting before them.
fn settle(changes: &mut VecDeque<PmtChange>, carousel: &mut Carousel) {
    while matches!(changes.front(), Some(PmtChange::Set(_))) {
        if let Some(PmtChange::Set(t)) = changes.pop_front() {
            carousel.replace(&t);
        }
    }
}

/// Whether the PMT switch `s`, which the access unit at the head of a stream starts, is valid
/// in the slot starting at `now` (`slot` ticks long), every byte of the stream before the
/// access unit having gone. It is sent now when every change before it is a switch already
/// sent whole: switches of other streams of the program that wait for their own access
/// units do not hold it back, and the versions still go out in order. A switch no longer
/// waiting holds nothing.
fn switch_valid(
    changes: &mut VecDeque<PmtChange>,
    carousel: &mut Carousel,
    s: u64,
    now: u64,
    slot: u64,
) -> bool {
    settle(changes, carousel);
    let Some(pos) = changes
        .iter()
        .position(|c| matches!(c, PmtChange::Switch { id, .. } if *id == s))
    else {
        return true;
    };
    for c in changes.iter_mut().take(pos) {
        match c {
            // (only the switch sent last is still on its way: it is this one's turn once
            // the carousel has sent it whole)
            PmtChange::Switch {
                table,
                sent: true,
                valid,
                ..
            } => {
                if valid.is_none() {
                    *valid = carousel.switch_valid_at(table.pid);
                }
                if valid.is_none() {
                    return false;
                }
            }
            _ => return false,
        }
    }
    let Some(PmtChange::Switch {
        table, sent, valid, ..
    }) = changes.get_mut(pos)
    else {
        return false;
    };
    if !*sent {
        *sent = true;
        if carousel.switch(table, now) {
            return false;
        }
        // Without a table set yet there is no PMT to switch: nothing to wait for.
        *valid = Some(0);
    }
    if valid.is_none() {
        *valid = carousel.switch_valid_at(table.pid);
    }
    // Valid when its last byte has left Bsys, before this slot's first byte arrives.
    valid.is_some_and(|at| now >= at.saturating_add(slot))
}

/// Whether every switch of `list` (the switches an access unit starts, in order) is valid at
/// `now`. The ones before the last that are valid are done at once: no byte of the stream
/// goes between them.
fn switches_valid(
    changes: &mut VecDeque<PmtChange>,
    carousel: &mut Carousel,
    stats: &mut ProgramStats,
    list: &mut Vec<u64>,
    now: u64,
    slot: u64,
) -> bool {
    while list.len() > 1 {
        let s = list[0];
        if !switch_valid(changes, carousel, s, now, slot) {
            return false;
        }
        switch_done(changes, carousel, stats, s, now);
        list.remove(0);
    }
    list.first()
        .is_none_or(|&s| switch_valid(changes, carousel, s, now, slot))
}

/// The access unit that starts switch `s` could have gone at `now` but for the switch.
fn note_wait(changes: &mut VecDeque<PmtChange>, list: &[u64], now: u64) {
    for c in changes.iter_mut() {
        if let PmtChange::Switch { id, ready, .. } = c
            && list.contains(id)
        {
            ready.get_or_insert(now);
        }
    }
}

/// Switch `s` has taken effect at `now` (its access unit goes, or the next of its access
/// unit's switches is due): it is done, and the changes given after it that need no access
/// unit take effect.
fn switch_done(
    changes: &mut VecDeque<PmtChange>,
    carousel: &mut Carousel,
    stats: &mut ProgramStats,
    s: u64,
    now: u64,
) {
    let pos = changes
        .iter()
        .position(|c| matches!(c, PmtChange::Switch { id, .. } if *id == s));
    if let Some(PmtChange::Switch { ready, .. }) = pos.and_then(|k| changes.remove(k)) {
        stats.pmt_switches += 1;
        if let Some(r) = ready {
            stats.max_switch_wait = stats.max_switch_wait.max(now.saturating_sub(r));
        }
    }
    settle(changes, carousel);
}

/// Keeps a complete switch report, the oldest given up beyond [`SWITCH_REPORTS_MAX`].
fn push_report(reports: &mut VecDeque<SwitchReport>, r: SwitchReport) {
    if reports.len() >= SWITCH_REPORTS_MAX {
        reports.pop_front();
    }
    reports.push_back(r);
}

/// The access unit being sent.
struct CurVideo {
    cursor: Cursor<Vec<u8>>,
    dts: Stc,
    pts: Stc,
    /// The STC of its first packet's slot.
    first_at: u64,
    key: bool,
    /// Where `elementary_stream_priority_indicator` is still to go: the PES offset of the
    /// first slice's NAL header (H.264), or 0 for the first packet (MPEG-2).
    priority_at: Option<usize>,
    /// Packets of the access unit sent.
    packets: u32,
}

struct VideoState {
    cfg: VideoConfig,
    queue: VecDeque<Queued<VideoAu>>,
    /// PMT switches for the next access unit pushed.
    next_switch: Vec<u64>,
    cur: Option<CurVideo>,
    cc: Cc,
    tb: Leaky,
    /// MBn (as one bucket of MBS bytes leaking at Rbx, fed with each packet's payload when it
    /// enters TBn: never fuller than the real MBn).
    mb: Option<Leaky>,
    tokens: Tokens,
    last_pcr: Option<u64>,
    dropping: bool,
    last_dts: Option<Stc>,
    /// When the access units so far would all have gone, each started at its `DTS − D` or
    /// when the one before it ended and sent at the delivery rate: the channel the encoder's
    /// buffer model counts on.
    model_end: u64,
    /// The stream's access units start no earlier than this ([`VideoReconfig::not_before`]).
    not_before: u64,
    /// The last access units sent ([`SWITCH_REPORT_AUS`]), for a switch report.
    recent: VecDeque<AuDelivery>,
    /// The report of a stream change whose new stream's first access units are still going.
    switch: Option<SwitchReport>,
    /// The least DTS margin since [`Mux::take_dts_margin`] was last called, ticks.
    window_margin: Option<u64>,
}

struct AudioState {
    cfg: AudioConfig,
    queue: VecDeque<Queued<AudioAu>>,
    /// PMT switches for the next access unit pushed.
    next_switch: Vec<u64>,
    cur: Option<(Cursor<Vec<u8>>, Stc)>,
    cc: Cc,
    tb: Leaky,
    /// Frames in the decoder's buffer model: (removal time, bytes).
    held: VecDeque<(u64, u64)>,
    last_pts: Option<Stc>,
}

struct ProgramState {
    number: u16,
    pcr_interval: u64,
    /// Changes of its PMT not yet in effect, in order (SPEC §7.8).
    changes: VecDeque<PmtChange>,
    video: VideoState,
    audio: Vec<AudioState>,
    stats: ProgramStats,
}

/// The multiplexer of one carrier.
pub struct Mux {
    clock: SlotClock,
    slot: u64,
    programs: Vec<ProgramState>,
    carousel: Carousel,
    wall: Option<WallClock>,
    queue_limit: usize,
    stats: MuxStats,
    /// The id of the next PMT switch.
    switch_ids: u64,
    /// Video stream changes whose reports are complete ([`Mux::take_switch_reports`]).
    reports: VecDeque<SwitchReport>,
}

fn reserved(p: Pid) -> bool {
    p.get() < 0x0010
        || p == Pid::PSIP_BASE
        || p.get() >= 0x1FFE
        || (0x1D00..=0x1E80).contains(&p.get())
}

impl Mux {
    /// A mux at slot 0.
    pub fn new(cfg: MuxConfig) -> Result<Mux, ConfigError> {
        let mut seen = Vec::new();
        let mut video_total = 0u64;
        for p in &cfg.programs {
            if p.pcr_interval == 0 || p.pcr_interval > 100 * MS {
                return Err(ConfigError::PcrInterval);
            }
            if p.video.rate_bps == 0
                || p.video.rx_bps == 0
                || p.video.mb.is_some_and(|m| m.rbx_bps == 0)
            {
                return Err(ConfigError::ZeroRate);
            }
            if p.video.buffer_delay > p.video.codec.max_buffer_delay() {
                return Err(ConfigError::BufferDelay(p.video.buffer_delay));
            }
            video_total += p.video.rate_bps;
            for pid in std::iter::once(p.video.pid).chain(p.audio.iter().map(|a| a.pid)) {
                if reserved(pid) || seen.contains(&pid) {
                    return Err(ConfigError::Pid(pid));
                }
                seen.push(pid);
            }
        }
        if video_total > cfg.rate.bps() {
            return Err(ConfigError::Overbooked(video_total, cfg.rate.bps()));
        }
        let clock = SlotClock::new(cfg.rate, cfg.stc0);
        let t0 = cfg.stc0.0;
        let programs = cfg
            .programs
            .iter()
            .map(|p| ProgramState {
                number: p.number,
                pcr_interval: p.pcr_interval,
                changes: VecDeque::new(),
                video: VideoState {
                    cfg: p.video.clone(),
                    queue: VecDeque::new(),
                    next_switch: Vec::new(),
                    cur: None,
                    cc: Cc::new(0),
                    tb: Leaky::new(512, p.video.rx_bps, t0),
                    mb: p.video.mb.map(|m| Leaky::new(m.bytes, m.rbx_bps, t0)),
                    tokens: Tokens::new(p.video.rate_bps, cfg.token_depth.max(1), t0),
                    last_pcr: None,
                    dropping: false,
                    last_dts: None,
                    model_end: 0,
                    not_before: 0,
                    recent: VecDeque::new(),
                    switch: None,
                    window_margin: None,
                },
                audio: p
                    .audio
                    .iter()
                    .map(|a| AudioState {
                        cfg: a.clone(),
                        queue: VecDeque::new(),
                        next_switch: Vec::new(),
                        cur: None,
                        cc: Cc::new(0),
                        // Rx for audio, Rec. §2.4.2.3 (p.15): AC-3 and E-AC-3 alike.
                        tb: Leaky::new(512, 2_000_000, t0),
                        held: VecDeque::new(),
                        last_pts: None,
                    })
                    .collect(),
                stats: ProgramStats::default(),
            })
            .collect();
        Ok(Mux {
            clock,
            slot: 0,
            programs,
            carousel: Carousel::new(cfg.periods, cfg.programs.len(), cfg.stt),
            wall: None,
            queue_limit: cfg.queue_limit.max(1),
            stats: MuxStats::default(),
            switch_ids: 0,
            reports: VecDeque::new(),
        })
    }

    /// The slot clock.
    pub fn clock(&self) -> &SlotClock {
        &self.clock
    }

    /// The next slot [`Mux::next_slot`] will fill.
    pub fn slot(&self) -> u64 {
        self.slot
    }

    /// Carrier counters.
    pub fn stats(&self) -> MuxStats {
        self.stats
    }

    /// Counters of program `i`.
    pub fn program_stats(&self, i: usize) -> Option<ProgramStats> {
        self.programs.get(i).map(|p| p.stats)
    }

    /// Per-table statistics of the carousel.
    pub fn table_stats(&self) -> Vec<TableStat> {
        self.carousel.stats()
    }

    /// Table instances that fell due before the previous one had started.
    pub fn table_overruns(&self) -> u64 {
        self.carousel.overruns
    }

    /// Of those, the instances the tables' share of the carrier had no room for
    /// ([`crate::carousel::TABLE_BUDGET_BPS`]): a guide too large for it repeats more slowly.
    pub fn table_deferrals(&self) -> u64 {
        self.carousel.deferred
    }

    /// Replaces the tables (atomically at section boundaries). The PMT of a program with a
    /// switch still waiting ([`Mux::pmt_at`]) is not replaced now: it takes effect after the
    /// switch, as it was given after it.
    pub fn set_tables(&mut self, set: &TableSet) {
        let now = self.clock.stc(self.slot).0;
        let numbers: Vec<u16> = self.programs.iter().map(|p| p.number).collect();
        let mut waiting = Vec::new();
        for t in &set.tables {
            let TableKind::Pmt(n) = t.kind else { continue };
            let Some(p) = self.programs.iter_mut().find(|p| p.number == n.get()) else {
                continue;
            };
            settle(&mut p.changes, &mut self.carousel);
            if p.changes.is_empty() {
                continue;
            }
            if let Some(PmtChange::Set(last)) = p.changes.back_mut() {
                *last = t.clone();
            } else {
                p.changes.push_back(PmtChange::Set(t.clone()));
            }
            waiting.push(t.pid);
        }
        self.carousel.set_keeping(
            set,
            now,
            |n| numbers.iter().position(|&m| m == n),
            |pid| waiting.contains(&pid),
        );
    }

    /// From the next access unit pushed on `stream` of program `i` on, the program's PMT is
    /// `table` (SPEC §7.8): the mux sends it once every byte of the stream before that access
    /// unit has gone, and holds the access unit until the PMT is valid (its last byte has left
    /// Bsys, H.222.0 §2.4.4). Any change of the PMT's content may be tied to an access unit of
    /// any of the program's streams; the changes take effect in the order given, so `table`
    /// must be the program's PMT after every change given before it. Every switch given takes
    /// effect, in order: one whose access unit never comes (refused, or given up as late)
    /// takes effect just before the next switch of its stream, so the version on air steps
    /// by one at each.
    pub fn pmt_at(&mut self, i: usize, stream: Stream, table: Table) -> Result<(), PushError> {
        let p = self.programs.get_mut(i).ok_or(PushError::NoStream)?;
        let ours = tb_psip::lineup::ProgramNumber::new(p.number).map(TableKind::Pmt);
        if ours != Some(table.kind) {
            return Err(PushError::NotPmt);
        }
        let next = match stream {
            Stream::Video => &mut p.video.next_switch,
            Stream::Audio(t) => &mut p.audio.get_mut(t).ok_or(PushError::NoStream)?.next_switch,
        };
        let id = self.switch_ids;
        self.switch_ids += 1;
        next.push(id);
        p.changes.push_back(PmtChange::Switch {
            id,
            table,
            sent: false,
            valid: None,
            ready: None,
        });
        Ok(())
    }

    /// The reports of video stream changes completed since the last call (each complete when
    /// the new stream's first [`SWITCH_REPORT_AUS`] access units have gone, or the next change
    /// came first), oldest first. The mux keeps the last 64.
    pub fn take_switch_reports(&mut self) -> Vec<SwitchReport> {
        self.reports.drain(..).collect()
    }

    /// The least margin between the end of an access unit's delivery and its DTS of program
    /// `i` since the last call, ticks (`None`: none was sent).
    pub fn take_dts_margin(&mut self, i: usize) -> Option<u64> {
        self.programs
            .get_mut(i)
            .and_then(|p| p.video.window_margin.take())
    }

    /// Sets the STC-to-UTC relation used for the STT.
    pub fn set_wall_clock(&mut self, w: WallClock) {
        self.wall = Some(w);
    }

    /// Changes program `i`'s video delivery rate from the current slot on (SPEC §8.5 says
    /// in which order relative to the encoder).
    pub fn set_video_rate(&mut self, i: usize, bps: u64) {
        let now = self.clock.stc(self.slot).0;
        if let Some(p) = self.programs.get_mut(i) {
            p.video.tokens.set_rate(now, bps);
            p.video.cfg.rate_bps = bps;
        }
    }

    /// Nothing queued or in progress on any stream: every access unit given has been sent.
    pub fn idle(&self) -> bool {
        self.programs.iter().all(|p| {
            p.video.queue.is_empty()
                && p.video.cur.is_none()
                && p.audio
                    .iter()
                    .all(|a| a.queue.is_empty() && a.cur.is_none())
        })
    }

    /// Queued video of program `i`: (access units, bytes).
    pub fn video_queue(&self, i: usize) -> Option<(usize, usize)> {
        self.programs.get(i).map(|p| {
            (
                p.video.queue.len(),
                p.video.queue.iter().map(|a| a.au.data.len()).sum(),
            )
        })
    }

    /// Queues a video access unit of program `i`.
    pub fn push_video(&mut self, i: usize, au: VideoAu) -> Result<(), PushError> {
        let v = &mut self.programs.get_mut(i).ok_or(PushError::NoStream)?.video;
        if v.queue.len() >= self.queue_limit {
            return Err(PushError::Full);
        }
        if au.dts > au.pts
            || au.pts.0 - au.dts.0 >= STC_HZ
            || v.last_dts.is_some_and(|d| au.dts <= d)
        {
            return Err(PushError::Order);
        }
        if au.data.is_empty() {
            return Err(PushError::Pes(tb_ts::pes::PesError::Empty));
        }
        v.last_dts = Some(au.dts);
        let switch = std::mem::take(&mut v.next_switch);
        v.queue.push_back(Queued { au, switch });
        Ok(())
    }

    /// Queues an audio frame of program `i`, track `t`.
    pub fn push_audio(&mut self, i: usize, t: usize, au: AudioAu) -> Result<(), PushError> {
        let a = self
            .programs
            .get_mut(i)
            .and_then(|p| p.audio.get_mut(t))
            .ok_or(PushError::NoStream)?;
        if a.queue.len() >= self.queue_limit {
            return Err(PushError::Full);
        }
        if a.last_pts.is_some_and(|p| au.pts <= p) {
            return Err(PushError::Order);
        }
        // Checks the length now, so the scheduler never meets an unwritable frame.
        pes::header(
            StreamId::PrivateStream1,
            au.pts.ts90k(),
            None,
            au.data.len(),
        )?;
        a.last_pts = Some(au.pts);
        let switch = std::mem::take(&mut a.next_switch);
        a.queue.push_back(Queued { au, switch });
        Ok(())
    }

    /// Starts the output at slot `n` (before the first packet is produced): the slots before
    /// it are never sent. Not counted as skipped.
    pub fn start_at(&mut self, n: u64) {
        if self.stats.slots == 0 {
            self.slot = n;
            self.carousel.restart(self.clock.stc(n).0);
        }
    }

    /// Moves to slot `n` without producing the slots in between (the pacer sent nulls in
    /// their place). Never moves backwards.
    pub fn skip_to(&mut self, n: u64) {
        if n > self.slot {
            self.stats.skipped += n - self.slot;
            self.slot = n;
        }
    }

    /// The packet of the next slot, and that slot's index.
    pub fn next_slot(&mut self) -> (u64, Packet) {
        let n = self.slot;
        self.slot += 1;
        self.stats.slots += 1;
        let now = self.clock.stc(n).0;
        let pcr = self.clock.pcr_stc(n);
        let pkt = self
            .pcr(now, pcr)
            .or_else(|| {
                let p = self.carousel.next_packet(now, self.wall.as_ref());
                if p.is_some() {
                    self.stats.table_packets += 1;
                }
                p
            })
            .or_else(|| self.audio(now))
            .or_else(|| self.video(now, None, pcr))
            .unwrap_or_else(|| {
                self.stats.null_packets += 1;
                Packet::null()
            });
        (n, pkt)
    }

    fn pcr(&mut self, now: u64, pcr: Stc) -> Option<Packet> {
        let slot = self.clock.slot_ticks();
        let due = self
            .programs
            .iter()
            .enumerate()
            .filter_map(|(i, p)| match p.video.last_pcr {
                None => Some((0, i)),
                // Due one slot early, so the interval between PCR values never exceeds it.
                Some(l) if now + slot + 64 >= l + p.pcr_interval => Some((l, i)),
                _ => None,
            })
            .min()?;
        let i = due.1;
        let pkt = self.video(now, Some(i), pcr).or_else(|| {
            let p = &mut self.programs[i];
            if !p.video.tb.admits(now, 188) {
                return None;
            }
            p.video.tb.add(now, 188);
            p.stats.pcr_only_packets += 1;
            Some(Packet::adaptation_only(
                p.video.cfg.pid,
                p.video.cc.prev(),
                &Adaptation::pcr(pcr.pcr()),
            ))
        })?;
        let p = &mut self.programs[i];
        if let Some(l) = p.video.last_pcr {
            p.stats.max_pcr_gap = p.stats.max_pcr_gap.max(pcr.0 - l);
        }
        p.video.last_pcr = Some(pcr.0);
        Some(pkt)
    }

    fn audio(&mut self, now: u64) -> Option<Packet> {
        let mut best: Option<(Stc, usize, usize)> = None;
        let slot = self.clock.slot_ticks();
        let carousel = &mut self.carousel;
        for (i, p) in self.programs.iter_mut().enumerate() {
            for (t, a) in p.audio.iter_mut().enumerate() {
                while a.held.front().is_some_and(|&(r, _)| r <= now) {
                    a.held.pop_front();
                }
                let pts = match &a.cur {
                    Some((_, pts)) => *pts,
                    None => {
                        // A stream in another coding starts: its parameters from here on.
                        if let Some(r) = a.queue.front_mut().and_then(|h| h.reconfig.take()) {
                            a.cfg.lead = r.lead;
                            a.cfg.buffer_bytes = r.buffer_bytes;
                            p.stats.audio_reconfigs += 1;
                        }
                        // Drop frames that can no longer arrive before their PTS.
                        while let Some(h) = a.queue.front() {
                            let pk = (h.data.len() as u64 + 14).div_ceil(184);
                            if now + SlotClock::ticks_for(pk, 2_000_000) > h.pts.0 {
                                let s = a.queue.pop_front().map(|h| h.switch).unwrap_or_default();
                                pass_switch(&mut a.queue, &mut a.next_switch, s);
                                p.stats.audio_dropped += 1;
                            } else {
                                break;
                            }
                        }
                        let Some(h) = a.queue.front_mut() else {
                            continue;
                        };
                        // A PMT switch goes as soon as the frame before has gone whole.
                        let valid = switches_valid(
                            &mut p.changes,
                            carousel,
                            &mut p.stats,
                            &mut h.switch,
                            now,
                            slot,
                        );
                        let held: u64 = a.held.iter().map(|&(_, b)| b).sum();
                        if now + a.cfg.lead < h.pts.0
                            || held + h.data.len() as u64 > a.cfg.buffer_bytes
                        {
                            continue;
                        }
                        if !valid {
                            note_wait(&mut p.changes, &h.switch, now);
                            continue;
                        }
                        h.pts
                    }
                };
                if !a.tb.admits(now, 188) {
                    continue;
                }
                if best.is_none_or(|(b, _, _)| pts < b) {
                    best = Some((pts, i, t));
                }
            }
        }
        let (_, i, t) = best?;
        let p = &mut self.programs[i];
        let a = &mut p.audio[t];
        if a.cur.is_none() {
            let Queued { au, switch } = a.queue.pop_front()?;
            for s in switch {
                switch_done(&mut p.changes, &mut self.carousel, &mut p.stats, s, now);
            }
            let h = pes::header(
                StreamId::PrivateStream1,
                au.pts.ts90k(),
                None,
                au.data.len(),
            )
            .ok()?;
            a.held.push_back((au.pts.0, au.data.len() as u64));
            a.cur = Some((Cursor::new(h, au.data), au.pts));
        }
        let (cur, _) = a.cur.as_mut()?;
        let pkt = cur.next_packet(a.cfg.pid, &mut a.cc, &Adaptation::default())?;
        if cur.done() {
            a.cur = None;
            p.stats.audio_aus += 1;
        }
        a.tb.add(now, 188);
        p.stats.audio_packets += 1;
        Some(pkt)
    }

    /// A video packet: of program `only` with the PCR `pcr` when `only` is given, else of the
    /// eligible program with the earliest DTS.
    fn video(&mut self, now: u64, only: Option<usize>, pcr: Stc) -> Option<Packet> {
        // Among eligible programs the one with the most credit goes first, then the earliest
        // DTS: a program near its bucket's cap would otherwise lose rate it is owed while
        // others take the slot, and fall behind its delivery rate under contention.
        let slot = self.clock.slot_ticks();
        let mut best: Option<(std::cmp::Reverse<u128>, Stc, usize)> = None;
        let carousel = &mut self.carousel;
        for (i, p) in self.programs.iter_mut().enumerate() {
            if only.is_some_and(|o| o != i) {
                continue;
            }
            let v = &mut p.video;
            let dts = match &v.cur {
                Some(c) => c.dts,
                None => {
                    // A stream in another format starts: its parameters from here on.
                    if let Some(r) = v.queue.front_mut().and_then(|h| h.reconfig.take()) {
                        let before = (v.cfg.rate_bps, v.cfg.buffer_delay, v.cfg.rx_bps);
                        if r.codec != v.cfg.codec {
                            v.cfg.es_priority_on_key = r.codec == VideoCodec::H264;
                        }
                        v.cfg.codec = r.codec;
                        v.cfg.rx_bps = r.rx_bps;
                        v.cfg.buffer_delay = r.buffer_delay.min(r.codec.max_buffer_delay());
                        if let Some(rate) = r.rate_bps {
                            v.cfg.rate_bps = rate;
                            v.tokens.set_rate(now, rate);
                        }
                        v.cfg.mb = r.mb.filter(|m| m.rbx_bps > 0);
                        v.mb = v.cfg.mb.map(|m| Leaky::new(m.bytes, m.rbx_bps, now));
                        v.tb.set_rate(now, r.rx_bps);
                        v.not_before = r.not_before.map_or(0, |t| t.0);
                        v.model_end = v.model_end.max(v.not_before);
                        p.stats.reconfigs += 1;
                        // (a change before the last one's report was complete ends it)
                        if let Some(done) = v.switch.take() {
                            push_report(&mut self.reports, done);
                        }
                        v.switch = Some(SwitchReport {
                            program: i,
                            old: v.recent.drain(..).collect(),
                            new: Vec::new(),
                            rate_bps: (before.0, v.cfg.rate_bps),
                            buffer_delay: (before.1, v.cfg.buffer_delay),
                            rx_bps: (before.2, v.cfg.rx_bps),
                            not_before: r.not_before,
                        });
                    }
                    // Discard what can no longer be decoded in time, up to a key frame.
                    while let Some(h) = v.queue.front() {
                        if v.dropping && !h.keyframe {
                            let s = v.queue.pop_front().map(|h| h.switch).unwrap_or_default();
                            pass_switch(&mut v.queue, &mut v.next_switch, s);
                            p.stats.video_dropped += 1;
                            continue;
                        }
                        v.dropping = false;
                        let pk = (h.data.len() as u64 + 19).div_ceil(176) + 1;
                        // (the credit of an owed stream counts, it is delivered first; but
                        // no faster than a packet a slot)
                        let needs = v.tokens.time_for(now, pk).max(pk * slot);
                        if now + needs > h.dts.0 {
                            p.stats.last_late = Some(LateAu {
                                bytes: h.data.len(),
                                keyframe: h.keyframe,
                                dts_in: h.dts.0 as i64 - now as i64,
                                needs,
                                rate_bps: v.cfg.rate_bps,
                                queued: v.queue.len() - 1,
                            });
                            let s = v.queue.pop_front().map(|h| h.switch).unwrap_or_default();
                            pass_switch(&mut v.queue, &mut v.next_switch, s);
                            v.dropping = true;
                            p.stats.video_dropped += 1;
                            continue;
                        }
                        break;
                    }
                    let Some(h) = v.queue.front_mut() else {
                        v.tokens.set_owed(now, false);
                        continue;
                    };
                    // A PMT switch goes as soon as the access unit before has gone whole.
                    let valid = switches_valid(
                        &mut p.changes,
                        carousel,
                        &mut p.stats,
                        &mut h.switch,
                        now,
                        slot,
                    );
                    if now + v.cfg.buffer_delay < h.dts.0 || now < v.not_before {
                        v.tokens.set_owed(now, false);
                        continue;
                    }
                    // From here it waits only for a slot (or its PMT): its rate is owed.
                    v.tokens.set_owed(now, true);
                    if !valid {
                        note_wait(&mut p.changes, &h.switch, now);
                        continue;
                    }
                    h.dts
                }
            };
            if !v.tokens.ready(now) || !v.tb.admits(now, 188) {
                continue;
            }
            if v.mb.as_mut().is_some_and(|m| !m.admits(now, 184)) {
                p.stats.mb_waits += 1;
                continue;
            }
            let key = (std::cmp::Reverse(v.tokens.credit(now)), dts, i);
            if best.is_none_or(|b| key < b) {
                best = Some(key);
            }
        }
        let (_, _, i) = best?;
        let p = &mut self.programs[i];
        let v = &mut p.video;
        if v.cur.is_none() {
            let Queued { au, switch } = v.queue.pop_front()?;
            for s in switch {
                switch_done(&mut p.changes, &mut self.carousel, &mut p.stats, s, now);
            }
            let pk = (au.data.len() as u64 + 19).div_ceil(184);
            let from = v.model_end.max(au.dts.0.saturating_sub(v.cfg.buffer_delay));
            v.model_end = from + SlotClock::ticks_for(pk, v.cfg.rate_bps);
            if v.model_end > au.dts.0 {
                p.stats.video_model_late += 1;
                p.stats.max_model_late = p.stats.max_model_late.max(v.model_end - au.dts.0);
                // (what is late is late once: the next one starts from this one's time)
                v.model_end = au.dts.0;
            }
            let h = pes::header(
                StreamId::Video(VideoStreamNumber::ZERO),
                au.pts.ts90k(),
                Some(au.dts.ts90k()),
                au.data.len(),
            )
            .ok()?;
            let priority_at = if au.keyframe && v.cfg.es_priority_on_key {
                let at = first_slice(&au.data, v.cfg.codec).map(|k| h.as_bytes().len() + k);
                if at.is_none() && v.cfg.codec == VideoCodec::H264 {
                    p.stats.srap_slice_late += 1;
                }
                at
            } else {
                None
            };
            v.cur = Some(CurVideo {
                cursor: Cursor::new(h, au.data),
                dts: au.dts,
                pts: au.pts,
                first_at: now,
                key: au.keyframe,
                priority_at,
                packets: 0,
            });
        }
        let c = v.cur.as_mut()?;
        let random_access = c.cursor.at_start() && c.key;
        // On the PCR_PID, random_access_indicator only in a packet with a PCR (Rec.
        // §2.4.3.5, p.26): the video PID is the PCR PID, so a key frame's first packet
        // carries the slot's PCR too.
        let extra_pcr = random_access && only.is_none();
        let mut af = Adaptation {
            random_access,
            pcr: (only.is_some() || random_access).then(|| pcr.pcr()),
            ..Adaptation::default()
        };
        // elementary_stream_priority_indicator on the packet whose payload reaches the byte
        // it is due at (with the flag set, so the room counts the adaptation field it needs).
        if let Some(at) = c.priority_at {
            let with = Adaptation {
                es_priority: true,
                ..af
            };
            let from = c.cursor.position();
            if at < from + (MAX_PAYLOAD - with.len()) {
                af = with;
                c.priority_at = None;
                if c.packets > 1 {
                    p.stats.srap_slice_late += 1;
                }
            }
        }
        let pkt = c.cursor.next_packet(v.cfg.pid, &mut v.cc, &af)?;
        c.packets += 1;
        if extra_pcr {
            if let Some(l) = v.last_pcr {
                p.stats.max_pcr_gap = p.stats.max_pcr_gap.max(pcr.0 - l);
            }
            v.last_pcr = Some(pcr.0);
        }
        if c.cursor.done() {
            let dts = c.dts;
            let end = now + self.clock.slot_ticks();
            if end > dts.0 {
                p.stats.video_sent_late += 1;
                p.stats.max_sent_late = p.stats.max_sent_late.max(end - dts.0);
            }
            let margin = dts.0.saturating_sub(now + self.clock.slot_ticks());
            p.stats.min_dts_margin = Some(p.stats.min_dts_margin.map_or(margin, |m| m.min(margin)));
            v.window_margin = Some(v.window_margin.map_or(margin, |m| m.min(margin)));
            let d = AuDelivery {
                pts: c.pts,
                dts,
                bytes: c.cursor.position(),
                first: Stc(c.first_at),
                last: Stc(end),
            };
            if v.recent.len() >= SWITCH_REPORT_AUS {
                v.recent.pop_front();
            }
            v.recent.push_back(d);
            if let Some(r) = v.switch.as_mut() {
                r.new.push(d);
                if r.new.len() >= SWITCH_REPORT_AUS
                    && let Some(done) = v.switch.take()
                {
                    push_report(&mut self.reports, done);
                }
            }
            p.stats.video_aus += 1;
            v.cur = None;
        }
        if let Some(m) = v.mb.as_mut() {
            m.add(now, 184);
        }
        v.tokens.spend(now);
        if v.cur.is_none() {
            let next = v
                .queue
                .front()
                .is_some_and(|h| now + v.cfg.buffer_delay >= h.dts.0 && now >= v.not_before);
            v.tokens.set_owed(now, next);
        }
        v.tb.add(now, 188);
        p.stats.video_packets += 1;
        Some(pkt)
    }
}
