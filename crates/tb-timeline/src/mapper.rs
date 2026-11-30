//! Mapping input timestamps to output times (SPEC §5.3).
//!
//! One [`Mapper`] per input. It holds at most one *session*, a run of input with consistent
//! timestamps, described by the affine map `out = offset + in · (1 + skew)`. The map is kept as a
//! piecewise-linear function that is continuous where the skew changes: when the filtered skew
//! changes, the anchor moves to the current frame, and the anchor's output time is held as an
//! exact rational (units of 10^-9 tick), so changing the skew a million times adds no rounding.
//!
//! Choices where the SPEC is open or ambiguous (each marked `[choice]` in the code):
//! - The "timestamp step against arrival step" rule measures both steps from the last frame that
//!   was consistent (the *reference*), not from the previous frame: a real jump of the input
//!   timestamps shows on one step only, so a per-frame comparison could never last "more than a
//!   few packets". "A few" is [`MapperConfig::jump_packets`] (default 3): the session ends on the
//!   fourth consecutive inconsistent frame.
//! - Only the direction "timestamps ahead of arrivals" counts for that rule. The other direction
//!   (arrivals late against timestamps) is delivery delay, which the jitter buffer exists to
//!   absorb; it is the depth rule's business. Counting it would end a session on every network
//!   stall longer than 500 ms although a 1 s buffer covers it.
//! - "A timestamp goes backwards" compares with the reference: an isolated wild timestamp far in
//!   the future (counted as inconsistent) does not make the next normal frame "backwards". Equal
//!   timestamps are not backwards.
//! - Buffer depth of a frame is `out − arrival` (how long it waits before it is due); the range
//!   is `[0, 2·J]`, checked on consistent frames.
//! - `live_timeout` "beyond the buffer": the session stalls when `now` passes the output time of
//!   the last consistent frame (clamped to `[arrival, arrival + 2·J]` of that frame) plus
//!   `live_timeout`. With a frame that arrived at depth `J`, that is `J + 2 s` after it arrived.
//! - Arrival times that go backwards (a caller error) are taken as equal to the latest one.

use crate::skew::SkewEstimator;
use crate::{SessionEnd, Ticks27, sat};

const PPB: i128 = 1_000_000_000;

/// Parameters of a [`Mapper`] (SPEC §5.3 defaults in [`Default`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MapperConfig {
    /// Jitter-buffer target J (default 1 s).
    pub jitter: Ticks27,
    /// Sliding window of the skew estimate (default 30 s).
    pub skew_window: Ticks27,
    /// Clamp of the skew, parts per million (default 500).
    pub skew_max_ppm: f64,
    /// Difference between timestamp step and arrival step that ends a session (default 500 ms).
    pub reset_threshold: Ticks27,
    /// How long the depth may stay outside `[0, 2J]` (default 5 s).
    pub resync_after: Ticks27,
    /// How long nothing may arrive, beyond the buffer (default 2 s).
    pub live_timeout: Ticks27,
    /// "More than a few packets": the session ends when more than this many consecutive frames
    /// exceed `reset_threshold` (default 3). [choice: the SPEC gives no number]
    pub jump_packets: u32,
    /// Time constant of the depth term (default 10 minutes; zero: no depth term). The skew
    /// estimate corrects the slope of the buffer depth, not the depth: its estimation noise
    /// integrates into a random walk. The depth term adds `(settled − depth) / depth_tau` to
    /// the skew, so the depth returns to the depth the session settled at with this time
    /// constant instead of wandering (the video analog of the audio clock's "small
    /// proportional correction on the audio buffer depth", SPEC §5.4). Both depths are
    /// measured without network delay, on the fastest frame of a skew bucket. The settled
    /// depth is that of the first bucket after the session's first four seconds, brought into
    /// `[J/2, 3J/2]`; it grows (within that) when a later bucket is deeper by 10 ms or more,
    /// as when the decoder was slow for the session's first seconds. It is not `J`: a session's first
    /// picture is often slower than the ones after it (a decoder just opened), so its buffer
    /// is that much deeper than it was set up to be, and working that off moved the map, and
    /// the sound with it, by tens of milliseconds over half an hour (a locked session keeps
    /// that depth too). [choice: the SPEC leaves it open]
    pub depth_tau: Ticks27,
    /// Clamp of the depth term alone, parts per million (default 50): it stays weak beside
    /// the estimate, and the sum is clamped to `skew_max_ppm`.
    pub depth_max_ppm: f64,
    /// The output's frame grid, if the session's first frame is to be put on it: a time on
    /// the grid and the grid's period. The frame is then due at the first grid time `J` or
    /// more after its arrival (default: none, due exactly `J` after).
    ///
    /// The frame clock shows a picture at an output tick, up to a tick's time from where the
    /// mapper put it, and the sound stays where the mapper put it: an input at the output's
    /// rate whose session starts off the grid has its pictures that much off its sound for as
    /// long as the session lasts. Started on the grid, its pictures are shown at their own
    /// times, and the sound, which the same map moves, is with them.
    pub grid: Option<(Ticks27, Ticks27)>,
    /// The output's tick (the time between two of its pictures or fields), if the session is
    /// to be *locked* to the output's clock instead of following the producer's (default:
    /// none, the skew estimate above).
    ///
    /// A map that follows the producer moves all the time, by the estimate's noise if by
    /// nothing else, and with it the input's pictures move against the output's ticks: the
    /// frame clock shows each at a tick, the sound is where the map puts it, and the two are
    /// apart by up to a tick, another amount every few minutes. A locked session maps input
    /// time to output time at the rate of exactly 1, so its pictures stay where the session's
    /// start put them (on the ticks, with `grid`). What the producer's clock is off by shows
    /// in the buffer's depth instead (measured as for `depth_tau`, without network delay,
    /// against the depth the session settled at); when that is off by most of a picture of
    /// the input (one tick for an input at the ticks' rate, two for one at half of it), the
    /// map moves by one whole picture, at [`LOCK_SLEW_PPM`], and is locked again: the frame clock repeats or drops one picture
    /// on the way, as it must for such a producer, and the sound is resampled across it.
    pub lock: Option<Ticks27>,
}

/// How fast a locked session's map moves from one tick to the next, parts per million: a tick
/// of 16.7 ms in 33 s, and what the sound's pitch is off by meanwhile (a hundredth of a
/// semitone).
pub const LOCK_SLEW_PPM: i64 = 500;
/// How much deeper than the depth a following session keeps the buffer must be found before
/// that depth is kept instead (`MapperConfig::depth_tau`): 10 ms, more than a producer at the
/// clamp of the depth term's ±50 parts per million moves it while the first skew estimate
/// settles (about a minute: 3 ms), less than a decoder that was slow at the start leaves.
const DEPTH_GROWTH: i128 = 270_000;
/// Time constant of the end of such a move (the last 2.5 ms), 27 MHz ticks: 5 s.
const LOCK_TAU: i128 = 5 * 27_000_000;

