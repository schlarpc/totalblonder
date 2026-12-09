//! The decoding clock of one session (H.262 Annex C.9 to C.12): the time at which each coded
//! picture is decoded, in display units (fields of an interlaced sequence, frames of a
//! progressive one) from the first picture's decoding time.
//!
//! The encoder codes pictures in coding order, each shown for 1, 2 or 3 display units
//! (repeat_first_field, H.262 6.3.10), as I, P or B pictures. The buffer model
//! ([`crate::vbv`]) takes a picture's decoding time from here, and so does its DTS.
#![deny(clippy::float_arithmetic, clippy::float_cmp)]

use vstd::prelude::*;

verus! {

// ---------------------------------------------------------------------------------------------
// The specification (ghost), erased from the server's build: the blind contract of
// `contracts/blind_decode.rs`, written from H.262 Annex C before this file's bodies were read,
// over the real type. The model of the decoder is a coded sequence `pics`; `clock_of` is the
// clock it must leave. Its lemmas about presentation (continuous display, PTS against DTS) are
// checks on the model and stay in the contract file (CLAUDE.md rule 18).
// ---------------------------------------------------------------------------------------------

/// One coded frame picture as the session codes it: `dur` is what the caller passes to
/// `coded` (display units: fields when progressive_sequence 0, frames when 1; H.262 6.3.10,
/// 7.12), `b` is picture_coding_type == B (H.262 Table 6-12).
pub struct Pic {
    /// Display units it is shown for, as passed to `coded`.
    pub dur: u8,
    /// A B picture.
    pub b: bool,
}

pub open spec fn units_max() -> int {
    0xffff_ffff_ffff_ffffint
}

/// The display units a picture is shown for. Doc of `coded`: "0 is taken as 1". Every other
/// value literally (vague place 2).
pub open spec fn shown(dur: u8) -> int {
    if dur == 0 { 1 } else { dur as int }
}

// ---------------------------------------------------------------------------------------------
// H.262 C.9 (progressive_sequence 1, low_delay 0) and C.11 (progressive_sequence 0,
// low_delay 0, frame pictures), in display units: T of C.9 is one display unit when upf == 1,
// T of C.11 is one display unit when upf == 2. Every case of both clauses reads:
//   - n-th picture a B picture:      t(n+1) - t(n) = the units the B picture is shown for;
//   - n-th picture an I or P picture: t(n+1) - t(n) = the units the PREVIOUS I or P picture
//                                    is shown for.
// (C.9: rff 0 -> T, rff 1 tff 0 -> 2T, rff 1 tff 1 -> 3T. C.11: rff 0 -> 2T, rff 1 -> 3T.)

/// The display units of "the previous P-Picture or I-Picture" before the n-th picture (C.9,
/// C.11): the last non-B picture among pics[0..n]. When there is none, the start-up delay of
/// one frame period (vague place 1). This is also the picture held in the re-order buffer O_n
/// at t(n) (H.222.0 2.4.2.4; H.262 6.1.1.11).
pub open spec fn held(upf: u8, pics: Seq<Pic>, n: nat) -> int
    decreases n,
{
    if n == 0 {
        upf as int
    } else if !pics[n - 1].b {
        shown(pics[n - 1].dur)
    } else {
        held(upf, pics, (n - 1) as nat)
    }
}

/// t(n+1) - t(n), H.262 C.9 / C.11.
pub open spec fn interval(upf: u8, pics: Seq<Pic>, n: nat) -> int {
    if pics[n as int].b {
        shown(pics[n as int].dur)
    } else {
        held(upf, pics, n)
    }
}

/// t(n) - t(0): the decoding time of the n-th coded picture (0-based) from the first one's,
/// in display units (H.262 C.3.1 t(n); C.4; C.6 "the decoding time, t_n"). t(pics.len()) is
/// the time of the picture to be coded next. The DTS of picture n is DTS(0) + t(n) display
/// periods (H.222.0 2.4.2.4: decoding is instantaneous at t_d).
pub open spec fn t(upf: u8, pics: Seq<Pic>, n: nat) -> int
    decreases n,
{
    if n == 0 {
        0
    } else {
        t(upf, pics, (n - 1) as nat) + interval(upf, pics, (n - 1) as nat)
    }
}

/// The display units coded so far: the sum of shown(dur) over pics[0..n].
pub open spec fn total(pics: Seq<Pic>, n: nat) -> int
    decreases n,
{
    if n == 0 {
        0
    } else {
        total(pics, (n - 1) as nat) + shown(pics[n - 1].dur)
    }
}

pub open spec fn sat64(x: int) -> int {
    if x > units_max() { units_max() } else { x }
}

/// The clock that the session must hold after coding `pics` (rule 2: the state is defined by
/// what the decoder does with the stream, not by the fields). `units` is t(len), saturated
/// ("Saturates at u64::MAX"); `anchor` is the units of the picture in the re-order buffer.
pub open spec fn clock_of(upf: u8, pics: Seq<Pic>) -> DecodeClock {
    DecodeClock {
        units: sat64(t(upf, pics, pics.len())) as u64,
        anchor: held(upf, pics, pics.len()) as u8,
    }
}

/// `new`: H.262 7.12 (fields at twice the frame rate, or frames), vague place 5.
pub open spec fn new_requires(upf: u8) -> bool {
    upf == 1 || upf == 2
}

/// `new`: the clock of a session before its first picture is the clock of the empty
/// sequence: t(0) = 0 is the first picture's decoding time (field doc of `units`), and the
/// re-order buffer holds the start-up delay of one frame period (vague place 1).
pub open spec fn new_ensures(upf: u8, r: DecodeClock) -> bool {
    &&& r == clock_of(upf, Seq::<Pic>::empty())
    &&& r.units == 0
    &&& r.anchor == upf
}

/// `coded(dur, b)`. Total: no requires (the doc takes 0 as 1 and saturates).
pub open spec fn coded_ensures(old: DecodeClock, dur: u8, b: bool, new: DecodeClock) -> bool {
    // (S1) H.262 C.9 / C.11, B picture: the next decoding time is this picture's own
    //      duration later, and the re-order buffer is NOT touched (a B picture is output at
    //      once, 6.1.1.11, H.222.0 2.4.2.4). Both directions: anchor must not move.
    &&& (b ==> new.units as int == sat64(old.units + shown(dur)) && new.anchor == old.anchor)
    // (S2) H.262 C.9 / C.11, I or P picture: the next decoding time is the PREVIOUS I/P
    //      picture's duration later (the one being output now from O_n), NOT this picture's
    //      own; this picture takes its place in O_n (6.1.1.11).
    &&& (!b ==> new.units as int == sat64(old.units + old.anchor) && new.anchor as int == shown(
        dur,
    ))
    // (S3) Monotone, and strict below saturation (C.4: successive examinations; every
    //      interval of C.9/C.11 is T, 2T or 3T, never 0). `old.anchor >= 1` holds for every
    //      clock reachable from `new` under new_requires.
    &&& new.units >= old.units
    &&& (old.units < units_max() && (b || old.anchor >= 1) ==> new.units > old.units)
    // (S4) The plant: whatever sequence `old` is the clock of, `new` is the clock of that
    //      sequence with this picture appended. This is the clause stated over the decoder:
    //      `units` is t(n+1) of Annex C, `anchor` the picture held in O_n.
    &&& forall|upf: u8, pics: Seq<Pic>|
        #[trigger] clock_of(upf, pics) == old ==> new == clock_of(
            upf,
            pics.push(Pic { dur, b }),
        )
}


