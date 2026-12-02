//! Leaky buckets in exact integer arithmetic: the buffers of the T-STD (Rec. §2.4.2.3–2.4.2.6,
//! p.14–19) that the scheduler must never overflow, and the token bucket that paces a
//! program's video to its delivery rate.
//!
//! Contents are kept in "bit-ticks" (bits × 27 000 000): a buffer draining at `r` bit/s loses
//! exactly `r` bit-ticks per 27 MHz tick, so draining and filling are integer operations with
//! no rounding at all.
//!
//! The bodies are checked by Verus against the contracts of `contracts/blind.rs`, which were
//! written from the standards before this file was read.
#![allow(clippy::manual_map, clippy::len_zero, reason = "the forms Verus takes")]

use vstd::prelude::*;

// (the contracts are used in specifications only, which the plain build erases)
#[allow(unused_imports)]
use crate::contracts as c;

// Verus does not read constants of crates it does not verify: the value is repeated here and
// compared when the crate is compiled.
const _: () = assert!(STC_HZ == tb_ts::STC_HZ);

verus! {

const STC_HZ: u64 = 27_000_000;

/// A buffer of `size` bytes drained at `rate` bit/s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Leaky {
    size: u128,
    rate: u128,
    level: u128,
    at: u64,
}

/// One byte is 216 000 000 bit-ticks (the product of constants, said once for the solver).
pub proof fn lemma_bt()
    ensures
        forall|b: int| #[trigger] c::bt(b) == b * 216_000_000,
{
    assert forall|b: int| #[trigger] c::bt(b) == b * 216_000_000 by {
        assert(b * 8 * c::HZ() == b * 216_000_000) by (nonlinear_arith)
            requires
                c::HZ() == 27_000_000,
        ;
    }
}

const fn bt(bytes: u64) -> (r: u128)
    ensures
        r == c::bt(bytes as int),
        r == bytes * 216_000_000,
{
    proof {
        lemma_bt();
        assert(bytes as int * 8 * (STC_HZ as int) == bytes * 216_000_000) by (nonlinear_arith)
            requires
                STC_HZ == 27_000_000,
        ;
    }
    bytes as u128 * 8 * STC_HZ as u128
}

/// `x / y` rounded up, as `u128::div_ceil` (which Verus has no specification of).
pub(crate) fn div_ceil(x: u128, y: u128) -> (r: u128)
    requires
        y > 0,
    ensures
        r == c::ceil_div(x as int, y as int),
        r * y >= x,
        r > 0 ==> (r - 1) * y < x,
        x == 0 ==> r == 0,
        r <= x,
{
    let d = x / y;
    let m = x % y;
    proof {
        let (xi, yi) = (x as int, y as int);
        vstd::arithmetic::div_mod::lemma_fundamental_div_mod(xi, yi);
        assert(xi == yi * (xi / yi) + xi % yi);
        if xi % yi == 0 {
            // x + y - 1 = y·d + (y − 1)
            vstd::arithmetic::div_mod::lemma_fundamental_div_mod_converse(xi + yi - 1, yi, xi / yi, yi - 1);
        } else {
            vstd::arithmetic::mul::lemma_mul_is_distributive_add(yi, xi / yi, 1);
            vstd::arithmetic::div_mod::lemma_fundamental_div_mod_converse(xi + yi - 1, yi, xi / yi + 1, xi % yi - 1);
        }
        vstd::arithmetic::mul::lemma_mul_is_commutative(yi, xi / yi);
        vstd::arithmetic::mul::lemma_mul_is_distributive_add_other_way(yi, xi / yi, 1);
        vstd::arithmetic::mul::lemma_mul_is_distributive_sub_other_way(yi, xi / yi, 1);
        assert(xi / yi <= xi) by {
            vstd::arithmetic::div_mod::lemma_div_is_ordered_by_denominator(xi, 1, yi);
            vstd::arithmetic::div_mod::lemma_div_basics(xi);
        }
        assert(xi % yi != 0 ==> xi / yi < xi) by {
            if xi % yi != 0 && xi / yi == xi {
                assert(yi * xi >= xi) by (nonlinear_arith) requires yi >= 1, xi >= 0;
            }
        }
    }
    if m > 0 { d + 1 } else { d }
}

impl Leaky {
    /// The buffer in the standard's terms (`contracts/blind.rs`).
    pub closed spec fn view(&self) -> c::Buf {
        c::Buf {
            size: self.size as int / 216_000_000,
            rate: self.rate as int,
            level: self.level as int,
            at: self.at as int,
        }
    }

