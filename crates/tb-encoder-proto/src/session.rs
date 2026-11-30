//! One program's encoder as the parent sees it: the frame pool's slots, the output ring, the
//! pictures in flight, and the checks of everything the worker says about them.
//!
//! A [`Program`] lives as long as the program; a [`Generation`] lives as long as one worker.
//! What survives a worker (the IDR cadence, the last timestamps, the rate tickets, the buffer
//! model) is in the program; what dies with it (slots, ring, pictures in flight) is in the
//! generation.
//!
//! # Timestamps
//!
//! The caller gives each picture its presentation time (PTS) in 90 kHz ticks, on its own
//! exact grid, strictly increasing. The worker never sends a timestamp: it names the picture
//! (`seq`), and the parent knows its PTS. The decoding time (DTS) of the k-th coded picture of
//! a worker is the PTS of the picture submitted R before it in display order, where R is the
//! reordering depth the worker reports (0, 1 or 2): so every DTS is a point of the caller's
//! grid, the offset is a constant R frame periods, and DTS ≤ PTS holds because a picture is
//! never coded more than R places after its display position (checked: a worker that does is
//! in violation). The first R coded pictures take the grid's points before the first PTS
//! (`PTS_k − (PTS_R − PTS_0)`).
//!
//! # Rate tickets
//!
//! [`Program::set_rate`] returns a ticket (1, 2, ...; 0 is the starting cap). Each picture
//! carries the newest ticket at its submission, and its access unit reports it back: a
//! picture submitted after `set_rate` returned is coded under that cap or a newer one (x264
//! applies a change at the next picture it codes, which is earlier). This is the
//! conservative resolution of SPEC §8.6: a decrease has taken effect once an access unit with
//! its ticket has come out. Each access unit also reports `ticket_eager`, the newest ticket
//! the encoder had applied when it came out: no picture is coded under a cap newer than that,
//! which bounds an increase from the other side.
//!
//! # IDR cadence
//!
//! A picture is an IDR picture when its index on the grid (from the first picture of the
//! program) plus the session's phase is a multiple of N, when the caller forces one, when it is the first of a worker,
//! or when N pictures have been coded since the last one (so SRAPs are never more than N
//! apart, SCTE 128-2 §6.4.2.3). Without forced pictures, refusals or restarts that is exactly
//! every N frames, and the phase survives all three. The worker is told per picture; a coded
//! picture whose IDR flag disagrees is a violation.

use std::collections::VecDeque;

use tb_decoder_proto::ring::{Advanced, InputRing};

use crate::params::{FrameRate, ParamError, RateCap, SessionParams, Signaled};
use crate::wire::{AuDesc, FrameIn, PicType, Sei, WireError};

/// Something the worker said that does not validate. The client kills a worker that commits
/// one.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Violation {
    /// A message did not decode.
    #[error("malformed message: {0}")]
    Wire(#[from] WireError),
    /// A message that is not expected in the current state.
    #[error("unexpected {0}")]
    Unexpected(&'static str),
    /// `Opened` with values the session does not allow.
    #[error("opened with {0}")]
    Opened(&'static str),
    /// A slot that is not the worker's, or out of order.
    #[error("slot {0} is not the next one the worker holds")]
    Slot(u16),
    /// An access unit for a picture that was not sent, not taken, or already out.
    #[error("access unit for picture {0} that is not in flight")]
    Picture(u64),
    /// An access unit that does not lie where the ring's accounting puts the next one.
    #[error("access unit at {pos} of {len} bytes; the ring expects {expected:?}")]
    Ring {
        /// Claimed position.
        pos: u64,
        /// Claimed length.
        len: u32,
        /// Where the next one of that length goes, if it fits.
        expected: Option<u64>,
    },
    /// The IDR flag or picture type disagrees with what was asked.
    #[error("picture {0}: IDR flag or picture type not as asked")]
    Idr(u64),
    /// A rate ticket that is not the picture's, or goes backwards, or was never issued.
    #[error("picture {seq}: tickets {ticket}/{eager}")]
    Ticket {
        /// Picture.
        seq: u64,
        /// Reported ticket.
        ticket: u32,
        /// Reported eager ticket.
        eager: u32,
    },
    /// A picture coded more than R places after its display position (its DTS would be
    /// after its PTS), or the first coded picture is not the first picture.
    #[error("picture {seq} coded at {coded} with reordering depth {reorder}")]
    Order {
        /// Picture.
        seq: u64,
        /// Its place in coding order.
        coded: u64,
        /// R.
        reorder: u8,
    },
    /// More pictures held back than the latency reported at open.
    #[error("{held} pictures held back, latency {latency}")]
    Latency {
        /// Held.
        held: u64,
        /// Reported latency.
        latency: u16,
    },
    /// The access unit's bytes are not an access unit of this stream.
    #[error("access unit syntax: {0}")]
    Syntax(&'static str),
    /// The worker says too much (a bounded queue would overflow).
    #[error("flood: {0}")]
    Flood(&'static str),
    /// A heartbeat answer to no question.
    #[error("pong {0} not asked for")]
    Pong(u64),
}

impl From<tb_decoder_proto::pool::Violation> for Violation {
    fn from(v: tb_decoder_proto::pool::Violation) -> Self {
        match v {
            tb_decoder_proto::pool::Violation::Pong(s) => Self::Pong(s),
            _ => Self::Unexpected("heartbeat"),
        }
    }
}

/// Why a picture was not taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SubmitError {
    /// No worker is ready (starting, restarting, circuit open, stopped, draining).
    #[error("no worker")]
    Unavailable,
    /// Every slot is busy: the worker is behind.
    #[error("no free slot")]
    Full,
    /// The PTS is not after the last one.
    #[error("PTS {pts} not after {last}")]
    Timestamp {
        /// Given.
        pts: i64,
        /// The last accepted.
        last: i64,
    },
    /// Too many SEI messages, or one of the wrong type or size.
    #[error("SEI messages refused")]
    Sei,
    /// The slot is not one this generation handed out.
    #[error("stale slot")]
    Stale,
    /// The picture's planes are smaller than the session's size, or a stride is shorter than
    /// a row.
    #[error("picture smaller than the session's size")]
    Picture,
}

/// A slot of the frame pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotState {
    Free,
    /// Handed to the caller to write.
    Caller,
    /// The worker's, with this picture.
    Worker(u64),
}

/// A picture sent to the worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InFlight {
    seq: u64,
    pts: i64,
    idr: bool,
    ticket: u32,
    taken: bool,
    out: bool,
}

/// What the worker reported at `Opened`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenInfo {
    /// Pictures held back at most.
    pub latency_frames: u16,
    /// Reordering depth R.
    pub reorder: u8,
}

