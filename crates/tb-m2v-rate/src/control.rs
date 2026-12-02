//! Rate control of one session (the C++ `RateControl` and the rate-control halves of
//! `Batch::begin`, `quantize`, `choose`, `retry`, `collect`, `host_repeat`).
//!
//! Per picture the caller runs:
//! 1. [`RateControl::begin_picture`] before the picture's parameters go to the device, with
//!    `dec_units` the picture's decoding time on the session's clock in display units (fields
//!    of an interlaced sequence, frame periods of a progressive one) from the first picture's
//!    (`n_coded` frame periods while every picture is shown for one; with repeat_first_field
//!    the intervals of H.262 Annex C.9 and C.11) and `new_rate = Some(rate)` when a pending rate change takes effect
//!    with this picture (the C++: a pending ticket, and the picture is a key frame or the
//!    change is not held for one). Its [`ParInputs`] go into the picture's `SessPar`;
//!    `SessPar::keep` starts at 64.
//! 2. [`RateControl::plan_picture`] when the row statistics are back, with a [`PicCtx`] whose
//!    `rate` is the session's rate after step 1: target, limits, row quantizers in `rowq`.
//!    The returned value is `SessPar::keep` for the first pass. Then the caller's own check
//!    (`launch_qent`): when a row code is below `SessPar::qfloor`, set `qfloor` to 1, repeat
//!    the transform and count `stats.rexf`.
//! 3. [`RateControl::after_pass`] when the sizes of a quantize-and-pack pass are back: accept,
//!    or quantize again (once toward the target, always when the picture is over its limit,
//!    down the ladder to rung 36, and to the all-skipped picture when it does not fit the
//!    buffer). On [`Pass::Again`] the caller sets
//!    `SessPar::keep`; on `all_skipped` it also sets `want_pred = 1`, every macroblock to
//!    forward with zero vectors, and repeats the transform; on `i_becomes_p` (`ctx.pic_type`
//!    and `ctx.key` are already changed) it sets `pic_type = P`, `fwd = newer`, drops the GOP
//!    header and restores the old `tref_base`; then it uploads `rowq`, makes the `qfloor`
//!    check of step 2 again and runs the pass. Repeat until [`Pass::Accept`]. A session with a
//!    fixed quantizer is judged too: its pictures must fit the buffer.
//! 4. [`RateControl::finish_picture`] with the same `ctx`, the last pass's [`PicStat`], the
//!    size of the access unit as written (`8 * (header bytes + slice bytes)`, headers re-made
//!    for the new type when an I picture became P; no accepted pass is larger than the output
//!    buffer, so nothing is cut) and the row
//!    quantizers as they stand: buffer and model updates.
//!
//! A picture made on the host (a repeat, shed or held picture) takes only
//! [`RateControl::repeat_picture`], at its decoding time, with the type the GOP structure
//! gave the position; it does not apply a pending rate change (the C++ applies those only in
//! `Batch::begin`).
//!
//! The buffer model ([`crate::vbv`]) is exact: it takes whole display units, bit/s and bits
//! and counts in integers. Everything here that weighs and decides is `f64` arithmetic as the
//! C++ had it, on the model's values rounded once ([`crate::approx`]): `cur.cap`,
//! `cur.e_before`, the queue and D.

use tb_kernel_abi::{NZ_BINS, PIC_B, PIC_I, PIC_P, PIC_ROW_WORDS, PicStat, RowStat};
use vstd::prelude::*;

use crate::approx;
use crate::model::{QSCALE, RateModel, nz_at};
use crate::vbv::Vbv;

verus! {

/// Ladder rung of the all-skipped picture. Rungs 32..=36 keep the first 12, 6, 3, 1, 0
/// coefficients of each block at quantizer code 31.
pub const RUNG_SKIP: u8 = 37;

/// Coefficients kept per block on rungs 32.. (`k_rung_keep`).
pub const RUNG_KEEP: [u8; 6] = [12, 6, 3, 1, 0, 0];

} // verus!
/// Quantizer codes below the last picture's lowest for which the transform keeps coefficients
/// (`QFLOOR_MARGIN`).
pub const QFLOOR_MARGIN: u8 = 3;

/// What rate control decided, as it decides it: the hooks of the golden recorder
/// (`crates/tb-golden/vectors/README.md`, records `vbv`, `choose` and `pass`). Every method has an empty default;
/// `()` observes nothing. The `*_obs` methods of [`RateControl`] call it at the points where the
/// C++ wrote those records; the plain methods pass `()`.
pub trait Observer {
    /// The buffer model after an operation.
    fn vbv(&mut self, _event: VbvEvent, _vbv: &Vbv) {}
    /// [`RateControl::choose`] has chosen.
    fn choose(&mut self, _event: &ChooseEvent<'_>) {}
    /// A pass of [`RateControl::after_pass`] is judged (sessions with rate control only).
    fn pass(&mut self, _event: &PassEvent) {}
}

impl Observer for () {}

/// An operation on the buffer model, with its operands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VbvEvent {
    /// [`Vbv::advance`] to this time.
    Advance {
        /// The time in display units ([`Vbv::ticks`] of it).
        to: u64,
    },
    /// [`Vbv::set_rate`].
    SetRate {
        /// From this time, in display units.
        at: u64,
        /// The rate, bit/s.
        rate: u64,
    },
    /// [`Vbv::add`] of a picture.
    Add {
        /// Its bits.
        bits: u64,
    },
}

/// The picture clock of a session: what the buffer model's time base is made of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PictureClock {
    /// Frames per second, numerator.
    pub fps_n: u32,
    /// Frames per second, denominator.
    pub fps_d: u32,
    /// Display units per frame period: 2 (fields) in an interlaced sequence, 1 in a
    /// progressive one. Picture times are counted in these.
    pub upf: u8,
}

impl PictureClock {
    /// Frames per second as the heuristics use it.
    pub fn fps(self) -> f64 {
        f64::from(self.fps_n) / f64::from(self.fps_d)
    }
}

/// What [`RateControl::choose`] decided.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChooseEvent<'a> {
    /// `PIC_*`.
    pub pic_type: u8,
    /// The slice budget asked for.
    pub target: f64,
    /// The model used.
    pub theta: f64,
    /// The model's header bits as stored (negative: not measured yet).
    pub hdr: f64,
    /// Some code was predicted to fit.
    pub ok: bool,
    /// The result: `cur.code`, `cur.frac`, `cur.nzpred` and the row codes.
    pub code: u8,
    #[allow(missing_docs, reason = "as code")]
    pub frac: f64,
    #[allow(missing_docs, reason = "as code")]
    pub nzpred: f64,
    #[allow(missing_docs, reason = "as code")]
    pub rowq: &'a [u8],
}

