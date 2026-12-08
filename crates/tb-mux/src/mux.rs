//! The multiplexer of one carrier (SPEC §6).
//!
//! Each call to [`Mux::next_slot`] fills the next slot with the first of these that has something to
//! send (SPEC §6.3), a later class never delaying an earlier one and each class bounded by its
//! own model so it cannot starve the classes below:
//!
//! 1. **PCR due** for a program (`pcr_interval` after its last, less what it may wait for
//!    its slot, so the interval on the wire never exceeds it: `pcr_lead`): on that
//!    program's next video packet if one may go now, else on an adaptation-only packet of
//!    the video PID;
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
//! every picture up to the next key frame (SPEC §6.6): one after which the next PES could
//! not start by its DTS when it is delivered from here at its rate, in the packets it takes
//! (184 bytes each, 176 with a PCR; `late`). One that leaves that room at its rate is never
//! dropped. Late audio frames are dropped alone.
//!
//! **A video PID never runs dry** (SPEC §6.6, §10.5). The modulator of this plant drops the
//! whole carrier when the first packet of a video PES arrives after the largest DTS already
//! sent on its PID. So the first byte of every video PES leaves the mux no later than that
//! DTS less [`VIDEO_DRY_MARGIN`], by construction: from [`URGENT_WINDOW`] before that time a
//! PID with no PES in progress is *urgent*, a class between the PCR and the tables, and it
//! starts its next access unit if that may go (waiting at most for a token: an idle PID's
//! bucket holds `token_depth` packets), else a repeat of its last picture (`crate::repeat`; an
//! all-skipped P picture made valid in the stream's own syntax), which waits only for the
//! transport buffer models. After a repeat the stream goes on only at an access unit that
//! resets what the repeats changed (a key frame, or the first of a new stream); the pictures
//! before it are dropped and counted. An end code (`sequence_end_code`, end of sequence)
//! stays where it is only if what follows it is sure to start in time; otherwise it is taken
//! off and goes at the end of the last repeat (MPEG-2; H.264's is left out, an IDR picture
//! follows), so a repeat never follows an end code. It never begins a PES: an access unit
//! that comes in time after the end code was taken off goes after a repeat made for it,
//! which carries the end code when the access unit still follows it (else the stream goes on
//! at a key frame that does). A PES that follows the one before back to
//! back starts as soon as its token allows after it, so it is late only if the one before
//! ended late.
//! [`Mux::set_dry_guard`] turns this off for one program (an experiment, GUIDE §13), and
//! [`Mux::end_video`] at the end of a stream.
//!
//! **PMT switches** (SPEC §7.8). [`Mux::pmt_at`] ties a program's new PMT to the next access
//! unit pushed on one of its streams: "from this access unit on, the program's PMT is this
//! one". When that access unit reaches the head of its queue with the access unit before it
//! sent whole, the mux sends the PMT at once ([`Carousel::switch`]) and holds the access unit
//! until the PMT is valid, that is until its last byte has left Bsys (H.222.0 §2.4.4, p.46).
//! So every byte of the stream before the access unit arrives under the old PMT and every
//! byte from it on under the new one. Changes of a program's PMT take effect in the order they
//! were given: a table set's PMT given after a switch waits for it.
//!
//! **Programs join and leave** (SPEC §13.4). [`Mux::add_program`] adds a program that sends
//! nothing at first: no PCR, no video, no audio. Its PAT and PMT (with the MGT, CVCT and the
//! guide tables that change with it) are tied to its first video access unit, which is a key
//! frame by construction (a stream starts at one): when that access unit may start, the PAT
//! and then the PMT are sent at once, the other tables right after, and the access unit and
//! the program's PCR and audio wait until the PAT and the PMT are valid. So every table a
//! receiver needs is valid before the program's first packet, and the guarantee that the
//! video PID never runs dry holds from that packet on. [`Mux::remove_program`] ends a
//! program: its video ends with what is queued (no repeat after its last access unit), its
//! audio streams take their last frames ([`Mux::audio_done`]), and once every byte of them
//! has gone the PAT without it and the tables that change with it are sent, its PMT leaves the
//! carousel and its PIDs fall silent. Table sets given meanwhile wait behind it, as they wait
//! behind a switch, and keep the PMT of every program the mux still has. A change can be
//! tagged ([`Mux::tag_last`]); [`Mux::take_done`] says which have taken effect.

use std::collections::VecDeque;

use tb_psip::build::{Table, TableKind, TableSet};
use tb_ts::packet::{Adaptation, MAX_PAYLOAD};
use tb_ts::pes::{self, Cursor, StreamId, VideoStreamNumber};
use tb_ts::{Cc, Packet, Pid, STC_HZ, Stc};

use vstd::prelude::*;

use crate::bucket::{LeakMb, Leaky, Tokens, div_ceil};
// (the contracts are used in specifications only, which the plain build erases)
use crate::carousel::{Carousel, Periods, SttConfig, TableStat, WallClock};
use crate::clock::{SlotClock, TsRate};
#[allow(unused_imports)]
use crate::contracts as c;
use crate::dry::DryHistogram;
use crate::repeat::{Tracker, end_code, first_field_top, resumable};
use crate::tstd::{AC3_BUFFER_BYTES, EAC3_BUFFER_BYTES, Multiplex, VideoCodec, VideoTstd};

const MS: u64 = STC_HZ / 1000;

verus! {

/// How long before its interval ends a program's PCR is due (`Mux::pcr`), ticks: what may
/// pass between the slot it is due in and the slot it goes in.
///
/// - One slot: it is decided at a slot, and the PCR of the next slot is a slot later.
/// - One slot for each other program of the carrier: a slot carries one PCR, and the PCRs
///   of the others may be due in the same slots (`programs` counts this one too).
/// - `tb_wait`: a PCR goes on a packet of the video PID, which waits for room in the PID's
///   transport buffer (H.222.0 §2.4.2.3: every packet of the PID enters TBn whole, an
///   adaptation-only one too). TBn holds at most 512 bytes, so room for 188 comes within
///   the time TBn takes to drain 188 bytes at Rx.
pub(crate) fn pcr_lead(slot: u64, programs: u64, tb_wait: u64) -> (lead: u64)
    ensures
        lead == c::min((programs + 1) * slot + tb_wait, u64::MAX as int),
{
    proof {
        assert((programs + 1) * slot <= 0x1_0000_0000_0000_0000 * 0xffff_ffff_ffff_ffff)
            by (nonlinear_arith)
            requires
                0 <= programs <= 0xffff_ffff_ffff_ffff,
                0 <= slot <= 0xffff_ffff_ffff_ffff,
        ;
    }
    let l: u128 = (programs as u128 + 1) * slot as u128 + tb_wait as u128;
    if l > u64::MAX as u128 {
        u64::MAX
    } else {
        l as u64
    }
}

/// Whether a program's PCR is due in the slot whose PCR would be `this`
/// (`SlotClock::pcr_stc`, the time of the byte with the last bit of the PCR base), `last`
/// being the value of its last PCR: when it would be more than `interval` after the last
/// if it went `lead` later ([`pcr_lead`]).
///
/// The blind contract (`c::pcr_decision_ok`, H.222.0 §2.7.2: "the time interval between the
/// bytes containing the last bit of program_clock_reference_base fields in successive
/// occurrences of the PCRs … shall be less than or equal to 0.1 s"): if the PCR would be
/// more than 0.1 s after the last when it goes after the `ahead` programs whose PCR goes
/// first and a slot later, it is due now. It holds for every `interval` `Mux::new` accepts
/// (at most 100 ms) at every carrier rate, with a `lead` of at least those slots.
///
/// Before 2026-12-02 the test was `now + slot + 64 >= last + interval` on slot starts: the
/// 64 ticks stood for the PCR's place in its packet, 80 bits, which are more than 64 ticks
/// below 33.75 Mbit/s; and nothing was allowed for the other programs or for TBn.
fn pcr_due(
    this: u64,
    last: u64,
    interval: u64,
    lead: u64,
    Ghost(ahead): Ghost<int>,
    Ghost(slot): Ghost<int>,
) -> (due: bool)
    requires
        0 < interval <= 2_700_000,
        0 <= ahead,
        0 <= slot,
        lead >= (ahead + 1) * slot,
    ensures
        due == (this + lead > last + interval),
        c::pcr_decision_ok(last as int, this as int, ahead, slot, due),
{
    this as u128 + lead as u128 > last as u128 + interval as u128
}

/// The transport packets of a PES packet of `pes` bytes (its header counted) whose packets
/// carry `fields` bytes of adaptation fields besides.
///
/// H.222.0 §2.4.3.2: a transport packet is 188 bytes, 4 of them its header, so it carries
/// 184 bytes of the PES packet; §2.4.3.4, §2.4.3.5: the adaptation field of a PCR is 8 bytes
/// (its length, its flags, the PCR), and a packet with one carries 176. So the PES packet
/// takes no fewer than `pes / 184` packets and, whatever PCRs the mux puts on them, no more
/// than `pes / 176` (both rounded up): `c::pes_packets_ok`. Within those it is the packets
/// of `pes + fields` bytes.
fn pes_packets(pes: u64, fields: u64) -> (k: u64)
    ensures
        c::pes_packets_ok(pes as int, k as int),
        k == c::min(c::ceil_div(pes + fields, 184), c::ceil_div(pes as int, 176)),
{
    let all: u128 = pes as u128 + fields as u128;
    let with = div_ceil(all, 184);
    let worst = div_ceil(pes as u128, 176);
    if with <= worst {
        with as u64
    } else {
        worst as u64
    }
}

/// Whether an access unit at the head of its queue is late for its decoding time `dts`, in
/// the slot at `now` (`Mux::video`), and the ticks its delivery needs. `k` is its packets
/// ([`pes_packets`]), `slot` the ticks of a slot, `time_for_next` the ticks until the packet
/// after its last (the first of the PES after it) may start at the stream's delivery rate
/// (`Tokens::time_for` of `k + 1` packets), `wait` the ticks that packet may wait for a slot
/// once it has its token ([`LATE_WAIT_SLOTS`]).
///
/// The blind contract (`c::late_decision_ok`; H.222.0 §2.4.2.6, "EBn shall not underflow":
/// every byte of the access unit is in EBn at its decoding time; SPEC §6.6: the first packet
/// of the PES after it leaves by that time too, or the PID runs dry), both directions:
/// - it MUST be dropped when it cannot arrive even with every slot from here
///   (`now + k × slot > dts`);
/// - it MUST NOT be dropped when at its rate it has arrived and the PES after it may start
///   by `dts`: that packet may start `time_for_next` from now, no packet goes faster than
///   one a slot, and it has its slot within `wait`
///   (`now + max(time_for_next, k × slot) + wait <= dts`).
///
/// Between the two the body keeps what the count before 2026-12-02 kept: `k_worst` packets
/// (176 bytes each, as if every packet carried a PCR, and one more) that may have gone
/// `time_for_worst` from now. That count has no `wait`, and for an access unit of a few
/// packets it is the shorter of the two: the planners that mirror the mux still plan with
/// it (`tb_passthrough::delivery`, the x264 size cap), and the mux drops nothing they keep.
/// So the ticks needed are the lesser of the two counts, which is at least `k` slots.
///
/// Before 2026-12-02 that count was the only one, and this function was checked in the
/// first direction only: a picture that needed 96 % of the time it had was dropped, with
/// the pictures after it up to the next key frame.
#[allow(clippy::too_many_arguments, reason = "the two counts of one decision")]
fn late(
    now: u64,
    k: u64,
    k_worst: u64,
    slot: u64,
    time_for_next: u64,
    time_for_worst: u64,
    wait: u64,
    dts: u64,
) -> (r: (bool, u64))
    requires
        k_worst >= k,
    ensures
        c::late_decision_ok(
            now as int,
            k as int,
            slot as int,
            time_for_next as int,
            wait as int,
            dts as int,
            r.0,
        ),
        r.1 == c::min(
            c::min(
                c::max(time_for_next as int, k * slot) + wait,
                c::max(time_for_worst as int, k_worst * slot),
            ),
            u64::MAX as int,
        ),
{
    proof {
        assert(k_worst * slot <= 0xffff_ffff_ffff_ffff * 0xffff_ffff_ffff_ffff) by (nonlinear_arith)
            requires
                0 <= k_worst <= 0xffff_ffff_ffff_ffff,
                0 <= slot <= 0xffff_ffff_ffff_ffff,
        ;
        assert(k * slot <= k_worst * slot) by (nonlinear_arith)
            requires
                0 <= k <= k_worst,
                0 <= slot,
        ;
    }
    let every: u128 = k as u128 * slot as u128;
    let at_rate: u128 = time_for_next as u128;
    // (below 2^128 − 2^65 + 1 + 2^64, and `now` more is below 2^128)
    let counted = (if at_rate >= every { at_rate } else { every }) + wait as u128;
    let every_worst: u128 = k_worst as u128 * slot as u128;
    let at_rate_worst: u128 = time_for_worst as u128;
    let worst = if at_rate_worst >= every_worst { at_rate_worst } else { every_worst };
    let needs = if counted <= worst { counted } else { worst };
    let dropped = now as u128 + needs > dts as u128;
    (dropped, if needs > u64::MAX as u128 { u64::MAX } else { needs as u64 })
}

} // verus!

