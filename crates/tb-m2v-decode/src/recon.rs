//! Reconstruction of one slice: the visitor of `tb_m2v_parse::slice` that turns what the
//! parser reads into samples. Inverse quantization with saturation and mismatch control
//! (7.4), the IDCT (7.5, Annex A), predictions for every mode of 7.6 (frame and field
//! prediction in frame pictures, field and 16x8 prediction in field pictures, dual prime in
//! both, prediction from the first field of the same frame), the skipped macroblocks of 7.6.6,
//! the combination of predictions (7.6.7) and the addition of the coefficient data with the
//! clipping of 7.6.8.

use crate::Planes;
use crate::idct::idct;
use crate::mc::{Dst, Src, predict};
use tb_m2v_parse::slice::{At, Macroblock, MotionType, Problem, Skipped, Visitor};
use tb_m2v_parse::{B, FRAME, P};

/// What reconstruction needs to know about the picture.
pub(crate) struct PicCtx<'a> {
    pub(crate) ptype: u8,
    pub(crate) structure: u8,
    pub(crate) tff: bool,
    pub(crate) chroma: u8,
    pub(crate) mb_w: u32,
    pub(crate) intra_dc_mult: i32,
    /// Raster position of scan index n.
    pub(crate) scan: &'a [u8; 64],
    /// Weights in raster order: intra luma, non-intra luma, intra chroma, non-intra chroma.
    pub(crate) wq: &'a [[u8; 64]; 4],
    /// Forward reference frame (for P: the most recent reference frame).
    pub(crate) fwd: Option<&'a Planes>,
    /// Backward reference frame (B only).
    pub(crate) bwd: Option<&'a Planes>,
    /// The first field of this frame, when this is the second field of a reference frame:
    /// the opposite-parity reference of P field pictures (7.6.2.1).
    pub(crate) first_field: Option<&'a Planes>,
}

/// The reconstruction visitor.
pub(crate) struct Recon<'a, 'b> {
    pub(crate) pic: &'b PicCtx<'a>,
    pub(crate) cur: &'b mut Planes,
    /// Macroblocks of this picture decoded (index: address).
    pub(crate) done: &'b mut [bool],
    pub(crate) problems: u64,
    coef: [[i32; 64]; 12],
    parity: [i32; 12],
    coded: u32,
    pred: [[u8; 256]; 3],
}

impl<'a, 'b> Recon<'a, 'b> {
    pub(crate) fn new(pic: &'b PicCtx<'a>, cur: &'b mut Planes, done: &'b mut [bool]) -> Self {
        Self {
            pic,
            cur,
            done,
            problems: 0,
            coef: [[0; 64]; 12],
            parity: [0; 12],
            coded: 0,
            pred: [[128; 256]; 3],
        }
    }

    /// Chroma subsampling shifts (horizontal, vertical).
    fn sub(&self) -> (u32, u32) {
        match self.pic.chroma {
            1 => (1, 1),
            2 => (1, 0),
            _ => (0, 0),
        }
    }

