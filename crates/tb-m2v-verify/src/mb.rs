//! The rules of the slice, macroblock and block layers. The syntax (6.2.4 to 6.2.6) and the
//! decoding of 7.2 and 7.6.3 are read by `tb_m2v_parse::slice`; this module is the
//! verifier's visitor of it: it turns the parser's problems into findings, keeps the counts of
//! what the macroblocks used, and judges what the syntax alone does not decide (where slices
//! start, references outside the picture, the level's vector range, saturation, the bits of a
//! macroblock). No samples are reconstructed.

use crate::report::{Position, Sink};
use crate::rules::Rule;
use tb_m2v_parse::slice::{
    At, Macroblock, MotionType as Mode, Problem, Skipped, SliceExtension, SliceParams, Visitor,
};
use tb_m2v_parse::{Tables, parse_slice};

pub(crate) use tb_m2v_parse::{B, FRAME, I, P};

/// What the slice decoder needs to know about the picture.
#[derive(Debug, Clone)]
pub(crate) struct PicParams {
    /// What the syntax needs.
    pub(crate) syn: SliceParams,
    pub(crate) tff: bool,
    /// Weights in scan order: intra luma, non-intra luma, intra chroma, non-intra chroma.
    pub(crate) wq: [[u16; 64]; 4],
    /// A P field picture that is the second field of a frame whose first field is an I field.
    pub(crate) second_field_after_i: bool,
    /// Vertical vector range of the level, in half samples, if the level is known.
    pub(crate) level_vrange: Option<(i32, i32)>,
    /// Macroblock bit limit of Table 8-6.
    pub(crate) mb_bit_limit: u32,
}

/// Counters of what the macroblock layer used.
#[derive(Debug, Clone, Default)]
pub(crate) struct MbStats {
    pub(crate) coded: u64,
    pub(crate) intra: u64,
    pub(crate) skipped_p: u64,
    pub(crate) skipped_b: u64,
    pub(crate) forward: u64,
    pub(crate) backward: u64,
    pub(crate) bidirectional: u64,
    pub(crate) no_mc: u64,
    pub(crate) field_pred_in_frame: u64,
    pub(crate) mc16x8: u64,
    pub(crate) dual_prime: u64,
    pub(crate) field_dct: u64,
    pub(crate) mb_quant: u64,
    pub(crate) conceal: u64,
    pub(crate) escapes: u64,
    pub(crate) coefficients: u64,
    pub(crate) blocks: u64,
    pub(crate) pattern: u64,
    pub(crate) mb_escape: u64,
    pub(crate) max_mb_bits: u32,
    pub(crate) big_mbs: u64,
    pub(crate) nonzero_residual: u64,
    pub(crate) max_abs_level: u32,
    pub(crate) max_vec_h: i32,
    pub(crate) max_vec_v: i32,
    pub(crate) full_dc_range: u64,
}

/// Decoding state of one picture across its slices.
#[derive(Debug, Clone, Default)]
pub(crate) struct PicState {
    /// The next macroblock address not yet covered by a slice.
    pub(crate) next_mb: u32,
    pub(crate) slices: u32,
    pub(crate) stats: MbStats,
    /// Macroblocks (coded or skipped) predicted from the forward reference.
    pub(crate) forward_pred_mbs: u64,
    pub(crate) non_intra_mbs: u64,
    big_row: u32,
    big_in_row: u32,
    slice_picture_id: Option<(bool, u8)>,
    /// The previous slice was not decoded to its end.
    resync: bool,
}

/// The verifier's visitor of one slice.
struct Judge<'a> {
    pp: &'a PicParams,
    st: &'a mut PicState,
    sink: &'a mut Sink,
    base: Position,
    ref_w: i32,
    ref_h: i32,
}