impl Default for MapperConfig {
    fn default() -> Self {
        Self {
            jitter: Ticks27::from_secs(1),
            skew_window: Ticks27::from_secs(30),
            skew_max_ppm: 500.0,
            reset_threshold: Ticks27::from_ms(500),
            resync_after: Ticks27::from_secs(5),
            live_timeout: Ticks27::from_secs(2),
            jump_packets: 3,
            grid: None,
            lock: None,
            depth_tau: Ticks27::from_secs(600),
            depth_max_ppm: 50.0,
        }
    }
}

/// What the mapper made of one frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mapped {
    /// The frame belongs to the current session and is due at this output time.
    At(Ticks27),
    /// The frame (a key frame) starts a new session and is due at `at`; `ended` is why the
    /// previous session ended, if one was running.
    Started {
        /// Output time of the frame (`J` after its arrival).
        at: Ticks27,
        /// Why the previous session ended at this frame, if one was running.
        ended: Option<SessionEnd>,
    },
    /// The session ended at this frame; the frame is not a key frame and is discarded.
    Ended(SessionEnd),
    /// No session and the frame is not a key frame: discarded until the next key frame.
    Waiting,
}

impl Mapped {
    /// The output time, if the frame is to be shown.
    pub fn at(&self) -> Option<Ticks27> {
        match *self {
            Mapped::At(t) | Mapped::Started { at: t, .. } => Some(t),
            Mapped::Ended(_) | Mapped::Waiting => None,
        }
    }
    /// Why a session ended at this frame, if one did.
    pub fn ended(&self) -> Option<SessionEnd> {
        match *self {
            Mapped::Started { ended, .. } => ended,
            Mapped::Ended(e) => Some(e),
            Mapped::At(_) | Mapped::Waiting => None,
        }
    }
}

#[derive(Clone, Debug)]
struct Session {
    anchor_in: i64,
    /// Output time of `anchor_in`, in units of 10^-9 tick.
    anchor_out_n: i128,
    skew_ppb: i64,
    /// The last consistent frame: input time, arrival, output time.
    ref_in: i64,
    ref_arrival: i64,
    ref_out: i64,
    /// Consecutive frames whose timestamp ran ahead of their arrival by the threshold.
    suspects: u32,
    /// Since when the depth has been out of range.
    depth_bad_since: Option<i64>,
    skew: SkewEstimator,
    /// The session's first frame: its input time and its output time (`MapperConfig::lock`:
    /// the line of rate 1 the map is held to).
    start: (i64, i64),
    /// The depth a locked session keeps, once its first bucket has said what it is.
    lock_depth: Option<i64>,
    /// The depth a following session keeps (`MapperConfig::depth_tau`), once the first
    /// bucket after its first four seconds has said what it is.
    depth_ref: Option<i64>,
    /// Buckets in a row that said the depth is off, signed.
    lock_votes: i8,
    /// The input time from the picture before to the last one.
    frame_in: i64,
    /// How far from that line a locked map is to be: whole ticks.
    lock_target: i64,
    /// The estimator's bucket the depth was last looked at for.
    lock_seen: Option<i64>,
    /// Held to a map the caller gives ([`Mapper::pin`]): no skew, no lock moves.
    pinned: bool,
}

impl Session {
    fn start(cfg: &MapperConfig, pts: i64, arrival: i64) -> (Self, i64) {
        let mut out = arrival.saturating_add(cfg.jitter.0);
        if let Some((origin, period)) = cfg.grid
            && period.0 > 0
        {
            // up to the next grid time (never earlier: the buffer keeps its depth)
            let past = (i128::from(out) - i128::from(origin.0)).rem_euclid(i128::from(period.0));
            if past != 0 {
                out = sat(i128::from(out) + i128::from(period.0) - past);
            }
        }
        let mut skew = SkewEstimator::new(cfg.skew_window.0, cfg.skew_max_ppm);
        skew.sample(pts, arrival);
        (
            Self {
                anchor_in: pts,
                anchor_out_n: i128::from(out) * PPB,
                skew_ppb: 0,
                ref_in: pts,
                ref_arrival: arrival,
                ref_out: out,
                suspects: 0,
                depth_bad_since: None,
                skew,
                start: (pts, out),
                lock_depth: None,
                depth_ref: None,
                lock_votes: 0,
                frame_in: 0,
                lock_target: 0,
                lock_seen: None,
                pinned: false,
            },
            out,
        )
    }

    /// Holds the session to the map of rate 1 through `(input, output)`: every frame is
    /// due at `output + (pts − input)` from now on, and neither the skew estimate nor a
    /// lock moves it ([`Mapper::pin`]).
    fn pin(&mut self, (input, output): (i64, i64)) {
        self.anchor_in = input;
        self.anchor_out_n = i128::from(output) * PPB;
        self.skew_ppb = 0;
        self.pinned = true;
    }

    /// Lets go of a pin: the map goes on at rate 1 from where the pin had it, as the line
    /// a locked session keeps (its depth measured again), or following the producer's clock
    /// from there.
    fn unpin(&mut self) {
        if !self.pinned {
            return;
        }
        self.pinned = false;
        self.start = (self.anchor_in, sat(self.anchor_out_n.div_euclid(PPB)));
        self.lock_target = 0;
        self.lock_depth = None;
        self.depth_ref = None;
        self.lock_votes = 0;
        self.lock_seen = None;
    }

    fn map_n(&self, pts: i64) -> i128 {
        let d = i128::from(pts) - i128::from(self.anchor_in);
        // |d| < 2^65, factor < 2^31: the product fits i128.
        self.anchor_out_n + d * (PPB + i128::from(self.skew_ppb))
    }

    fn map(&self, pts: i64) -> i64 {
        sat(self.map_n(pts).div_euclid(PPB))
    }

    /// The depth of the fastest frame of the newest closed skew bucket: how long it waits
    /// before it is due (`out − arrival` at the transit floor: network delay and a slow
    /// decoder only ever make a frame later, so this is the depth the jitter buffer really
    /// has), with that frame's input time.
    fn floor_depth(&self) -> Option<(i64, i128)> {
        let (x, d) = self.skew.floor()?;
        Some((x, i128::from(self.map(x)) - (i128::from(x) + i128::from(d))))
    }

    /// Notes the depth the session keeps (`MapperConfig::depth_tau`): that of the first
    /// bucket after the session's first four seconds (a source that starts with what it has
    /// in hand delivers those all at once, each earlier against its time than anything after),
    /// brought into `[J/2, 3J/2]`; then a bucket deeper by [`DEPTH_GROWTH`] or more (within
    /// `3J/2`): the depth was measured while the frames came late.
    fn settle_depth(&mut self, cfg: &MapperConfig) {
        let Some((x, depth)) = self.floor_depth() else {
            return;
        };
        if i128::from(x) < i128::from(self.start.0) + 4 * 27_000_000 {
            return;
        }
        let j = i128::from(cfg.jitter.0);
        let keep = match self.depth_ref.map(i128::from) {
            None => depth.clamp(j / 2, j * 3 / 2),
            Some(r) if depth - r >= DEPTH_GROWTH && depth * 2 <= j * 3 => depth,
            Some(r) => r,
        };
        self.depth_ref = Some(sat(keep));
    }