    /// The reference field or frame of component `c` of `p`: the whole frame (`parity`
    /// None) or one field.
    fn src<'p>(&self, p: &'p Planes, c: usize, parity: Option<bool>) -> Src<'p> {
        let (data, stride, w, h) = p.plane(c);
        match parity {
            None => Src {
                data,
                offset: 0,
                step: stride,
                w: w as i32,
                h: h as i32,
            },
            Some(bottom) => Src {
                data,
                offset: if bottom { stride } else { 0 },
                step: 2 * stride,
                w: w as i32,
                h: (h / 2) as i32,
            },
        }
    }

    /// The reference frame for direction `s` (0 forward, 1 backward), for a prediction from
    /// the field of parity `bottom` (None: frame prediction).
    fn reference(&self, s: usize, bottom: Option<bool>) -> Option<&'a Planes> {
        let pic = self.pic;
        if s == 1 {
            return pic.bwd.or(pic.fwd);
        }
        if pic.structure != FRAME
            && pic.ptype == P
            && let (Some(first), Some(b)) = (pic.first_field, bottom)
        {
            // the second field of a P frame: the field of opposite parity is the first field
            // of this frame
            let cur_bottom = pic.structure == 2;
            if b != cur_bottom {
                return Some(first);
            }
        }
        pic.fwd.or(pic.first_field)
    }

    /// One prediction of the macroblock (luma and both chroma) into `self.pred`: `lines`
    /// lines of luma of the macroblock, from its line `dst_line`, `line_step` apart (2: the
    /// lines of one field of a frame macroblock), predicted from the reference field `bottom`
    /// (None: the frame) at reference coordinates (`x`, `y`) of luma with vector `v`.
    #[allow(clippy::too_many_arguments)]
    fn one(
        &mut self,
        refp: &Planes,
        bottom: Option<bool>,
        x: i32,
        y: i32,
        dst_line: usize,
        line_step: usize,
        lines: usize,
        v: [i32; 2],
        avg: bool,
    ) {
        let (sx, sy) = self.sub();
        for c in 0..3 {
            let src = self.src(refp, c, bottom);
            let (w, bh, cx, cy, cv, line) = if c == 0 {
                (16usize, lines, x, y, v, dst_line)
            } else {
                // chroma vectors: "/" 2 truncates towards zero (7.6.3.7)
                let cv = [
                    if sx == 1 { v[0] / 2 } else { v[0] },
                    if sy == 1 { v[1] / 2 } else { v[1] },
                ];
                let line = if sy == 1 && line_step == 1 {
                    dst_line >> 1
                } else {
                    dst_line
                };
                (16 >> sx, lines >> sy, x >> sx, y >> sy, cv, line)
            };
            let mut dst = Dst {
                data: &mut self.pred[c],
                offset: line * w,
                step: line_step * w,
            };
            predict(&mut dst, src, cx, cy, w, bh, cv[0], cv[1], avg);
        }
    }

    /// The prediction of a macroblock at (`col`, `row`) of this picture.
    #[allow(clippy::too_many_arguments)]
    fn form_prediction(
        &mut self,
        col: u32,
        row: u32,
        mode: MotionType,
        dirs: (bool, bool),
        vec: &[[[i32; 2]; 2]; 2],
        fsel: &[[bool; 2]; 2],
        dmv: &[i32; 2],
    ) {
        let pic = self.pic;
        let x = (col * 16) as i32;
        let frame_pic = pic.structure == FRAME;
        let cur_bottom = pic.structure == 2;
        let mut first = true;
        for s in 0..2usize {
            if !(if s == 0 { dirs.0 } else { dirs.1 }) {
                continue;
            }
            let avg = !first;
            first = false;
            match mode {
                MotionType::Frame => {
                    let Some(r) = self.reference(s, None) else {
                        continue;
                    };
                    let y = (row * 16) as i32;
                    self.one(r, None, x, y, 0, 1, 16, vec[0][s], avg);
                }
                MotionType::FieldInFrame => {
                    let y = (row * 8) as i32;
                    for (r, (vr, fr)) in vec.iter().zip(fsel).enumerate() {
                        let b = fr[s];
                        let Some(refp) = self.reference(s, Some(b)) else {
                            continue;
                        };
                        self.one(refp, Some(b), x, y, r, 2, 8, vr[s], avg);
                    }
                }
                MotionType::Field => {
                    let b = fsel[0][s];
                    let Some(refp) = self.reference(s, Some(b)) else {
                        continue;
                    };
                    let y = (row * 16) as i32;
                    self.one(refp, Some(b), x, y, 0, 1, 16, vec[0][s], avg);
                }
                MotionType::Mc16x8 => {
                    for (r, (vr, fr)) in vec.iter().zip(fsel).enumerate() {
                        let b = fr[s];
                        let Some(refp) = self.reference(s, Some(b)) else {
                            continue;
                        };
                        let y = (row * 16 + 8 * r as u32) as i32;
                        self.one(refp, Some(b), x, y, 8 * r, 1, 8, vr[s], avg);
                    }
                }
                MotionType::DualPrime => {
                    // 7.6.3.6: the same-parity prediction with the coded vector, the
                    // opposite-parity one with the derived vector, averaged (7.6.7.4)
                    let v = vec[0][0];
                    let derive = |m: i32, e: i32| -> [i32; 2] {
                        [
                            div2_round(v[0] * m) + dmv[0],
                            div2_round(v[1] * m) + e + dmv[1],
                        ]
                    };
                    if frame_pic {
                        let y = (row * 8) as i32;
                        // (parity predicted, m[parity_ref][parity_pred], e)
                        let (m_top, m_bot) = if pic.tff { (1, 3) } else { (3, 1) };
                        for (p, m, e) in [(false, m_top, -1), (true, m_bot, 1)] {
                            let line = usize::from(p);
                            if let Some(same) = self.reference(0, Some(p)) {
                                self.one(same, Some(p), x, y, line, 2, 8, v, false);
                            }
                            if let Some(opp) = self.reference(0, Some(!p)) {
                                self.one(opp, Some(!p), x, y, line, 2, 8, derive(m, e), true);
                            }
                        }
                    } else {
                        let y = (row * 16) as i32;
                        let e = if cur_bottom { 1 } else { -1 };
                        if let Some(same) = self.reference(0, Some(cur_bottom)) {
                            self.one(same, Some(cur_bottom), x, y, 0, 1, 16, v, false);
                        }
                        if let Some(opp) = self.reference(0, Some(!cur_bottom)) {
                            self.one(opp, Some(!cur_bottom), x, y, 0, 1, 16, derive(1, e), true);
                        }
                    }
                }
            }
        }
        if first {
            // no reference (a damaged stream or a missing reference): mid gray
            for p in &mut self.pred {
                p.fill(128);
            }
        }
    }

    /// Writes the macroblock at (`col`, `row`): the prediction (if `predicted`) plus the
    /// coded blocks of `pattern`, clipped to [0, 255].
    fn write(
        &mut self,
        col: u32,
        row: u32,
        predicted: bool,
        pattern: u32,
        nblocks: u32,
        field_dct: bool,
    ) {
        let (sx, sy) = self.sub();
        let field_pic = self.pic.structure != FRAME;
        let bottom = self.pic.structure == 2;
        for c in 0..3usize {
            let (mw, mh) = if c == 0 {
                (16, 16)
            } else {
                (16 >> sx, 16 >> sy)
            };
            // residual blocks of this component: (block index, x, y, line step in the
            // macroblock)
            let mut res = [0i32; 256];
            let mut any = false;
            for i in 0..nblocks {
                if pattern & (1 << (nblocks - 1 - i)) == 0 {
                    continue;
                }
                let (bc, bx, by, fld) = if i < 4 {
                    (0, (i & 1) * 8, i >> 1, field_dct)
                } else {
                    let k = (i - 4) >> 1;
                    let comp = 1 + (i as usize & 1);
                    // 4:2:0 chroma is always frame organized (6.1.3)
                    (comp, (k >> 1) * 8, k & 1, field_dct && self.pic.chroma != 1)
                };
                if bc != c {
                    continue;
                }
                any = true;
                let blk = &self.coef[i as usize];
                for yy in 0..8u32 {
                    let line = if fld { by + 2 * yy } else { by * 8 + yy };
                    let o = (line * mw + bx) as usize;
                    if let Some(d) = res.get_mut(o..o + 8) {
                        d.copy_from_slice(&blk[(yy * 8) as usize..(yy * 8 + 8) as usize]);
                    }
                }
            }
            let (data, stride, _, _) = self.cur.plane_mut(c);
            let (x0, y0) = (col * mw, row * mh);
            let (base, step) = if field_pic {
                (
                    if bottom { stride } else { 0 } + (y0 as usize) * 2 * stride + x0 as usize,
                    2 * stride,
                )
            } else {
                ((y0 as usize) * stride + x0 as usize, stride)
            };
            let pred = &self.pred[c];
            for yy in 0..mh as usize {
                let o = base + yy * step;
                let Some(d) = data.get_mut(o..o + mw as usize) else {
                    break;
                };
                let p = &pred[yy * mw as usize..(yy + 1) * mw as usize];
                let r = &res[yy * mw as usize..(yy + 1) * mw as usize];
                match (predicted, any) {
                    (true, false) => d.copy_from_slice(p),
                    (true, true) => {
                        for ((o, &pv), &rv) in d.iter_mut().zip(p).zip(r) {
                            *o = (i32::from(pv) + rv).clamp(0, 255) as u8;
                        }
                    }
                    (false, _) => {
                        for (o, &rv) in d.iter_mut().zip(r) {
                            *o = rv.clamp(0, 255) as u8;
                        }
                    }
                }
            }
        }
    }

    fn mark(&mut self, addr: u32) {
        if let Some(d) = self.done.get_mut(addr as usize) {
            *d = true;
        }
    }
}