/// Decodes one slice. `payload` is the bytes after the slice start code up to the next start
/// code; `base` gives the byte offset of the payload and the picture and slice numbers.
pub(crate) fn decode_slice(
    t: &Tables,
    pp: &PicParams,
    st: &mut PicState,
    sink: &mut Sink,
    base: Position,
    vertical_position: u32,
    payload: &[u8],
) {
    let ref_w = (pp.syn.mb_w * 16) as i32;
    let ref_h = (pp.syn.mb_h * 16) as i32;
    st.slices += 1;
    let mut j = Judge {
        pp,
        st,
        sink,
        base,
        ref_w,
        ref_h,
    };
    if parse_slice(t, &pp.syn, &mut j, vertical_position, payload).is_err() {
        // the rest of the slice is unknown: assume it reached the end of its row, and do not
        // judge where the next slice starts
        let mb_h = pp.syn.mb_h;
        let row = vertical_position
            .saturating_sub(1)
            .min(mb_h.saturating_sub(1));
        let row_end = (row + 1) * pp.syn.mb_w;
        if st.next_mb < row_end && vertical_position >= 1 && vertical_position <= mb_h {
            st.next_mb = row_end;
        }
        st.resync = true;
    }
}

#[inline]
fn div2_trunc(v: i32) -> i32 {
    v / 2
}

/// The "//" of H.262 4.1: division with rounding to the nearest integer, halves away from
/// zero.
#[inline]
fn div2_round(v: i32) -> i32 {
    if v >= 0 {
        (v + 1) >> 1
    } else {
        -((-v + 1) >> 1)
    }
}

