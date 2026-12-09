// Blind contract for `tb_m2v_rate::decode::DecodeClock` (phase 1 of the formalization rules in
// CLAUDE.md). Written from the standards and the public surface only, before anyone read the
// body of `decode.rs`.
//
// SOURCES (nothing else was read)
//   - ITU-T Rec. H.262 (2000) | ISO/IEC 13818-2: Annex C (C.1 to C.12), 6.1.1.11 (frame
//     re-ordering), 6.2.2/6.3.5 (low_delay, progressive_sequence), 6.3.8 (first frame after a
//     group header), 6.3.10 (top_field_first, repeat_first_field, progressive_frame), 7.12
//     (output of the decoding process), 8.2.1 and Table 8-7 (repeat_first_field in Simple and
//     Main profiles). Checked against H.262 (2000)/Amd.4 (02/2012, prepublished): Annex C.9 to
//     C.12 read the same.
//   - ITU-T Rec. H.222.0 (06/2012): 2.4.2.4 (T-STD decoding and the re-order buffer O_n), and
//     the informative text on DTS/PTS ("In cases where re-ordering exists ...").
//   - ATSC A/53 Part 4:2009 Table 6.2 and ANSI/SCTE 43 2015 Table 3 (which frame rates go with
//     progressive_sequence 0 and 1).
//   - docs/SPEC.md, grepped for Annex C, repeat_first_field, DTS, decoding time, reorder, film.
//   - The public surface of decode.rs, from
//       python3 -I crates/tb-m2v-rate/contracts/extract_api.py crates/tb-m2v-rate/src/decode.rs
//     The standards' PDFs are untracked and are not in this worktree; they were read from the
//     main checkout's docs/external/standards/ (same files, same SHA256SUMS directory).
//
// WHAT LEAKED THROUGH THE EXTRACTION
//   No function body. The output was the module doc, the struct with its two public fields and
//   their doc comments, and the two signatures with `{ .. }` for the bodies. Beyond a bare
//   contract surface it gave:
//   (a) the field doc of `anchor`, which names the design: the clock keeps the display units of
//       the I or P picture coded last, and "before the first picture, one frame period". That
//       is the initial value of a field, i.e. the answer to the start-up ambiguity of Annex
//       C.3 (vague place 1). It is a public doc comment, so it is surface, but it is a design
//       choice, not a sentence of the standard, and the contract below took it from there.
//   (b) the field doc of `units` ("display units from the first coded picture's decoding time
//       to the next coded picture's"), which fixes the origin and the meaning of `units`.
//   (c) the doc of `coded`: "0 is taken as 1" and "Saturates at u64::MAX" (behavior at the
//       edges of the domain), and of `new`: `upf` is 2 for interlaced, 1 for progressive.
//   (d) the return binding `-> (r: Self)` on `new`, which shows the real function is already
//       inside `verus!` (it does not show any existing ensures).
//   (e) the module doc names `crate::vbv` as a consumer and says the DTS comes from here.
//   The name of the directory listing showed that a file `blind.rs` exists beside this one; it
//   was not opened.
//
// VAGUE PLACES (what was assumed for each)
//   1. [H.262 Annex C.3, "Ambiguity at the beginning of a sequence"; 6.1.1.11 "If none exists,
//      at the start of the sequence, no frame is output"; H.222.0 2.4.2.4 "a multiple of the
//      nominal picture period"] The interval after the first I or P picture of the session
//      (the start-up re-ordering delay) is not fixed by C.9/C.11, which speak of "the previous
//      P-Picture or I-Picture" and there is none. ASSUMED: one frame period, `upf` display
//      units, as the `anchor` field doc says (leak (a)). The contract models it as a fictitious
//      anchor of `upf` units held in the re-order buffer before the first picture
//      (`held(upf, pics, 0) == upf`). Any value >= 1 keeps the display continuous; the choice
//      only moves every PTS by the same amount.
//   2. [public surface; H.262 6.3.10, 8.2.1 Table 8-7] `dur: u8` accepts 0..=255. The
//      standard can code only: progressive_sequence 1: 1, 2 or 3 frames (2 and 3 only at
//      59.94 and 60 Hz in Simple and Main profiles, Table 8-7); progressive_sequence 0, frame
//      picture: 2 or 3 fields (3 only with progressive_frame 1, and not at 23.976 or 24 Hz;
//      at MP@ML a B picture with vertical_size > 480 or at 25 Hz must not repeat, 8.2.1).
//      The doc says "0 is taken as 1". ASSUMED: every other value is taken literally
//      (`shown(d) == d` for d >= 1, no clamp to 3), so the arithmetic contract covers all 256
//      values; the plant clauses (the decoder's times equal the clock's) hold only when every
//      duration is one the stream can carry (`legal_dur`), which is a precondition on the
//      callers (rule 10), not on `coded`. Whether the frame-rate limits of Table 8-7 are
//      enforced by the caller is a question for phase 2.
//   3. [H.262 C.11, field-structure pictures] C.11 gives field pictures their own intervals
//      (T for a B field and the first field of an I/P frame, (2T - T) or (3T - T) for the
//      second field). `coded(dur, b)` has no way to say "field picture". ASSUMED: the session
//      codes frame pictures only (progressive_sequence 1 has only frame pictures, 6.3.5). If a
//      caller codes a field pair as one `coded(2, b)`, the C.11 sum over the pair equals the
//      frame rule (T + T for B; T + (anchor - T) for I/P), so the clock is right at the pair's
//      first field and after the pair, but it gives no time for the second field.
//   4. [public surface: "a session that codes B pictures (low_delay = 0)"; H.262 6.3.5
//      low_delay, C.10, C.12] With low_delay 1 the interval after an I/P picture is its OWN
//      duration (C.10, C.12), not the previous anchor's. The clock is defined for low_delay 0
//      only. ASSUMED: every session that uses this clock codes low_delay = 0 in its
//      sequence_extension, including sessions that happen to code no B picture (C.9/C.11
//      still apply then: the re-ordering delay "always exists"). Phase 2 must check the
//      caller writes low_delay = 0.
//   5. [public surface: `new(upf: u8)`] Only 1 and 2 have a meaning ("2: interlaced; 1:
//      progressive"; H.262 7.12: fields at twice the frame rate, or frames). ASSUMED: `new`
//      requires upf == 1 || upf == 2. Not stated: whether 0 should be "taken as 1" like `dur`.
//      With upf == 0 the first I/P interval would be 0, two pictures would share a decoding
//      time, against C.4/C.9 (every interval is T, 2T or 3T).
//   6. [public surface: "Saturates at u64::MAX"; H.262 C.4] At saturation two pictures share
//      a decoding time, which Annex C does not allow. ASSUMED acceptable: unreachable (2^64
//      fields at 60 Hz is about 9.7e9 years). The contract states the saturation exactly
//      (units == min(t(n), u64::MAX)) and says the clock moves at every picture below it.
//   7. [H.262 6.1.1.11, sequence_end_code] The final anchor is output after the last
//      picture, and a new sequence starts with no anchor held. The type has no "end of
//      sequence" or reset. ASSUMED: one clock spans one video sequence (repeat sequence
//      headers without sequence_end_code do not empty the re-order buffer: Annex C has no
//      reset at them). A session that ends a sequence and starts another needs a new clock
//      or a rule not in the public surface. Question for phase 2.
//   8. [H.262 6.1.1.11, 6.3.8] "The first coded frame after a sequence header shall not be a
//      B-frame"; "the first coded frame following a group_of_pictures_header() shall be a
//      coded I-frame". `coded` accepts b == true first. ASSUMED: the arithmetic is total, and
//      the plant clauses (presentation times) require the first picture not to be a B
//      picture (`session_legal`). A precondition on the callers.
//   9. [units; rule 21] `units` is in display units (fields or frames). The 90 kHz DTS is the
//      caller's: a field at 29.97 Hz is 1501.5 ticks, so the DTS must be computed from
//      `units` (exactly, or rounded once per picture from the origin), never by adding a
//      rounded period per picture. Not stated in the public surface; out of this type.
//  10. [docs/SPEC.md, rule 22] SPEC 9.4.2 (DVD table, 3:2 soft telecine row) says "each
//      picture is stamped at the end of the one before by its 2 or 3 fields (H.262 Annex C)".
//      That is true of the PTS in DISPLAY order. It is false of the DTS in CODING order: by
//      C.9/C.11 the decoding time after an I or P picture is the previous I or P picture's
//      duration, not its own and not the duration of "the one before" in coding order. The
//      sentence does not say which time stamp it means. Recorded, SPEC not edited.
//  11. [docs/SPEC.md, rule 22] SPEC 9.4.2 (and the brief of this task) cite "H.262 §6.3.10,
//      Table 6-18" for repeat_first_field. In H.262 (2000) and in Amd.4 (2012), Table 6-18 is
//      "Meaning of field_motion_type". The display durations are in the prose of 6.3.10
//      (top_field_first, repeat_first_field) and in 7.12. Recorded, SPEC not edited.
//  12. [public surface] `anchor` after a `coded(0, false)`: the doc says "0 is taken as 1".
//      ASSUMED: the anchor then holds 1 (the units the picture is shown for), not 0.
//
// WHAT THIS CONTRACT DOES NOT COVER
//   PTS/DTS in 90 kHz, field parity (7.12: fields alternate top/bottom; that is about
//   top_field_first, which the clock does not see), the VBV fullness itself (crate::vbv),
//   low_delay = 1 sessions, field pictures, and the callers.
//
// HOW TO USE IT IN PHASE 2
//   Move the spec fns and the proof fns into decode.rs (or a sibling module) and write
//       pub fn new(upf: u8) -> (r: Self)
//           requires new_requires(upf),
//           ensures new_ensures(upf, r),
//       pub fn coded(&mut self, dur: u8, b: bool)
//           ensures coded_ensures(*old(self), dur, b, *self),
//   `coded` has no `requires`: the doc makes it total. The plant clauses are in
//   `plant_*` lemmas that take `session_legal` as their precondition; the callers must supply
//   it (rule 10). Once the body shows S1 and S2, `lemma_coded_ensures_from_step` gives S3 and
//   S4 (through `lemma_step_refines`); the phase-2 body proof calls it. `lemma_step_exists`
//   shows coded_ensures can be met for every input.