    /// What every `Leaky` made here keeps: a size of whole bytes, a rate of 64 bits, and a
    /// fullness of at most `2^64` bytes (so no sum below overflows).
    pub closed spec fn wf(&self) -> bool {
        &&& self.size == c::bt(self@.size)
        &&& self.size <= c::bt(u64::MAX as int)
        &&& self.rate <= u64::MAX
        &&& self.level <= c::bt(u64::MAX as int)
    }

    /// An empty buffer of `size_bytes` draining at `rate_bps`, observed at STC `at`.
    pub const fn new(size_bytes: u64, rate_bps: u64, at: u64) -> (r: Self)
        ensures
            c::leaky_new_post(size_bytes, rate_bps, at, r@),
            r.wf(),
    {
        proof {
            lemma_bt();
        }
        Leaky { size: bt(size_bytes), rate: rate_bps as u128, level: 0, at }
    }

    /// Drains up to STC `now` (never backwards).
    pub fn advance(&mut self, now: u64)
        requires
            old(self).wf(),
        ensures
            c::leaky_advance_post(old(self)@, now, final(self)@),
            final(self).wf(),
    {
        proof {
            lemma_bt();
        }
        if now > self.at {
            assert((now - self.at) as u128 * self.rate <= u128::MAX) by (nonlinear_arith)
                requires
                    (now - self.at) as u128 <= u64::MAX,
                    self.rate <= u64::MAX,
            ;
            let d = u128::from(now - self.at) * self.rate;
            assert(d == self@.rate * (now as int - self@.at)) by (nonlinear_arith)
                requires
                    d == (now - self.at) as int * (self.rate as int),
                    self@.rate == self.rate,
                    self@.at == self.at,
            ;
            self.level = self.level.saturating_sub(d);
            self.at = now;
        }
    }

    /// Whether `bytes` more fit at `now`.
    pub fn admits(&mut self, now: u64, bytes: u64) -> (r: bool)
        requires
            old(self).wf(),
        ensures
            c::leaky_admits_post(old(self)@, now, bytes, final(self)@, r),
            final(self).wf(),
    {
        proof {
            lemma_bt();
        }
        self.advance(now);
        self.level + bt(bytes) <= self.size
    }

    /// Adds `bytes` at `now` (the caller checked [`Leaky::admits`]).
    pub fn add(&mut self, now: u64, bytes: u64)
        requires
            old(self).wf(),
            c::leaky_add_pre(old(self)@, now, bytes),
        ensures
            c::leaky_add_post(old(self)@, now, bytes, final(self)@),
            final(self).wf(),
    {
        proof {
            lemma_bt();
        }
        self.advance(now);
        self.level += bt(bytes);
    }

    /// Bytes held at the last observation.
    pub fn bytes(&self) -> (r: u64)
        requires
            self.wf(),
        ensures
            c::leaky_bytes_post(self@, r),
    {
        proof {
            lemma_bt();
        }
        (self.level / bt(1)) as u64
    }

    /// Changes the drain rate from `now` on.
    pub fn set_rate(&mut self, now: u64, rate_bps: u64)
        requires
            old(self).wf(),
        ensures
            c::leaky_set_rate_post(old(self)@, now, rate_bps, final(self)@),
            final(self).wf(),
    {
        proof {
            lemma_bt();
        }
        self.advance(now);
        self.rate = u128::from(rate_bps);
    }

