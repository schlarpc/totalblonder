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

/// The multiplexing buffer MBn of a video stream and the elementary buffer EBn it leaks into,
/// by the leak method of Rec. §2.4.2.3 (p.15–16): "when there is PES packet payload data in
/// MBn, and buffer EBn is not full, the PES packet payload is transferred from MBn to EBn at
/// a rate equal to Rbxn. If EBn is full, data are not removed from MBn." Each access unit
/// leaves EBn whole at its decoding time (§2.4.2.3, `td_n(j)`). Only PES payload counts:
/// MBn discards the PES headers (and the adaptation fields never reach it).
///
/// So MBn drains at Rbx only while EBn has room. A stream delivered ahead of the schedule
/// its encoder counted on (from `DTS − D` at more than its rate: a passed CBR stream whose
/// buffer runs full, delivered at a higher grant before a switch) fills EBn, then MBn: a
/// model of MBn alone, draining at Rbx always, let the mux overfill it (`TSTD-MB-OVERFLOW`,
/// 12 to 78 bytes, in the two seconds before switches out of passthrough; found 2026-12-01).
///
/// Contents in bit-ticks, exact, as [`Leaky`]. An access unit decoded before all of it
/// left MBn (an underflow, which the scheduler does not let happen) leaves EBn as it arrives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeakMb {
    mbs: u128,
    ebs: u128,
    rbx: u128,
    mb: u128,
    eb: u128,
    /// Bits of access units decoded before they had all reached EBn: they go through it.
    owed: u128,
    at: u64,
    /// Access units in MBn or EBn: (decoding time, bit-ticks).
    aus: std::collections::VecDeque<(u64, u128)>,
    /// The most MBn and EBn hold together ([`LeakMb::within`]).
    total: Option<u128>,
}

impl LeakMb {
    /// Empty buffers: MBn of `mb_bytes` leaking at `rbx_bps` into EBn of `eb_bytes`, at STC
    /// `at`.
    pub fn new(mb_bytes: u64, rbx_bps: u64, eb_bytes: u64, at: u64) -> Self {
        LeakMb {
            mbs: bt(mb_bytes),
            ebs: bt(eb_bytes),
            rbx: u128::from(rbx_bps),
            mb: 0,
            eb: 0,
            owed: 0,
            at,
            aus: std::collections::VecDeque::new(),
            total: None,
        }
    }

    /// The same buffers, admitting nothing that would make MBn and EBn together hold more
    /// than `bytes` (`None`: no such bound). A passed-through stream's own buffer, its
    /// vbv_buffer_size: the leak method lets MBn fill while EBn is full, and a receiver that
    /// models the elementary buffer alone sees those bytes as more than the stream's buffer
    /// (SPEC §6.4, the exits from passthrough).
    pub fn within(mut self, bytes: Option<u64>) -> Self {
        self.total = bytes.map(bt);
        self
    }

    /// The leak from MBn into EBn up to `t`, with no access unit decoded before it.
    fn flow(&mut self, t: u64) {
        if t <= self.at {
            return;
        }
        let cap = u128::from(t - self.at) * self.rbx;
        let room = self.ebs.saturating_sub(self.eb) + self.owed;
        let x = self.mb.min(cap).min(room);
        self.mb -= x;
        let paid = x.min(self.owed);
        self.owed -= paid;
        self.eb += x - paid;
        self.at = t;
    }

    /// Runs the model up to STC `now` (never backwards): the leak, and each access unit
    /// leaving EBn at its decoding time.
    pub fn advance(&mut self, now: u64) {
        while let Some(&(dts, bits)) = self.aus.front() {
            if dts > now {
                break;
            }
            self.flow(dts);
            let have = bits.min(self.eb);
            self.eb -= have;
            self.owed += bits - have;
            self.aus.pop_front();
        }
        self.flow(now);
    }