/// What a quantize-and-pack pass measured and how [`RateControl::after_pass`] judges it, before
/// it changes anything.
#[derive(Clone, Copy, Debug, PartialEq)]
#[allow(
    missing_docs,
    reason = "the fields of the golden record `pass` (crates/tb-golden/vectors/README.md)"
)]
pub struct PassEvent {
    pub pic_type: u8,
    pub have_ref: bool,
    pub tries: u32,
    pub rung: u8,
    pub bytes: u32,
    pub tex_bits: u32,
    pub over_cap: bool,
    /// Rows with more than two macroblocks above the limit of H.262 Table 8-6
    /// ([`PicStat::big_rows`]).
    pub big_rows: [u32; PIC_ROW_WORDS],
    pub tgt: f64,
    pub limit: f64,
    pub must: bool,
    pub want: bool,
    pub code: u8,
    pub frac: f64,
    pub nzpred: f64,
    pub theta: f64,
    pub hdr: f64,
}

/// Picture type index used by the per-type state: 1 = I, 2 = P, 3 = B (index 0 unused, as in
/// the C++).
pub type ByType<T> = [T; 4];

/// What rate control needs to know about the picture being coded.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PicCtx {
    /// `PIC_*` as the picture is being coded (an I picture that the ladder replaces becomes P).
    pub pic_type: u8,
    /// A key frame: starts a GOP budget.
    pub key: bool,
    /// The session has a reference picture (false only for the first picture of a stream,
    /// which can be neither skipped nor replaced).
    pub have_ref: bool,
    /// Macroblocks per picture. Must equal the `nmb` given to [`RateControl::new`], which is
    /// the value rate control uses.
    pub nmb: u32,
    /// Frames per second.
    pub fps: f64,
    /// The session's delivery rate in bit/s that applies to this picture.
    pub rate: f64,
    /// Key frame distance of the session.
    pub gop: u32,
    /// Anchor distance of the session.
    pub m: u32,
    /// Pictures from this one to the next key frame (the length of the GOP when `key`). The
    /// C++ difference `next_key - disp` can be 0 or negative only when something upstream went
    /// wrong; both are treated as 1 there and 0 is treated as 1 here. When pictures are shown
    /// for different times (film: two and three fields) this is an estimate, the time to the
    /// next key frame over the mean display time of a picture; it only divides the budget.
    pub to_next_key: u32,
    /// Display time from this picture to the next key frame in frame periods: what the GOP
    /// budget is delivered in. `to_next_key` as a number while every picture is shown for one
    /// frame period.
    pub gop_frames: f64,
    /// Display time of this picture in frame periods (1; 1.5 for three fields; 2 or 3 for a
    /// repeated frame of a progressive sequence): its share of the delivery.
    pub frames: f64,
    /// Bits of the access unit's headers.
    pub hdr_bits: f64,
    /// Bytes the output buffer holds per picture (`cap_words * 4`).
    pub cap_bytes: u32,
    /// Fixed quantizer codes (I, P, B) for a session without rate control.
    pub fixed_q: [u8; 3],
}

/// The values of `SessPar` that rate control decides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParInputs {
    /// `SessPar::avg_act`.
    pub avg_act: u16,
    /// `SessPar::lam`.
    pub lam: u16,
    /// `SessPar::qfloor`.
    pub qfloor: u8,
}

/// What to do after a quantize-and-pack pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pass {
    /// The picture stands.
    Accept,
    /// Quantize and pack again with the row quantizers now in `rowq`.
    Again {
        /// `SessPar::keep` for the pass (64: all coefficients).
        keep: u8,
        /// The picture becomes all-skipped: the caller sets every macroblock to forward with a
        /// zero vector and repeats the transform (`want_pred = 1`) before quantizing.
        all_skipped: bool,
        /// An I picture is replaced by a P picture (no GOP header; temporal_reference keeps
        /// counting from the old GOP).
        i_becomes_p: bool,
    },
}

/// What the access unit reports about rate control.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PicResult {
    /// Mean quantiser_scale of the picture (`112 * (1 + rung - 31)` on the ladder).
    pub avg_q: f64,
    /// Mux queue after this picture, bits.
    pub queue_bits: f64,
    /// Bits deliverable in the next D seconds.
    pub cap_bits: f64,
    /// How much larger the picture could have been.
    pub room_bits: f64,
    /// 0, or the ladder rung (32..=37).
    pub rung: u8,
    /// Quantization passes beyond the first.
    pub tries: u32,
}

/// Rate-control state of one session. Field names follow the C++ `RateControl` so that golden
/// records map one to one.
#[derive(Clone, Debug, PartialEq)]
pub struct RateControl {
    /// Rate-controlled: the quantizer follows a target. `false`: fixed quantizer, which only
    /// the buffer (and the macroblock size rule) can make coarser. The buffer model runs in
    /// both cases.
    pub cbr: bool,
    /// Macroblocks per picture (the C++ reads `g.nmb` of the batch; kept here so that
    /// [`RateControl::choose`] can be called without a [`PicCtx`]).
    pub nmb: u32,
    /// Complexity per picture type (bits x quantiser_scale).
    pub x: ByType<f64>,
    /// Bits left in the GOP budget.
    pub r: f64,
    /// Pictures of each type left in the GOP.
    pub left: ByType<u32>,
    /// Model per picture type.
    pub mdl: ByType<RateModel>,
    /// Rung the last picture of each type ended on (0: none).
    pub last_rung: ByType<u8>,
    /// Average macroblock activity of the last picture.
    pub avg_act: f64,
    /// quantiser_scale of the previous picture.
    pub last_qs: f64,
    /// Lowest row quantizer code of the last picture of each type (0: none yet).
    pub floor_hist: ByType<u8>,
    /// The buffer model.
    pub vbv: Vbv,
    /// The session's ceiling, bit/s: the rate the sequence header names and the mux never
    /// delivers above (H.262 C.3.1, R(n) <= Rmax).
    pub max_bitrate: u64,
    /// [`min_rate`] of the session: the lowest rate at which a picture can always end as an
    /// all-skipped picture that fits.
    pub min_rate: u64,
    /// [`first_min`] of the session, for the buffer the model has: the lowest rate at which
    /// its first picture is certain to fit.
    pub first_min: u64,
    /// Working state of the picture being coded.
    pub cur: Working,
    /// Per macroblock row of the picture being coded: the lowest quantizer code the row may
    /// take, raised when a pass showed more than two of its macroblocks above 4608 bits
    /// (H.262 Table 8-6); 0: no floor.
    pub row_floor: Vec<u8>,
    /// The row quantizers of the pass being judged, kept while a correction is tried (one
    /// entry per macroblock row; working memory of [`RateControl::after_pass`]).
    pub rowq_pass: Vec<u8>,
    /// Counters.
    pub stats: Stats,
}

/// Working state of the picture being coded.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[allow(
    missing_docs,
    reason = "names and meanings are those of the C++ RateControl"
)]
pub struct Working {
    pub target: f64,
    pub hard: f64,
    pub limit: f64,
    pub hdr_bits: f64,
    pub nzpred: f64,
    pub cap: f64,
    pub e_before: f64,
    pub tries: u32,
    pub rung: u8,
    pub code: u8,
    pub frac: f64,
}