// ---------------------------------------------------------------------------------------------
// Lemmas (from the contract file, unchanged but for the name of `sat`).
// ---------------------------------------------------------------------------------------------

pub proof fn lemma_shown_bounds(dur: u8)
    ensures
        1 <= shown(dur) <= 255,
{
}

pub proof fn lemma_held_bounds(upf: u8, pics: Seq<Pic>, n: nat)
    requires
        n <= pics.len(),
    ensures
        0 <= held(upf, pics, n) <= 255,
        upf >= 1 ==> held(upf, pics, n) >= 1,
    decreases n,
{
    if n > 0 {
        lemma_held_bounds(upf, pics, (n - 1) as nat);
    }
}

/// Prefixes: the times of pics[0..n] do not depend on what is coded after.
pub proof fn lemma_push_prefix(upf: u8, pics: Seq<Pic>, p: Pic, n: nat)
    requires
        n <= pics.len(),
    ensures
        held(upf, pics.push(p), n) == held(upf, pics, n),
        t(upf, pics.push(p), n) == t(upf, pics, n),
        total(pics.push(p), n) == total(pics, n),
    decreases n,
{
    if n > 0 {
        lemma_push_prefix(upf, pics, p, (n - 1) as nat);
        assert(pics.push(p)[n - 1] == pics[n - 1]);
    }
}

/// The step of `coded` (S1, S2) is the C.9/C.11 recurrence: used to prove S4.
pub proof fn lemma_step_refines(upf: u8, pics: Seq<Pic>, dur: u8, b: bool)
    ensures
        ({
            let old = clock_of(upf, pics);
            let new = clock_of(upf, pics.push(Pic { dur, b }));
            &&& b ==> new.units as int == sat64(old.units + shown(dur)) && new.anchor == old.anchor
            &&& !b ==> new.units as int == sat64(old.units + old.anchor) && new.anchor as int
                == shown(dur)
        }),
{
    let n = pics.len();
    let q = pics.push(Pic { dur, b });
    lemma_push_prefix(upf, pics, Pic { dur, b }, n);
    lemma_held_bounds(upf, pics, n);
    lemma_shown_bounds(dur);
    lemma_t_nonneg(upf, pics, n);
    assert(q[n as int] == Pic { dur, b });
    assert(q.len() == n + 1);
    assert(t(upf, q, n + 1) == t(upf, q, n) + interval(upf, q, n));
}