/// The rule and the message of a problem the parser found.
fn finding(p: Problem) -> (Rule, Box<dyn FnOnce() -> String>) {
    match p {
        Problem::Truncated => (
            Rule::SliceTruncated,
            Box::new(|| {
                "the slice data end inside a macroblock (cut short, or non-zero bits after the last macroblock)".to_string()
            }),
        ),
        Problem::SliceVpos {
            vertical_position,
            row,
            mb_h,
        } => (
            Rule::SliceVpos,
            Box::new(move || {
                format!(
                    "slice_vertical_position {vertical_position} addresses row {row} of a picture with {mb_h} macroblock rows"
                )
            }),
        ),
        Problem::SliceQscaleZero => (
            Rule::SliceQscaleZero,
            Box::new(|| "quantiser_scale_code of the slice is 0 (forbidden)".to_string()),
        ),
        Problem::SliceExtraInfo { bytes } => (
            Rule::SliceExtraInfo,
            Box::new(move || {
                format!(
                    "the slice carries {bytes} bytes of extra_information_slice (extra_bit_slice '1')"
                )
            }),
        ),
        Problem::SliceEmpty => (
            Rule::SliceEmpty,
            Box::new(|| "the slice contains no macroblock".to_string()),
        ),
        Problem::EndlessEscape => (
            Rule::MbAddrVlc,
            Box::new(|| "endless macroblock_escape".to_string()),
        ),
        Problem::MbStuffing => (
            Rule::MbStuffing,
            Box::new(|| "macroblock_stuffing ('0000 0001 111') of ISO/IEC 11172-2".to_string()),
        ),
        Problem::MbAddrVlc { peek } => (
            Rule::MbAddrVlc,
            Box::new(move || {
                format!("no macroblock_address_increment code starts with {peek:011b}")
            }),
        ),
        Problem::SliceRowOverrun {
            address,
            row,
            row_end,
        } => (
            Rule::SliceRowOverrun,
            Box::new(move || {
                format!(
                    "macroblock_address {} is beyond the end of row {} (last address {})",
                    address,
                    row + 1,
                    row_end
                )
            }),
        ),
        Problem::MbTypeVlc { peek } => (
            Rule::MbTypeVlc,
            Box::new(move || {
                format!("no macroblock_type code of this picture type starts with {peek:06b}")
            }),
        ),
        Problem::MbMotionType { frame } => (
            Rule::MbMotionType,
            Box::new(move || {
                if frame {
                    "frame_motion_type '00' is reserved".to_string()
                } else {
                    "field_motion_type '00' is reserved".to_string()
                }
            }),
        ),
        Problem::MbQscaleZero => (
            Rule::MbQscaleZero,
            Box::new(|| "quantiser_scale_code of the macroblock is 0 (forbidden)".to_string()),
        ),
        Problem::MbDualPrime => (
            Rule::MbDualPrime,
            Box::new(|| {
                "dual-prime prediction outside a forward-predicted P-picture macroblock".to_string()
            }),
        ),
        Problem::MvCodeVlc { peek } => (
            Rule::MvCodeVlc,
            Box::new(move || format!("no motion_code starts with {peek:011b}")),
        ),
        Problem::MvFcodeUnusable { s, t, f_code } => (
            Rule::MvFcodeUnusable,
            Box::new(move || format!("a motion vector is coded with f_code[{s}][{t}] = {f_code}")),
        ),
        Problem::MvDeltaRange {
            delta,
            low,
            high,
            f_code,
        } => (
            Rule::MvDeltaRange,
            Box::new(move || {
                format!("motion vector delta {delta} is outside [{low}:{high}] of f_code {f_code}")
            }),
        ),
        Problem::MvFieldHalfRange {
            v,
            p,
            low,
            high,
            f_code,
        } => (
            Rule::MvFieldHalfRange,
            Box::new(move || {
                format!(
                    "vertical field vector {v} in a frame picture makes the predictor {p}, outside [{low}:{high}] of f_code {f_code}"
                )
            }),
        ),
        Problem::MbConcealMarker => (
            Rule::MbConcealMarker,
            Box::new(|| "marker_bit after the concealment motion vector is '0'".to_string()),
        ),
        Problem::MbCbpVlc { peek } => (
            Rule::MbCbpVlc,
            Box::new(move || format!("no coded_block_pattern code starts with {peek:09b}")),
        ),
        Problem::MbCbpZero => (
            Rule::MbCbpZero,
            Box::new(|| {
                "coded_block_pattern is 0 with 4:2:0 (the code '0000 0000 1' shall not be used)"
                    .to_string()
            }),
        ),
        Problem::BlkDcSizeVlc => (
            Rule::BlkCoefVlc,
            Box::new(|| "no dct_dc_size code".to_string()),
        ),
        Problem::BlkCoefVlc { block, n, peek } => (
            Rule::BlkCoefVlc,
            Box::new(move || {
                format!(
                    "no DCT coefficient code starts with {peek:016b} (block {block}, coefficient index {n})"
                )
            }),
        ),
        Problem::BlkEscZero { block } => (
            Rule::BlkEscZero,
            Box::new(move || {
                format!("escape with signed_level '0000 0000 0000' (forbidden), block {block}")
            }),
        ),
        Problem::BlkEscReserved { block } => (
            Rule::BlkEscReserved,
            Box::new(move || {
                format!("escape with signed_level '1000 0000 0000' (reserved), block {block}")
            }),
        ),
        Problem::BlkEscRedundant { block, run, level } => (
            Rule::BlkEscRedundant,
            Box::new(move || {
                format!(
                    "escape for run {run}, level {level}, which has a code in the table, block {block}"
                )
            }),
        ),
        Problem::BlkOverrun { block, run, n } => (
            Rule::BlkOverrun,
            Box::new(move || {
                format!(
                    "block {block}: a run of {run} carries the coefficient index to {n}, past 63"
                )
            }),
        ),
        Problem::SliceIntraFlag => (
            Rule::SliceIntraFlag,
            Box::new(|| "intra_slice is '1' but the slice has non-intra macroblocks".to_string()),
        ),
        Problem::StuffNonZero => (
            Rule::StuffNonZero,
            Box::new(|| "non-zero bits after the 23 zero bits that end the slice".to_string()),
        ),
    }
}