/// One worker's share of the state.
#[derive(Debug)]
pub struct Generation {
    number: u64,
    slots: Vec<SlotState>,
    ring: InputRing,
    opened: Option<OpenInfo>,
    /// Pictures from `base` on, in `seq` order (those before are out and no longer needed).
    frames: VecDeque<InFlight>,
    base: u64,
    next_seq: u64,
    coded: u64,
    /// PTS of pictures 0 and R of this generation (for the first R decoding times).
    pts0: Option<i64>,
    pts_r: Option<i64>,
    last_eager: u32,
    end_sent: bool,
}

impl Generation {
    /// Its number (from 1).
    pub fn number(&self) -> u64 {
        self.number
    }

    /// What `Opened` said, once it has come.
    pub fn opened(&self) -> Option<OpenInfo> {
        self.opened
    }

    /// Pictures sent and not yet out.
    pub fn in_flight(&self) -> u64 {
        self.frames.iter().filter(|f| !f.out).count() as u64
    }

    /// Slots the worker holds.
    pub fn slots_held(&self) -> usize {
        self.slots
            .iter()
            .filter(|s| matches!(s, SlotState::Worker(_)))
            .count()
    }

    /// Whether `End` was sent.
    pub fn end_sent(&self) -> bool {
        self.end_sent
    }

    fn frame(&self, seq: u64) -> Option<&InFlight> {
        let i = usize::try_from(seq.checked_sub(self.base)?).ok()?;
        self.frames.get(i)
    }

    fn frame_mut(&mut self, seq: u64) -> Option<&mut InFlight> {
        let i = usize::try_from(seq.checked_sub(self.base)?).ok()?;
        self.frames.get_mut(i)
    }
}

/// A coded picture that passed every check, and where its bytes are.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ValidAu {
    /// Offset of the bytes in the ring's mapping.
    pub offset: usize,
    /// Bytes.
    pub len: u32,
    /// What to tell the worker once the bytes are copied (`Consumed { upto }`).
    pub upto: u64,
    /// The picture.
    pub meta: AuMeta,
}

/// What the caller learns of a coded picture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AuMeta {
    /// Presentation time, 90 kHz, as submitted.
    pub pts: i64,
    /// Decoding time, 90 kHz, on the same grid, ≤ `pts`.
    pub dts: i64,
    /// An IDR picture (with SPS and PPS: a random access point).
    pub idr: bool,
    /// Its type.
    pub pic_type: PicType,
    /// The picture's quantizer as the rate control chose it (x264's frame QP, what libav
    /// reports as its quality).
    pub qp: f32,
    /// The newest rate ticket at its submission: it was coded under that cap or a newer one.
    pub ticket: u32,
    /// The newest ticket the encoder had applied when it came out.
    pub ticket_eager: u32,
    /// The worker generation that coded it.
    pub generation: u64,
}

/// The buffer model of the parent, used only to start a restarted encoder with the right
/// fullness: bits in the mux's queue, drained at the rate in effect.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Bucket {
    queue_bits: f64,
    at_dts: Option<i64>,
}

impl Bucket {
    fn drained(&self, rate_bps: u64, to: i64) -> f64 {
        match self.at_dts {
            None => 0.0,
            Some(t) => {
                let secs = (to.saturating_sub(t)).max(0) as f64 / 90_000.0;
                (self.queue_bits - rate_bps as f64 * secs).max(0.0)
            }
        }
    }
}

