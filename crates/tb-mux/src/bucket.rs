//! Leaky buckets in exact integer arithmetic: the buffers of the T-STD (Rec. §2.4.2.3–2.4.2.6,
//! p.14–19) that the scheduler must never overflow, and the token bucket that paces a
//! program's video to its delivery rate.
//!
//! Contents are kept in "bit-ticks" (bits × 27 000 000): a buffer draining at `r` bit/s loses
//! exactly `r` bit-ticks per 27 MHz tick, so draining and filling are integer operations with
//! no rounding at all.

use tb_ts::STC_HZ;

/// A buffer of `size` bytes drained at `rate` bit/s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Leaky {
    size: u128,
    rate: u128,
    level: u128,
    at: u64,
}

const fn bt(bytes: u64) -> u128 {
    bytes as u128 * 8 * STC_HZ as u128
}

impl Leaky {
    /// An empty buffer of `size_bytes` draining at `rate_bps`, observed at STC `at`.
    pub const fn new(size_bytes: u64, rate_bps: u64, at: u64) -> Self {
        Leaky {
            size: bt(size_bytes),
            rate: rate_bps as u128,
            level: 0,
            at,
        }
    }

    /// Drains up to STC `now` (never backwards).
    pub fn advance(&mut self, now: u64) {
        if now > self.at {
            let d = u128::from(now - self.at) * self.rate;
            self.level = self.level.saturating_sub(d);
            self.at = now;
        }
    }

    /// Whether `bytes` more fit at `now`.
    pub fn admits(&mut self, now: u64, bytes: u64) -> bool {
        self.advance(now);
        self.level + bt(bytes) <= self.size
    }

    /// Adds `bytes` at `now` (the caller checked [`Leaky::admits`]).
    pub fn add(&mut self, now: u64, bytes: u64) {
        self.advance(now);
        self.level += bt(bytes);
    }

    /// Bytes held at the last observation.
    pub fn bytes(&self) -> u64 {
        (self.level / bt(1)) as u64
    }

    /// Changes the drain rate from `now` on.
    pub fn set_rate(&mut self, now: u64, rate_bps: u64) {
        self.advance(now);
        self.rate = u128::from(rate_bps);
    }

    /// Ticks from the last observation until the buffer is empty, rounded up: the time the
    /// last byte held then leaves it (`u64::MAX` for a buffer that does not drain).
    pub fn drain_ticks(&self) -> u64 {
        if self.rate == 0 {
            return if self.level == 0 { 0 } else { u64::MAX };
        }
        u64::try_from(self.level.div_ceil(self.rate)).unwrap_or(u64::MAX)
    }
}

/// A token bucket: credit accrues at `rate` bit/s; a packet costs one packet of credit.
///
/// While the stream is idle the credit stops at `depth` packets, so a stream that starts
/// sending cannot run ahead of its rate by more than that. While the stream is *owed*
/// ([`Tokens::set_owed`]: it has data that may go and waits only for a slot) the credit has no
/// limit: slots that went to other streams are made up later, and over any time the stream is
/// owed it gets its whole rate. Without that a stream loses rate every time others hold the
/// slots for longer than `depth` packets of its own rate, falls behind the delivery its
/// encoder counted on, and its access units come late.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tokens {
    rate: u128,
    cap: u128,
    credit: u128,
    at: u64,
    owed: bool,
}

/// Bit-ticks of one 188-byte packet.
const PACKET: u128 = bt(188);

impl Tokens {
    /// A full bucket of `depth` packets at `rate_bps`, observed at `at`.
    pub const fn new(rate_bps: u64, depth: u64, at: u64) -> Self {
        let cap = PACKET * depth as u128;
        Tokens {
            rate: rate_bps as u128,
            cap,
            credit: cap,
            at,
            owed: false,
        }
    }

    /// Says from `now` on whether the stream has data that may go. The time up to `now` is
    /// counted as it was said before.
    pub fn set_owed(&mut self, now: u64, owed: bool) {
        if owed != self.owed {
            self.advance(now);
            self.owed = owed;
            if !owed {
                self.credit = self.credit.min(self.cap);
            }
        }
    }