impl Judge<'_> {
    fn pos(&self, at: At) -> Position {
        match at.bit {
            None => self.base,
            Some(bit) => Position {
                byte: self.base.byte + (bit >> 3) as u64,
                bit: (bit & 7) as u8,
                macroblock: at.mb,
                ..self.base
            },
        }
    }

    fn emit(&mut self, rule: Rule, at: At, message: impl FnOnce() -> String) {
        let p = self.pos(at);
        self.sink.emit(rule, p, message);
    }

    /// True if the prediction of a `w` x `h` luminance region at (x, y) with vector `v` (half
    /// samples) lies inside a reference of `rw` x `rh` luminance samples, for luminance and
    /// for the scaled chrominance vector of 7.6.3.7.
    #[allow(clippy::too_many_arguments)]
    fn inside(&self, x: u32, y: u32, w: i32, h: i32, v: [i32; 2], rw: i32, rh: i32) -> bool {
        #[inline]
        fn axis(p: i32, size: i32, v: i32, lim: i32) -> bool {
            let start = p + (v >> 1);
            let end = start + size + (v & 1);
            start >= 0 && end <= lim
        }
        let (x, y) = (x as i32, y as i32);
        if !(axis(x, w, v[0], rw) && axis(y, h, v[1], rh)) {
            return false;
        }
        let (sx, sy) = match self.pp.syn.chroma {
            1 => (1, 1),
            2 => (1, 0),
            _ => (0, 0),
        };
        let cvx = if sx == 1 { div2_trunc(v[0]) } else { v[0] };
        let cvy = if sy == 1 { div2_trunc(v[1]) } else { v[1] };
        axis(x >> sx, w >> sx, cvx, rw >> sx) && axis(y >> sy, h >> sy, cvy, rh >> sy)
    }
}