/// S1 and S2 alone determine the new clock and imply S3 and S4: the bridge phase 2 calls at
/// the end of `coded` once the body has shown S1 and S2. It also shows coded_ensures is
/// satisfiable for every input (it is not `false`, rule 3).
pub proof fn lemma_coded_ensures_from_step(old: DecodeClock, dur: u8, b: bool, new: DecodeClock)
    requires
        b ==> new.units as int == sat64(old.units + shown(dur)) && new.anchor == old.anchor,
        !b ==> new.units as int == sat64(old.units + old.anchor) && new.anchor as int == shown(dur),
    ensures
        coded_ensures(old, dur, b, new),
{
    lemma_shown_bounds(dur);
    assert forall|upf: u8, pics: Seq<Pic>| #[trigger]
        clock_of(upf, pics) == old implies new == clock_of(upf, pics.push(Pic { dur, b })) by {
        lemma_step_refines(upf, pics, dur, b);
    }
}

/// For every input there is a clock that meets S1 and S2 (u64 and u8 ranges): coded_ensures
/// does not demand the impossible.
pub proof fn lemma_step_exists(old: DecodeClock, dur: u8, b: bool)
    ensures
        exists|new: DecodeClock| coded_ensures(old, dur, b, new),
{
    lemma_shown_bounds(dur);
    let new = if b {
        DecodeClock { units: sat64(old.units + shown(dur)) as u64, anchor: old.anchor }
    } else {
        DecodeClock { units: sat64(old.units + old.anchor) as u64, anchor: shown(dur) as u8 }
    };
    lemma_coded_ensures_from_step(old, dur, b, new);
}

pub proof fn lemma_t_nonneg(upf: u8, pics: Seq<Pic>, n: nat)
    requires
        n <= pics.len(),
    ensures
        t(upf, pics, n) >= 0,
    decreases n,
{
    if n > 0 {
        lemma_t_nonneg(upf, pics, (n - 1) as nat);
        lemma_held_bounds(upf, pics, (n - 1) as nat);
    }
}


/// The decoding clock of a session that codes B pictures (low_delay = 0).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodeClock {
    /// Display units from the first coded picture's decoding time to the next coded
    /// picture's.
    pub units: u64,
    /// Display units of the I or P picture coded last; before the first picture, one frame
    /// period.
    pub anchor: u8,
}

impl DecodeClock {
    /// The clock of a session with `upf` display units per frame period (2: an interlaced
    /// sequence; 1: a progressive one), before its first picture.
    pub fn new(upf: u8) -> (r: Self)
        requires
            new_requires(upf),
        ensures
            new_ensures(upf, r),
    {
        DecodeClock { units: 0, anchor: upf }
    }

    /// A picture shown for `dur` display units (0 is taken as 1) has been coded, as a B
    /// picture when `b`: the clock advances to the next picture's decoding time. Saturates
    /// at `u64::MAX`.
    pub fn coded(&mut self, dur: u8, b: bool)
        ensures
            coded_ensures(*old(self), dur, b, *final(self)),
    {
        let d = if dur == 0 { 1u8 } else { dur };
        let step: u64 = if b { d as u64 } else { self.anchor as u64 };
        self.units = if self.units > u64::MAX - step { u64::MAX } else { self.units + step };
        if !b {
            self.anchor = d;
        }
        proof {
            lemma_coded_ensures_from_step(*old(self), dur, b, *self);
        }
    }
}

} // verus!

#[cfg(test)]
mod tests {
    use super::DecodeClock;

    /// The clock as it was in the encoder's session (`Session::coded`, until the move here),
    /// for the comparison below.
    struct Old {
        dec_units: u64,
        prev_anchor: u8,
    }

    impl Old {
        fn coded(&mut self, dur: u8, b: bool) {
            let dur = dur.max(1);
            if b {
                self.dec_units += u64::from(dur);
            } else {
                self.dec_units += u64::from(self.prev_anchor);
                self.prev_anchor = dur;
            }
        }
    }

    /// The move is a refactor (CLAUDE.md rule 15): on random runs of pictures of 0 to 3
    /// units, B or not, from either sequence type, the new clock is the old one after every
    /// picture, its whole state.
    #[test]
    fn the_clock_is_the_session_s_clock_as_it_was() {
        let mut z: u64 = 0x2545_F491_4F6C_DD1D;
        let mut next = || {
            z ^= z << 13;
            z ^= z >> 7;
            z ^= z << 17;
            z
        };
        for run in 0..2000 {
            let upf = if run % 2 == 0 { 2 } else { 1 };
            let mut old = Old {
                dec_units: 0,
                prev_anchor: upf,
            };
            let mut new = DecodeClock::new(upf);
            for _ in 0..(next() % 200) {
                let r = next();
                let dur = (r % 4) as u8;
                let b = (r >> 8) % 3 == 0;
                old.coded(dur, b);
                new.coded(dur, b);
                assert_eq!((new.units, new.anchor), (old.dec_units, old.prev_anchor));
            }
        }
    }
}
