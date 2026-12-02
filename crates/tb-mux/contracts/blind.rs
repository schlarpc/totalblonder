//! Contracts for `tb-mux`, written from the standards BEFORE reading the implementation
//! (phase 1 of the experiment: contracts from the standards, blind to the code).
//!
//! Sources read: ITU-T H.222.0 (06/2012) ("Rec."), ATSC A/53 Part 3:2013, ATSC A/65:2013,
//! SCTE 54 2024, `docs/SPEC.md` §5.1, §6, §7.6, and the crate's public API (doc comments,
//! type definitions, signatures of public items; `scratchpad/mux-blind/api.py` printed them).
//! Nothing else: no function body, no private field, no test.
//!
//! Form: every public type gets an abstract model (a ghost value in the standard's units) and
//! every public function a pair of predicates over models, `*_pre` and `*_post`. Phase 2
//! defines each type's view from its private fields and puts
//! `requires f_pre(old(self)@, ..)`, `ensures f_post(old(self)@, .., self@, r)` on the real
//! function. This file checks alone:
//! `nix run .#verus -- --crate-type=lib --edition 2024 crates/tb-mux/contracts/blind.rs`.
//!
//! Units. Bytes are bytes, rates are bit/s, times are 27 MHz ticks (Rec. §2.4.2.1). A buffer
//! fullness is exact only as a rational; it is written here in bit-ticks, `bits × 27 000 000`,
//! in which a buffer drained at `r` bit/s loses exactly `r` per tick. `bt(n)` is `n` bytes.
//! A transport packet is 188 bytes and enters a transport buffer whole.

//!
//! [Phase 2, form only: the constants below were `spec const`s as written blind; Verus expands
//! those to an `unsafe` block, which this crate forbids, so they are `spec fn`s now. Every
//! other change made after the code was read is marked "[phase 2".]
//!
//! # What the standards demand that this API cannot express
//!
//! 1. **TBsys and Bsys are per program, the API's are described per PID.** Rec. §2.4.2.3: the
//!    packets of PID 0 and of the selected program's program_map_PID enter ONE TBsys (512
//!    bytes, 1 Mbit/s) and from it ONE Bsys. `carousel`'s module text gives "every table PID"
//!    a transport buffer of its own. A PAT packet and a PMT packet back to back are then 376
//!    bytes in two buffers by the code's account and in one by the standard's (`SysM`).
//!    [Fixed 2026-12-02: the carousel admits a PAT or PMT packet against the TBsys of every
//!    program it enters, and `carousel_may_send` is the contract of its admission, whole.]
//! 2. **Rsys depends on the transport rate** (eq. 2-7); `Carousel::new` is not given the
//!    rate. 80 kbit/s is the least value, so a model at 80 kbit/s is safe, and only slow
//!    above 40 Mbit/s.
//! 3. **The cycle limits cannot be refused.** `Periods` is a plain struct: nothing rejects a
//!    PAT period above 100 ms, a zero period, or a table set whose base tables need more than
//!    `TABLE_BUDGET_BPS` (many programs: each PMT is at least one packet per 400 ms, 3,760
//!    bit/s; the budget is fixed, the number of programs is not). `Mux::new` has no error
//!    for either, and `Carousel::set` returns nothing. `TableStat::max_gap` is start to
//!    start; the standards measure from the LAST byte of one occurrence to the next.
//!    [2026-12-02: the budget follows what the base tables need (`carousel::budget_for`),
//!    and `carousel::check_tables` says whether a table set keeps its intervals, which the
//!    configuration loader asks for every carrier. A period is still not refused: one of 0
//!    no longer divides.]
//! 4. **The PCR limit is on the wire, the configuration's is on the timer.**
//!    `ConfigError::PcrInterval` accepts "(0, 100 ms]"; a PCR due after exactly 100 ms goes
//!    later than 100 ms (`program_legal`). [Settled 2026-12-02: the interval is the most on
//!    the wire. A PCR is due early by what it may wait (`pcr_lead`), and an interval the
//!    carrier cannot keep is refused (`min_pcr_interval`, `ConfigError::PcrIntervalShort`),
//!    so 100 ms is a legal value again.]
//! 5. **Zero rates below `Mux::new`.** `Mux::set_video_rate(key, 0)`, `VideoAu::max_bps =
//!    Some(0)`, `VideoReconfig::rate_bps = Some(0)`, `Tokens::set_rate(_, 0)`,
//!    `SlotClock::ticks_for(_, 0)` have no error to return; whatever divides by the rate
//!    must be total. [2026-12-02: it is, and a test gives each of them a 0:
//!    `a_video_rate_of_zero_does_not_panic`.]
//! 6. **MBn holds PES headers** until the payload after them is transferred; `LeakMb`'s text
//!    counts "only PES payload". `VideoTstd::mpeg2` takes any `vbv_bits`; MBS at Main level
//!    subtracts it from VBVmax. [Open, 2026-12-02: checked against Rec. §2.4.2.3 and real by
//!    its text. While EBn is not full a header leaves with the payload byte after it, at
//!    once; while EBn is full, MBn keeps the header of every PES whose first payload byte
//!    waits in it, 19 bytes each, which `LeakMb` does not count. Not pinned: `tb-ts-verify`
//!    leaves the headers out too, and a stream that fills EBn is one sent ahead of its
//!    encoder's schedule, which the mux holds within its vbv_buffer_size (`within`), where
//!    MBn is then empty.]
//! 7. **TBn and TBsys "shall empty at least once every second", MBn too** (Rec. §2.4.2.6).
//!    No function reports or enforces it; it follows only if every stream's rate is below
//!    its Rx (and Rbx), which `Mux::new` does not check (`rate_bps` against `rx_bps`).
//! 8. **A packet arrives over its slot, a byte leaves TBn at Rx.** The API's times are slot
//!    starts. "Delivered by its DTS" in the standard is: every byte in EBn (through TBn and
//!    MBn) at `td`; `ProgramStats::min_dts_margin` is to the end of the last packet's slot.
//!    [2026-12-02: the lateness test now leaves, after the last packet, the time of one
//!    packet at the stream's rate and 32 slots (`late_decision_ok`). A stream below its Rx
//!    has one packet in TBn, which leaves within a packet's time at the stream's rate, so
//!    the way through TBn is inside that; MBn drains faster than a stream within its rate
//!    fills it. Not a bound for the last packets of a stream sent back to back from owed
//!    credit into a slow TBn (H.264 with a low HRD rate). Not pinned.]
//! 9. **EBn** is the encoder's promise; the mux can only keep `DTS − D` and the rate.
//!    `LeakMb::add` cannot refuse, and `Tokens::spend` cannot refuse ("the caller checked").
//! 10. **The pacer.** `Mux::skip_to` drops slots; every interval above is then longer by
//!    what was skipped. Nothing in this crate can bound it.