/// "//" of 4.1: division by two rounding halves away from zero.
fn div2_round(v: i32) -> i32 {
    if v >= 0 {
        (v + 1) >> 1
    } else {
        -((-v + 1) >> 1)
    }
}

impl Visitor for Recon<'_, '_> {
    fn problem(&mut self, _p: Problem, _at: At) {
        self.problems += 1;
    }

    fn skipped(&mut self, sk: &Skipped, _bit: usize) {
        let pic = self.pic;
        let frame_pic = pic.structure == FRAME;
        let mode = if frame_pic {
            MotionType::Frame
        } else {
            MotionType::Field
        };
        let same = pic.structure == 2;
        let fsel = [[same; 2]; 2];
        let (dirs, vec) = if pic.ptype == B {
            let mut v = [[[0; 2]; 2]; 2];
            v[0] = sk.pmv[0];
            let dirs = if sk.prev_intra || !(sk.prev_dirs.0 || sk.prev_dirs.1) {
                (true, false)
            } else {
                sk.prev_dirs
            };
            (dirs, v)
        } else {
            ((true, false), [[[0; 2]; 2]; 2])
        };
        for a in sk.from..sk.to {
            let (col, row) = (a % pic.mb_w, a / pic.mb_w);
            self.form_prediction(col, row, mode, dirs, &vec, &fsel, &[0, 0]);
            self.write(col, row, true, 0, 0, false);
            self.mark(a);
        }
    }