/// Counters of one session.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[allow(
    missing_docs,
    reason = "names and meanings are those of the C++ RateControl"
)]
pub struct Stats {
    pub retries: u64,
    pub rung_pics: u64,
    pub skip_pics: u64,
    pub isub: u64,
    pub violations: u64,
    pub rexf: u64,
    /// Passes made because a row broke the macroblock size rule of H.262 Table 8-6.
    pub mbfix: u64,
    pub room_min: f64,
}

/// Why a session's rate configuration is refused (the C++ `Encoder::open`).
#[derive(Clone, Copy, Debug, PartialEq, thiserror::Error)]
pub enum RateConfigError {
    /// The initial rate is outside `[min, max]`.
    #[error("session rate {rate} outside [{min}, {max}]")]
    RateOutOfRange {
        /// Requested rate, bit/s.
        rate: u64,
        /// Lowest rate at which the buffer guarantee holds for this format.
        min: u64,
        /// The session's ceiling.
        max: u64,
    },
    /// `vbv_bits` is below 16384.
    #[error("no buffer")]
    NoBuffer,
}

/// `std::max(a, b)`: `b` only when `a < b`.
fn max(a: f64, b: f64) -> f64 {
    if a < b { b } else { a }
}

/// `std::min(a, b)`: `b` only when `b < a`.
fn min(a: f64, b: f64) -> f64 {
    if b < a { b } else { a }
}

/// `std::clamp(v, lo, hi)` (libstdc++: `v < lo ? lo : hi < v ? hi : v`).
fn clamp(v: f64, lo: f64, hi: f64) -> f64 {
    if v < lo {
        lo
    } else if hi < v {
        hi
    } else {
        v
    }
}

/// Sum of the histograms of all rows (the C++ `RowStat tot{}` loop; `uint32_t` adds wrap).
fn total(rows: &[RowStat]) -> RowStat {
    let mut tot = RowStat::default();
    for r in rows {
        for i in 0..NZ_BINS {
            tot.nz[i] = tot.nz[i].wrapping_add(r.nz[i]);
        }
    }
    tot
}

/// quantiser_scale of a code, as `double`.
fn qscale(code: u8) -> f64 {
    f64::from(QSCALE[usize::from(code)])
}

/// Header bits of the model, or the default per macroblock while not measured.
fn model_hdr(m: &RateModel, nmb: u32, pic_type: u8) -> f64 {
    if m.hdr >= 0.0 {
        m.hdr
    } else {
        f64::from(nmb)
            * if pic_type == PIC_I {
                30.0
            } else if pic_type == PIC_P {
                14.0
            } else {
                10.0
            }
    }
}

