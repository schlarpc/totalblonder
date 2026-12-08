//! Bounds on what a worker can make the parent do by talking.
//!
//! Every message a worker sends is either **paid for by something the parent sent**, and
//! then validated exactly where that is accounted:
//!
//! | Message | Paid for by | Checked in |
//! |---|---|---|
//! | `Hello`, `Ready` | the start (once each) | the client's state |
//! | `StreamStatus` | an announced stream (two per stream and set, one of them a refusal) | [`crate::pool::Streams::status`] |
//! | `Consumed` | a packet (one each, and it must return space) | [`crate::ring::InputRing::consumed`] |
//! | `Pong` | a ping | [`crate::supervise::Watchdog::pong`] |
//! | `Ended` | an `End` | [`crate::supervise::Watchdog::ended`] |
//!
//! or it **draws on a token bucket** ([`MessageBudget`]): frames, pool requests and
//! retirements, surfaces bound to slots, notes for the log. (A surface is also bound at most
//! once per slot of a pool, so their number is bounded by the pools.) A frame also needs a slot the worker owns, so frames come
//! no faster than the parent gives slots back; the bucket bounds how fast that loop can be
//! driven with frames the parent only drops. An empty bucket is a
//! [`Violation::Flood`]: the worker is killed, and what it wanted done is not done.
//!
//! The worker's stderr is not a message but is read and logged all the same:
//! [`StderrBudget`] bounds its bytes, [`LogLimiter`] the lines that reach the log.
//!
//! Time is an argument ([`Millis`]).

use crate::pool::Violation;
use crate::supervise::Millis;

/// A token bucket: at most `burst` tokens, refilled at `per_sec`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenBucket {
    /// Thousandths of a token (a refill of less than one token per millisecond is kept).
    milli: u64,
    burst: u64,
    per_sec: u64,
    last: Millis,
}

impl TokenBucket {
    /// A full bucket.
    pub fn new(burst: u64, per_sec: u64, now: Millis) -> Self {
        Self {
            milli: burst.saturating_mul(1000),
            burst,
            per_sec,
            last: now,
        }
    }

    fn refill(&mut self, now: Millis) {
        let dt = now.saturating_sub(self.last);
        self.last = self.last.max(now);
        self.milli = self
            .milli
            .saturating_add(dt.saturating_mul(self.per_sec))
            .min(self.burst.saturating_mul(1000));
    }

    /// Takes `n` tokens; false, and nothing taken, if there are fewer.
    pub fn take(&mut self, n: u64, now: Millis) -> bool {
        self.refill(now);
        let need = n.saturating_mul(1000);
        if need > self.milli {
            return false;
        }
        self.milli -= need;
        true
    }

    /// Changes the size and the rate; the tokens in the bucket stay (up to the new size).
    pub fn resize(&mut self, burst: u64, per_sec: u64, now: Millis) {
        self.refill(now);
        self.burst = burst;
        self.per_sec = per_sec;
        self.milli = self.milli.min(burst.saturating_mul(1000));
    }

    /// Whole tokens in the bucket at `now`.
    pub fn available(&mut self, now: Millis) -> u64 {
        self.refill(now);
        self.milli / 1000
    }
}

/// The rates a worker is held to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FloodLimits {
    /// Tokens per second for each announced stream (at least one stream is counted). A frame
    /// costs one. Real time is at most about 190 per second for a stream (48 kHz audio in
    /// frames of 256 samples; video 120): the rest is for catching up after a burst of input.
    pub tokens_per_stream_per_sec: u32,
    /// The bucket holds this many seconds of tokens: the backlog a worker may hand over as
    /// fast as it can decode it (a segment of an HLS input arrives at once).
    pub burst_secs: u32,
    /// Tokens for a pool request (it costs the parent a memfd, a mapping and a descriptor
    /// passed). A stream needs one pool, and another when its frames change size.
    pub pool_request_cost: u32,
    /// Tokens for a surface bound to a slot (`SurfaceBind`: it costs the parent a descriptor
    /// received, checked and kept). A device pool has up to 128 slots, each bound once, in
    /// the first seconds of a stream: they must fit the bucket beside the frames.
    pub surface_bind_cost: u32,
    /// Tokens for a note to the log (`Error`).
    pub note_cost: u32,
    /// Bytes of stderr per second, sustained.
    pub stderr_bytes_per_sec: u32,
    /// Bytes of stderr at once (a panic message with a backtrace is a few kilobytes).
    pub stderr_burst_bytes: u32,
    /// Log lines (notes and stderr lines) per second, sustained; more are counted, not logged.
    pub log_lines_per_sec: u32,
    /// Log lines at once.
    pub log_burst: u32,
}