    fn block_begin(&mut self, i: u32) {
        if let Some(b) = self.coef.get_mut(i as usize) {
            b.fill(0);
        }
        if let Some(p) = self.parity.get_mut(i as usize) {
            *p = 0;
        }
    }

    fn intra_dc(&mut self, i: u32, _cc: usize, value: i32, _diff: i32, _size: u32, _at: At) {
        let f = (value * self.pic.intra_dc_mult).clamp(-2048, 2047);
        if let (Some(b), Some(p)) = (
            self.coef.get_mut(i as usize),
            self.parity.get_mut(i as usize),
        ) {
            b[0] = f;
            *p ^= f & 1;
        }
    }

    fn coefficient(&mut self, i: u32, n: u32, level: i32, intra: bool, qscale: i32, _at: At) {
        let raster = usize::from(self.pic.scan[(n & 63) as usize]);
        let chroma = i >= 4 && self.pic.chroma != 1;
        let w = i32::from(self.pic.wq[usize::from(!intra) + if chroma { 2 } else { 0 }][raster]);
        // 7.4.2.3, "/" truncating towards zero, then saturation (7.4.3)
        let f = if intra {
            (2 * level * w * qscale) / 32
        } else {
            ((2 * level + level.signum()) * w * qscale) / 32
        }
        .clamp(-2048, 2047);
        if let (Some(b), Some(p)) = (
            self.coef.get_mut(i as usize),
            self.parity.get_mut(i as usize),
        ) {
            b[raster] = f;
            // the sum's parity is the exclusive or of the low bits (7.4.4 note 1)
            *p ^= f & 1;
        }
    }

    fn block_end(&mut self, i: u32, _coefs: u64) {
        let (Some(b), Some(&p)) = (self.coef.get_mut(i as usize), self.parity.get(i as usize))
        else {
            return;
        };
        // mismatch control (7.4.4): toggle the low bit of F[7][7] when the sum is even
        if p & 1 == 0 {
            b[63] ^= 1;
        }
        idct(b);
        self.coded |= 1 << i;
    }

    fn macroblock_end(&mut self, m: &Macroblock, _start: usize, _at: At) {
        if !m.intra {
            if self.pic.ptype == P && !m.motion_forward {
                // no motion compensation in a P-picture: a zero vector, frame-based, or
                // field-based from the field of the same parity (7.6.3.5)
                let same = self.pic.structure == 2;
                self.form_prediction(
                    m.col,
                    m.row,
                    m.mode,
                    (true, false),
                    &[[[0; 2]; 2]; 2],
                    &[[same; 2]; 2],
                    &[0, 0],
                );
            } else {
                self.form_prediction(
                    m.col,
                    m.row,
                    m.mode,
                    (m.motion_forward, m.motion_backward),
                    &m.vectors,
                    &m.field_select,
                    &m.dmv,
                );
            }
        }
        // the blocks actually decoded (a block whose parse failed never reached block_end)
        let mut pattern = 0;
        for i in 0..m.block_count {
            if self.coded & (1 << i) != 0 && m.pattern & (1 << (m.block_count - 1 - i)) != 0 {
                pattern |= 1 << (m.block_count - 1 - i);
            }
        }
        self.write(m.col, m.row, !m.intra, pattern, m.block_count, m.field_dct);
        self.coded = 0;
        self.mark(m.addr);
    }
}