/// One program's encoder across workers.
#[derive(Debug)]
pub struct Program {
    params: SessionParams,
    signaled: Signaled,
    slots: u16,
    ring_bytes: u64,
    gen_count: u64,
    generation: Option<Generation>,
    /// The PTS of the program's first picture (the IDR grid's origin).
    origin: Option<i64>,
    last_pts: Option<i64>,
    last_dts: Option<i64>,
    /// Pictures coded since the last IDR picture was asked for.
    since_idr: u32,
    /// The newest ticket and the caps of tickets not yet left behind.
    ticket: u32,
    caps: VecDeque<(u32, RateCap)>,
    bucket: Bucket,
}

impl Program {
    /// A program; `slots` pictures can be in the pool at once.
    pub fn new(params: SessionParams, slots: u16) -> Result<Self, ParamError> {
        let signaled = params.check()?;
        let ring_bytes = params.output_ring_bytes();
        let cap = params.cap;
        Ok(Self {
            params,
            signaled,
            slots: slots.max(1),
            ring_bytes,
            gen_count: 0,
            generation: None,
            origin: None,
            last_pts: None,
            last_dts: None,
            since_idr: 0,
            ticket: 0,
            caps: VecDeque::from([(0, cap)]),
            bucket: Bucket {
                queue_bits: 0.0,
                at_dts: None,
            },
        })
    }

    /// The session.
    pub fn params(&self) -> &SessionParams {
        &self.params
    }

    /// What it signals.
    pub fn signaled(&self) -> &Signaled {
        &self.signaled
    }

    /// Bytes of the output ring.
    pub fn ring_bytes(&self) -> u64 {
        self.ring_bytes
    }

    /// Slots of the frame pool.
    pub fn slot_count(&self) -> u16 {
        self.slots
    }

    /// The current worker's state.
    pub fn generation(&self) -> Option<&Generation> {
        self.generation.as_ref()
    }

    /// The cap of the newest ticket.
    pub fn cap(&self) -> RateCap {
        self.caps.back().map_or(self.params.cap, |c| c.1)
    }

    /// The newest ticket.
    pub fn ticket(&self) -> u32 {
        self.ticket
    }

    /// A new worker starts: a fresh pool and ring. Returns pictures the old one lost (sent and
    /// never coded).
    pub fn begin_generation(&mut self) -> Result<u64, ParamError> {
        let lost = self.end_generation();
        self.gen_count += 1;
        let ring = InputRing::new(self.ring_bytes).map_err(|_| ParamError::Cap {
            max_bps: 0,
            vbv_bits: 0,
            why: "output ring",
        })?;
        self.generation = Some(Generation {
            number: self.gen_count,
            slots: vec![SlotState::Free; usize::from(self.slots)],
            ring,
            opened: None,
            frames: VecDeque::new(),
            base: 0,
            next_seq: 0,
            coded: 0,
            pts0: None,
            pts_r: None,
            last_eager: self.ticket,
            end_sent: false,
        });
        Ok(lost)
    }

    /// The worker is gone. Returns the pictures it lost.
    pub fn end_generation(&mut self) -> u64 {
        self.generation.take().map_or(0, |g| g.in_flight())
    }

    /// The buffer fullness a new encoder starts with, per mille: what the parent's model of
    /// the mux's queue says at the earliest decoding time the next picture can have.
    pub fn vbv_init_permille(&self, next_pts: Option<i64>) -> u16 {
        let cap = self.cap();
        let to = next_pts
            .or(self.last_pts.map(|p| p + self.period_floor()))
            .map(|p| p - 2 * self.period_ceil());
        let q = to.map_or(0.0, |t| self.bucket.drained(cap.max_bps, t));
        let fill = 1.0 - q / cap.vbv_bits.max(1) as f64;
        (fill * 1000.0).clamp(100.0, 1000.0) as u16
    }

    fn period_floor(&self) -> i64 {
        let (n, d) = self.params.rate.period_90k();
        (n / d) as i64
    }

    fn period_ceil(&self) -> i64 {
        let (n, d) = self.params.rate.period_90k();
        n.div_ceil(d) as i64
    }

    /// `Opened`: checks what the worker reports against the session.
    pub fn on_opened(
        &mut self,
        latency_frames: u16,
        reorder: u8,
        profile_idc: u8,
        level_idc: u8,
    ) -> Result<OpenInfo, Violation> {
        let max_latency = self.signaled.max_latency_frames;
        let level = self.signaled.format.level.idc();
        let g = self
            .generation
            .as_mut()
            .ok_or(Violation::Unexpected("Opened"))?;
        if g.opened.is_some() {
            return Err(Violation::Unexpected("second Opened"));
        }
        if latency_frames > max_latency {
            return Err(Violation::Opened("a latency above the bound"));
        }
        if reorder > 2 || u16::from(reorder) > latency_frames {
            return Err(Violation::Opened(
                "a reordering depth above 2 or the latency",
            ));
        }
        // High Profile (SCTE 128-1 Table 6: profile_idc 100) at the format's level
        if profile_idc != 100 || level_idc != level {
            return Err(Violation::Opened("another profile or level"));
        }
        let info = OpenInfo {
            latency_frames,
            reorder,
        };
        g.opened = Some(info);
        Ok(info)
    }