    /// The depth term of the skew in parts per billion: `(settled − depth) / depth_tau`,
    /// clamped to `depth_max_ppm` (`MapperConfig::depth_tau`), `depth` that of the newest
    /// bucket ([`Session::floor_depth`]) and `settled` what [`Session::settle_depth`] keeps.
    /// A buffer shallower than it settled at raises the skew (output times move later), a
    /// deeper one lowers it. Integer arithmetic: the term is exact and has no state.
    fn depth_term_ppb(&self, cfg: &MapperConfig) -> i64 {
        let tau = i128::from(cfg.depth_tau.0);
        if tau <= 0 || cfg.depth_max_ppm.is_nan() || cfg.depth_max_ppm <= 0.0 {
            return 0;
        }
        let (Some((_, depth)), Some(keep)) = (self.floor_depth(), self.depth_ref) else {
            return 0;
        };
        let err = i128::from(keep) - depth;
        let max = (cfg.depth_max_ppm.min(100_000.0) * 1000.0) as i128;
        // |err| < 2^65 and PPB < 2^30: the product fits i128
        sat((err * PPB / tau).clamp(-max, max))
    }

    /// The depth the session keeps (`MapperConfig::depth_tau`), once known.
    fn settled_depth(&self) -> Option<i64> {
        self.depth_ref
    }

    /// Stall deadline: output time of the last consistent frame clamped to its buffer, plus the
    /// live timeout. [choice, see the module documentation]
    fn deadline(&self, cfg: &MapperConfig) -> i64 {
        let hi = self
            .ref_arrival
            .saturating_add(cfg.jitter.0.saturating_mul(2));
        let base = self
            .ref_out
            .max(self.ref_arrival)
            .min(hi.max(self.ref_arrival));
        base.saturating_add(cfg.live_timeout.0)
    }

    /// `MapperConfig::lock`: holds the map to the line of rate 1 through the session's start,
    /// `lock_target` away from it, and moves the target by a tick when the depth says so.
    /// `out` is the map's time for `pts`, the frame at hand.
    fn lock(&mut self, tick: i128, jitter: i64, pts: i64, out: i64) {
        // The map moves by a picture of the input, in whole ticks: a 29.97 Hz input's
        // pictures take two ticks each, and one moved by a single tick would begin on an
        // interlaced program's second field, where the program does not start a picture (it
        // was shown a tick late for as long as the map stayed there: measured, 17 ms).
        let unit = tick
            * (i128::from(self.frame_in) + tick / 2)
                .div_euclid(tick)
                .clamp(1, 4);
        let (in0, out0) = self.start;
        // where the map is from the line
        let dev = i128::from(out) - (i128::from(out0) + i128::from(pts) - i128::from(in0));
        let left = i128::from(self.lock_target) - dev;
        // The depth, once for each bucket the estimator closes (its fastest frame: the depth
        // without network delay), as it will be when the map has come to its target.
        if let Some((x, d)) = self.skew.floor()
            && self.lock_seen != Some(x)
        {
            self.lock_seen = Some(x);
            // The fastest frame of the whole window (half a minute), not of the last bucket:
            // a frame's arrival is when it came out of the decoder, and a decoder in
            // software is tens of milliseconds slower for seconds on end when the pictures
            // are hard or the machine is busy. That is not the producer's clock, and one
            // frame in half a minute that came through as fast as ever says so. (By the
            // last bucket alone, an input decoded in software was moved a picture a minute.)
            //
            // Not the session's first four seconds either: a source that starts with what
            // it has in hand (a file, a connection that begins with its last group of
            // pictures) delivers those all at once, each earlier against its time than
            // anything after them will be.
            let _ = (x, d);
            // TODO: half a minute's fastest frame is still the decoder's output, and a decoder
            // that is slow for longer than that moves the map (see the TODO at the arrival time
            // in `totalblonder::live`). And a producer that is fast fills the buffer to one and a
            // half times `J` before the map moves: half a second more delay, for good. Whether
            // that is wanted, or the depth should come back to `J` by whole pictures, is open.
            let settled = i128::from(in0) + 4 * 27_000_000;
            let Some(depth) = self
                .skew
                .floors()
                .filter(|&(x, _)| i128::from(x) >= settled)
                .map(|(x, d)| i128::from(self.map(x)) - (i128::from(x) + i128::from(d)))
                .max()
            else {
                return self.hold(pts, left);
            };
            let depth = depth + left;
            match self.lock_depth {
                // The first bucket says what depth the session really has: a session's first
                // picture is often slower than the ones after it (a decoder that has just
                // been opened), and the buffer is then that much deeper than it was set up
                // to be. That depth is kept, not worked off: the pictures stay on their
                // ticks. Only one outside half to one and a half times `J` is brought to
                // `J`, by whole ticks.
                None => {
                    let j = i128::from(jitter);
                    let mut keep = depth;
                    if depth * 2 < j || depth * 2 > j * 3 {
                        let ticks = (j - depth) / unit;
                        self.lock_target = sat(i128::from(self.lock_target) + ticks * unit);
                        keep = depth + ticks * unit;
                    }
                    self.lock_depth = Some(sat(keep));
                }
                // Too shallow by three quarters of a tick, three buckets running: a tick
                // later; too deep: a tick earlier. After the step the depth is a quarter of
                // a tick off the other way, so the steps of a steady producer are a tick of
                // its drift apart, and noise makes none.
                // A depth that has grown, to one and a half times `J`, is the depth kept from
                // then on: a session that starts while its pictures come late (a machine
                // that is overloaded for its first minute and a half) finds its real depth
                // when they come on time again, and working that off, a picture a minute,
                // took half an hour in which its sound was off.
                // (By half a picture or more: the quarter a step leaves is not growth.)
                Some(keep)
                    if (depth - i128::from(keep)) * 2 >= unit
                        && depth * 2 <= i128::from(jitter) * 3 =>
                {
                    self.lock_depth = Some(sat(depth));
                    self.lock_votes = 0;
                }
                Some(keep) => {
                    let short = i128::from(keep) - depth;
                    let vote = if short * 4 > unit * 3 {
                        1
                    } else if short * 4 < -unit * 3 {
                        -1
                    } else {
                        0
                    };
                    self.lock_votes = if vote != 0 && vote == self.lock_votes.signum() {
                        self.lock_votes + vote
                    } else {
                        vote
                    };
                    if self.lock_votes.abs() >= 3 {
                        let step = i128::from(self.lock_votes.signum()) * unit;
                        self.lock_target = sat(i128::from(self.lock_target) + step);
                        self.lock_votes = 0;
                    }
                }
            }
        }
        let left = i128::from(self.lock_target) - dev;
        self.hold(pts, left);
    }

    /// The rate that takes a locked map the `left` it has to go to its target.
    fn hold(&mut self, pts: i64, left: i128) {
        let max = i128::from(LOCK_SLEW_PPM) * 1000;
        let ppb = sat((left * PPB / LOCK_TAU).clamp(-max, max));
        if ppb != self.skew_ppb {
            self.anchor_out_n = self.map_n(pts);
            self.anchor_in = pts;
            self.skew_ppb = ppb;
        }
    }