impl Default for FloodLimits {
    fn default() -> Self {
        Self {
            tokens_per_stream_per_sec: 500,
            burst_secs: 8,
            pool_request_cost: 256,
            surface_bind_cost: 4,
            note_cost: 16,
            stderr_bytes_per_sec: 16 << 10,
            stderr_burst_bytes: 256 << 10,
            log_lines_per_sec: 1,
            // (8: a decoder joining a stream mid-GOP complains of every picture before its
            // first key frame, 32 lines on nixark when the burst was 32; the rest are counted
            // and said with the next line logged)
            log_burst: 8,
        }
    }
}

/// What a message that draws on the bucket costs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cost {
    /// A decoded frame (`Video`, `Audio`).
    Frame,
    /// `NeedPool`.
    PoolRequest,
    /// `RetirePool`.
    PoolRetire,
    /// `SurfaceBind`.
    SurfaceBind,
    /// `Error`: a note for the log.
    Note,
}

/// The token bucket of one worker's unpaid messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageBudget {
    limits: FloodLimits,
    bucket: TokenBucket,
}

impl MessageBudget {
    /// A full budget for one stream.
    pub fn new(limits: FloodLimits, now: Millis) -> Self {
        let (burst, rate) = Self::size(&limits, 1);
        Self {
            limits,
            bucket: TokenBucket::new(burst, rate, now),
        }
    }

    fn size(limits: &FloodLimits, streams: usize) -> (u64, u64) {
        let rate = u64::from(limits.tokens_per_stream_per_sec) * streams.max(1) as u64;
        (rate.saturating_mul(u64::from(limits.burst_secs)), rate)
    }

    /// The parent announced `streams` streams: the rate follows what the parent asked for.
    pub fn set_streams(&mut self, streams: usize, now: Millis) {
        let (burst, rate) = Self::size(&self.limits, streams);
        self.bucket.resize(burst, rate, now);
    }

    /// Pays for one message; an empty bucket is a violation.
    pub fn charge(&mut self, cost: Cost, now: Millis) -> Result<(), Violation> {
        let n = match cost {
            Cost::Frame | Cost::PoolRetire => 1,
            Cost::PoolRequest => self.limits.pool_request_cost,
            Cost::SurfaceBind => self.limits.surface_bind_cost,
            Cost::Note => self.limits.note_cost,
        };
        if self.bucket.take(u64::from(n), now) {
            Ok(())
        } else {
            Err(Violation::Flood("messages"))
        }
    }
}

/// The bytes a worker may write to its stderr.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StderrBudget(TokenBucket);

impl StderrBudget {
    /// A full budget.
    pub fn new(limits: &FloodLimits, now: Millis) -> Self {
        Self(TokenBucket::new(
            u64::from(limits.stderr_burst_bytes),
            u64::from(limits.stderr_bytes_per_sec),
            now,
        ))
    }

    /// Accounts `bytes` read from the worker's stderr; more than the budget is a violation.
    pub fn charge(&mut self, bytes: usize, now: Millis) -> Result<(), Violation> {
        if self.0.take(bytes as u64, now) {
            Ok(())
        } else {
            Err(Violation::Flood("stderr output"))
        }
    }
}

/// Which of a worker's lines reach the log: a token bucket, and a count of the rest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLimiter {
    bucket: TokenBucket,
    suppressed: u64,
    total_suppressed: u64,
}

impl LogLimiter {
    /// A full bucket.
    pub fn new(limits: &FloodLimits, now: Millis) -> Self {
        Self {
            bucket: TokenBucket::new(
                u64::from(limits.log_burst),
                u64::from(limits.log_lines_per_sec),
                now,
            ),
            suppressed: 0,
            total_suppressed: 0,
        }
    }

    /// One line wants to be logged. `Some(n)`: log it, and say that `n` lines before it were
    /// not; `None`: do not log it (it is counted).
    pub fn line(&mut self, now: Millis) -> Option<u64> {
        if self.bucket.take(1, now) {
            Some(std::mem::take(&mut self.suppressed))
        } else {
            self.suppressed += 1;
            self.total_suppressed += 1;
            None
        }
    }

    /// Lines suppressed and not yet reported by a later line (to report when the worker ends).
    pub fn take_suppressed(&mut self) -> u64 {
        std::mem::take(&mut self.suppressed)
    }