#![allow(unused, non_snake_case)]
use vstd::prelude::*;

verus! {

// ───────────────────────────── constants of the standards ─────────────────────────────

/// system_clock_frequency, Hz (Rec. §2.4.2.1).
pub open spec fn HZ() -> int {
    27_000_000
}
/// A transport packet, bytes (Rec. §2.4.3.2).
pub open spec fn PKT() -> int {
    188
}
/// A transport packet, bits.
pub open spec fn PKT_BITS() -> int {
    1504
}
/// TBSn = TBSsys = 512 bytes (Rec. §2.4.2.3: "The transport buffer size is fixed at 512 bytes").
pub open spec fn TBS() -> int {
    512
}
/// Rxn for audio other than ADTS: 2 Mbit/s (Rec. §2.4.2.3).
pub open spec fn RX_AUDIO() -> int {
    2_000_000
}
/// Rxsys (and "systems data"): 1 Mbit/s (Rec. §2.4.2.3).
pub open spec fn RX_SYS() -> int {
    1_000_000
}
/// BSsys = 1536 bytes (Rec. §2.4.2.3, "Systems").
pub open spec fn BS_SYS() -> int {
    1536
}
/// PSIP smoothing buffer: sb_size 1024 bytes, sb_leak_rate 625 × 400 bit/s (A/65 §7.1;
/// SCTE 54 §7.8.1.2), one per PID: base_PID 0x1FFB, each EIT PID, each ETT PID. Whole
/// transport packets of the PID enter it (Rec. §2.6.30).
pub open spec fn SB_BYTES() -> int {
    1024
}
pub open spec fn SB_BPS() -> int {
    250_000
}
/// PCR interval: at most 0.1 s between the bytes with the last bit of consecutive PCR bases
/// on a program's PCR_PID (Rec. §2.7.2).
pub open spec fn PCR_MAX() -> int {
    2_700_000
}
/// Table cycle limits, ticks. PAT 100 ms and PMT 400 ms, from the byte with the last bit of
/// one occurrence to the next occurrence (A/53-3 §5.4.1; SCTE 54 §7.5); the PAT may reach
/// 140 ms only where 100 ms would exceed Rsys. MGT 150 ms, CVCT 400 ms, RRT 60 s (A/65
/// Table 7.1; SCTE 54 Table 1), STT 10 s on cable (SCTE 54 Table 1; 1 s in A/65).
pub open spec fn PAT_MAX() -> int {
    2_700_000
}
pub open spec fn PAT_HARD_MAX() -> int {
    3_780_000
}
pub open spec fn PMT_MAX() -> int {
    10_800_000
}
pub open spec fn MGT_MAX() -> int {
    4_050_000
}
pub open spec fn CVCT_MAX() -> int {
    10_800_000
}
pub open spec fn STT_MAX_CABLE() -> int {
    270_000_000
}
pub open spec fn RRT_MAX() -> int {
    1_620_000_000
}

/// `n` bytes, in bit-ticks.
pub open spec fn bt(bytes: int) -> int {
    bytes * 8 * HZ()
}

pub open spec fn max(a: int, b: int) -> int {
    if a >= b { a } else { b }
}

pub open spec fn min(a: int, b: int) -> int {
    if a <= b { a } else { b }
}

/// `ceil(a / b)` for `a ≥ 0`, `b > 0`.
pub open spec fn ceil_div(a: int, b: int) -> int {
    (a + b - 1) / b
}

/// Rsys (Rec. eq. 2-7): max(80 000 bit/s, transport_rate × 8 / 500), transport_rate in
/// byte/s; that is `ts_bps / 500`, above 80 kbit/s from 40 Mbit/s on.
pub open spec fn rsys(ts_bps: int) -> int {
    max(80_000, ts_bps / 500)
}

// ───────────────────────────── bucket.rs: Leaky ─────────────────────────────

/// A T-STD buffer (TBn, TBsys, Bsys, Bn, a smoothing buffer): `size` bytes, drained at
/// `rate` bit/s while not empty, fullness `level` bit-ticks at time `at`.
pub struct Buf {
    pub size: int,
    pub rate: int,
    pub level: int,
    pub at: int,
}

/// No overflow (Rec. §2.4.2.6: "TBn and TBsys shall not overflow … Bn shall not overflow …
/// Bsys shall not overflow"; overflow is `F(t) > BS`).
pub open spec fn buf_ok(b: Buf) -> bool {
    0 <= b.level <= bt(b.size) && b.size >= 0 && b.rate >= 0 && b.at >= 0
}

/// The buffer at `now`: time never runs backwards.
pub open spec fn buf_at(b: Buf, now: int) -> Buf {
    if now <= b.at {
        b
    } else {
        Buf { level: max(0, b.level - b.rate * (now - b.at)), at: now, ..b }
    }
}

/// `bytes` more fit at `now`.
pub open spec fn buf_fits(b: Buf, now: int, bytes: int) -> bool {
    buf_at(b, now).level + bt(bytes) <= bt(b.size)
}

pub open spec fn buf_added(b: Buf, now: int, bytes: int) -> Buf {
    Buf { level: buf_at(b, now).level + bt(bytes), ..buf_at(b, now) }
}

/// `Leaky::new(size_bytes, rate_bps, at)`.
pub open spec fn leaky_new_post(size: u64, rate: u64, at: u64, r: Buf) -> bool {
    r == Buf { size: size as int, rate: rate as int, level: 0, at: at as int }
}

/// `Leaky::advance(now)`: for every `now`, however long the buffer was left alone.
pub open spec fn leaky_advance_post(pre: Buf, now: u64, post: Buf) -> bool {
    post == buf_at(pre, now as int)
}

/// `Leaky::admits(now, bytes) -> r`. Both directions: `true` exactly when the bytes fit. A
/// `true` that does not fit overflows the buffer (Rec. §2.4.2.6); a `false` that fits holds a
/// packet the intervals of §2.7.2 and A/53-3 §5.4.1 need.
pub open spec fn leaky_admits_post(pre: Buf, now: u64, bytes: u64, post: Buf, r: bool) -> bool {
    post == buf_at(pre, now as int) && (r <==> buf_fits(pre, now as int, bytes as int))
}

/// `Leaky::add(now, bytes)`: the caller checked `admits` (a precondition the caller owes).
pub open spec fn leaky_add_pre(pre: Buf, now: u64, bytes: u64) -> bool {
    buf_ok(pre) && buf_fits(pre, now as int, bytes as int)
}

pub open spec fn leaky_add_post(pre: Buf, now: u64, bytes: u64, post: Buf) -> bool {
    post == buf_added(pre, now as int, bytes as int) && buf_ok(post)
}

/// `Leaky::bytes() -> r`: the fullness, to the byte (the rounding is not the standard's).
pub open spec fn leaky_bytes_post(b: Buf, r: u64) -> bool {
    bt(r as int) - bt(1) < b.level < bt(r as int) + bt(1)
}

/// `Leaky::set_rate(now, rate)`: the old rate up to `now`, the new one after.
pub open spec fn leaky_set_rate_post(pre: Buf, now: u64, rate: u64, post: Buf) -> bool {
    post == Buf { rate: rate as int, ..buf_at(pre, now as int) }
}

/// `Leaky::drain_ticks() -> r`: the least `r` with `rate × r ≥ level`; `u64::MAX` when the
/// buffer holds something and does not drain.
pub open spec fn leaky_drain_ticks_post(b: Buf, r: u64) -> bool {
    if b.level == 0 {
        r == 0
    } else if b.rate == 0 {
        r == u64::MAX
    } else {
        // [phase 2, contract error 2: as written blind this had no `|| r == u64::MAX`; a
        // drain longer than 2^64 ticks (21,000 years) saturates]
        (b.rate * r >= b.level || r == u64::MAX) && b.rate * (r - 1) < b.level
    }
}

// ───────────────────────────── bucket.rs: LeakMb ─────────────────────────────

/// An access unit in the buffers: it leaves EBn whole at `dts` (Rec. §2.4.2.3, "Removal of
/// access units").
pub struct AuM {
    pub dts: int,
    pub bytes: int,
}

/// MBn and EBn of one video stream under the leak method (Rec. §2.4.2.3, "Leak method";
/// §2.14.3.1 for H.264). `mb`, `eb` in bit-ticks at `at`. `owed`: bits of access units
/// already decoded that are still in MBn (an EBn underflow, which Rec. §2.4.2.6 forbids;
/// the API says such bytes "leave EBn as they arrive").
///
/// What enters MBn, in the standard's words: "Bytes which are part of the PES packet header
/// or its contents are delivered … to the multiplexing buffer MBn"; the header bytes stay in
/// MBn until the payload byte after them is transferred ("all PES packet header bytes that
/// are in MBn and immediately precede that byte, are instantaneously removed and discarded").
/// So MBn's fullness counts the PES header of an access unit while its first payload byte
/// waits in MBn: `hdr` (bytes, not transferred to EBn).
pub struct Mb {
    pub mbs: int,
    pub rbx: int,
    pub ebs: int,
    pub within: Option<int>,
    pub mb: int,
    pub eb: int,
    pub owed: int,
    pub at: int,
    pub aus: Seq<AuM>,
}

/// Rec. §2.4.2.6: "MBn shall not overflow … EBn shall not overflow"; §2.14.3.1 the same.
pub open spec fn mb_ok(m: Mb) -> bool {
    &&& 0 <= m.mb <= bt(m.mbs)
    &&& 0 <= m.eb <= bt(m.ebs)
    &&& 0 <= m.owed
    &&& m.rbx >= 0 && m.at >= 0
    &&& match m.within {
        Some(w) => m.mb + m.eb <= bt(w),
        None => true,
    }
}

/// The leak over `dt` ticks with no access unit leaving: "If there is PES packet payload data
/// in MBn, and buffer EBn is not full, the PES packet payload is transferred from MBn to EBn
/// at a rate equal to Rbxn. If EBn is full, data are not removed from MBn."
pub open spec fn mb_leak(m: Mb, to: int) -> Mb {
    if to <= m.at {
        m
    } else {
        let cap = m.rbx * (to - m.at);
        let gone = min(min(m.mb, cap), m.owed);
        let x = max(0, min(min(m.mb - gone, cap - gone), bt(m.ebs) - m.eb));
        Mb { mb: m.mb - gone - x, eb: m.eb + x, owed: m.owed - gone, at: to, ..m }
    }
}

/// The model at `now`: the leak, and each access unit leaving EBn whole at its decoding time,
/// in the order given.
pub open spec fn mb_at(m: Mb, now: int) -> Mb
    decreases m.aus.len(),
{
    // [phase 2, contract error 1: as written blind this began `if now <= m.at { m } else`,
    // which left an access unit given with a decoding time already past in EBn until time
    // moved; the standard removes it at td, and so does the code]
    if m.aus.len() > 0 && m.aus[0].dts <= now {
        let a = mb_leak(m, m.aus[0].dts);
        let there = min(a.eb, bt(m.aus[0].bytes));
        mb_at(
            Mb {
                eb: a.eb - there,
                owed: a.owed + bt(m.aus[0].bytes) - there,
                aus: m.aus.subrange(1, m.aus.len() as int),
                ..a
            },
            now,
        )
    } else {
        mb_leak(m, now)
    }
}

/// `LeakMb::admits(now, bytes) -> r`. `true` exactly when MBn has room (and the bound of
/// `within` holds after). `bytes` is what the packet delivers to MBn.
pub open spec fn mb_fits(m: Mb, now: int, bytes: int) -> bool {
    let a = mb_at(m, now);
    &&& a.mb + bt(bytes) <= bt(m.mbs)
    &&& match m.within {
        Some(w) => a.mb + a.eb + bt(bytes) <= bt(w),
        None => true,
    }
}

pub open spec fn leakmb_admits_post(pre: Mb, now: u64, bytes: u64, post: Mb, r: bool) -> bool {
    post == mb_at(pre, now as int) && (r <==> mb_fits(pre, now as int, bytes as int))
}

pub open spec fn leakmb_add_pre(pre: Mb, now: u64, bytes: u64) -> bool {
    mb_ok(pre) && mb_fits(pre, now as int, bytes as int)
}

pub open spec fn leakmb_add_post(pre: Mb, now: u64, bytes: u64, post: Mb) -> bool {
    let a = mb_at(pre, now as int);
    post == Mb { mb: a.mb + bt(bytes as int), ..a } && mb_ok(post)
}

pub open spec fn leakmb_advance_post(pre: Mb, now: u64, post: Mb) -> bool {
    post == mb_at(pre, now as int)
}

/// `LeakMb::access_unit(dts, bytes)`: decoding times do not decrease.
pub open spec fn leakmb_access_unit_pre(pre: Mb, dts: u64) -> bool {
    pre.aus.len() > 0 ==> pre.aus.last().dts <= dts
}

pub open spec fn leakmb_access_unit_post(pre: Mb, dts: u64, bytes: u64, post: Mb) -> bool {
    post == Mb { aus: pre.aus.push(AuM { dts: dts as int, bytes: bytes as int }), ..pre }
}

/// `LeakMb::new`, `LeakMb::within`.
pub open spec fn leakmb_new_post(mbs: u64, rbx: u64, ebs: u64, at: u64, r: Mb) -> bool {
    r == Mb {
        mbs: mbs as int,
        rbx: rbx as int,
        ebs: ebs as int,
        within: None,
        mb: 0,
        eb: 0,
        owed: 0,
        at: at as int,
        aus: Seq::empty(),
    }
}

// ───────────────────────────── bucket.rs: Tokens ─────────────────────────────
// Not from a standard: SPEC §6.3 item 4 and the type's own documentation.

pub struct Tok {
    pub rate: int,
    pub depth: int,
    pub credit: int,
    pub owed: bool,
    pub at: int,
}

pub open spec fn tok_cap(t: Tok) -> int {
    t.depth * PKT_BITS() * HZ()
}

/// Credit at `now`, as bounds: owed, all the rate; idle, it stops at `depth` packets.
pub open spec fn tok_accrued(pre: Tok, now: int, post: Tok) -> bool {
    let dt = max(0, now - pre.at);
    &&& post.rate == pre.rate && post.depth == pre.depth && post.owed == pre.owed
    &&& post.at == max(pre.at, now)
    &&& if pre.owed {
        post.credit == pre.credit + pre.rate * dt
    } else {
        &&& post.credit <= pre.credit + pre.rate * dt
        &&& post.credit <= max(tok_cap(pre), pre.credit)
        &&& post.credit >= min(pre.credit + pre.rate * dt, tok_cap(pre))
    }
}

pub open spec fn tokens_new_post(rate: u64, depth: u64, at: u64, r: Tok) -> bool {
    r == Tok {
        rate: rate as int,
        depth: depth as int,
        credit: depth * PKT_BITS() * HZ(),
        owed: false,
        at: at as int,
    }
}

/// `Tokens::ready(now) -> r`: one packet of credit.
pub open spec fn tokens_ready_post(pre: Tok, now: u64, post: Tok, r: bool) -> bool {
    tok_accrued(pre, now as int, post) && (r <==> post.credit >= PKT_BITS() * HZ())
}

/// `Tokens::spend(now)`: "the caller checked ready".
pub open spec fn tokens_spend_pre(pre: Tok, now: u64) -> bool {
    exists|mid: Tok| #[trigger] tok_accrued(pre, now as int, mid) && mid.credit >= PKT_BITS() * HZ()
}

pub open spec fn tokens_spend_post(pre: Tok, now: u64, post: Tok) -> bool {
    exists|mid: Tok| #[trigger]
        tok_accrued(pre, now as int, mid) && post == Tok { credit: mid.credit - PKT_BITS() * HZ(), ..mid }
}

/// `Tokens::time_for(now, packets) -> r`: the least `r` with `credit + rate × r ≥ packets`
/// packets. Total: a rate of 0 must not divide (no public function refuses a zero rate
/// here), any `packets` must not overflow.
pub open spec fn tokens_time_for_post(pre: Tok, now: u64, packets: u64, post: Tok, r: u64) -> bool {
    &&& tok_accrued(pre, now as int, post)
    &&& {
        let need = packets * PKT_BITS() * HZ() - post.credit;
        if need <= 0 {
            r == 0
        } else if post.rate == 0 {
            // [phase 2: the code FAILED this as written blind: at rate 0 it divided by 1 and
            // answered `need` ticks (1,504 s a packet), not "never", and the clause stood
            // here "as the code behaves" until 2026-12-02. The code answers `u64::MAX` now.]
            r == u64::MAX
        } else {
            // [phase 2, contract error 2 again: saturation at `u64::MAX` was on the wrong
            // conjunct as written blind]
            (post.rate * r >= need || r == u64::MAX) && post.rate * (r - 1) < need
        }
    }
}

pub open spec fn tokens_set_rate_post(pre: Tok, now: u64, rate: u64, post: Tok) -> bool {
    exists|mid: Tok| #[trigger]
        tok_accrued(pre, now as int, mid) && post == Tok { rate: rate as int, ..mid }
}

/// [phase 2, contract errors 3 and 4: as written blind this was only
/// `exists mid: accrued(pre, now, mid) && post == Tok { owed, ..mid }`. The code does not
/// move its observation time when `owed` does not change (the same credit at every later
/// time), and it drops credit above `depth` packets at once when the stream stops being
/// owed, which the type's text allows ("while the stream is idle the credit stops at
/// `depth`").]
pub open spec fn tokens_set_owed_post(pre: Tok, now: u64, owed: bool, post: Tok) -> bool {
    ||| owed == pre.owed && post == pre
    ||| exists|mid: Tok| #[trigger]
        tok_accrued(pre, now as int, mid) && post == Tok {
            owed,
            credit: if owed { mid.credit } else { min(mid.credit, tok_cap(mid)) },
            ..mid
        }
}

// ───────────────────────────── clock.rs ─────────────────────────────

/// `TsRate::new(bps) -> r`: a rate that divides (never 0) and is at most 200 Mbit/s.
pub open spec fn tsrate_new_post(bps: u64, r: Option<u64>) -> bool {
    match r {
        Some(v) => v == bps && 1 <= bps <= 200_000_000,
        None => bps < 1_000_000 || bps > 200_000_000,
    }
}

pub struct Clk {
    pub rate: int,
    pub stc0: int,
}

pub open spec fn clk_ok(c: Clk) -> bool {
    1 <= c.rate <= 200_000_000 && c.stc0 >= 0
}

/// STC of byte `byte` of slot `n` (Rec. §2.4.2.2, eq. 2-4 at a constant transport rate):
/// `stc0 + floor((188 n + byte) × 8 × 27 000 000 / R)`.
pub open spec fn clk_stc(c: Clk, n: int, byte: int) -> int {
    c.stc0 + ((PKT() * n + byte) * 8 * HZ()) / c.rate
}

/// `SlotClock::stc_at_byte(n, byte) -> r`: exact, for every slot whose STC fits 64 bits (no
/// silent truncation of the 128-bit intermediate).
pub open spec fn clock_stc_at_byte_pre(c: Clk, n: u64, byte: u64) -> bool {
    clk_ok(c) && byte < 188 && clk_stc(c, n as int, byte as int) <= u64::MAX
}

pub open spec fn clock_stc_at_byte_post(c: Clk, n: u64, byte: u64, r: u64) -> bool {
    r == clk_stc(c, n as int, byte as int)
}

/// `SlotClock::pcr_stc(n)`: the PCR's time is that of "the byte containing the last bit of
/// the program_clock_reference_base field" (Rec. §2.4.2.2): byte 10 of a packet whose
/// adaptation field begins at byte 4. Within ±500 ns = 13.5 ticks of the exact time (Rec.
/// §2.4.2.2, "The PCR tolerance"): the floor is under one tick.
pub open spec fn clock_pcr_stc_post(c: Clk, n: u64, r: u64) -> bool {
    r == clk_stc(c, n as int, 10)
}

/// `SlotClock::slot_at_or_after(t) -> r`: the first slot whose start is at or after `t`,
/// both directions.
pub open spec fn clock_slot_at_or_after_post(c: Clk, t: u64, r: u64) -> bool {
    &&& clk_stc(c, r as int, 0) >= t
    &&& r > 0 ==> clk_stc(c, r - 1, 0) < t
}

/// `SlotClock::nanos(n)`, `slot_ticks()`, `ticks_for(packets, bps)`.
pub open spec fn clock_nanos_post(c: Clk, n: u64, r: u128) -> bool {
    r == (n * PKT_BITS() * 1_000_000_000) / c.rate
}

pub open spec fn clock_slot_ticks_post(c: Clk, r: u64) -> bool {
    r == ceil_div(PKT_BITS() * HZ(), c.rate)
}

/// `ticks_for` is an associated function of two integers: nothing validates `bps`. The
/// caller owes `bps > 0` and a result that fits.
pub open spec fn clock_ticks_for_pre(packets: u64, bps: u64) -> bool {
    bps > 0 && ceil_div(packets * PKT_BITS() * HZ(), bps as int) <= u64::MAX
}

pub open spec fn clock_ticks_for_post(packets: u64, bps: u64, r: u64) -> bool {
    r == ceil_div(packets * PKT_BITS() * HZ(), bps as int)
}

// ───────────────────────────── tstd.rs ─────────────────────────────

/// H.262 Table 8-13 (Rmax) and 8-14 (VBVmax), Main profile; 0 Main, 1 High-1440, 2 High.
pub open spec fn m2_rmax(level: int) -> int {
    if level == 0 { 15_000_000 } else if level == 1 { 60_000_000 } else { 80_000_000 }
}

pub open spec fn m2_vbv_max(level: int) -> int {
    if level == 0 { 1_835_008 } else if level == 1 { 7_340_032 } else { 9_781_248 }
}

/// profile_and_level_indication (H.262 §8.1, Tables 8-2 and 8-3): escape bit 0, profile in
/// bits 6..4 (101 Simple, 100 Main), level in bits 3..0 (1000 Main, 0110 High-1440, 0100
/// High). MP@ML 0x48, MP@H-14 0x46, MP@HL 0x44, SP@ML 0x58.
pub open spec fn m2_level_of(pl: u8) -> Option<int> {
    if pl == 0x48 || pl == 0x58 {
        Some(0int)
    } else if pl == 0x46 {
        Some(1int)
    } else if pl == 0x44 {
        Some(2int)
    } else {
        None
    }
}

pub struct TstdM {
    pub rx: int,
    pub mbs: int,
    pub rbx: int,
    pub mb_ebs: int,
    pub ebs: int,
}

/// `VideoTstd::mpeg2(level, vbv_bits, bit_rate)`: a conforming stream has `vbv_bits ≤ VBVmax`
/// (H.262 Table 8-14) and `bit_rate ≤ Rmax` (Table 8-13). The caller owes both, or the
/// function must be total: MBS has a subtraction.
pub open spec fn tstd_mpeg2_pre(level: int, vbv_bits: u64, bit_rate: u64) -> bool {
    vbv_bits <= m2_vbv_max(level) && bit_rate <= m2_rmax(level)
}

/// Rec. §2.4.2.3. Sizes in bytes: a size that is not a whole byte is rounded DOWN (a fullness
/// of whole bytes is within the exact size exactly when it is within the floor); a leak rate
/// that is not whole is rounded DOWN (the model then never drains faster than the decoder).
pub open spec fn tstd_mpeg2_post(level: int, vbv_bits: u64, bit_rate: u64, r: TstdM) -> bool {
    let rmax = m2_rmax(level);
    // BSmux + BSoh = (0.004 + 1/750) × Rmax bits = 4 Rmax / 750 bits = Rmax / 1500 bytes
    &&& r.rx * 10 == 12 * rmax
    &&& r.ebs == vbv_bits / 8
    &&& r.mb_ebs == r.ebs
    &&& if level == 0 {
        &&& r.mbs == (4 * rmax / 750 + m2_vbv_max(level) - vbv_bits) / 8
        &&& r.rbx == rmax
    } else {
        &&& r.mbs == (4 * rmax / 750) / 8
        &&& r.rbx == min(105 * bit_rate / 100, rmax)
    }
}

/// H.264 Table A-1: (MaxBR, MaxCPB) by level_idc, in units of cpbBrNalFactor bit/s and bits.
/// [From memory of H.264 Annex A; the PDF is in the standards directory, no text extract.
/// Compared 2026-12-02 with Table A-1 of the PDF (06/2026, p.298), every row: as here.]
pub open spec fn avc_limits(level_idc: u8) -> Option<(int, int)> {
    if level_idc == 10 { Some((64int, 175int)) }
    else if level_idc == 9 { Some((128int, 350int)) }
    else if level_idc == 11 { Some((192int, 500int)) }
    else if level_idc == 12 { Some((384int, 1000int)) }
    else if level_idc == 13 { Some((768int, 2000int)) }
    else if level_idc == 20 { Some((2000int, 2000int)) }
    else if level_idc == 21 { Some((4000int, 4000int)) }
    else if level_idc == 22 { Some((4000int, 4000int)) }
    else if level_idc == 30 { Some((10000int, 10000int)) }
    else if level_idc == 31 { Some((14000int, 14000int)) }
    else if level_idc == 32 { Some((20000int, 20000int)) }
    else if level_idc == 40 { Some((20000int, 25000int)) }
    else if level_idc == 41 { Some((50000int, 62500int)) }
    else if level_idc == 42 { Some((50000int, 62500int)) }
    else if level_idc == 50 { Some((135000int, 135000int)) }
    else if level_idc == 51 { Some((240000int, 240000int)) }
    else if level_idc == 52 { Some((240000int, 240000int)) }
    else if level_idc == 60 { Some((240000int, 240000int)) }
    else if level_idc == 61 { Some((480000int, 480000int)) }
    else if level_idc == 62 { Some((800000int, 800000int)) }
    else { None }
}

/// cpbBrNalFactor (H.264 Table A-2).
pub open spec fn avc_nal_factor(profile_idc: u8) -> Option<int> {
    if profile_idc == 66 || profile_idc == 77 || profile_idc == 88 { Some(1200int) }
    else if profile_idc == 100 { Some(1500int) }
    else if profile_idc == 110 { Some(3600int) }
    else if profile_idc == 122 || profile_idc == 244 { Some(4800int) }
    else { None }
}

/// `VideoTstd::h264(profile_idc, level_idc, hrd)` (Rec. §2.14.3.1). `hrd`: (BitRate, CpbSize).
pub open spec fn tstd_h264_post(profile_idc: u8, level_idc: u8, hrd: Option<(int, int)>, r: Option<TstdM>) -> bool {
    match avc_limits(level_idc) {
        None => r.is_none(),
        // [phase 2, contract error 5: as written blind this had no parentheses,
        // `r.is_some() && factor.is_some() ==> {…}`, which Verus reads as `(a && b) ==> c`
        // and a `None` for a level of the table satisfied. Meant, and now said: a level of
        // Table A-1 gives `Some`.]
        Some((max_br, max_cpb)) => r.is_some() && (avc_nal_factor(profile_idc).is_some() ==> {
            let f = avc_nal_factor(profile_idc).unwrap();
            let bit_rate = match hrd { Some((b, _)) => b, None => f * max_br };
            let cpb = match hrd { Some((_, c)) => c, None => 1200 * max_cpb };
            let b = max(1200 * max_br, 2_000_000);
            let t = r.unwrap();
            // Rx = 1.2 × BitRate, rounded down or exact
            &&& t.rx == 12 * bit_rate / 10
            &&& t.ebs == cpb / 8
            &&& t.mb_ebs == t.ebs
            &&& t.mbs == (4 * b / 750 + max(0, 1200 * max_cpb - cpb)) / 8
            &&& t.rbx == 1200 * max_br
        }),
    }
}

/// `VideoTstd::max_ts_bps()`: `Rbx × 188 / 184`, rounded down.
pub open spec fn tstd_max_ts_bps_post(t: TstdM, r: u64) -> bool {
    r == t.rbx * 188 / 184
}

/// `VideoCodec::max_buffer_delay()`: `td(j) − t(i) ≤ 1 s` (Rec. §2.4.2.6), 10 s for H.264
/// (Rec. §2.14.3.1, "STD delay").
pub open spec fn max_buffer_delay_post(h264: bool, r: u64) -> bool {
    r == if h264 { 10 * HZ() } else { HZ() }
}

/// `audio_ts_rate_for(frame_bytes)`: whole packets per access unit (frame + 14-byte PES
/// header in 184-byte payloads), 31.25 access units a second: `ceil((f + 14)/184) × 47 000`.
pub open spec fn audio_ts_rate_for_post(frame_bytes: u64, r: u64) -> bool {
    r == ceil_div(frame_bytes + 14, 184) * 47_000
}

/// `ts_rate_for(es_bps, au_num, au_den, pcr_ms) -> r`: "a conservative bound, not an
/// estimate": at least the payload at 188/184 with, per access unit, a 19-byte PES header and
/// the stuffing of its last packet (up to 183 bytes), and 8 bytes of adaptation field per PCR.
/// The caller owes non-zero divisors, or the function must be total.
pub open spec fn ts_rate_for_pre(es_bps: u64, au_num: u64, au_den: u64, pcr_ms: u64) -> bool {
    au_den > 0 && pcr_ms > 0
}

pub open spec fn ts_rate_for_post(es_bps: u64, au_num: u64, au_den: u64, pcr_ms: u64, r: u64) -> bool {
    r * 184 * au_den * pcr_ms >= 188 * (es_bps * au_den * pcr_ms + 8 * 19 * au_num * pcr_ms
        + 8 * 8 * 1000 * au_den)
}

// ───────────────────────────── dry.rs ─────────────────────────────
// Not from a standard (SPEC §6.6). Total over every `i64`: `record(i64::MIN)` must not
// overflow in the negation that makes the margin.

pub open spec fn dry_bin(dry: i64) -> int {
    let margin_ms = (-(dry as int)) / 27_000;
    if dry >= 0 { 0 } else if margin_ms >= 600 { 600 } else { margin_ms }
}

pub open spec fn dry_record_post(count0: u64, worst0: Option<i64>, dry: i64, count1: u64, worst1: Option<i64>) -> bool {
    &&& count1 == count0 + 1
    &&& worst1 == Some(match worst0 { Some(w) => if w >= dry { w } else { dry }, None => dry })
}

// ───────────────────────────── carousel.rs ─────────────────────────────

/// Legal periods: each within the standard's cycle limit, none zero. A period is start to
/// start, the standards' limits are from the last byte of one occurrence to the next (PAT,
/// PMT) or a cycle time, and a table due waits for the slot and the classes above it; so a
/// period AT the limit is over it on the wire. `slack`: what the carousel can add (the
/// packets of the section, and the wait for a slot).
pub struct PeriodsM {
    pub pat: int,
    pub pmt: int,
    pub mgt: int,
    pub cvct: int,
    pub stt: int,
    pub rrt: int,
}

pub open spec fn periods_legal(p: PeriodsM, slack: int) -> bool {
    &&& 0 < p.pat && p.pat + slack <= PAT_MAX()
    &&& 0 < p.pmt && p.pmt + slack <= PMT_MAX()
    &&& 0 < p.mgt && p.mgt + slack <= MGT_MAX()
    &&& 0 < p.cvct && p.cvct + slack <= CVCT_MAX()
    &&& 0 < p.stt && p.stt + slack <= STT_MAX_CABLE()
    &&& 0 < p.rrt && p.rrt + slack <= RRT_MAX()
}

/// What a decoder of ONE program models for system data (Rec. §2.4.2.3): one TBsys and one
/// Bsys, which take the packets of PID 0 (and 1, 2, 3) AND of that program's
/// program_map_PID. The buffers are per program, not per PID: the PAT's packets and the
/// PMT's packets share them.
pub struct SysM {
    pub tbsys: Buf,
    pub bsys: Buf,
}

pub open spec fn sys_ok(s: SysM, ts_bps: int) -> bool {
    &&& buf_ok(s.tbsys) && s.tbsys.size == TBS() && s.tbsys.rate == RX_SYS()
    // Rsys of eq. 2-7; 80 kbit/s is the least it can be (a model at 80 kbit/s is safe)
    &&& buf_ok(s.bsys) && s.bsys.size == BS_SYS() && 80_000 <= s.bsys.rate <= rsys(ts_bps)
}

/// A PAT or PMT packet may go at `now` for program `s` only if the whole packet fits TBsys.
/// For Bsys: the bytes TBsys delivers (at most the 188 of the packet; at least its section
/// bytes) fit when they arrive; a model that puts them in Bsys at once is safe.
pub open spec fn sys_fits(s: SysM, now: int, bsys_bytes: int) -> bool {
    buf_fits(s.tbsys, now, PKT()) && buf_fits(s.bsys, now, bsys_bytes)
}

/// The carousel's admission of a table packet on `pid` in the slot at `now`.
/// `feeds(pid, i)`: packets of `pid` enter program `i`'s system buffers: PID 0 for every
/// program, a program_map_PID for its program(s).
/// MUST NOT (safety): a packet is sent only if every buffer it enters has room.
pub open spec fn carousel_may_send(
    sys: Seq<SysM>,
    feeds: spec_fn(int) -> bool,
    sb: Option<Buf>,
    now: int,
    bsys_bytes: int,
) -> bool {
    &&& forall|i: int| 0 <= i < sys.len() && #[trigger] feeds(i) ==> sys_fits(sys[i], now, bsys_bytes)
    &&& match sb {
        // PSIP PIDs: the smoothing buffer takes the whole packet (Rec. §2.6.30)
        Some(b) => b.size == SB_BYTES() && b.rate == SB_BPS() && buf_fits(b, now, PKT()),
        None => true,
    }
}

/// MUST (liveness, the other direction): when a base table (PAT, PMT, MGT, CVCT, STT, RRT)
/// has a section due, `carousel_may_send` holds for its PID, and the budget has a packet of
/// credit, `next_packet` returns a packet (of that PID or of one more overdue). Without it
/// the cycle limits above cannot hold.
pub open spec fn carousel_next_packet_post(due_and_admitted: bool, budget_ready: bool, r_some: bool) -> bool {
    due_and_admitted && budget_ready ==> r_some
}

/// The cycle limits as the standards state them, for ANY number of programs and any legal
/// periods: the transport rate of the base tables is
/// `1504 × (pat_pkts / pat + Σ pmt_pkts(i) / pmt + mgt_pkts / mgt + cvct_pkts / cvct + …)`
/// and the carousel "never sends more than [`TABLE_BUDGET_BPS`] in any one second". So the
/// limits hold only while the base tables' demand is within the budget. `demand_x_s` is the
/// packets a second, times `s`, for exactness. The API has no way to say this is not so.
pub open spec fn base_demand_within_budget(packets_per_s_num: int, den: int, budget_bps: int) -> bool {
    den > 0 && PKT_BITS() * packets_per_s_num <= budget_bps * den
}

/// `Carousel::switch_valid_at(pid) -> Some(v)` (Rec. §2.4.4: "The PAT becomes valid when the
/// last byte of the section needed to complete the table exits Bsys"; the same for a
/// TS_program_map_section). The last byte enters TBsys at the END of the slot of the last
/// packet, `last_end`, and cannot have left Bsys before everything that was in TBsys and
/// Bsys then has left Bsys at Rsys: `v ≥ last_end + ceil(held / Rsys)`, `held` in bit-ticks
/// (both buffers, the section's last packet included), unless Bsys ran empty meanwhile; in
/// every case `v ≥ last_end`.
pub open spec fn switch_valid_at_post(last_end: int, held: int, bsys_rate: int, v: int) -> bool {
    v >= last_end && (bsys_rate > 0 ==> v * bsys_rate >= last_end * bsys_rate + held)
}

// ───────────────────────────── mux.rs: configuration ─────────────────────────────

/// A legal `ProgramConfig` on a carrier at `ts_bps` with `n` programs.
/// PCR (Rec. §2.7.2): the interval ON THE WIRE is at most 0.1 s. A PCR is due `pcr_interval`
/// after the last and goes in a later slot: after the slot's rounding (under one slot) and
/// after the PCRs of the other programs due in the same slots (one packet per slot). So
/// `pcr_interval` itself must leave that room: `pcr_interval + n × slot_ticks ≤ 0.1 s`.
/// A `pcr_interval` of exactly 100 ms is not a legal value.
/// [phase 2, 2026-12-02: this is the legality of an interval that is a TIMER, as the API
/// read in phase 1 ("a PCR is due `pcr_interval` after its last"). The code now takes the
/// interval as the most on the wire and is due early by the room this clause asks for
/// (`pcr_due`, which keeps `pcr_decision_ok` for every interval up to 0.1 s), so the room
/// is the mux's to find, not the configuration's to leave: `Mux::new` refuses an interval
/// with less than twice that room in it. Kept as written for the record; no function
/// states it.]
pub open spec fn program_legal(pcr_interval: int, buffer_delay: int, h264: bool, rx: int, rate: int, n: int, slot_ticks: int) -> bool {
    &&& 0 < pcr_interval && pcr_interval + n * slot_ticks <= PCR_MAX()
    &&& buffer_delay <= (if h264 { 10 * HZ() } else { HZ() })
    &&& rx > 0 && rate > 0
}

/// `Mux::new(cfg) -> r`, both directions: `Ok` only for a legal configuration (every program
/// `program_legal`, PIDs distinct and not reserved, video rates within the carrier), and an
/// `Err` only for an illegal one.
pub open spec fn mux_new_post(all_legal: bool, r_ok: bool) -> bool {
    r_ok ==> all_legal
}

// ───────────────────────────── mux.rs: decisions per slot ─────────────────────────────

/// PCR (Rec. §2.7.2). `last`: `pcr_stc` of the slot of the program's last PCR; `this`:
/// `pcr_stc` of the slot being filled; `ahead`: programs whose PCR goes before this one's
/// when several are due. MUST: the PCR is declared due no later than the last slot from
/// which it still arrives within 0.1 s. (There is no MUST NOT in the standard: a PCR may
/// come as often as one likes.)
pub open spec fn pcr_must_be_due(last: int, this: int, ahead: int, slot_ticks: int) -> bool {
    this + (ahead + 1) * slot_ticks - last > PCR_MAX()
}

pub open spec fn pcr_decision_ok(last: int, this: int, ahead: int, slot_ticks: int, due: bool) -> bool {
    pcr_must_be_due(last, this, ahead, slot_ticks) ==> due
}

/// The interval the stream shows: every gap between consecutive PCRs of a program that is
/// sending is at most 0.1 s (`ProgramStats::max_pcr_gap`), in every legal configuration.
pub open spec fn pcr_gap_ok(max_pcr_gap: Option<u64>) -> bool {
    match max_pcr_gap {
        Some(g) => g <= PCR_MAX(),
        None => true,
    }
}

/// A packet of an elementary stream's PID at `now`: EVERY packet of the PID enters TBn
/// whole, 188 bytes, with or without payload: the adaptation-only PCR packet of a video PID
/// too (Rec. §2.4.2.3: "All bytes that enter the buffer TBn are removed at the rate Rxn";
/// the 2000 edition's first paragraph, which the 2012 text lost to a duplicated one, says
/// "Complete Transport Stream packets containing data from elementary stream n … are passed
/// to the transport buffer for stream n, TBn. This includes duplicate Transport Stream
/// packets and packets with no payload" [from memory]).
/// MUST NOT: send a packet of the PID unless `buf_fits(tb, now, 188)`.
pub open spec fn es_packet_may_go(tb: Buf, now: int) -> bool {
    tb.size == TBS() && buf_fits(tb, now, PKT())
}

/// Video, what a packet delivers to MBn: its PES bytes, header included (see `Mb`):
/// `184 − adaptation field` bytes. MUST NOT send unless `mb_fits`.
pub open spec fn video_packet_may_go(tb: Buf, mb: Option<Mb>, now: int, pes_bytes: int) -> bool {
    &&& es_packet_may_go(tb, now)
    &&& match mb {
        Some(m) => mb_fits(m, now, pes_bytes),
        None => true,
    }
}

/// Audio: TBn at 2 Mbit/s and the main buffer Bn (AC-3 2,592 bytes, E-AC-3 12,896 bytes),
/// which takes "bytes which are part of the PES packet header or its contents" (Rec.
/// §2.4.2.3) and gives up each access unit with its PES header at its PTS. MUST NOT send
/// unless both have room.
pub open spec fn audio_packet_may_go(tb: Buf, bn_level_bytes: int, bn_size: int, now: int, pes_bytes: int) -> bool {
    &&& es_packet_may_go(tb, now) && tb.rate == RX_AUDIO()
    &&& bn_level_bytes + pes_bytes <= bn_size
}

/// When an access unit may START (the first byte's slot at `now`):
/// MUST NOT before `DTS − D` (Rec. §2.4.2.6: `td(j) − t(i) ≤ 1 s`, 10 s for H.264, for
/// every byte; `D` at most that) nor before a new stream's `not_before`.
pub open spec fn au_may_start(now: int, dts: int, d: int, not_before: Option<int>) -> bool {
    &&& now + d >= dts
    &&& match not_before {
        Some(nb) => now >= nb,
        None => true,
    }
}

/// The transport packets `k` of a PES packet of `pes` bytes (header and data). Rec.
/// §2.4.3.2: "Transport stream packets shall be 188 bytes long", 4 of them the header (Table
/// 2-2), so a packet carries at most 184 bytes of the PES packet; with an adaptation field
/// that holds only a PCR (Rec. §2.4.3.4, Table 2-6: adaptation_field_length, the flags, 48
/// bits of PCR: 8 bytes) it carries 176. The mux puts nothing else in a packet of a PES but
/// the stuffing that completes the last one.
/// [phase 2, added 2026-12-02: as written blind the lateness clause took `k` as known. It is
/// not until the PCRs have gone; these are its bounds, and the code's own count of 176 bytes
/// for every packet "by design" was the upper one taken as the number.]
pub open spec fn pes_packets_ok(pes: int, k: int) -> bool {
    ceil_div(pes, 184) <= k <= ceil_div(pes, 176)
}

/// Lateness (Rec. §2.4.2.6: "EBn shall not underflow": every byte of `An(j)` is in EBn at
/// `td(j)`; for audio "Bn shall not … underflow"). An access unit of `k` packets not yet
/// sent, judged in the slot at `now`:
/// - `best_end = now + k × slot`: the end of its last packet if it had every slot from here;
/// - `rate_next = now + max(time_for(k + 1), k × slot)`: when the packet after its last may
///   start at its delivery rate (`time_for` of [`tokens_time_for_post`]: when the (k+1)-th
///   packet may START), and no faster than a packet a slot. Its own last packet has ended
///   by then;
/// - `wait`: what that packet may wait for a slot once it has its token, and the time the
///   access unit's last byte needs through TBn (and MBn for video) to reach the buffer the
///   decoder takes it from; at least 0.
/// MUST drop (must not send) when even `best_end > dts`: it cannot arrive.
/// MUST NOT drop when `rate_next + wait ≤ dts`: it arrives in time at its rate, and the
/// PES after it may start by its decoding time.
/// [phase 2, contract errors 6 to 8 (2026-12-02): as written blind this was
/// `(now + k × slot + through > dts ==> dropped) && (now + time_for(k) + slot + through ≤
/// dts ==> !dropped)`. (6) A stream with credit for all its packets reaches the second
/// before `best_end`: the two clauses contradicted each other between the two; no packet
/// goes faster than one a slot at any rate. (7) It left out the rule of SPEC §6.6, read in
/// phase 1 and not carried here: "the first byte of every video PES leaves the mux no later
/// than the largest DTS already sent on its PID", which for the PES that follows this one
/// back to back is this one's decoding time. An access unit that ends at its decoding time
/// and whose successor's first packet has its token a packet's time later runs the PID dry,
/// and the modulator drops the carrier (§10.5). So the access unit is "delivered by its
/// DTS" when the packet after it may start by then: one packet's time at the stream's rate
/// more than the standard alone asks. The code's "one packet more" was this; its 176 bytes
/// a packet was not (`pes_packets_ok`). (8) One `through` stood in both clauses, as if it
/// were known: what is known is that it is at least 0 (the first clause, where the access
/// unit has every slot) and an allowance for it (the second).]
pub open spec fn late_decision_ok(now: int, k: int, slot: int, time_for_next: int, wait: int, dts: int, dropped: bool) -> bool {
    &&& (now + k * slot > dts ==> dropped)
    &&& (now + max(time_for_next, k * slot) + wait <= dts ==> !dropped)
}

/// `PushError::Order`: "Decoding times must increase and DTS ≤ PTS < DTS + 1 s".
pub open spec fn push_video_order_ok(last_dts: Option<int>, dts: int, pts: int) -> bool {
    &&& dts <= pts < dts + HZ()
    &&& match last_dts {
        Some(l) => dts > l,
        None => true,
    }
}

} // verus!