use vstd::prelude::*;

verus! {

// ---------------------------------------------------------------------------------------------
// Stand-in for the real type, copied from the extraction (no derive: the real one derives
// Clone, Copy, Debug, PartialEq, Eq). Delete this when moving the contract into decode.rs.
pub struct DecodeClock {
    /// Display units from the first coded picture's decoding time to the next coded picture's.
    pub units: u64,
    /// Display units of the I or P picture coded last; before the first picture, one frame
    /// period.
    pub anchor: u8,
}

// ---------------------------------------------------------------------------------------------
// The plant: a coded video sequence, in coding order.

/// One coded frame picture as the session codes it: `dur` is what the caller passes to
/// `coded` (display units: fields when progressive_sequence 0, frames when 1; H.262 6.3.10,
/// 7.12), `b` is picture_coding_type == B (H.262 Table 6-12).
pub struct Pic {
    pub dur: u8,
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

/// The durations the stream can carry for a frame picture (H.262 6.3.10; 7.12).
/// progressive_sequence 1 (upf 1): repeat_first_field 0 -> 1 frame; rff 1, top_field_first 0
/// -> 2 frames; rff 1, tff 1 -> 3 frames. progressive_sequence 0 (upf 2): rff 0 -> 2 fields;
/// rff 1 (progressive_frame 1 only) -> 3 fields. Table 8-7 narrows this further by frame
/// rate and profile; that part is the caller's (vague place 2).
pub open spec fn legal_dur(upf: u8, dur: u8) -> bool {
    if upf == 1 {
        1 <= dur <= 3
    } else if upf == 2 {
        dur == 2 || dur == 3
    } else {
        false
    }
}

/// What the callers must supply for the plant clauses to mean what H.262 says:
/// - upf is 1 or 2 (vague place 5);
/// - the first coded picture is not a B picture (H.262 6.1.1.11; 6.3.8);
/// - every duration is one the stream can carry (H.262 6.3.10; vague place 2);
/// and, outside this model: low_delay = 0 (vague place 4), frame pictures only (3), one
/// sequence (7).
pub open spec fn session_legal(upf: u8, pics: Seq<Pic>) -> bool {
    &&& (upf == 1 || upf == 2)
    &&& (pics.len() > 0 ==> !pics[0].b)
    &&& forall|k: int| 0 <= k < pics.len() ==> legal_dur(upf, #[trigger] pics[k].dur)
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

pub open spec fn sat(x: int) -> int {
    if x > units_max() { units_max() } else { x }
}

/// The clock that the session must hold after coding `pics` (rule 2: the state is defined by
/// what the decoder does with the stream, not by the fields). `units` is t(len), saturated
/// ("Saturates at u64::MAX"); `anchor` is the units of the picture in the re-order buffer.
pub open spec fn clock_of(upf: u8, pics: Seq<Pic>) -> DecodeClock {
    DecodeClock {
        units: sat(t(upf, pics, pics.len())) as u64,
        anchor: held(upf, pics, pics.len()) as u8,
    }
}

// ---------------------------------------------------------------------------------------------
// Presentation (what the viewer sees). H.262 6.1.1.11 and H.222.0 2.4.2.4:
//   - a B picture is output when it is decoded (t_p = t_d);
//   - an I or P picture is held in the re-order buffer and output when the next I or P picture
//     is decoded; the final one is output "immediately after the frame reconstructed when the
//     last coded frame in the sequence was removed from the VBV buffer", i.e. at t(len).

/// The first non-B picture at index m or later, or pics.len().
pub open spec fn next_anchor_from(pics: Seq<Pic>, m: nat) -> nat
    decreases pics.len() - m,
{
    if m >= pics.len() {
        pics.len()
    } else if !pics[m as int].b {
        m
    } else {
        next_anchor_from(pics, m + 1)
    }
}

/// t_p of picture k (0-based, coding order), in display units from t(0).
pub open spec fn pts(upf: u8, pics: Seq<Pic>, k: nat) -> int {
    if pics[k as int].b {
        t(upf, pics, k)
    } else {
        t(upf, pics, next_anchor_from(pics, k + 1))
    }
}

/// The picture whose presentation STARTS at t(n): the B picture itself, or the previous I/P
/// picture taken out of the re-order buffer; None for the first I/P picture of the session
/// (nothing is output, 6.1.1.11).
pub open spec fn prev_anchor(pics: Seq<Pic>, n: nat) -> Option<nat>
    decreases n,
{
    if n == 0 {
        None
    } else if !pics[n - 1].b {
        Some((n - 1) as nat)
    } else {
        prev_anchor(pics, (n - 1) as nat)
    }
}

pub open spec fn out_at(pics: Seq<Pic>, n: nat) -> Option<nat> {
    if pics[n as int].b { Some(n) } else { prev_anchor(pics, n) }
}

// ---------------------------------------------------------------------------------------------
// The contract of the public functions.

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
    &&& (b ==> new.units as int == sat(old.units + shown(dur)) && new.anchor == old.anchor)
    // (S2) H.262 C.9 / C.11, I or P picture: the next decoding time is the PREVIOUS I/P
    //      picture's duration later (the one being output now from O_n), NOT this picture's
    //      own; this picture takes its place in O_n (6.1.1.11).
    &&& (!b ==> new.units as int == sat(old.units + old.anchor) && new.anchor as int == shown(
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
// Lemmas over the model. They are proven here without reading the code (they are about the
// standard's model only; no assume, admit or external_body). Phase 2 calls
// lemma_coded_ensures_from_step (which uses lemma_step_refines) at the end of `coded`; the
// plant_* lemmas say what S4 buys at the decoder, under session_legal. They are checks on the
// model; per rule 18, phase 2 keeps a plant_* lemma only if a contract it proves uses it.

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
            &&& b ==> new.units as int == sat(old.units + shown(dur)) && new.anchor == old.anchor
            &&& !b ==> new.units as int == sat(old.units + old.anchor) && new.anchor as int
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
        b ==> new.units as int == sat(old.units + shown(dur)) && new.anchor == old.anchor,
        !b ==> new.units as int == sat(old.units + old.anchor) && new.anchor as int == shown(dur),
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
        DecodeClock { units: sat(old.units + shown(dur)) as u64, anchor: old.anchor }
    } else {
        DecodeClock { units: sat(old.units + old.anchor) as u64, anchor: shown(dur) as u8 }
    };
    lemma_coded_ensures_from_step(old, dur, b, new);
}

/// The ledger (rule 5) of the display time the session has promised. Account: the start-up
/// delay plus every display unit coded. Holders: the units already presented before t(n)
/// (t(n) - upf of them, from the start of display at t = upf), and the picture in the
/// re-order buffer (held). Each picture's units are settled once: a B picture when it is
/// decoded, an I/P picture when the next I/P picture is (H.262 6.1.1.11).
pub proof fn lemma_ledger(upf: u8, pics: Seq<Pic>, n: nat)
    requires
        n <= pics.len(),
    ensures
        t(upf, pics, n) + held(upf, pics, n) == upf + total(pics, n),
    decreases n,
{
    if n > 0 {
        lemma_ledger(upf, pics, (n - 1) as nat);
    }
}

/// "The previous P-Picture or I-Picture" of C.9/C.11 is the picture in the re-order buffer.
pub proof fn lemma_prev_anchor_held(upf: u8, pics: Seq<Pic>, n: nat)
    requires
        n <= pics.len(),
    ensures
        match prev_anchor(pics, n) {
            Some(j) => j < n && !pics[j as int].b && held(upf, pics, n) == shown(
                pics[j as int].dur,
            ),
            None => held(upf, pics, n) == upf as int,
        },
    decreases n,
{
    if n > 0 {
        lemma_prev_anchor_held(upf, pics, (n - 1) as nat);
    }
}

/// Every interval of C.9/C.11 is the duration of the picture whose presentation starts at
/// t(n) (or the start-up delay when none does). With plant_out_at_presented: each picture is
/// presented from the decoding time at which it leaves the decoder or O_n, for exactly its
/// own units, and the next presentation starts where it ends: no gap, no overlap (H.262 7.12:
/// frames or fields "output ... at regular intervals"; 6.1.1.11; H.222.0 2.4.2.4).
pub proof fn plant_interval_is_shown(upf: u8, pics: Seq<Pic>, n: nat)
    requires
        n < pics.len(),
    ensures
        interval(upf, pics, n) == match out_at(pics, n) {
            Some(j) => shown(pics[j as int].dur),
            None => upf as int,
        },
{
    lemma_prev_anchor_held(upf, pics, n);
}

/// No I/P picture between j and m means the next anchor after j is the first at or after m.
pub proof fn lemma_next_anchor_skip(pics: Seq<Pic>, j: nat, m: nat)
    requires
        j <= m <= pics.len(),
        forall|i: int| j <= i < m ==> #[trigger] pics[i].b,
    ensures
        next_anchor_from(pics, j) == next_anchor_from(pics, m),
    decreases m - j,
{
    if j < m {
        lemma_next_anchor_skip(pics, j + 1, m);
    }
}

pub proof fn lemma_prev_anchor_gap(pics: Seq<Pic>, n: nat)
    requires
        n <= pics.len(),
    ensures
        match prev_anchor(pics, n) {
            Some(j) => forall|i: int| j < i < n ==> #[trigger] pics[i].b,
            None => forall|i: int| 0 <= i < n ==> #[trigger] pics[i].b,
        },
    decreases n,
{
    if n > 0 {
        lemma_prev_anchor_gap(pics, (n - 1) as nat);
    }
}

/// The picture output at t(n) is presented at t(n): t_p(out_at(n)) == t(n). With
/// plant_interval_is_shown, every presentation starts where the one before ends.
pub proof fn plant_out_at_presented(upf: u8, pics: Seq<Pic>, n: nat)
    requires
        n < pics.len(),
    ensures
        match out_at(pics, n) {
            Some(j) => j <= n && pts(upf, pics, j) == t(upf, pics, n),
            None => true,
        },
{
    if !pics[n as int].b {
        lemma_prev_anchor_held(upf, pics, n);
        lemma_prev_anchor_gap(pics, n);
        match prev_anchor(pics, n) {
            Some(j) => {
                lemma_next_anchor_skip(pics, j + 1, n);
            },
            None => {},
        }
    }
}

/// Decoding times strictly increase (H.262 C.4, C.9, C.11), under the callers' preconditions.
pub proof fn plant_t_increases(upf: u8, pics: Seq<Pic>, n: nat)
    requires
        session_legal(upf, pics),
        n < pics.len(),
    ensures
        t(upf, pics, n + 1) > t(upf, pics, n),
{
    lemma_held_bounds(upf, pics, n);
    lemma_shown_bounds(pics[n as int].dur);
}

pub proof fn lemma_t_monotone(upf: u8, pics: Seq<Pic>, a: nat, c: nat)
    requires
        session_legal(upf, pics),
        a <= c <= pics.len(),
    ensures
        t(upf, pics, a) <= t(upf, pics, c),
        a < c ==> t(upf, pics, a) < t(upf, pics, c),
    decreases c - a,
{
    if a < c {
        lemma_t_monotone(upf, pics, a, (c - 1) as nat);
        plant_t_increases(upf, pics, (c - 1) as nat);
    }
}

pub proof fn lemma_next_anchor_bounds(pics: Seq<Pic>, m: nat)
    ensures
        m <= pics.len() ==> m <= next_anchor_from(pics, m) <= pics.len(),
    decreases pics.len() - m,
{
    if m < pics.len() {
        lemma_next_anchor_bounds(pics, m + 1);
    }
}

/// Both directions of the re-ordering (H.222.0 2.4.2.4: "For presentation units that do not
/// require re-ordering delay, tpn(k) is equal to tdn(j) ... for example, for B-frames"):
/// a B picture is presented when it is decoded; an I or P picture strictly after.
pub proof fn plant_pts_vs_dts(upf: u8, pics: Seq<Pic>, k: nat)
    requires
        session_legal(upf, pics),
        k < pics.len(),
    ensures
        pics[k as int].b ==> pts(upf, pics, k) == t(upf, pics, k),
        !pics[k as int].b ==> pts(upf, pics, k) > t(upf, pics, k),
{
    if !pics[k as int].b {
        lemma_next_anchor_bounds(pics, k + 1);
        lemma_t_monotone(upf, pics, k, next_anchor_from(pics, k + 1));
    }
}

/// The ledger as the clock's fields: what S4 buys at the fields, below saturation.
pub proof fn plant_clock_ledger(upf: u8, pics: Seq<Pic>)
    requires
        t(upf, pics, pics.len()) <= units_max(),
    ensures
        clock_of(upf, pics).units + clock_of(upf, pics).anchor == upf + total(pics, pics.len()),
{
    lemma_ledger(upf, pics, pics.len());
    lemma_held_bounds(upf, pics, pics.len());
    lemma_total_nonneg(pics, pics.len());
    lemma_t_nonneg(upf, pics, pics.len());
}

pub proof fn lemma_total_nonneg(pics: Seq<Pic>, n: nat)
    ensures
        total(pics, n) >= 0,
    decreases n,
{
    if n > 0 {
        lemma_total_nonneg(pics, (n - 1) as nat);
    }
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

/// Worked example: an interlaced session (upf 2) of frame pictures in coding order
/// I(3) P(2) B(3) B(2) P(3) B(2) B(3), durations in fields (3 = repeat_first_field 1).
/// By C.11 and vague place 1: t = 0, 2, 5, 8, 10, 12, 14, 17. Presentation (6.1.1.11):
/// I [2,5), B [5,8), B [8,10), P [10,12), B [12,14), B [14,17), final P [17,20): continuous.
/// Ledger at the end: t(7) + held = 17 + 3 = upf + total = 2 + 18.
pub open spec fn example() -> Seq<Pic> {
    seq![
        Pic { dur: 3, b: false },
        Pic { dur: 2, b: false },
        Pic { dur: 3, b: true },
        Pic { dur: 2, b: true },
        Pic { dur: 3, b: false },
        Pic { dur: 2, b: true },
        Pic { dur: 3, b: true },
    ]
}

pub proof fn example_times()
    ensures
        t(2, example(), 1) == 2,
        t(2, example(), 2) == 5,
        t(2, example(), 3) == 8,
        t(2, example(), 4) == 10,
        t(2, example(), 5) == 12,
        t(2, example(), 6) == 14,
        t(2, example(), 7) == 17,
        held(2, example(), 7) == 3,
        pts(2, example(), 0) == 2,
        pts(2, example(), 1) == 10,
        pts(2, example(), 2) == 5,
        pts(2, example(), 4) == 17,
        clock_of(2, example()).units == 17,
        clock_of(2, example()).anchor == 3,
{
    let e = example();
    assert(e.len() == 7);
    assert(held(2, e, 0) == 2);
    assert(held(2, e, 1) == 3);
    assert(held(2, e, 2) == 2);
    assert(held(2, e, 3) == 2);
    assert(held(2, e, 4) == 2);
    assert(held(2, e, 5) == 3);
    assert(held(2, e, 6) == 3);
    assert(held(2, e, 7) == 3);
    assert(t(2, e, 0) == 0);
    assert(t(2, e, 1) == 2);
    assert(t(2, e, 2) == 5);
    assert(t(2, e, 3) == 8);
    assert(t(2, e, 4) == 10);
    assert(t(2, e, 5) == 12);
    assert(t(2, e, 6) == 14);
    assert(t(2, e, 7) == 17);
    assert(next_anchor_from(e, 7) == 7);
    assert(next_anchor_from(e, 6) == 7);
    assert(next_anchor_from(e, 5) == 7);
    assert(next_anchor_from(e, 4) == 4);
    assert(next_anchor_from(e, 3) == 4);
    assert(next_anchor_from(e, 2) == 4);
    assert(next_anchor_from(e, 1) == 1);
}

} // verus!