    /// Lines suppressed in all.
    pub fn total_suppressed(&self) -> u64 {
        self.total_suppressed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bucket_refills_at_its_rate_up_to_its_size() {
        let mut b = TokenBucket::new(10, 4, 0);
        assert!(b.take(10, 0));
        assert!(!b.take(1, 0));
        // 4 per second: one token after 250 ms, kept in fractions
        assert!(!b.take(1, 249));
        assert!(b.take(1, 250));
        assert_eq!(b.available(1_250), 4);
        assert_eq!(b.available(60_000), 10);
        // time going backwards gives nothing
        assert!(b.take(10, 60_000));
        assert_eq!(b.available(1_000), 0);
        b.resize(2, 1000, 60_000);
        assert_eq!(b.available(61_000), 2);
    }

    /// A worker that sends frames as fast as the parent returns slots is a violation once
    /// the burst is spent; one at the pace of real time, or catching up on a backlog, is not.
    #[test]
    fn a_flood_of_frames_is_a_violation_and_real_time_is_not() {
        let limits = FloodLimits::default();
        // two streams at 190 frames per second each, for ten minutes
        let mut m = MessageBudget::new(limits.clone(), 0);
        m.set_streams(2, 0);
        for i in 0..(600 * 380u64) {
            m.charge(Cost::Frame, i * 1000 / 380).unwrap();
        }
        // a backlog of 3000 frames at once (two audio streams, half a minute), then real time
        let mut m = MessageBudget::new(limits.clone(), 0);
        m.set_streams(2, 0);
        for _ in 0..3000 {
            m.charge(Cost::Frame, 5).unwrap();
        }
        for i in 0..1000u64 {
            m.charge(Cost::Frame, 5 + i * 10).unwrap();
        }
        // a flood: one stream, 100 000 frames in a second
        let mut m = MessageBudget::new(limits.clone(), 0);
        let mut sent = 0u64;
        let flood = (0..100_000u64).find_map(|i| {
            sent = i;
            m.charge(Cost::Frame, i / 100).err()
        });
        assert_eq!(flood, Some(Violation::Flood("messages")));
        // the burst (8 s of 500) and what a second refills, no more
        assert!((4000..=4600).contains(&sent), "{sent}");
    }

    #[test]
    fn pool_requests_and_notes_cost_more() {
        let limits = FloodLimits::default();
        let mut m = MessageBudget::new(limits.clone(), 0);
        // one stream: 4000 tokens; a pool request is 256
        let granted = (0..100)
            .take_while(|_| m.charge(Cost::PoolRequest, 0).is_ok())
            .count();
        assert_eq!(granted, 15);
        // a worker's notes (it sends 32 at most) fit beside its frames
        let mut m = MessageBudget::new(limits, 0);
        for _ in 0..32 {
            m.charge(Cost::Note, 0).unwrap();
        }
        let more = (0..1000)
            .take_while(|_| m.charge(Cost::Note, 0).is_ok())
            .count();
        assert_eq!(more, 4000 / 16 - 32);
    }

    /// A whole device pool of surfaces is bound beside a backlog of frames; binding without
    /// end is a violation.
    #[test]
    fn surface_binds_fit_beside_frames_and_are_bounded() {
        let mut m = MessageBudget::new(FloodLimits::default(), 0);
        m.charge(Cost::PoolRequest, 0).unwrap();
        m.charge(Cost::PoolRequest, 0).unwrap();
        for _ in 0..128 {
            m.charge(Cost::SurfaceBind, 0).unwrap();
            m.charge(Cost::Frame, 0).unwrap();
        }
        let more = (0..10_000)
            .take_while(|_| m.charge(Cost::SurfaceBind, 0).is_ok())
            .count();
        assert_eq!(more, (4000 - 2 * 256 - 128 * 5) / 4);
        assert_eq!(
            m.charge(Cost::SurfaceBind, 0),
            Err(Violation::Flood("messages"))
        );
    }

    #[test]
    fn log_lines_beyond_the_bucket_are_counted_not_logged() {
        let limits = FloodLimits::default();
        let mut l = LogLimiter::new(&limits, 0);
        let logged = (0..10_000).filter(|_| l.line(0).is_some()).count();
        assert_eq!(logged, limits.log_burst as usize);
        assert_eq!(l.total_suppressed(), 10_000 - limits.log_burst as u64);
        // a second later one line passes, and says how many did not
        assert_eq!(l.line(1_000), Some(10_000 - limits.log_burst as u64));
        assert_eq!(l.line(1_000), None);
        assert_eq!(l.take_suppressed(), 1);
        assert_eq!(l.take_suppressed(), 0);
        assert_eq!(l.total_suppressed(), 10_000 - limits.log_burst as u64 + 1);
    }

    #[test]
    fn stderr_beyond_its_budget_is_a_violation() {
        let limits = FloodLimits::default();
        let mut s = StderrBudget::new(&limits, 0);
        // a panic message with a backtrace
        s.charge(8 << 10, 0).unwrap();
        // 16 KiB per call of the client, as fast as it can read
        let calls = (0..1000)
            .take_while(|_| s.charge(16 << 10, 0).is_ok())
            .count();
        assert_eq!(calls, 15);
        assert_eq!(
            s.charge(16 << 10, 0),
            Err(Violation::Flood("stderr output"))
        );
    }
}