    fn place(&mut self, cfg: &MapperConfig, pts: i64, arrival: i64) -> Result<i64, SessionEnd> {
        let d_in = i128::from(pts) - i128::from(self.ref_in);
        // SPEC §5.3 Discontinuity: "a timestamp goes backwards".
        if d_in < 0 {
            return Err(SessionEnd::Backwards);
        }
        let d_arr = i128::from(arrival) - i128::from(self.ref_arrival);
        let out = self.map(pts);
        // SPEC §5.3 Discontinuity: timestamp step against arrival step, for more than a few
        // packets. [choice: one-sided, from the reference; see the module documentation]
        if d_in - d_arr > i128::from(cfg.reset_threshold.0) {
            self.suspects = self.suspects.saturating_add(1);
            if self.suspects > cfg.jump_packets {
                return Err(SessionEnd::Jump);
            }
            return Ok(out);
        }
        self.suspects = 0;
        if d_in > 0 {
            self.frame_in = sat(d_in);
        }
        self.ref_in = pts;
        self.ref_arrival = arrival;
        self.ref_out = out;
        // SPEC §5.3 Discontinuity: depth outside [0, 2J] for longer than resync_after.
        let depth = i128::from(out) - i128::from(arrival);
        let j = i128::from(cfg.jitter.0);
        if depth < 0 || depth > 2 * j {
            let since = *self.depth_bad_since.get_or_insert(arrival);
            if i128::from(arrival) - i128::from(since) > i128::from(cfg.resync_after.0) {
                return Err(SessionEnd::Depth);
            }
        } else {
            self.depth_bad_since = None;
        }
        // SPEC §5.3 Skew estimate. Re-anchor at this frame so the map stays continuous.
        let estimated = self.skew.sample(pts, arrival);
        if !self.pinned && cfg.lock.is_none() {
            self.settle_depth(cfg);
        }
        if self.pinned {
            // the caller's map: nothing moves it
        } else if let Some(unit) = cfg.lock.filter(|u| u.0 > 0) {
            self.lock(i128::from(unit.0), cfg.jitter.0, pts, out);
        } else if estimated {
            let ppb = self.skew.ppb().saturating_add(self.depth_term_ppb(cfg));
            let max = (cfg.skew_max_ppm.clamp(0.0, 100_000.0) * 1000.0) as i64;
            let ppb = ppb.clamp(-max, max);
            if ppb != self.skew_ppb {
                self.anchor_out_n = self.map_n(pts);
                self.anchor_in = pts;
                self.skew_ppb = ppb;
            }
        }
        Ok(out)
    }
}

/// Maps one input's timestamps to output times (SPEC §5.3).
///
/// Every time is an argument: `arrival` and `now` are readings of the carrier's STC that the
/// caller took; the mapper never reads a clock.
#[derive(Clone, Debug)]
pub struct Mapper {
    cfg: MapperConfig,
    session: Option<Session>,
    last_arrival: Option<i64>,
    /// The map the caller holds sessions to ([`Mapper::pin`]).
    pin: Option<(i64, i64)>,
}

impl Mapper {
    /// A mapper with no session.
    pub fn new(cfg: MapperConfig) -> Self {
        Self {
            cfg,
            session: None,
            last_arrival: None,
            pin: None,
        }
    }

    /// Holds the input to a map the caller gives (`(input time, its output time)`, rate 1),
    /// or lets go of it (`None`). The session running moves onto it at once (its frames due
    /// that much earlier or later: the frame clock drops or repeats pictures across the
    /// move, as at a lock's move), and a session that starts while it is held starts on it,
    /// not `J` after its first frame. Neither the skew estimate nor a lock moves a held map;
    /// the discontinuity rules still end its sessions. Let go, the map goes on at rate 1 from
    /// where it was held ([`MapperConfig::lock`] keeps that line, re-measuring its depth;
    /// otherwise the skew estimate takes over from there).
    ///
    /// This is for an input whose own access units may be passed through
    /// (`tb_passthrough`): such a stream is on its own timeline of rate 1, anchored when it
    /// was verified, and the pictures decoded from the same input must be shown on that same
    /// timeline so that a switch between the two does not move it.
    pub fn pin(&mut self, map: Option<(Ticks27, Ticks27)>) {
        let map = map.map(|(i, o)| (i.0, o.0));
        if map == self.pin {
            return;
        }
        self.pin = map;
        if let Some(s) = &mut self.session {
            match map {
                Some(m) => s.pin(m),
                None => s.unpin(),
            }
        }
    }

    /// The map sessions are held to, if any ([`Mapper::pin`]).
    pub fn pinned(&self) -> Option<(Ticks27, Ticks27)> {
        self.pin.map(|(i, o)| (Ticks27(i), Ticks27(o)))
    }

    /// A decoded frame with input timestamp `pts` (in 27 MHz, made continuous by the caller, for
    /// example with [`crate::Unwrapper`]) arrived at `arrival`; `key` says whether it can start
    /// a session (the first decodable frame after a key frame).
    ///
    /// Evaluates the stall timeout at `arrival` first, then the discontinuity rules. A session
    /// that ends here is replaced by a new one if `key` is set.
    pub fn frame(&mut self, pts: Ticks27, arrival: Ticks27, key: bool) -> Mapped {
        let arrival = match self.last_arrival {
            Some(l) => arrival.0.max(l),
            None => arrival.0,
        };
        self.last_arrival = Some(arrival);
        let mut ended = self.poll(Ticks27(arrival)).err();
        if ended.is_none()
            && let Some(s) = &mut self.session
        {
            match s.place(&self.cfg, pts.0, arrival) {
                Ok(at) => return Mapped::At(Ticks27(at)),
                Err(e) => {
                    self.session = None;
                    ended = Some(e);
                }
            }
        }
        if key {
            // SPEC §5.3 Session start: due J after its arrival, skew 0.
            // TODO: the session's depth is set by this one frame. The first picture after a
            // decoder is opened is slower than the ones after it, and a source that starts with
            // what it has in hand delivers its first pictures early: the depth the session then
            // really has is off `J` by tens to hundreds of milliseconds. A following map works
            // that off at 50 parts per million and moves the sound off its pictures meanwhile; a
            // locked one keeps it (to one and a half times `J`). Better to place the session by
            // the arrivals of its first second, not its first frame.
            let (mut s, mut at) = Session::start(&self.cfg, pts.0, arrival);
            if let Some(m) = self.pin {
                s.pin(m);
                s.start = (m.0, m.1);
                at = s.map(pts.0);
                s.ref_out = at;
            }
            self.session = Some(s);
            Mapped::Started {
                at: Ticks27(at),
                ended,
            }
        } else {
            match ended {
                Some(e) => Mapped::Ended(e),
                None => Mapped::Waiting,
            }
        }
    }

    /// The connection closed: ends the session (SPEC §5.3 Discontinuity). Returns
    /// [`SessionEnd::Closed`] if a session was running.
    pub fn closed(&mut self) -> Option<SessionEnd> {
        self.session.take().map(|_| SessionEnd::Closed)
    }