/// The slots the lateness test ([`late`]) leaves between the time the first packet of the
/// next PES has its token and the access unit's decoding time: 1.2 ms at 38.8 Mbit/s. That
/// packet goes in the first slot after its token (one slot), and the classes above video
/// may hold slots just then: a full burst of tables is 16 packets back to back
/// (`crate::carousel`), and audio and the other programs' PCRs take theirs. A stream that
/// is owed keeps its credit while it waits (SPEC §6.3), so only the slots lost at the very
/// end count. An allowance, not a bound: the audio of many programs due together can hold
/// more (SPEC §6.6).
const LATE_WAIT_SLOTS: u64 = 32;

/// The header of an audio PES packet with a PTS, bytes (H.222.0 §2.4.3.6).
const AUDIO_PES_HEADER: u64 = 14;

/// The header of a video PES packet with a PTS and a DTS, bytes (H.222.0 §2.4.3.6; 14 when
/// the DTS is the PTS and is left out).
const PES_HEADER: u64 = 19;

/// The packets the PES packet of `pes` bytes at the head of a queue takes, and the ticks
/// from `now` until the packet after them (the first of the next PES) may start at the
/// stream's rate (`tokens`, with the credit it holds), for the lateness test ([`late`]).
///
/// The packets depend on the PCRs they carry (8 bytes each, [`pes_packets`]), and those on
/// the time the delivery takes: one on the first packet (a key frame's, or one that is due)
/// and one each `pcr_gap` ticks after (the least two PCRs of a program are apart), and 2
/// bytes for `elementary_stream_priority_indicator` alone, counted as a PCR. At 6 Mbit/s
/// and 30 ms that is one packet in 120, so the count settles in a round or two; where it
/// does not (a rate of a few kbit/s), every packet is taken to carry one.
fn packets_at_rate(tokens: &mut Tokens, now: u64, pes: u64, slot: u64, pcr_gap: u64) -> (u64, u64) {
    let mut k = pes_packets(pes, 0);
    for _ in 0..8 {
        let t = tokens.time_for(now, k.saturating_add(1));
        let span = t.max(k.saturating_mul(slot));
        let pcrs = (span / pcr_gap.max(1)).saturating_add(2);
        let with = pes_packets(pes, pcrs.saturating_mul(8));
        if with <= k {
            return (k, t);
        }
        k = with;
    }
    let k = pes_packets(pes, u64::MAX);
    (k, tokens.time_for(now, k.saturating_add(1)))
}

/// How long before the largest DTS already sent on a video PID the next PES's first byte has
/// left the mux at the latest, 27 MHz ticks: 66.7 ms, two frame periods at 29.97 Hz (the
/// longest frame period on this plant; four at 59.94 Hz).
///
/// The modulator drops the carrier when that first byte comes after the DTS by more than a
/// slack of its own, measured at 121.7 ms for streams well under their rate and about 0 for a
/// stream at its cap (SPEC §10.5), so 0 must be assumed. The margin keeps a whole picture of
/// the stream's own cadence between the deadline and the box's edge, for what this side
/// cannot see: the box retimes the PCR, its own packets delay ours (by up to 1.7 ms a second
/// before `ts_rate` had room, §10.5), and the network jitters. It costs nothing in steady
/// state: our encoders' access units enter about D (229 to 500 ms) before their DTS. A
/// repeat is made only when no access unit may start by then.
pub const VIDEO_DRY_MARGIN: u64 = 2 * 900_900;

/// How long before its deadline ([`VIDEO_DRY_MARGIN`]) a video PID with no PES in progress
/// becomes urgent, 27 MHz ticks: 10 ms. Urgent, its first packet waits only for the PCR
/// class (one packet per program due, a few slots), the other urgent PIDs (one packet each),
/// and its transport buffer models: TBn takes a packet within 512 bytes at Rx (0.35 ms at
/// 12 Mbit/s), MBn within 184 bytes at Rbx, and for an access unit (not a repeat) one token,
/// which an idle PID's bucket holds (a packet at 1 Mbit/s takes 1.5 ms). At 38.6 Mbit/s a slot
/// is 39 µs, so 10 ms is over 250 slots.
pub const URGENT_WINDOW: u64 = 10 * MS;

/// How far ahead of the slot it starts in a repeat's DTS is at least: its few packets arrive
/// before it is decoded.
const REPEAT_AHEAD: u64 = 2 * MS;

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
    /// 12,896 for E-AC-3 (A/52 Annex G §G3.6.1). A frame takes its bytes and the 14 of its
    /// PES header of it, from its first packet to its PTS (H.222.0 §2.4.2.3: "Bytes which
    /// are part of the PES packet header or its contents are delivered to the main buffer
    /// Bn"; the headers "are removed simultaneously with the removal of the access unit").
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

/// A program's identity in a mux, given by the caller: every call names a program by it,
/// never by a place in a list, so a program added or removed cannot be confused with another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProgramKey(pub u32);

impl std::fmt::Display for ProgramKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "#{}", self.0)
    }
}

/// One program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramConfig {
    /// Its identity in the mux.
    pub key: ProgramKey,
    /// Its program number (to find its PMT in table sets).
    pub number: u16,
    /// Video.
    pub video: VideoConfig,
    /// Audio streams.
    pub audio: Vec<AudioConfig>,
    /// PCR interval, ticks (SPEC §6.3: 30 ms; at most 100 ms, and at least
    /// [`min_pcr_interval`]). The most between two PCRs on the wire (H.222.0 §2.7.2).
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
    /// A program key or a program number is used twice.
    #[error("program {0} given twice (its key or its number)")]
    Program(ProgramKey),
    /// The PCR interval is zero or above 100 ms (Rec. §2.7.2).
    #[error("PCR interval must be in (0, 100 ms]")]
    PcrInterval,
    /// The PCR interval `.0` (ticks) is shorter than the carrier keeps with its programs:
    /// at least `.1` ([`min_pcr_interval`]).
    #[error("PCR interval {0} ticks is shorter than the carrier keeps: at least {1} ticks")]
    PcrIntervalShort(u64, u64),
    /// The video delivery rates exceed the carrier rate.
    #[error("video rates {0} bit/s exceed the carrier rate {1} bit/s")]
    Overbooked(u64, u64),
    /// A rate is zero.
    #[error("zero rate")]
    ZeroRate,
    /// The buffer delay D is longer than the codec allows (1 s for MPEG-2, 10 s for H.264).
    #[error("buffer delay {0} ticks is longer than the codec allows")]
    BufferDelay(u64),
    /// The tables given to announce a program are not its PAT and its PMT.
    #[error("the tables do not announce program {0}")]
    Announce(ProgramKey),
}

/// The shortest PCR interval a carrier at `rate` with `programs` programs keeps on the wire
/// for a program whose video transport buffer drains at `rx_bps`, 27 MHz ticks: twice the
/// time its PCR may wait once it is due (a slot, a slot for each other program's PCR, and
/// the room in TBn; `Mux::pcr`).
///
/// The mux aims inside the interval: a PCR is due that much before the interval ends, so
/// the gaps on the wire are between the interval less that time and the interval. With an
/// interval of less than twice that time the PCRs would take the carrier, and [`Mux::new`]
/// refuses it ([`ConfigError::PcrIntervalShort`]): 0.7 ms for six MP@HL programs at 38.8
/// Mbit/s, 21 ms for six at 1 Mbit/s.
pub fn min_pcr_interval(rate: TsRate, programs: usize, rx_bps: u64) -> u64 {
    let slot = SlotClock::new(rate, Stc(0)).slot_ticks();
    pcr_lead(slot, programs as u64, SlotClock::ticks_for(1, rx_bps)).saturating_mul(2)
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
    /// The rate its delivery was planned at, transport bit/s: a passed-through stream's group
    /// (SPEC §9.4, "Pacing"). The mux sends it at the lesser of this and the program's rate
    /// ([`Mux::set_video_rate`]), so it leaves as planned whatever the grant does: a grant
    /// raised for the encoder that follows a passed stream does not hurry the passed
    /// stream's last access units into the decoder's buffer. `None`: the program's rate.
    pub max_bps: Option<u64>,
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
    /// when it reaches the head. A rate set while the access unit waits in the queue
    /// ([`Mux::set_video_rate`]) is newer, and replaces this one; the caller gives the rate of
    /// the time it queues the access unit, not of the time it decided the switch.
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
    /// The new stream's first byte enters exactly this long (ticks) before the largest DTS
    /// sent on the PID before it, the old stream's last: [`VideoReconfig::not_before`] is
    /// then that time (an experiment's overlap of the two streams, GUIDE §13; never in
    /// production). The caller makes the first access unit's `DTS − D` no later; where it is
    /// later, the access unit enters then. `None`: [`VideoReconfig::not_before`] as given.
    pub before_last: Option<u64>,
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
            before_last: None,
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
    /// Its audio track on PID `.0`.
    Audio(Pid),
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
    /// An audio stream added on a PID the program has already.
    #[error("the program has a stream on that PID")]
    Exists,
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
    /// Audio frames left out at a start because they are presented before the program's
    /// first picture (a video-first start, [`StartOrder::VideoFirst`]).
    pub audio_before_video: u64,
    /// Video access units fully sent.
    pub video_aus: u64,
    /// Audio frames fully sent.
    pub audio_aus: u64,
    /// Longest PCR interval, ticks: `None` until two PCRs were sent.
    pub max_pcr_gap: Option<u64>,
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
    /// Repeats of the last picture sent in place of an access unit, by cause.
    pub repeats: RepeatCounts,
    /// Times a repeat was due and the stream's syntax allowed none (the PID then went dry).
    pub repeats_refused: u64,
    /// Slots in which a repeat was due while the access unit at the head of the queue had its PMT
    /// switch on its way (a video PMT switch, SPEC §7.8): the old stream's repeat would have
    /// gone under the new PMT, so the access unit waited for the switch instead.
    pub repeats_held_for_switch: u64,
    /// Access units dropped after repeats until one that resets the stream (a key frame or a
    /// new stream), or because they could no longer follow the repeats sent.
    pub resync_dropped: u64,
    /// End codes moved from the end of a stream to the start of the next one.
    pub end_codes_moved: u64,
    /// The largest `dry` of a video PES so far: the slot of its first packet less the largest
    /// DTS sent before it on the PID, ticks (negative: that much before).
    pub dry_max: Option<i64>,
    /// Video PES whose `dry` was above `−VIDEO_DRY_MARGIN`.
    pub dry_over: u64,
}

/// Repeats sent, by why no access unit could start by the deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RepeatCounts {
    /// The queue was empty: the encoder or the passed stream had not delivered.
    pub missing: u64,
    /// The next access unit may not enter the buffers yet (its `DTS − D`, a new stream's
    /// `not_before`, its PMT switch).
    pub waiting: u64,
    /// The next access unit was dropped as late.
    pub late: u64,
    /// Access units were being dropped up to one that resets the stream.
    pub resync: u64,
}

impl RepeatCounts {
    /// All of them.
    pub fn total(&self) -> u64 {
        self.missing + self.waiting + self.late + self.resync
    }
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
    /// The program.
    pub program: ProgramKey,
    /// Its program number.
    pub number: u16,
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
    /// The first slot produced.
    pub first_slot: Option<u64>,
    /// The slot of the first video PES's first packet (a picture of any program).
    pub first_video_slot: Option<u64>,
}