impl Visitor for Judge<'_> {
    fn problem(&mut self, p: Problem, at: At) {
        let (rule, message) = finding(p);
        self.emit(rule, at, message);
    }

    fn slice_extension(&mut self, ext: Option<SliceExtension>, at: At) {
        match ext {
            Some(e) => {
                let (enable, id) = (e.picture_id_enable, e.picture_id);
                if !enable && id != 0 {
                    self.emit(Rule::SlicePictureId, at, || {
                        format!("slice_picture_id is {id} with slice_picture_id_enable '0'")
                    });
                }
                match self.st.slice_picture_id {
                    None => self.st.slice_picture_id = Some((enable, id)),
                    Some(first) if first != (enable, id) => {
                        self.emit(Rule::SlicePictureId, at, || {
                            format!(
                                "slice_picture_id_enable/slice_picture_id {}/{} differ from the first slice's {}/{}",
                                u8::from(enable),
                                id,
                                u8::from(first.0),
                                first.1
                            )
                        });
                    }
                    Some(_) => {}
                }
            }
            None => {
                if let Some(first) = self.st.slice_picture_id
                    && first.0
                {
                    self.emit(Rule::SlicePictureId, at, || {
                        "slice_picture_id_enable is absent (0) here but '1' in the first slice"
                            .to_string()
                    });
                }
            }
        }
    }

    fn slice_begin(&mut self, row: u32) {
        if self.st.big_row != row || self.st.slices == 1 {
            self.st.big_row = row;
            self.st.big_in_row = 0;
        }
    }

    fn mb_escape(&mut self) {
        self.st.stats.mb_escape += 1;
    }

    fn first_macroblock(&mut self, addr: u32, row: u32, col: u32, at: At) {
        let next = self.st.next_mb;
        if std::mem::take(&mut self.st.resync) && addr < next {
            // continues the row of a slice that was not decoded to its end
        } else if addr < next {
            self.emit(Rule::SliceOrder, at, || {
                format!(
                    "the slice starts at macroblock {addr}, but slices already cover up to macroblock {}",
                    next - 1
                )
            });
        } else if addr > next {
            self.emit(Rule::SliceGap, at, || {
                format!(
                    "macroblocks {next} to {} are in no slice (the slice starts at row {}, column {})",
                    addr - 1,
                    row + 1,
                    col
                )
            });
        }
    }

    /// Macroblocks `from..to` are skipped.
    fn skipped(&mut self, sk: &Skipped, bit: usize) {
        let pp = self.pp;
        let (from, to) = (sk.from, sk.to);
        let n = u64::from(to - from);
        let at = |mb: u32| At {
            bit: Some(bit),
            mb: Some(mb),
        };
        match pp.syn.ptype {
            I => {
                self.emit(Rule::MbSkipI, at(from), || {
                    format!("{n} skipped macroblock(s) in an I-picture, from address {from}")
                });
            }
            P => {
                self.st.stats.skipped_p += n;
                self.st.forward_pred_mbs += n;
                self.st.non_intra_mbs += n;
                if pp.second_field_after_i {
                    self.emit(Rule::MbPFieldAfterI, at(from), || {
                        format!("{n} skipped macroblock(s) in a P field that follows the I field of its frame")
                    });
                }
            }
            _ => {
                self.st.stats.skipped_b += n;
                self.st.non_intra_mbs += n;
                if sk.prev_intra {
                    self.emit(Rule::MbSkipBAfterIntra, at(from), || {
                        format!("{n} skipped macroblock(s) in a B-picture right after an intra macroblock, from address {from}")
                    });
                } else {
                    if sk.prev_dirs.0 {
                        self.st.forward_pred_mbs += n;
                    }
                    for a in from..to {
                        let col = a % pp.syn.mb_w;
                        let row = a / pp.syn.mb_w;
                        for s in 0..2usize {
                            let used = if s == 0 {
                                sk.prev_dirs.0
                            } else {
                                sk.prev_dirs.1
                            };
                            if !used {
                                continue;
                            }
                            let v = sk.pmv[0][s];
                            // frame-based in a frame picture, field-based (same parity) in a
                            // field picture: a 16x16 region of the reference either way
                            let ok =
                                self.inside(col * 16, row * 16, 16, 16, v, self.ref_w, self.ref_h);
                            if !ok {
                                self.emit(Rule::MvOutside, at(a), || {
                                    format!(
                                        "skipped macroblock at column {col}, row {row}: the predictor vector ({}, {}) half samples points outside the coded picture",
                                        v[0], v[1]
                                    )
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    fn modes(&mut self, field_dct: bool, quant: bool, dual_prime: bool) {
        let s = &mut self.st.stats;
        s.field_dct += u64::from(field_dct);
        s.mb_quant += u64::from(quant);
        s.dual_prime += u64::from(dual_prime);
    }

    fn vector(&mut self, _r: usize, _s: usize, t: usize, v: i32, at: At) {
        let st = &mut self.st.stats;
        if t == 0 {
            st.max_vec_h = st.max_vec_h.max(v.abs());
        } else {
            st.max_vec_v = st.max_vec_v.max(v.abs());
            if let Some((lo, hi)) = self.pp.level_vrange
                && (v < lo || v > hi)
            {
                self.emit(Rule::MvLevelVertical, at, || {
                    format!("vertical vector component {v} half samples is outside the level's range [{lo}:{hi}]")
                });
            }
        }
    }

    fn conceal(&mut self) {
        self.st.stats.conceal += 1;
    }

    /// Checks every prediction of a non-intra macroblock against 7.6.3.8, and the level's
    /// vertical range for the dual-prime arithmetic.
    fn motion(&mut self, m: &Macroblock, at: At) {
        let pp = self.pp;
        let (addr, col, row, mode) = (m.addr, m.col, m.row, m.mode);
        let (vec, fsel, dmv) = (&m.vectors, &m.field_select, &m.dmv);
        let (x, y) = (col * 16, row * 16);
        let (rw, rh) = (self.ref_w, self.ref_h);
        let mut bad: Option<(&'static str, [i32; 2])> = None;
        for s in 0..2usize {
            if !(if s == 0 {
                m.motion_forward
            } else {
                m.motion_backward
            }) {
                continue;
            }
            match mode {
                Mode::Frame | Mode::Field => {
                    if !self.inside(x, y, 16, 16, vec[0][s], rw, rh) {
                        bad = Some((
                            if mode == Mode::Frame {
                                "frame"
                            } else {
                                "field"
                            },
                            vec[0][s],
                        ));
                    }
                }
                Mode::FieldInFrame => {
                    for v in vec.iter().map(|r| r[s]) {
                        if !self.inside(x, y / 2, 16, 8, v, rw, rh / 2) {
                            bad = Some(("field (in a frame picture)", v));
                        }
                    }
                }
                Mode::Mc16x8 => {
                    for (r, v) in vec.iter().map(|r| r[s]).enumerate() {
                        if !self.inside(x, y + 8 * r as u32, 16, 8, v, rw, rh) {
                            bad = Some(("16x8", v));
                        }
                    }
                }
                Mode::DualPrime => {
                    let v = vec[0][0];
                    let frame_pic = pp.syn.structure == FRAME;
                    // (m, e) for each field being predicted from the field of opposite parity
                    let cases: &[(i32, i32)] = if frame_pic {
                        // top field predicted from bottom: m[1][0], e = -1;
                        // bottom field predicted from top: m[0][1], e = +1
                        if pp.tff {
                            &[(1, -1), (3, 1)]
                        } else {
                            &[(3, -1), (1, 1)]
                        }
                    } else if pp.syn.structure == 1 {
                        &[(1, -1)]
                    } else {
                        &[(1, 1)]
                    };
                    let (ry, rhh, hh) = if frame_pic {
                        (y / 2, rh / 2, 8)
                    } else {
                        (y, rh, 16)
                    };
                    if !self.inside(x, ry, 16, hh, v, rw, rhh) {
                        bad = Some(("dual-prime same-parity", v));
                    }
                    for &(m, e) in cases {
                        let scaled = div2_round(v[1] * m);
                        let d = [div2_round(v[0] * m) + dmv[0], scaled + e + dmv[1]];
                        if !self.inside(x, ry, 16, hh, d, rw, rhh) {
                            bad = Some(("dual-prime derived", d));
                        }
                        if let Some((lo, hi)) = pp.level_vrange {
                            for val in [scaled, scaled + e, scaled + dmv[1], scaled + e + dmv[1]] {
                                if val < lo || val > hi {
                                    self.emit(Rule::MvLevelVertical, at, || {
                                        format!("dual-prime vertical value {val} half samples is outside the level's range [{lo}:{hi}]")
                                    });
                                }
                            }
                        }
                    }
                }
            }
            if pp.second_field_after_i && s == 0 {
                let cur_bottom = pp.syn.structure == 2;
                let same = match mode {
                    Mode::DualPrime => true,
                    Mode::Mc16x8 => fsel[0][0] == cur_bottom || fsel[1][0] == cur_bottom,
                    _ => fsel[0][0] == cur_bottom,
                };
                if same {
                    self.emit(Rule::MbPFieldAfterI, at, || {
                        "prediction from the same parity field (or dual prime) in a P field that follows the I field of its frame".to_string()
                    });
                }
            }
        }
        if let Some((kind, v)) = bad {
            let at = At {
                mb: Some(addr),
                ..at
            };
            self.emit(Rule::MvOutside, at, || {
                format!(
                    "{kind} prediction of the macroblock at column {col}, row {row} with vector ({}, {}) half samples refers to samples outside the coded picture ({}x{})",
                    v[0], v[1], rw, rh
                )
            });
        }
    }

    fn coded_pattern(&mut self) {
        self.st.stats.pattern += 1;
    }

    fn blocks_begin(&mut self, intra: bool) {
        if intra {
            self.st.stats.intra += 1;
        } else {
            self.st.non_intra_mbs += 1;
        }
    }

    fn block_begin(&mut self, _i: u32) {
        self.st.stats.blocks += 1;
    }

    fn intra_dc(&mut self, i: u32, _cc: usize, qfs0: i32, diff: i32, size: u32, at: At) {
        let max = (1i32 << (8 + i32::from(self.pp.syn.dc_prec))) - 1;
        if qfs0 < 0 || qfs0 > max {
            self.emit(Rule::BlkDcRange, at, || {
                format!(
                    "intra DC coefficient {qfs0} of block {i} (differential {diff}, dct_dc_size {size}) is outside 0 to {max}"
                )
            });
        }
        if qfs0 == 0 || qfs0 == max {
            self.st.stats.full_dc_range += 1;
        }
    }

    fn escape(&mut self) {
        self.st.stats.escapes += 1;
    }

    fn coefficient(&mut self, i: u32, n: u32, level: i32, intra: bool, qscale: i32, at: At) {
        let pp = self.pp;
        let cc = if i < 4 { 0usize } else { 1 + (i as usize & 1) };
        let chroma_matrix = cc != 0 && pp.syn.chroma != 1;
        let wq = &pp.wq[usize::from(!intra) + if chroma_matrix { 2 } else { 0 }];
        let w = i32::from(wq[n as usize]);
        let f = if intra {
            (2 * level * w * qscale) / 32
        } else {
            ((2 * level + level.signum()) * w * qscale) / 32
        };
        if !(-2048..=2047).contains(&f) {
            self.emit(Rule::BlkSaturation, at, || {
                format!(
                    "block {i}, coefficient index {n}: level {level} with weight {w} and quantiser_scale {qscale} reconstructs to {f}, saturated"
                )
            });
        }
        let a = level.unsigned_abs();
        if a > self.st.stats.max_abs_level {
            self.st.stats.max_abs_level = a;
        }
    }

    fn block_end(&mut self, _i: u32, coefs: u64) {
        self.st.stats.coefficients += coefs;
        if coefs > 0 {
            self.st.stats.nonzero_residual += 1;
        }
    }

    fn macroblock_end(&mut self, m: &Macroblock, mb_start: usize, at: At) {
        let pp = self.pp;
        let s = &mut self.st.stats;
        s.coded += 1;
        if !m.intra {
            match (m.motion_forward, m.motion_backward) {
                (true, true) => s.bidirectional += 1,
                (true, false) => s.forward += 1,
                (false, true) => s.backward += 1,
                (false, false) => s.no_mc += 1,
            }
            match m.mode {
                Mode::FieldInFrame => s.field_pred_in_frame += 1,
                Mode::Mc16x8 => s.mc16x8 += 1,
                _ => {}
            }
            if m.motion_forward || pp.syn.ptype == P {
                self.st.forward_pred_mbs += 1;
            }
        }
        let bit = at.bit.unwrap_or(mb_start);
        let bits = (bit - mb_start) as u32;
        if bits > self.st.stats.max_mb_bits {
            self.st.stats.max_mb_bits = bits;
        }
        if bits > pp.mb_bit_limit {
            self.st.stats.big_mbs += 1;
            self.st.big_in_row += 1;
            if self.st.big_in_row > 2 {
                let n = self.st.big_in_row;
                let limit = pp.mb_bit_limit;
                let row = m.row;
                let start = At {
                    bit: Some(mb_start),
                    mb: at.mb,
                };
                self.emit(Rule::MbBits, start, || {
                    format!(
                        "macroblock of {bits} bits; it is number {n} above {limit} bits in row {} (two are allowed)",
                        row + 1
                    )
                });
            }
        }
        if pp.second_field_after_i && !m.intra && !m.motion_forward {
            self.emit(Rule::MbPFieldAfterI, at, || {
                "no-MC macroblock in a P field that follows the I field of its frame (it would predict from the same parity field of the previous frame)".to_string()
            });
        }
        if m.addr + 1 > self.st.next_mb {
            self.st.next_mb = m.addr + 1;
        }
    }
}