    /// Whether pictures are taken now (a worker is open and not draining).
    pub fn accepting(&self) -> bool {
        self.generation
            .as_ref()
            .is_some_and(|g| g.opened.is_some() && !g.end_sent)
    }

    /// A free slot for the caller to write a picture into.
    pub fn acquire(&mut self) -> Result<u16, SubmitError> {
        if !self.accepting() {
            return Err(SubmitError::Unavailable);
        }
        let g = self.generation.as_mut().ok_or(SubmitError::Unavailable)?;
        let i = g
            .slots
            .iter()
            .position(|s| *s == SlotState::Free)
            .ok_or(SubmitError::Full)?;
        g.slots[i] = SlotState::Caller;
        Ok(i as u16)
    }

    /// The caller gives a slot back unsent.
    pub fn release(&mut self, slot: u16) {
        if let Some(s) = self
            .generation
            .as_mut()
            .and_then(|g| g.slots.get_mut(usize::from(slot)))
            .filter(|s| **s == SlotState::Caller)
        {
            *s = SlotState::Free;
        }
    }

    fn grid_index(&self, pts: i64) -> i64 {
        let origin = self.origin.unwrap_or(pts);
        let (n, d) = self.params.rate.rational();
        let num = i128::from(pts - origin) * i128::from(n);
        let den = 90_000i128 * i128::from(d);
        // rounded to the nearest (a caller's grid rounds its 27 MHz times to 90 kHz)
        ((num + den / 2).div_euclid(den)) as i64
    }

    /// A picture in `slot` (from [`Program::acquire`]) is to be sent: checks the PTS and the
    /// SEI messages, decides whether it is an IDR picture, and returns the message. If the
    /// message cannot be sent, [`Program::unsubmit`] takes it back.
    pub fn submit(
        &mut self,
        slot: u16,
        pts: i64,
        force_idr: bool,
        sei: Vec<Sei>,
    ) -> Result<FrameIn, SubmitError> {
        if sei.len() > crate::wire::MAX_SEI
            || sei.iter().any(|s| crate::wire::check_sei(s).is_err())
        {
            return Err(SubmitError::Sei);
        }
        if let Some(last) = self.last_pts
            && pts <= last
        {
            return Err(SubmitError::Timestamp { pts, last });
        }
        let n = self.params.idr_interval;
        let index = self.grid_index(pts) + i64::from(self.params.idr_phase);
        let ticket = self.ticket;
        let since = self.since_idr;
        let g = self.generation.as_mut().ok_or(SubmitError::Unavailable)?;
        if g.slots.get(usize::from(slot)) != Some(&SlotState::Caller) {
            return Err(SubmitError::Stale);
        }
        let seq = g.next_seq;
        let idr =
            seq == 0 || force_idr || index.rem_euclid(i64::from(n)) == 0 || since >= u32::from(n);
        g.slots[usize::from(slot)] = SlotState::Worker(seq);
        g.frames.push_back(InFlight {
            seq,
            pts,
            idr,
            ticket,
            taken: false,
            out: false,
        });
        g.next_seq += 1;
        if seq == 0 {
            g.pts0 = Some(pts);
        }
        if let Some(r) = g.opened.map(|o| o.reorder)
            && seq == u64::from(r)
        {
            g.pts_r = Some(pts);
        }
        self.origin.get_or_insert(pts);
        self.last_pts = Some(pts);
        self.since_idr = if idr { 1 } else { since + 1 };
        Ok(FrameIn {
            seq,
            slot,
            idr,
            ticket,
            sei,
        })
    }

    /// Takes back the last [`Program::submit`] (its message was not sent): the slot is the
    /// caller's again and the program is as before. `prev` is what [`Program::snapshot`]
    /// returned before the submit.
    pub fn unsubmit(&mut self, f: &FrameIn, prev: Snapshot) {
        if let Some(g) = self.generation.as_mut()
            && g.next_seq == f.seq + 1
            && g.frames.back().is_some_and(|b| b.seq == f.seq)
        {
            g.frames.pop_back();
            g.next_seq = f.seq;
            if f.seq == 0 {
                g.pts0 = None;
            }
            if g.pts_r.is_some() && g.opened.is_some_and(|o| u64::from(o.reorder) == f.seq) {
                g.pts_r = None;
            }
            if let Some(s) = g.slots.get_mut(usize::from(f.slot)) {
                *s = SlotState::Caller;
            }
            self.origin = prev.origin;
            self.last_pts = prev.last_pts;
            self.since_idr = prev.since_idr;
        }
    }