// The integer decisions, verified by Verus against `contracts/blind.rs` (section 5): what
// follows a rung, a code, a size, without the heuristics' floating point.
verus! {

/// The next quantizer code that at least doubles quantiser_scale (31 at the end of the scale):
/// the step by which a row is made coarser when its macroblocks are too large.
pub fn coarser(code: u8) -> (r: u8)
    ensures
        r <= 31,
        // a real step, but at the end of the scale
        code < 31 ==> r > code,
        // the least code that doubles the scale, when there is one
        ({
            let from = if code < 31 { code } else { 31 };
            &&& r < 31 ==> QSCALE[r as int] as int >= 2 * QSCALE[from as int] as int
            &&& forall|c: int| code < c < r ==> ((#[trigger] QSCALE[c]) as int) < 2 * QSCALE[from as int] as int
        }),
{
    let from = if code < 31 { code } else { 31 };
    let want = 2 * u32::from(QSCALE[usize::from(from)]);
    let mut c = code.saturating_add(1);
    while c <= 31
        invariant
            code < c || code == 255,
            from == (if code < 31 { code } else { 31u8 }),
            want == 2 * QSCALE[from as int] as int,
            forall|k: int| code < k < c ==> ((#[trigger] QSCALE[k]) as int) < want,
        decreases 256 - c,
    {
        if u32::from(QSCALE[usize::from(c)]) >= want {
            return c;
        }
        c += 1;
    }
    31
}

/// `SessPar::keep` that goes with a ladder rung: 64 below rung 32, `RUNG_KEEP` on rungs
/// 32..=36, 0 on the all-skipped rung.
pub fn keep_for_rung(rung: u8) -> (r: u8)
    ensures
        rung < 32 ==> r == 64,
        32 <= rung <= 36 ==> r == RUNG_KEEP[rung - 32],
        rung >= 37 ==> r == 0,
        r <= 64,
{
    if rung <= 31 {
        64
    } else if rung <= 36 {
        RUNG_KEEP[usize::from(rung - 32)]
    } else {
        0
    }
}

/// The rung after `rung` for a pass that still does not fit: `step` rungs up, to 36 at most,
/// and past 36 one at a time (the all-skipped picture only directly after rung 36).
fn ladder_next(rung: u8, step: u8) -> (r: u8)
    requires
        // (no rung above 38 is ever stored: `after_pass` brings 38 back to 37)
        rung <= 38,
        1 <= step <= 3,
    ensures
        // progress: the caller's "repeat until Accept" ends
        r > rung,
        r <= 39,
        // the all-skipped picture is reached from rung 36 only
        r >= RUNG_SKIP ==> rung >= 36,
        rung < 36 ==> r <= 36,
{
    if rung == 31 {
        32
    } else if rung >= 36 {
        rung + 1
    } else {
        let up = rung + step;
        if up < 36 {
            up
        } else {
            36
        }
    }
}

/// The slices and the 64 bytes kept free do not fit the output buffer (`uint32_t + int` stays
/// `uint32_t` in the C++: the sum wraps).
fn over_cap(bytes: u32, cap_bytes: u32) -> (r: bool)
    ensures
        // where the sum does not wrap, the plain comparison
        bytes <= u32::MAX - 64 ==> r == (bytes + 64 > cap_bytes),
{
    u64::from(bytes.wrapping_add(64)) > u64::from(cap_bytes)
}

} // verus!

/// Lowest rate at which the buffer guarantee holds: one frame period of delivery covers twice
/// the all-skipped picture with its headers and captions (the C++ `Session::min_rate`).
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the C++ truncates to long"
)]
pub fn min_rate(mbh: u32, fps: f64) -> u64 {
    // per slice: start code, quantizer, two coded macroblocks, alignment: under 10 bytes;
    // sequence, GOP and picture headers under 80 bytes; cc_data with 31 triplets 105 bytes
    let bytes = f64::from(mbh) * 10.0 + 80.0 + 105.0;
    (16.0 * bytes * fps) as i64 as u64 + 1
}

verus! {

/// [`first_picture_bits`], as the contracts name it.
pub open spec fn first_picture_bits_spec(nmb: u32, mbh: u32) -> int {
    125 * nmb + 45 * mbh + 8 * 185
}

/// Most bits of an I picture on ladder rung 36, where every block is its DC coefficient alone
/// (the only form the first picture of a stream can take when nothing larger fits: it can be
/// neither skipped nor replaced). Per macroblock: address increment 1, macroblock_type 2,
/// dct_type 1, quantiser_scale_code 5, four luminance blocks of at most 7 + 8 bits
/// (dct_dc_size 8, Table B.12, and the differential), two chrominance blocks of at most
/// 8 + 8 (Table B.13), six End of Block codes of at most 4 bits (Table B.15): 125 bits. Per
/// row: the slice header (38 bits) and up to 7 bits of alignment. Plus the sequence, GOP and
/// picture headers and the caption user data that [`min_rate`] counts (185 bytes).
pub fn first_picture_bits(nmb: u32, mbh: u32) -> (r: u64)
    ensures
        r == first_picture_bits_spec(nmb, mbh),
        r <= 0xffff_ffff_ff,
{
    125 * u64::from(nmb) + 45 * u64::from(mbh) + 8 * 185
}

/// Lowest rate at which the first picture of a stream is certain to fit the buffer: delivered
/// at `rate`, the buffer has room for `rate * vbv_bits / max_bitrate` bits (less the 64 that
/// rate control keeps free), and [`first_picture_bits`] must fit. In whole numbers: at the
/// result the picture fits, one bit/s below it does not (`u64::MAX` when no rate a `u64` holds
/// is enough; a buffer of 0 bits counts as 1).
pub fn first_min(nmb: u32, mbh: u32, max_bitrate: u64, vbv_bits: u64) -> (r: u64)
    ensures
        ({
            let need = (first_picture_bits_spec(nmb, mbh) + 64) * max_bitrate as int;
            let vbv = if vbv_bits == 0 { 1int } else { vbv_bits as int };
            // at `r` it fits
            &&& r < u64::MAX ==> r as int * vbv >= need
            // and at no lower rate
            &&& r > 0 ==> (r as int - 1) * vbv < need
        }),
{
    let bits = u128::from(first_picture_bits(nmb, mbh) + 64);
    let vbv = u128::from(if vbv_bits == 0 { 1 } else { vbv_bits });
    assert(bits * max_bitrate <= 0xffff_ffff_ffff * 0xffff_ffff_ffff_ffff) by (nonlinear_arith)
        requires
            0 <= bits <= 0xffff_ffff_ffff,
            max_bitrate <= 0xffff_ffff_ffff_ffff,
    ;
    let need = bits * u128::from(max_bitrate);
    let q = need / vbv;
    let m = need % vbv;
    assert(need == vbv * q + m && 0 <= m < vbv) by {
        vstd::arithmetic::div_mod::lemma_fundamental_div_mod(need as int, vbv as int);
        vstd::arithmetic::div_mod::lemma_mod_bound(need as int, vbv as int);
    }
    // the ceiling of the quotient
    let up = if m == 0 { q } else { q + 1 };
    assert(up * vbv >= need && (up > 0 ==> (up - 1) * vbv < need)) by (nonlinear_arith)
        requires
            need == vbv * q + m,
            0 <= m < vbv,
            up == (if m == 0 { q } else { (q + 1) as u128 }),
    ;
    if up > 0xffff_ffff_ffff_ffff {
        assert((0xffff_ffff_ffff_ffff - 1) * vbv < need) by (nonlinear_arith)
            requires
                (up - 1) * vbv < need,
                up > 0xffff_ffff_ffff_ffff,
                vbv > 0,
        ;
        u64::MAX
    } else {
        up as u64
    }
}

} // verus!

impl RateControl {
    /// State of a new session: fixed quantizer when `bitrate == 0`, else rate-controlled with
    /// the initial complexities of `Encoder::open`; in both cases with a buffer of
    /// `vbv_bits / max_bitrate` seconds. A fixed-quantizer session is delivered at
    /// `max_bitrate`; its quantizer is fixed as long as its pictures fit the buffer (see
    /// [`RateControl::after_pass`]).
    ///
    /// A session needs `vbv_bits >= 16384` ([`RateConfigError::NoBuffer`]) and
    /// `max(min_rate, first_min) <= rate <= max_bitrate`, `rate` being `bitrate` or, for a
    /// fixed quantizer, `max_bitrate`, where [`first_min`] is the rate at which the first
    /// picture of the stream fits the buffer whatever its content
    /// ([`RateConfigError::RateOutOfRange`]). With it the buffer guarantee has no exception:
    /// every later picture can end as an all-skipped picture, which [`min_rate`] covers.
    ///
    /// `clock` gives the frame rate ([`PictureClock::fps`] is the `fps` of [`min_rate`]) and
    /// the display unit that picture times are counted in.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "the C++ converts long to double and truncates to long"
    )]
    pub fn new(
        bitrate: u64,
        max_bitrate: u64,
        vbv_bits: u64,
        nmb: u32,
        mbh: u32,
        clock: PictureClock,
    ) -> Result<Self, RateConfigError> {
        let fps = clock.fps();
        let cbr = bitrate > 0;
        let mut x = [0.0; 4];
        let min = min_rate(mbh, fps).max(first_min(nmb, mbh, max_bitrate, vbv_bits));
        if vbv_bits < 16384 {
            return Err(RateConfigError::NoBuffer);
        }
        // A fixed-quantizer session is delivered at its ceiling.
        let rate = if cbr { bitrate } else { max_bitrate };
        if rate < min || rate > max_bitrate {
            return Err(RateConfigError::RateOutOfRange {
                rate,
                min,
                max: max_bitrate,
            });
        }
        if cbr {
            let b = bitrate as f64;
            x[usize::from(PIC_I)] = 160.0 * b / 115.0;
            x[usize::from(PIC_P)] = 60.0 * b / 115.0;
            x[usize::from(PIC_B)] = 42.0 * b / 115.0;
        }
        let vbv = Vbv::new(
            clock.fps_n,
            clock.fps_d,
            clock.upf,
            max_bitrate,
            vbv_bits,
            rate,
        );
        Ok(Self {
            cbr,
            nmb,
            x,
            r: 0.0,
            left: [0; 4],
            mdl: [RateModel::default(); 4],
            last_rung: [0; 4],
            avg_act: 400.0,
            last_qs: 16.0,
            floor_hist: [0; 4],
            vbv,
            max_bitrate,
            min_rate: min_rate(mbh, fps),
            first_min: first_min(nmb, mbh, max_bitrate, vbv_bits),
            cur: Working::default(),
            row_floor: vec![0; mbh as usize],
            rowq_pass: vec![0; mbh as usize],
            stats: Stats {
                room_min: 1e18,
                ..Stats::default()
            },
        })
    }

    /// The lowest rate the session takes now. Before its first picture
    /// `max(min_rate, first_min)`, the floor [`RateControl::new`] holds the opening rate to:
    /// the first picture can be neither skipped nor replaced, and it is coded and delivered at
    /// the rate the session starts with, whether that is the opening rate or one set before
    /// the picture. From the first picture on, [`min_rate`].
    pub fn rate_floor(&self) -> u64 {
        if self.vbv.no_picture_yet() {
            self.min_rate.max(self.first_min)
        } else {
            self.min_rate
        }
    }

    /// `rate` within what the session takes now: `std::clamp(rate, rate_floor(), max_bitrate)`.
    /// The one clamp of a session's rate: [`RateControl::begin_picture`] applies it to the
    /// rate it is given, and whoever tells the mux a session's rate asks here for the rate the
    /// session will have. A rate inside the range is returned as it is.
    pub fn admit_rate(&self, rate: u64) -> u64 {
        let (lo, hi) = (self.rate_floor(), self.max_bitrate);
        if rate < lo {
            lo
        } else if hi < rate {
            hi
        } else {
            rate
        }
    }

    /// `SessPar::keep` for the current pass: follows from the rung (see [`keep_for_rung`]).
    pub fn keep(&self) -> u8 {
        keep_for_rung(self.cur.rung)
    }

    /// Start a picture at time `dec_units` (display units on the decoding clock; the coded
    /// index times the units of a frame period while every picture is shown for one): advance
    /// the buffer, apply a rate change that takes effect with this picture (within the
    /// session's range, [`RateControl::admit_rate`]: no session starts below the rate that
    /// carries its first picture, none goes above its ceiling), note the
    /// deliverable bits. Returns what
    /// goes into the picture's `SessPar`. `fixed_q` is the picture's fixed quantizer code for a
    /// session without rate control. Resets the picture's `tries` and `rung`
    /// (the C++ `Batch::begin`). `pic_type` must be 1, 2 or 3.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the C++ converts the clamped doubles to uint16_t"
    )]
    pub fn begin_picture(
        &mut self,
        dec_units: u64,
        new_rate: Option<u64>,
        pic_type: u8,
        fixed_q: u8,
    ) -> ParInputs {
        self.begin_picture_obs(dec_units, new_rate, pic_type, fixed_q, &mut ())
    }

    /// [`RateControl::begin_picture`], observed.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the C++ converts the clamped doubles to uint16_t"
    )]
    pub fn begin_picture_obs<O: Observer + ?Sized>(
        &mut self,
        dec_units: u64,
        new_rate: Option<u64>,
        pic_type: u8,
        fixed_q: u8,
        obs: &mut O,
    ) -> ParInputs {
        let t = self.vbv.ticks(dec_units);
        let e_before = self.vbv.advance(t);
        self.cur.e_before = approx::bits(&self.vbv, e_before);
        obs.vbv(VbvEvent::Advance { to: dec_units }, &self.vbv);
        if let Some(rate) = new_rate {
            let rate = self.admit_rate(rate);
            self.vbv.set_rate(t, rate);
            obs.vbv(
                VbvEvent::SetRate {
                    at: dec_units,
                    rate,
                },
                &self.vbv,
            );
        }
        self.cur.cap = approx::cap_bits(&self.vbv);
        let avg_act = clamp(self.avg_act, 1.0, 65535.0) as u16;
        let lam = clamp(self.last_qs / 2.0, 1.0, 400.0) as u16;
        let qfloor = if self.cbr {
            match self.floor_hist[usize::from(pic_type)] {
                0 => 1,
                f => f.saturating_sub(QFLOOR_MARGIN).max(1),
            }
        } else {
            fixed_q
        };
        self.cur.tries = 0;
        self.cur.rung = 0;
        self.row_floor.fill(0);
        ParInputs {
            avg_act,
            lam,
            qfloor,
        }
    }

    /// Target, limits and row quantizers for the picture, from its row statistics. Writes one
    /// quantizer code per macroblock row to `rowq` and returns `SessPar::keep` for the first
    /// pass (below 64 when the last picture of this type ended on the ladder)
    /// (the C++ `Batch::quantize`). `rows` and `rowq` hold one entry per macroblock row.
    pub fn plan_picture(&mut self, ctx: &PicCtx, rows: &[RowStat], rowq: &mut [u8]) -> u8 {
        self.plan_picture_obs(ctx, rows, rowq, &mut ())
    }

    /// [`RateControl::plan_picture`], observed.
    pub fn plan_picture_obs<O: Observer + ?Sized>(
        &mut self,
        ctx: &PicCtx,
        rows: &[RowStat],
        rowq: &mut [u8],
        obs: &mut O,
    ) -> u8 {
        let ty = usize::from(ctx.pic_type);
        let nmb = f64::from(self.nmb);
        let mut asum = 0.0;
        let mut intra: u32 = 0;
        for r in rows {
            asum += f64::from(r.act_sum);
            intra = intra.wrapping_add(r.n_intra);
        }
        self.avg_act = asum / nmb;
        self.cur.hdr_bits = ctx.hdr_bits;
        let room = self.cur.cap - self.cur.e_before;
        if !self.cbr {
            // The fixed quantizer, and the one limit the picture has: it must fit the buffer.
            let q = ctx.fixed_q[ty - 1].clamp(1, 31);
            rowq.fill(q);
            self.cur.code = q;
            self.cur.frac = 0.0;
            self.cur.hard = room - 64.0;
            self.cur.limit = self.cur.hard;
            self.cur.target = 0.0;
            return self.keep();
        }
        let rate = ctx.rate;
        let t = 1.0 / ctx.fps;
        if ctx.key {
            // GOP budget (TM5 step 1), anchored to the buffer: every GOP is planned to end with
            // the queue at 15 % of what the mux delivers in D at the current rate.
            let len = ctx.to_next_key.max(1);
            let m = ctx.m;
            self.left = [0, 1, 0, 0];
            for gpos in 1..len {
                let k = if gpos % m == 0 || gpos == len - 1 {
                    PIC_P
                } else {
                    PIC_B
                };
                self.left[usize::from(k)] += 1;
            }
            // the budget is what the mux delivers until the next key frame: a matter of display
            // time, not of the number of pictures
            self.r = rate * ctx.gop_frames * t
                + (0.15 * rate * approx::d_seconds(&self.vbv) - self.cur.e_before);
        }
        let kp = 1.0;
        let kb = 1.4;
        // Complexity of this picture from its own statistics (bits at the last quantizer x
        // that quantizer).
        {
            let tot = total(rows);
            let m = self.mdl[ty];
            let qref = clamp(self.last_qs, 2.0, 112.0);
            let hdr = model_hdr(&m, self.nmb, ctx.pic_type);
            self.x[ty] = qref * (m.theta * nz_at(&tot, qref) + hdr + self.cur.hdr_bits);
        }
        let xi = self.x[usize::from(PIC_I)];
        let xp = self.x[usize::from(PIC_P)];
        let xb = self.x[usize::from(PIC_B)];
        let np = f64::from(self.left[usize::from(PIC_P)]);
        let nb = f64::from(self.left[usize::from(PIC_B)]);
        let mut tt = if ctx.pic_type == PIC_I {
            self.r / (1.0 + np * xp / (xi * kp) + nb * xb / (xi * kb))
        } else if ctx.pic_type == PIC_P {
            self.r / (max(np, 1.0) + nb * kp * xb / (kb * xp))
        } else {
            self.r / (max(nb, 1.0) + np * kb * xp / (kp * xb))
        };
        // A P picture that is mostly intra (scene cut) needs an I picture's share, out of the
        // buffer.
        if ctx.pic_type == PIC_P && u64::from(intra) * 2 > u64::from(self.nmb) {
            let ti = min(
                0.4 * room,
                rate * f64::from(ctx.gop) * t / (1.0 + np * xp / (xi * kp) + nb * xb / (xi * kb)),
            );
            if ti > tt {
                self.r += ti - tt;
                tt = ti;
            }
        }
        // floors in terms of what is delivered while this picture is shown
        let shown = t * ctx.frames;
        tt = max(tt, rate * shown / 8.0);
        tt = max(tt, rate * shown - self.cur.e_before);
        tt = min(tt, 0.85 * room);
        self.cur.target = tt;
        self.cur.hard = room - 64.0;
        let mi = self.mdl[usize::from(PIC_I)];
        let ifloor = if mi.hdr >= 0.0 { mi.hdr } else { 90.0 * nmb };
        let cap = self.cur.cap;
        let reserve = if ctx.pic_type == PIC_I {
            0.05 * cap
        } else {
            min(0.6 * cap, max(0.3 * cap, 1.1 * ifloor + 0.05 * cap))
        };
        self.cur.limit = min(self.cur.hard, max(1.5 * tt, room - reserve));
        // ladder state from the last picture of this type: start where it ended
        let ok = self.choose_obs(ctx.pic_type, tt - self.cur.hdr_bits, rows, rowq, obs);
        if !ok && self.last_rung[ty] >= 32 {
            // the all-skipped picture is only ever reached by a pass that failed
            self.cur.rung = self.last_rung[ty].min(36);
        }
        self.keep()
    }

    /// Row quantizers for a slice budget of `target` bits (the C++ `Batch::choose`).
    /// Returns false when even code 31 is predicted not to fit. Sets `cur.code`, `cur.frac`,
    /// `cur.nzpred`, with the model `mdl[pic_type]` as it is now.
    pub fn choose(&mut self, pic_type: u8, target: f64, rows: &[RowStat], rowq: &mut [u8]) -> bool {
        self.choose_obs(pic_type, target, rows, rowq, &mut ())
    }

    /// [`RateControl::choose`], observed.
    pub fn choose_obs<O: Observer + ?Sized>(
        &mut self,
        pic_type: u8,
        target: f64,
        rows: &[RowStat],
        rowq: &mut [u8],
        obs: &mut O,
    ) -> bool {
        let ok = self.choose_inner(pic_type, target, rows, rowq);
        let m = self.mdl[usize::from(pic_type)];
        obs.choose(&ChooseEvent {
            pic_type,
            target,
            theta: m.theta,
            hdr: m.hdr,
            ok,
            code: self.cur.code,
            frac: self.cur.frac,
            nzpred: self.cur.nzpred,
            rowq,
        });
        ok
    }

    fn choose_inner(
        &mut self,
        pic_type: u8,
        target: f64,
        rows: &[RowStat],
        rowq: &mut [u8],
    ) -> bool {
        let m = self.mdl[usize::from(pic_type)];
        let hdr = model_hdr(&m, self.nmb, pic_type);
        let tot = total(rows);
        let mut c1: u8 = 0;
        let mut nz1 = 0.0;
        for c in 1..=31u8 {
            nz1 = nz_at(&tot, qscale(c));
            if m.theta * nz1 + hdr <= target {
                c1 = c;
                break;
            }
        }
        if c1 == 0 {
            rowq.fill(31);
            self.cur.code = 31;
            self.cur.frac = 0.0;
            self.cur.nzpred = nz1;
            return false;
        }
        let mut frac = 0.0;
        if c1 > 1 {
            let p1 = m.theta * nz1 + hdr;
            let p0 = m.theta * nz_at(&tot, qscale(c1 - 1)) + hdr;
            if p0 > p1 {
                frac = clamp((target - p1) / (p0 - p1), 0.0, 1.0);
            }
        }
        let mut nz = 0.0;
        for (y, (q, row)) in rowq.iter_mut().zip(rows).enumerate() {
            let y = y as f64;
            let fine = ((y + 1.0) * frac).floor() > (y * frac).floor();
            *q = if fine { c1 - 1 } else { c1 };
            nz += nz_at(row, qscale(*q));
        }
        self.cur.code = c1;
        self.cur.frac = frac;
        self.cur.nzpred = nz;
        true
    }

    /// Judge a pass by its measured size (the C++ `Batch::retry`, per session). May
    /// rewrite `rowq`, and `ctx.pic_type` / `ctx.key` when an I picture is replaced by a P
    /// picture.
    ///
    /// A session with a fixed quantizer keeps it unless the picture does not fit: the buffer
    /// (`bits > limit`, the limit being the room the buffer has), the output buffer, or the
    /// macroblock size rule. Then every row (for the rule: the rows named) takes the next code
    /// that doubles its quantiser_scale, and from code 31 on the picture goes up the ladder like
    /// any other. Nothing is ever cut: a picture that cannot fit ends as an all-skipped picture.
    ///
    /// The macroblock size rule (H.262 8.2, Table 8-6, p.110: at most 4608 bits per 4:2:0
    /// macroblock, at most two macroblocks of a row above that) is enforced here: a pass whose
    /// [`PicStat::big_rows`] names a row is never accepted. Each such row gets a floor of the
    /// next quantizer code that doubles its quantiser_scale ([`coarser`]), kept for the rest of
    /// the picture whatever the model chooses afterwards, and the picture is quantized again;
    /// a row already at code 31 sends the picture up the ladder, whose rungs keep at most 12
    /// coefficients per block (at most 72 x 24 bits per macroblock) and so cannot break the rule.
    ///
    /// The ladder's last step gives the picture up: the all-skipped picture, and for an I
    /// picture its replacement by a P picture. It is taken only for a picture that does not
    /// fit the buffer (`cur.hard`: the room it has, less the 64 bits kept free) or the output
    /// buffer. Up to rung 36 the picture is judged by `cur.limit`, which for a P or B picture
    /// holds room back for the next I picture and can lie below the size of any picture (after
    /// the rate was lowered into a full buffer: 1.5 times the least target); a pass on rung 36
    /// that is over `limit` and fits stands. A picture accepted at the end of the ladder that
    /// does not fit the buffer is a violation, which [`RateControl::finish_picture`] counts,
    /// as it counts every picture: nothing is counted here.
    ///
    /// A correction that ends with the same code and nearly the same fraction
    /// (`|frac - frac0| < 0.03`) is not worth a pass: the pass stands, and so do its row codes
    /// and `code` / `frac` / `nzpred`, which describe the bits the picture has
    /// ([`RateControl::finish_picture`] reads them). (The C++ accepted the pass but left the
    /// values of the correction it had just computed and not used.)
    pub fn after_pass(
        &mut self,
        ctx: &mut PicCtx,
        rows: &[RowStat],
        pic: PicStat,
        rowq: &mut [u8],
    ) -> Pass {
        self.after_pass_obs(ctx, rows, pic, rowq, &mut ())
    }

    /// [`RateControl::after_pass`], observed.
    pub fn after_pass_obs<O: Observer + ?Sized>(
        &mut self,
        ctx: &mut PicCtx,
        rows: &[RowStat],
        pic: PicStat,
        rowq: &mut [u8],
        obs: &mut O,
    ) -> Pass {
        let ty = usize::from(ctx.pic_type);
        let bits = 8.0 * f64::from(pic.bytes);
        let tex = f64::from(pic.tex_bits);
        // uint32_t + int stays uint32_t in the C++.
        let over_cap = over_cap(pic.bytes, ctx.cap_bytes);
        let tgt = self.cur.target - self.cur.hdr_bits;
        let limit = self.cur.limit - self.cur.hdr_bits;
        // The picture does not fit; or it has a row that H.262 Table 8-6 forbids.
        let must_size = bits > limit || over_cap;
        let big = pic.any_big_row();
        let must = must_size || big;
        // It fits the buffer (with the 64 bits kept free) and the output buffer, whatever
        // `limit` says: `limit` is at most this, and below it by what the heuristics hold
        // back for the next I picture.
        let fits = !(bits > self.cur.hard - self.cur.hdr_bits || over_cap || big);
        let want = !must
            && self.cbr
            && self.cur.tries == 0
            && self.cur.rung == 0
            && (bits > 1.3 * tgt
                || (bits < 0.7 * tgt
                    && !(self.cur.code == 1 && self.cur.frac >= 1.0)
                    && self.cur.code > 1));
        let m = self.mdl[ty];
        obs.pass(&PassEvent {
            pic_type: ctx.pic_type,
            have_ref: ctx.have_ref,
            tries: self.cur.tries,
            rung: self.cur.rung,
            bytes: pic.bytes,
            tex_bits: pic.tex_bits,
            over_cap,
            big_rows: pic.big_rows,
            tgt,
            limit,
            must,
            want,
            code: self.cur.code,
            frac: self.cur.frac,
            nzpred: self.cur.nzpred,
            theta: m.theta,
            hdr: m.hdr,
        });
        if !must && !want {
            return Pass::Accept;
        }
        // Rows that broke the macroblock size rule: coarser from now on. `stuck`: one of them
        // is at the end of the quantizer scale already.
        let mut stuck = false;
        if big {
            self.stats.mbfix += 1;
            for (r, (q, floor)) in rowq.iter().zip(self.row_floor.iter_mut()).enumerate() {
                if pic.big_row(r) {
                    stuck |= *q >= 31;
                    *floor = coarser(*q);
                }
            }
        }
        // correct the model with what this pass measured, then choose again
        let saved = self.mdl[ty];
        if self.cur.rung == 0 && tex > 0.0 {
            self.mdl[ty].hdr = bits - tex;
            if self.cur.nzpred > f64::from(self.nmb) * 2.0 {
                self.mdl[ty].theta = clamp(tex / self.cur.nzpred, 2.0, 16.0);
            }
        }
        let mut redo = false;
        if self.cur.rung == 0 {
            let code0 = self.cur.code;
            let frac0 = self.cur.frac;
            if !self.cbr {
                // Fixed quantizer: the picture does not fit, so every row takes the next code
                // that doubles its quantiser_scale; from code 31 on, the ladder.
                if must_size {
                    if rowq.iter().all(|q| *q >= 31) {
                        self.cur.code = 31;
                        self.cur.rung = 32;
                    } else {
                        for q in rowq.iter_mut() {
                            *q = coarser(*q);
                        }
                        self.cur.code = rowq.iter().copied().fold(0, u8::max);
                    }
                }
            } else if must_size || want {
                let t2 = if must_size {
                    min(tgt, 0.9 * limit)
                } else {
                    tgt
                };
                // what the pass was coded with, in case the correction is not worth making
                let nzpred0 = self.cur.nzpred;
                let n = rowq.len().min(self.rowq_pass.len());
                self.rowq_pass[..n].copy_from_slice(&rowq[..n]);
                let ok = self.choose_obs(ctx.pic_type, t2, rows, rowq, obs);
                let coarser = self.cur.code > code0
                    || (self.cur.code == code0 && self.cur.frac < frac0 - 1e-9);
                if !must && self.cur.code == code0 && (self.cur.frac - frac0).abs() < 0.03 {
                    self.mdl[ty] = saved;
                    rowq[..n].copy_from_slice(&self.rowq_pass[..n]);
                    self.cur.frac = frac0;
                    self.cur.nzpred = nzpred0;
                    return Pass::Accept;
                }
                let c2 = 31.min(code0 + 2);
                if must_size && ok && coarser && self.cur.tries >= 2 && self.cur.code < c2 {
                    // the model keeps under-correcting: take a larger step
                    rowq.fill(c2);
                    self.cur.code = c2;
                    self.cur.frac = 0.0;
                }
                if must_size && (!ok || !coarser) {
                    // the quantizer cannot be raised (enough): enter the ladder
                    rowq.fill(31);
                    self.cur.code = 31;
                    self.cur.frac = 0.0;
                    // 31: plain code 31 everywhere first
                    self.cur.rung = if code0 == 31 && frac0 == 0.0 { 32 } else { 31 };
                }
            }
            if stuck && self.cur.rung == 0 {
                // a row at code 31 still has macroblocks above the limit: only fewer
                // coefficients help
                rowq.fill(31);
                self.cur.code = 31;
                self.cur.frac = 0.0;
                self.cur.rung = 32;
            }
            if self.cur.rung == 0 {
                // the floors of this picture hold whatever was chosen
                for (q, floor) in rowq.iter_mut().zip(&self.row_floor) {
                    *q = (*q).max(*floor);
                }
            }
            redo = true;
        } else if must && (self.cur.rung < 36 || !fits) {
            // larger steps when far over; the all-skipped picture only directly after rung 36
            let ratio = bits / max(limit, 1.0);
            let step = if ratio > 2.5 {
                3
            } else if ratio > 1.5 {
                2
            } else {
                1
            };
            self.cur.rung = ladder_next(self.cur.rung, step);
            redo = true;
        }
        self.mdl[ty] = saved;
        if !redo {
            return Pass::Accept;
        }
        let mut all_skipped = false;
        let mut i_becomes_p = false;
        if self.cur.rung >= RUNG_SKIP {
            // last resort: an all-skipped P or B picture. An I picture is replaced by a P
            // picture (not possible for the first picture of a stream, which keeps rung 36).
            if ctx.pic_type == PIC_I && !ctx.have_ref {
                self.cur.rung = 36;
                return Pass::Accept;
            }
            if ctx.pic_type == PIC_I {
                ctx.pic_type = PIC_P;
                ctx.key = false;
                self.stats.isub += 1;
                i_becomes_p = true;
            }
            if self.cur.rung > RUNG_SKIP {
                self.cur.rung = RUNG_SKIP;
                return Pass::Accept;
            }
            all_skipped = true;
        }
        self.cur.tries += 1;
        self.stats.retries += 1;
        Pass::Again {
            keep: self.keep(),
            all_skipped,
            i_becomes_p,
        }
    }

    /// The picture is final: `au_bits` is the size of the whole access unit (headers and the
    /// slices as written, `8 * len`), `pic` the slice size the kernels measured, `rowq` the row
    /// quantizers as they stand. Updates the buffer, the models, the GOP budget and the ladder
    /// memory (the C++ `Batch::collect`). `ctx.pic_type` is the type as coded.
    ///
    /// `stats.violations` counts the picture exactly when it does not fit the buffer: when it
    /// and what was queued before it cannot leave the mux within D ([`Vbv::add`], in whole
    /// numbers: an excess of any size counts, a picture that fits never does, and no picture
    /// counts twice). The same holds for a picture made on the host
    /// ([`RateControl::repeat_add`]).
    #[allow(
        clippy::cast_possible_truncation,
        reason = "the access unit reports avg_q as float"
    )]
    pub fn finish_picture(
        &mut self,
        ctx: &PicCtx,
        pic: PicStat,
        au_bits: u64,
        rowq: &[u8],
    ) -> PicResult {
        self.finish_picture_obs(ctx, pic, au_bits, rowq, &mut ())
    }

    /// [`RateControl::finish_picture`], observed.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        reason = "the access unit reports avg_q as float; a picture's bits are far below 2^53"
    )]
    pub fn finish_picture_obs<O: Observer + ?Sized>(
        &mut self,
        ctx: &PicCtx,
        pic: PicStat,
        au_bits: u64,
        rowq: &[u8],
        obs: &mut O,
    ) -> PicResult {
        let ty = usize::from(ctx.pic_type);
        let bits = au_bits as f64;
        let mut qs = 0.0;
        for &q in rowq {
            qs += qscale(q);
        }
        qs /= rowq.len() as f64;
        let rung = self.cur.rung;
        if rung >= 32 {
            qs = 112.0 * f64::from(1 + i32::from(rung) - 31);
        }
        self.last_qs = qs;
        let mut res = PicResult {
            avg_q: f64::from(qs as f32),
            queue_bits: 0.0,
            cap_bits: 0.0,
            room_bits: 0.0,
            rung: if rung >= 32 { rung } else { 0 },
            tries: self.cur.tries,
        };
        let cap = self.cur.cap;
        // one picture, one decision, on the model's whole numbers
        if !self.vbv.add(au_bits) {
            self.stats.violations += 1;
        }
        obs.vbv(VbvEvent::Add { bits: au_bits }, &self.vbv);
        res.queue_bits = approx::queue_bits(&self.vbv);
        res.cap_bits = cap;
        res.room_bits = cap - res.queue_bits;
        self.stats.room_min = min(self.stats.room_min, res.room_bits);
        if rung >= 32 {
            self.stats.rung_pics += 1;
        }
        if rung >= RUNG_SKIP {
            self.stats.skip_pics += 1;
        }
        if self.cbr {
            // model and complexity updates
            let sl = 8.0 * f64::from(pic.bytes);
            let tex = f64::from(pic.tex_bits);
            let m = &mut self.mdl[ty];
            if rung < 32 && self.cur.nzpred > f64::from(self.nmb) * 2.0 && tex > 0.0 {
                let th = clamp(tex / self.cur.nzpred, 2.0, 16.0);
                m.theta = if m.hdr < 0.0 {
                    th
                } else {
                    0.5 * m.theta + 0.5 * th
                };
                m.hdr = if m.hdr < 0.0 {
                    sl - tex
                } else {
                    0.5 * m.hdr + 0.5 * (sl - tex)
                };
            } else if rung < 32 && tex >= 0.0 {
                m.hdr = if m.hdr < 0.0 {
                    sl - tex
                } else {
                    0.5 * m.hdr + 0.5 * (sl - tex)
                };
            }
            self.x[ty] = bits * qs;
            self.r -= bits;
            if self.left[ty] > 0 {
                self.left[ty] -= 1;
            }
            self.floor_hist[ty] = rowq.iter().copied().fold(31, u8::min);
            // next picture of this type starts on the same rung, or one easier if this one had
            // room to spare
            self.last_rung[ty] = if rung >= 32 { rung } else { 0 };
            if rung >= 32 && sl < 0.6 * (self.cur.limit - self.cur.hdr_bits) {
                self.last_rung[ty] = if rung > 32 { rung - 1 } else { 0 };
            }
        }
        res
    }

    /// A repeated picture made on the host, of `bits` bits at time `dec_units` (display units
    /// on the decoding clock, as for [`RateControl::begin_picture`]), in the position of a
    /// picture of type `position_type` (the C++ `Batch::host_repeat`). Touches the
    /// buffer, `e_before`, `cap`, the GOP budget and the counters; not the models, `last_qs`,
    /// the working `rung` / `tries` or the ladder memory. The two halves are
    /// [`RateControl::repeat_advance`] and [`RateControl::repeat_add`].
    pub fn repeat_picture(&mut self, dec_units: u64, bits: u64, position_type: u8) -> PicResult {
        self.repeat_advance(dec_units, &mut ());
        self.repeat_add(bits, position_type, &mut ())
    }

    /// First half of [`RateControl::repeat_picture`]: the buffer advances to the picture's time
    /// (before the picture is made, as in the C++).
    pub fn repeat_advance<O: Observer + ?Sized>(&mut self, dec_units: u64, obs: &mut O) {
        let e_before = self.vbv.advance(self.vbv.ticks(dec_units));
        self.cur.e_before = approx::bits(&self.vbv, e_before);
        obs.vbv(VbvEvent::Advance { to: dec_units }, &self.vbv);
        self.cur.cap = approx::cap_bits(&self.vbv);
    }

    /// Second half of [`RateControl::repeat_picture`]: the picture of `bits` bits enters the
    /// buffer.
    #[allow(
        clippy::cast_precision_loss,
        reason = "a picture's bits are far below 2^53"
    )]
    pub fn repeat_add<O: Observer + ?Sized>(
        &mut self,
        au_bits: u64,
        position_type: u8,
        obs: &mut O,
    ) -> PicResult {
        let bits = au_bits as f64;
        let mut res = PicResult {
            avg_q: 0.0,
            queue_bits: 0.0,
            cap_bits: 0.0,
            room_bits: 0.0,
            rung: RUNG_SKIP,
            tries: 0,
        };
        let cap = self.cur.cap;
        if !self.vbv.add(au_bits) {
            self.stats.violations += 1;
        }
        obs.vbv(VbvEvent::Add { bits: au_bits }, &self.vbv);
        res.queue_bits = approx::queue_bits(&self.vbv);
        res.cap_bits = cap;
        res.room_bits = cap - res.queue_bits;
        self.stats.room_min = min(self.stats.room_min, res.room_bits);
        if self.cbr {
            self.r -= bits;
            let ty = usize::from(position_type);
            if self.left[ty] > 0 {
                self.left[ty] -= 1;
            }
        }
        res
    }
}