/// An access unit in a queue, and the PMT switches it starts, in order (ids in its program's
/// `changes`). It starts more than one only when switches given for its stream found no
/// access unit before it (one refused, or given up as late): each still takes effect, one
/// after the other before it, so the PMT's version on air steps by one at every switch.
struct Queued<T> {
    au: T,
    switch: Vec<u64>,
    /// A repeat the mux made (video): it may go at once, whatever the stream's D.
    repeat: bool,
    /// An access unit pushed before it was refused (video): it waits for a key frame.
    lost_before: bool,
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
        /// Other tables that change with it (a video entry's MGT and CVCT), sent right after
        /// it; a table set's tables of their kinds wait for the switch.
        also: Vec<Table>,
        /// Tables sent at once before it and valid before its access unit goes (a new
        /// program's PAT, [`Mux::add_program`]); a table set's tables of their kinds wait.
        lead: Vec<Table>,
        /// The caller's tag, reported by [`Mux::take_done`] once the switch has taken effect.
        tag: Option<u64>,
    },
    /// A table set's PMT that came after a switch still waiting.
    Set(Table),
}

/// Applies the table sets' tables at the front of `changes`: no switch is waiting before
/// them. A kept-back MGT or CVCT with a later version still queued behind it (in a set, or
/// with a switch's PMT) is sent at once
/// (`now`), so its version airs: the table thread stamped it, and a version steps by one per
/// change (A/65 §6.2).
fn settle(changes: &mut VecDeque<PmtChange>, carousel: &mut Carousel, now: u64) {
    while matches!(changes.front(), Some(PmtChange::Set(_))) {
        if let Some(PmtChange::Set(t)) = changes.pop_front() {
            // (a later set, or a later switch that sends the same table with its PMT)
            let same = |x: &Table| x.pid == t.pid && x.kind == t.kind;
            let later = changes.iter().any(|c| match c {
                PmtChange::Set(x) => same(x),
                PmtChange::Switch { also, lead, .. } => also.iter().chain(lead).any(same),
            });
            if later && !matches!(t.kind, TableKind::Pmt(_)) {
                carousel.send_now(&t, now);
            } else {
                carousel.replace(&t);
            }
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
    settle(changes, carousel, now);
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
        table,
        sent,
        valid,
        also,
        lead,
        ..
    }) = changes.get_mut(pos)
    else {
        return false;
    };
    if !*sent {
        *sent = true;
        // (a new program's PAT first: a receiver finds the PMT through it)
        for t in lead.iter() {
            carousel.switch(t, now);
        }
        if carousel.switch(table, now) {
            for t in also.iter() {
                carousel.send_now(t, now);
            }
            return false;
        }
        // Without a table set yet there is no PMT to switch: nothing to wait for.
        *valid = Some(0);
    }
    if valid.is_none() {
        // (valid once the PMT and every table sent before it are)
        let all: Option<Vec<u64>> = std::iter::once(table.pid)
            .chain(lead.iter().map(|t| t.pid))
            .map(|pid| carousel.switch_valid_at(pid))
            .collect();
        *valid = all.map(|v| v.into_iter().max().unwrap_or(0));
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
    (stats, done): (&mut ProgramStats, &mut Vec<u64>),
    list: &mut Vec<u64>,
    now: u64,
    slot: u64,
) -> bool {
    while list.len() > 1 {
        let s = list[0];
        if !switch_valid(changes, carousel, s, now, slot) {
            return false;
        }
        switch_done(changes, carousel, (stats, done), s, now);
        list.remove(0);
    }
    list.first()
        .is_none_or(|&s| switch_valid(changes, carousel, s, now, slot))
}

/// Some switch of `list` (the switches an access unit starts) has been given to the carousel
/// and has not taken effect.
fn switch_sent(changes: &VecDeque<PmtChange>, list: &[u64]) -> bool {
    changes
        .iter()
        .any(|c| matches!(c, PmtChange::Switch { id, sent: true, .. } if list.contains(id)))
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
    (stats, done): (&mut ProgramStats, &mut Vec<u64>),
    s: u64,
    now: u64,
) {
    let pos = changes
        .iter()
        .position(|c| matches!(c, PmtChange::Switch { id, .. } if *id == s));
    if let Some(PmtChange::Switch { ready, tag, .. }) = pos.and_then(|k| changes.remove(k)) {
        done.extend(tag);
        stats.pmt_switches += 1;
        if let Some(r) = ready {
            stats.max_switch_wait = stats.max_switch_wait.max(now.saturating_sub(r));
        }
    }
    settle(changes, carousel, now);
}

/// Keeps a complete switch report, the oldest given up beyond [`SWITCH_REPORTS_MAX`].
/// Runs the token bucket at the rate an access unit is delivered at: the program's rate
/// `grant`, or the access unit's planned rate `cap` if that is less ([`VideoAu::max_bps`]).
fn pace(tokens: &mut Tokens, grant: u64, cap: Option<u64>, now: u64) {
    let r = cap.filter(|&c| c > 0).map_or(grant, |c| c.min(grant));
    if tokens.rate() != r {
        tokens.set_rate(now, r);
    }
}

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
    /// The length of its PES header (what MBn discards).
    header: usize,
    /// Its planned rate ([`VideoAu::max_bps`]).
    max_bps: Option<u64>,
}

struct VideoState {
    cfg: VideoConfig,
    queue: VecDeque<Queued<VideoAu>>,
    /// PMT switches for the next access unit pushed.
    next_switch: Vec<u64>,
    cur: Option<CurVideo>,
    cc: Cc,
    tb: Leaky,
    /// MBn and the EBn it leaks into (`LeakMb`), fed with each packet's PES payload when it
    /// enters TBn: never emptier than the real MBn.
    mb: Option<LeakMb>,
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
    /// What the stream's syntax says, as it was sent: for repeats.
    tracker: Tracker,
    /// The largest DTS and PTS sent (the DTS of the last PES started).
    sent_dts: Option<u64>,
    sent_pts: u64,
    /// Repeats were sent: the stream goes on only at an access unit that resets it.
    resync: bool,
    /// An end code taken off the stream's last access unit, for the next sequence's first.
    owed_end: Option<[u8; 4]>,
    /// The head of the queue is sure to start in time: an end code was kept for it.
    committed: bool,
    /// The access unit at the head starts a new stream (its parameters were applied).
    fresh: bool,
    /// The guarantee is on ([`Mux::set_dry_guard`]) and the stream has not ended
    /// ([`Mux::end_video`]).
    guard: bool,
    ending: bool,
    /// The `sent_dts` for which a repeat was refused (counted once).
    refused_for: Option<u64>,
    /// The largest `dry` since [`Mux::take_dry`] was last called, ticks.
    window_dry: Option<i64>,
    /// An access unit was refused since the last one queued.
    lost: bool,
    /// The `dry` of the PES of access units with a planned rate ([`VideoAu::max_bps`], a
    /// passed-through stream's) and of the others, repeats left out, since
    /// [`Mux::take_dry_histograms`] was last called.
    dry_hist: [DryHistogram; 2],
}

struct AudioState {
    cfg: AudioConfig,
    queue: VecDeque<Queued<AudioAu>>,
    /// PMT switches for the next access unit pushed.
    next_switch: Vec<u64>,
    cur: Option<(Cursor<Vec<u8>>, Stc)>,
    cc: Cc,
    tb: Leaky,
    /// Frames in the decoder's buffer model: (removal time, bytes of the frame and its PES
    /// header).
    held: VecDeque<(u64, u64)>,
    last_pts: Option<Stc>,
    /// The PMT switch that takes the stream off its program once its last frame has gone
    /// ([`Mux::end_audio`]): it takes no more frames.
    ending: Option<u64>,
    /// That switch is done: the stream goes at the next slot.
    ended: bool,
    /// Its last frame has been given ([`Mux::audio_done`]): it takes no more.
    closed: bool,
    /// No frame has gone yet ([`Mux::add_audio`]): the PMT that lists it waits for its first
    /// frame's window ([`AudioConfig::lead`]), or the PID would be listed with no PES for up
    /// to the time its first frame was queued ahead.
    fresh: bool,
}

struct ProgramState {
    key: ProgramKey,
    number: u16,
    pcr_interval: u64,
    /// Changes of its PMT not yet in effect, in order (SPEC §7.8).
    changes: VecDeque<PmtChange>,
    video: VideoState,
    audio: Vec<AudioState>,
    /// The continuity counters of the audio PIDs taken off ([`Mux::end_audio`]): a stream
    /// started again on one of them goes on from it (H.222.0 §2.4.3.3).
    retired: Vec<(Pid, Cc)>,
    stats: ProgramStats,
    /// The switch that announces a program added while running ([`Mux::add_program`]): until
    /// it has taken effect the program sends nothing.
    announce: Option<u64>,
    /// A removal asked for ([`Mux::remove_program`]).
    removal: Option<Removal>,
    /// Tags of its changes that have taken effect ([`Mux::take_done`]).
    done: Vec<u64>,
    /// Its PMT's PID, once a table set has named it.
    pmt_pid: Option<Pid>,
    /// Its PMT's first packet has gone (or goes with its announcement): with a preamble
    /// ([`Mux::hold_streams`]) its PCR waits for it.
    pmt_sent: bool,
    /// The order of its own streams' start, for a program added to a running carrier
    /// ([`Mux::set_start_order`]): the order and its bound (STC, set once it is announced).
    /// `None`: none (the carrier's start orders it, or it has begun).
    gate: Option<(StartOrder, Option<u64>)>,
    /// When its video's first packet went (STC), and that access unit's PTS.
    video_began: Option<(u64, u64)>,
    /// When its audio's first packet went (STC).
    audio_began: Option<u64>,
    /// Its audio starts at its first frame presented no earlier than its first picture.
    trim_audio: bool,
}

/// A program being taken off ([`Mux::remove_program`]).
struct Removal {
    /// The id of its change (in the program's `changes`, so table sets given after it wait).
    id: u64,
    /// When it was asked for, STC.
    at: u64,
    /// Its tables have been given to the carousel: the program goes once the PAT without it
    /// has been sent whole (its PCR goes on until then, as its PMT says it does).
    sent: bool,
    /// Its tag ([`Mux::tag_last`]), reported when the program has gone.
    tag: Option<u64>,
}

/// How long a program being taken off waits at most for the end of its audio streams
/// ([`Mux::audio_done`]) once it was asked for, ticks: 1 s more than its video takes. Frames
/// come at most Δ ahead of their time and end within a frame of the video's last picture; a
/// stream whose end never comes holds the carrier's later table changes no longer than this.
const REMOVAL_AUDIO_WAIT: u64 = STC_HZ;

impl ProgramState {
    /// A program of `p` at STC `t0`; its PIDs go on from the continuity counters in `ccs`.
    fn new(p: &ProgramConfig, t0: u64, token_depth: u64, ccs: &[(Pid, Cc)]) -> Self {
        let cc = |pid: Pid| {
            ccs.iter()
                .find(|(x, _)| *x == pid)
                .map_or(Cc::new(0), |(_, c)| *c)
        };
        ProgramState {
            gate: None,
            video_began: None,
            audio_began: None,
            trim_audio: false,
            key: p.key,
            number: p.number,
            pcr_interval: p.pcr_interval,
            changes: VecDeque::new(),
            video: VideoState {
                cfg: p.video.clone(),
                queue: VecDeque::new(),
                next_switch: Vec::new(),
                cur: None,
                cc: cc(p.video.pid),
                tb: Leaky::new(512, p.video.rx_bps, t0),
                mb: p.video.mb.map(|m| {
                    LeakMb::new(m.bytes, m.rbx_bps, m.eb_bytes, t0).within(m.within_bytes)
                }),
                tokens: Tokens::new(p.video.rate_bps, token_depth.max(1), t0),
                last_pcr: None,
                dropping: false,
                last_dts: None,
                model_end: 0,
                not_before: 0,
                recent: VecDeque::new(),
                switch: None,
                window_margin: None,
                tracker: Tracker::new(p.video.codec),
                sent_dts: None,
                sent_pts: 0,
                resync: false,
                owed_end: None,
                committed: false,
                fresh: false,
                guard: true,
                ending: false,
                refused_for: None,
                window_dry: None,
                lost: false,
                dry_hist: Default::default(),
            },
            audio: p
                .audio
                .iter()
                .map(|a| AudioState {
                    cfg: a.clone(),
                    queue: VecDeque::new(),
                    next_switch: Vec::new(),
                    cur: None,
                    cc: cc(a.pid),
                    // Rx for audio, Rec. §2.4.2.3 (p.15): AC-3 and E-AC-3 alike.
                    tb: Leaky::new(512, 2_000_000, t0),
                    held: VecDeque::new(),
                    last_pts: None,
                    ending: None,
                    ended: false,
                    fresh: false,
                    closed: false,
                })
                .collect(),
            retired: Vec::new(),
            stats: ProgramStats::default(),
            announce: None,
            removal: None,
            done: Vec::new(),
            pmt_pid: None,
            pmt_sent: false,
        }
    }