    /// What [`Program::unsubmit`] restores.
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            origin: self.origin,
            last_pts: self.last_pts,
            since_idr: self.since_idr,
        }
    }

    /// A new cap: checked against the session, then its ticket.
    pub fn set_rate(&mut self, cap: RateCap) -> Result<u32, ParamError> {
        self.params.check_cap(&cap)?;
        self.ticket = self.ticket.wrapping_add(1).max(1);
        self.caps.push_back((self.ticket, cap));
        Ok(self.ticket)
    }

    /// `End` was sent.
    pub fn end_sent(&mut self) {
        if let Some(g) = self.generation.as_mut() {
            g.end_sent = true;
        }
    }

    /// `Ended`: only after `End`, and only when every picture is out.
    pub fn on_ended(&mut self) -> Result<(), Violation> {
        let g = self
            .generation
            .as_ref()
            .ok_or(Violation::Unexpected("Ended"))?;
        if !g.end_sent || g.in_flight() > 0 {
            return Err(Violation::Unexpected("Ended before every picture is out"));
        }
        Ok(())
    }

    /// `Taken`: the worker gives back the slot of the oldest picture it has not given back.
    pub fn on_taken(&mut self, slot: u16) -> Result<(), Violation> {
        let g = self
            .generation
            .as_mut()
            .ok_or(Violation::Unexpected("Taken"))?;
        let Some(SlotState::Worker(seq)) = g.slots.get(usize::from(slot)).copied() else {
            return Err(Violation::Slot(slot));
        };
        let oldest = g.frames.iter().find(|f| !f.taken).map(|f| f.seq);
        if oldest != Some(seq) {
            return Err(Violation::Slot(slot));
        }
        if let Some(f) = g.frame_mut(seq) {
            f.taken = true;
        }
        g.slots[usize::from(slot)] = SlotState::Free;
        Ok(())
    }

    /// `Au`: every check; the ring's space for it is accounted for and returned at once (the
    /// caller copies the bytes before it tells the worker). Returns the validated picture and
    /// the ring's advance (the watchdog's evidence of progress).
    pub fn on_au(&mut self, a: &AuDesc) -> Result<(ValidAu, Advanced), Violation> {
        let latest = self.ticket;
        let period = self.period_ceil();
        let g = self
            .generation
            .as_mut()
            .ok_or(Violation::Unexpected("Au"))?;
        let open = g.opened.ok_or(Violation::Unexpected("Au before Opened"))?;
        let f = *g.frame(a.seq).ok_or(Violation::Picture(a.seq))?;
        if !f.taken || f.out {
            return Err(Violation::Picture(a.seq));
        }
        if a.idr != f.idr || (a.idr && a.pic_type != PicType::I) {
            return Err(Violation::Idr(a.seq));
        }
        if a.ticket != f.ticket
            || a.ticket_eager < a.ticket
            || a.ticket_eager < g.last_eager
            || a.ticket_eager > latest
        {
            return Err(Violation::Ticket {
                seq: a.seq,
                ticket: a.ticket,
                eager: a.ticket_eager,
            });
        }
        let k = g.coded;
        let r = u64::from(open.reorder);
        if (k == 0 && a.seq != 0) || a.seq + r < k {
            return Err(Violation::Order {
                seq: a.seq,
                coded: k,
                reorder: open.reorder,
            });
        }
        let held = g.frames.iter().filter(|x| x.taken && !x.out).count() as u64;
        if held > u64::from(open.latency_frames) + 1 {
            return Err(Violation::Latency {
                held,
                latency: open.latency_frames,
            });
        }
        // the ring: exactly where the accounting puts the next access unit
        let mut mirror = g.ring.clone();
        let span = mirror.reserve(a.len);
        if span.map(|s| s.pos) != Some(a.pos) {
            return Err(Violation::Ring {
                pos: a.pos,
                len: a.len,
                expected: span.map(|s| s.pos),
            });
        }
        let Some(span) = span else {
            return Err(Violation::Unexpected("ring"));
        };
        let upto = span.pos + u64::from(span.len);
        let adv = mirror
            .consumed(upto)
            .map_err(|_| Violation::Unexpected("ring"))?;
        // decoding time: the PTS of the picture R before in submission order
        let dts = if k >= r {
            g.frame(k - r).map(|x| x.pts)
        } else {
            match (g.pts0, g.pts_r, g.frame(k).map(|x| x.pts)) {
                (Some(p0), Some(pr), Some(pk)) => Some(pk - (pr - p0)),
                // fewer than R+1 pictures (an early End): whole periods before the first
                (Some(p0), _, _) => Some(p0 - (r - k) as i64 * period),
                _ => None,
            }
        };
        let dts = dts.ok_or(Violation::Picture(a.seq))?;
        if dts > f.pts || self.last_dts.is_some_and(|l| dts <= l) {
            return Err(Violation::Order {
                seq: a.seq,
                coded: k,
                reorder: open.reorder,
            });
        }
        // accepted: commit
        let g = self
            .generation
            .as_mut()
            .ok_or(Violation::Unexpected("Au"))?;
        g.ring = mirror;
        g.coded += 1;
        g.last_eager = a.ticket_eager;
        if let Some(x) = g.frame_mut(a.seq) {
            x.out = true;
        }
        // forget the pictures nothing needs any more: out, and not a DTS source
        let keep_from = g.coded.saturating_sub(r);
        while g.frames.front().is_some_and(|x| x.out && x.seq < keep_from) {
            g.frames.pop_front();
            g.base += 1;
        }
        self.last_dts = Some(dts);
        while self.caps.len() > 1 && self.caps.get(1).is_some_and(|c| c.0 <= a.ticket) {
            self.caps.pop_front();
        }
        let offset =
            usize::try_from(span.offset as u64).map_err(|_| Violation::Unexpected("ring"))?;
        Ok((
            ValidAu {
                offset,
                len: a.len,
                upto,
                meta: AuMeta {
                    pts: f.pts,
                    dts,
                    idr: a.idr,
                    pic_type: a.pic_type,
                    qp: f32::from(a.qp_x100) / 100.0,
                    ticket: a.ticket,
                    ticket_eager: a.ticket_eager,
                    generation: g.number,
                },
            },
            adv,
        ))
    }

    /// The bytes of an access unit were copied and checked: its size enters the parent's
    /// buffer model.
    pub fn count_bits(&mut self, meta: &AuMeta, bytes: usize) {
        let rate = self
            .caps
            .iter()
            .rev()
            .find(|c| c.0 <= meta.ticket)
            .map_or(self.params.cap.max_bps, |c| c.1.max_bps);
        let q = self.bucket.drained(rate, meta.dts);
        self.bucket = Bucket {
            queue_bits: q + (bytes as f64) * 8.0,
            at_dts: Some(meta.dts),
        };
    }

    /// The frame rate.
    pub fn rate(&self) -> FrameRate {
        self.params.rate
    }
}