    /// Evaluate the timeouts at `now` (SPEC §5.3 Gap): ends the session with
    /// [`SessionEnd::Stalled`] once `live_timeout` has passed beyond the buffer with nothing
    /// arriving. A shorter gap is reported by the frame clock as repeats, not here.
    pub fn poll(&mut self, now: Ticks27) -> Result<(), SessionEnd> {
        if let Some(s) = &self.session
            && now.0 > s.deadline(&self.cfg)
        {
            self.session = None;
            return Err(SessionEnd::Stalled);
        }
        Ok(())
    }

    /// Whether a session is running.
    pub fn in_session(&self) -> bool {
        self.session.is_some()
    }

    /// The buffer depth a following session keeps (`MapperConfig::depth_tau`): `None` without
    /// a session or until the first skew bucket after its first four seconds.
    pub fn settled_depth(&self) -> Option<Ticks27> {
        self.session
            .as_ref()
            .and_then(Session::settled_depth)
            .map(Ticks27)
    }

    /// The session's current skew in parts per million (`None` without a session). Positive
    /// when the producer's clock is slow: input time is stretched to match ours.
    pub fn skew_ppm(&self) -> Option<f64> {
        self.session.as_ref().map(|s| s.skew.skew_ppm())
    }

    /// How far a locked session's map is to be from the line it started on, 27 MHz ticks
    /// (whole pictures of the input; `MapperConfig::lock`). It changes when the map is moved
    /// for a producer whose clock is off. `None` without a session.
    pub fn lock_target(&self) -> Option<i64> {
        self.session.as_ref().map(|s| s.lock_target)
    }

    /// The skew the map applies, in parts per billion (the filtered skew quantized).
    pub fn skew_ppb(&self) -> Option<i64> {
        self.session.as_ref().map(|s| s.skew_ppb)
    }

    /// The latest unfiltered skew estimate in parts per million, once there is one.
    pub fn skew_estimate_ppm(&self) -> Option<f64> {
        self.session.as_ref().and_then(|s| s.skew.estimate_ppm())
    }

    /// The output time the current session gives input time `pts`, without changing anything.
    pub fn map(&self, pts: Ticks27) -> Option<Ticks27> {
        self.session.as_ref().map(|s| Ticks27(s.map(pts.0)))
    }