    /// Ticks from the last observation until the buffer is empty, rounded up: the time the
    /// last byte held then leaves it (`u64::MAX` for a buffer that does not drain).
    pub fn drain_ticks(&self) -> (r: u64)
        requires
            self.wf(),
        ensures
            c::leaky_drain_ticks_post(self@, r),
    {
        proof {
            lemma_bt();
        }
        if self.rate == 0 {
            return if self.level == 0 { 0 } else { u64::MAX };
        }
        let t = div_ceil(self.level, self.rate);
        proof {
            let (ti, ri) = (t as int, self.rate as int);
            assert(ri * ti == ti * ri && ri * (ti - 1) == (ti - 1) * ri) by (nonlinear_arith);
            if ti > u64::MAX {
                assert(ri * (u64::MAX - 1) <= ri * (ti - 1)) by (nonlinear_arith)
                    requires
                        ri >= 0,
                        ti > u64::MAX,
                ;
            }
        }
        if t > u64::MAX as u128 { u64::MAX } else { t as u64 }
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

/// The access units of the queue in the standard's terms.
pub open spec fn aus_view(s: Seq<(u64, u128)>) -> Seq<c::AuM> {
    Seq::new(s.len(), |i: int| c::AuM { dts: s[i].0 as int, bytes: s[i].1 as int / 216_000_000 })
}

/// The bit-ticks of the access units of the queue.
pub open spec fn aus_bits(s: Seq<(u64, u128)>) -> int
    decreases s.len(),
{
    if s.len() == 0 {
        0
    } else {
        s[0].1 as int + aus_bits(s.subrange(1, s.len() as int))
    }
}

/// A limit no sum of the model reaches: 2^120 bit-ticks, 10^19 bytes.
pub open spec fn mb_limit() -> int {
    0x1_0000_0000_0000_0000_0000_0000_0000_00
}

proof fn lemma_aus_push(s: Seq<(u64, u128)>, x: (u64, u128))
    ensures
        aus_bits(s.push(x)) == aus_bits(s) + x.1,
    decreases s.len(),
{
    if s.len() == 0 {
        assert(s.push(x).subrange(1, 1) =~= Seq::<(u64, u128)>::empty());
        assert(aus_bits(s.push(x).subrange(1, 1)) == 0);
    } else {
        let t = s.subrange(1, s.len() as int);
        lemma_aus_push(t, x);
        assert(s.push(x).subrange(1, s.len() as int + 1) =~= t.push(x));
    }
}

proof fn lemma_aus_nonneg(s: Seq<(u64, u128)>)
    ensures
        aus_bits(s) >= 0,
    decreases s.len(),
{
    if s.len() > 0 {
        lemma_aus_nonneg(s.subrange(1, s.len() as int));
    }
}

/// The model at a later time has the same buffers.
pub proof fn lemma_mb_at_keeps(m: c::Mb, now: int)
    ensures
        c::mb_at(m, now).mbs == m.mbs,
        c::mb_at(m, now).ebs == m.ebs,
        c::mb_at(m, now).rbx == m.rbx,
        c::mb_at(m, now).within == m.within,
    decreases m.aus.len(),
{
    if m.aus.len() > 0 && m.aus[0].dts <= now {
        let a = c::mb_leak(m, m.aus[0].dts);
        let there = c::min(a.eb, c::bt(m.aus[0].bytes));
        lemma_mb_at_keeps(
            c::Mb {
                eb: a.eb - there,
                owed: a.owed + c::bt(m.aus[0].bytes) - there,
                aus: m.aus.subrange(1, m.aus.len() as int),
                ..a
            },
            now,
        );
    }
}

fn min128(a: u128, b: u128) -> (r: u128)
    ensures
        r == c::min(a as int, b as int),
{
    if a <= b { a } else { b }
}

impl LeakMb {
    /// The buffers in the standard's terms (`contracts/blind.rs`).
    pub closed spec fn view(&self) -> c::Mb {
        c::Mb {
            mbs: self.mbs as int / 216_000_000,
            rbx: self.rbx as int,
            ebs: self.ebs as int / 216_000_000,
            within: match self.total {
                Some(t) => Some(t as int / 216_000_000),
                None => None,
            },
            mb: self.mb as int,
            eb: self.eb as int,
            owed: self.owed as int,
            at: self.at as int,
            aus: aus_view(self.aus@),
        }
    }

    /// What every `LeakMb` made here keeps: sizes and access units of whole bytes, EBn
    /// within its size, and sums below [`mb_limit`].
    pub closed spec fn wf(&self) -> bool {
        &&& self.mbs == c::bt(self@.mbs) && self.mbs <= c::bt(u64::MAX as int)
        &&& self.ebs == c::bt(self@.ebs) && self.ebs <= c::bt(u64::MAX as int)
        &&& match self.total {
            Some(t) => t == c::bt(t as int / 216_000_000) && t <= c::bt(u64::MAX as int),
            None => true,
        }
        &&& self.rbx <= u64::MAX
        &&& self.eb <= self.ebs
        &&& self.mb <= mb_limit()
        &&& self.owed + aus_bits(self.aus@) <= mb_limit()
        &&& forall|i: int|
            0 <= i < self.aus@.len() ==> (#[trigger] self.aus@[i]).1 == c::bt(
                self.aus@[i].1 as int / 216_000_000,
            )
    }

    /// Empty buffers: MBn of `mb_bytes` leaking at `rbx_bps` into EBn of `eb_bytes`, at STC
    /// `at`.
    pub fn new(mb_bytes: u64, rbx_bps: u64, eb_bytes: u64, at: u64) -> (r: Self)
        ensures
            c::leakmb_new_post(mb_bytes, rbx_bps, eb_bytes, at, r@),
            r.wf(),
    {
        proof {
            lemma_bt();
        }
        let r = LeakMb {
            mbs: bt(mb_bytes),
            ebs: bt(eb_bytes),
            rbx: u128::from(rbx_bps),
            mb: 0,
            eb: 0,
            owed: 0,
            at,
            aus: std::collections::VecDeque::new(),
            total: None,
        };
        assert(r@.aus =~= Seq::<c::AuM>::empty());
        r
    }

    /// The same buffers, admitting nothing that would make MBn and EBn together hold more
    /// than `bytes` (`None`: no such bound). A passed-through stream's own buffer, its
    /// vbv_buffer_size: the leak method lets MBn fill while EBn is full, and a receiver that
    /// models the elementary buffer alone sees those bytes as more than the stream's buffer
    /// (SPEC §6.4, the exits from passthrough).
    pub fn within(mut self, bytes: Option<u64>) -> (r: Self)
        requires
            self.wf(),
        ensures
            r.wf(),
            r@ == (c::Mb {
                within: match bytes {
                    Some(b) => Some(b as int),
                    None => None,
                },
                ..self@
            }),
    {
        proof {
            lemma_bt();
        }
        // (was `bytes.map(bt)`)
        self.total = match bytes {
            Some(b) => Some(bt(b)),
            None => None,
        };
        self
    }

    /// The leak from MBn into EBn up to `t`, with no access unit decoded before it.
    fn flow(&mut self, t: u64)
        requires
            old(self).wf(),
        ensures
            final(self).wf(),
            final(self)@ == c::mb_leak(old(self)@, t as int),
            final(self).aus == old(self).aus,
            final(self).mb <= old(self).mb,
            final(self).owed <= old(self).owed,
    {
        proof {
            lemma_bt();
            lemma_aus_nonneg(self.aus@);
        }
        if t <= self.at {
            return;
        }
        assert((t - self.at) as u128 * self.rbx <= u128::MAX) by (nonlinear_arith)
            requires
                (t - self.at) as u128 <= u64::MAX,
                self.rbx <= u64::MAX,
        ;
        let cap = u128::from(t - self.at) * self.rbx;
        assert(cap == self@.rbx * (t as int - self@.at)) by (nonlinear_arith)
            requires
                cap == (t - self.at) as int * (self.rbx as int),
                self@.rbx == self.rbx,
                self@.at == self.at,
        ;
        let room = self.ebs.saturating_sub(self.eb) + self.owed;
        // (was `self.mb.min(cap).min(room)`)
        let x = min128(min128(self.mb, cap), room);
        self.mb -= x;
        let paid = min128(x, self.owed);
        self.owed -= paid;
        self.eb += x - paid;
        self.at = t;
    }

    /// Runs the model up to STC `now` (never backwards): the leak, and each access unit
    /// leaving EBn at its decoding time.
    pub fn advance(&mut self, now: u64)
        requires
            old(self).wf(),
        ensures
            c::leakmb_advance_post(old(self)@, now, final(self)@),
            final(self).wf(),
            final(self)@.mb <= old(self)@.mb,
    {
        proof {
            lemma_bt();
            lemma_mb_at_keeps(self@, now as int);
        }
        // (was `while let Some(&(dts, bits)) = self.aus.front()`, with `pop_front()` last)
        while self.aus.len() > 0
            invariant
                self.wf(),
                c::mb_at(self@, now as int) == c::mb_at(old(self)@, now as int),
                self.mb <= old(self).mb,
            ensures
                self.aus@.len() > 0 ==> self.aus@[0].0 > now,
            decreases self.aus.len(),
        {
            let (dts, bits) = self.aus[0];
            if dts > now {
                break;
            }
            let ghost before = *self;
            self.flow(dts);
            let have = min128(bits, self.eb);
            self.eb -= have;
            proof {
                let s = self.aus@;
                assert(aus_bits(s) == s[0].1 + aus_bits(s.subrange(1, s.len() as int)));
                lemma_aus_nonneg(s.subrange(1, s.len() as int));
            }
            self.owed += bits - have;
            self.aus.pop_front();
            proof {
                let s = before.aus@;
                assert(self.aus@ =~= s.subrange(1, s.len() as int));
                assert(self@.aus =~= before@.aus.subrange(1, before@.aus.len() as int));
                assert(before@.aus[0].dts == dts && before@.aus[0].bytes == bits as int / 216_000_000);
                assert(c::bt(before@.aus[0].bytes) == bits);
            }
        }
        proof {
            assert(self@.aus.len() == self.aus@.len());
            if self@.aus.len() > 0 {
                assert(self@.aus[0].dts == self.aus@[0].0);
            }
        }
        self.flow(now);
    }

    /// Whether `bytes` more of PES payload fit in MBn at `now` (and within the bound of
    /// [`LeakMb::within`]).
    pub fn admits(&mut self, now: u64, bytes: u64) -> (r: bool)
        requires
            old(self).wf(),
        ensures
            c::leakmb_admits_post(old(self)@, now, bytes, final(self)@, r),
            final(self).wf(),
    {
        proof {
            lemma_bt();
        }
        proof {
            lemma_mb_at_keeps(self@, now as int);
        }
        self.advance(now);
        let more = bt(bytes);
        // (was `… && self.total.is_none_or(|t| self.mb + self.eb + more <= t)`)
        self.mb + more <= self.mbs && match self.total {
            None => true,
            Some(t) => self.mb + self.eb + more <= t,
        }
    }

    /// `bytes` of PES payload enter MBn at `now`.
    pub fn add(&mut self, now: u64, bytes: u64)
        requires
            old(self).wf(),
            c::leakmb_add_pre(old(self)@, now, bytes),
        ensures
            c::leakmb_add_post(old(self)@, now, bytes, final(self)@),
            final(self).wf(),
    {
        proof {
            lemma_bt();
            lemma_mb_at_keeps(self@, now as int);
        }
        self.advance(now);
        self.mb += bt(bytes);
    }

    /// An access unit of `bytes` (its PES payload) that starts to enter now leaves EBn at
    /// `dts` (after every one given before it).
    pub fn access_unit(&mut self, dts: u64, bytes: u64)
        requires
            old(self).wf(),
            old(self).pending() + c::bt(bytes as int) <= mb_limit(),
        ensures
            c::leakmb_access_unit_post(old(self)@, dts, bytes, final(self)@),
            final(self).wf(),
    {
        proof {
            lemma_bt();
            lemma_aus_push(self.aus@, (dts, c::bt(bytes as int) as u128));
        }
        self.aus.push_back((dts, bt(bytes)));
        assert(self@.aus =~= old(self)@.aus.push(c::AuM { dts: dts as int, bytes: bytes as int }));
    }

    /// Bit-ticks of the access units given and not yet all through EBn.
    pub closed spec fn pending(&self) -> int {
        self.owed + aus_bits(self.aus@)
    }

    /// Bytes in MBn and in EBn at the last observation.
    pub fn bytes(&self) -> (u64, u64)
        requires
            self.wf(),
    {
        proof {
            lemma_bt();
        }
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
const PACKET: u128 = 40_608_000_000;

/// Times the proofs cover: an STC below 2^63 (10,800 years from 0). The credit of a stream
/// owed for longer at 2^64 bit/s would not fit 128 bits.
pub open spec fn time_ok(now: u64) -> bool {
    now <= 0x7fff_ffff_ffff_ffff
}

impl Tokens {
    /// The bucket in the terms of `contracts/blind.rs`.
    pub closed spec fn view(&self) -> c::Tok {
        c::Tok {
            rate: self.rate as int,
            depth: self.cap as int / 40_608_000_000,
            credit: self.credit as int,
            owed: self.owed,
            at: self.at as int,
        }
    }

    /// What every `Tokens` made here keeps.
    pub closed spec fn wf(&self) -> bool {
        &&& self.cap == (self.cap as int / 40_608_000_000) * 40_608_000_000
        &&& self.cap <= u64::MAX * 40_608_000_000
        &&& self.rate <= u64::MAX
        &&& self.credit <= self.cap + self.at * u64::MAX
        &&& !self.owed ==> self.credit <= self.cap
        &&& time_ok(self.at)
    }

    /// A full bucket of `depth` packets at `rate_bps`, observed at `at`.
    pub const fn new(rate_bps: u64, depth: u64, at: u64) -> (r: Self)
        requires
            time_ok(at),
        ensures
            c::tokens_new_post(rate_bps, depth, at, r@),
            r.wf(),
    {
        proof {
            lemma_packet();
            assert(at * u64::MAX >= 0) by (nonlinear_arith);
        }
        let cap = PACKET * depth as u128;
        Tokens { rate: rate_bps as u128, cap, credit: cap, at, owed: false }
    }

    /// Says from `now` on whether the stream has data that may go. The time up to `now` is
    /// counted as it was said before.
    pub fn set_owed(&mut self, now: u64, owed: bool)
        requires
            old(self).wf(),
            time_ok(now),
        ensures
            c::tokens_set_owed_post(old(self)@, now, owed, final(self)@),
            final(self).wf(),
    {
        proof {
            lemma_packet();
        }
        if owed != self.owed {
            self.advance(now);
            let ghost mid = self@;
            self.owed = owed;
            if !owed {
                self.credit = min128(self.credit, self.cap);
            }
            assert(c::tok_accrued(old(self)@, now as int, mid));
        }
    }

    fn advance(&mut self, now: u64)
        requires
            old(self).wf(),
            time_ok(now),
        ensures
            c::tok_accrued(old(self)@, now as int, final(self)@),
            final(self).wf(),
            final(self).cap == old(self).cap,
    {
        proof {
            lemma_packet();
        }
        if now > self.at {
            proof {
                let (d, r, a) = ((now - self.at) as int, self.rate as int, self.at as int);
                assert(d * r <= d * u64::MAX) by (nonlinear_arith)
                    requires
                        d >= 0,
                        0 <= r <= u64::MAX,
                ;
                assert(a * u64::MAX + d * u64::MAX == (now as int) * u64::MAX) by (nonlinear_arith)
                    requires
                        a + d == now,
                ;
                assert((now as int) * u64::MAX <= 0x7fff_ffff_ffff_ffff * u64::MAX) by (nonlinear_arith)
                    requires
                        0 <= now <= 0x7fff_ffff_ffff_ffff,
                ;
                assert(d * r == self@.rate * (now as int - self@.at)) by (nonlinear_arith)
                    requires
                        d == now as int - self@.at,
                        r == self@.rate,
                ;
            }
            assert(c::max(0, now as int - self@.at) == now as int - self@.at);
            let credit = self.credit + u128::from(now - self.at) * self.rate;
            // (was `credit.min(self.cap)`)
            self.credit = if self.owed { credit } else { min128(credit, self.cap) };
            self.at = now;
        } else {
            assert(c::max(0, now as int - self@.at) == 0);
            assert(self@.rate * 0 == 0);
        }
    }

    /// Whether a packet may go at `now`.
    pub fn ready(&mut self, now: u64) -> (r: bool)
        requires
            old(self).wf(),
            time_ok(now),
        ensures
            c::tokens_ready_post(old(self)@, now, final(self)@, r),
            final(self).wf(),
    {
        proof {
            lemma_packet();
        }
        self.advance(now);
        self.credit >= PACKET
    }

    /// Whether the bucket holds all the credit it can at `now`.
    pub fn full(&mut self, now: u64) -> (r: bool)
        requires
            old(self).wf(),
            time_ok(now),
        ensures
            c::tok_accrued(old(self)@, now as int, final(self)@),
            r <==> final(self)@.credit >= c::tok_cap(final(self)@),
            final(self).wf(),
    {
        proof {
            lemma_packet();
        }
        self.advance(now);
        self.credit >= self.cap
    }

    /// Spends one packet at `now` (the caller checked [`Tokens::ready`]).
    pub fn spend(&mut self, now: u64)
        requires
            old(self).wf(),
            time_ok(now),
        ensures
    // with the credit of a packet (`tokens_spend_pre`), exactly `tokens_spend_post`;
    // without it the credit stops at 0

            exists|mid: c::Tok| #[trigger]
                c::tok_accrued(old(self)@, now as int, mid) && final(self)@ == (c::Tok {
                    credit: c::max(0, mid.credit - c::PKT_BITS() * c::HZ()),
                    ..mid
                }),
            final(self).wf(),
    {
        proof {
            lemma_packet();
        }
        self.advance(now);
        let ghost mid = self@;
        self.credit = self.credit.saturating_sub(PACKET);
        assert(c::tok_accrued(old(self)@, now as int, mid));
    }

    /// Changes the rate from `now` on.
    pub fn set_rate(&mut self, now: u64, rate_bps: u64)
        requires
            old(self).wf(),
            time_ok(now),
        ensures
            c::tokens_set_rate_post(old(self)@, now, rate_bps, final(self)@),
            final(self).wf(),
    {
        self.advance(now);
        let ghost mid = self@;
        self.rate = u128::from(rate_bps);
        assert(c::tok_accrued(old(self)@, now as int, mid));
    }

    /// Ticks from `now` until `packets` more packets can have gone: the credit held counts.
    /// `u64::MAX` when the credit held is not enough and the rate is 0 (never: no public
    /// function of the mux refuses a rate of 0 once it runs), or when it is longer than that.
    pub fn time_for(&mut self, now: u64, packets: u64) -> (r: u64)
        requires
            old(self).wf(),
            time_ok(now),
        ensures
            c::tokens_time_for_post(old(self)@, now, packets, final(self)@, r),
            final(self).wf(),
    {
        proof {
            lemma_packet();
        }
        self.advance(now);
        let need = (PACKET * u128::from(packets)).saturating_sub(self.credit);
        if need > 0 && self.rate == 0 {
            proof {
                assert(packets * c::PKT_BITS() * c::HZ() == 40_608_000_000 * packets)
                    by (nonlinear_arith)
                    requires
                        c::PKT_BITS() == 1504,
                        c::HZ() == 27_000_000,
                ;
            }
            return u64::MAX;
        }
        // (was `need.div_ceil(self.rate.max(1)).min(u128::from(u64::MAX)) as u64`, which at a
        // rate of 0 answered `need` ticks, 1,504 s a packet, for "never")
        let rate = if self.rate >= 1 { self.rate } else { 1 };
        let t = div_ceil(need, rate);
        proof {
            let (ti, ri) = (t as int, rate as int);
            assert(ri * ti == ti * ri && ri * (ti - 1) == (ti - 1) * ri) by (nonlinear_arith);
            assert(packets * c::PKT_BITS() * c::HZ() == 40_608_000_000 * packets) by (nonlinear_arith)
                requires
                    c::PKT_BITS() == 1504,
                    c::HZ() == 27_000_000,
            ;
            if rate == 1 {
                assert(ti * 1 >= need && (ti > 0 ==> (ti - 1) * 1 < need));
            }
            assert(0 * ri == 0);
            if ti > u64::MAX {
                assert(ri * (u64::MAX - 1) <= ri * (ti - 1)) by (nonlinear_arith)
                    requires
                        ri >= 0,
                        ti > u64::MAX,
                ;
            }
        }
        if t > u64::MAX as u128 { u64::MAX } else { t as u64 }
    }

    /// Credit at `now`, in bit-ticks (for choosing who goes first).
    pub fn credit(&mut self, now: u64) -> (r: u128)
        requires
            old(self).wf(),
            time_ok(now),
        ensures
            c::tok_accrued(old(self)@, now as int, final(self)@),
            r == final(self)@.credit,
            final(self).wf(),
    {
        self.advance(now);
        self.credit
    }

    /// The rate, bit/s.
    pub fn rate(&self) -> (r: u64)
        requires
            self.wf(),
        ensures
            r == self@.rate,
    {
        self.rate as u64
    }
}

/// One packet is 40 608 000 000 bit-ticks.
proof fn lemma_packet()
    ensures
        c::PKT_BITS() * c::HZ() == 40_608_000_000,
        forall|d: int| #[trigger] (d * c::PKT_BITS() * c::HZ()) == d * 40_608_000_000,
{
    assert(c::PKT_BITS() * c::HZ() == 40_608_000_000) by (nonlinear_arith)
        requires
            c::PKT_BITS() == 1504,
            c::HZ() == 27_000_000,
    ;
    assert forall|d: int| #[trigger] (d * c::PKT_BITS() * c::HZ()) == d * 40_608_000_000 by {
        assert(d * c::PKT_BITS() * c::HZ() == d * 40_608_000_000) by (nonlinear_arith)
            requires
                c::PKT_BITS() == 1504,
                c::HZ() == 27_000_000,
        ;
    }
}

} // verus!

// The bit-ticks of one 188-byte packet, as it was computed (`bt(188)`).
const _: () = assert!(PACKET == 188 * 8 * tb_ts::STC_HZ as u128);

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