    /// Its announcement ([`Mux::add_program`]) has not taken effect: it sends nothing.
    fn unannounced(&self) -> bool {
        self.announce.is_some_and(|a| {
            self.changes
                .iter()
                .any(|c| matches!(c, PmtChange::Switch { id, .. } if *id == a))
        })
    }

    /// Every byte of its streams has gone, and its audio has ended (or waited long enough):
    /// a removal may take effect.
    fn drained(&self, now: u64) -> bool {
        let Some(r) = self.removal.as_ref().filter(|r| !r.sent) else {
            return false;
        };
        let video = self.video.queue.is_empty() && self.video.cur.is_none();
        let audio = self
            .audio
            .iter()
            .all(|a| a.queue.is_empty() && a.cur.is_none());
        let ended = self.audio.iter().all(|a| a.closed || a.ending.is_some())
            || now >= r.at + REMOVAL_AUDIO_WAIT;
        video && audio && ended
    }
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
    /// The video token buckets' depth, packets (for programs added later).
    token_depth: u64,
    /// The continuity counters of the PIDs of programs taken off: a program that takes one
    /// of them again goes on from it (H.222.0 §2.4.3.3).
    retired: Vec<(Pid, Cc)>,
    /// Tags of the removals that have taken effect ([`Mux::take_done`]).
    done: Vec<u64>,
    /// No audio packet before this STC ([`Mux::hold_streams`]); 0 for none.
    streams_from: u64,
    /// No video packet before this STC ([`Mux::hold_streams_split`]); 0 for none.
    video_from: u64,
    /// A program's PCR waits for its PMT ([`Mux::hold_streams`]).
    pcr_after_pmt: bool,
    /// The order of the carrier's start and its bound (STC), until it is done
    /// ([`Mux::set_start_order`]).
    start: Option<(StartOrder, u64)>,
    /// The order a program added later starts its streams in.
    order: StartOrder,
    /// When the carrier's first audio packet went (STC).
    first_audio: Option<u64>,
}

/// The order in which a carrier's streams begin at its start, and a program's added to a
/// running carrier (SPEC §5.6; [`Mux::set_start_order`]). The modulator of this plant
/// re-buffers its output about 150 ms after the first audio packet it sees; a video stream
/// that begins after that re-buffer makes a second one. So video goes first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartOrder {
    /// No audio packet before the video of every program (of the carrier at its start; of
    /// the program, for one added) has sent its first packet, and `lead` ticks after the
    /// last of those; each program's audio then begins at its first frame presented no
    /// earlier than its first picture (lip sync from the first frame). The default, `lead`
    /// 0.
    VideoFirst {
        /// Ticks from the video's first packets to the audio.
        lead: u64,
    },
    /// No video packet before `lead` ticks after the first audio packet (of the carrier; of
    /// the program, for one added). An experiment's (GUIDE §13).
    AudioFirst {
        /// Ticks from the first audio packet to the video.
        lead: u64,
    },
}

impl Default for StartOrder {
    fn default() -> Self {
        StartOrder::VideoFirst { lead: 0 }
    }
}

/// How long a program added to a running carrier waits, after it is announced and its
/// first access unit may enter (`DTS − D`), for the stream its other stream waits for
/// ([`StartOrder`]); then that one goes anyway (an encoder that delivers nothing does not
/// hold its program's sound for ever).
pub const START_BOUND: u64 = STC_HZ;