    /// Whether `bytes` more of PES payload fit in MBn at `now` (and within the bound of
    /// [`LeakMb::within`]).
    pub fn admits(&mut self, now: u64, bytes: u64) -> bool {
        self.advance(now);
        let more = bt(bytes);
        self.mb + more <= self.mbs && self.total.is_none_or(|t| self.mb + self.eb + more <= t)
    }

    /// `bytes` of PES payload enter MBn at `now`.
    pub fn add(&mut self, now: u64, bytes: u64) {
        self.advance(now);
        self.mb += bt(bytes);
    }

    /// An access unit of `bytes` (its PES payload) that starts to enter now leaves EBn at
    /// `dts` (after every one given before it).
    pub fn access_unit(&mut self, dts: u64, bytes: u64) {
        self.aus.push_back((dts, bt(bytes)));
    }

    /// Bytes in MBn and in EBn at the last observation.
    pub fn bytes(&self) -> (u64, u64) {
        ((self.mb / bt(1)) as u64, (self.eb / bt(1)) as u64)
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

    /// MBn drains at Rbx only while EBn has room (Rec. §2.4.2.3); an access unit decoded
    /// makes room; one decoded before it all arrived goes through EBn.
    #[test]
    fn mbn_waits_for_room_in_ebn() {
        // MBn 1,000 bytes at 8 Mbit/s (1 byte a µs, 27 ticks) into EBn of 2,000 bytes
        let mut m = LeakMb::new(1_000, 8_000_000, 2_000, 0);
        m.access_unit(1_000_000, 1_500);
        m.access_unit(2_000_000, 1_500);
        m.add(0, 1_000);
        assert!(!m.admits(0, 1));
        m.advance(27 * 1_000);
        assert_eq!(m.bytes(), (0, 1_000));
        m.add(27 * 1_000, 1_000);
        m.add(27 * 2_000, 1_000);
        m.advance(27 * 10_000);
        // EBn full: 1,000 bytes stay in MBn
        assert_eq!(m.bytes(), (1_000, 2_000));
        assert!(!m.admits(27 * 10_000, 1));
        // the first access unit decoded: room for the rest
        m.advance(1_000_000 + 27 * 2_000);
        assert_eq!(m.bytes(), (0, 1_500));
        // the second decoded with its bytes all there; a third decoded before any arrives
        // takes them as they come
        m.access_unit(3_000_000, 500);
        m.advance(3_000_000);
        assert_eq!(m.bytes(), (0, 0));
        m.add(3_000_000, 300);
        m.advance(3_000_000 + 27 * 1_000);
        assert_eq!(m.bytes(), (0, 0));
    }

    /// Within a bound, MBn takes nothing that would make MBn and EBn together hold more than
    /// it, though MBn itself has room: the stream's own buffer is the limit.
    #[test]
    fn mbn_and_ebn_within_the_stream_s_buffer() {
        let mut free = LeakMb::new(1_000, 8_000_000, 2_000, 0);
        let mut within = LeakMb::new(1_000, 8_000_000, 2_000, 0).within(Some(2_000));
        for m in [&mut free, &mut within] {
            m.access_unit(1_000_000, 2_000);
            m.add(0, 1_000);
            m.advance(27 * 10_000);
            m.add(27 * 10_000, 1_000);
            m.advance(27 * 20_000);
        }
        // EBn full: MBn may hold 1,000 bytes more without the bound, nothing with it
        assert_eq!(free.bytes(), (0, 2_000));
        assert!(free.admits(27 * 20_000, 1_000));
        assert!(!within.admits(27 * 20_000, 1));
        // the access unit decoded: room again (MBn's own 1,000 bytes)
        assert!(within.admits(1_000_000, 1_000));
        within.add(1_000_000, 1_000);
        within.advance(1_000_000 + 27 * 1_000);
        assert_eq!(within.bytes(), (0, 1_000));
        assert!(within.admits(1_000_000 + 27 * 1_000, 1_000));
        assert!(!within.admits(1_000_000 + 27 * 1_000, 1_001));
    }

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