    fn advance(&mut self, now: u64) {
        if now > self.at {
            let credit = self.credit + u128::from(now - self.at) * self.rate;
            self.credit = if self.owed {
                credit
            } else {
                credit.min(self.cap)
            };
            self.at = now;
        }
    }

    /// Whether a packet may go at `now`.
    pub fn ready(&mut self, now: u64) -> bool {
        self.advance(now);
        self.credit >= PACKET
    }

    /// Whether the bucket holds all the credit it can at `now`.
    pub fn full(&mut self, now: u64) -> bool {
        self.advance(now);
        self.credit >= self.cap
    }

    /// Spends one packet at `now` (the caller checked [`Tokens::ready`]).
    pub fn spend(&mut self, now: u64) {
        self.advance(now);
        self.credit = self.credit.saturating_sub(PACKET);
    }

    /// Changes the rate from `now` on.
    pub fn set_rate(&mut self, now: u64, rate_bps: u64) {
        self.advance(now);
        self.rate = u128::from(rate_bps);
    }

    /// Ticks from `now` until `packets` more packets can have gone: the credit held counts.
    pub fn time_for(&mut self, now: u64, packets: u64) -> u64 {
        self.advance(now);
        let need = (PACKET * u128::from(packets)).saturating_sub(self.credit);
        need.div_ceil(self.rate.max(1)).min(u128::from(u64::MAX)) as u64
    }

    /// Credit at `now`, in bit-ticks (for choosing who goes first).
    pub fn credit(&mut self, now: u64) -> u128 {
        self.advance(now);
        self.credit
    }

    /// The rate, bit/s.
    pub fn rate(&self) -> u64 {
        self.rate as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_owed_stream_keeps_its_rate() {
        // 1 Mbit/s, two packets deep; nothing may go for 100 ms
        let mut idle = Tokens::new(1_000_000, 2, 0);
        let mut owed = idle;
        owed.set_owed(0, true);
        let later = 2_700_000;
        let count = |t: &mut Tokens| {
            let mut n = 0;
            while t.ready(later) {
                t.spend(later);
                n += 1;
            }
            n
        };
        // idle: the two packets of the bucket; owed: those and 100 ms of rate (66 packets)
        assert_eq!(count(&mut idle), 2);
        assert_eq!(count(&mut owed), 68);
        // no longer owed: back to the bucket's depth
        let mut t = Tokens::new(1_000_000, 2, 0);
        t.set_owed(0, true);
        t.set_owed(later, false);
        assert_eq!(count(&mut t), 2);
        // the time for packets counts the credit held
        let mut t = Tokens::new(1_000_000, 2, 0);
        assert_eq!(t.time_for(0, 2), 0);
        assert_eq!(t.time_for(0, 3), 188 * 8 * 27);
    }

    #[test]
    fn transport_buffer_spacing() {
        // TB of 512 bytes at 2 Mbit/s (audio): two packets back to back fit, a third does not
        // until 52 bytes (416 bits, 208 µs = 5 616 ticks) have drained.
        let mut b = Leaky::new(512, 2_000_000, 0);
        assert!(b.admits(0, 188));
        b.add(0, 188);
        b.add(0, 188);
        assert!(!b.admits(0, 188));
        assert!(!b.admits(5_615, 188));
        assert!(b.admits(5_616, 188));
        assert_eq!(b.bytes(), 324);
    }

    #[test]
    fn tokens_pace_to_rate() {
        // 1 Mbit/s: one packet per 1504 µs = 40 608 ticks; depth 2.
        let mut t = Tokens::new(1_000_000, 2, 0);
        let mut sent = 0;
        let mut now = 0;
        while now < 27_000_000 {
            if t.ready(now) {
                t.spend(now);
                sent += 1;
            }
            now += 1000;
        }
        // 664.9 packets per second plus the initial two.
        assert!((665..=667).contains(&sent), "{sent}");
    }
}