fn find_mut(programs: &mut [ProgramState], key: ProgramKey) -> Option<&mut ProgramState> {
    programs.iter_mut().find(|p| p.key == key)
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
        for (k, p) in cfg.programs.iter().enumerate() {
            if cfg.programs[..k]
                .iter()
                .any(|o| o.key == p.key || o.number == p.number)
            {
                return Err(ConfigError::Program(p.key));
            }
            if p.pcr_interval == 0 || p.pcr_interval > 100 * MS {
                return Err(ConfigError::PcrInterval);
            }
            if p.video.rate_bps == 0
                || p.video.rx_bps == 0
                || p.video.mb.is_some_and(|m| m.rbx_bps == 0)
            {
                return Err(ConfigError::ZeroRate);
            }
            let least = min_pcr_interval(cfg.rate, cfg.programs.len(), p.video.rx_bps);
            if p.pcr_interval < least {
                return Err(ConfigError::PcrIntervalShort(p.pcr_interval, least));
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
            .map(|p| ProgramState::new(p, t0, cfg.token_depth, &[]))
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
            token_depth: cfg.token_depth,
            retired: Vec::new(),
            done: Vec::new(),
            streams_from: 0,
            video_from: 0,
            start: None,
            order: StartOrder::default(),
            first_audio: None,
            pcr_after_pmt: false,
        })
    }

    fn program(&self, key: ProgramKey) -> Option<&ProgramState> {
        self.programs.iter().find(|p| p.key == key)
    }

    /// The program number of the program `key`.
    pub fn program_number(&self, key: ProgramKey) -> Option<u16> {
        self.program(key).map(|p| p.number)
    }

    /// The programs' keys, in the order they were given.
    pub fn programs(&self) -> impl Iterator<Item = ProgramKey> + '_ {
        self.programs.iter().map(|p| p.key)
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
    pub fn program_stats(&self, key: ProgramKey) -> Option<ProgramStats> {
        self.program(key).map(|p| p.stats)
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

    /// The budget of all tables as the carousel runs it now, bit/s of transport packets:
    /// [`crate::carousel::TABLE_BUDGET_BPS`], or more when the base tables (PAT, PMTs, MGT,
    /// CVCT, STT, RRT) need more to keep their intervals ([`crate::carousel::budget_for`]).
    /// A carrier's plan that set aside less has been given tables it did not count.
    pub fn table_budget_bps(&self) -> u64 {
        self.carousel.budget_bps()
    }

    /// What the base tables need at their periods, bit/s of transport packets.
    pub fn table_base_demand_bps(&self) -> u64 {
        self.carousel.base_demand_bps()
    }

    /// Replaces the tables (atomically at section boundaries). The PMT of a program with a
    /// switch still waiting ([`Mux::pmt_at`]) is not replaced now: it takes effect after the
    /// switch, as it was given after it.
    pub fn set_tables(&mut self, set: &TableSet) {
        let now = self.clock.stc(self.slot).0;
        for p in self.programs.iter_mut() {
            if let Some(t) = set.tables.iter().find(|t| {
                tb_psip::lineup::ProgramNumber::new(p.number)
                    .is_some_and(|n| t.kind == TableKind::Pmt(n))
            }) {
                p.pmt_pid = Some(t.pid);
            }
        }
        let numbers: Vec<u16> = self.programs.iter().map(|p| p.number).collect();
        let mut waiting: Vec<(Pid, TableKind)> = Vec::new();
        for p in self.programs.iter_mut() {
            settle(&mut p.changes, &mut self.carousel, now);
        }
        for t in &set.tables {
            // a program's PMT, or a table a waiting switch sends with its PMT
            let Some(p) = self.programs.iter_mut().find(|p| {
                !p.changes.is_empty()
                    && (t.kind
                        == tb_psip::lineup::ProgramNumber::new(p.number)
                            .map_or(TableKind::Pat, TableKind::Pmt)
                        || p.changes.iter().any(|c| {
                            matches!(c, PmtChange::Switch { also, lead, .. }
                                if also.iter().chain(lead).any(|a| a.pid == t.pid && a.kind == t.kind))
                        }))
            }) else {
                continue;
            };
            // (the sets after the last switch: one of the same table is replaced)
            let tail = p
                .changes
                .iter()
                .rposition(|c| matches!(c, PmtChange::Switch { .. }))
                .map_or(0, |i| i + 1);
            // (a kept table of another version stays: its version airs before this one's)
            match p.changes.iter_mut().skip(tail).find_map(|c| match c {
                PmtChange::Set(x)
                    if x.pid == t.pid
                        && x.kind == t.kind
                        && (x.version == t.version || matches!(t.kind, TableKind::Pmt(_))) =>
                {
                    Some(x)
                }
                _ => None,
            }) {
                Some(x) => *x = t.clone(),
                None => p.changes.push_back(PmtChange::Set(t.clone())),
            }
            waiting.push((t.pid, t.kind));
        }
        self.carousel.set_keeping(
            set,
            now,
            |n| numbers.iter().position(|&m| m == n),
            |pid, kind| waiting.contains(&(pid, kind)),
            // (a program the mux still has keeps its PMT: one being taken off until its last
            // byte has gone, one not yet announced as it is)
            |kind| matches!(kind, TableKind::Pmt(n) if numbers.contains(&n.get())),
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
    pub fn pmt_at(
        &mut self,
        key: ProgramKey,
        stream: Stream,
        table: Table,
    ) -> Result<(), PushError> {
        self.pmt_at_with(key, stream, table, Vec::new())
    }

    /// [`Mux::pmt_at`], with other tables that change with the PMT (its program's new
    /// streams as the MGT and the CVCT describe them, SPEC §7.8): they are sent right after
    /// the PMT, and a table set's tables of their kinds that comes while the switch waits is
    /// kept back until it is done, so the CVCT never describes the program's streams before
    /// or after the PMT does by more than the PMT's own packets.
    pub fn pmt_at_with(
        &mut self,
        key: ProgramKey,
        stream: Stream,
        table: Table,
        also: Vec<Table>,
    ) -> Result<(), PushError> {
        let p = find_mut(&mut self.programs, key).ok_or(PushError::NoStream)?;
        let ours = tb_psip::lineup::ProgramNumber::new(p.number).map(TableKind::Pmt);
        if ours != Some(table.kind) {
            return Err(PushError::NotPmt);
        }
        let next = match stream {
            Stream::Video => &mut p.video.next_switch,
            Stream::Audio(pid) => {
                &mut p
                    .audio
                    .iter_mut()
                    .find(|a| a.cfg.pid == pid)
                    .ok_or(PushError::NoStream)?
                    .next_switch
            }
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
            also,
            lead: Vec::new(),
            tag: None,
        });
        Ok(())
    }

    /// Adds an audio stream `cfg` to program `key` (a reload's new track, SPEC §13.4). It is
    /// in no PMT yet: the caller ties the PMT that lists it to its first frame
    /// ([`Mux::pmt_at`] with [`Stream::Audio`]) before pushing it, so the stream's first byte
    /// arrives under a PMT that describes it. A PID taken off before goes on with its
    /// continuity counter.
    pub fn add_audio(&mut self, key: ProgramKey, cfg: AudioConfig) -> Result<(), PushError> {
        let now = self.clock.stc(self.slot).0;
        let p = find_mut(&mut self.programs, key).ok_or(PushError::NoStream)?;
        if p.audio.iter().any(|a| a.cfg.pid == cfg.pid) {
            return Err(PushError::Exists);
        }
        let cc = match p.retired.iter().position(|(pid, _)| *pid == cfg.pid) {
            Some(k) => p.retired.remove(k).1,
            None => Cc::new(0),
        };
        p.audio.push(AudioState {
            cfg,
            queue: VecDeque::new(),
            next_switch: Vec::new(),
            cur: None,
            cc,
            tb: Leaky::new(512, 2_000_000, now),
            held: VecDeque::new(),
            last_pts: None,
            ending: None,
            ended: false,
            fresh: true,
            closed: false,
        });
        Ok(())
    }

    /// Takes the audio stream on `pid` off program `key` (a reload's removed track, SPEC
    /// §13.4): it takes no more frames; once its last frame queued has gone whole, `table`
    /// (the program's PMT without it) is sent with `also` (the MGT and CVCT that describe the
    /// same streams), in order with the program's other PMT changes, and the stream is gone.
    /// So no byte of it arrives under a PMT that does not list it.
    pub fn end_audio(
        &mut self,
        key: ProgramKey,
        pid: Pid,
        table: Table,
        also: Vec<Table>,
    ) -> Result<(), PushError> {
        let p = find_mut(&mut self.programs, key).ok_or(PushError::NoStream)?;
        let ours = tb_psip::lineup::ProgramNumber::new(p.number).map(TableKind::Pmt);
        if ours != Some(table.kind) {
            return Err(PushError::NotPmt);
        }
        let id = self.switch_ids;
        let a = p
            .audio
            .iter_mut()
            .find(|a| a.cfg.pid == pid && a.ending.is_none())
            .ok_or(PushError::NoStream)?;
        self.switch_ids += 1;
        a.ending = Some(id);
        p.changes.push_back(PmtChange::Switch {
            id,
            table,
            sent: false,
            valid: None,
            ready: None,
            also,
            lead: Vec::new(),
            tag: None,
        });
        Ok(())
    }

    /// Adds program `cfg` while the mux runs (a reload's new program, SPEC §13.4). It sends
    /// nothing until it is announced: `pmt` (its PMT, which must be the carrier's last
    /// change of it), `pat` (the PAT that lists it) and `also` (the MGT, the CVCT and the
    /// guide tables that change with it, in the order they were stamped) are tied to its
    /// first video access unit, which is a key frame (a stream starts at one). When that
    /// access unit may start, the PAT and then the PMT are sent at once and `also` right
    /// after; the access unit, the program's PCR and its audio frames wait until the PAT and
    /// the PMT are valid. A table set given meanwhile keeps its PAT and those tables back
    /// until then, as for a switch. Its PIDs go on from the continuity counters of a program
    /// taken off before. Refused, with nothing changed, as [`Mux::new`] would refuse the
    /// program among the ones the mux has (the ones being taken off count), or when the
    /// tables are not its PAT and PMT.
    pub fn add_program(
        &mut self,
        cfg: ProgramConfig,
        pat: Table,
        pmt: Table,
        also: Vec<Table>,
    ) -> Result<(), ConfigError> {
        let now = self.clock.stc(self.slot).0;
        if self
            .programs
            .iter()
            .any(|o| o.key == cfg.key || o.number == cfg.number)
        {
            return Err(ConfigError::Program(cfg.key));
        }
        if cfg.pcr_interval == 0 || cfg.pcr_interval > 100 * MS {
            return Err(ConfigError::PcrInterval);
        }
        if cfg.video.rate_bps == 0
            || cfg.video.rx_bps == 0
            || cfg.video.mb.is_some_and(|m| m.rbx_bps == 0)
        {
            return Err(ConfigError::ZeroRate);
        }
        if cfg.video.buffer_delay > cfg.video.codec.max_buffer_delay() {
            return Err(ConfigError::BufferDelay(cfg.video.buffer_delay));
        }
        // (with one program more, every program's PCR may wait a slot longer)
        let n = self.programs.len() + 1;
        for (interval, rx) in self
            .programs
            .iter()
            .map(|p| (p.pcr_interval, p.video.cfg.rx_bps))
            .chain([(cfg.pcr_interval, cfg.video.rx_bps)])
        {
            let least = min_pcr_interval(self.clock.rate(), n, rx);
            if interval < least {
                return Err(ConfigError::PcrIntervalShort(interval, least));
            }
        }
        let used: Vec<Pid> = self
            .programs
            .iter()
            .flat_map(|p| std::iter::once(p.video.cfg.pid).chain(p.audio.iter().map(|a| a.cfg.pid)))
            .collect();
        let mut seen = Vec::new();
        for pid in std::iter::once(cfg.video.pid).chain(cfg.audio.iter().map(|a| a.pid)) {
            if reserved(pid) || used.contains(&pid) || seen.contains(&pid) {
                return Err(ConfigError::Pid(pid));
            }
            seen.push(pid);
        }
        let video_total: u64 = self
            .programs
            .iter()
            .map(|p| p.video.cfg.rate_bps)
            .sum::<u64>()
            + cfg.video.rate_bps;
        if video_total > self.clock.rate().bps() {
            return Err(ConfigError::Overbooked(
                video_total,
                self.clock.rate().bps(),
            ));
        }
        let number = tb_psip::lineup::ProgramNumber::new(cfg.number);
        if pat.kind != TableKind::Pat || number.map(TableKind::Pmt) != Some(pmt.kind) {
            return Err(ConfigError::Announce(cfg.key));
        }
        let ccs: Vec<(Pid, Cc)> = seen
            .iter()
            .filter_map(|pid| self.retired.iter().find(|(x, _)| x == pid).copied())
            .collect();
        self.retired.retain(|(x, _)| !seen.contains(x));
        let mut p = ProgramState::new(&cfg, now, self.token_depth, &ccs);
        if self.start.is_none() {
            p.gate = Some((self.order, None));
            p.trim_audio = matches!(self.order, StartOrder::VideoFirst { .. });
        }
        let i = self.carousel.add_program();
        debug_assert_eq!(i, self.programs.len());
        self.carousel.add_dormant(&pmt, now, i);
        let id = self.switch_ids;
        self.switch_ids += 1;
        p.video.next_switch.push(id);
        p.changes.push_back(PmtChange::Switch {
            id,
            table: pmt,
            sent: false,
            valid: None,
            ready: None,
            also,
            lead: vec![pat],
            tag: None,
        });
        p.announce = Some(id);
        // (its PMT goes with its announcement, before which it sends nothing)
        p.pmt_sent = true;
        self.programs.push(p);
        Ok(())
    }

    /// Takes program `key` off (a reload, SPEC §13.4). Its video ends with what is queued:
    /// its PID is kept from running dry until the last access unit and no repeat follows it
    /// (as [`Mux::end_video`]). Its audio streams take frames until each is said to be done
    /// ([`Mux::audio_done`]; at most [`REMOVAL_AUDIO_WAIT`] after this call). Once every byte
    /// of its streams has gone, after the program's other changes, `pat` (the PAT without it)
    /// is sent at once and `also` (the MGT, the CVCT and the guide tables without it) right
    /// after, its PMT leaves the carousel, and it is gone: its PIDs fall silent. A table set
    /// given meanwhile keeps its tables of those kinds back until then, and the program's
    /// PMT stays as it is.
    pub fn remove_program(
        &mut self,
        key: ProgramKey,
        pat: Table,
        also: Vec<Table>,
    ) -> Result<(), PushError> {
        let now = self.clock.stc(self.slot).0;
        let p = find_mut(&mut self.programs, key).ok_or(PushError::NoStream)?;
        if p.removal.is_some() {
            return Err(PushError::NoStream);
        }
        if pat.kind != TableKind::Pat {
            return Err(PushError::NotPmt);
        }
        let id = self.switch_ids;
        self.switch_ids += 1;
        // (the PAT in `also` too: a table set's PAT waits for it)
        let mut all = vec![pat.clone()];
        all.extend(also);
        p.changes.push_back(PmtChange::Switch {
            id,
            table: pat,
            sent: false,
            valid: None,
            ready: None,
            also: all,
            lead: Vec::new(),
            tag: None,
        });
        p.removal = Some(Removal {
            id,
            at: now,
            sent: false,
            tag: None,
        });
        p.video.ending = true;
        Ok(())
    }

    /// The audio stream on `pid` of program `key` has had its last frame: it takes no more,
    /// and a removal of the program ([`Mux::remove_program`]) waits for no more of it.
    pub fn audio_done(&mut self, key: ProgramKey, pid: Pid) {
        if let Some(a) = find_mut(&mut self.programs, key)
            .and_then(|p| p.audio.iter_mut().find(|a| a.cfg.pid == pid))
        {
            a.closed = true;
        }
    }

    /// Tags the change of program `key` given last (its PMT switch, its announcement or its
    /// removal): [`Mux::take_done`] reports `tag` once it has taken effect. False when the
    /// program has no change waiting.
    pub fn tag_last(&mut self, key: ProgramKey, tag: u64) -> bool {
        let Some(p) = find_mut(&mut self.programs, key) else {
            return false;
        };
        match p.changes.iter_mut().rev().find_map(|c| match c {
            PmtChange::Switch { tag, .. } => Some(tag),
            PmtChange::Set(_) => None,
        }) {
            Some(t) => {
                *t = Some(tag);
                true
            }
            None => false,
        }
    }

    /// The tags of the changes that have taken effect since the last call ([`Mux::tag_last`]).
    pub fn take_done(&mut self) -> Vec<u64> {
        let mut v = std::mem::take(&mut self.done);
        for p in &mut self.programs {
            v.append(&mut p.done);
        }
        v
    }

    /// The programs being taken off whose every byte has gone: their tables go; once the PAT
    /// without one has been sent whole, the program goes.
    fn retire_drained(&mut self, now: u64) {
        for p in self.programs.iter_mut().filter(|p| p.drained(now)) {
            let rid = p.removal.as_ref().map_or(u64::MAX, |r| r.id);
            // (the program's changes in order: a switch that never came still airs its
            // tables, so every version stamped airs; then the removal's; then the table
            // sets given after it)
            let mut rest = VecDeque::new();
            let mut passed = false;
            let mut rtag = None;
            while let Some(c) = p.changes.pop_front() {
                match c {
                    PmtChange::Switch {
                        id,
                        table,
                        also,
                        lead,
                        tag,
                        ..
                    } => {
                        if id == rid {
                            self.carousel.switch(&table, now);
                            for t in also.iter().filter(|t| t.kind != TableKind::Pat) {
                                self.carousel.send_now(t, now);
                            }
                            passed = true;
                            rtag = tag;
                        } else {
                            for t in lead.iter().chain(&also) {
                                self.carousel.send_now(t, now);
                            }
                            p.done.extend(tag);
                        }
                    }
                    PmtChange::Set(t) if passed => rest.push_back(PmtChange::Set(t)),
                    // (its own PMT, given before the removal: it goes with the program)
                    PmtChange::Set(_) => {}
                }
            }
            settle(&mut rest, &mut self.carousel, now);
            if let Some(r) = p.removal.as_mut() {
                r.sent = true;
                r.tag = rtag;
            }
        }
        if self.carousel.switch_valid_at(Pid::PAT).is_none() {
            return;
        }
        while let Some(i) = self
            .programs
            .iter()
            .position(|p| p.removal.as_ref().is_some_and(|r| r.sent))
        {
            let mut p = self.programs.remove(i);
            self.carousel.remove_program(i, p.number);
            for (pid, cc) in std::iter::once((p.video.cfg.pid, p.video.cc))
                .chain(p.audio.iter().map(|a| (a.cfg.pid, a.cc)))
                .chain(p.retired.iter().copied())
            {
                self.retired.retain(|(x, _)| *x != pid);
                self.retired.push((pid, cc));
            }
            self.done.append(&mut p.done);
            self.done.extend(p.removal.and_then(|r| r.tag));
        }
    }

    /// The audio PIDs of program `key`, in order (streams being taken off included).
    pub fn audio_pids(&self, key: ProgramKey) -> Vec<Pid> {
        self.programs
            .iter()
            .find(|p| p.key == key)
            .map(|p| p.audio.iter().map(|a| a.cfg.pid).collect())
            .unwrap_or_default()
    }

    /// The reports of video stream changes completed since the last call (each complete when
    /// the new stream's first [`SWITCH_REPORT_AUS`] access units have gone, or the next change
    /// came first), oldest first. The mux keeps the last 64.
    pub fn take_switch_reports(&mut self) -> Vec<SwitchReport> {
        self.reports.drain(..).collect()
    }

    /// The largest `dry` of program `i`'s video PES since the last call: the slot of a PES's
    /// first packet less the largest DTS sent before it on the PID, ticks (`None`: none was
    /// started). Kept below `−VIDEO_DRY_MARGIN` by construction (module documentation).
    pub fn take_dry(&mut self, key: ProgramKey) -> Option<i64> {
        find_mut(&mut self.programs, key).and_then(|p| p.video.window_dry.take())
    }

    /// The distribution of program `i`'s `dry` since the last call ([`DryHistogram`]): of the
    /// access units with a planned rate ([`VideoAu::max_bps`]: a passed-through stream's),
    /// and of the others; the mux's repeats are not counted.
    pub fn take_dry_histograms(&mut self, key: ProgramKey) -> Option<(DryHistogram, DryHistogram)> {
        find_mut(&mut self.programs, key).map(|p| {
            let [a, b] = std::mem::take(&mut p.video.dry_hist);
            (a, b)
        })
    }

    /// The daylight-saving rule of the STTs sent from now on (A/65 §6.1, `daylight_saving`;
    /// a reload's `[guide] daylight_saving`). The next STT has it.
    pub fn set_dst(&mut self, dst: tb_psip::gps::DstRule) {
        self.carousel.set_dst(dst);
    }

    /// Turns the guarantee that program `i`'s video PID never runs dry on or off (on by
    /// default). Off, a stream that leaves a hole is sent as it is, and end codes stay where
    /// they are: for comparison on the plant (an experiment, GUIDE §13), never in
    /// production.
    pub fn set_dry_guard(&mut self, key: ProgramKey, on: bool) {
        if let Some(p) = find_mut(&mut self.programs, key) {
            p.video.guard = on;
        }
    }

    /// An access unit of program `i` was lost before it reached the mux (the producer's
    /// channel was full): the next one pushed may refer to it, so it and those after it wait
    /// for a key frame, as after a refused push.
    pub fn video_lost(&mut self, key: ProgramKey) {
        if let Some(p) = find_mut(&mut self.programs, key) {
            p.video.lost = true;
        }
    }

    /// Program `i`'s video stream ends with what is queued (a clean stop, said after its last
    /// access unit was pushed): the PID is kept from running dry until the queue is empty, and
    /// no repeat follows the last access unit, whose end code stays.
    pub fn end_video(&mut self, key: ProgramKey) {
        if let Some(p) = find_mut(&mut self.programs, key) {
            p.video.ending = true;
        }
    }

    /// The least margin between the end of an access unit's delivery and its DTS of program
    /// `i` since the last call, ticks (`None`: none was sent).
    pub fn take_dts_margin(&mut self, key: ProgramKey) -> Option<u64> {
        find_mut(&mut self.programs, key).and_then(|p| p.video.window_margin.take())
    }

    /// Sets the STC-to-UTC relation used for the STT.
    pub fn set_wall_clock(&mut self, w: WallClock) {
        self.wall = Some(w);
    }

    /// Changes program `i`'s video delivery rate from the current slot on (SPEC §8.5 says
    /// in which order relative to the encoder). It is newer than the rate of any stream
    /// waiting in the queue to start ([`VideoReconfig::rate_bps`], made when its switch was
    /// decided): that stream keeps this one. A rate of 0 is not refused (the server never
    /// gives one): the program then sends what the credit it holds pays for, its access
    /// units are found late and dropped, and its PID is kept from running dry with repeats.
    pub fn set_video_rate(&mut self, key: ProgramKey, bps: u64) {
        let now = self.clock.stc(self.slot).0;
        if let Some(p) = find_mut(&mut self.programs, key) {
            let v = &mut p.video;
            for r in v.queue.iter_mut().filter_map(|q| q.au.reconfig.as_mut()) {
                r.rate_bps = None;
            }
            v.cfg.rate_bps = bps;
            let cap = match &v.cur {
                Some(c) => c.max_bps,
                None => v.queue.front().and_then(|h| h.max_bps),
            };
            pace(&mut v.tokens, bps, cap, now);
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
    pub fn video_queue(&self, key: ProgramKey) -> Option<(usize, usize)> {
        self.program(key).map(|p| {
            (
                p.video.queue.len(),
                p.video.queue.iter().map(|a| a.au.data.len()).sum(),
            )
        })
    }

    /// Queues a video access unit of program `i`. After a refusal (the queue is full, the
    /// time stamps are out of order, the access unit is empty) the next access unit queued
    /// and those after it wait for a key frame (SPEC §6.6): they may refer to the one
    /// refused.
    pub fn push_video(&mut self, key: ProgramKey, au: VideoAu) -> Result<(), PushError> {
        let v = &mut find_mut(&mut self.programs, key)
            .ok_or(PushError::NoStream)?
            .video;
        if v.queue.len() >= self.queue_limit {
            v.lost = true;
            return Err(PushError::Full);
        }
        if au.dts > au.pts
            || au.pts.0 - au.dts.0 >= STC_HZ
            || v.last_dts.is_some_and(|d| au.dts <= d)
        {
            v.lost = true;
            return Err(PushError::Order);
        }
        if au.data.is_empty() {
            // (a picture the stream does not have, like the other refusals: the next one
            // may refer to it)
            v.lost = true;
            return Err(PushError::Pes(tb_ts::pes::PesError::Empty));
        }
        v.last_dts = Some(au.dts);
        let switch = std::mem::take(&mut v.next_switch);
        v.queue.push_back(Queued {
            au,
            switch,
            repeat: false,
            lost_before: std::mem::take(&mut v.lost),
        });
        Ok(())
    }

    /// Queues an audio frame of program `i`, track `t`.
    pub fn push_audio(&mut self, key: ProgramKey, pid: Pid, au: AudioAu) -> Result<(), PushError> {
        let a = find_mut(&mut self.programs, key)
            .and_then(|p| p.audio.iter_mut().find(|a| a.cfg.pid == pid))
            .filter(|a| a.ending.is_none() && !a.closed)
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
        a.queue.push_back(Queued {
            au,
            switch,
            repeat: false,
            lost_before: false,
        });
        Ok(())
    }

    /// A start preamble (SPEC §5.6): until STC `until` the mux sends no packet of an
    /// elementary stream (no access unit, repeat or audio frame) but the tables, and each
    /// program's PCR once its PMT has been given (a table set's, or its announcement's). From
    /// `until` on, each stream starts as any stream does: video at a key frame, audio at a
    /// frame whose time has not passed (both no earlier than they may go, so a stream
    /// planned to start after `until` is not changed). A program added during the preamble
    /// ([`Mux::add_program`]) is announced as soon as its first access unit has come (its
    /// PAT and PMT valid, its PCR running), and its streams wait for `until`.
    ///
    /// A receiver or modulator that takes a stream that resumes (after a restart of the
    /// server, or a carrier's first packets) as a new one gets its tables and its clock first,
    /// with no picture or sound to lose while it settles: the modulator of this plant drops
    /// the first ~19 ms of a resumed input and re-buffers its output within the next 1.4 s.
    pub fn hold_streams(&mut self, until: Stc) {
        self.hold_streams_split(until, until);
    }

    /// A start preamble whose audio and video begin at different times: no audio packet before
    /// STC `audio`, no video packet before `video` (each stream then starts as with
    /// [`Mux::hold_streams`]). The modulator of this plant re-buffers its output about 200 ms
    /// after it first sees audio (measured, SPEC §5.6): audio that begins well before video
    /// moves that stall off the pictures.
    pub fn hold_streams_split(&mut self, audio: Stc, video: Stc) {
        self.streams_from = audio.0;
        self.video_from = video.0;
        self.pcr_after_pmt = true;
    }

    /// The order of the carrier's start (after [`Mux::hold_streams`]'s preamble), and of
    /// each program added later (SPEC §5.6, [`StartOrder`]). The carrier's start waits at
    /// most until STC `bound` for the stream the other waits for: then both go (a program
    /// whose encoder delivers nothing does not hold the carrier's sound for ever). A program
    /// added later waits at most [`START_BOUND`] after its first access unit may enter.
    pub fn set_start_order(&mut self, order: StartOrder, bound: Stc) {
        self.start = Some((order, bound.0));
        self.order = order;
    }

    /// The STC before which no audio packet goes ([`Mux::hold_streams`]); 0 for none.
    pub fn streams_from(&self) -> Stc {
        Stc(self.streams_from)
    }

    /// The STC before which no video packet goes ([`Mux::hold_streams_split`]); 0 for none.
    pub fn video_from(&self) -> Stc {
        Stc(self.video_from)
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
        self.stats.first_slot.get_or_insert(n);
        let now = self.clock.stc(n).0;
        let pcr = self.clock.pcr_stc(n);
        if self.programs.iter().any(|p| p.removal.is_some()) {
            self.retire_drained(now);
        }
        let pkt = self
            .pcr(now, pcr)
            .or_else(|| self.video(now, None, pcr, true))
            .or_else(|| {
                let p = self.carousel.next_packet(now, self.wall.as_ref());
                if let Some(pk) = &p {
                    self.stats.table_packets += 1;
                    let pid = u16::from_be_bytes([pk.0[1], pk.0[2]]) & 0x1FFF;
                    for q in self.programs.iter_mut() {
                        q.pmt_sent |= q.pmt_pid.map(Pid::get) == Some(pid);
                    }
                }
                p
            })
            .or_else(|| self.audio(now))
            .or_else(|| self.video(now, None, pcr, false))
            .unwrap_or_else(|| {
                self.stats.null_packets += 1;
                Packet::null()
            });
        if self.stats.first_video_slot.is_none() && pkt.0[1] & 0x40 != 0 {
            let pid = u16::from_be_bytes([pkt.0[1], pkt.0[2]]) & 0x1FFF;
            if self.programs.iter().any(|p| p.video.cfg.pid.get() == pid) {
                self.stats.first_video_slot = Some(n);
            }
        }
        (n, pkt)
    }

    /// How long before its interval ends the PCR of program `p` is due ([`pcr_lead`]), with
    /// `n` programs on the carrier: never more than half the interval ([`min_pcr_interval`]:
    /// `Mux::new` and `Mux::add_program` refuse a program for which it would be; a stream
    /// that changes its Rx later, [`VideoReconfig::rx_bps`], is held to it here).
    fn pcr_lead_of(p: &ProgramState, slot: u64, n: usize) -> u64 {
        let tb_wait = SlotClock::ticks_for(1, p.video.cfg.rx_bps);
        pcr_lead(slot, n as u64, tb_wait).min(p.pcr_interval / 2)
    }

    fn pcr(&mut self, now: u64, pcr: Stc) -> Option<Packet> {
        let slot = self.clock.slot_ticks();
        let n = self.programs.len();
        // The programs whose PCR is due, the one that has waited longest first. One that
        // cannot go in this slot (its transport buffer has no room for a packet) does not
        // hold the others'.
        let mut after: Option<(u64, usize)> = None;
        loop {
            let due = self
                .programs
                .iter()
                .enumerate()
                // (a program not yet announced sends nothing, a PCR neither; in a preamble
                // no PCR goes before its program's PMT)
                .filter(|(_, p)| !p.unannounced() && (p.pmt_sent || !self.pcr_after_pmt))
                .filter_map(|(i, p)| match p.video.last_pcr {
                    None => Some((0, i)),
                    // Due early by what it may wait, so the interval between PCR values
                    // never exceeds the program's.
                    Some(l)
                        if pcr_due(
                            pcr.0,
                            l,
                            p.pcr_interval,
                            Self::pcr_lead_of(p, slot, n),
                            Ghost::assume_new(),
                            Ghost::assume_new(),
                        ) =>
                    {
                        Some((l, i))
                    }
                    _ => None,
                })
                .filter(|d| after.is_none_or(|a| *d > a))
                .min()?;
            after = Some(due);
            let i = due.1;
            let pkt = self.video(now, Some(i), pcr, false).or_else(|| {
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
            });
            let Some(pkt) = pkt else {
                continue;
            };
            let p = &mut self.programs[i];
            if let Some(l) = p.video.last_pcr {
                p.stats.max_pcr_gap = Some(p.stats.max_pcr_gap.unwrap_or(0).max(pcr.0 - l));
            }
            p.video.last_pcr = Some(pcr.0);
            return Some(pkt);
        }
    }

    /// Opens the start's gates whose condition is met or whose bound has passed
    /// ([`StartOrder`]).
    fn start_gates(&mut self, now: u64) {
        if let Some((order, bound)) = self.start {
            let open = now >= bound
                || match order {
                    StartOrder::VideoFirst { lead } => {
                        let began: Option<Vec<u64>> = self
                            .programs
                            .iter()
                            .filter(|p| !p.unannounced())
                            .map(|p| p.video_began.map(|(at, _)| at))
                            .collect();
                        began.is_some_and(|b| !b.is_empty() && b.iter().all(|&at| now >= at + lead))
                    }
                    StartOrder::AudioFirst { lead } => {
                        self.first_audio.is_some_and(|at| now >= at + lead)
                    }
                };
            if open {
                self.start = None;
                for p in self.programs.iter_mut() {
                    p.trim_audio = matches!(order, StartOrder::VideoFirst { .. });
                }
            }
        }
        for p in self.programs.iter_mut() {
            let Some((order, mut bound)) = p.gate else {
                continue;
            };
            if p.unannounced() {
                continue;
            }
            // (its bound: from when its first access unit may enter, once it is announced)
            let enter = p
                .video
                .queue
                .front()
                .map_or(now, |h| h.dts.0.saturating_sub(p.video.cfg.buffer_delay));
            let bound = *bound.get_or_insert(enter.max(now) + START_BOUND);
            p.gate = Some((order, Some(bound)));
            let open = now >= bound
                || match order {
                    StartOrder::VideoFirst { lead } => {
                        p.video_began.is_some_and(|(at, _)| now >= at + lead)
                    }
                    StartOrder::AudioFirst { lead } => {
                        p.audio_began.is_some_and(|at| now >= at + lead)
                    }
                };
            if open {
                p.gate = None;
            }
        }
    }

    fn audio(&mut self, now: u64) -> Option<Packet> {
        self.start_gates(now);
        let mut best: Option<(Stc, usize, usize)> = None;
        let streams_from = self.streams_from;
        let carrier_waits = matches!(self.start, Some((StartOrder::VideoFirst { .. }, _)));
        let slot = self.clock.slot_ticks();
        let carousel = &mut self.carousel;
        for p in self.programs.iter_mut() {
            // (streams taken off: their PIDs' counters are kept)
            for a in p.audio.iter().filter(|a| a.ended) {
                p.retired.retain(|(pid, _)| *pid != a.cfg.pid);
                p.retired.push((a.cfg.pid, a.cc));
            }
            p.audio.retain(|a| !a.ended);
        }
        for (i, p) in self.programs.iter_mut().enumerate() {
            // (a program not yet announced sends nothing: its frames wait, or are late; in a
            // preamble no stream sends)
            let own_waits = matches!(p.gate, Some((StartOrder::VideoFirst { .. }, _)));
            let quiet = p.unannounced() || now < streams_from || carrier_waits || own_waits;
            // (a video-first start: the sound begins with the first picture)
            if !quiet
                && p.trim_audio
                && let Some((_, first)) = p.video_began
            {
                for a in p.audio.iter_mut().filter(|a| a.cur.is_none()) {
                    while a.queue.front().is_some_and(|h| h.pts.0 < first) {
                        let s = a.queue.pop_front().map(|h| h.switch).unwrap_or_default();
                        pass_switch(&mut a.queue, &mut a.next_switch, s);
                        p.stats.audio_before_video += 1;
                    }
                }
            }
            for (t, a) in p.audio.iter_mut().enumerate() {
                if quiet {
                    continue;
                }
                // A stream being taken off: its PMT goes once its last frame has gone whole.
                if let (Some(id), true) = (a.ending, a.cur.is_none() && a.queue.is_empty()) {
                    if switch_valid(&mut p.changes, carousel, id, now, slot) {
                        switch_done(
                            &mut p.changes,
                            carousel,
                            (&mut p.stats, &mut p.done),
                            id,
                            now,
                        );
                        a.ended = true;
                    }
                    continue;
                }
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
                            let pk = (h.data.len() as u64 + AUDIO_PES_HEADER).div_ceil(184);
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
                        // (a new stream's PMT: not before its first frame may start)
                        if a.fresh && now + a.cfg.lead < h.pts.0 {
                            continue;
                        }
                        // A PMT switch goes as soon as the frame before has gone whole.
                        let valid = switches_valid(
                            &mut p.changes,
                            carousel,
                            (&mut p.stats, &mut p.done),
                            &mut h.switch,
                            now,
                            slot,
                        );
                        let held: u64 = a.held.iter().map(|&(_, b)| b).sum();
                        if now + a.cfg.lead < h.pts.0
                            || held + h.data.len() as u64 + AUDIO_PES_HEADER > a.cfg.buffer_bytes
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
            let Queued { au, switch, .. } = a.queue.pop_front()?;
            a.fresh = false;
            for s in switch {
                switch_done(
                    &mut p.changes,
                    &mut self.carousel,
                    (&mut p.stats, &mut p.done),
                    s,
                    now,
                );
            }
            let h = pes::header(
                StreamId::PrivateStream1,
                au.pts.ts90k(),
                None,
                au.data.len(),
            )
            .ok()?;
            a.held
                .push_back((au.pts.0, au.data.len() as u64 + AUDIO_PES_HEADER));
            a.cur = Some((Cursor::new(h, au.data), au.pts));
            p.audio_began.get_or_insert(now);
            p.trim_audio = false;
            self.first_audio.get_or_insert(now);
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
    /// eligible program with the earliest DTS. `urgent_only`: only the first packet of a PES
    /// of a PID about to run dry (the module documentation), which waits for nothing but its
    /// transport buffer models.
    fn video(
        &mut self,
        now: u64,
        only: Option<usize>,
        pcr: Stc,
        urgent_only: bool,
    ) -> Option<Packet> {
        // Among eligible programs an urgent one goes first, then the one with the most
        // credit, then the earliest DTS: a program near its bucket's cap would otherwise lose
        // rate it is owed while others take the slot, and fall behind its delivery rate under
        // contention.
        let slot = self.clock.slot_ticks();
        let mut best: Option<(bool, std::cmp::Reverse<u128>, Stc, usize)> = None;
        self.start_gates(now);
        let carousel = &mut self.carousel;
        let streams_from = self.video_from;
        let carrier_waits = matches!(self.start, Some((StartOrder::AudioFirst { .. }, _)));
        let programs = self.programs.len();
        for (i, p) in self.programs.iter_mut().enumerate() {
            if only.is_some_and(|o| o != i) {
                continue;
            }
            let pcr_lead = Self::pcr_lead_of(p, slot, programs);
            // (an audio-first start: no video packet yet)
            let gated = carrier_waits || matches!(p.gate, Some((StartOrder::AudioFirst { .. }, _)));
            let v = &mut p.video;
            if let Some(c) = &v.cur {
                pace(&mut v.tokens, v.cfg.rate_bps, c.max_bps, now);
            }
            // The PID runs dry at `sent_dts − VIDEO_DRY_MARGIN` unless a PES starts by then.
            let urgent = v.cur.is_none()
                && v.guard
                && !(v.ending && v.queue.is_empty())
                && v.sent_dts
                    .is_some_and(|d| now + URGENT_WINDOW + VIDEO_DRY_MARGIN >= d);
            if urgent_only && !urgent {
                continue;
            }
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
                        // (MBn and EBn start empty: nothing of the old stream is in them
                        // after `not_before`; a stream with the same buffers goes on in them)
                        let mb = r.mb.filter(|m| m.rbx_bps > 0);
                        if mb != v.cfg.mb {
                            v.mb = mb.map(|m| {
                                LeakMb::new(m.bytes, m.rbx_bps, m.eb_bytes, now)
                                    .within(m.within_bytes)
                            });
                        }
                        v.cfg.mb = mb;
                        v.tb.set_rate(now, r.rx_bps);
                        v.not_before = match (r.before_last, v.sent_dts) {
                            (Some(n), Some(last)) => last.saturating_sub(n),
                            _ => r.not_before.map_or(0, |t| t.0),
                        };
                        v.model_end = v.model_end.max(v.not_before);
                        v.fresh = true;
                        p.stats.reconfigs += 1;
                        // (a change before the last one's report was complete ends it)
                        if let Some(done) = v.switch.take() {
                            push_report(&mut self.reports, done);
                        }
                        v.switch = Some(SwitchReport {
                            program: p.key,
                            number: p.number,
                            old: v.recent.drain(..).collect(),
                            new: Vec::new(),
                            rate_bps: (before.0, v.cfg.rate_bps),
                            buffer_delay: (before.1, v.cfg.buffer_delay),
                            rx_bps: (before.2, v.cfg.rx_bps),
                            not_before: r.not_before,
                        });
                    }
                    // Discard what can no longer be decoded in time, up to a key frame, and
                    // after repeats what cannot follow them, up to one that resets the stream.
                    let mut cause = None;
                    while let Some(h) = v.queue.front() {
                        if h.lost_before && !h.repeat {
                            // an access unit before it was refused: it may refer to that one
                            v.dropping = true;
                            if let Some(f) = v.queue.front_mut() {
                                f.lost_before = false;
                            }
                            continue;
                        }
                        if h.repeat || v.committed {
                            break;
                        }
                        if v.dropping && !h.keyframe {
                            let s = v.queue.pop_front().map(|h| h.switch).unwrap_or_default();
                            pass_switch(&mut v.queue, &mut v.next_switch, s);
                            p.stats.video_dropped += 1;
                            cause = Some(Cause::Late);
                            continue;
                        }
                        v.dropping = false;
                        // (a stream starts at a key frame: there is nothing before it to refer to)
                        if (v.resync && !follows(v, h)) || (v.sent_dts.is_none() && !h.keyframe) {
                            let s = v.queue.pop_front().map(|h| h.switch).unwrap_or_default();
                            pass_switch(&mut v.queue, &mut v.next_switch, s);
                            p.stats.resync_dropped += 1;
                            cause = Some(Cause::Resync);
                            continue;
                        }
                        // (at its planned rate, if it has one; the credit of an owed stream
                        // counts, it is delivered first; but no faster than a packet a slot)
                        pace(&mut v.tokens, v.cfg.rate_bps, h.max_bps, now);
                        let pes = h.data.len() as u64 + PES_HEADER;
                        // (the least two PCRs of the program are apart)
                        let gap = p.pcr_interval - pcr_lead;
                        let (pk, time_for) = packets_at_rate(&mut v.tokens, now, pes, slot, gap);
                        let wait = LATE_WAIT_SLOTS * slot;
                        // (and the count the planners mirror, never the stricter)
                        let worst = pes_packets(pes, u64::MAX).saturating_add(1);
                        let time_for_worst = v.tokens.time_for(now, worst);
                        let (dropped, needs) = late(
                            now,
                            pk,
                            worst,
                            slot,
                            time_for,
                            time_for_worst,
                            wait,
                            h.dts.0,
                        );
                        if dropped {
                            p.stats.last_late = Some(LateAu {
                                bytes: h.data.len(),
                                keyframe: h.keyframe,
                                dts_in: h.dts.0 as i64 - now as i64,
                                needs,
                                rate_bps: v.tokens.rate(),
                                queued: v.queue.len() - 1,
                            });
                            let s = v.queue.pop_front().map(|h| h.switch).unwrap_or_default();
                            pass_switch(&mut v.queue, &mut v.next_switch, s);
                            v.dropping = true;
                            p.stats.video_dropped += 1;
                            cause = Some(Cause::Late);
                            continue;
                        }
                        break;
                    }
                    let mut go = None;
                    if let Some(h) = v.queue.front_mut() {
                        pace(&mut v.tokens, v.cfg.rate_bps, h.max_bps, now);
                        if h.repeat {
                            go = Some(h.dts);
                        } else {
                            let ready = now + v.cfg.buffer_delay >= h.dts.0
                                && now >= v.not_before
                                && now >= streams_from
                                && !gated;
                            // In a preamble a program added is announced as soon as its first
                            // access unit is here: its tables valid and its PCR running
                            // before its streams start (`Mux::hold_streams`).
                            if now < streams_from
                                && p.announce.is_some_and(|a| h.switch.contains(&a))
                                && switches_valid(
                                    &mut p.changes,
                                    carousel,
                                    (&mut p.stats, &mut p.done),
                                    &mut h.switch,
                                    now,
                                    slot,
                                )
                            {
                                for s in std::mem::take(&mut h.switch) {
                                    switch_done(
                                        &mut p.changes,
                                        carousel,
                                        (&mut p.stats, &mut p.done),
                                        s,
                                        now,
                                    );
                                }
                            }
                            // A PMT switch goes as soon as the access unit before has gone
                            // whole, and the access unit may start but for it: before then
                            // the PID's repeats (pictures of the stream before, SPEC §6.6)
                            // go under the PMT before it (a codec or caption change of the
                            // video, SPEC §7.8).
                            let valid = if ready || switch_sent(&p.changes, &h.switch) {
                                switches_valid(
                                    &mut p.changes,
                                    carousel,
                                    (&mut p.stats, &mut p.done),
                                    &mut h.switch,
                                    now,
                                    slot,
                                )
                            } else {
                                h.switch.is_empty()
                            };
                            // From here it waits only for a slot (or its PMT): its rate is
                            // owed.
                            v.tokens.set_owed(now, ready);
                            if ready && !valid {
                                note_wait(&mut p.changes, &h.switch, now);
                            }
                            if ready && valid {
                                go = Some(h.dts);
                            }
                            cause = cause.or(Some(Cause::Waiting));
                        }
                    } else {
                        v.tokens.set_owed(now, false);
                    }
                    // An MPEG-2 end code taken off the stream's last access unit ends a repeat,
                    // never begins a PES (A/53-3 §5.5.1). So an access unit that may go while
                    // one is owed (it came after the last one had gone, yet in time) goes
                    // after a repeat made now, which carries the end code when the access
                    // unit still follows it; else the stream goes on at a key frame that does.
                    let owes = v.owed_end.is_some()
                        && v.tracker.codec() == VideoCodec::Mpeg2
                        && v.cfg.codec == VideoCodec::Mpeg2
                        && go.is_some()
                        && v.queue.front().is_some_and(|h| !h.repeat);
                    match go {
                        Some(d) if !owes => d,
                        Some(d) if v.sent_dts.is_none_or(|s| v.refused_for == Some(s)) => {
                            // (no repeat can be made: the end code is lost, counted with the
                            // refused repeat, rather than begin the PES)
                            v.owed_end = None;
                            d
                        }
                        _ if urgent || owes => {
                            // Nothing may start by the deadline: a repeat of the last picture,
                            // unless the access unit at the head has its PMT switch on its
                            // way (the repeat would go under the new PMT): it goes as soon
                            // as the switch is valid.
                            if !owes
                                && v.queue.front().is_some_and(|h| {
                                    !h.repeat && switch_sent(&p.changes, &h.switch)
                                })
                            {
                                p.stats.repeats_held_for_switch += 1;
                                continue;
                            }
                            let Some(sent) = v.sent_dts else { continue };
                            if v.refused_for == Some(sent) {
                                continue;
                            }
                            // the access unit that is to follow the repeats, if it is
                            // here: the repeat ends on the field before its first
                            let next_top = v
                                .queue
                                .front()
                                .filter(|h| !h.repeat && h.keyframe && follows(v, h))
                                .and_then(|h| first_field_top(v.tracker.codec(), &h.data));
                            match v
                                .tracker
                                .make(sent, v.sent_pts, now, REPEAT_AHEAD, next_top)
                            {
                                Ok(m) => {
                                    let c = &mut p.stats.repeats;
                                    match cause.unwrap_or(Cause::Missing) {
                                        Cause::Missing => c.missing += 1,
                                        Cause::Waiting => c.waiting += 1,
                                        Cause::Late => c.late += 1,
                                        Cause::Resync => c.resync += 1,
                                    }
                                    // an end code taken off the stream before goes on the last repeat:
                                    // the one after which the next sequence is sure to start (H.262
                                    // §6.2.2; a PES of video begins with a picture or sequence)
                                    let mut data = m.data;
                                    // (made for an access unit that may go: the end
                                    // code goes on it when that one follows it)
                                    let then = owes
                                        && v.queue
                                            .front()
                                            .is_some_and(|h| follows_at(v, h, Some(m.dts)));
                                    if let Some(e) = v.owed_end
                                        && v.tracker.codec() == VideoCodec::Mpeg2
                                        && (then || next_in_time(v, m.dts))
                                    {
                                        data.extend_from_slice(&e);
                                        v.owed_end = None;
                                    }
                                    v.queue.push_front(Queued {
                                        au: VideoAu {
                                            data,
                                            pts: Stc(m.pts),
                                            dts: Stc(m.dts),
                                            keyframe: false,
                                            max_bps: None,
                                            reconfig: None,
                                        },
                                        switch: Vec::new(),
                                        repeat: true,
                                        lost_before: false,
                                    });
                                    v.resync = true;
                                    Stc(m.dts)
                                }
                                Err(_) => {
                                    p.stats.repeats_refused += 1;
                                    v.refused_for = Some(sent);
                                    continue;
                                }
                            }
                        }
                        _ => continue,
                    }
                }
            };
            // (urgent, a repeat waits for no token: it is a packet or two. An access unit waits
            // for its token as any other: a bucket is empty only for a stream that runs at its
            // rate back to back, and sent ahead of its rate a stream at its cap overfills the
            // decoder's buffer (a passed CBR stream: TSTD-MB-OVERFLOW). A PID that was idle has
            // `token_depth` packets of credit.)
            let repeat_head = v.cur.is_none() && v.queue.front().is_some_and(|h| h.repeat);
            let free = urgent && repeat_head;
            if (!free && !v.tokens.ready(now)) || !v.tb.admits(now, 188) {
                continue;
            }
            if v.mb.as_mut().is_some_and(|m| !m.admits(now, 184)) {
                p.stats.mb_waits += 1;
                continue;
            }
            let key = (!urgent, std::cmp::Reverse(v.tokens.credit(now)), dts, i);
            if best.is_none_or(|b| key < b) {
                best = Some(key);
            }
        }
        let (_, _, _, i) = best?;
        let p = &mut self.programs[i];
        let v = &mut p.video;
        if v.cur.is_none() {
            let Queued {
                au, switch, repeat, ..
            } = v.queue.pop_front()?;
            for s in switch {
                switch_done(
                    &mut p.changes,
                    &mut self.carousel,
                    (&mut p.stats, &mut p.done),
                    s,
                    now,
                );
            }
            // (a repeat that ends the sequence commits the access unit after it)
            v.committed = repeat && au.data.ends_with(&end_code(VideoCodec::Mpeg2));
            let mut data = au.data;
            if !repeat {
                if v.fresh {
                    // a new stream: its own syntax from here on
                    v.tracker = Tracker::new(v.cfg.codec);
                    v.fresh = false;
                }
                // An end code still owed by the stream before is not put here: a PES begins
                // with an access unit (A/53-3 §5.5.1). An MPEG-2 one went on a repeat before
                // this access unit (above); H.264's is optional before the IDR picture that
                // follows (§7.4.1.2.3) and is left out.
                v.owed_end = None;
                if v.resync {
                    if v.cfg.codec == VideoCodec::Mpeg2 {
                        tb_m2v_syntax::tail::mark_broken_link(&mut data);
                    }
                    v.resync = false;
                }
                let end = end_code(v.cfg.codec);
                if v.guard && !(v.ending && v.queue.is_empty()) && data.ends_with(&end) {
                    if next_in_time(v, au.dts.0) {
                        v.committed = true;
                    } else {
                        data.truncate(data.len() - end.len());
                        v.owed_end = Some(end);
                        v.resync = true;
                        p.stats.end_codes_moved += 1;
                    }
                }
                let pk = (data.len() as u64 + 19).div_ceil(184);
                let from = v.model_end.max(au.dts.0.saturating_sub(v.cfg.buffer_delay));
                // (at a rate of 0, which `Mux::set_video_rate` does not refuse: never)
                v.model_end = from.saturating_add(SlotClock::ticks_for(pk, v.tokens.rate()));
                if v.model_end > au.dts.0 {
                    p.stats.video_model_late += 1;
                    p.stats.max_model_late = p.stats.max_model_late.max(v.model_end - au.dts.0);
                    // (what is late is late once: the next one starts from this one's time)
                    v.model_end = au.dts.0;
                }
            }
            // how far the PID ran dry
            if let Some(d) = v.sent_dts {
                let dry = now as i64 - d as i64;
                p.stats.dry_max = Some(p.stats.dry_max.map_or(dry, |m| m.max(dry)));
                v.window_dry = Some(v.window_dry.map_or(dry, |m| m.max(dry)));
                if dry > -(VIDEO_DRY_MARGIN as i64) {
                    p.stats.dry_over += 1;
                }
                if !repeat {
                    v.dry_hist[usize::from(au.max_bps.is_none())].record(dry);
                }
            }
            v.sent_dts = Some(v.sent_dts.map_or(au.dts.0, |d| d.max(au.dts.0)));
            if !repeat {
                p.video_began.get_or_insert((now, au.pts.0));
            }
            v.sent_pts = v.sent_pts.max(au.pts.0);
            v.tracker.push(&data, au.pts.0, au.dts.0);
            let h = pes::header(
                StreamId::Video(VideoStreamNumber::ZERO),
                au.pts.ts90k(),
                Some(au.dts.ts90k()),
                data.len(),
            )
            .ok()?;
            let priority_at = if au.keyframe && v.cfg.es_priority_on_key {
                let at = first_slice(&data, v.cfg.codec).map(|k| h.as_bytes().len() + k);
                if at.is_none() && v.cfg.codec == VideoCodec::H264 {
                    p.stats.srap_slice_late += 1;
                }
                at
            } else {
                None
            };
            if let Some(m) = v.mb.as_mut() {
                m.access_unit(au.dts.0, data.len() as u64);
            }
            let header = h.as_bytes().len();
            v.cur = Some(CurVideo {
                header,
                cursor: Cursor::new(h, data),
                dts: au.dts,
                pts: au.pts,
                first_at: now,
                key: au.keyframe,
                priority_at,
                packets: 0,
                max_bps: au.max_bps,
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
        let from = c.cursor.position();
        let pkt = c.cursor.next_packet(v.cfg.pid, &mut v.cc, &af)?;
        // the PES payload of the packet: what enters MBn
        let payload = c.cursor.position().max(c.header) - from.max(c.header);
        c.packets += 1;
        if extra_pcr {
            if let Some(l) = v.last_pcr {
                p.stats.max_pcr_gap = Some(p.stats.max_pcr_gap.unwrap_or(0).max(pcr.0 - l));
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
            m.add(now, payload as u64);
        }
        v.tokens.spend(now);
        if v.cur.is_none() {
            let next = v
                .queue
                .front()
                .is_some_and(|h| now + v.cfg.buffer_delay >= h.dts.0 && now >= v.not_before);
            v.tokens.set_owed(now, next);
            let cap = v.queue.front().and_then(|h| h.max_bps);
            pace(&mut v.tokens, v.cfg.rate_bps, cap, now);
        }
        v.tb.add(now, 188);
        p.stats.video_packets += 1;
        Some(pkt)
    }
}

/// Why a repeat was sent ([`RepeatCounts`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cause {
    Missing,
    Waiting,
    Late,
    Resync,
}

/// Whether access unit `h` may follow the repeats sent: it resets what they changed (a key
/// frame of a new stream, an MPEG-2 I picture after a GOP header, an H.264 IDR picture), it
/// is decoded after them, and in the same MPEG-2 sequence no earlier than the last I or P
/// picture sent is shown (that picture is output when the next one is decoded, H.262 Annex
/// C).
fn follows(v: &VideoState, h: &Queued<VideoAu>) -> bool {
    follows_at(v, h, v.sent_dts)
}

/// [`follows`], with `sent` as the largest DTS sent (a repeat about to be made).
fn follows_at(v: &VideoState, h: &Queued<VideoAu>, sent: Option<u64>) -> bool {
    let codec = if v.fresh {
        v.cfg.codec
    } else {
        v.tracker.codec()
    };
    let resets = h.keyframe && (v.fresh || resumable(codec, h.keyframe, false, &h.data));
    let after = sent.is_none_or(|d| h.dts.0 > d);
    let same_sequence = codec == VideoCodec::Mpeg2 && !v.fresh && v.owed_end.is_none();
    resets && after && (!same_sequence || h.dts.0 >= v.sent_pts)
}

/// Whether the access unit after one decoded at `x_dts` (the head of the queue now) is sure
/// to start before the PID runs dry: it may follow (a key frame decoded after `x_dts`), it
/// may enter the buffers
/// ([`VideoConfig::buffer_delay`], [`VideoReconfig::not_before`]) by the time the PID becomes
/// urgent, and it is not late if it starts then. The end code of the access unit at `x_dts`
/// may then stay where it is.
fn next_in_time(v: &VideoState, x_dts: u64) -> bool {
    let Some(s) = v.queue.front() else {
        return false;
    };
    let (d, nb, rate) = match s.reconfig {
        Some(r) => (
            r.buffer_delay.min(r.codec.max_buffer_delay()),
            r.not_before.map_or(0, |t| t.0),
            r.rate_bps.unwrap_or(v.cfg.rate_bps),
        ),
        None => (v.cfg.buffer_delay, v.not_before, v.cfg.rate_bps),
    };
    let rate = s.max_bps.filter(|&c| c > 0).map_or(rate, |c| c.min(rate));
    let at = s.dts.0.saturating_sub(d).max(nb);
    // (sure: as if every packet carried a PCR, and one packet more)
    let pk = (s.data.len() as u64 + PES_HEADER).div_ceil(176) + 1;
    !s.repeat
        && s.keyframe
        && s.dts.0 > x_dts
        && at + URGENT_WINDOW + VIDEO_DRY_MARGIN <= x_dts
        && at.saturating_add(SlotClock::ticks_for(pk, rate)) <= s.dts.0
}