    /// The parameters.
    pub fn config(&self) -> &MapperConfig {
        &self.cfg
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const F30: i64 = 900_000; // 30.000 fps frame period in ticks

    fn ms(v: i64) -> Ticks27 {
        Ticks27::from_ms(v)
    }

    fn mapper() -> Mapper {
        Mapper::new(MapperConfig::default())
    }

    /// Feeds `n` frames at 30 fps from frame index `k0`: pts = pts0 + k·F30, arrival =
    /// arr0 + k·F30. Asserts every frame maps in-session.
    fn run(m: &mut Mapper, k0: i64, n: i64, pts0: i64, arr0: i64) {
        for k in k0..k0 + n {
            let r = m.frame(Ticks27(pts0 + k * F30), Ticks27(arr0 + k * F30), false);
            assert!(matches!(r, Mapped::At(_)), "frame {k}: {r:?}");
        }
    }

    /// A producer at 29.97 pictures a second of its own clock, which runs `ppm` fast, for
    /// `secs` through a locked mapper (grid and lock on the output's ticks), with arrival
    /// jitter of 0 to 20 ms. Returns the share of the pictures after the first minute whose
    /// output time is on a tick (within 0.1 ms), the least and the greatest depth against the
    /// jitter-free arrival, the greatest step of the output time away from a picture's own
    /// 33.4 ms in parts per million, and how the session ended.
    fn locked(ppm: i64, secs: i64) -> (f64, i64, i64, i64, Option<SessionEnd>) {
        const P: i64 = 900_900;
        const UNIT: i64 = 450_450;
        let cfg = MapperConfig {
            grid: Some((Ticks27(0), Ticks27(P))),
            lock: Some(Ticks27(UNIT)),
            ..MapperConfig::default()
        };
        let mut m = Mapper::new(cfg);
        let n = secs * 30;
        let mut seed = 0x9e37_79b9u64;
        let (mut on, mut all, mut dmin, mut dmax, mut step) =
            (0u64, 0u64, i64::MAX, i64::MIN, 0i64);
        let mut last: Option<i64> = None;
        for k in 0..n {
            let real = (i128::from(k * P) * 1_000_000 / i128::from(1_000_000 + ppm)) as i64;
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let arrival = real + 1_350_000 + ((seed >> 33) % 540_000) as i64;
            let r = m.frame(Ticks27(k * P), Ticks27(arrival), k == 0);
            if let Some(e) = r.ended() {
                return (0.0, dmin, dmax, step, Some(e));
            }
            let at = r.at().unwrap().0;
            if let Some(l) = last {
                step = step.max(((at - l - P) * 1_000_000 / P).abs());
            }
            last = Some(at);
            if k > 30 * 60 {
                all += 1;
                let off = at.rem_euclid(UNIT);
                on += u64::from(off.min(UNIT - off) < 2_700);
                let depth = at - (real + 1_350_000);
                dmin = dmin.min(depth);
                dmax = dmax.max(depth);
            }
        }
        (on as f64 / all as f64, dmin, dmax, step, None)
    }

    /// A locked session keeps its pictures on the output's ticks: all of them for a producer
    /// on our clock, and all but the moves from tick to tick for one that is off (a move
    /// every picture of drift, two ticks: 11 minutes at 50 parts per million, 2 at 300; each
    /// takes a minute; a producer that is fast first fills the buffer to one and a half
    /// times `J`). The depth stays within a picture and a half of that range, no
    /// output time ever moves faster than the slew, and no session ends.
    #[test]
    fn a_locked_session_stays_on_the_output_ticks() {
        const UNIT: i64 = 450_450;
        let j = MapperConfig::default().jitter.0;
        for (ppm, least_on) in [
            (0, 1.0),
            (5, 0.97),
            (50, 0.85),
            (-50, 0.85),
            (300, 0.2),
            (-300, 0.2),
        ] {
            let (on, dmin, dmax, step, end) = locked(ppm, 3600);
            assert_eq!(end, None, "{ppm} ppm");
            assert!(on >= least_on, "{ppm} ppm: on a tick {on}");
            // (the start is put on the grid: up to a frame period deeper than J)
            assert!(dmin > j - UNIT * 3, "{ppm} ppm: depth {dmin}..{dmax}");
            assert!(
                dmax < j * 3 / 2 + 900_900 + UNIT * 3,
                "{ppm} ppm: depth {dmin}..{dmax}"
            );
            assert!(step <= LOCK_SLEW_PPM + 1, "{ppm} ppm: step {step}");
        }
    }

    /// A pinned map is the caller's exactly: a session starts on it, a drifting producer does
    /// not move it (a lock would), it moves at once when the pin moves, and let go it goes on
    /// at rate 1 from where it was.
    #[test]
    fn a_pinned_map_is_the_callers() {
        const F: i64 = 900_900;
        let cfg = MapperConfig {
            lock: Some(Ticks27(450_450)),
            grid: Some((Ticks27(0), Ticks27(F))),
            ..MapperConfig::default()
        };
        let mut m = Mapper::new(cfg);
        let pin = (Ticks27(10 * F), Ticks27(500 * F));
        m.pin(Some(pin));
        // the first frame (input 12 F, arriving 40 frames before) starts on the pin, not J
        // (30 frames) after it
        let Mapped::Started { at, .. } = m.frame(Ticks27(12 * F), Ticks27(462 * F), true) else {
            panic!("no session");
        };
        assert_eq!(at.0, 502 * F);
        // a producer 300 ppm fast for 10 minutes: the map stays the pin's
        for k in 13..(13 + 20_000) {
            let arrival = (462 * F) + ((k - 12) * F) * 1_000_000 / 1_000_300;
            match m.frame(Ticks27(k * F), Ticks27(arrival), false) {
                Mapped::At(t) => assert_eq!(t.0, 500 * F + (k - 10) * F),
                other => panic!("{other:?}"),
            }
        }
        // the pin moves: the map with it
        let k = 13 + 20_000;
        m.pin(Some((Ticks27(10 * F), Ticks27(499 * F))));
        assert_eq!(m.map(Ticks27(k * F)).unwrap().0, 499 * F + (k - 10) * F);
        // let go: rate 1 from where it was
        m.pin(None);
        let a = m.map(Ticks27(k * F)).unwrap().0;
        assert_eq!(a, 499 * F + (k - 10) * F);
    }

    /// A session of a mapper with a grid starts on it: at the first grid time `J` or more
    /// after the arrival, and exactly `J` after for an arrival that is on the grid.
    #[test]
    fn a_session_starts_on_the_output_grid() {
        let cfg = MapperConfig {
            grid: Some((Ticks27(1_000), Ticks27(900_900))),
            ..MapperConfig::default()
        };
        let j = cfg.jitter.0;
        for arrival in [0i64, 1, 5_000_000, 123_456_789, 1_000 + 7 * 900_900 - j] {
            let mut m = Mapper::new(cfg);
            let Mapped::Started { at, .. } = m.frame(Ticks27(42), Ticks27(arrival), true) else {
                panic!("no session");
            };
            assert_eq!((at.0 - 1_000).rem_euclid(900_900), 0, "{arrival}");
            assert!(
                (arrival + j..arrival + j + 900_900).contains(&at.0),
                "{arrival}"
            );
            // and the frames after it keep their own spacing
            let Mapped::At(next) =
                m.frame(Ticks27(42 + 900_900), Ticks27(arrival + 900_900), false)
            else {
                panic!("not mapped");
            };
            assert_eq!(next.0 - at.0, 900_900);
        }
    }

    /// SPEC §5.3 Session start: the first key frame is due J after its arrival; non-key frames
    /// before it are discarded; skew starts at 0.
    #[test]
    fn spec_5_3_session_start_places_first_key_frame_j_after_arrival() {
        let mut m = mapper();
        assert_eq!(m.frame(ms(0), ms(100), false), Mapped::Waiting);
        assert!(!m.in_session());
        let r = m.frame(ms(5000), ms(200), true);
        assert_eq!(
            r,
            Mapped::Started {
                at: ms(1200),
                ended: None
            }
        );
        assert_eq!(m.skew_ppm(), Some(0.0));
        // later frames keep the timestamp spacing
        assert_eq!(m.frame(ms(5040), ms(230), false), Mapped::At(ms(1240)));
        assert_eq!(m.map(ms(6000)), Some(ms(2200)));
    }

    /// Result of [`skewed`].
    struct Skewed {
        m: Mapper,
        /// Worst |depth − J| in the last 10 minutes, ticks.
        depth_err: i64,
        /// Depth max − min in the last 10 minutes (drift), ticks.
        depth_spread: i64,
        /// Worst |skew − expected| in the last 10 minutes, ppm.
        skew_err: f64,
        end: Option<SessionEnd>,
    }

    /// Simulates a producer whose clock runs at `(1 + ppm·1e-6)` of ours, 30 fps of its own
    /// timestamps, with deterministic arrival jitter uniform in `[0, jitter)` on a 50 ms transit.
    fn skewed(ppm: i64, secs: i64, jitter: u64) -> Skewed {
        let mut m = mapper();
        let (mut depth_err, mut skew_err) = (0i64, 0f64);
        let (mut dmin, mut dmax) = (i64::MAX, i64::MIN);
        let expected = -(ppm as f64) / (1.0 + ppm as f64 * 1e-6);
        let n = secs * 30;
        let mut seed = 0x1234_5678u64;
        for k in 0..n {
            // our time of frame k: k frame periods of the producer's clock
            let real = (i128::from(k * F30) * 1_000_000 / i128::from(1_000_000 + ppm)) as i64;
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let jit = if jitter > 0 { (seed >> 33) % jitter } else { 0 } as i64;
            let arrival = real + 1_350_000 + jit;
            let r = m.frame(Ticks27(k * F30), Ticks27(arrival), k == 0);
            if let Some(e) = r.ended() {
                let depth_spread = dmax.saturating_sub(dmin);
                return Skewed {
                    m,
                    depth_err,
                    depth_spread,
                    skew_err,
                    end: Some(e),
                };
            }
            if let Some(at) = r.at()
                && k > n - 30 * 600
            {
                // depth against the jitter-free arrival, from the depth the session keeps
                // (that of its first bucket after four seconds)
                let depth = at.0 - (real + 1_350_000);
                let keep = m
                    .settled_depth()
                    .map_or(MapperConfig::default().jitter.0, |t| t.0);
                depth_err = depth_err.max((depth - keep).abs());
                dmin = dmin.min(depth);
                dmax = dmax.max(depth);
                skew_err = skew_err.max((m.skew_ppm().unwrap_or(0.0) - expected).abs());
            }
        }
        let depth_spread = dmax.saturating_sub(dmin);
        Skewed {
            m,
            depth_err,
            depth_spread,
            skew_err,
            end: None,
        }
    }

    /// SPEC §5.3 Skew estimate: a producer 100 ppm fast is followed (skew −100 ppm), and the
    /// buffer depth stays put (without the skew it would drift 0.36 s an hour; the skew corrects
    /// the slope, and the depth term the few ms the depth moved while the first window filled).
    /// With 0–20 ms of uniform arrival jitter the estimate of a 30 s window wanders by up to
    /// 10 ppm, which moves the depth by well under a millisecond.
    #[test]
    fn spec_5_3_skew_follows_producer_100ppm_fast() {
        let r = skewed(100, 1800, 0);
        assert_eq!(r.end, None);
        assert!(r.skew_err < 0.05, "skew error {}", r.skew_err);
        // the depth term brings back the few ms the depth moved while the first window filled
        // (time constant 10 minutes): in the last 10 of the 30 minutes it is within 1 ms of
        // the depth the session settled at (`J` and the 0.5 ms the producer's clock moved it
        // in the session's first seconds) and still closing in
        assert!(
            r.depth_spread < Ticks27::from_ms(1).0,
            "depth drift {}",
            r.depth_spread
        );
        assert!(
            r.depth_err < Ticks27::from_ms(1).0,
            "depth error {}",
            r.depth_err
        );
        let r = skewed(100, 3600, 540_000);
        assert_eq!(r.end, None);
        assert!(r.skew_err < 10.0, "skew error {}", r.skew_err);
        assert!(
            r.depth_spread < Ticks27::from_ms(1).0,
            "depth drift {}",
            r.depth_spread
        );
        // the first frame arrived with up to 20 ms of jitter
        assert!(
            r.depth_err < Ticks27::from_ms(25).0,
            "depth error {}",
            r.depth_err
        );
    }

    /// SPEC §5.3 Skew estimate, the other sign: a producer 100 ppm slow.
    #[test]
    fn spec_5_3_skew_follows_producer_100ppm_slow() {
        let r = skewed(-100, 1800, 0);
        assert_eq!(r.end, None);
        assert!(r.skew_err < 0.05, "skew error {}", r.skew_err);
        // the depth term brings back the few ms the depth moved while the first window filled
        // (time constant 10 minutes): in the last 10 of the 30 minutes it is within 1 ms of
        // the depth the session settled at (`J` and the 0.5 ms the producer's clock moved it
        // in the session's first seconds) and still closing in
        assert!(
            r.depth_spread < Ticks27::from_ms(1).0,
            "depth drift {}",
            r.depth_spread
        );
        assert!(
            r.depth_err < Ticks27::from_ms(1).0,
            "depth error {}",
            r.depth_err
        );
        let r = skewed(-100, 1800, 540_000);
        assert_eq!(r.end, None);
        assert!(r.skew_err < 10.0, "skew error {}", r.skew_err);
        assert!(
            r.depth_spread < Ticks27::from_ms(1).0,
            "depth drift {}",
            r.depth_spread
        );
        assert!(
            r.depth_err < Ticks27::from_ms(25).0,
            "depth error {}",
            r.depth_err
        );
    }

    /// SPEC §5.3 Skew estimate: clamped to ±500 ppm. A producer 2000 ppm fast saturates the
    /// clamp; the remaining 1500 ppm fill the buffer until the depth rule ends the session
    /// (depth > 2J after about 667 s, plus resync_after).
    #[test]
    fn spec_5_3_skew_clamped_at_500ppm() {
        let r = skewed(2000, 600, 0);
        assert_eq!(r.end, None);
        assert_eq!(r.m.skew_ppb(), Some(-500_000));
        assert!(r.m.skew_ppm().unwrap() >= -500.0);
        assert_eq!(r.m.skew_estimate_ppm(), Some(-500.0));
        let r = skewed(2000, 800, 0);
        assert_eq!(r.end, Some(SessionEnd::Depth));
        // slow producer: the buffer drains at 2.5 ms/s, so look before the depth rule fires
        let r = skewed(-3000, 300, 0);
        assert_eq!(r.end, None);
        assert_eq!(r.m.skew_estimate_ppm(), Some(500.0));
        let s = r.m.skew_ppm().unwrap();
        assert!((499.0..=500.0).contains(&s), "{s}");
    }

    /// SPEC §5.3 Discontinuity: the transport connection closed.
    #[test]
    fn spec_5_3_discontinuity_connection_closed() {
        let mut m = mapper();
        assert_eq!(m.closed(), None);
        m.frame(ms(0), ms(0), true);
        assert_eq!(m.closed(), Some(SessionEnd::Closed));
        assert!(!m.in_session());
        assert_eq!(m.closed(), None);
        // The producer reconnects with timestamps from zero, at a key frame
        assert_eq!(m.frame(ms(0), ms(500), false), Mapped::Waiting);
        assert_eq!(
            m.frame(ms(0), ms(510), true),
            Mapped::Started {
                at: ms(1510),
                ended: None
            }
        );
    }

    /// SPEC §5.3 Discontinuity: a timestamp goes backwards (the producer reconnecting without our
    /// noticing the close: timestamps reset to zero). Equal timestamps are not backwards.
    #[test]
    fn spec_5_3_discontinuity_timestamp_backwards() {
        let mut m = mapper();
        m.frame(ms(100_000), ms(0), true);
        run(&mut m, 1, 30, ms(100_000).0, 0);
        // duplicate timestamp: not backwards
        assert!(matches!(
            m.frame(ms(100_000 + 1000), ms(1001), false),
            Mapped::At(_)
        ));
        assert_eq!(
            m.frame(ms(0), ms(1100), false),
            Mapped::Ended(SessionEnd::Backwards)
        );
        assert_eq!(m.frame(ms(33), ms(1133), false), Mapped::Waiting);
        assert_eq!(
            m.frame(ms(66), ms(1166), true),
            Mapped::Started {
                at: ms(2166),
                ended: None
            }
        );
        // a key frame that goes backwards ends and restarts at once
        assert_eq!(
            m.frame(ms(10), ms(1200), true),
            Mapped::Started {
                at: ms(2200),
                ended: Some(SessionEnd::Backwards)
            }
        );
    }

    /// SPEC §5.3 Discontinuity: the timestamp step exceeds the arrival step by more than
    /// reset_threshold for more than a few (3) packets: the fourth ends the session.
    #[test]
    fn spec_5_3_discontinuity_timestamp_jump_for_more_than_a_few_packets() {
        let mut m = mapper();
        m.frame(Ticks27(0), Ticks27(0), true);
        run(&mut m, 1, 59, 0, 0);
        // timestamps jump 10 s ahead while arrivals continue
        let jump = Ticks27::from_secs(10).0;
        for k in 60..63 {
            let r = m.frame(Ticks27(jump + k * F30), Ticks27(k * F30), false);
            assert!(matches!(r, Mapped::At(_)), "{k}: {r:?}");
        }
        assert_eq!(
            m.frame(Ticks27(jump + 63 * F30), Ticks27(63 * F30), false),
            Mapped::Ended(SessionEnd::Jump)
        );
        // with a key frame the fourth frame starts the next session
        let mut m = mapper();
        m.frame(Ticks27(0), Ticks27(0), true);
        run(&mut m, 1, 59, 0, 0);
        for k in 60..63 {
            m.frame(Ticks27(jump + k * F30), Ticks27(k * F30), false);
        }
        assert_eq!(
            m.frame(Ticks27(jump + 63 * F30), Ticks27(63 * F30), true),
            Mapped::Started {
                at: Ticks27(63 * F30 + Ticks27::from_secs(1).0),
                ended: Some(SessionEnd::Jump)
            }
        );
    }

    /// SPEC §5.3 Discontinuity, "for more than a few packets": one wild timestamp (or three) does
    /// not end the session, nor does a jump below reset_threshold.
    #[test]
    fn spec_5_3_discontinuity_jump_needs_more_than_a_few_packets_and_the_threshold() {
        let mut m = mapper();
        m.frame(Ticks27(0), Ticks27(0), true);
        run(&mut m, 1, 59, 0, 0);
        let wild = Ticks27::from_secs(3600).0;
        for k in 60..63 {
            assert!(matches!(
                m.frame(Ticks27(wild), Ticks27(k * F30), false),
                Mapped::At(_)
            ));
        }
        // normal timestamps again: neither backwards nor a jump
        run(&mut m, 63, 60, 0, 0);
        // a forward jump of 400 ms (< 500 ms) is a consistent step
        run(&mut m, 123, 60, Ticks27::from_ms(400).0, 0);
        assert!(m.in_session());
    }

    /// SPEC §5.3 and the one-sided reading of the step rule: late arrivals (a network stall of
    /// 800 ms, then a burst) are absorbed by the buffer and do not end the session.
    #[test]
    fn spec_5_3_network_stall_with_burst_does_not_end_session() {
        let mut m = mapper();
        m.frame(Ticks27(0), Ticks27(0), true);
        run(&mut m, 1, 59, 0, 0);
        let stall_end = 60 * F30 + Ticks27::from_ms(800).0;
        for k in 60..90 {
            // frames 60..84 arrive together at the end of the stall
            let arrival = (k * F30).max(stall_end);
            let r = m.frame(Ticks27(k * F30), Ticks27(arrival), false);
            assert!(matches!(r, Mapped::At(_)), "{k}: {r:?}");
        }
        assert!(m.in_session());
    }

    /// SPEC §5.3 Discontinuity: the depth leaves [0, 2J] for longer than resync_after.
    #[test]
    fn spec_5_3_discontinuity_depth_out_of_range_for_resync_after() {
        // the transit grows by 1.5 s for good: depth J − 1.5 s < 0
        let mut m = mapper();
        m.frame(Ticks27(0), Ticks27(0), true);
        run(&mut m, 1, 59, 0, 0);
        let late = Ticks27::from_ms(1500).0;
        let mut ended_at = None;
        for k in 60..600 {
            let r = m.frame(Ticks27(k * F30), Ticks27(k * F30 + late), false);
            if let Some(e) = r.ended() {
                assert_eq!(e, SessionEnd::Depth);
                ended_at = Some(k);
                break;
            }
        }
        // 5 s at 30 fps after frame 60, exclusive
        assert_eq!(ended_at, Some(60 + 151));
        // out of range for less than resync_after: no end
        let mut m = mapper();
        m.frame(Ticks27(0), Ticks27(0), true);
        run(&mut m, 1, 59, 0, 0);
        for k in 60..180 {
            let r = m.frame(Ticks27(k * F30), Ticks27(k * F30 + late), false);
            assert!(matches!(r, Mapped::At(_)));
        }
        run(&mut m, 180, 300, 0, 0);
        assert!(m.in_session());
    }

    /// SPEC §5.3 Gap: a gap shorter than the live timeout (beyond the buffer) does not end the
    /// session; a longer one ends it with Stalled, reported once.
    #[test]
    fn spec_5_3_gap_shorter_than_live_timeout_keeps_session() {
        let mut m = mapper();
        m.frame(Ticks27(0), Ticks27(0), true);
        run(&mut m, 1, 59, 0, 0);
        let last = 59 * F30;
        // buffer J (1 s) + live_timeout (2 s) after the last arrival
        for dt in [100, 1000, 2000, 2900, 3000] {
            assert_eq!(m.poll(Ticks27(last + Ticks27::from_ms(dt).0)), Ok(()));
        }
        // input resumes after a 2.9 s idle period with consistent timestamps
        let gap = Ticks27::from_ms(2900).0;
        run(&mut m, 60, 30, gap, gap);
        let last = 89 * F30 + gap;
        assert_eq!(
            m.poll(Ticks27(last + Ticks27::from_ms(3001).0)),
            Err(SessionEnd::Stalled)
        );
        assert_eq!(m.poll(Ticks27(last + Ticks27::from_ms(4000).0)), Ok(()));
        assert!(!m.in_session());
    }

    /// SPEC §5.3 Gap: a frame after the live timeout, without a poll in between, ends the old
    /// session with Stalled (the producer wakes after an idle period with timestamps jumped ahead).
    #[test]
    fn spec_5_3_gap_longer_than_live_timeout_ends_session_at_next_frame() {
        let mut m = mapper();
        m.frame(Ticks27(0), Ticks27(0), true);
        run(&mut m, 1, 59, 0, 0);
        let idle = Ticks27::from_secs(60).0;
        assert_eq!(
            m.frame(
                Ticks27(60 * F30 + idle + 7),
                Ticks27(60 * F30 + idle),
                false
            ),
            Mapped::Ended(SessionEnd::Stalled)
        );
        let r = m.frame(Ticks27(61 * F30 + idle + 7), Ticks27(61 * F30 + idle), true);
        assert_eq!(
            r,
            Mapped::Started {
                at: Ticks27(61 * F30 + idle + Ticks27::from_secs(1).0),
                ended: None
            }
        );
    }

    /// Arrival times that go backwards are taken as the latest one; no panic, no end.
    #[test]
    fn arrival_going_backwards_is_clamped() {
        let mut m = mapper();
        m.frame(Ticks27(0), Ticks27(1_000_000), true);
        let r = m.frame(Ticks27(F30), Ticks27(0), false);
        assert!(matches!(r, Mapped::At(_)));
    }

    /// No function takes a clock: the same inputs give the same outputs.
    #[test]
    fn no_clock_same_inputs_same_outputs() {
        let go = || {
            let r = skewed(37, 200, 540_000);
            (r.m.skew_ppb(), r.depth_err, r.end)
        };
        assert_eq!(go(), go());
    }

    /// A producer on our own clock (a file read by this machine) whose first picture comes
    /// 100 ms late, as the first picture of a decoder just opened does, then every picture
    /// within 0 to 20 ms of its time. The buffer is then 100 ms deeper than `J`, and that is
    /// the depth the session keeps: the map does not move to work it off. Until 2026-11-30
    /// the depth term pulled the depth to `J`, and the map moved at its 50 parts per million
    /// (3 ms a minute) for half an hour, the sound with it. Over half an hour after the first
    /// minute the map stays within a millisecond.
    #[test]
    fn a_slow_first_picture_is_kept_not_worked_off() {
        const P: i64 = 900_900;
        let mut m = mapper();
        let mut seed = 0x1234_5678u64;
        let (mut lo, mut hi) = (i64::MAX, i64::MIN);
        for k in 0..30 * 60 * 31 {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let late = if k == 0 { 2_700_000 } else { 0 };
            let arrival = k * P + 1_350_000 + ((seed >> 33) % 540_000) as i64 + late;
            let at = m
                .frame(Ticks27(k * P), Ticks27(arrival), k == 0)
                .at()
                .unwrap()
                .0;
            if k > 30 * 60 {
                lo = lo.min(at - k * P);
                hi = hi.max(at - k * P);
            }
        }
        assert!(hi - lo < 27_000, "the map moved {} µs", (hi - lo) / 27);
        let settled = m.settled_depth().unwrap().0;
        let j = MapperConfig::default().jitter.0;
        assert!(
            settled > j + 90 * 27_000,
            "settled at {} ms",
            settled / 27_000
        );
    }
}