/// The program's state before a submit (see [`Program::unsubmit`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    origin: Option<i64>,
    last_pts: Option<i64>,
    since_idr: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::params::Scan;

    const T: i64 = 3003;

    fn program() -> Program {
        program_n(4)
    }

    fn program_n(n: u16) -> Program {
        let mut p = SessionParams::new(
            704,
            480,
            FrameRate::Fps29_97,
            Scan::InterlacedTff,
            RateCap::with_standard_delay(4_000_000),
        );
        p.idr_interval = n;
        p.ceiling = RateCap::with_standard_delay(8_000_000);
        let mut prog = Program::new(p, 4).unwrap();
        prog.begin_generation().unwrap();
        prog.on_opened(6, 2, 100, 30).unwrap();
        prog
    }

    /// Submits a picture at grid index `i`; returns its message.
    fn send(p: &mut Program, i: i64) -> FrameIn {
        let slot = p.acquire().unwrap();
        p.submit(slot, 1000 + i * T, false, Vec::new()).unwrap()
    }

    /// A well-formed access unit for picture `seq` at the ring's next place.
    fn au(p: &Program, seq: u64, len: u32) -> AuDesc {
        let g = p.generation().unwrap();
        let f = g.frame(seq).unwrap();
        let mut r = g.ring.clone();
        AuDesc {
            seq,
            pos: r.reserve(len).unwrap().pos,
            len,
            idr: f.idr,
            pic_type: if f.idr { PicType::I } else { PicType::P },
            qp_x100: 2500,
            ticket: f.ticket,
            ticket_eager: p.ticket(),
        }
    }

    fn take(p: &mut Program, f: &FrameIn) {
        p.on_taken(f.slot).unwrap();
    }

    #[test]
    fn a_reordered_stream_gets_dts_on_the_grid() {
        let mut p = program();
        let fs: Vec<FrameIn> = (0..4).map(|i| send(&mut p, i)).collect();
        for f in &fs {
            take(&mut p, f);
        }
        // coded order I0 P3 B1 B2 (reorder 2)
        let mut out = Vec::new();
        for seq in [0, 3, 1, 2] {
            let mut a = au(&p, seq, 100);
            if seq != 0 {
                a.pic_type = PicType::B;
            }
            let (v, _) = p.on_au(&a).unwrap();
            out.push((v.meta.pts, v.meta.dts));
        }
        let pts = |i: i64| 1000 + i * T;
        assert_eq!(out[0], (pts(0), pts(-2)));
        assert_eq!(out[1], (pts(3), pts(-1)));
        assert_eq!(out[2], (pts(1), pts(0)));
        assert_eq!(out[3], (pts(2), pts(1)));
        assert!(out.iter().all(|(p, d)| d <= p));
    }

    #[test]
    fn idr_every_n_and_the_phase_survives() {
        let mut p = program();
        let mut idrs = Vec::new();
        for i in 0..12 {
            let f = send(&mut p, i);
            if f.idr {
                idrs.push(i);
            }
            take(&mut p, &f);
            let _ = p.on_au(&au(&p, f.seq, 10)).unwrap();
        }
        assert_eq!(idrs, [0, 4, 8]);
        // a forced one; the phase stays
        let slot = p.acquire().unwrap();
        let f = p.submit(slot, 1000 + 13 * T, true, Vec::new()).unwrap();
        assert!(f.idr);
        take(&mut p, &f);
        let _ = p.on_au(&au(&p, f.seq, 10)).unwrap();
        // a gap (index 12 refused): 14, 15 are not IDR, 16 is
        let mut idrs = Vec::new();
        for i in 14..17 {
            let f = send(&mut p, i);
            idrs.push(f.idr);
            take(&mut p, &f);
            let _ = p.on_au(&au(&p, f.seq, 10)).unwrap();
        }
        assert_eq!(idrs, [false, false, true]);
        // a new worker starts with an IDR picture, and the phase goes on
        assert_eq!(p.begin_generation().unwrap(), 0);
        p.on_opened(6, 0, 100, 30).unwrap();
        let mut idrs = Vec::new();
        for i in 18..25 {
            let f = send(&mut p, i);
            idrs.push(f.idr);
            take(&mut p, &f);
            let _ = p.on_au(&au(&p, f.seq, 10)).unwrap();
        }
        assert_eq!(idrs, [true, false, true, false, false, false, true]);
    }

    /// With a phase the IDR pictures fall where `(index + phase) % N == 0`, after the first.
    #[test]
    fn the_idr_phase_shifts_the_grid() {
        let mut params = program().params().clone();
        params.idr_phase = 3;
        let mut p = Program::new(params, 4).unwrap();
        p.begin_generation().unwrap();
        p.on_opened(6, 2, 100, 30).unwrap();
        let mut idrs = Vec::new();
        for i in 0..10 {
            let f = send(&mut p, i);
            if f.idr {
                idrs.push(i);
            }
            take(&mut p, &f);
            let _ = p.on_au(&au(&p, f.seq, 10)).unwrap();
        }
        assert_eq!(idrs, [0, 1, 5, 9]);
        let mut bad = program().params().clone();
        bad.idr_phase = bad.idr_interval;
        assert!(bad.check().is_err());
    }

    #[test]
    fn idr_spacing_is_bounded_when_the_grid_point_is_missed() {
        let mut p = program();
        let mut idrs = Vec::new();
        // indices 0, 1, 2, 3, 5, 6, 7, 9 ...: 4 and 8 never come
        for i in [0, 1, 2, 3, 5, 6, 7, 9, 10] {
            let f = send(&mut p, i);
            idrs.push(f.idr);
            take(&mut p, &f);
            let _ = p.on_au(&au(&p, f.seq, 10)).unwrap();
        }
        // four pictures after the IDR at 0 the next one must be IDR (5); then 9 by the count
        assert_eq!(
            idrs,
            [true, false, false, false, true, false, false, false, true]
        );
    }

    #[test]
    fn hostile_access_units_are_refused() {
        let mut p = program();
        let f0 = send(&mut p, 0);
        let f1 = send(&mut p, 1);
        // before Taken
        assert_eq!(p.on_au(&au(&p, 0, 10)).unwrap_err(), Violation::Picture(0));
        // Taken out of order, of a free slot, out of range
        assert!(p.on_taken(f1.slot).is_err());
        assert!(p.on_taken(3).is_err());
        assert!(p.on_taken(99).is_err());
        take(&mut p, &f0);
        take(&mut p, &f1);
        // a picture never sent
        let mut a = au(&p, 0, 10);
        a.seq = 7;
        assert!(matches!(p.on_au(&a), Err(Violation::Picture(7))));
        // the first coded picture must be the first picture
        assert!(matches!(
            p.on_au(&au(&p, 1, 10)),
            Err(Violation::Order { .. })
        ));
        // IDR flag and type
        let mut a = au(&p, 0, 10);
        a.idr = false;
        assert!(matches!(p.on_au(&a), Err(Violation::Idr(0))));
        let mut a = au(&p, 0, 10);
        a.pic_type = PicType::P;
        assert!(matches!(p.on_au(&a), Err(Violation::Idr(0))));
        // tickets
        let mut a = au(&p, 0, 10);
        a.ticket = 1;
        assert!(matches!(p.on_au(&a), Err(Violation::Ticket { .. })));
        let mut a = au(&p, 0, 10);
        a.ticket_eager = 5;
        assert!(matches!(p.on_au(&a), Err(Violation::Ticket { .. })));
        // the ring: elsewhere than the next place, larger than half the ring, zero bytes
        let mut a = au(&p, 0, 10);
        a.pos += 1;
        assert!(matches!(p.on_au(&a), Err(Violation::Ring { .. })));
        let mut a = au(&p, 0, 10);
        a.len = (p.ring_bytes() / 2 + 1) as u32;
        assert!(matches!(p.on_au(&a), Err(Violation::Ring { .. })));
        let mut a = au(&p, 0, 10);
        a.len = 0;
        assert!(matches!(p.on_au(&a), Err(Violation::Ring { .. })));
        // none of that changed anything: the honest one passes, and only once
        let a = au(&p, 0, 10);
        let _ = p.on_au(&a).unwrap();
        assert!(matches!(p.on_au(&a), Err(Violation::Picture(0))));
    }

    #[test]
    fn a_picture_coded_too_late_is_refused() {
        let mut p = program_n(30);
        for i in 0..5 {
            let f = send(&mut p, i);
            take(&mut p, &f);
        }
        // reorder 2: coding 0, 2, 3, 4 and then 1 puts 1 at place 4 > 1 + 2
        for seq in [0, 2, 3, 4] {
            let mut a = au(&p, seq, 10);
            if seq != 0 {
                a.pic_type = PicType::P;
            }
            let _ = p.on_au(&a).unwrap();
        }
        let mut a = au(&p, 1, 10);
        a.pic_type = PicType::B;
        assert!(matches!(p.on_au(&a), Err(Violation::Order { seq: 1, .. })));
    }

    #[test]
    fn more_held_back_than_the_latency_is_refused() {
        let mut p = SessionParams::new(
            704,
            480,
            FrameRate::Fps29_97,
            Scan::Progressive,
            RateCap::with_standard_delay(4_000_000),
        );
        p.idr_interval = 30;
        let mut p = Program::new(p, 8).unwrap();
        p.begin_generation().unwrap();
        p.on_opened(2, 0, 100, 30).unwrap();
        let fs: Vec<FrameIn> = (0..4).map(|i| send(&mut p, i)).collect();
        for f in &fs {
            take(&mut p, f);
        }
        assert!(matches!(
            p.on_au(&au(&p, 0, 10)),
            Err(Violation::Latency { .. })
        ));
    }

    #[test]
    fn opened_is_checked() {
        let mut p = program();
        assert!(p.on_opened(6, 2, 100, 30).is_err());
        p.begin_generation().unwrap();
        assert!(p.on_opened(1000, 2, 100, 30).is_err());
        p.begin_generation().unwrap();
        assert!(p.on_opened(6, 3, 100, 30).is_err());
        p.begin_generation().unwrap();
        assert!(p.on_opened(6, 2, 77, 30).is_err());
        p.begin_generation().unwrap();
        assert!(p.on_opened(6, 2, 100, 40).is_err());
        p.begin_generation().unwrap();
        // nothing before Opened
        assert_eq!(p.acquire(), Err(SubmitError::Unavailable));
    }

    #[test]
    fn tickets_are_conservative_and_eager_is_bounded() {
        let mut p = program();
        let f0 = send(&mut p, 0);
        let t = p.set_rate(RateCap::with_standard_delay(2_000_000)).unwrap();
        assert_eq!(t, 1);
        let f1 = send(&mut p, 1);
        assert_eq!((f0.ticket, f1.ticket), (0, 1));
        take(&mut p, &f0);
        take(&mut p, &f1);
        let (v, _) = p.on_au(&au(&p, 0, 10)).unwrap();
        assert_eq!((v.meta.ticket, v.meta.ticket_eager), (0, 1));
        // eager may not go back
        let mut a = au(&p, 1, 10);
        a.pic_type = PicType::P;
        a.ticket_eager = 0;
        assert!(p.on_au(&a).is_err());
        a.ticket_eager = 1;
        assert_eq!(p.on_au(&a).unwrap().0.meta.ticket, 1);
        // above the ceiling, a buffer above 1 s
        assert!(p.set_rate(RateCap::with_standard_delay(9_000_000)).is_err());
        assert_eq!(p.ticket(), 1);
    }

    #[test]
    fn timestamps_and_sei_of_the_caller_are_checked() {
        let mut p = program();
        let f = send(&mut p, 5);
        let slot = p.acquire().unwrap();
        assert!(matches!(
            p.submit(slot, 1000 + 5 * T, false, Vec::new()),
            Err(SubmitError::Timestamp { .. })
        ));
        let bad = vec![Sei {
            payload_type: 1,
            payload: vec![0],
        }];
        assert_eq!(
            p.submit(slot, 1000 + 6 * T, false, bad),
            Err(SubmitError::Sei)
        );
        // a slot the caller does not hold
        assert_eq!(
            p.submit(f.slot, 1000 + 6 * T, false, Vec::new()),
            Err(SubmitError::Stale)
        );
        // unsubmit restores the program
        let snap = p.snapshot();
        let g = p.submit(slot, 1000 + 6 * T, false, Vec::new()).unwrap();
        p.unsubmit(&g, snap);
        let again = p.submit(slot, 1000 + 6 * T, false, Vec::new()).unwrap();
        assert_eq!(again.seq, g.seq);
        // every slot busy
        let _ = p.acquire().unwrap();
        let _ = p.acquire().unwrap();
        assert_eq!(p.acquire(), Err(SubmitError::Full));
    }

    #[test]
    fn ended_only_when_everything_is_out() {
        let mut p = program();
        let f = send(&mut p, 0);
        assert!(p.on_ended().is_err());
        p.end_sent();
        assert!(!p.accepting());
        assert!(p.on_ended().is_err());
        take(&mut p, &f);
        let _ = p.on_au(&au(&p, 0, 10)).unwrap();
        p.on_ended().unwrap();
    }

    #[test]
    fn the_buffer_model_starts_a_new_worker_where_the_old_one_left() {
        let mut p = program();
        // an empty queue: full buffer
        assert_eq!(p.vbv_init_permille(Some(1000)), 1000);
        let f = send(&mut p, 0);
        take(&mut p, &f);
        let (v, _) = p.on_au(&au(&p, 0, 10)).unwrap();
        // 1.5 Mbit in the queue of a 2 Mbit buffer at 4 Mbit/s
        p.count_bits(&v.meta, 1_500_000 / 8);
        let at = v.meta.dts + 2 * T; // the next picture's earliest DTS
        let init = p.vbv_init_permille(Some(at + 2 * T));
        assert!((380..=386).contains(&init), "{init}");
        // long after: drained
        assert_eq!(p.vbv_init_permille(Some(at + 90_000)), 1000);
        // lost pictures are counted when the worker goes
        let _ = send(&mut p, 1);
        assert_eq!(p.begin_generation().unwrap(), 1);
    }
}
